//! Choix d'une instance : chacune son tour, et celles qui viennent de ne pas
//! répondre en dernier. `ruche` retire vite une instance tombée ; ceci sert
//! surtout quand il est arrêté.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Attente d'une connexion quand une autre instance peut répondre.
const COURT: Duration = Duration::from_secs(2);
/// Pour la dernière : sur une machine chargée, mieux vaut tard que « 502 ».
const LONG: Duration = Duration::from_secs(10);
/// Durée pendant laquelle une instance muette passe après les autres.
const ECART: Duration = Duration::from_secs(10);

/// Attente de la première de `restantes` instances.
pub(crate) fn delai(restantes: usize) -> Duration {
    if restantes > 1 { COURT } else { LONG }
}

/// Mémoire d'une écoute.
#[derive(Debug, Default)]
pub(crate) struct Instances {
    suivante: AtomicUsize,
    muettes: Mutex<HashMap<SocketAddr, Instant>>,
}

impl Instances {
    /// Toutes les instances, dans l'ordre où les essayer.
    pub fn ordre(&self, toutes: &[SocketAddr]) -> Vec<SocketAddr> {
        let mut v = toutes.to_vec();
        if v.len() > 1 {
            let n = self.suivante.fetch_add(1, Ordering::Relaxed) % v.len();
            v.rotate_left(n);
            let mut muettes = self.muettes.lock().unwrap_or_else(PoisonError::into_inner);
            muettes.retain(|_, depuis| depuis.elapsed() < ECART);
            // Tri stable : le tour de chacune est gardé.
            v.sort_by_key(|a| muettes.contains_key(a));
        }
        v
    }

    /// `a` n'a pas répondu.
    pub fn muette(&self, a: SocketAddr) {
        let mut muettes = self.muettes.lock().unwrap_or_else(PoisonError::into_inner);
        muettes.insert(a, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_instances_come_last() {
        let a = |n: u8| SocketAddr::from(([10, 88, 0, n], 80));
        let i = Instances::default();
        let toutes = [a(1), a(2), a(3)];
        assert_eq!(i.ordre(&toutes), [a(1), a(2), a(3)]);
        assert_eq!(i.ordre(&toutes), [a(2), a(3), a(1)]);
        i.muette(a(3));
        assert_eq!(i.ordre(&toutes), [a(1), a(2), a(3)]);
        assert_eq!(i.ordre(&toutes), [a(1), a(2), a(3)]);
        assert_eq!(i.ordre(&toutes), [a(2), a(1), a(3)]);
        assert_eq!(i.ordre(&[a(3)]), [a(3)], "la seule est essayée quand même");
        assert!(i.ordre(&[]).is_empty());
    }
}
