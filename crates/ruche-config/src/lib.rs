//! Lecture des fichiers d'objets Ruche (TOML), diagnostics style compilateur,
//! validation et migration des versions d'API.
#![forbid(unsafe_code)]

mod diag;
pub mod matrice;
mod migrate;
pub mod niveau;
mod objects;
mod parse;
pub mod schema;
mod validate;

pub use diag::{Diagnostic, Severity, SourceMap};
pub use migrate::{Migration, migrations};
pub use objects::*;
pub use parse::{MAX_DEPTH, RawDocument, SUPPORTED_APIS, parse_document};
pub use validate::{CodedError, ImageError, Loaded, load, parse_duration, tmpfs_path};
