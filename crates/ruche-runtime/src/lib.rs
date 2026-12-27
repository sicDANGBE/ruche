//! Runtime de Ruche : prérequis du système, conteneurs durcis (runtime
//! maison : namespaces, pivot_root, capacités, seccomp, Landlock), cgroups v2.
//!
//! Le code `unsafe` se limite à `fork` dans l'assistant de lancement (processus
//! à un seul fil), à `mount_setattr` (absent de rustix), aux ioctl fscrypt, aux quotas
//! et à un appel `keyctl` de la sonde de test, chacun justifié.
#![deny(unsafe_code)]

mod cgroup;
mod container;
pub mod debug;
mod error;
mod exec;
pub mod execwatch;
mod garde;
mod instance;
pub mod journal;
mod landlock;
pub mod prereq;
pub mod probe;
pub mod quota;
pub mod rootfs;
pub mod seccomp;
pub mod spec;
pub mod volume;

pub use container::run_main;
pub use error::RuntimeError;
pub use exec::{Input, Program, exec_main};
pub use garde::{Garde, garde_main};
pub use instance::{InstanceStatus, Runtime};
