//! Ce qu'un namespace promet, face à ce qui lui est accordé.
//!
//! Une seule fonction compte, pour les envois, `ruche start`, `ruche quota` et
//! les avertissements. Un envoi compare l'état d'avant à celui d'après : seul
//! ce qui augmente un total déjà trop grand est refusé.

use std::collections::BTreeSet;

use ruche_config::{Kind, Listen, NamespaceSpec, Object, PorteSpec, Quota, ServiceSpec};
use ruche_core::NamespacePath;

use crate::Store;

/// Ce que promettent un namespace et tout ce qu'il contient.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Compte {
    /// Octets de mémoire, services arrêtés exclus.
    pub memoire: u64,
    /// Octets des volumes : taille déclarée, et ceux qu'un service a laissés.
    pub disque: u64,
    /// Projets déclarés, ou qui ont un service ou une tâche.
    pub projets: u32,
    /// Portes `tls`, une par port dédié.
    pub ports: u32,
}

/// Ce qui se compte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ressource {
    /// Mémoire déclarée.
    Memoire,
    /// Volumes déclarés et laissés.
    Disque,
    /// Nombre de projets.
    Projets,
    /// Ports dédiés aux portes `tls` (`ports_tcp`).
    Ports,
}

/// Un total qui augmente au-delà de ce qui est accordé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Depassement {
    /// Équipe ou projet dont le quota est dépassé.
    pub ns: NamespacePath,
    /// Ce qui manque.
    pub ressource: Ressource,
    /// Le quota.
    pub accorde: u64,
    /// Total avant le changement.
    pub avant: u64,
    /// Total avec lui.
    pub apres: u64,
}

/// Mémoire que ce programme peut demander, tous conteneurs et toutes copies compris.
pub fn memoire(s: &ServiceSpec) -> u64 {
    s.pod_memory().0.saturating_mul(s.copies.into())
}

/// Total de `ns` et de ce qu'il contient.
pub fn compter(s: &Store, ns: &NamespacePath) -> Compte {
    let marche = |p: &&ServiceSpec| !s.arrete_partout(&p.namespace, &p.name);
    let memoire = s.programmes(Some(ns)).filter(marche).map(memoire);
    let declares = s.programmes(Some(ns)).flat_map(|p| p.volumes.values());
    let declares = declares.map(|v| v.size.map_or(0, |m| m.0));
    let laisses = crate::restes::restes(s, Some(ns)).into_iter();
    let disque = declares.chain(laisses.map(|(_, r)| r.taille));
    let objets = |kind| s.list(kind, Some(ns)).into_iter().map(|v| &v.value);
    // Un projet non déclaré où tourne quelque chose prend un réseau comme un autre.
    let declares = objets(Kind::Namespace).filter_map(|o| match o {
        Object::Namespace(n) => Some(&n.path),
        _ => None,
    });
    let habites = s.programmes(Some(ns)).map(|p| &p.namespace);
    let projets: BTreeSet<_> = declares
        .chain(habites)
        .filter(|p| p.parent().as_ref() == Some(ns))
        .collect();
    let ports = portes_tls(s, Some(ns)).count();
    Compte {
        memoire: memoire.fold(0, u64::saturating_add),
        disque: disque.fold(0, u64::saturating_add),
        projets: u32::try_from(projets.len()).unwrap_or(u32::MAX),
        ports: u32::try_from(ports).unwrap_or(u32::MAX),
    }
}

/// Chaque ressource limitée par ce quota : accordé, promis.
pub fn limites(q: &Quota, c: &Compte) -> Vec<(Ressource, u64, u64)> {
    let memoire = q.memory.map(|m| (Ressource::Memoire, m.0, c.memoire));
    let disque = q.disque.map(|m| (Ressource::Disque, m.0, c.disque));
    let projets = q
        .projets
        .map(|n| (Ressource::Projets, n.into(), c.projets.into()));
    memoire.into_iter().chain(disque).chain(projets).collect()
}

