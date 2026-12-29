//! Du contenu de l'état vers le proxy : contrôle des portes et envols à
//! l'`apply`, table de routage reconstruite à chaque tour.

use crate::coffre::s3::adresse_nue;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

use ruche_config::{
    Diagnostic, DisqueSpec, DroitSpec, EnvolSpec, Kind, Lieu, Listen, NamespaceSpec, Object,
    ObjectKey, PersonneSpec, PolicySpec, PorteSpec, RightName, SecretSpec, ServiceSpec, TlsVersion,
    Usage,
};
use ruche_core::NamespacePath;
use ruche_net::PortRange;
use ruche_proxy::cidr::Cidr;
use ruche_proxy::table::{EgressNamespace, EgressRule, HttpsRoute, TlsRoute};
use ruche_proxy::validate::{PorteContext, effective_domains, validate_envol, validate_porte};
use ruche_proxy::{ProxyError, RouteTable};
use ruche_state::quota::ports_permis;
use ruche_state::{Placement, Registre, Store};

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
/// cible existante, socle, disques de sauvegarde ; une envol n'élargit pas
/// celle de son parent, un namespace ne dépasse pas le quota de ports du sien.
/// Le nombre de ports se compte avec les autres quotas : `ruche_state::quota`.
pub fn check(store: &Store, obj: &Object) -> Vec<Diagnostic> {
    let r = match obj {
        Object::Porte(p) => {
            let chain = store.chain(&p.namespace);
            let refs: Vec<&NamespaceSpec> = chain.iter().collect();
            let domains = effective_domains(&refs);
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
        Object::Tache(t) => return debug_secrets(store, &t.programme),
        Object::Secret(s) => return used_secret(store, s),
        Object::Personne(p) => return same_person(store, p),
        Object::Droit(d) => return unknown_person(store, d),
        Object::Disque(d) => {
            let mut out = other_default(store, d);
            out.extend(shared_folder(store, d));
            out.extend(debug_key(store, d));
            return out;
        }
        Object::Policy(_) | Object::Config(_) | Object::Depot(_) => Ok(()),
    };
    let mut d: Vec<Diagnostic> = r.err().unwrap_or_default().into_iter().map(diag).collect();
    if let Object::Porte(p) = obj {
        d.extend(ailleurs(store, p));
    }
    d
}

/// Un nom ne se partage pas entre deux machines : celle qui reçoit le visiteur
/// lit le nom, pas le chemin.
fn ailleurs(store: &Store, p: &PorteSpec) -> Option<Diagnostic> {
    let r = Registre::lire(store)?;
    let ici = ruche_state::machine(store, &r, cible(store, p)?);
    let moi = |o: &PorteSpec| o.namespace == p.namespace && o.name == p.name;
    let hote = p.listen.host();
    let (autre, la) = ruche_api::nom_partage(store, &r, moi, hote, ici)?;
    let msg = format!(
        "« {hote} » est déjà servi par `{}`, sur « {la} » : une seule machine peut répondre à un nom",
        autre.target.service
    );
    let mut d = Diagnostic::error("R1528", msg);
    d.help = Some(format!(
        "mettez les deux services sur « {la} » (`node`), ou prenez un autre nom"
    ));
    Some(d)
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

/// Un uid, sur sa machine, et une clé désignent une seule personne : l'audit
/// doit dire qui.
fn same_person(store: &Store, p: &PersonneSpec) -> Vec<Diagnostic> {
    let r = Registre::lire(store);
    let place = match ruche_api::machine(r.as_ref(), p.node.as_ref()) {
        Ok(place) => place,
        Err(d) => return vec![*d],
    };
    let la = |o: &PersonneSpec| r.as_ref().and_then(|r| r.place(o.node.as_ref())) == place;
    let mut out = Vec::new();
    for o in people(store).into_iter().filter(|o| o.name != p.name) {
        if let Some(uid) = p.uid.filter(|_| o.uid == p.uid && la(&o)) {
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
    if p.robot {
        let droits = store.list(Kind::Droit, None).into_iter();
        out.extend(droits.filter_map(|v| match &v.value {
            Object::Droit(d) if d.person == p.name => trop_pour_un_robot(d),
            _ => None,
        }));
    }
    out
}

/// Sans code du téléphone, une clé volée ne doit pas pouvoir créer d'accès.
fn trop_pour_un_robot(d: &DroitSpec) -> Option<Diagnostic> {
    let r = d.rights.iter().find(|r| **r != RightName::Membre)?;
    let m = format!(
        "`{}` est un robot : le droit `{}` de `{}/{}` lui est interdit",
        d.person,
        r.as_str(),
        d.namespace,
        d.name
    );
    let mut diag = Diagnostic::error("R1106", m);
    diag.help = Some("un robot n'a que `membre`, dans les namespaces qu'il déploie".into());
    Some(diag)
}

fn unknown_person(store: &Store, d: &DroitSpec) -> Vec<Diagnostic> {
    if let Some(p) = people(store).iter().find(|p| p.name == d.person) {
        let trop = p.robot.then(|| trop_pour_un_robot(d)).flatten();
        return trop.into_iter().collect();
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

/// Un seul disque par défaut sur chaque machine : sinon, lequel prendre ? Un disque que
/// toutes joignent compte pour chacune.
fn other_default(store: &Store, d: &DisqueSpec) -> Vec<Diagnostic> {
    let machine = d.lieu.machine();
    let same = |o: &&DisqueSpec| {
        let m = o.lieu.machine();
        o.defaut && o.name != d.name && (m.is_none() || machine.is_none() || m == machine)
    };
    let Some(other) = disks(store).find(same).filter(|_| d.defaut) else {
        return vec![];
    };
    let message = match machine.or(other.lieu.machine()) {
        Some(m) => format!(
            "`{}` est déjà le disque par défaut de la machine `{m}`",
            other.name
        ),
        None => format!(
            "`{}` est déjà le disque par défaut de toutes les machines",
            other.name
        ),
    };
    let mut diag = Diagnostic::error("R1707", message);
    diag.help = Some(format!(
        "retirez `defaut = true` ici, ou d'abord sur `{}`",
        other.name
    ));
    vec![diag]
}

/// Où deux disques se rencontrent : l'un est dans le dossier de l'autre. Un nom et une
/// adresse du même serveur ne se reconnaissent pas.
fn meeting(a: &Lieu, b: &Lieu) -> Option<String> {
    match (a, b) {
        (
            Lieu::Vm { machine, dossier },
            Lieu::Vm {
                machine: m,
                dossier: other,
            },
        ) => {
            let (x, y) = (Path::new(dossier), Path::new(other));
            let meets = m == machine && (x.starts_with(y) || y.starts_with(x));
            meets.then(|| format!("`{other}`) sur `{machine}`"))
        }
        (
            Lieu::S3 {
                adresse,
                seau,
                prefixe,
                ..
            },
            Lieu::S3 {
                adresse: a,
                seau: s,
                prefixe: other,
                ..
            },
        ) => {
            let (x, y) = (Path::new(prefixe), Path::new(other));
            let meets = adresse_nue(a) == adresse_nue(adresse)
                && s == seau
                && (x.starts_with(y) || y.starts_with(x));
            meets.then(|| format!("`{other}`) dans le seau `{seau}`"))
        }
        (
            Lieu::Nfs { serveur, export },
            Lieu::Nfs {
                serveur: s,
                export: other,
            },
        ) => {
            let (x, y) = (Path::new(export), Path::new(other));
            let meets = s.eq_ignore_ascii_case(serveur) && (x.starts_with(y) || y.starts_with(x));
            meets.then(|| format!("`{other}`) sur `{serveur}`"))
        }
        _ => None,
    }
}

/// Deux disques au même endroit ont chacun leur dossier, l'un hors de l'autre.
fn shared_folder(store: &Store, d: &DisqueSpec) -> Vec<Diagnostic> {
    let others = disks(store).filter(|o| o.name != d.name);
    let clashes = others.filter_map(|o| Some((o, meeting(&d.lieu, &o.lieu)?)));
    clashes
        .map(|(o, ou)| {
            let ici = match &d.lieu {
                Lieu::Vm { dossier, .. } => dossier,
                Lieu::S3 { prefixe, .. } => prefixe,
                Lieu::Nfs { export, .. } => export,
            };
            let mut diag = Diagnostic::error(
                "R1710",
                format!(
                    "le dossier `{ici}` rencontre celui du disque `{}` ({ou}",
                    o.name
                ),
            );
            diag.help =
                Some("donnez à chaque disque son propre dossier, l'un hors de l'autre".into());
            diag
        })
        .collect()
}

/// La clé d'un stockage n'est pas remise aux sessions de débogage.
fn debug_key(store: &Store, d: &DisqueSpec) -> Vec<Diagnostic> {
    let Lieu::S3 { secret, .. } = &d.lieu else {
        return vec![];
    };
    let secrets = store.list(Kind::Secret, Some(&d.namespace));
    let debug = secrets.iter().any(|v| match &v.value {
        Object::Secret(x) => {
            x.namespace == d.namespace && x.name == *secret && x.usage == Usage::Debug
        }
        _ => false,
    });
    match debug {
        true => debug_only(format!("le secret `{secret}` est réservé au débogage")),
        false => vec![],
    }
}

fn debug_only(message: String) -> Vec<Diagnostic> {
    let mut d = Diagnostic::error("R0205", message);
    d.help = Some(
        "un secret `usage = \"debug\"` est remis aux sessions de débogage : créez un secret distinct".into(),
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
    let cle = |d: &&DisqueSpec| {
        d.namespace == s.namespace
            && matches!(&d.lieu, Lieu::S3 { secret, .. } if *secret == s.name)
    };
    if let Some(d) = disks(store).find(cle) {
        return debug_only(format!(
            "le disque `{}` se sert du secret `{}`",
            d.name, s.name
        ));
    }
    let mut tous = store.programmes(Some(&s.namespace));
    let sien = tous.find(|x| x.namespace == s.namespace && x.secrets().any(|n| *n == s.name));
    let Some(x) = sien else { return vec![] };
    let quoi = match store.cle_programme(&x.namespace, &x.name).map(|k| k.kind) {
        Some(Kind::Tache) => "la tâche",
        _ => "le service",
    };
    debug_only(format!(
        "{quoi} `{}` se sert du secret `{}`",
        x.name, s.name
    ))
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

fn cible<'a>(store: &'a Store, p: &PorteSpec) -> Option<&'a ServiceSpec> {
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: p.namespace.clone(),
        name: p.target.service.clone(),
    };
    match store.get(&cle).map(|v| &v.value) {
        Some(Object::Service(s)) => Some(s),
        _ => None,
    }
}

/// Porte dont cette machine fait tourner le service : vrai si c'est elle qui
/// répond, faux si une autre sert encore. `None` : la porte est ailleurs.
pub fn porte_ici(store: &Store, place: &Placement, p: &PorteSpec) -> Option<bool> {
    match cible(store, p) {
        Some(s) => place.lance(store, s).then(|| place.repond(store, s)),
        None => place.ici(None).then_some(true),
    }
}

/// Machines qui répondent derrière cette porte ; vide : celle-ci. `None` :
/// personne, ou on ne le sait pas encore.
fn machines(store: &Store, place: &Placement, p: &PorteSpec) -> Option<Vec<u64>> {
    if porte_ici(store, place, p) == Some(true) {
        return Some(vec![]);
    }
    Some(vec![place.sert(store, cible(store, p))?])
}

/// Ports des portes `tls` d'un cluster, les mêmes sur toutes les machines.
pub const PORTS: &str = "ports";

/// Ports communs, une fois écrits par le maître.
pub fn ports_communs(store: &Store) -> Option<PortRange> {
    serde_json::from_slice(store.blob(PORTS)?).ok()
}

/// Ports déjà pris dans le cluster où cette machine n'a pas pu entrer : ses
/// prochaines portes `tls` en reçoivent d'autres.
pub const EVITES: &str = "ports-evites";

fn evites(store: &Store) -> Vec<u16> {
    let b = store.blob(EVITES).unwrap_or_default();
    serde_json::from_slice(b).unwrap_or_default()
}

fn portes_tls(store: &Store) -> impl Iterator<Item = PorteSpec> {
    let toutes = portes(store, None).into_iter();
    toutes.filter(|p| matches!(p.listen, Listen::Tls { .. }))
}

/// Donne un port aux portes `tls` qui n'en ont pas, et rend ceux des portes
/// disparues. `None` : rien à changer.
pub fn attribuer(store: &Store, connus: PortRange) -> Option<PortRange> {
    let mut ports = connus.clone();
    let cles: Vec<ObjectKey> = portes_tls(store).map(|p| Object::Porte(p).key()).collect();
    ports.retain(|k| cles.iter().any(|c| c.to_string() == k));
    for c in &cles {
        // Refus de quota : dit par la table de la machine qui sert.
        let _ = ports.allocate(c, &ports_permis(store, &c.namespace));
    }
    let ecrits = ports_communs(store).is_some() || ports.assigned_ports().is_empty();
    (ports != connus || !ecrits).then_some(ports)
}

/// Table de routage. Attribue (et libère) les ports des portes `tls` dans
/// `ports` ; renvoie aussi les messages à journaliser (attribution, refus).
pub fn table(
    store: &Store,
    place: &Placement,
    live: &Live<'_>,
    ports: &mut PortRange,
) -> (RouteTable, Vec<String>) {
    let policy = policy(store);
    let mut t = RouteTable {
        tls_min: policy.tls_min,
        hsts: policy.hsts,
        rate_limit_per_ip: policy.rate_limit_per_ip,
        ..RouteTable::default()
    };
    let mut log = Vec::new();
    let known = ports.assigned_ports();
    match place {
        Placement::Seule => {
            let cles: Vec<String> = portes_tls(store)
                .map(|p| Object::Porte(p).key().to_string())
                .collect();
            ports.retain(|k| cles.iter().any(|x| x == k));
        }
        // Gardés ici aussi, pour le jour où elle quitte le cluster.
        _ => *ports = ports_communs(store).unwrap_or_else(|| ports.clone()),
    }
    let socle: Vec<Cidr> = policy
        .tcp_sources
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    for p in portes(store, None) {
        let Some(machines) = machines(store, place, &p) else {
            continue;
        };
        let up = match machines.is_empty() {
            true => upstreams(live, &p.namespace, p.target.service.as_str(), p.target.port),
            false => vec![],
        };
        match &p.listen {
            Listen::Https { host, path, http } => t.https.push(HttpsRoute {
                namespace: p.namespace.to_string(),
                host: host.to_ascii_lowercase(),
                path: path.clone(),
                http: *http,
                upstreams: up,
                machines,
            }),
            Listen::Tls {
                host,
                sources,
                client_cert,
            } => {
                let key = Object::Porte(p.clone()).key();
                let quota = ports_permis(store, &p.namespace);
                let port = match place {
                    Placement::Seule => ports.allocate_sauf(&key, &quota, &evites(store)),
                    _ => match (ports.port(&key), ports.clone().allocate(&key, &quota)) {
                        (Some(p), _) => Ok(p),
                        (None, Err(e)) => Err(e),
                        // Le maître ne l'a pas encore donné.
                        (None, Ok(_)) => continue,
                    },
                };
                match port {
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
                            machines,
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
    }

    /// Une équipe qui dépasse déjà, par exemple depuis une version où chaque
    /// projet comptait seul, garde ses ports. Elle n'en reçoit pas de plus.
    #[test]
    fn ports_in_use_survive_the_upgrade() {
        let boutique = SITE.replace("\"site\"", "\"boutique\"");
        let la = |n: &str| tls(n).replace("maison/site", "maison/boutique");
        let mut ports = PortRange::default();
        let live = Live {
            endpoints: &BTreeMap::new(),
            addr: &|_| None,
            subnets: &[],
            twins: &[],
        };
        let mut faire = |fichiers: &[&str]| {
            let mut tout = vec![NS, SITE, &boutique, POLICY];
            tout.extend(fichiers);
            let (t, log) = table(&store(&tout), &Placement::Seule, &live, &mut ports);
            let v: Vec<u16> = t.tls.iter().map(|r| r.port).collect();
            (v, log.iter().any(|l| l.contains("R0502")))
        };
        let (un, deux) = (tls("pg"), la("mq"));
        assert_eq!(faire(&[&un]), (vec![30010], false));
        assert_eq!(
            faire(&[&un, &deux]),
            (vec![30010], true),
            "un pour l'équipe"
        );
        assert_eq!(
            faire(&[&deux]),
            (vec![30010], false),
            "rendu à l'autre projet"
        );
        let cle = obj(&un).key();
        let large = "maison".parse().unwrap();
        ports.allocate(&cle, &[(large, 9)]).unwrap();
        let (t, log) = table(
            &store(&[NS, SITE, &boutique, POLICY, &un, &deux]),
            &Placement::Seule,
            &live,
            &mut ports,
        );
        assert_eq!((t.tls.len(), log.len()), (2, 0), "{log:?}");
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
    fn a_robot_is_refused_any_right_but_member() {
        let cle = ruche_core::CleAdmin::depuis([1; 32]);
        let personne = ALICE.replace("uid = 1001", &format!("cles = [\"{cle}\"]"));
        let robot = format!("{personne}robot = true\n");
        let droit = |l: &str| {
            format!(
                "api = \"ruche/v1\"\nkind = \"droit\"\nname = \"d\"\nnamespace = \"maison\"\npersonne = \"alice\"\ndroits = [{l}]\n"
            )
        };
        let s = store(&[NS, &robot]);
        assert!(check(&s, &obj(&droit("\"membre\""))).is_empty());
        for l in ["\"admin\"", "\"membre\", \"debug\"", "\"debug-tracer\""] {
            assert_eq!(codes(&check(&s, &obj(&droit(l)))), ["R1106"], "{l}");
        }
        // Dans l'autre ordre non plus.
        let s = store(&[NS, &personne, &droit("\"admin\"")]);
        assert_eq!(codes(&check(&s, &obj(&robot))), ["R1106"]);
    }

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

    fn s3(name: &str, prefixe: &str, defaut: bool) -> String {
        format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{name}\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"https://s3.example.org\"\nregion = \"r\"\nseau = \"copies\"\nprefixe = \"{prefixe}\"\nsecret = \"cle-s3\"\nusage = \"sauvegarde\"\ndefaut = {defaut}\n"
        )
    }

    /// Toutes les machines joignent un S3 : par défaut, il l'est pour chacune.
    #[test]
    fn a_shared_default_disk_is_the_only_one() {
        let (vm, loin) = (disque("coffre", "dsm01", true), s3("loin", "a", true));
        for (la, neuf) in [(&vm, &loin), (&loin, &vm), (&loin, &s3("b", "b", true))] {
            let d = check(&store(&[la]), &obj(neuf));
            assert_eq!(codes(&d), ["R1707"], "{neuf}");
        }
        let d = check(&store(&[&vm]), &obj(&s3("loin", "a", false)));
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn two_s3_disks_never_share_a_prefix() {
        let s = store(&[&s3("loin", "ruche/a", false)]);
        for refuse in ["ruche/a", "ruche/a/b", "ruche"] {
            let d = check(&s, &obj(&s3("autre", refuse, false)));
            assert_eq!(codes(&d), ["R1710"], "{refuse}");
        }
        // Une autre façon d'écrire la même adresse.
        for meme in ["https://s3.example.org:443", "https://S3.Example.org"] {
            let d = s3("autre", "ruche/a", false).replace("https://s3.example.org", meme);
            assert_eq!(codes(&check(&s, &obj(&d))), ["R1710"], "{meme}");
        }
        for permis in [
            s3("autre", "ruche/a", false).replace("example.org", "example.org:9000"),
            s3("autre", "ruche/ab", false),
            s3("autre", "ruche", false).replace("\"copies\"", "\"copies2\""),
            s3("loin", "ruche/a/b", false),
        ] {
            assert!(check(&s, &obj(&permis)).is_empty(), "{permis}");
        }
    }

    #[test]
    fn two_nfs_disks_never_share_an_export() {
        let nfs = |name: &str, serveur: &str, export: &str| {
            format!(
                "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{name}\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"{serveur}\"\nexport = \"{export}\"\nusage = \"sauvegarde\"\n"
            )
        };
        let s = store(&[&nfs("nas", "nas", "/copies/a")]);
        for refuse in ["/copies/a", "/copies/a/b", "/copies", "/"] {
            let d = check(&s, &obj(&nfs("autre", "nas", refuse)));
            assert_eq!(codes(&d), ["R1710"], "{refuse}");
        }
        let d = check(&s, &obj(&nfs("autre", "NAS", "/copies/a")));
        assert_eq!(codes(&d), ["R1710"]);
        for permis in [
            nfs("autre", "nas", "/copies/b"),
            nfs("autre", "nas2", "/copies/a"),
        ] {
            assert!(check(&s, &obj(&permis)).is_empty(), "{permis}");
        }
    }

    /// La clé du stockage n'est jamais remise à une session de débogage.
    #[test]
    fn storage_key_is_never_a_debug_secret() {
        let cle = |usage: &str| {
            format!(
                "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle-s3\"\nnamespace = \"plateforme\"\nvaleur = \"a:b\"\nusage = \"{usage}\"\n"
            )
        };
        let d = check(&store(&[&cle("debug")]), &obj(&s3("loin", "a", false)));
        assert_eq!(codes(&d), ["R0205"]);
        let s = store(&[&cle("service"), &s3("loin", "a", false)]);
        assert_eq!(codes(&check(&s, &obj(&cle("debug")))), ["R0205"]);
        assert!(check(&s, &obj(&cle("service"))).is_empty());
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
        let (t, _) = table(&s, &Placement::Seule, &live, &mut PortRange::default());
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
        let (t, log) = table(&s, &Placement::Seule, &live, &mut ports);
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
        // Refusée par un cluster qui a déjà ce port, elle en prend un autre.
        let mut evite = store(&[NS, SITE, POLICY, &web(), &tls("pg")]);
        evite.apply(Command::PutBlob {
            key: EVITES.into(),
            value: b"[30010,30011]".to_vec(),
        });
        let (t, _) = table(&evite, &Placement::Seule, &live, &mut PortRange::default());
        assert!(t.tls_route(30012).is_some());
        // Stable au tour suivant, sans nouveau message ; libéré à la suppression.
        let (_, log) = table(&s, &Placement::Seule, &live, &mut ports);
        assert!(log.is_empty(), "{log:?}");
        let s = store(&[NS, SITE, POLICY, &web()]);
        let (t, _) = table(&s, &Placement::Seule, &live, &mut ports);
        assert!(t.tls.is_empty());
        assert!(ports.assigned_ports().is_empty(), "port rendu");
    }

    #[test]
    fn porte_follows_its_service() {
        let k = |b| ruche_lien::ClePublique::depuis([b; 32]);
        let mut registre = ruche_state::Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        registre.ajouter(
            "pc".parse().unwrap(),
            k(2),
            ruche_lien::Role::Confiance,
            vec![],
        );
        let sur = |moi| Placement::Cluster {
            moi,
            registre: registre.clone(),
        };
        let live = Live {
            endpoints: &BTreeMap::new(),
            addr: &|_| None,
            subnets: &[],
            twins: &[],
        };
        let a_la_porte = |s: &Store, moi| {
            let (t, _) = table(s, &sur(moi), &live, &mut PortRange::default());
            t.ailleurs("www.example.org").is_empty()
        };
        let la_bas = web().replace("ports =", "node = \"pc\"\nports =");
        let mut s = store(&[NS, SITE, POLICY, &web(), &https("www.example.org")]);
        assert!(a_la_porte(&s, 1) && !a_la_porte(&s, 2));
        // La porte reste sur l'ancienne machine tant que la nouvelle démarre.
        let (ns, nom) = ("maison/site".parse().unwrap(), "web".parse().unwrap());
        s.apply(Command::quitter(&ns, &nom, 1, 2));
        s.apply(Command::Put(Box::new(obj(&la_bas))));
        assert!(a_la_porte(&s, 1) && !a_la_porte(&s, 2));
        s.apply(Command::arrive(&ns, &nom));
        assert!(!a_la_porte(&s, 1) && a_la_porte(&s, 2));
    }

    fn deux_machines(s: &mut Store) -> impl Fn(u64) -> Placement + use<> {
        let k = |b| ruche_lien::ClePublique::depuis([b; 32]);
        let mut r = ruche_state::Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        let role = ruche_lien::Role::Confiance;
        r.ajouter("pc".parse().unwrap(), k(2), role, vec![]);
        s.apply(r.ecriture());
        move |moi| Placement::Cluster {
            moi,
            registre: r.clone(),
        }
    }

    /// Le port d'une porte `tls` est donné par le maître, et le même partout ;
    /// celui d'avant le cluster est gardé.
    #[test]
    fn dedicated_ports_are_the_same_on_all_machines() {
        let ns = SITE.replace("ports_tcp = 1", "ports_tcp = 2");
        let plus = NS.replace("ports_tcp = 1", "ports_tcp = 2");
        let mut s = store(&[&plus, &ns, POLICY, &web(), &tls("pg")]);
        let live = Live {
            endpoints: &BTreeMap::new(),
            addr: &|_| None,
            subnets: &[],
            twins: &[],
        };
        let mut avant = PortRange::default();
        let cle = |n: &str| obj(&tls(n)).key();
        avant.allocate(&cle("vieux"), &[]).unwrap();
        assert_eq!(avant.allocate(&cle("pg"), &[]).unwrap(), 30011);
        let sur = deux_machines(&mut s);
        let vus = |s: &Store, moi, ports: &mut PortRange| -> Vec<(u16, bool)> {
            let (t, log) = table(s, &sur(moi), &live, ports);
            assert!(!log.iter().any(|l| l.contains("error")), "{log:?}");
            let v = t.tls.iter().map(|r| (r.port, r.machines.is_empty()));
            v.collect()
        };
        // Le maître n'a rien écrit : celle qui sert garde le sien, l'autre attend.
        assert_eq!(vus(&s, 1, &mut avant), [(30011, true)]);
        assert!(vus(&s, 2, &mut PortRange::default()).is_empty());
        let donner = |s: &mut Store, connus| {
            let value = serde_json::to_vec(&attribuer(s, connus)?).unwrap();
            let key = PORTS.to_owned();
            s.apply(Command::PutBlob { key, value });
            Some(())
        };
        assert!(donner(&mut s, avant.clone()).is_some());
        assert!(
            attribuer(&s, ports_communs(&s).unwrap()).is_none(),
            "stable"
        );
        s.apply(Command::Put(Box::new(obj(&tls("autre")))));
        let communs = ports_communs(&s).unwrap();
        assert!(donner(&mut s, communs).is_some());
        for moi in [1, 2] {
            let mut ici = PortRange::default();
            let mut v = vus(&s, moi, &mut ici);
            v.sort_unstable();
            assert_eq!(v, [(30010, moi == 1), (30011, moi == 1)]);
            assert_eq!(ici.port(&cle("pg")), Some(30011), "gardé pour plus tard");
        }
    }

    #[test]
    fn one_host_on_two_machines_is_refused() {
        let api = web()
            .replace("\"web\"", "\"api\"")
            .replace("ports =", "node = \"pc\"\nports =");
        let vers_api = |hote: &str| {
            https(hote)
                .replace("\"public\"", "\"api\"")
                .replace("\"/\"", "\"/api\"")
                .replace("\"web\"", "\"api\"")
        };
        let mut s = store(&[NS, SITE, POLICY, &web(), &api, &https("www.example.org")]);
        // Hors d'un cluster, `node` ne veut rien dire.
        assert!(check(&s, &obj(&vers_api("www.example.org"))).is_empty());
        let _ = deux_machines(&mut s);
        let d = check(&s, &obj(&vers_api("WWW.example.org")));
        assert!(codes(&d).contains(&"R1528"), "{d:?}");
        assert!(check(&s, &obj(&vers_api("api.example.org"))).is_empty());
        assert!(check(&s, &obj(&https("www.example.org"))).is_empty());
        // Le certificat d'une porte `tls` s'obtient par le même 443.
        let pg = tls("pg").replace("pg.example.org", "www.example.org");
        assert!(check(&s, &obj(&pg)).is_empty());
        let pg = pg.replace("\"web\"", "\"api\"");
        assert!(codes(&check(&s, &obj(&pg))).contains(&"R1528"));
    }
}
