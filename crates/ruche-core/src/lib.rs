//! Types partagés de Ruche : noms, chemins de namespace, quantités.
//!
//! Ce crate ne fait aucune entrée/sortie.
#![forbid(unsafe_code)]

mod name;
mod quantity;
mod secret;
mod time;

pub use name::{Name, NameError, NamespacePath, PLATFORM};
pub use quantity::{Cpu, Memory, QuantityError, human};
pub use secret::{declared_secret, looks_secret};
pub use time::utc;