/// Namespaces qui ont un quota.
fn avec_quota(s: &Store) -> impl Iterator<Item = (&NamespaceSpec, &Quota)> {
    let tous = s.list(Kind::Namespace, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Namespace(n) => Some((n, n.quota.as_ref()?)),
        _ => None,
    })
}

/// Mémoire qui reste à promettre, par namespace qui en a un quota.
pub fn libres(s: &Store) -> Vec<(NamespacePath, u64)> {
    let limites = avec_quota(s).filter_map(|(n, q)| Some((&n.path, q.memory?.0)));
    limites
        .map(|(ns, m)| (ns.clone(), m.saturating_sub(compter(s, ns).memoire)))
        .collect()
}

/// Ce que le passage d'`avant` à `apres` fait dépasser, selon les quotas
/// d'`apres`. Vide si rien ne dépasse, ou si rien n'augmente.
pub fn controler(avant: &Store, apres: &Store) -> Vec<Depassement> {
    let mut out = vec![];
    for (n, q) in avec_quota(apres) {
        let anciens = limites(q, &compter(avant, &n.path));
        let nouveaux = limites(q, &compter(apres, &n.path));
        for ((ressource, accorde, apres), (_, _, avant)) in nouveaux.into_iter().zip(anciens) {
            if apres > accorde && apres > avant {
                out.push(Depassement {
                    ns: n.path.clone(),
                    ressource,
                    accorde,
                    avant,
                    apres,
                });
            }
        }
    }
    for ns in avec_ports(apres) {
        let accorde = match ports_permis(apres, &ns).into_iter().find(|(n, _)| *n == ns) {
            Some((_, n)) => n as u64,
            None => continue,
        };
        let [avant, apres] = [avant, apres].map(|s| u64::from(compter(s, &ns).ports));
        if apres > accorde && apres > avant {
            out.push(Depassement {
                ns,
                ressource: Ressource::Ports,
                accorde,
                avant,
                apres,
            });
        }
    }
    out
}

fn portes_tls<'a>(
    s: &'a Store,
    ns: Option<&NamespacePath>,
) -> impl Iterator<Item = &'a PorteSpec> + use<'a> {
    let toutes = s.list(Kind::Porte, ns).into_iter();
    toutes.filter_map(|v| match &v.value {
        Object::Porte(p) if matches!(p.listen, Listen::Tls { .. }) => Some(p),
        _ => None,
    })
}

/// Namespaces où il y a des portes `tls`, et leurs équipes.
fn avec_ports(s: &Store) -> BTreeSet<NamespacePath> {
    let siens = portes_tls(s, None).map(|p| p.namespace.clone());
    let siens: BTreeSet<_> = siens.collect();
    let equipes = siens.iter().filter_map(NamespacePath::parent);
    let equipes: Vec<_> = equipes.filter(|p| !p.is_platform()).collect();
    siens.into_iter().chain(equipes).collect()
}

/// Ports dédiés permis à un projet et à son équipe. Un projet non déclaré n'en
/// a aucun.
pub fn ports_permis(s: &Store, ns: &NamespacePath) -> Vec<(NamespacePath, usize)> {
    let chaine = s.chain(ns).into_iter();
    let mut permis: Vec<_> = chaine
        .map(|n| (n.path, usize::from(n.tcp_port_quota)))
        .collect();
    if permis.iter().all(|(n, _)| n != ns) {
        permis.push((ns.clone(), 0));
    }
    permis
}

/// Vrai si ce namespace ou son équipe a un quota de disque.
pub fn disque_limite(s: &Store, ns: &NamespacePath) -> bool {
    let quotas = s.chain(ns).into_iter().filter_map(|n| n.quota);
    quotas.into_iter().any(|q| q.disque.is_some())
}

/// Ce namespace ou son équipe a-t-il un quota ?
pub fn sous_quota(s: &Store, ns: &NamespacePath) -> bool {
    s.chain(ns).iter().any(|n| n.quota.is_some())
}
