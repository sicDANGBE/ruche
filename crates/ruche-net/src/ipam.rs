//! Adresses : un /24 par projet dans 10.88.0.0/16, `.1` pour la passerelle.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

use ruche_core::NamespacePath;
use serde::{Deserialize, Serialize};

use crate::NetError;

/// Réseau d'un projet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectNet {
    /// Nom du pont (`rb-<hachage>`, 15 caractères au plus).
    pub bridge: String,
    /// Adresse du réseau.
    pub subnet: Ipv4Addr,
    /// Longueur du préfixe (24).
    pub prefix: u8,
    /// Passerelle (pont, DNS, proxy de sortie).
    pub gateway: Ipv4Addr,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Project {
    octet: u8,
    /// instance → dernier octet
    instances: BTreeMap<String, u8>,
}

/// Allocation des sous-réseaux et adresses ; sérialisable pour être gardée dans l'état.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ipam {
    projects: BTreeMap<String, Project>,
}

/// Nom de pont stable pour un projet.
pub fn bridge_name(ns: &NamespacePath) -> String {
    let h = blake3::hash(ns.to_string().as_bytes());
    format!("rb-{}", &hex::encode(h.as_bytes())[..8])
}

fn net_of(ns: &NamespacePath, octet: u8) -> ProjectNet {
    ProjectNet {
        bridge: bridge_name(ns),
        subnet: Ipv4Addr::new(10, 88, octet, 0),
        prefix: 24,
        gateway: Ipv4Addr::new(10, 88, octet, 1),
    }
}

impl Ipam {
    /// Réseau du projet, attribué au premier appel.
    pub fn project(&mut self, ns: &NamespacePath) -> Result<ProjectNet, NetError> {
        let key = ns.to_string();
        if let Some(p) = self.projects.get(&key) {
            return Ok(net_of(ns, p.octet));
        }
        let used: Vec<u8> = self.projects.values().map(|p| p.octet).collect();
        let octet = (1..=255u8)
            .find(|o| !used.contains(o))
            .ok_or_else(|| NetError::Exhausted("sous-réseau /24 dans 10.88.0.0/16".into()))?;
        self.projects.insert(
            key,
            Project {
                octet,
                instances: BTreeMap::new(),
            },
        );
        Ok(net_of(ns, octet))
    }

    /// Vrai si chaque projet a son réseau, et chaque instance son adresse.
    pub fn coherent(&self) -> bool {
        let uniques = |o: Vec<u8>| o.iter().collect::<BTreeSet<_>>().len() == o.len();
        let projets = self.projects.values();
        uniques(projets.clone().map(|p| p.octet).collect())
            && projets.clone().all(|p| {
                let ici = p.instances.values();
                p.octet > 0
                    && uniques(ici.clone().copied().collect())
                    && ici.clone().all(|o| (2..=254).contains(o))
            })
    }

    /// Réseau d'un projet déjà connu.
    pub fn get(&self, ns: &NamespacePath) -> Option<ProjectNet> {
        self.projects
            .get(&ns.to_string())
            .map(|p| net_of(ns, p.octet))
    }

    /// Ponts de tous les projets connus.
    pub fn bridges(&self) -> Vec<String> {
        let names = self.projects.keys();
        names
            .filter_map(|k| Some(bridge_name(&k.parse().ok()?)))
            .collect()
    }

    /// Libère le sous-réseau d'un projet supprimé.
    pub fn release_project(&mut self, ns: &NamespacePath) {
        self.projects.remove(&ns.to_string());
    }

    /// Adresse d'une instance (`.2` à `.254`), attribuée au premier appel.
    pub fn instance(&mut self, ns: &NamespacePath, id: &str) -> Result<Ipv4Addr, NetError> {
        let net = self.project(ns)?;
        let p = self
            .projects
            .get_mut(&ns.to_string())
            .expect("créé ci-dessus");
        if let Some(o) = p.instances.get(id) {
            return Ok(Ipv4Addr::new(10, 88, p.octet, *o));
        }
        let used: Vec<u8> = p.instances.values().copied().collect();
        let o = (2..=254u8)
            .find(|o| !used.contains(o))
            .ok_or_else(|| NetError::Exhausted(format!("adresse dans {}/24", net.subnet)))?;
        p.instances.insert(id.to_string(), o);
        Ok(Ipv4Addr::new(10, 88, p.octet, o))
    }

    /// Libère, dans tous les projets, les adresses dont l'identifiant convient.
    pub fn release_where(&mut self, f: impl Fn(&str) -> bool) {
        for p in self.projects.values_mut() {
            p.instances.retain(|id, _| !f(id));
        }
    }

    /// Libère l'adresse d'une instance.
    pub fn release_instance(&mut self, ns: &NamespacePath, id: &str) {
        if let Some(p) = self.projects.get_mut(&ns.to_string()) {
            p.instances.remove(id);
        }
    }
}
