//! Passages : de quoi joindre, depuis un projet, un service qui n'est pas sur
//! son pont. Il tourne sur une autre machine, ou une équipe l'exporte à ses
//! projets.
//!
//! Une adresse par projet et par service, jamais par machine : elle ne change
//! pas quand le service déménage, et la copie qui répond est choisie à chaque
//! connexion.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use ruche_config::{Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_state::{Placement, Store};
use serde::{Deserialize, Serialize};

/// Service vu d'un projet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cible {
    /// Projet qui demande.
    pub pour: NamespacePath,
    /// Namespace du service.
    pub ns: NamespacePath,
    /// Service.
    pub nom: Name,
}

impl Cible {
    /// Nom du passage dans les attributions du projet qui demande.
    pub fn id(&self) -> String {
        format!("{}/{}", self.ns, self.nom)
    }
}

impl fmt::Display for Cible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{} depuis {}", self.ns, self.nom, self.pour)
    }
}

fn services(etat: &Store) -> impl Iterator<Item = &ServiceSpec> {
    let tous = etat.list(Kind::Service, None).into_iter();
    tous.filter_map(|v| match &v.value {
        Object::Service(s) => Some(s),
        _ => None,
    })
}

/// Passages dont `projets` ont besoin sur cette machine, avec leurs ports ;
/// sans port, le service n'en déclare aucun. `None` : la copie de l'état ne le
/// dit pas encore.
pub fn voulus(
    etat: &Store,
    place: &Placement,
    projets: &[NamespacePath],
) -> Option<BTreeMap<Cible, BTreeSet<u16>>> {
    if matches!(place, Placement::Inconnu) {
        return None;
    }
    let mut tous = BTreeMap::new();
    for s in services(etat) {
        let ici = place.repond(etat, s);
        for pour in projets {
            if ruche_authz::can_reach(pour, s) && !(ici && s.namespace == *pour) {
                let c = Cible {
                    pour: pour.clone(),
                    ns: s.namespace.clone(),
                    nom: s.name.clone(),
                };
                tous.insert(c, s.ports.iter().copied().collect());
            }
        }
    }
    Some(tous)
}

/// Le service, si `c` peut le joindre sur ce port. `de` : la machine qui le
/// demande pour ce projet, dont elle doit faire tourner un service.
pub fn permis<'a>(
    etat: &'a Store,
    place: &Placement,
    de: Option<u64>,
    c: &Cible,
    port: u16,
) -> Result<&'a ServiceSpec, String> {
    let cle = ObjectKey {
        kind: Kind::Service,
        namespace: c.ns.clone(),
        name: c.nom.clone(),
    };
    let Some(Object::Service(s)) = etat.get(&cle).map(|v| &v.value) else {
        return Err("ce service n'existe pas".into());
    };
    if !ruche_authz::can_reach(&c.pour, s) {
        return Err("ce projet n'y a pas droit".into());
    }
    if !s.ports.contains(&port) {
        return Err(format!("le port {port} n'est pas dans ses `ports`"));
    }
    if let Some(de) = de {
        let la = |s: &ServiceSpec| {
            let p = place.de(etat, s);
            p.is_some_and(|p| p.machine == Some(de) || p.quitte == Some(de))
        };
        if !services(etat).any(|s| s.namespace == c.pour && la(s)) {
            return Err("la machine qui demande ne fait rien tourner de ce projet".into());
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruche_lien::{ClePublique, Role};
    use ruche_state::{Command, Registre};

    fn ns(s: &str) -> NamespacePath {
        s.parse().unwrap()
    }

    fn cible(pour: &str, service: &str) -> Cible {
        let (n, nom) = service.rsplit_once('/').unwrap();
        Cible {
            pour: ns(pour),
            ns: ns(n),
            nom: nom.parse().unwrap(),
        }
    }

    fn service(chemin: &str, plus: &str) -> Object {
        let c = cible("maison/web", chemin);
        let t = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{}\"\nnamespace = \"{}\"\n{plus}\n\
             [image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n\
             [probe]\ntcp = true\nport = 80\n",
            c.nom,
            c.ns,
            "0".repeat(64)
        );
        ruche_config::load(std::path::Path::new("t.toml"), &t)
            .unwrap()
            .object
    }

    /// `pc` fait tourner `maison/web/site` et l'équipe exporte `maison/cache`.
    fn etat() -> Store {
        let mut s = Store::new(ruche_state::Bus::new(16));
        for o in [
            service("maison/web/site", "node = \"pc\""),
            service("maison/web/base", "ports = [5432]"),
            service("maison/web/muet", ""),
            service("maison/cache", "export = true\nports = [6379, 6380]"),
            service("maison/prive", "ports = [1]"),
            service("maison/autre/base", "ports = [5432]"),
        ] {
            s.apply(Command::Put(Box::new(o)));
        }
        s
    }

    fn sur(moi: u64) -> Placement {
        let k = |b| ClePublique::depuis([b; 32]);
        let mut registre = Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
        registre.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
        Placement::Cluster { moi, registre }
    }

    #[test]
    fn a_project_gets_a_passage_to_what_is_not_on_its_bridge() {
        let e = etat();
        let vus = |p: &Placement| -> Vec<(String, Vec<u16>)> {
            let v = voulus(&e, p, &[ns("maison/web")]).unwrap().into_iter();
            v.map(|(c, p)| (c.id(), p.into_iter().collect())).collect()
        };
        let cache = ("maison/cache".to_owned(), vec![6379, 6380]);
        // Une seule machine : les ponts des projets ne se joignent pas.
        assert_eq!(vus(&Placement::Seule), std::slice::from_ref(&cache));
        assert_eq!(
            vus(&sur(1)),
            [cache.clone(), ("maison/web/site".into(), vec![])]
        );
        assert_eq!(
            vus(&sur(2)),
            [
                cache,
                ("maison/web/base".into(), vec![5432]),
                ("maison/web/muet".into(), vec![])
            ]
        );
        assert_eq!(voulus(&e, &Placement::Inconnu, &[ns("maison/web")]), None);
        assert!(voulus(&e, &sur(2), &[]).unwrap().is_empty());
    }

    #[test]
    fn the_machine_of_the_service_checks_who_asks() {
        let e = etat();
        let dit = |de, pour, service, port| {
            let r = permis(&e, &sur(1), de, &cible(pour, service), port);
            r.err().unwrap_or_default()
        };
        // `pc` (2) fait tourner `maison/web/site`.
        assert_eq!(dit(Some(2), "maison/web", "maison/web/base", 5432), "");
        assert_eq!(dit(Some(2), "maison/web", "maison/cache", 6380), "");
        for (de, pour, service, port, raison) in [
            (Some(2), "maison/web", "maison/web/base", 22, "`ports`"),
            (Some(2), "maison/web", "maison/web/rien", 22, "n'existe pas"),
            (Some(2), "maison/web", "maison/prive", 1, "pas droit"),
            (
                Some(2),
                "maison/web",
                "maison/autre/base",
                5432,
                "pas droit",
            ),
            // Rien de ce projet sur `pc` : une machine piratée ne se fait pas
            // passer pour lui.
            (
                Some(2),
                "maison/autre",
                "maison/autre/base",
                5432,
                "ne fait rien",
            ),
            (
                Some(3),
                "maison/web",
                "maison/web/base",
                5432,
                "ne fait rien",
            ),
        ] {
            let d = dit(de, pour, service, port);
            assert!(d.contains(raison), "{service} : {d}");
        }
        assert_eq!(dit(None, "maison/autre", "maison/autre/base", 5432), "");
    }
}
