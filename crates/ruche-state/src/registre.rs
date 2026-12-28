//! Registre du cluster : machines admises, rôles, ordre de reprise.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use ruche_core::Name;
use ruche_lien::{Annuaire, ClePublique, Machine, Role};
use serde::{Deserialize, Serialize};

use crate::signe;
use crate::store::{Command, Store};

/// Blob qui porte le registre.
const BLOB: &str = "cluster/registre";

/// Machines du cluster. En JSON dans l'état : un champ ajouté plus tard ne
/// rend pas l'ancien illisible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registre {
    /// Machine qui a créé le cluster ; ses services n'ont pas de `node`.
    pub fondateur: u64,
    /// Plus grande quand le cluster est recréé ; 0 : registre provisoire.
    pub generation: u64,
    /// Augmente à chaque changement.
    pub revision: u64,
    /// Prochain numéro : jamais réutilisé, même après une exclusion.
    pub suivant: u64,
    /// Maître choisi, puis ceux qui prennent la suite.
    pub ordre: Vec<u64>,
    /// Machines admises.
    pub machines: Vec<Machine>,
    /// Machines qui reçoivent les autres sur un port réservé, en plus du 443.
    #[serde(default)]
    pub ports: BTreeMap<u64, u16>,
    /// Machines exposées sur Internet, et les répartiteurs de charge devant
    /// chacune ; `None` : jamais choisi, toutes le sont.
    #[serde(default)]
    pub entrees: Option<BTreeMap<u64, Vec<IpAddr>>>,
    /// Machines où Ruche ne place rien de lui-même.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sans_auto: BTreeSet<u64>,
}

impl Registre {
    /// Cluster d'une seule machine.
    pub fn nouveau(nom: Name, cle: ClePublique, adresses: Vec<String>) -> Self {
        Registre {
            fondateur: 1,
            generation: maintenant(),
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
            ports: BTreeMap::new(),
            entrees: None,
            sans_auto: BTreeSet::new(),
        }
    }

    /// Registre d'une machine qui attend d'être inscrite : elle n'y connaît
    /// que sa marraine, qui lui enverra le vrai.
    pub fn provisoire(
        moi: (Name, ClePublique),
        marraine: (Name, ClePublique),
        adresses: Vec<String>,
    ) -> Self {
        let mut r = Self::nouveau(marraine.0, marraine.1, adresses);
        r.ajouter(moi.0, moi.1, Role::Temoin, Vec::new());
        r.generation = 0;
        r.revision = 0;
        r
    }

    /// Vrai tant que la marraine n'a pas envoyé le vrai registre.
    pub fn attend(&self) -> bool {
        self.generation == 0
    }

    /// Passe devant tous les registres déjà donnés par cette machine.
    pub fn avancer(&mut self) {
        self.generation = maintenant().max(self.generation + 1);
        self.revision += 1;
    }

    /// Registre rangé dans l'état ; `None` si la machine est seule.
    pub fn lire(store: &Store) -> Option<Self> {
        serde_json::from_slice(store.blob(BLOB)?).ok()
    }

    /// Le registre que porte ce blob, s'il en porte un.
    pub(crate) fn du_blob(cle: &str, valeur: &[u8]) -> Option<Self> {
        (cle == BLOB).then(|| serde_json::from_slice(valeur).ok())?
    }

    /// Écriture qui range ce registre dans l'état.
    pub fn ecriture(&self) -> Command {
        Command::PutBlob {
            key: BLOB.into(),
            value: serde_json::to_vec(self).unwrap_or_default(),
        }
    }

    /// Écriture qui range ce registre, puis n'admet que des ordres signés.
    pub fn fondation(&self) -> Command {
        let registre = serde_json::to_vec(self).unwrap_or_default();
        Command::PutBlobs(vec![(BLOB.into(), registre), signe::activer(true)])
    }

    /// Vrai si `store` n'admet que des ordres signés.
    pub fn signe(store: &Store) -> bool {
        signe::actif(store)
    }

    /// Écriture qui rend la machine seule.
    pub fn oubli() -> Command {
        Command::PutBlobs(vec![(BLOB.into(), Vec::new()), signe::activer(false)])
    }

