//! Validation des portes et envols contre le socle, le namespace et l'héritage.

use ruche_config::{
    EnvolSpec, HttpMode, Listen, NamespaceSpec, PolicySpec, PorteSpec, ServiceSpec,
};

use crate::cidr::Cidr;
use crate::error::ProxyError;

/// Nom d'hôte DNS valide, en minuscules (un `*.` initial est accepté si `wildcard`).
pub fn valid_host(host: &str, wildcard: bool) -> bool {
    let h = if wildcard {
        host.strip_prefix("*.").unwrap_or(host)
    } else {
        host
    };
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Vrai si `pattern` couvre `name`. `example.org` couvre le domaine et ses
/// sous-domaines ; `*.example.org` seulement les sous-domaines ;
/// pour un envol, `exact` limite un nom sans `*.` à lui-même.
pub fn domain_covers(pattern: &str, name: &str, exact: bool) -> bool {
    let sub = |base: &str, n: &str| {
        n.len() > base.len() + 1
            && n.ends_with(base)
            && n.as_bytes()[n.len() - base.len() - 1] == b'.'
    };
    match pattern.strip_prefix("*.") {
        Some(base) => match name.strip_prefix("*.") {
            Some(nb) => nb == base || sub(base, nb),
            None => sub(base, name),
        },
        None => pattern == name || (!exact && !name.starts_with("*.") && sub(pattern, name)),
    }
}

/// Domaines effectifs d'un namespace : les siens s'il en a, sinon ceux du
/// parent ; un domaine propre doit être couvert par le parent.
/// `chain` va du niveau 2 au namespace visé.
pub fn effective_domains(chain: &[&NamespaceSpec]) -> Vec<String> {
    let mut current: Option<Vec<String>> = None;
    for ns in chain.iter().filter(|ns| !ns.domains.is_empty()) {
        current = Some(match current {
            None => ns.domains.clone(),
            Some(parent) => ns
                .domains
                .iter()
                .filter(|d| parent.iter().any(|p| domain_covers(p, d, false)))
                .cloned()
                .collect(),
        });
    }
    current.unwrap_or_default()
}

/// Ce qu'il faut savoir pour valider une porte.
#[derive(Debug, Clone, Copy)]
pub struct PorteContext<'a> {
    /// Domaines effectifs du namespace.
    pub domains: &'a [String],
    /// Quota de portes `tls` du namespace.
    pub tcp_quota: u16,
    /// Portes `tls` déjà présentes dans le namespace (hors celle-ci).
    pub tls_portes_in_use: usize,
    /// Socle.
    pub policy: &'a PolicySpec,
    /// Services du namespace.
    pub services: &'a [ServiceSpec],
}

/// Valide une porte ; renvoie toutes les erreurs trouvées.
pub fn validate_porte(p: &PorteSpec, cx: &PorteContext<'_>) -> Result<(), Vec<ProxyError>> {
    let mut errs = Vec::new();
    let host = match &p.listen {
        Listen::Https { host, .. } | Listen::Tls { host, .. } => host,
    };
    if !valid_host(host, false) {
        errs.push(ProxyError::Invalid(format!("nom d'hôte « {host} »")));
    } else if !cx.domains.iter().any(|d| domain_covers(d, host, false)) {
        errs.push(ProxyError::DomainNotAssigned { host: host.clone() });
    }
    let svc = cx
        .services
        .iter()
        .find(|s| s.name == p.target.service && s.namespace == p.namespace);
    if !svc.is_some_and(|s| s.ports.contains(&p.target.port)) {
        errs.push(ProxyError::MissingTarget {
            target: format!("{}:{}", p.target.service, p.target.port),
        });
    }
    match &p.listen {
        Listen::Https { path, http, .. } => {
            if !path.starts_with('/') || path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
                errs.push(ProxyError::Invalid(format!("chemin « {path} »")));
            }
            if *http == HttpMode::Clear && cx.policy.hsts {
                errs.push(ProxyError::AgainstPolicy(
                    "HSTS est exigé : le trafic en clair est interdit".into(),
                ));
            }
        }
        Listen::Tls { sources, .. } => {
            let socle: Vec<Cidr> = cx
                .policy
                .tcp_sources
                .iter()
                .filter_map(|s| s.parse().ok())
                .collect();
            for s in sources {
                match s.parse::<Cidr>() {
                    Err(e) => errs.push(ProxyError::Invalid(e.to_string())),
                    Ok(c) if !socle.is_empty() && !socle.iter().any(|p| p.covers(&c)) => {
                        errs.push(ProxyError::AgainstPolicy(format!(
                            "la source {s} est hors des sources du socle"
                        )));
                    }
                    Ok(_) => {}
                }
            }
            if sources.is_empty() && socle.is_empty() {
                errs.push(ProxyError::AgainstPolicy(
                    "aucune source autorisée : précisez `sources` ou demandez des sources socle"
                        .into(),
                ));
            }
            if cx.tls_portes_in_use + 1 > usize::from(cx.tcp_quota) {
                errs.push(ProxyError::PortQuota {
                    quota: cx.tcp_quota,
                });
            }
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

/// Valide un envol. `parent` : envols du namespace parent, `None` pour un
/// namespace de niveau 2 (seul le socle le limite).
pub fn validate_envol(e: &EnvolSpec, parent: Option<&[&EnvolSpec]>) -> Result<(), Vec<ProxyError>> {
    let mut errs = Vec::new();
    if e.ports.is_empty() || e.ports.contains(&0) {
        errs.push(ProxyError::Invalid(
            "ports : au moins un port, jamais 0".into(),
        ));
    }
    for d in &e.domains {
        if !valid_host(d, true) {
            errs.push(ProxyError::Invalid(format!("domaine « {d} »")));
            continue;
        }
        let Some(parent) = parent else { continue };
        for port in &e.ports {
            let ok = parent.iter().any(|p| {
                p.ports.contains(port) && p.domains.iter().any(|pd| domain_covers(pd, d, true))
            });
            if !ok {
                errs.push(ProxyError::EnvolWidens {
                    what: format!("{d}:{port}"),
                });
            }
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}
