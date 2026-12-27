//! ruche-lien : identité des machines d'un cluster et échanges chiffrés
//! entre elles, sur le port 443 à côté des sites.
//!
//! Chaque machine a une clé Ed25519 qui ne la quitte jamais. Le registre du
//! cluster dit quelles clés sont admises ; aucun certificat n'expire.
#![forbid(unsafe_code)]

mod identite;
pub mod tls;

pub use identite::{Annuaire, ClePublique, Identite, Machine, Role};

/// Erreur du lien entre machines.
#[derive(Debug, thiserror::Error)]
pub enum LienError {
    /// Clé d'identité illisible ou impossible à créer.
    #[error("identité de la machine ({chemin}) : {cause}")]
    Identite {
        /// Fichier.
        chemin: String,
        /// Cause.
        cause: String,
    },
    /// Configuration TLS impossible.
    #[error("TLS entre machines : {0}")]
    Tls(String),
}