    /// Machine de ce nom.
    pub fn nommee(&self, nom: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.nom.as_str() == nom)
    }

    /// Machine de ce numéro.
    pub fn numero(&self, id: u64) -> Option<&Machine> {
        self.machines.iter().find(|m| m.id == id)
    }

    /// Vrai si cette machine est un témoin.
    pub fn temoin(&self, id: u64) -> bool {
        self.numero(id).is_some_and(|m| m.role == Role::Temoin)
    }

    /// Machine où se trouve ce qui en nomme une, ou n'en nomme pas ; `None` :
    /// elle n'est plus dans le cluster.
    pub fn place(&self, node: Option<&Name>) -> Option<u64> {
        match node {
            Some(n) => self.nommee(n.as_str()).map(|m| m.id),
            None => Some(self.fondateur),
        }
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
        let temoin = |i: &u64| self.temoin(*i);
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

    /// Vrai si une machine de confiance vient en premier, comme tout ordre doit
    /// l'être : un témoin n'est jamais le maître choisi.
    fn ordre_tenable(&self) -> bool {
        let premiere = self.ordre.first().and_then(|i| self.numero(*i));
        premiere.is_some_and(|m| m.role == Role::Confiance)
    }

    /// Change l'ordre de reprise, maître d'abord ; faux, sans rien changer, si
    /// ce n'est pas un ordre de toutes les machines, ou si un témoin est en
    /// tête.
    pub fn ordonner(&mut self, ordre: &[u64]) -> bool {
        let trie = |o: &[u64]| {
            let mut o = o.to_vec();
            o.sort_unstable();
            o
        };
        let ancien = std::mem::replace(&mut self.ordre, ordre.to_vec());
        if trie(&ancien) != trie(ordre) || !self.ordre_tenable() {
            self.ordre = ancien;
            return false;
        }
        self.revision += u64::from(self.ordre != ancien);
        true
    }

    /// Change le rôle d'une machine ; faux, sans rien changer, s'il ne resterait
    /// pas de machine de confiance en tête de l'ordre.
    pub fn nommer(&mut self, id: u64, role: Role) -> bool {
        let mut essai = self.clone();
        let Some(m) = essai.machines.iter_mut().find(|m| m.id == id) else {
            return false;
        };
        if m.role == role {
            return true;
        }
        m.role = role;
        if !essai.ordre_tenable() {
            return false;
        }
        essai.revision += 1;
        *self = essai;
        true
    }

    /// Retire une machine : sa clé n'ouvre plus rien.
    pub fn retirer(&mut self, id: u64) {
        self.revision += 1;
        self.ordre.retain(|i| *i != id);
        self.machines.retain(|m| m.id != id);
        self.ports.remove(&id);
        self.sans_auto.remove(&id);
        if let Some(e) = &mut self.entrees {
            e.remove(&id);
        }
    }

    /// Répartiteurs devant une machine exposée ; `None` : elle est cachée.
    pub fn entree(&self, id: u64) -> Option<Vec<IpAddr>> {
        match &self.entrees {
            None => Some(Vec::new()),
            Some(e) => e.get(&id).cloned(),
        }
    }

    /// Expose une machine, derrière ces répartiteurs, ou la cache (`None`) ;
    /// faux si c'est déjà le cas. Les autres restent comme elles sont, et une
    /// machine inscrite ensuite sera cachée.
    pub fn exposer(&mut self, id: u64, entree: Option<Vec<IpAddr>>) -> bool {
        let entree = entree.map(|mut r| {
            r.iter_mut().for_each(|ip| *ip = ip.to_canonical());
            r.sort_unstable();
            r.dedup();
            r
        });
        if self.entree(id) == entree {
            return false;
        }
        let toutes = self.machines.iter().map(|m| (m.id, Vec::new()));
        let choisies = self.entrees.get_or_insert_with(|| toutes.collect());
        match entree {
            Some(r) => choisies.insert(id, r),
            None => choisies.remove(&id),
        };
        self.revision += 1;
        true
    }

    /// Laisse Ruche placer des services sur cette machine, ou non ; faux si
    /// c'est déjà le cas.
    pub fn laisser_placer(&mut self, id: u64, oui: bool) -> bool {
        let change = match oui {
            true => self.sans_auto.remove(&id),
            false => self.sans_auto.insert(id),
        };
        self.revision += u64::from(change);
        change
    }

    /// Change les adresses d'une machine ; faux si rien ne change. Un port
    /// réservé est gardé.
    pub fn adresser(&mut self, id: u64, adresses: &[String]) -> bool {
        let port = self.ports.get(&id).copied();
        let mut essai = self.clone();
        let Some(m) = essai.machines.iter_mut().find(|m| m.id == id) else {
            return false;
        };
        m.adresses = adresses.to_vec();
        if port.is_some() {
            essai.reserver(id, port);
        }
        if essai.machines == self.machines {
            return false;
        }
        essai.revision = self.revision + 1;
        *self = essai;
        true
    }

    /// Donne à une machine un port réservé aux autres machines, ou le retire.
    /// Ses adresses gardent le 443 en secours, essayé après.
    pub fn reserver(&mut self, id: u64, port: Option<u16>) {
        let ancien = match port {
            Some(p) => self.ports.insert(id, p),
            None => self.ports.remove(&id),
        };
        let Some(m) = self.machines.iter_mut().find(|m| m.id == id) else {
            return;
        };
        self.revision += 1;
        let hote = |a: &str| a.rsplit_once(':').map(|(h, _)| h.to_string());
        if let Some(a) = ancien {
            let fin = format!(":{a}");
            m.adresses.retain(|x| !x.ends_with(&fin));
        }
        if let Some(p) = port {
            let mut hotes: Vec<String> = Vec::new();
            for h in m.adresses.iter().filter_map(|a| hote(a)) {
                if !hotes.contains(&h) {
                    hotes.push(h);
                }
            }
            let mut neuves: Vec<String> = hotes.iter().map(|h| format!("{h}:{p}")).collect();
            m.adresses.retain(|a| !neuves.contains(a));
            neuves.append(&mut m.adresses);
            m.adresses = neuves;
        }
    }
}

