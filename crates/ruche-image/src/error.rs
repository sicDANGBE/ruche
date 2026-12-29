//! Erreurs du tirage d'images, avec codes stables.

use std::path::PathBuf;

use ruche_core::human;

/// Erreur de tirage ou de magasin d'images.
#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    /// Registre absent de la liste autorisée.
    #[error(
        "le registre « {registry} » n'est pas autorisé pour ce namespace (autorisés : {allowed})"
    )]
    RegistryNotAllowed {
        /// Registre demandé.
        registry: String,
        /// Liste effective, jointe par des virgules (ou « aucun »).
        allowed: String,
    },
    /// Contenu reçu dont l'empreinte ne correspond pas.
    #[error("empreinte incorrecte pour {what} : attendu {expected}, reçu {actual}")]
    DigestMismatch {
        /// Objet concerné.
        what: String,
        /// Empreinte attendue.
        expected: String,
        /// Empreinte calculée.
        actual: String,
    },
    /// Chemin qui sortirait du dossier de la couche.
    #[error("chemin dangereux dans la couche {layer} : {path}")]
    PathTraversal {
        /// Empreinte de la couche.
        layer: String,
        /// Chemin fautif.
        path: String,
    },
    /// Erreur réseau ou HTTP avec le registre.
    #[error("registre {registry} : {message}")]
    Registry {
        /// Registre.
        registry: String,
        /// Détail.
        message: String,
    },
    /// Format non pris en charge.
    #[error("non pris en charge : {0}")]
    Unsupported(String),
    /// Aucune variante pour la plateforme courante.
    #[error("l'index {digest} n'a pas de variante linux/{arch}")]
    NoPlatform {
        /// Index.
        digest: String,
        /// Architecture cherchée.
        arch: String,
    },
    /// Couche mal formée.
    #[error("couche {layer} invalide : {message}")]
    InvalidLayer {
        /// Empreinte de la couche.
        layer: String,
        /// Détail.
        message: String,
    },
    /// Erreur d'entrée-sortie dans le magasin.
    #[error("magasin d'images, {path} : {source}")]
    Io {
        /// Fichier concerné.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// Objet plus gros qu'annoncé ou que la limite.
    #[error("{what} dépasse {limit} octets")]
    TooLarge {
        /// Objet concerné.
        what: String,
        /// Limite.
        limit: u64,
    },
    /// L'image prendrait la place promise à des volumes.
    #[error(
        "pas assez de place pour l'image {image} : il lui faut au moins {}, et {} sont libres sans toucher à la place promise aux volumes",
        human(*.besoin),
        human(*.libre)
    )]
    NoRoom {
        /// Image refusée.
        image: String,
        /// Ce qu'elle demande, au moins.
        besoin: u64,
        /// Ce qu'elle pouvait prendre.
        libre: u64,
    },
    /// Image durcie pour un autre namespace.
    #[error("{0} : cette image locale a été faite pour un autre namespace")]
    LocalForbidden(String),
    /// Image locale que ce nœud n'a pas.
    #[error("{0} : image locale absente de ce nœud")]
    LocalMissing(String),
    /// Images d'une sauvegarde abîmées ou incomplètes.
    #[error("images sauvegardées illisibles : {0} ; aucune n'a été reprise")]
    Sauvegarde(String),
    /// Référence d'image invalide.
    #[error("référence d'image invalide : {0}")]
    InvalidReference(String),
}

impl ImageError {
    /// Code stable affiché à l'utilisateur.
    pub fn code(&self) -> &'static str {
        match self {
            Self::RegistryNotAllowed { .. } => "R0300",
            Self::DigestMismatch { .. } => "R0301",
            Self::PathTraversal { .. } => "R0302",
            Self::Registry { .. } => "R0303",
            Self::Unsupported(_) => "R0304",
            Self::NoPlatform { .. } => "R0305",
            Self::InvalidLayer { .. } => "R0306",
            Self::Io { .. } => "R0307",
            Self::TooLarge { .. } => "R0308",
            Self::InvalidReference(_) => "R0309",
            Self::NoRoom { .. } => "R0838",
            Self::LocalForbidden(_) => "R0830",
            Self::LocalMissing(_) => "R0831",
            Self::Sauvegarde(_) => "R0833",
        }
    }

    /// Conseil pour corriger.
    pub fn help(&self) -> Option<&'static str> {
        match self {
            Self::RegistryNotAllowed { .. } => Some(
                "ajoutez le registre à `registres` du namespace d'équipe, ou utilisez une image d'un registre autorisé",
            ),
            Self::DigestMismatch { .. } => Some(
                "le registre a servi un contenu différent de l'empreinte demandée : ne réessayez pas sans comprendre pourquoi",
            ),
            Self::PathTraversal { .. } => {
                Some("cette image est refusée : elle tente d'écrire hors de sa couche")
            }
            Self::Unsupported(_) => {
                Some("reconstruisez l'image avec des couches tar+gzip (format OCI ou Docker v2)")
            }
            Self::NoRoom { .. } => Some(
                "prenez une image plus petite, effacez un volume laissé par un ancien service (`ruche volume`), ou agrandissez le disque de Ruche",
            ),
            Self::LocalForbidden(_) => {
                Some("lancez `ruche harden` sur l'image d'origine avec `-n` et ce namespace")
            }
            Self::LocalMissing(_) => Some(
                "relancez `ruche harden` sur l'image d'origine avec les mêmes options : l'empreinte sera la même",
            ),
            Self::Sauvegarde(_) => Some("essayez une copie plus ancienne, ou l'autre disque"),
            _ => None,
        }
    }

    /// Nomme l'image à qui la place manque.
    pub(crate) fn pour(mut self, reference: &str) -> Self {
        if let Self::NoRoom { image, .. } = &mut self {
            *image = reference.to_owned();
        }
        self
    }

    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
