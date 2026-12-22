//! Débogage vu du nœud.

use ruche_api::{Debugger, Running};
use ruche_core::{Name, NamespacePath};

use crate::driver::RuntimeDriver;

/// Débogage des instances de ce nœud.
#[derive(Debug)]
pub struct NodeDebugger(pub RuntimeDriver);

impl Debugger for NodeDebugger {
    fn running(&self, ns: &NamespacePath, service: &Name) -> Vec<Running> {
        self.0.running(ns, service)
    }
}
