//! Accueil des connexions : ne s'arrête jamais, et ne laisse pas une seule
//! adresse occuper toute l'entrée.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

/// Poignées de main en cours pour une même adresse. Large : derrière un
/// répartiteur de charge, tous les visiteurs ont la même.
const PAR_ADRESSE: usize = 256;
/// Poignées de main en cours en tout.
const EN_TOUT: usize = 4096;
/// Celles qu'annoncent les témoins, dont les adresses ne sont pas crues : il
/// reste de la place pour les visiteurs directs et les liens du cluster.
const TEMOINS: usize = 1024;

/// À l'arrêt, temps laissé aux visiteurs qui viennent d'arriver pour poser leur
/// question, puis à toutes les réponses. Les suivants patientent d'autant.
const PREMIERE_QUESTION: Duration = Duration::from_millis(300);
pub(crate) const REPONSES: Duration = Duration::from_secs(1);

/// Attend l'ordre d'arrêt ; jamais s'il ne peut plus venir.
pub(crate) async fn arret(shutdown: &mut watch::Receiver<bool>) {
    if shutdown.wait_for(|s| *s).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Connexions en cours d'une écoute.
#[derive(Debug)]
pub(crate) struct EnCours(mpsc::Sender<()>, mpsc::Receiver<()>);

impl EnCours {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel(1);
        EnCours(tx, rx)
    }

    /// À garder tant que la connexion vit.
    pub(crate) fn une(&self) -> mpsc::Sender<()> {
        self.0.clone()
    }

    /// Laisse finir ce qui est en cours. `au_repos` ferme les connexions qui
    /// n'attendent aucune réponse.
    pub(crate) async fn finir(self, au_repos: impl Future<Output = ()>) {
        let EnCours(tx, mut rx) = self;
        drop(tx);
        let debut = Instant::now();
        let fini = timeout_at(debut + PREMIERE_QUESTION, rx.recv()).await;
        if fini.is_err() {
            au_repos.await;
            let _ = timeout_at(debut + REPONSES, rx.recv()).await;
        }
    }
}

/// Attend la prochaine connexion. Une erreur (plus de descripteur libre, par
/// exemple) passe : l'entrée attend un peu et reprend.
pub(crate) async fn accepter(l: &TcpListener) -> (TcpStream, SocketAddr) {
    let mut dit = false;
    loop {
        match l.accept().await {
            Ok(c) => return c,
            Err(e) => {
                if !std::mem::replace(&mut dit, true) {
                    ruche_journal::error!("error[R0707]: connexions refusées un moment : {e}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Compte des poignées de main en cours.
#[derive(Debug, Default)]
pub(crate) struct Attentes(Mutex<HashMap<Cle, usize>>);

/// Vrai si un témoin l'annonce, puis l'adresse.
type Cle = (bool, IpAddr);

/// Une poignée de main en cours ; rend sa place en partant.
#[derive(Debug)]
pub(crate) struct Place(Arc<Attentes>, Cle);

/// Un visiteur IPv6 dispose d'un /64 entier : il compte pour une adresse.
fn groupe(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(a) => Ipv6Addr::from(u128::from(a) & (u128::MAX << 64)).into(),
        v4 => v4,
    }
}

impl Attentes {
    /// Place pour `ip`, ou `None` s'il y en a déjà trop.
    pub(crate) fn entrer(self: &Arc<Self>, ip: IpAddr, temoin: bool) -> Option<Place> {
        let cle = (temoin, groupe(ip));
        let mut m = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if m.values().sum::<usize>() >= EN_TOUT {
            return None;
        }
        let annoncees = m.iter().filter(|((t, _), _)| *t).map(|(_, n)| n);
        if temoin && annoncees.sum::<usize>() >= TEMOINS {
            return None;
        }
        let n = m.entry(cle).or_default();
        if *n >= PAR_ADRESSE {
            return None;
        }
        *n += 1;
        Some(Place(self.clone(), cle))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut m = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_never_takes_every_place() {
        let a = Arc::new(Attentes::default());
        let v6 = |n: u128| IpAddr::from(Ipv6Addr::from((0x2001_0db8 << 96) + n));
        let mut prises: Vec<_> = (0..1000).filter_map(|n| a.entrer(v6(n), false)).collect();
        assert_eq!(prises.len(), PAR_ADRESSE, "même /64");
        // Un témoin piraté invente des adresses, dont celle d'un visiteur.
        let inventees = (0..5000).filter_map(|n| a.entrer(v6(n << 64), true));
        assert_eq!(inventees.collect::<Vec<_>>().len(), TEMOINS);
        prises.extend((0..5000).filter_map(|n| a.entrer(v6((n + 1) << 64), false)));
        assert_eq!(prises.len(), EN_TOUT);
        prises.clear();
        assert!(a.0.lock().unwrap().is_empty());
    }
}
