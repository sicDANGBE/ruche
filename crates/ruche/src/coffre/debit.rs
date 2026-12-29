//! Ne pas prendre tout le lien : les sites passent par le même.
//!
//! Sans `debit_max`, un gros envoi part à pleine vitesse de temps en temps, pour mesurer ce
//! que le lien porte à ce moment ; tout le reste est tenu à la moitié. Des visiteurs
//! pendant la mesure la font baisser, et la copie avec elle.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::time::Instant;

/// Plus petit envoi qui dise quelque chose du lien.
const MESURE: u64 = 4 << 20;
/// Entre deux mesures, au moins ; et vingt fois ce qu'a duré la dernière.
const REFAIRE: Duration = Duration::from_secs(10 * 60);
const RARE: u32 = 20;
/// Une mesure malheureuse n'arrête pas les copies.
const AU_MOINS: u64 = 128 << 10;
/// Ce qui passe sans attendre : plus court, le réveil coûterait plus que l'attente.
const JEU: Duration = Duration::from_millis(10);

/// Débit d'un lien, partagé par tout ce qui l'emprunte.
#[derive(Debug, Default)]
pub(super) struct Debit(Mutex<Etat>);

#[derive(Debug, Default)]
struct Etat {
    /// Moitié de ce que le lien a porté.
    moitie: Option<u64>,
    refaire: Option<Instant>,
    /// Quand le prochain octet peut partir.
    prochain: Option<Instant>,
}

impl Debit {
    fn etat(&self) -> MutexGuard<'_, Etat> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Vrai si cet envoi doit partir sans frein, pour être mesuré.
    pub(super) fn a_mesurer(&self, octets: u64, max: Option<u64>) -> bool {
        let mut e = self.etat();
        let maintenant = Instant::now();
        let oui = max.is_none() && octets >= MESURE && e.refaire.is_none_or(|r| r <= maintenant);
        if oui {
            // Un seul à la fois ; coupé, on n'insiste pas.
            e.refaire = Some(maintenant + REFAIRE);
        }
        oui
    }

    /// Cet envoi, sans frein, a duré ce temps.
    pub(super) fn mesure(&self, octets: u64, duree: Duration) {
        let porte = octets as f64 / duree.as_secs_f64().max(1e-6);
        let mut e = self.etat();
        e.moitie = Some(((porte / 2.0) as u64).max(AU_MOINS));
        e.refaire = Some(Instant::now() + REFAIRE.max(duree * RARE));
    }

    /// Attend que ces octets puissent partir. `max` : octets par seconde, s'ils sont dits.
    pub(super) async fn passer(&self, octets: u64, max: Option<u64>) {
        let quand = {
            let mut e = self.etat();
            // Rien de mesuré : aucun gros envoi n'est encore parti.
            let Some(debit) = max.or(e.moitie) else {
                return;
            };
            let maintenant = Instant::now();
            // Un temps mort ne se rattrape pas d'un coup.
            let debut = e.prochain.map_or(maintenant, |p| p.max(maintenant - JEU));
            e.prochain = Some(debut + Duration::from_secs_f64(octets as f64 / debit.max(1) as f64));
            debut
        };
        if quand > Instant::now() + JEU {
            tokio::time::sleep_until(quand).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    async fn passe(d: &Debit, octets: u64, max: Option<u64>) -> f64 {
        let debut = Instant::now();
        for _ in 0..octets >> 16 {
            d.passer(1 << 16, max).await;
        }
        debut.elapsed().as_secs_f64()
    }

    #[tokio::test(start_paused = true)]
    async fn half_of_what_the_link_carried_is_used() {
        let d = Debit::default();
        assert!(!d.a_mesurer(1 << 20, None) && !d.a_mesurer(16 << 20, Some(5)));
        assert!(d.a_mesurer(16 << 20, None));
        // Un autre envoi au même moment ne mesure pas aussi.
        assert!(!d.a_mesurer(16 << 20, None));
        d.mesure(16 << 20, S);
        let t = passe(&d, 80 << 20, None).await;
        assert!((9.9..10.1).contains(&t), "{t}");
        // Ce que la personne écrit gagne, plus vite ou moins vite.
        for (max, voulu) in [(1 << 20, 16.0), (32 << 20, 0.5)] {
            let t = passe(&d, 16 << 20, Some(max)).await;
            assert!((voulu * 0.9..voulu * 1.1 + 0.02).contains(&t), "{t}");
        }
        // Refait de temps en temps, et d'autant moins souvent que c'est long.
        tokio::time::sleep(REFAIRE).await;
        assert!(d.a_mesurer(16 << 20, None));
        d.mesure(16 << 20, 100 * S);
        tokio::time::sleep(REFAIRE).await;
        assert!(!d.a_mesurer(16 << 20, None));
        tokio::time::sleep(1400 * S).await;
        assert!(d.a_mesurer(16 << 20, None));
        // Un lien à l'arrêt pendant la mesure ne bloque pas tout pour autant.
        d.mesure(16 << 20, 100_000 * S);
        assert!(passe(&d, 1 << 20, None).await < 9.0);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_time_is_not_caught_up_at_once() {
        let d = Debit::default();
        passe(&d, 1 << 20, Some(1 << 20)).await;
        tokio::time::sleep(100 * S).await;
        assert!(passe(&d, 2 << 20, Some(1 << 20)).await > 1.8);
    }
}
