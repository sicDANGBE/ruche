//! Un disque qui ne répond plus fige l'appel qui l'attend, sans erreur ni fin.
//! Le processus de copie dit donc au démon, à intervalles réguliers, que son
//! disque avance ou qu'il n'en attend rien ; au bout d'un silence, le démon
//! renonce.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, SystemTime};

use ruche_coffre::{Avance, Distant, Dossier, Support};

use super::processus::{Lieu, Place};

/// Où en sont les appels au disque.
#[derive(Debug, Default)]
struct Appels {
    en_cours: AtomicUsize,
    /// Avancé aussi au milieu d'un appel : un disque lent n'est pas muet.
    avance: Avance,
}

/// Où est le dépôt.
#[derive(Debug)]
enum Depot {
    Ici(Dossier),
    /// Chez une autre machine.
    Loin(Distant<UnixStream>),
    /// Dans un stockage S3.
    S3(Arc<ruche_coffre::s3::S3>),
}

/// Le dépôt, et le compte de ce qu'on lui demande.
#[derive(Debug)]
pub struct Surveille {
    depot: Depot,
    appels: Arc<Appels>,
    #[cfg(test)]
    racine: std::path::PathBuf,
}

impl Surveille {
    /// Ouvre un dépôt. À faire après [`Battement::lancer`] : ouvrir attend déjà
    /// le disque.
    pub fn ouvrir(place: &Place, b: &Battement) -> io::Result<Self> {
        let (appels, avance) = (b.appels.clone(), b.appels.avance.clone());
        let depot = appels.compter(|| match (&place.loin, &place.lieu) {
            (_, Lieu::S3(s)) => Ok(Depot::S3(s.clone())),
            (Some((canal, loin)), _) => {
                let canal = canal.try_clone()?;
                let d = Distant::new(canal, avance, loin.patience, loin.fige);
                Ok(Depot::Loin(d))
            }
            (None, _) => Dossier::suivi(&place.depot, avance).map(Depot::Ici),
        })?;
        Ok(Surveille {
            depot,
            appels,
            #[cfg(test)]
            racine: place.depot.clone(),
        })
    }

    fn support(&self) -> &dyn Support {
        match &self.depot {
            Depot::Ici(d) => d,
            Depot::Loin(d) => d,
            Depot::S3(d) => &**d,
        }
    }

    fn faire<T>(
        &self,
        #[cfg_attr(not(test), allow(unused_variables))] nom: &str,
        f: impl FnOnce(&dyn Support) -> io::Result<T>,
    ) -> io::Result<T> {
        self.appels.compter(|| {
            #[cfg(test)]
            {
                super::tests::attendre_le_disque(&self.racine);
                super::tests::debrancher(&self.racine, nom).map_err(|e| match self.depot {
                    // Une machine ne dit que le texte d'une telle erreur.
                    Depot::Loin(_) => io::Error::other(e.to_string()),
                    _ => e,
                })?;
            }
            f(self.support())
        })
    }

    /// Octets libres, et taille du disque. Chez une autre machine : ce qu'elle nous laisse.
    /// Dans un stockage S3, la place n'a pas de limite connue : l'erreur le dit.
    pub fn libre(&self) -> io::Result<(u64, u64)> {
        self.appels.compter(|| match &self.depot {
            Depot::Ici(d) => d.libre(),
            Depot::Loin(d) => d.place(),
            Depot::S3(_) => Err(io::ErrorKind::Unsupported.into()),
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
        self.faire(nom, |d| d.ecrire(nom, octets))
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.faire(nom, |d| d.ecrire_neuf(nom, octets))
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.faire(nom, |d| d.lire(nom, debut, taille))
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        self.faire(nom, |d| d.lire_tout(nom, max))
    }
    fn derouler(
        &self,
        nom: &str,
        vu: &mut dyn FnMut(&[u8]) -> std::ops::ControlFlow<()>,
    ) -> io::Result<()> {
        self.faire(nom, |d| d.derouler(nom, vu))
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.faire(dossier, |d| d.lister(dossier))
    }
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.faire(nom, |d| d.date(nom))
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.faire(nom, |d| d.effacer(nom))
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.faire(de, |d| d.deplacer(de, vers))
    }
    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        self.faire(dossier, |d| d.effacer_vides(dossier))
    }
    fn nettoyer(&self) -> io::Result<()> {
        self.faire("", |d| d.nettoyer())
    }
    fn cache(&self) -> bool {
        self.support().cache()
    }
    fn sans_cache(&self) {
        self.support().sans_cache()
    }
    fn garde(&self) -> bool {
        matches!(self.depot, Depot::Loin(_))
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

/// Canal de la machine dont on tient le dépôt : l'attendre, elle, n'est pas attendre le
/// disque. Tout le reste du temps, si.
pub struct Client<'a> {
    canal: &'a UnixStream,
    appels: &'a Appels,
}

impl Battement {
    /// Attend le disque pendant tout `f`.
    pub(super) fn compter<T>(&self, f: impl FnOnce() -> T) -> T {
        self.appels.compter(f)
    }

    /// Le disque sert à ce client, jusqu'à ce qu'on le lâche.
    pub fn client<'a>(&'a self, canal: &'a UnixStream) -> Client<'a> {
        self.appels.en_cours.fetch_add(1, SeqCst);
        Client {
            canal,
            appels: &self.appels,
        }
    }

    /// Compte ce que le disque avance.
    pub fn avance(&self) -> Avance {
        self.appels.avance.clone()
    }
}

impl Client<'_> {
    fn attendre<T>(&mut self, f: impl FnOnce(&UnixStream) -> T) -> T {
        self.appels.en_cours.fetch_sub(1, SeqCst);
        let r = f(self.canal);
        self.appels.en_cours.fetch_add(1, SeqCst);
        r
    }
}

impl Drop for Client<'_> {
    fn drop(&mut self) {
        self.appels.en_cours.fetch_sub(1, SeqCst);
    }
}

impl Read for Client<'_> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.attendre(|mut c| c.read(b))
    }
}

impl Write for Client<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.attendre(|mut c| c.write(b))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
