//! ruche-reconcile : boucle de réconciliation, sondes et jetons d'isolement.
#![deny(unsafe_code)]

pub mod fencing;
pub mod plan;
pub mod probe;
mod reconciler;
mod taches;

pub use plan::InstanceState;
pub use reconciler::{
    Added, DRAIN_PAUSE, Driver, Fencer, ProbeFuture, Reconciler, RuntimeState, STOP_GRACE,
    SecretError, Secrets, ServiceStatus, config_hash, instance_prefix, service_prefix, task_prefix,
};
pub use taches::Taches;
