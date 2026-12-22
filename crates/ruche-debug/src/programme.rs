//! Programmes lancés pendant un traçage, soumis à un témoin avant de partir.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Arguments relevés, au plus.
pub const ARGS_MAX: usize = 32;
/// Octets relevés pour un programme, chemin compris, au plus.
pub const BYTES_MAX: usize = 4096;

/// Un programme sur le point d'être lancé, tel que demandé au noyau.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Programme {
    /// Chemin demandé.
    pub path: String,
    /// Arguments, le premier étant le nom du programme.
    pub args: Vec<String>,
    /// Il y en avait plus que [`ARGS_MAX`] ou [`BYTES_MAX`].
    pub truncated: bool,
}

/// Réponse d'un témoin, plus tard.
pub type Verdict = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Inscrit un programme à l'audit ; il ne part que si la réponse est `true`.
#[derive(Clone)]
pub struct Temoin(Arc<dyn Fn(Programme) -> Verdict + Send + Sync>);

impl Temoin {
    /// Témoin tiré d'une fonction.
    pub fn new(f: impl Fn(Programme) -> Verdict + Send + Sync + 'static) -> Self {
        Temoin(Arc::new(f))
    }

    /// Demande si ce programme peut partir.
    pub fn voit(&self, p: Programme) -> Verdict {
        (self.0)(p)
    }
}

impl std::fmt::Debug for Temoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Temoin")
    }
}
