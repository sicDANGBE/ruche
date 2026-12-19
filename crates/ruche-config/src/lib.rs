//! Lecture des fichiers d'objets Ruche (TOML), diagnostics style compilateur,
//! validation et migration des versions d'API.
#![forbid(unsafe_code)]

mod diag;
mod parse;

pub use diag::{Diagnostic, Severity, SourceMap};
pub use parse::{MAX_DEPTH, RawDocument, SUPPORTED_APIS, parse_document};
