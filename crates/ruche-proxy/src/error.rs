//! Erreurs de validation des portes et envols (codes `R07xx`).

/// Refus d'une porte ou d'un envol.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProxyError {
    /// Hôte hors des domaines attribués au namespace.
    #[error("l'hôte « {host} » n'est pas dans les domaines attribués au namespace")]
    DomainNotAssigned {
        /// Hôte demandé.
        host: String,
    },
    /// Service ou port cible absent.
    #[error("la cible {target} n'existe pas dans ce namespace")]
    MissingTarget {
        /// Service et port.
        target: String,
    },
    /// Contraire au socle.
    #[error("contraire au socle : {0}")]
    AgainstPolicy(String),
    /// Quota de ports dédiés atteint.
    #[error("quota de ports dédiés atteint ({quota})")]
    PortQuota {
        /// Quota du namespace.
        quota: u16,
    },
    /// Un envol élargit ce que permet le parent.
    #[error("l'envol autorise {what}, que le namespace parent n'autorise pas")]
    EnvolWidens {
        /// Domaine ou port en trop.
        what: String,
    },
    /// Valeur mal formée.
    #[error("valeur invalide : {0}")]
    Invalid(String),
}

impl ProxyError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::DomainNotAssigned { .. } => "R0701",
            Self::MissingTarget { .. } => "R0702",
            Self::AgainstPolicy(_) => "R0703",
            Self::PortQuota { .. } => "R0704",
            Self::Invalid(_) => "R0705",
            Self::EnvolWidens { .. } => "R0710",
        }
    }

    /// Correction proposée.
    pub fn help(&self) -> &'static str {
        match self {
            Self::DomainNotAssigned { .. } => {
                "demandez à l'admin plateforme d'attribuer ce domaine au namespace (champ `domaines`)"
            }
            Self::MissingTarget { .. } => {
                "vérifiez le nom du service et que le port figure dans ses `ports`"
            }
            Self::AgainstPolicy(_) => {
                "ajustez la porte pour respecter la politique socle de la plateforme"
            }
            Self::PortQuota { .. } => "supprimez une porte `tls` ou demandez un quota plus grand",
            Self::Invalid(_) => "corrigez la valeur signalée",
            Self::EnvolWidens { .. } => "limitez l'envol à ce que le namespace parent autorise",
        }
    }
}
