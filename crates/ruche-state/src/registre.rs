//! Registre du cluster : machines admises, rôles, ordre de reprise.

use ruche_core::Name;
use ruche_lien::{Annuaire, ClePublique, Machine, Role};
use serde::{Deserialize, Serialize};

use crate::store::{Command, Store};

/// Blob qui porte le registre.
const BLOB: &str = "cluster/registre";

/// Machines du cluster. En JSON dans l'état : un champ ajouté plus tard ne
/// rend pas l'ancien illisible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registre {
    /// Machine qui a créé le cluster ; ses services n'ont pas de `node`.
    pub fondateur: u64,
    /// Augmente quand le cluster est recréé après la perte d'une majorité.
    pub generation: u64,
    /// Augmente à chaque changement.
    pub revision: u64,
    /// Prochain numéro : jamais réutilisé, même après une exclusion.
    pub suivant: u64,
    /// Maître choisi, puis ceux qui prennent la suite.
    pub ordre: Vec<u64>,
    /// Machines admises.
    pub machines: Vec<Machine>,
}

impl Registre {
    /// Cluster d'une seule machine.
    pub fn nouveau(nom: Name, cle: ClePublique, adresses: Vec<String>) -> Self {
        Registre {
            fondateur: 1,
            generation: 1,
            revision: 1,
            suivant: 2,
            ordre: vec![1],
            machines: vec![Machine {
                id: 1,
                nom,
                cle,
                role: Role::Confiance,
                adresses,
            }],
        }
    }

    /// Registre rangé dans l'état ; `None` si la machine est seule.
    pub fn lire(store: &Store) -> Option<Self> {
        serde_json::from_slice(store.blob(BLOB)?).ok()
    }

    /// Écriture qui range ce registre dans l'état.
    pub fn ecriture(&self) -> Command {
        Command::PutBlob {
            key: BLOB.into(),
            value: serde_json::to_vec(self).unwrap_or_default(),
        }
    }

    /// Écriture qui rend la machine seule.
    pub fn oubli() -> Command {
        Command::PutBlob {
            key: BLOB.into(),
            value: Vec::new(),
        }
    }

    /// Machine de ce nom.
    pub fn nommee(&self, nom: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.nom.as_str() == nom)
    }

    /// Machine de ce numéro.
    pub fn numero(&self, id: u64) -> Option<&Machine> {
        self.machines.iter().find(|m| m.id == id)
    }

    /// Inscrit une machine et rend son numéro. Un témoin passe après toutes
    /// les machines de confiance dans l'ordre de reprise.
    pub fn ajouter(
        &mut self,
        nom: Name,
        cle: ClePublique,
        role: Role,
        adresses: Vec<String>,
    ) -> u64 {
        let id = self.suivant;
        self.suivant += 1;
        self.revision += 1;
        let temoin = |i: &u64| self.numero(*i).is_some_and(|m| m.role == Role::Temoin);
        let place = match role {
            Role::Temoin => self.ordre.len(),
            Role::Confiance => self
                .ordre
                .iter()
                .position(temoin)
                .unwrap_or(self.ordre.len()),
        };
        self.ordre.insert(place, id);
        self.machines.push(Machine {
            id,
            nom,
            cle,
            role,
            adresses,
        });
        id
    }

    /// Retire une machine : sa clé n'ouvre plus rien.
    pub fn retirer(&mut self, id: u64) {
        self.revision += 1;
        self.ordre.retain(|i| *i != id);
        self.machines.retain(|m| m.id != id);
    }
}

impl Annuaire for Registre {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.machines.iter().find(|m| m.cle == *cle).cloned()
    }
    fn toutes(&self) -> Vec<Machine> {
        self.machines.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> Name {
        s.parse().unwrap()
    }
    fn k(b: u8) -> ClePublique {
        ClePublique::depuis([b; 32])
    }

    #[test]
    fn witnesses_come_last_and_numbers_are_never_reused() {
        let mut r = Registre::nouveau(n("dsm01"), k(1), vec![]);
        let vps = r.ajouter(n("ionos"), k(2), Role::Temoin, vec![]);
        let pc = r.ajouter(n("pc"), k(3), Role::Confiance, vec![]);
        assert_eq!((vps, pc), (2, 3));
        assert_eq!(r.ordre, [1, 3, 2]);
        r.retirer(pc);
        assert_eq!(r.ordre, [1, 2]);
        assert!(r.par_cle(&k(3)).is_none());
        assert_eq!(r.ajouter(n("pc"), k(4), Role::Confiance, vec![]), 4);
        assert_eq!(r.revision, 5);
    }

    #[test]
    fn registry_survives_the_state() {
        let mut s = Store::new(crate::Bus::new(4));
        assert_eq!(Registre::lire(&s), None);
        let r = Registre::nouveau(n("dsm01"), k(1), vec!["a:443".into()]);
        s.apply(r.ecriture());
        assert_eq!(Registre::lire(&s), Some(r));
        s.apply(Registre::oubli());
        assert_eq!(Registre::lire(&s), None);
    }
}
