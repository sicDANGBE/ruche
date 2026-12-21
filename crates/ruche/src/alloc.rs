//! Attributions propres au nœud : sous-réseaux, adresses et plages d'uid des
//! projets. Gardées dans l'état (blob) pour survivre aux redémarrages.

use std::collections::BTreeMap;

use ruche_core::NamespacePath;
use ruche_net::{Ipam, PortRange};
use ruche_runtime::spec::UidRange;
use ruche_state::Store;
use serde::{Deserialize, Serialize};

/// Clé du blob dans l'état.
pub const BLOB: &str = "node/1/alloc";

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
    /// Lit les attributions enregistrées (vides si absentes ou illisibles).
    pub fn load(store: &Store) -> Self {
        store
            .blob(BLOB)
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_default()
    }

    /// Octets à enregistrer.
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("sérialisation sans échec")
    }

    /// Plage d'uid du projet, attribuée au premier appel. La tranche 0
    /// (100 000–165 535) est laissée aux `subuid` habituels des utilisateurs.
    pub fn uid_range(&mut self, ns: &NamespacePath) -> UidRange {
        let key = ns.to_string();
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
    fn ipam_survives_round_trip() {
        let mut a = Alloc::default();
        let ip = a.ipam.instance(&ns("maison/site"), "web-1").unwrap();
        let mut back: Alloc = serde_json::from_slice(&a.to_bytes()).unwrap();
        assert_eq!(back.ipam.instance(&ns("maison/site"), "web-1").unwrap(), ip);
    }
}
