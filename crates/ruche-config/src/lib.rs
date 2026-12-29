//! Lecture des fichiers d'objets Ruche (TOML), diagnostics style compilateur,
//! validation et migration des versions d'API.
#![forbid(unsafe_code)]

mod depuis;
mod diag;
mod horaire;
pub mod matrice;
mod migrate;
pub mod niveau;
mod objects;
mod parse;
pub mod schema;
mod validate;

pub use depuis::{inline_files, inline_with};
pub use diag::{Diagnostic, Severity, SourceMap};
pub use horaire::{Horaire, Jour, Quand, fuseau_connu};
pub use migrate::{Migration, migrations};
pub use objects::*;
pub use parse::{MAX_DEPTH, RawDocument, SUPPORTED_APIS, parse_document};
pub use validate::{CONFIG_MAX, CodedError, ImageError, Loaded, load, parse_duration, tmpfs_path};
