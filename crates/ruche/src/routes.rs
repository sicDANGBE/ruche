//! Du contenu de l'état vers le proxy : contrôle des portes et envols à
//! l'`apply`, table de routage reconstruite à chaque tour.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

use ruche_config::{
    Diagnostic, DisqueSpec, DroitSpec, EnvolSpec, Kind, Lieu, Listen, NamespaceSpec, Object,
    PersonneSpec, PolicySpec, PorteSpec, SecretSpec, ServiceSpec, TlsVersion, Usage,
};
use ruche_core::NamespacePath;
use ruche_net::PortRange;
use ruche_proxy::cidr::Cidr;
use ruche_proxy::table::{EgressNamespace, EgressRule, HttpsRoute, TlsRoute};
use ruche_proxy::validate::{PorteContext, effective_domains, validate_envol, validate_porte};
use ruche_proxy::{ProxyError, RouteTable};
use ruche_state::Store;

/// Politique socle (`policy` du namespace plateforme), ou ses valeurs par défaut.
pub fn policy(store: &Store) -> PolicySpec {
    store
        .list(Kind::Policy, None)
        .into_iter()
        .find_map(|v| match &v.value {
            Object::Policy(p) => Some(p.clone()),
            _ => None,
        })
        .unwrap_or_else(|| PolicySpec {
            name: "socle".parse().expect("nom valide"),
            namespace: "plateforme".parse().expect("nom valide"),
            tls_min: TlsVersion::V1_2,
            hsts: true,
            rate_limit_per_ip: 100,
            tcp_sources: vec![],
            debug: ruche_config::DebugPolicy::default(),
        })
}

