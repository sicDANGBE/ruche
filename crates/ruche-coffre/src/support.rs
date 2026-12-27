//! Où les fichiers d'un dépôt sont rangés.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Rangement d'un dépôt : un dossier, et plus tard une autre machine ou S3.
/// Les noms sont relatifs au dépôt, comme `data/ab/abcd…`.
pub trait Support: Send + Sync {
    /// Écrit un fichier d'un bloc. Au retour il est durable ; après une
    /// coupure il est entier ou absent.
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()>;
    /// Lit `taille` octets à partir de `debut`, ou tout le reste. Un fichier
    /// trop court est une erreur.
    fn lire(&self, nom: &str, debut: u64, taille: Option<usize>) -> io::Result<Vec<u8>>;
    /// Fichiers sous `dossier`, sous-dossiers compris : nom relatif à
    /// `dossier`, et taille. Un dossier absent est vide.
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>>;
    /// Efface un fichier.
    fn effacer(&self, nom: &str) -> io::Result<()>;
}

/// Dépôt rangé dans un dossier de cette machine.
#[derive(Debug)]
pub struct Dossier {
    racine: PathBuf,
}

impl Dossier {
    /// Prend un dossier qui existe déjà : le créer cacherait un disque absent.
    pub fn ouvrir(racine: &Path) -> io::Result<Dossier> {
        if !fs::metadata(racine)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Dossier {
            racine: racine.canonicalize()?,
        })
    }

    /// Chemin de `nom`, qui ne peut pas sortir du dépôt.
    fn chemin(&self, nom: &str) -> io::Result<PathBuf> {
        let simple = |c| matches!(c, Component::Normal(_));
        if nom.is_empty() || !Path::new(nom).components().all(simple) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(self.racine.join(nom))
    }

    /// Crée les dossiers manquants jusqu'à `dossier`, chacun durable.
    fn creer_dossier(&self, dossier: &Path) -> io::Result<()> {
        if dossier == self.racine || dossier.is_dir() {
            return Ok(());
        }
        let parent = dossier.parent().ok_or(io::ErrorKind::InvalidInput)?;
        self.creer_dossier(parent)?;
        match fs::DirBuilder::new().mode(0o700).create(dossier) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        File::open(parent)?.sync_all()
    }
}

fn parcourir(dossier: &Path, avant: &str, liste: &mut Vec<(String, u64)>) -> io::Result<()> {
    let entrees = match fs::read_dir(dossier) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        autre => autre?,
    };
    for entree in entrees {
        let entree = entree?;
        // Le dépôt n'a que des noms simples : le reste n'est pas à lui.
        let Ok(nom) = entree.file_name().into_string() else {
            continue;
        };
        let meta = match entree.metadata() {
            // Effacé pendant le parcours, un verrou par exemple.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            autre => autre?,
        };
        if meta.is_dir() {
            parcourir(&entree.path(), &format!("{avant}{nom}/"), liste)?;
        } else if meta.is_file() {
            liste.push((format!("{avant}{nom}"), meta.len()));
        }
    }
    Ok(())
}

