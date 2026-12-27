//! Attributions propres au nœud : sous-réseaux, adresses et plages d'uid des
//! projets. Gardées dans l'état local pour survivre aux redémarrages.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use ruche_core::NamespacePath;
use ruche_net::{Ipam, NetError, PortRange, ProjectNet};
use ruche_runtime::spec::UidRange;
use ruche_state::Local;
use serde::{Deserialize, Serialize};

/// Clé dans l'état local.
const CLE: &str = "alloc";

/// Préfixe des sessions dans `slots` : `!` n'est permis dans aucun namespace.
const SESSION: &str = "!debug/";

/// Attributions du nœud.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alloc {
    /// Sous-réseaux et adresses.
    pub ipam: Ipam,
    /// Plage d'uid par projet (numéro de tranche, à partir de 1).
    slots: BTreeMap<String, u32>,
    /// Ports des portes `tls`.
    #[serde(default)]
    pub ports: PortRange,
}

impl Alloc {
    /// Lit les attributions enregistrées ; vides si absentes.
    pub fn load(local: &Local) -> std::io::Result<Self> {
        match local.lire(CLE)? {
            // Repartir de rien donnerait à un service l'uid d'un autre.
            Some(b) => Ok(serde_json::from_slice(&b)?),
            None => Ok(Self::default()),
        }
    }

    /// Les enregistre.
    pub fn save(&self, local: &Local) -> std::io::Result<()> {
        local.ecrire(CLE, &self.to_bytes())
    }

    fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("sérialisation sans échec")
    }

    /// Plage d'uid du projet, attribuée au premier appel. La tranche 0
    /// (100 000–165 535) est laissée aux `subuid` habituels des utilisateurs.
    pub fn uid_range(&mut self, ns: &NamespacePath) -> UidRange {
        self.slot(ns.to_string())
    }

    /// Plage propre à une session de débogage, à rendre avec
    /// [`Alloc::release_session`].
    pub fn session_range(&mut self, session: &str) -> UidRange {
        self.slot(format!("{SESSION}{session}"))
    }

    /// Adresse propre à une session en réseau jumeau, dans le projet `ns`.
    pub fn session_addr(
        &mut self,
        ns: &NamespacePath,
        session: &str,
    ) -> Result<(ProjectNet, Ipv4Addr), NetError> {
        let net = self.ipam.project(ns)?;
        let addr = self.ipam.instance(ns, &format!("{SESSION}{session}"))?;
        Ok((net, addr))
    }

    /// Rend la plage et l'adresse d'une session.
    pub fn release_session(&mut self, session: &str) {
        let key = format!("{SESSION}{session}");
        self.slots.remove(&key);
        self.ipam.release_where(|id| id == key);
    }

    /// Sessions qui tiennent encore une plage.
    pub fn sessions(&self) -> Vec<String> {
        let keys = self.slots.keys();
        keys.filter_map(|k| k.strip_prefix(SESSION).map(str::to_owned))
            .collect()
    }

    fn slot(&mut self, key: String) -> UidRange {
        if let Some(s) = self.slots.get(&key) {
            return UidRange::for_slot(*s);
        }
        let mut used: Vec<u32> = self.slots.values().copied().collect();
        used.sort_unstable();
        let slot = (1..).find(|s| used.binary_search(s).is_err()).unwrap_or(1);
        self.slots.insert(key, slot);
        UidRange::for_slot(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(s: &str) -> NamespacePath {
        s.parse().unwrap()
    }

    #[test]
    fn uid_ranges_are_stable_distinct_and_skip_slot_zero() {
        let mut a = Alloc::default();
        let x = a.uid_range(&ns("maison/site"));
        let y = a.uid_range(&ns("maison/base"));
        assert_eq!(x, UidRange::for_slot(1));
        assert_eq!(y, UidRange::for_slot(2));
        assert_eq!(a.uid_range(&ns("maison/site")), x, "stable");
        let back: Alloc = serde_json::from_slice(&a.to_bytes()).unwrap();
        assert_eq!(back, a, "aller-retour");
    }

    #[test]
    fn uid_range_differs_from_app_and_is_returned() {
        let mut a = Alloc::default();
        let app = a.uid_range(&ns("debug/s1"));
        let s = a.session_range("s1");
        assert_ne!(s, app);
        assert_ne!(a.session_range("s2"), s, "une par session");
        a.release_session("s1");
        assert_eq!(a.session_range("s3"), s, "rendue puis reprise");
        assert_eq!(a.sessions(), ["s2", "s3"]);
        assert_eq!(a.uid_range(&ns("debug/s1")), app, "application intacte");
    }

    #[test]
    fn twin_address_is_its_own_and_returned() {
        let mut a = Alloc::default();
        let p = ns("maison/site");
        let app = a.ipam.instance(&p, "web-1").unwrap();
        let (net, twin) = a.session_addr(&p, "s1").unwrap();
        assert_ne!(twin, app);
        assert_eq!(net, a.ipam.project(&p).unwrap());
        assert_eq!(a.session_addr(&p, "s1").unwrap().1, twin);
        a.release_session("s1");
        assert_eq!(a.session_addr(&p, "s2").unwrap().1, twin, "reprise");
        assert_eq!(a.ipam.instance(&p, "web-1").unwrap(), app);
    }

    #[test]
    fn ipam_survives_round_trip() {
        let mut a = Alloc::default();
        let ip = a.ipam.instance(&ns("maison/site"), "web-1").unwrap();
        let mut back: Alloc = serde_json::from_slice(&a.to_bytes()).unwrap();
        assert_eq!(back.ipam.instance(&ns("maison/site"), "web-1").unwrap(), ip);
    }
}
