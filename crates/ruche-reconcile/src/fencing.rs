//! Jetons d'isolement (fencing) des volumes : avant de lancer une instance
//! avec état, on incrémente l'époque du volume dans l'état répliqué. Une
//! instance porteuse d'une époque plus ancienne n'a plus le droit d'écrire.

use ruche_state::{Applied, Command, StateError, StateNode, VolumeKey};

/// Erreur d'acquisition.
#[derive(Debug, thiserror::Error)]
pub enum FenceError {
    /// L'instance précédente n'est pas confirmée arrêtée.
    #[error(
        "le volume {0} est peut-être encore utilisé : l'instance précédente n'est pas confirmée arrêtée"
    )]
    PreviousRunning(String),
    /// Erreur de l'état.
    #[error(transparent)]
    State(#[from] StateError),
    /// Réponse inattendue de l'état.
    #[error("réponse inattendue de l'état pour {0}")]
    Unexpected(String),
}

impl FenceError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PreviousRunning(_) => "R0601",
            Self::State(_) => "R0602",
            Self::Unexpected(_) => "R0603",
        }
    }
}

fn label(v: &VolumeKey) -> String {
    format!("{}/{}/{}", v.namespace, v.service, v.volume)
}

/// Nouvelle époque pour `vol`. Refuse tant que l'instance précédente n'est
/// pas confirmée arrêtée (`InstanceStatus::Exited`, jamais `Unknown`).
pub async fn acquire(
    state: &StateNode,
    vol: VolumeKey,
    previous_stopped: bool,
) -> Result<u64, FenceError> {
    if !previous_stopped {
        return Err(FenceError::PreviousRunning(label(&vol)));
    }
    let name = label(&vol);
    match state.write(Command::BumpFence { volume: vol }).await? {
        Applied::Fence { epoch } => Ok(epoch),
        _ => Err(FenceError::Unexpected(name)),
    }
}
