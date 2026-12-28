//! Services tenus arrêtés le temps de leur copie, et tours de la boucle de
//! réconciliation qui les ont pris en compte.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use ruche_core::{Name, NamespacePath};
use tokio::sync::watch;

/// Projet et nom.
type Service = (NamespacePath, Name);

/// Services, par projet et nom.
pub type Arrets = BTreeSet<Service>;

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
    services: BTreeMap<Service, usize>,
    /// Numéro du dernier tour commencé.
    tour: u64,
    /// Services rendus et pas encore revus en marche, avec le dernier tour
    /// commencé quand ils l'ont été.
    rendus: BTreeMap<Service, u64>,
    /// Services qui ne doivent pas tourner tant que leurs volumes ne sont pas
    /// remis, et pourquoi.
    bloques: BTreeMap<Service, String>,
}

/// Tient un service arrêté ; la rendre le relance.
#[derive(Debug)]
pub struct Pause {
    pauses: Arc<Pauses>,
    service: Service,
}

impl Drop for Pause {
    fn drop(&mut self) {
        let mut r = self.pauses.registre();
        if let Some(n) = r.services.get_mut(&self.service) {
            *n -= 1;
            if *n == 0 {
                r.services.remove(&self.service);
                let tour = r.tour;
                r.rendus.insert(self.service.clone(), tour);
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
            r.rendus.remove(&service);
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
        let tenus = r.services.keys().chain(r.bloques.keys());
        (r.tour, tenus.cloned().collect())
    }

    /// Tient un service arrêté jusqu'à nouvel ordre, avec la raison à montrer ;
    /// `None` le laisse repartir.
    pub fn bloquer(&self, ns: &NamespacePath, service: &Name, raison: Option<String>) {
        let service = (ns.clone(), service.clone());
        let mut r = self.registre();
        match raison {
            Some(t) => r.bloques.insert(service, t),
            None => r.bloques.remove(&service),
        };
    }

    /// Pourquoi ce service est bloqué.
    pub fn raison(&self, ns: &NamespacePath, service: &Name) -> Option<String> {
        let service = (ns.clone(), service.clone());
        self.registre().bloques.get(&service).cloned()
    }

    /// Ce tour vient de finir en tenant ceux-ci arrêtés. `revenu` : ce service
    /// tourne, ou n'a plus à tourner.
    pub fn finir(&self, tour: u64, tenus: Arrets, revenu: impl Fn(&Service) -> bool) {
        // Un tour commencé avant que la pause soit rendue la tenait encore.
        (self.registre().rendus).retain(|s, rendu| tour <= *rendu || !revenu(s));
        self.fini.send_replace((tour, tenus));
    }

    /// Attend que les services dont la pause est rendue tournent de nouveau.
    pub async fn relances(&self) {
        let mut fini = self.fini.subscribe();
        let _ = fini.wait_for(|_| self.registre().rendus.is_empty()).await;
    }

    /// Ceux que [`Pauses::relances`] attend encore.
    pub fn a_relancer(&self) -> Vec<String> {
        let r = self.registre();
        r.rendus.keys().map(|(ns, n)| format!("{ns}/{n}")).collect()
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
        p.finir(n, tenus, |_| true);
        drop(finit(&mut une).await.expect("tenue"));

        // Le dernier tour fini la tenait encore, mais pour la copie d'avant.
        let mut deux = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut deux).await.is_none(), "tour d'avant la demande");
        let (n, tenus) = p.commencer();
        assert_eq!(tenus.len(), 1);
        assert!(finit(&mut deux).await.is_none(), "tour pas fini");
        p.finir(n, tenus, |_| true);
        finit(&mut deux).await.expect("tenue");
    }

    /// Une pause rendue ne relance pas un service bloqué.
    #[tokio::test]
    async fn a_blocked_service_stays_stopped_after_its_pause() {
        let p = Arc::new(Pauses::default());
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        p.bloquer(&ns, &nom, Some("volume à remettre".into()));
        let mut une = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut une).await.is_none());
        let (n, tenus) = p.commencer();
        p.finir(n, tenus, |_| true);
        drop(finit(&mut une).await.expect("tenue"));
        assert_eq!(p.commencer().1.len(), 1);
        assert_eq!(p.raison(&ns, &nom).as_deref(), Some("volume à remettre"));
        p.bloquer(&ns, &nom, None);
        assert!(p.commencer().1.is_empty() && p.raison(&ns, &nom).is_none());
    }

    #[tokio::test]
    async fn a_turn_already_running_does_not_count() {
        let p = Arc::new(Pauses::default());
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        let ancienne = {
            let mut a = Box::pin(p.clone().demander(&ns, &nom));
            assert!(finit(&mut a).await.is_none());
            let (n, tenus) = p.commencer();
            p.finir(n, tenus, |_| true);
            finit(&mut a).await.unwrap()
        };
        let (n, tenus) = p.commencer();
        drop(ancienne);
        let mut neuve = Box::pin(p.clone().demander(&ns, &nom));
        p.finir(n, tenus, |_| true);
        assert!(finit(&mut neuve).await.is_none());
    }

    #[tokio::test]
    async fn stopping_waits_for_the_restart_and_only_then() {
        let p = Arc::new(Pauses::default());
        p.relances().await;
        let (ns, nom) = ("m".parse().unwrap(), "site".parse().unwrap());
        let mut une = Box::pin(p.clone().demander(&ns, &nom));
        assert!(finit(&mut une).await.is_none());
        let tour = |tourne: bool| {
            let (n, tenus) = p.commencer();
            p.finir(n, tenus, |_| tourne);
        };
        tour(false);
        let pause = finit(&mut une).await.unwrap();
        // Rendue pendant un tour qui la tenait : ce qu'il a vu ne compte pas.
        let (n, tenus) = p.commencer();
        drop(pause);
        p.finir(n, tenus, |_| true);
        let mut fin = Box::pin(p.relances());
        assert!(finit(&mut fin).await.is_none());
        // La boucle tourne, mais le service ne repart pas : verrouillé, par exemple.
        for _ in 0..5 {
            tour(false);
        }
        assert!(finit(&mut fin).await.is_none());
        assert_eq!(p.a_relancer(), ["m/site"]);
        tour(true);
        finit(&mut fin).await.expect("relancé");
        // Sans pause récente, rien à attendre.
        p.relances().await;
    }
}
