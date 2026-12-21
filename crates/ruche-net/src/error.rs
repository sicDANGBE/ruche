//! Erreurs réseau.

/// Erreur du réseau.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    /// Plus d'adresse, de sous-réseau ou de port libre.
    #[error("plus de {0} disponible")]
    Exhausted(String),
    /// Quota de ports du namespace atteint.
    #[error("quota de ports TLS atteint pour {namespace} ({quota})")]
    Quota {
        /// Namespace.
        namespace: String,
        /// Quota accordé.
        quota: usize,
    },
    /// Erreur netlink renvoyée par le noyau.
    #[error("netlink, {what} : {source}")]
    Netlink {
        /// Opération.
        what: String,
        /// Cause.
        source: std::io::Error,
    },
    /// Projet inconnu.
    #[error("aucun réseau pour le projet {0}")]
    UnknownProject(String),
}

impl NetError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Exhausted(_) => "R0501",
            Self::Quota { .. } => "R0502",
            Self::Netlink { .. } => "R0503",
            Self::UnknownProject(_) => "R0504",
        }
    }

    pub(crate) fn netlink(what: impl Into<String>, source: impl Into<std::io::Error>) -> Self {
        Self::Netlink {
            what: what.into(),
            source: source.into(),
        }
    }
}
