use ruche_config::ObjectKey;
use ruche_core::NamespacePath;
use tokio::sync::broadcast;

/// Changement observable dans l'état.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Objet créé ou modifié.
    Changed {
        /// Objet.
        key: ObjectKey,
        /// Révision de l'état après le changement.
        revision: u64,
    },
    /// Objet supprimé.
    Deleted {
        /// Objet.
        key: ObjectKey,
        /// Révision de l'état après la suppression.
        revision: u64,
    },
    /// Des événements ont été perdus : relisez tout l'état.
    Resync,
}

impl Event {
    fn key(&self) -> Option<&ObjectKey> {
        match self {
            Event::Changed { key, .. } | Event::Deleted { key, .. } => Some(key),
            Event::Resync => None,
        }
    }
}

/// Partie de l'état qu'un abonné a le droit de voir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceFilter {
    /// Tout (composants de la plateforme).
    All,
    /// Ce namespace et ses descendants.
    Within(NamespacePath),
}

impl NamespaceFilter {
    fn admits(&self, key: &ObjectKey) -> bool {
        match self {
            NamespaceFilter::All => true,
            NamespaceFilter::Within(ns) => key.namespace.is_within(ns),
        }
    }
}

/// Bus interne : diffusion des changements aux composants du binaire.
#[derive(Debug, Clone)]
pub struct Bus {
    tx: broadcast::Sender<Event>,
}

impl Bus {
    /// Bus gardant au plus `capacity` événements pour les abonnés en retard.
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Bus { tx }
    }

    /// Publie un événement (sans effet s'il n'y a aucun abonné).
    pub fn publish(&self, e: Event) {
        let _ = self.tx.send(e);
    }

    /// Nouvel abonné, limité à `filter`.
    pub fn subscribe(&self, filter: NamespaceFilter) -> Subscription {
        Subscription {
            rx: self.tx.subscribe(),
            filter,
        }
    }
}

/// Abonnement filtré au bus.
#[derive(Debug)]
pub struct Subscription {
    rx: broadcast::Receiver<Event>,
    filter: NamespaceFilter,
}

impl Subscription {
    /// Prochain événement visible. `Event::Resync` si l'abonné a pris trop de retard
    /// ou si le bus est fermé.
    pub async fn recv(&mut self) -> Event {
        loop {
            match self.rx.recv().await {
                Ok(e) => match e.key() {
                    Some(k) if !self.filter.admits(k) => continue,
                    _ => return e,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => return Event::Resync,
                Err(broadcast::error::RecvError::Closed) => return Event::Resync,
            }
        }
    }
}
