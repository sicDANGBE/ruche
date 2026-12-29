//! Plage de ports du cluster : 30000–30299 par défaut.
//! 30000–30009 sont réservés au cluster (API, Raft, est-ouest, WireGuard) ;
//! 30010–30299 servent aux portes `tls` sur port dédié.

use std::collections::{BTreeMap, BTreeSet};

use ruche_config::ObjectKey;
use ruche_core::NamespacePath;
use serde::{Deserialize, Serialize};

use crate::NetError;

/// Ports réservés au cluster en tête de plage.
pub const CLUSTER_PORTS: u16 = 10;

/// Plage de ports et attributions aux portes `tls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRange {
    /// Premier port.
    pub start: u16,
    /// Nombre de ports.
    pub len: u16,
    /// porte (`kind/ns/nom`) → port.
    assigned: BTreeMap<String, u16>,
}

impl Default for PortRange {
    fn default() -> Self {
        Self {
            start: 30000,
            len: 300,
            assigned: BTreeMap::new(),
        }
    }
}

impl PortRange {
    /// Dernier port de la plage.
    pub fn end(&self) -> u16 {
        self.start + self.len - 1
    }

    /// Port d'une porte `tls`, attribué au premier appel si chaque namespace de
    /// `quotas` a encore de la place, projets compris.
    pub fn allocate(
        &mut self,
        porte: &ObjectKey,
        quotas: &[(NamespacePath, usize)],
    ) -> Result<u16, NetError> {
        self.allocate_sauf(porte, quotas, &[])
    }

    /// Comme [`PortRange::allocate`], sans donner un de ces ports-là.
    pub fn allocate_sauf(
        &mut self,
        porte: &ObjectKey,
        quotas: &[(NamespacePath, usize)],
        evites: &[u16],
    ) -> Result<u16, NetError> {
        let key = porte.to_string();
        if let Some(p) = self.assigned.get(&key) {
            return Ok(*p);
        }
        for (ns, quota) in quotas {
            let prefix = format!("{}/{ns}/", porte.kind.as_str());
            let pris = self.assigned.keys().filter(|k| k.starts_with(&prefix));
            if pris.count() >= *quota {
                return Err(NetError::Quota {
                    namespace: ns.to_string(),
                    quota: *quota,
                });
            }
        }
        let used: Vec<u16> = self.assigned.values().copied().collect();
        let port = (self.start + CLUSTER_PORTS..=self.end())
            .find(|p| !used.contains(p) && !evites.contains(p))
            .ok_or_else(|| {
                NetError::Exhausted(format!("port dans {}–{}", self.start, self.end()))
            })?;
        self.assigned.insert(key, port);
        Ok(port)
    }

    /// Port déjà attribué à cette porte.
    pub fn port(&self, porte: &ObjectKey) -> Option<u16> {
        self.assigned.get(&porte.to_string()).copied()
    }

    /// Donne ce port à cette porte ; faux, sans rien changer, s'il est à une
    /// autre, ou réservé.
    pub fn fixer(&mut self, porte: &ObjectKey, port: u16) -> bool {
        let cle = porte.to_string();
        if !(self.start + CLUSTER_PORTS..=self.end()).contains(&port) {
            return false;
        }
        let libre = self.assigned.iter().all(|(k, p)| *p != port || *k == cle);
        if libre {
            self.assigned.insert(cle, port);
        }
        libre
    }

    /// Libère le port d'une porte supprimée.
    pub fn release(&mut self, porte: &ObjectKey) {
        self.assigned.remove(&porte.to_string());
    }

    /// Ne garde que les attributions dont la clé passe `keep` (portes supprimées).
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.assigned.retain(|k, _| keep(k));
    }

    /// Vrai si chaque porte a son port, dans la plage.
    pub fn coherent(&self) -> bool {
        let fin = u32::from(self.start) + u32::from(self.len);
        let uniques: BTreeSet<u16> = self.assigned.values().copied().collect();
        fin <= 1 << 16
            && uniques.len() == self.assigned.len()
            && uniques
                .iter()
                .all(|p| *p >= self.start && u32::from(*p) < fin)
    }

    /// Ports attribués.
    pub fn assigned_ports(&self) -> Vec<u16> {
        self.assigned.values().copied().collect()
    }
}

/// Nouvelle valeur de `net.ipv4.ip_local_reserved_ports` : l'existant, plus la plage.
pub fn reserved_ports_sysctl(existing: &str, range: &PortRange) -> String {
    let ours = format!("{}-{}", range.start, range.end());
    let mut parts: Vec<String> = existing
        .trim()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if !parts.contains(&ours) {
        parts.push(ours);
    }
    parts.join(",")
}
