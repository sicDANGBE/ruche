//! Un disque qui ne répond plus fige l'appel qui l'attend, sans erreur ni fin.
//! Le processus de copie dit donc au démon, à intervalles réguliers, que son
//! disque avance ou qu'il n'en attend rien ; au bout d'un silence, le démon
//! renonce.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, SystemTime};

use ruche_coffre::{Avance, Dossier, Support};

/// Où en sont les appels au disque.
#[derive(Debug, Default)]
struct Appels {
    en_cours: AtomicUsize,
    /// Avancé aussi au milieu d'un appel : un disque lent n'est pas muet.
    avance: Avance,
}

/// Le dépôt, et le compte de ce qu'on lui demande.
#[derive(Debug)]
pub struct Surveille {
    dossier: Dossier,
    appels: Arc<Appels>,
    #[cfg(test)]
    racine: std::path::PathBuf,
}

impl Surveille {
    /// Ouvre un dépôt. À faire après [`Battement::lancer`] : ouvrir attend déjà
    /// le disque.
    pub fn ouvrir(racine: &Path, b: &Battement) -> io::Result<Self> {
        let appels = b.appels.clone();
        let dossier = appels.compter(|| Dossier::suivi(racine, appels.avance.clone()))?;
        Ok(Surveille {
            dossier,
            appels,
            #[cfg(test)]
            racine: racine.to_owned(),
        })
    }

    fn faire<T>(&self, f: impl FnOnce(&Dossier) -> T) -> T {
        self.appels.compter(|| {
            #[cfg(test)]
            super::tests::attendre_le_disque(&self.racine);
            f(&self.dossier)
        })
    }
}

impl Appels {
    fn compter<T>(&self, f: impl FnOnce() -> T) -> T {
        self.en_cours.fetch_add(1, SeqCst);
        let r = f();
        self.avance.pas();
        self.en_cours.fetch_sub(1, SeqCst);
        r
    }
}

impl Support for Surveille {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.faire(|d| d.ecrire(nom, octets))
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.faire(|d| d.ecrire_neuf(nom, octets))
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.faire(|d| d.lire(nom, debut, taille))
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        self.faire(|d| d.lire_tout(nom, max))
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.faire(|d| d.lister(dossier))
    }
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.faire(|d| d.date(nom))
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.faire(|d| d.effacer(nom))
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.faire(|d| d.deplacer(de, vers))
    }
    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        self.faire(|d| d.effacer_vides(dossier))
    }
    fn nettoyer(&self) -> io::Result<()> {
        self.faire(Support::nettoyer)
    }
}

/// Fil qui dit que le disque avance. Le détruire l'arrête, et attend sa fin.
#[derive(Debug)]
pub struct Battement {
    appels: Arc<Appels>,
    arret: Option<Sender<()>>,
    fil: Option<std::thread::JoinHandle<()>>,
}

impl Battement {
    /// Appelle `dire` tous les `rythme`, sauf si un appel au disque dure sans que
    /// rien n'avance, ni dans cet appel ni dans un autre. S'arrête quand `dire` échoue.
    pub fn lancer(rythme: Duration, dire: impl Fn() -> bool + Send + 'static) -> Self {
        let appels = Arc::new(Appels::default());
        let (arret, fin) = channel();
        let vus = appels.clone();
        let fil = std::thread::spawn(move || {
            let mut avant = 0;
            while let Err(RecvTimeoutError::Timeout) = fin.recv_timeout(rythme) {
                let pas = vus.avance.lire();
                let avance = pas != avant || vus.en_cours.load(SeqCst) == 0;
                avant = pas;
                if avance && !dire() {
                    return;
                }
            }
        });
        Battement {
            appels,
            arret: Some(arret),
            fil: Some(fil),
        }
    }
}

impl Drop for Battement {
    fn drop(&mut self) {
        drop(self.arret.take());
        if let Some(f) = self.fil.take() {
            let _ = f.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un seul appel, plus long que la patience du démon : tant que le disque avance
    /// dedans, il n'est pas muet ; dès qu'il n'avance plus, il l'est.
    #[test]
    fn slow_call_is_alive_and_stuck_call_is_silent() {
        let rythme = Duration::from_millis(50);
        let (dire, dits) = channel();
        let b = Battement::lancer(rythme, move || dire.send(()).is_ok());
        let appels = b.appels.clone();
        let vus = || {
            std::thread::sleep(rythme * 2);
            dits.try_iter().count()
        };
        appels.compter(|| {
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(20));
                appels.avance.pas();
            }
            let vivant = dits.try_iter().count();
            assert!(vivant >= 3, "{vivant}");
            // Le dernier pas se voit peut-être encore une fois.
            vus();
            assert_eq!(vus(), 0, "figé");
        });
        assert!(vus() > 0);
    }
}
