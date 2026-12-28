//! ruche-lien : identité des machines d'un cluster et échanges chiffrés
//! entre elles, sur le port 443 à côté des sites.
//!
//! Chaque machine a une clé Ed25519 qui ne la quitte jamais. Le registre du
//! cluster dit quelles clés sont admises ; aucun certificat n'expire.
#![forbid(unsafe_code)]

mod appel;
mod carte;
mod fil;
mod identite;
mod lien;
pub mod tls;
mod trame;

pub use appel::{Attente, Flux, Service, TlsMachine, repond, surveiller};
pub use carte::{Carte, completer, completer_port};
pub use fil::Fil;
pub use identite::{Annuaire, ClePublique, Identite, Machine, Role};
pub use lien::{Arrivee, Lien, Presence};
pub use trame::MAX_CORPS;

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
    /// La machine demandée n'est pas reliée en ce moment.
    #[error("machine injoignable")]
    Absente,
    /// Pas de réponse à temps, ou lien coupé avant : l'appel a pu aboutir.
    #[error("pas de réponse de l'autre machine")]
    SansReponse,
    /// L'autre machine a répondu non.
    #[error("{0}")]
    Refus(String),
    /// Message trop gros pour un appel.
    #[error("message de {0} octets : 8 Mio au plus")]
    TropGros(usize),
}
