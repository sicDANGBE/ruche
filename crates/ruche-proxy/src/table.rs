//! Table de routage du proxy : immuable, remplacée d'un bloc à chaque changement.

use std::net::{IpAddr, SocketAddr};

use ruche_config::{HttpMode, TlsVersion};
use serde::{Deserialize, Serialize};

use crate::cidr::Cidr;
use crate::validate::domain_covers;

/// Route HTTPS (443), triée par hôte puis par préfixe de chemin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpsRoute {
    /// Namespace de la porte.
    pub namespace: String,
    /// Nom d'hôte exact.
    pub host: String,
    /// Préfixe de chemin.
    pub path: String,
    /// Traitement du port 80.
    pub http: HttpMode,
    /// Instances prêtes.
    pub upstreams: Vec<SocketAddr>,
    /// Machines qui y répondent ; vide si c'est celle-ci.
    pub machines: Vec<u64>,
}

/// Porte TLS sur port dédié.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsRoute {
    /// Namespace de la porte.
    pub namespace: String,
    /// Port attribué (30010–30299).
    pub port: u16,
    /// Nom du certificat présenté.
    pub host: String,
    /// Sources admises (déjà résolues avec le socle).
    pub sources: Vec<Cidr>,
    /// Certificat client exigé.
    pub client_cert: bool,
    /// Instances prêtes.
    pub upstreams: Vec<SocketAddr>,
    /// Machines qui y répondent ; vide si c'est celle-ci.
    pub machines: Vec<u64>,
}

/// Une règle de sortie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressRule {
    /// Domaines (`*.` pour les sous-domaines).
    pub domains: Vec<String>,
    /// Ports.
    pub ports: Vec<u16>,
}

/// Sorties autorisées d'un namespace, reconnu par son sous-réseau.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressNamespace {
    /// Namespace.
    pub namespace: String,
    /// Sous-réseau du projet.
    pub subnet: Cidr,
    /// Règles (union des envols du namespace).
    pub rules: Vec<EgressRule>,
}

/// Refus de sortie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressDenied {
    /// Source inconnue (pas un conteneur Ruche).
    UnknownSource,
    /// Destination non listée dans un envol du namespace.
    NotAllowed {
        /// Namespace de la source.
        namespace: String,
    },
}

/// Table complète.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteTable {
    /// TLS minimum.
    pub tls_min: TlsVersion,
    /// En-tête HSTS.
    pub hsts: bool,
    /// Requêtes par seconde et par IP (0 = sans limite).
    pub rate_limit_per_ip: u32,
    /// Routes HTTPS.
    pub https: Vec<HttpsRoute>,
    /// Portes TLS dédiées.
    pub tls: Vec<TlsRoute>,
    /// Sorties.
    pub egress: Vec<EgressNamespace>,
}

impl Default for RouteTable {
    fn default() -> Self {
        RouteTable {
            tls_min: TlsVersion::V1_2,
            hsts: true,
            rate_limit_per_ip: 100,
            https: Vec::new(),
            tls: Vec::new(),
            egress: Vec::new(),
        }
    }
}

fn path_matches(prefix: &str, path: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix)
            && (prefix.ends_with('/') || path.as_bytes()[prefix.len()] == b'/'))
}

impl RouteTable {
    /// Route pour `host` et `path` : hôte exact, préfixe de chemin le plus long.
    pub fn https_route(&self, host: &str, path: &str) -> Option<&HttpsRoute> {
        self.https
            .iter()
            .filter(|r| r.host == host && path_matches(&r.path, path))
            .max_by_key(|r| r.path.len())
    }

    /// Machines qui servent `host` ; vide si c'est celle-ci, ou personne.
    pub fn ailleurs(&self, host: &str) -> &[u64] {
        // Une porte `tls` compte aussi : son certificat s'obtient par le 443.
        let sites = self.https.iter().map(|r| (&r.host, &r.machines));
        let dedies = self.tls.iter().map(|r| (&r.host, &r.machines));
        let mut routes = sites
            .chain(dedies)
            .filter(|(h, _)| h.eq_ignore_ascii_case(host))
            .map(|(_, m)| m.as_slice());
        let premiere = routes.next().unwrap_or_default();
        if routes.any(<[u64]>::is_empty) {
            return &[];
        }
        premiere
    }

    /// Vrai si une porte du cluster répond à ce nom, sur ce port.
    pub fn repond(&self, host: &str, port: u16) -> bool {
        let mut sites = self.https.iter().filter(|r| r.host == host);
        match port {
            443 => sites.next().is_some(),
            80 => sites.any(|r| r.http != HttpMode::Refuse),
            p => self.tls_route(p).is_some_and(|r| r.host == host),
        }
    }

    /// Le port 80 n'est ouvert que si une porte le demande explicitement.
    pub fn needs_port_80(&self) -> bool {
        self.https.iter().any(|r| r.http != HttpMode::Refuse)
    }

    /// Porte TLS tenue sur `port`.
    pub fn tls_route(&self, port: u16) -> Option<&TlsRoute> {
        self.tls.iter().find(|r| r.port == port)
    }

    /// Namespace autorisé à joindre `host:port` depuis `src`.
    pub fn egress_allowed(&self, src: IpAddr, host: &str, port: u16) -> Result<&str, EgressDenied> {
        let ns = self
            .egress
            .iter()
            .find(|n| n.subnet.contains(src))
            .ok_or(EgressDenied::UnknownSource)?;
        let ok = ns.rules.iter().any(|r| {
            r.ports.contains(&port) && r.domains.iter().any(|d| domain_covers(d, host, true))
        });
        if ok {
            Ok(&ns.namespace)
        } else {
            Err(EgressDenied::NotAllowed {
                namespace: ns.namespace.clone(),
            })
        }
    }
}
