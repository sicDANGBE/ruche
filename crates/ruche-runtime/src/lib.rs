//! Runtime de Ruche : prérequis du système, conteneurs durcis (runtime
//! maison : namespaces, pivot_root, capacités, seccomp, Landlock), cgroups v2.
//!
//! Le code `unsafe` se limite à `fork` dans l'assistant de lancement (processus
//! à un seul fil), à `mount_setattr` et `ioprio_set` (absents de rustix), aux ioctl
//! fscrypt, aux quotas, aux descripteurs confiés à tokio et à un appel `keyctl` de la sonde de test, chacun justifié.
#![deny(unsafe_code)]

mod cgroup;
pub mod coffre;
mod container;
pub mod debug;
mod error;
mod exec;
pub mod execwatch;
mod garde;
pub mod groupe;
mod instance;
pub mod journal;
mod landlock;
pub mod minuterie;
pub mod montages;
pub mod prereq;
pub mod probe;
pub mod quota;
pub mod rootfs;
pub mod seccomp;
pub mod spec;
pub mod volume;

/// Marque tout descripteur au-delà de la sortie d'erreur « à ne pas transmettre »
/// au prochain programme lancé.
pub fn descripteurs_prives() -> std::io::Result<()> {
    // SAFETY: ne touche à aucune mémoire, et ne ferme rien.
    #[allow(unsafe_code)]
    let r = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    match r {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub use container::run_main;
pub use error::RuntimeError;
pub use exec::{Export, Input, Program, exec_main};
pub use garde::{Garde, garde_main};
pub use instance::{InstanceStatus, Runtime};