/// Heure de création : un cluster recréé par la même machine l'emporte sur
/// l'ancien.
fn maintenant() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_secs().max(1))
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
    fn every_machine_is_an_entrance_until_one_is_hidden() {
        let mut r = Registre::nouveau(n("dsm01"), k(1), vec![]);
        let vps = r.ajouter(n("ionos"), k(2), Role::Temoin, vec![]);
        assert_eq!((r.entree(1), r.entree(vps)), (Some(vec![]), Some(vec![])));
        let avant = r.clone();
        assert!(!r.exposer(vps, Some(vec![])), "déjà exposée");
        assert_eq!(r, avant);
        // Exposer l'une ne cache pas les autres.
        let lb: IpAddr = "10.0.0.5".parse().unwrap();
        let lb6: IpAddr = "::ffff:10.0.0.5".parse().unwrap();
        assert!(r.exposer(vps, Some(vec![lb6, lb])));
        assert_eq!((r.entree(1), r.entree(vps)), (Some(vec![]), Some(vec![lb])));
        assert!(r.exposer(1, None) && !r.exposer(1, None));
        assert_eq!(r.revision, avant.revision + 2);
        // Le choix est fait : une nouvelle machine ne s'expose pas seule.
        let pc = r.ajouter(n("pc"), k(3), Role::Confiance, vec![]);
        assert_eq!((r.entree(1), r.entree(pc)), (None, None));
        r.retirer(vps);
        assert_eq!(r.entree(vps), None);
        // Un registre d'avant ce réglage.
        let mut ancien = serde_json::to_value(&avant).unwrap();
        ancien.as_object_mut().unwrap().remove("entrees");
        assert_eq!(serde_json::from_value::<Registre>(ancien).unwrap(), avant);
    }

    #[test]
    fn reserved_port_comes_first_and_443_stays() {
        let mut r = Registre::nouveau(
            n("a"),
            k(1),
            vec!["x.test:443".into(), "10.0.0.1:443".into()],
        );
        r.reserver(1, Some(30001));
        let deux = [
            "x.test:30001",
            "10.0.0.1:30001",
            "x.test:443",
            "10.0.0.1:443",
        ];
        assert_eq!(r.machines[0].adresses, deux);
        r.reserver(1, Some(30002));
        assert_eq!(r.machines[0].adresses[0], "x.test:30002");
        assert_eq!(r.machines[0].adresses.len(), 4);
        r.reserver(1, None);
        assert_eq!(r.machines[0].adresses, deux[2..]);
        assert!(r.ports.is_empty());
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
