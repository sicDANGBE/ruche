//! Types partagés de Ruche : noms, chemins de namespace, quantités.
//!
//! Ce crate ne fait aucune entrée/sortie.
#![forbid(unsafe_code)]

mod name;
mod quantity;

pub use name::{Name, NameError, NamespacePath, PLATFORM};
pub use quantity::{Cpu, Memory, QuantityError};
