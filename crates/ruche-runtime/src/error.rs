//! Erreurs du runtime, avec codes stables.

use std::path::PathBuf;

/// Erreur du runtime de conteneurs.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// Erreur système sur un fichier.
    #[error("{path} : {source}")]
    Io {
        /// Fichier concerné.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// Utilisateur de l'image introuvable ou hors plage.
    #[error("utilisateur invalide : {0}")]
    UnknownUser(String),
    /// Ni point d'entrée ni commande.
    #[error("l'instance {0} n'a pas de commande à lancer (ni Entrypoint ni Cmd dans l'image)")]
    EmptyCommand(String),
    /// Échec de l'opération sur le cgroup.
    #[error("cgroup {path} : {message}")]
    Cgroup {
        /// Dossier du cgroup.
        path: PathBuf,
        /// Détail.
        message: String,
    },
    /// Le conteneur n'a pas pu démarrer.
    #[error("l'instance {id} n'a pas démarré : {message}")]
    Start {
        /// Instance.
        id: String,
        /// Message de l'assistant.
        message: String,
    },
    /// Un programme n'a pas pu être lancé dans l'instance, ou y a été interrompu.
    #[error("programme dans l'instance {id} : {message}")]
    Exec {
        /// Instance.
        id: String,
        /// Message de l'assistant.
        message: String,
    },
    /// Instance inconnue.
    #[error("instance {0} introuvable")]
    NotFound(String),
    /// Identifiant d'instance invalide.
    #[error("identifiant d'instance invalide : « {0} » (lettres minuscules, chiffres et tirets)")]
    InvalidId(String),
    /// Réduction de la mémoire sous l'usage courant.
    #[error("mémoire demandée {requested} octets, inférieure à l'usage actuel de {current} octets")]
    ResizeBelowUsage {
        /// Usage courant (`memory.current`).
        current: u64,
        /// Limite demandée.
        requested: u64,
    },
}

impl RuntimeError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "R0401",
            Self::UnknownUser(_) => "R0402",
            Self::EmptyCommand(_) => "R0403",
            Self::Cgroup { .. } => "R0404",
            Self::Start { .. } => "R0405",
            Self::NotFound(_) => "R0406",
            Self::InvalidId(_) => "R0407",
            Self::Exec { .. } => "R0408",
            Self::ResizeBelowUsage { .. } => "R0410",
        }
    }

    /// Conseil.
    pub fn help(&self) -> Option<&'static str> {
        match self {
            Self::ResizeBelowUsage { .. } => Some(
                "redémarrez le service avec la nouvelle limite, ou choisissez une limite au-dessus de l'usage",
            ),
            Self::UnknownUser(_) => {
                Some("utilisez un uid numérique ou un nom présent dans /etc/passwd de l'image")
            }
            _ => None,
        }
    }

    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
