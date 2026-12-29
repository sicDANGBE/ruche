//! ruche-image : tirage d'images OCI depuis les registres autorisés,
//! vérification des empreintes et magasin de couches adressé par empreinte.
//!
//! Aucune dépendance à OpenSSL : le client registre est écrit sur hyper +
//! rustls (fournisseur `ring`).
#![forbid(unsafe_code)]

mod allow;
mod compte;
mod error;
mod extract;
mod faits;
mod harden;
mod place;
mod profil;
mod pull;
mod sauvegarde;
mod sbom;
mod store;

pub use allow::registry_allowed;
pub use compte::{Account, account};
pub use error::ImageError;
pub use faits::{LayerFacts, SecretHit};
pub use harden::{Change, HardenOptions, LABEL_SOURCE, harden, plan};
pub use place::Place;
pub use profil::{Detail, LABEL_TMPFS, LABEL_VOLUMES, Rule, Status, Verdict, check, declared};
pub use pull::{Etiquette, Puller, empreinte, ensure, ensure_facts, garder_archives, presente};
pub use sauvegarde::{Incomplete, Locales, Reprises, completer};
pub use sbom::{Sbom, generate};
pub use store::{ImageConfig, ImageStore, Keep, RootfsLayers, Swept};

/// Registre des images faites sur ce nœud par `ruche harden`, jamais tiré.
pub const LOCAL: &str = "local";

/// Vérifie qu'une empreinte est de la forme `sha256:<64 hex minuscules>` et
/// renvoie la partie hexadécimale.
pub(crate) fn digest_hex(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hex)
}
