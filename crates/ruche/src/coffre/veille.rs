//! Un disque qui ne répond plus fige l'appel qui l'attend, sans erreur ni fin.
//! Le processus de copie dit donc au démon, à intervalles réguliers, que son
//! disque avance ou qu'il n'en attend rien ; au bout d'un silence, le démon
//! renonce.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use ruche_coffre::{Dossier, Support};

/// Où en sont les appels au disque.
#[derive(Debug, Default)]
struct Appels {
    en_cours: AtomicUsize,
    finis: AtomicU64,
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
        let dossier = appels.compter(|| Dossier::ouvrir(racine))?;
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
        self.finis.fetch_add(1, SeqCst);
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
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.faire(|d| d.effacer(nom))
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
    /// Appelle `dire` tous les `rythme`, sauf si un appel au disque dure sans
    /// qu'aucun autre finisse. S'arrête quand `dire` échoue.
    pub fn lancer(rythme: Duration, dire: impl Fn() -> bool + Send + 'static) -> Self {
        let appels = Arc::new(Appels::default());
        let (arret, fin) = channel();
        let vus = appels.clone();
        let fil = std::thread::spawn(move || {
            let mut avant = 0;
            while let Err(RecvTimeoutError::Timeout) = fin.recv_timeout(rythme) {
                let finis = vus.finis.load(SeqCst);
                let avance = finis != avant || vus.en_cours.load(SeqCst) == 0;
                avant = finis;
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
