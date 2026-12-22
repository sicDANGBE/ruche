//! Exploitation vue du nœud : état des services, journaux, relances.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use ruche_api::{LogFile, Operator, ServiceView};
use ruche_core::{Name, NamespacePath};
use ruche_reconcile::{InstanceState, ServiceStatus};

use crate::driver::RuntimeDriver;

/// Partagé entre l'API et la boucle de réconciliation.
#[derive(Debug)]
pub struct NodeOperator {
    driver: RuntimeDriver,
    status: Mutex<BTreeMap<String, ServiceStatus>>,
    restarts: Mutex<BTreeSet<(NamespacePath, Name)>>,
}

impl NodeOperator {
    /// Sans état connu : la boucle le publie à son premier tour.
    pub fn new(driver: RuntimeDriver) -> Self {
        NodeOperator {
            driver,
            status: Mutex::default(),
            restarts: Mutex::default(),
        }
    }

    /// Publie l'état des services.
    pub fn publish(&self, status: BTreeMap<String, ServiceStatus>) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// Relances demandées depuis le dernier tour.
    pub fn take_restarts(&self) -> BTreeSet<(NamespacePath, Name)> {
        std::mem::take(&mut *self.restarts.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn word(s: InstanceState) -> &'static str {
    match s {
        InstanceState::Creating => "création",
        InstanceState::Starting => "démarrage",
        InstanceState::Ready => "prête",
        InstanceState::Unhealthy => "malsaine",
        InstanceState::Stopping => "arrêt en cours",
        InstanceState::Stopped => "arrêtée",
        InstanceState::Unknown => "inconnu",
    }
}

impl Operator for NodeOperator {
    fn services(&self) -> Option<BTreeMap<String, ServiceView>> {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let view = |s: &ServiceStatus| ServiceView {
            instances: s
                .instances
                .iter()
                .map(|(id, s)| (id.clone(), word(*s).to_owned()))
                .collect(),
            ready: s.ready.len(),
            message: s.message.clone(),
        };
        Some(status.iter().map(|(k, s)| (k.clone(), view(s))).collect())
    }

    fn logs(&self, ns: &NamespacePath, service: &Name) -> Vec<LogFile> {
        self.driver.logs(ns, service)
    }

    fn previous_log(&self, ns: &NamespacePath, service: &Name) -> Option<LogFile> {
        self.driver.previous_log(ns, service)
    }

    fn restart(&self, ns: &NamespacePath, service: &Name) {
        let mut r = self.restarts.lock().unwrap_or_else(|e| e.into_inner());
        r.insert((ns.clone(), service.clone()));
    }
}
