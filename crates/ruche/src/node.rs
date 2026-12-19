//! Sous-systèmes du nœud : réseau, DNS, proxy, réconciliateur (T20b, T20c).

use std::path::Path;
use std::sync::Arc;

use ruche_state::StateNode;

use crate::keyring::Keyring;

/// Sous-systèmes en marche.
#[derive(Debug)]
pub struct Node {
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Node {
    /// Arrête les boucles (les conteneurs restent en marche).
    pub async fn stop(self) {
        for t in self.tasks {
            t.abort();
        }
    }
}

/// Démarre les sous-systèmes du nœud.
pub async fn start(
    _data: &Path,
    _state: Arc<StateNode>,
    _keyring: Arc<Keyring>,
) -> Result<Node, String> {
    Err("error[R0900]: conteneurs pas encore branchés dans `ruche server` (tâche 20b) ; utilisez --sans-conteneurs".into())
}
