//! Services tenus arrêtés le temps de leur copie, et tours de la boucle de
//! réconciliation qui les ont pris en compte.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use ruche_core::{Name, NamespacePath};
use tokio::sync::watch;

/// Services, par projet et nom.
pub type Arrets = BTreeSet<(NamespacePath, Name)>;

/// Tours laissés à la boucle pour relancer un service : le premier ramasse
/// parfois l'instance qui vient de s'arrêter, le suivant en crée une.
const RELANCE: u64 = 2;

/// Partagé entre les copies et la boucle. En mémoire seulement : si Ruche
/// plante, les services repartent avec lui.
#[derive(Debug, Default)]
pub struct Pauses {
    registre: Mutex<Registre>,
    /// Numéro du dernier tour fini, et services qu'il a tenus arrêtés.
    fini: watch::Sender<(u64, Arrets)>,
}

#[derive(Debug, Default)]
struct Registre {
    services: BTreeMap<(NamespacePath, Name), usize>,
    /// Numéro du dernier tour commencé.
    tour: u64,
    /// Dernier tour commencé quand une pause a été rendue.
    rendue: Option<u64>,
}

/// Tient un service arrêté ; la rendre le relance.
#[derive(Debug)]
pub struct Pause {
    pauses: Arc<Pauses>,
    service: (NamespacePath, Name),
}

impl Drop for Pause {
    fn drop(&mut self) {
        let mut r = self.pauses.registre();
        if let Some(n) = r.services.get_mut(&self.service) {
            *n -= 1;
            if *n == 0 {
                r.services.remove(&self.service);
                r.rendue = Some(r.tour);
            }
        }
    }
}

impl Pauses {
    fn registre(&self) -> MutexGuard<'_, Registre> {
        self.registre.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Demande l'arrêt d'un service, et attend que la boucle s'en charge : après,
    /// elle ne lui crée plus d'instance.
    pub async fn demander(self: Arc<Self>, ns: &NamespacePath, service: &Name) -> Pause {
        let service = (ns.clone(), service.clone());
        let mut fini = self.fini.subscribe();
        let demande = {
            let mut r = self.registre();
            *r.services.entry(service.clone()).or_default() += 1;
            r.tour
        };
        let pause = Pause {
            pauses: self,
            service,
        };
        // Un tour commencé avant ne compte pas : il a pu tenir la pause
        // précédente de ce service, et le relancer depuis.
        // L'émetteur vit autant que `pause`.
        let _ = fini
            .wait_for(|(tour, tenus)| *tour > demande && tenus.contains(&pause.service))
            .await;
        pause
    }

    /// Un tour commence : son numéro, et les services à y tenir arrêtés.
    pub fn commencer(&self) -> (u64, Arrets) {
        let mut r = self.registre();
        r.tour += 1;
        (r.tour, r.services.keys().cloned().collect())
    }

    /// Ce tour vient de finir en tenant ceux-ci arrêtés.
    pub fn finir(&self, tour: u64, tenus: Arrets) {
        self.fini.send_replace((tour, tenus));
    }

    /// Attend que la boucle ait relancé les services dont la pause est rendue.
    pub async fn relances(&self) {
        let Some(rendue) = self.registre().rendue else {
            return;
        };
        let mut fini = self.fini.subscribe();
        let _ = fini.wait_for(|(t, _)| *t >= rendue + RELANCE).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Vrai si `f` finit sans que rien d'autre n'arrive.
    async fn finit<T>(f: &mut (impl Future<Output = T> + Unpin)) -> Option<T> {
        tokio::time::timeout(Duration::from_millis(50), f)
            .await
            .ok()
    }

    #[tokio::test]
    async fn a_pause_waits_for_a_turn_started_after_it() {
        let p = Arc::new(Pauses::default());
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        let mut une = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut une).await.is_none());
        let (n, tenus) = p.commencer();
        p.finir(n, tenus);
        drop(finit(&mut une).await.expect("tenue"));

        // Le dernier tour fini la tenait encore, mais pour la copie d'avant.
        let mut deux = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut deux).await.is_none(), "tour d'avant la demande");
        let (n, tenus) = p.commencer();
        assert_eq!(tenus.len(), 1);
        assert!(finit(&mut deux).await.is_none(), "tour pas fini");
        p.finir(n, tenus);
        finit(&mut deux).await.expect("tenue");
    }

    #[tokio::test]
    async fn a_turn_already_running_does_not_count() {
        let p = Arc::new(Pauses::default());
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        let ancienne = {
            let mut a = Box::pin(p.clone().demander(&ns, &nom));
            assert!(finit(&mut a).await.is_none());
            let (n, tenus) = p.commencer();
            p.finir(n, tenus);
            finit(&mut a).await.unwrap()
        };
        let (n, tenus) = p.commencer();
        drop(ancienne);
        let mut neuve = Box::pin(p.clone().demander(&ns, &nom));
        p.finir(n, tenus);
        assert!(finit(&mut neuve).await.is_none());
    }

    #[tokio::test]
    async fn stopping_waits_for_the_restart_and_only_then() {
        let p = Arc::new(Pauses::default());
        p.relances().await;
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        let mut une = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut une).await.is_none());
        let tour = || {
            let (n, tenus) = p.commencer();
            p.finir(n, tenus);
        };
        tour();
        drop(finit(&mut une).await.unwrap());
        let mut fin = Box::pin(p.relances());
        tour();
        assert!(finit(&mut fin).await.is_none());
        tour();
        finit(&mut fin).await.expect("relancé");
        // Sans pause récente, rien à attendre.
        p.relances().await;
    }
}
