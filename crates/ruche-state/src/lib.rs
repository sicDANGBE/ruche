//! État de Ruche : magasin en mémoire, bus d'événements, consensus Raft.
//!
//! L'état vit en mémoire et sert toutes les lectures. Seuls le journal Raft
//! et les instantanés touchent le disque.
#![forbid(unsafe_code)]

mod bus;
pub mod depot;
pub mod ensemble;
mod export;
pub mod historique;
mod local;
mod niveau;
mod noeud;
mod pairs;
mod placement;
pub mod quota;
mod raft;
mod registre;
pub mod restes;
mod signe;
mod store;

pub use bus::{Bus, Event, NamespaceFilter, Subscription};
pub use local::Local;
pub use niveau::{Annonce, NIVEAU, PLANCHER, TropTot};
pub use noeud::{DiskStats, Forme, Lecture, Options, StateError, StateNode, Vue};
pub use pairs::{MESSAGES, Pairs};
pub use placement::{Place, Placement, choisie, machine};
pub use raft::TypeConfig;
pub use registre::Registre;
pub use signe::Refus;
pub use store::{Applied, Command, Snapshot, Store, Versioned, VolumeKey};