fn portes(store: &Store, ns: Option<&NamespacePath>) -> Vec<PorteSpec> {
    store
        .list(Kind::Porte, ns)
        .into_iter()
        .filter_map(|v| match &v.value {
            Object::Porte(p) if ns.is_none_or(|n| &p.namespace == n) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

fn envols(store: &Store, ns: &NamespacePath) -> Vec<EnvolSpec> {
    store
        .list(Kind::Envol, Some(ns))
        .into_iter()
        .filter_map(|v| match &v.value {
            Object::Envol(e) if &e.namespace == ns => Some(e.clone()),
            _ => None,
        })
        .collect()
}

fn diag(e: ProxyError) -> Diagnostic {
    let mut d = Diagnostic::error(e.code(), e.to_string());
    d.help = Some(e.help().to_string());
    d
}

/// Contrôles de l'`apply` qui dépendent de l'état : domaines attribués,
/// cible existante, socle, quota de ports, disques de sauvegarde ; une envol
/// n'élargit pas celle de son parent, un namespace ne dépasse pas le quota de
/// ports du sien.
pub fn check(store: &Store, obj: &Object) -> Vec<Diagnostic> {
    let r = match obj {
        Object::Porte(p) => {
            let chain = store.chain(&p.namespace);
            let refs: Vec<&NamespaceSpec> = chain.iter().collect();
            let domains = effective_domains(&refs);
            let quota = chain
                .iter()
                .find(|n| n.path == p.namespace)
                .map_or(0, |n| n.tcp_port_quota);
            let in_use = portes(store, Some(&p.namespace))
                .iter()
                .filter(|o| o.name != p.name && matches!(o.listen, Listen::Tls { .. }))
                .count();
            let services: Vec<ServiceSpec> = store
                .list(Kind::Service, Some(&p.namespace))
                .into_iter()
                .filter_map(|v| match &v.value {
                    Object::Service(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            let policy = policy(store);
            validate_porte(
                p,
                &PorteContext {
                    domains: &domains,
                    tcp_quota: quota,
                    tls_portes_in_use: in_use,
                    policy: &policy,
                    services: &services,
                },
            )
        }
        Object::Namespace(n) => {
            // Un enfant ne s'accorde pas plus de ports dédiés que son parent.
            let parent = n
                .path
                .parent()
                .and_then(|p| store.chain(&p).into_iter().find(|x| x.path == p));
            match parent {
                Some(p) if n.tcp_port_quota > p.tcp_port_quota => {
                    Err(vec![ProxyError::PortQuota {
                        quota: p.tcp_port_quota,
                    }])
                }
                _ => Ok(()),
            }
        }
        Object::Envol(e) => {
            let parent = e.namespace.parent().map(|p| envols(store, &p));
            let refs: Option<Vec<&EnvolSpec>> = parent.as_ref().map(|v| v.iter().collect());
            validate_envol(e, refs.as_deref())
        }
        Object::Service(s) => {
            let mut d = debug_secrets(store, s);
            d.extend(unknown_disks(store, s));
            return d;
        }
        Object::Secret(s) => return used_secret(store, s),
        Object::Personne(p) => return same_person(store, p),
        Object::Droit(d) => return unknown_person(store, d),
        Object::Disque(d) => {
            let mut out = other_default(store, d);
            out.extend(shared_folder(store, d));
            return out;
        }
        Object::Policy(_) | Object::Config(_) => Ok(()),
    };
    r.err().unwrap_or_default().into_iter().map(diag).collect()
}

fn people(store: &Store) -> Vec<PersonneSpec> {
    store
        .list(Kind::Personne, None)
        .into_iter()
        .filter_map(|v| match &v.value {
            Object::Personne(p) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

/// Un uid, une clé désignent une seule personne : l'audit doit dire qui.
fn same_person(store: &Store, p: &PersonneSpec) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for o in people(store).into_iter().filter(|o| o.name != p.name) {
        if let Some(uid) = p.uid.filter(|_| o.uid == p.uid) {
            let mut d = Diagnostic::error(
                "R1101",
                format!("l'uid {uid} est déjà celui de `{}`", o.name),
            );
            d.help = Some("un compte Unix par personne ; `id -u <compte>` donne son uid".into());
            out.push(d);
        }
        if let Some(c) = p.cles.iter().find(|c| o.cles.contains(c)) {
            let m = format!("la clé {} est déjà celle de `{}`", c.empreinte(), o.name);
            let mut d = Diagnostic::error("R1101", m);
            d.help = Some("chacun crée la sienne, sur son PC : `ruche cle creer`".into());
            out.push(d);
        }
    }
    out
}

fn unknown_person(store: &Store, d: &DroitSpec) -> Vec<Diagnostic> {
    if people(store).iter().any(|p| p.name == d.person) {
        return vec![];
    }
    let mut diag = Diagnostic::error("R1104", format!("personne inconnue : `{}`", d.person));
    diag.help = Some("créez d'abord l'objet `personne` dans le namespace `plateforme`".into());
    vec![diag]
}

fn disks(store: &Store) -> impl Iterator<Item = &DisqueSpec> {
    let all = store.list(Kind::Disque, None).into_iter();
    all.filter_map(|v| match &v.value {
        Object::Disque(d) => Some(d),
        _ => None,
    })
}

/// Un service ne se copie que sur des disques déclarés.
fn unknown_disks(store: &Store, s: &ServiceSpec) -> Vec<Diagnostic> {
    let wanted = s.sauvegarde.iter().flat_map(|b| &b.vers);
    wanted
        .filter(|n| !disks(store).any(|d| d.name == **n))
        .map(|n| {
            let mut d = Diagnostic::error("R1706", format!("disque de sauvegarde inconnu : `{n}`"));
            d.help = Some(
                "un administrateur doit d'abord créer cet objet `disque` : `ruche explain disque`"
                    .into(),
            );
            d
        })
        .collect()
}

/// Un seul disque par défaut sur chaque machine : sinon, lequel prendre ?
fn other_default(store: &Store, d: &DisqueSpec) -> Vec<Diagnostic> {
    let Lieu::Vm { machine, .. } = &d.lieu;
    let same = |o: &&DisqueSpec| {
        let Lieu::Vm { machine: m, .. } = &o.lieu;
        o.defaut && o.name != d.name && m == machine
    };
    let Some(other) = disks(store).find(same).filter(|_| d.defaut) else {
        return vec![];
    };
    let mut diag = Diagnostic::error(
        "R1707",
        format!(
            "`{}` est déjà le disque par défaut de la machine `{machine}`",
            other.name
        ),
    );
    diag.help = Some(format!(
        "retirez `defaut = true` ici, ou d'abord sur `{}`",
        other.name
    ));
    vec![diag]
}

/// Deux disques d'une machine ont chacun leur dossier, l'un hors de l'autre.
fn shared_folder(store: &Store, d: &DisqueSpec) -> Vec<Diagnostic> {
    let Lieu::Vm { machine, dossier } = &d.lieu;
    let meets = |o: &&DisqueSpec| {
        let Lieu::Vm {
            machine: m,
            dossier: other,
        } = &o.lieu;
        let (a, b) = (Path::new(dossier), Path::new(other));
        o.name != d.name && m == machine && (a.starts_with(b) || b.starts_with(a))
    };
    let clashes = disks(store).filter(meets);
    clashes
        .map(|o| {
            let Lieu::Vm { dossier: other, .. } = &o.lieu;
            let mut diag = Diagnostic::error(
                "R1710",
                format!(
                    "le dossier `{dossier}` rencontre celui du disque `{}` (`{other}`) sur `{machine}`",
                    o.name
                ),
            );
            diag.help = Some("donnez à chaque disque son propre dossier, l'un hors de l'autre".into());
            diag
        })
        .collect()
}

fn debug_only(message: String) -> Vec<Diagnostic> {
    let mut d = Diagnostic::error("R0205", message);
    d.help = Some(
        "un secret `usage = \"debug\"` est remis aux sessions de débogage : créez un secret distinct pour le service".into(),
    );
    vec![d]
}

/// Un service ne se sert pas d'un secret de débogage.
fn debug_secrets(store: &Store, s: &ServiceSpec) -> Vec<Diagnostic> {
    let debug: Vec<_> = store
        .list(Kind::Secret, Some(&s.namespace))
        .into_iter()
        .filter_map(|v| match &v.value {
            Object::Secret(x) if x.namespace == s.namespace && x.usage == Usage::Debug => {
                Some(&x.name)
            }
            _ => None,
        })
        .collect();
    match s.secrets().find(|n| debug.contains(n)) {
        Some(n) => debug_only(format!("le secret `{n}` est réservé au débogage")),
        None => vec![],
    }
}

/// Un secret dont un service se sert ne devient pas un secret de débogage.
fn used_secret(store: &Store, s: &SecretSpec) -> Vec<Diagnostic> {
    if s.usage != Usage::Debug {
        return vec![];
    }
    store
        .list(Kind::Service, Some(&s.namespace))
        .into_iter()
        .find_map(|v| match &v.value {
            Object::Service(x)
                if x.namespace == s.namespace && x.secrets().any(|n| *n == s.name) =>
            {
                Some(debug_only(format!(
                    "le service `{}` se sert du secret `{}`",
                    x.name, s.name
                )))
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// Ce qu'il faut, hors état, pour construire la table.
pub struct Live<'a> {
    /// Instances prêtes par `namespace/service`.
    pub endpoints: &'a BTreeMap<String, Vec<String>>,
    /// Adresse d'une instance.
    pub addr: &'a (dyn Fn(&str) -> Option<Ipv4Addr> + Sync),
    /// Sous-réseaux des projets.
    pub subnets: &'a [(NamespacePath, Cidr)],
    /// Sessions jumelles qui ont la sortie vers les dépôts de paquets.
    pub twins: &'a [(NamespacePath, Ipv4Addr)],
}

fn upstreams(live: &Live<'_>, ns: &NamespacePath, service: &str, port: u16) -> Vec<SocketAddr> {
    live.endpoints
        .get(&format!("{ns}/{service}"))
        .map(|ids| {
            ids.iter()
                .filter_map(|id| (live.addr)(id))
                .map(|ip| SocketAddr::from((ip, port)))
                .collect()
        })
        .unwrap_or_default()
}

/// Table de routage. Attribue (et libère) les ports des portes `tls` dans
/// `ports` ; renvoie aussi les messages à journaliser (attribution, refus).
pub fn table(store: &Store, live: &Live<'_>, ports: &mut PortRange) -> (RouteTable, Vec<String>) {
    let policy = policy(store);
    let mut t = RouteTable {
        tls_min: policy.tls_min,
        hsts: policy.hsts,
        rate_limit_per_ip: policy.rate_limit_per_ip,
        ..RouteTable::default()
    };
    let mut log = Vec::new();
    let all = portes(store, None);
    let keys: Vec<String> = all
        .iter()
        .filter(|p| matches!(p.listen, Listen::Tls { .. }))
        .map(|p| Object::Porte(p.clone()).key().to_string())
        .collect();
    ports.retain(|k| keys.iter().any(|x| x == k));
    let socle: Vec<Cidr> = policy
        .tcp_sources
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    for p in &all {
        let up = upstreams(live, &p.namespace, p.target.service.as_str(), p.target.port);
        match &p.listen {
            Listen::Https { host, path, http } => t.https.push(HttpsRoute {
                namespace: p.namespace.to_string(),
                host: host.to_ascii_lowercase(),
                path: path.clone(),
                http: *http,
                upstreams: up,
            }),
            Listen::Tls {
                host,
                sources,
                client_cert,
            } => {
                let key = Object::Porte(p.clone()).key();
                let quota = store
                    .chain(&p.namespace)
                    .iter()
                    .find(|n| n.path == p.namespace)
                    .map_or(0, |n| usize::from(n.tcp_port_quota));
                let known = ports.assigned_ports();
                match ports.allocate(&key, quota) {
                    Ok(port) => {
                        if !known.contains(&port) {
                            log.push(format!("porte {key} : port {port}"));
                        }
                        let sources = if sources.is_empty() {
                            socle.clone()
                        } else {
                            sources.iter().filter_map(|s| s.parse().ok()).collect()
                        };
                        t.tls.push(TlsRoute {
                            namespace: p.namespace.to_string(),
                            port,
                            host: host.to_ascii_lowercase(),
                            sources,
                            client_cert: *client_cert,
                            upstreams: up,
                        });
                    }
                    Err(e) => log.push(format!("porte {key} : error[{}]: {e}", e.code())),
                }
            }
        }
    }
    let rules = |ns: &NamespacePath| -> Vec<EgressRule> {
        envols(store, ns)
            .into_iter()
            .map(|e| EgressRule {
                domains: e.domains,
                ports: e.ports,
            })
            .collect()
    };
    // Avant les projets : la première règle qui contient la source l'emporte.
    for (ns, addr) in live.twins {
        let Ok(subnet) = format!("{addr}/32").parse() else {
            continue;
        };
        let mut rules = rules(ns);
        rules.push(EgressRule {
            domains: policy.debug.repositories.clone(),
            ports: vec![80, 443],
        });
        t.egress.push(EgressNamespace {
            namespace: ns.to_string(),
            subnet,
            rules,
        });
    }
    for (ns, subnet) in live.subnets {
        t.egress.push(EgressNamespace {
            namespace: ns.to_string(),
            subnet: *subnet,
            rules: rules(ns),
        });
    }
    (t, log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_state::{Bus, Command};

    fn store(files: &[&str]) -> Store {
        let mut s = Store::new(Bus::new(16));
        for f in files {
            let o = ruche_config::load(std::path::Path::new("t.toml"), f)
                .unwrap_or_else(|d| panic!("{f}\n{d:?}"))
                .object;
            s.apply(Command::Put(Box::new(o)));
        }
        s
    }

    fn obj(f: &str) -> Object {
        ruche_config::load(std::path::Path::new("t.toml"), f)
            .unwrap()
            .object
    }

    const NS: &str = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\ndomaines = [\"example.org\"]\nports_tcp = 1\n";
    const SITE: &str = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\nports_tcp = 1\n";
    const POLICY: &str = "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\ntls_min = \"1.3\"\nhsts = true\nlimite_par_ip = 50\nsources_tcp = [\"10.0.0.0/8\"]\n";
    const PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn web() -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080, 5432]\n[image]\nref = \"docker.io/x/y@sha256:{PIN}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 8080\n"
        )
    }

    fn https(host: &str) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"public\"\nnamespace = \"maison/site\"\n[ecoute]\ntype = \"https\"\nhote = \"{host}\"\nchemin = \"/\"\n[vers]\nservice = \"web\"\nport = 8080\n"
        )
    }

    fn tls(name: &str) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{name}\"\nnamespace = \"maison/site\"\n[ecoute]\ntype = \"tls\"\nhote = \"pg.example.org\"\n[vers]\nservice = \"web\"\nport = 5432\n"
        )
    }

    fn codes(d: &[Diagnostic]) -> Vec<&str> {
        d.iter().map(|d| d.code).collect()
    }

    #[test]
    fn porte_checked_against_domains_target_and_quota() {
        let s = store(&[NS, SITE, POLICY, &web()]);
        assert!(check(&s, &obj(&https("www.example.org"))).is_empty());
        assert_eq!(codes(&check(&s, &obj(&https("www.autre.net")))), ["R0701"]);
        let bad_target = https("www.example.org").replace("port = 8080\n", "port = 9999\n");
        assert_eq!(codes(&check(&s, &obj(&bad_target))), ["R0702"]);
        let d = check(&s, &obj(&https("www.autre.net")));
        assert!(d[0].help.is_some(), "aide fournie");
        // Quota de 1 porte `tls` dans le namespace : la seconde est refusée.
        let s = store(&[NS, SITE, POLICY, &web(), &tls("pg")]);
        assert!(
            check(&s, &obj(&tls("pg"))).is_empty(),
            "réappliquer la même"
        );
        assert_eq!(codes(&check(&s, &obj(&tls("pg2")))), ["R0704"]);
    }

    #[test]
    fn child_namespace_cannot_exceed_parent_port_quota() {
        let s = store(&[NS]);
        assert!(check(&s, &obj(SITE)).is_empty(), "1 ≤ 1");
        let greedy = SITE.replace("ports_tcp = 1", "ports_tcp = 5");
        assert_eq!(codes(&check(&s, &obj(&greedy))), ["R0704"]);
    }

    fn secret(usage: &str) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"maison/site\"\ngenerer = 8\nusage = \"{usage}\"\n"
        )
    }

    const ALICE: &str = "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n";

    #[test]
    fn duplicate_uid_refused() {
        let s = store(&[ALICE]);
        assert!(check(&s, &obj(ALICE)).is_empty(), "réappliquer la même");
        let bob = ALICE.replace("alice", "bob");
        assert_eq!(codes(&check(&s, &obj(&bob))), ["R1101"]);
        assert!(check(&s, &obj(&bob.replace("1001", "1002"))).is_empty());
    }

    fn disque(name: &str, machine: &str, defaut: bool) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{name}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"/mnt/{name}\"\nusage = \"sauvegarde\"\ndefaut = {defaut}\n"
        )
    }

    #[test]
    fn unknown_disk_is_refused() {
        let f = format!(
            "{}[volumes.data]\npath = \"/data\"\n[sauvegarde]\nvers = [\"coffre\", \"pc\"]\n",
            web()
        );
        let s = store(&[NS, SITE, &disque("coffre", "dsm01", false)]);
        let d = check(&s, &obj(&f));
        assert_eq!(codes(&d), ["R1706"]);
        assert!(
            d[0].message.contains("`pc`") && d[0].help.is_some(),
            "{d:?}"
        );
        let both = [disque("coffre", "dsm01", false), disque("pc", "pc", false)];
        let s = store(&[NS, SITE, &both[0], &both[1]]);
        assert!(check(&s, &obj(&f)).is_empty());
        // Les autres contrôles du service restent faits.
        let f = format!("{f}[secrets]\njeton = \"/run/secrets/jeton\"\n");
        let s = store(&[NS, SITE, &secret("debug")]);
        assert_eq!(codes(&check(&s, &obj(&f))), ["R0205", "R1706", "R1706"]);
    }

    #[test]
    fn one_default_disk_per_machine() {
        let s = store(&[&disque("coffre", "dsm01", true)]);
        let refus = check(&s, &obj(&disque("autre", "dsm01", true)));
        assert_eq!(codes(&refus), ["R1707"]);
        assert!(refus[0].message.contains("`coffre`"), "{refus:?}");
        for permis in [
            disque("coffre", "dsm01", true),
            disque("autre", "dsm01", false),
            disque("pc", "pc", true),
        ] {
            assert!(check(&s, &obj(&permis)).is_empty(), "{permis}");
        }
    }

    /// Deux dépôts mêlés, ou l'un copié dans l'autre.
    #[test]
    fn two_disks_never_share_a_folder() {
        let a = |name: &str, machine: &str, dossier: &str| {
            let f = disque(name, machine, false);
            f.replace(&format!("/mnt/{name}"), dossier)
        };
        let s = store(&[&a("coffre", "dsm01", "/mnt/copies")]);
        for refuse in ["/mnt/copies", "/mnt/copies/", "/mnt/copies/b", "/mnt"] {
            let d = check(&s, &obj(&a("autre", "dsm01", refuse)));
            assert_eq!(codes(&d), ["R1710"], "{refuse}");
            assert!(d[0].message.contains("`coffre`") && d[0].help.is_some());
        }
        for permis in [
            a("autre", "dsm01", "/mnt/copies2"),
            a("autre", "pc", "/mnt/copies"),
            a("coffre", "dsm01", "/mnt/copies/b"),
        ] {
            assert!(check(&s, &obj(&permis)).is_empty(), "{permis}");
        }
    }

    #[test]
    fn right_needs_a_known_person() {
        let d = "api = \"ruche/v1\"\nkind = \"droit\"\nname = \"d\"\nnamespace = \"maison\"\npersonne = \"alice\"\ndroits = [\"debug\"]\n";
        assert_eq!(codes(&check(&store(&[NS]), &obj(d))), ["R1104"]);
        assert!(check(&store(&[NS, ALICE]), &obj(d)).is_empty());
    }

    #[test]
    fn service_cannot_use_debug_secret() {
        let by_file = format!("{}[secrets]\njeton = \"/run/secrets/jeton\"\n", web());
        let by_env = format!("{}[env]\nJ = {{ secret = \"jeton\" }}\n", web());
        let s = store(&[NS, SITE, &secret("debug")]);
        for f in [&by_file, &by_env] {
            let d = check(&s, &obj(f));
            assert_eq!(codes(&d), ["R0205"]);
            assert!(d[0].message.contains("jeton"));
            // Dans l'autre sens : un secret dont un service se sert ne passe pas en `debug`.
            let s = store(&[NS, SITE, &secret("service"), f]);
            assert_eq!(codes(&check(&s, &obj(&secret("debug")))), ["R0205"]);
            assert!(check(&s, &obj(&secret("service"))).is_empty());
        }
        assert!(check(&store(&[NS, SITE, &secret("service")]), &obj(&by_file)).is_empty());
    }

    #[test]
    fn child_envol_cannot_widen_parent() {
        let parent = "api = \"ruche/v1\"\nkind = \"envol\"\nname = \"api\"\nnamespace = \"maison\"\n[vers]\ndomaines = [\"*.example.org\"]\nports = [443]\n";
        let s = store(&[NS, SITE, parent]);
        let ok = parent
            .replace("namespace = \"maison\"", "namespace = \"maison/site\"")
            .replace("*.example.org", "api.example.org");
        assert!(check(&s, &obj(&ok)).is_empty());
        let wide = ok.replace("api.example.org", "evil.net");
        assert_eq!(codes(&check(&s, &obj(&wide))), ["R0710"]);
    }

    #[test]
    fn twin_rule_matched_before_project_rule() {
        let envol = "api = \"ruche/v1\"\nkind = \"envol\"\nname = \"api\"\nnamespace = \"maison/site\"\n[vers]\ndomaines = [\"api.example.org\"]\n";
        let policy = format!("{POLICY}[debug]\ndepots = [\"depot.example.net\"]\n");
        let s = store(&[NS, SITE, &policy, envol]);
        let ns: NamespacePath = "maison/site".parse().unwrap();
        let live = Live {
            endpoints: &BTreeMap::new(),
            addr: &|_| None,
            subnets: &[(ns.clone(), "10.88.1.0/24".parse().unwrap())],
            twins: &[(ns, "10.88.1.9".parse().unwrap())],
        };
        let (t, _) = table(&s, &live, &mut PortRange::default());
        let ok = |ip: &str, host: &str, port: u16| {
            t.egress_allowed(ip.parse().unwrap(), host, port).is_ok()
        };
        for port in [80, 443] {
            assert!(ok("10.88.1.9", "depot.example.net", port));
            assert!(!ok("10.88.1.2", "depot.example.net", port), "application");
        }
        assert!(ok("10.88.1.9", "api.example.org", 443), "mêmes envols");
        assert!(!ok("10.88.1.9", "autre.example.net", 443));
    }

    #[test]
    fn table_routes_ready_instances_and_assigns_tls_ports() {
        let s = store(&[
            NS,
            SITE,
            POLICY,
            &web(),
            &https("WWW.example.org"),
            &tls("pg"),
        ]);
        let eps = BTreeMap::from([(
            "maison/site/web".to_string(),
            vec!["web-a".to_string(), "web-gone".to_string()],
        )]);
        let addr = |id: &str| (id == "web-a").then_some(Ipv4Addr::new(10, 88, 1, 2));
        let subnets = vec![(
            "maison/site".parse().unwrap(),
            "10.88.1.0/24".parse().unwrap(),
        )];
        let live = Live {
            endpoints: &eps,
            addr: &addr,
            subnets: &subnets,
            twins: &[],
        };
        let mut ports = PortRange::default();
        let (t, log) = table(&s, &live, &mut ports);
        assert_eq!(t.tls_min, TlsVersion::V1_3);
        assert_eq!(t.rate_limit_per_ip, 50);
        let r = t.https_route("www.example.org", "/x").expect("route https");
        assert_eq!(r.upstreams, vec!["10.88.1.2:8080".parse().unwrap()]);
        let tr = t.tls_route(30010).expect("premier port des portes");
        assert_eq!(tr.upstreams, vec!["10.88.1.2:5432".parse().unwrap()]);
        assert_eq!(
            tr.sources,
            vec!["10.0.0.0/8".parse().unwrap()],
            "sources du socle"
        );
        assert_eq!(
            log,
            vec!["porte porte/maison/site/pg : port 30010".to_string()]
        );
        assert_eq!(t.egress.len(), 1);
        // Stable au tour suivant, sans nouveau message ; libéré à la suppression.
        let (_, log) = table(&s, &live, &mut ports);
        assert!(log.is_empty(), "{log:?}");
        let s = store(&[NS, SITE, POLICY, &web()]);
        let (t, _) = table(&s, &live, &mut ports);
        assert!(t.tls.is_empty());
        assert!(ports.assigned_ports().is_empty(), "port rendu");
    }
}
