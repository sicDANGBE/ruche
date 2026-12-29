//! Types partagés de Ruche : noms, chemins de namespace, quantités.
//!
//! Ce crate ne fait aucune entrée/sortie.
#![forbid(unsafe_code)]

mod cle;
mod cle_ssh;
mod name;
mod quantity;
mod secret;
mod tache;
mod time;

pub use cle::{CleAdmin, CleError};
pub use cle_ssh::{CleSsh, CleSshError, champ_ssh};
pub use name::{Name, NameError, NamespacePath, PLATFORM};
pub use quantity::{Cpu, Memory, QuantityError, cores, human};
pub use secret::{declared_secret, looks_secret};
pub use tache::{EnCours, EtatTache, Issue, Resultat};
pub use time::utc;