impl Support for Dossier {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        static SUIVANT: AtomicU64 = AtomicU64::new(0);
        let cible = self.chemin(nom)?;
        let dossier = cible.parent().ok_or(io::ErrorKind::InvalidInput)?;
        // `tmp` fait partie du format : restic n'y lit rien.
        let attente = self.racine.join("tmp");
        self.creer_dossier(&attente)?;
        self.creer_dossier(dossier)?;
        let neuf = attente.join(format!(
            "{}-{}",
            std::process::id(),
            SUIVANT.fetch_add(1, Ordering::Relaxed)
        ));
        let pose = || {
            // Reste d'un processus mort qui portait le même numéro.
            match fs::remove_file(&neuf) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&neuf)?;
            f.write_all(octets)?;
            f.sync_all()?;
            fs::rename(&neuf, &cible)
        };
        if let Err(e) = pose() {
            // Disque plein : rendre la place prise.
            let _ = fs::remove_file(&neuf);
            return Err(e);
        }
        File::open(dossier)?.sync_all()
    }

    fn lire(&self, nom: &str, debut: u64, taille: Option<usize>) -> io::Result<Vec<u8>> {
        let mut f = File::open(self.chemin(nom)?)?;
        f.seek(SeekFrom::Start(debut))?;
        let mut octets = Vec::new();
        match taille {
            Some(n) => {
                octets.reserve_exact(n);
                f.take(n as u64).read_to_end(&mut octets)?;
                if octets.len() != n {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
            None => {
                f.read_to_end(&mut octets)?;
            }
        }
        Ok(octets)
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        let mut liste = Vec::new();
        parcourir(&self.chemin(dossier)?, "", &mut liste)?;
        Ok(liste)
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        let chemin = self.chemin(nom)?;
        fs::remove_file(&chemin)?;
        let dossier = chemin.parent().ok_or(io::ErrorKind::InvalidInput)?;
        File::open(dossier)?.sync_all()
    }
}

/// Support en mémoire, pour les tests.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Memoire {
    pub(crate) fichiers: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
    /// Nombre d'écritures encore permises, si une limite est posée.
    pub(crate) reste: std::sync::Mutex<Option<usize>>,
}

#[cfg(test)]
impl Support for Memoire {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        if let Some(n) = self.reste.lock().unwrap().as_mut() {
            *n = n.checked_sub(1).ok_or(io::ErrorKind::StorageFull)?;
        }
        let mut f = self.fichiers.lock().unwrap();
        f.insert(nom.into(), octets.into());
        Ok(())
    }

    fn lire(&self, nom: &str, debut: u64, taille: Option<usize>) -> io::Result<Vec<u8>> {
        let f = self.fichiers.lock().unwrap();
        let octets = f.get(nom).ok_or(io::ErrorKind::NotFound)?;
        let debut = debut as usize;
        let fin = taille.map_or(octets.len(), |n| debut + n);
        Ok(octets
            .get(debut..fin)
            .ok_or(io::ErrorKind::UnexpectedEof)?
            .to_vec())
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        let f = self.fichiers.lock().unwrap();
        Ok(f.iter()
            .filter_map(|(nom, o)| {
                let court = nom.strip_prefix(dossier)?.strip_prefix('/')?;
                Some((court.to_owned(), o.len() as u64))
            })
            .collect())
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        let mut f = self.fichiers.lock().unwrap();
        f.remove(nom).ok_or(io::ErrorKind::NotFound)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_never_leaves_its_root() {
        let racine =
            std::env::temp_dir().join(format!("ruche-coffre-racine-{}", std::process::id()));
        fs::create_dir_all(&racine).unwrap();
        let d = Dossier::ouvrir(&racine).unwrap();
        for nom in ["", "../dehors", "/etc/passwd", "data/../../dehors", "."] {
            let e = d.ecrire(nom, b"x").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{nom}");
        }
        d.ecrire("data/ab/abcd", b"0123456789").unwrap();
        assert_eq!(d.lire("data/ab/abcd", 2, Some(3)).unwrap(), b"234");
        assert_eq!(d.lire("data/ab/abcd", 7, None).unwrap(), b"789");
        let court = d.lire("data/ab/abcd", 8, Some(3)).unwrap_err();
        assert_eq!(court.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(d.lister("data").unwrap(), [("ab/abcd".to_owned(), 10)]);
        assert_eq!(d.lister("tmp").unwrap(), []);
        assert_eq!(d.lister("absent").unwrap(), []);
        d.effacer("data/ab/abcd").unwrap();
        assert_eq!(d.lister("data").unwrap(), []);
        fs::remove_dir_all(&racine).unwrap();
        assert!(Dossier::ouvrir(&racine).is_err());
    }
}
