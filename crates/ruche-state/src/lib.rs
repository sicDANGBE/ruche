//! État de Ruche : magasin en mémoire, bus d'événements, consensus Raft.
//!
//! L'état vit en mémoire et sert toutes les lectures. Seuls le journal Raft
//! et les instantanés touchent le disque.
#![forbid(unsafe_code)]

mod bus;
mod raft;
mod store;

pub use bus::{Bus, Event, NamespaceFilter, Subscription};
pub use raft::{DiskStats, NoNetwork, Options, StateError, StateNode, TypeConfig};
pub use store::{Applied, Command, Snapshot, Store, Versioned, VolumeKey};
