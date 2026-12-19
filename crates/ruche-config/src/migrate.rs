//! Conversions entre versions d'API.

use crate::Diagnostic;

/// Conversion d'un document d'une version d'API à la suivante.
pub trait Migration: Sync {
    /// Version d'origine, par exemple `ruche/v1`.
    fn from(&self) -> &'static str;
    /// Version produite.
    fn to(&self) -> &'static str;
    /// Réécrit le document en place, en gardant les commentaires.
    fn apply(&self, doc: &mut toml_edit::DocumentMut) -> Result<(), Box<Diagnostic>>;
}

/// Toutes les migrations connues, dans l'ordre. Vide tant que seule `ruche/v1` existe.
pub fn migrations() -> &'static [&'static dyn Migration] {
    &[]
}
