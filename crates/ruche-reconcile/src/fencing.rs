//! Jetons d'isolement (fencing) des volumes : avant de lancer une instance
//! avec état, on incrémente l'époque du volume dans l'état local. Une
//! instance porteuse d'une époque plus ancienne n'a plus le droit d'écrire.

use ruche_state::{Local, VolumeKey};

/// Erreur d'acquisition.
#[derive(Debug, thiserror::Error)]
pub enum FenceError {
    /// L'instance précédente n'est pas confirmée arrêtée.
    #[error(
        "le volume {0} est peut-être encore utilisé : l'instance précédente n'est pas confirmée arrêtée"
    )]
    PreviousRunning(String),
    /// Erreur de l'état local.
    #[error("état local : {0}")]
    State(#[from] std::io::Error),
}

impl FenceError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PreviousRunning(_) => "R0601",
            Self::State(_) => "R0602",
        }
    }
}

fn label(v: &VolumeKey) -> String {
    format!("{}/{}/{}", v.namespace, v.service, v.volume)
}

/// Nouvelle époque pour `vol`. Refuse tant que l'instance précédente n'est
/// pas confirmée arrêtée (`InstanceStatus::Exited`, jamais `Unknown`).
pub fn acquire(local: &Local, vol: &VolumeKey, previous_stopped: bool) -> Result<u64, FenceError> {
    if !previous_stopped {
        return Err(FenceError::PreviousRunning(label(vol)));
    }
    Ok(local.epoque_suivante(vol)?)
}
