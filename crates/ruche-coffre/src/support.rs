//! Où les fichiers d'un dépôt sont rangés.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::{Advice, fadvise};

use crate::distant::MAX_FICHIER;
use crate::fichier::refuse;

/// Ouvrir un lien est une erreur, ouvrir un tube n'attend pas. Ces nombres
/// viennent du noyau et changent avec le processeur.
#[cfg(target_arch = "x86_64")]
const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0o100_000;
const O_NONBLOCK: i32 = 0o4000;
/// Erreur du noyau quand `O_NOFOLLOW` rencontre un lien.
const ELOOP: i32 = 40;

/// Où un fichier s'écrit avant d'avoir son nom. Prévu par le format : restic
/// n'y lit rien.
pub(crate) const ATTENTE: &str = "tmp";
/// Âge auquel un fichier de `tmp` n'est plus à personne.
const OUBLIE: Duration = Duration::from_secs(24 * 3600);

/// Ce qui passe d'un coup entre deux signes que le disque avance : assez peu pour
/// qu'un disque lent en donne, assez pour ne pas ralentir les autres.
const TRANCHE: usize = 4 << 20;
/// Tranche d'un fichier déroulé.
const DEROULE: usize = 1 << 20;

/// Rangement d'un dépôt : un dossier, et plus tard une autre machine ou S3.
/// Les noms sont relatifs au dépôt, comme `data/ab/abcd…`.
pub trait Support: Send + Sync {
    /// Écrit un fichier d'un bloc. Au retour il est durable ; après une
    /// coupure il est entier ou absent.
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()>;
    /// Comme `ecrire`, mais refuse avec `AlreadyExists` si le fichier existe.
    /// De deux écritures simultanées, une seule réussit.
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()>;
    /// Lit exactement `taille` octets à partir de `debut`. `UnexpectedEof` si
    /// le fichier est plus court, `InvalidData` si ce n'en est pas un vrai.
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>>;
    /// Lit tout le fichier s'il fait `max` octets au plus, sinon rend
    /// `FileTooLarge` sans le lire.
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>>;
    /// Donne à `vu` tout un fichier, tranche par tranche, relu si possible sur le disque
    /// et non dans la mémoire de la machine. `Break` arrête, sans erreur.
    fn derouler(&self, nom: &str, vu: &mut dyn FnMut(&[u8]) -> ControlFlow<()>) -> io::Result<()> {
        let _ = vu(&self.lire_tout(nom, MAX_FICHIER as usize)?);
        Ok(())
    }
    /// Fichiers sous `dossier`, sous-dossiers compris : nom relatif à
    /// `dossier`, et taille, zéro si elle ne se lit plus. Un dossier absent est vide.
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>>;
    /// Quand ce fichier a été écrit, à l'horloge du support.
    fn date(&self, nom: &str) -> io::Result<SystemTime>;
    /// Efface un fichier.
    fn effacer(&self, nom: &str) -> io::Result<()>;
    /// Change le nom d'un fichier, sans le lire ni prendre de place. Au retour c'est
    /// durable ; après une coupure il porte l'ancien nom ou le nouveau, ou les deux sur
    /// S3, et recommencer finit. Remplace ce qui portait le nouveau.
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()>;
    /// Vrai si ce qu'on efface va de lui-même dans une corbeille que nous ne tenons pas.
    fn garde(&self) -> bool {
        false
    }
    /// Vrai si ce qui se lit peut encore venir d'un cache de cette machine : le vrai
    /// fichier est peut-être abîmé.
    fn cache(&self) -> bool {
        false
    }
    /// Ne lit plus que le vrai dépôt, pour toujours.
    fn sans_cache(&self) {}
    /// Efface les dossiers vides sous `dossier`, et lui-même s'il l'est. Rien à faire
    /// pour un support sans dossiers.
    fn effacer_vides(&self, _dossier: &str) -> io::Result<()> {
        Ok(())
    }
    /// Efface ce que des écritures coupées ont laissé depuis plus de 24 h.
    /// Rien à faire pour un support qui n'en laisse pas.
    fn nettoyer(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Dépôt rangé dans un dossier de cette machine.
#[derive(Debug)]
pub struct Dossier {
    pub(crate) racine: PathBuf,
    pub(crate) avance: Avance,
}

/// Compte les pas du disque, même au milieu d'un appel : tranche écrite et
/// confirmée, tranche lue, entrée listée, dossier synchronisé.
#[derive(Debug, Clone, Default)]
pub struct Avance(Arc<AtomicU64>);

impl Avance {
    /// Un pas de plus.
    pub fn pas(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// Pas faits jusqu'ici. Seul le changement compte.
    pub fn lire(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Dossier {
    /// Prend un dossier qui existe déjà : le créer cacherait un disque absent.
    pub fn ouvrir(racine: &Path) -> io::Result<Dossier> {
        Dossier::suivi(racine, Avance::default())
    }

    /// Octets libres de ce disque, et sa taille.
    pub fn libre(&self) -> io::Result<(u64, u64)> {
        let s = rustix::fs::statvfs(&self.racine)?;
        let octets = |blocs: u64| blocs.saturating_mul(s.f_frsize);
        Ok((octets(s.f_bavail), octets(s.f_blocks)))
    }

    /// Comme [`Dossier::ouvrir`], et chaque pas du disque se voit dans `avance`.
    pub fn suivi(racine: &Path, avance: Avance) -> io::Result<Dossier> {
        if !fs::metadata(racine)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Dossier {
            racine: racine.canonicalize()?,
            avance,
        })
    }

    /// Chemin de `nom`, qui ne peut pas sortir du dépôt : ni par son nom, ni
    /// par un dossier remplacé par un lien.
    pub(crate) fn chemin(&self, nom: &str) -> io::Result<PathBuf> {
        let simple = |c| matches!(c, Component::Normal(_));
        if nom.is_empty() || !Path::new(nom).components().all(simple) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut dossier = self.racine.clone();
        for c in Path::new(nom)
            .parent()
            .into_iter()
            .flat_map(Path::components)
        {
            dossier.push(c);
            if !vrai_dossier(&dossier)? {
                break;
            }
        }
        Ok(self.racine.join(nom))
    }

    /// Crée les dossiers manquants jusqu'à `dossier`, chacun durable.
    pub(crate) fn creer_dossier(&self, dossier: &Path) -> io::Result<()> {
        if dossier == self.racine || vrai_dossier(dossier)? {
            return Ok(());
        }
        let parent = dossier.parent().ok_or(io::ErrorKind::InvalidInput)?;
        self.creer_dossier(parent)?;
        match fs::DirBuilder::new().mode(0o700).create(dossier) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        self.synchroniser(parent)
    }

    pub(crate) fn synchroniser(&self, dossier: &Path) -> io::Result<()> {
        File::open(dossier)?.sync_all()?;
        self.avance.pas();
        Ok(())
    }

    /// Remplit `octets`, tranche par tranche.
    fn remplir(&self, f: &mut File, octets: &mut [u8]) -> io::Result<()> {
        for t in octets.chunks_mut(TRANCHE) {
            f.read_exact(t)?;
            self.avance.pas();
        }
        Ok(())
    }

    /// Nom neuf où écrire un fichier qui n'a pas encore le sien.
    pub(crate) fn a_l_ecart(&self) -> io::Result<PathBuf> {
        let attente = self.racine.join(ATTENTE);
        self.creer_dossier(&attente)?;
        // Au hasard : un numéro de processus se répète d'une machine ou d'un
        // espace de processus à l'autre.
        let mut hasard = [0; 16];
        SystemRandom::new()
            .fill(&mut hasard)
            .map_err(|_| io::Error::other("aléa du noyau indisponible"))?;
        Ok(attente.join(data_encoding::HEXLOWER.encode(&hasard)))
    }

    /// Montre à `vu` chaque fichier sous `dossier`, avec son chemin depuis la racine. Vide :
    /// tout le dépôt.
    pub(crate) fn parcourir(&self, dossier: &str, vu: &mut Vu<'_>) -> io::Result<()> {
        let (chemin, avant) = match dossier {
            "" => (self.racine.clone(), String::new()),
            d => (self.chemin(d)?, format!("{d}/")),
        };
        match vrai_dossier(&chemin)? {
            true => parcourir(&chemin, &avant, vu, &self.avance),
            false => Ok(()),
        }
    }

    /// Écrit `octets` à l'écart, puis `poser(écart, cible)` leur donne leur
    /// nom. Rien ne reste à l'écart, même si une étape échoue.
    fn passer_par_tmp(
        &self,
        nom: &str,
        octets: &[u8],
        poser: impl FnOnce(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let cible = self.chemin(nom)?;
        let dossier = cible.parent().ok_or(io::ErrorKind::InvalidInput)?;
        self.creer_dossier(dossier)?;
        let neuf = self.a_l_ecart()?;
        let fait = ecrire_ici(&neuf, octets, &self.avance).and_then(|()| poser(&neuf, &cible));
        // Déjà parti s'il a été renommé, ou jamais fini. Sinon, rendre la place.
        let _ = fs::remove_file(&neuf);
        fait?;
        self.synchroniser(dossier)
    }

    /// Ouvre un fichier ordinaire et rend sa taille. Le disque peut être
    /// hostile : ni lien, ni tube, ni périphérique.
    pub(crate) fn ouvrir_fichier(&self, nom: &str) -> io::Result<(File, u64)> {
        let faux = || io::Error::new(io::ErrorKind::InvalidData, "pas un fichier ordinaire");
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(self.chemin(nom)?)
            .map_err(|e| match e.raw_os_error() {
                Some(ELOOP) => faux(),
                _ => e,
            })?;
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Err(faux());
        }
        Ok((f, meta.len()))
    }
}

/// Vrai si c'est un dossier, faux s'il n'y a rien. Tout le reste, liens
/// compris, est une erreur.
fn vrai_dossier(chemin: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(chemin) {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(io::ErrorKind::NotADirectory.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Crée `chemin`, qui ne doit pas exister, et rend son contenu durable. En cas
/// d'échec, n'efface que ce qu'elle a créé elle-même. Chaque tranche est poussée au
/// disque : sans cela, tout attendrait le dernier appel, muet le temps de l'écrire.
fn ecrire_ici(chemin: &Path, octets: &[u8], avance: &Avance) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(chemin)?;
    let mut ecrire = || {
        let mut tranches = octets.chunks(TRANCHE).peekable();
        while let Some(t) = tranches.next() {
            f.write_all(t)?;
            // La dernière part avec le `fsync` final.
            if tranches.peek().is_some() {
                f.sync_data()?;
                avance.pas();
            }
        }
        f.sync_all()?;
        avance.pas();
        Ok(())
    };
    ecrire().inspect_err(|_| {
        let _ = fs::remove_file(chemin);
    })
}

/// Donne à `neuf` le nom `cible`, sans jamais remplacer.
fn lier(neuf: &Path, cible: &Path, octets: &[u8], avance: &Avance) -> io::Result<()> {
    use io::ErrorKind::{PermissionDenied, Unsupported};
    match fs::hard_link(neuf, cible) {
        // Pas de liens durs sur ce disque (FAT, exFAT) : écrire à la place
        // définitive. Une coupure laisserait un fichier incomplet.
        Err(e) if matches!(e.kind(), PermissionDenied | Unsupported) => {
            ecrire_ici(cible, octets, avance)
        }
        fait => fait,
    }
}

/// Reçoit le nom et l'état d'un fichier ; rien si le disque ne sait plus le dire.
pub(crate) type Vu<'a> = dyn FnMut(&str, Option<&fs::Metadata>) -> io::Result<()> + 'a;

fn parcourir(dossier: &Path, avant: &str, vu: &mut Vu<'_>, avance: &Avance) -> io::Result<()> {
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
            // Un fichier que le disque refuse ne cache pas les autres.
            Err(e) if refuse(&e) => {
                vu(&format!("{avant}{nom}"), None)?;
                continue;
            }
            autre => autre?,
        };
        avance.pas();
        if meta.is_dir() {
            parcourir(&entree.path(), &format!("{avant}{nom}/"), vu, avance)?;
        } else if meta.is_file() {
            vu(&format!("{avant}{nom}"), Some(&meta))?;
        }
    }
    Ok(())
}

/// Vrai si `dossier` a pu être effacé : il ne contenait que des dossiers vides.
fn effacer_vides(dossier: &Path, avance: &Avance) -> io::Result<bool> {
    let mut vide = true;
    for entree in fs::read_dir(dossier)? {
        let entree = entree?;
        // Un lien n'est pas un dossier : il reste, et n'est pas suivi.
        vide &= entree.file_type()?.is_dir() && effacer_vides(&entree.path(), avance)?;
    }
    avance.pas();
    if vide {
        fs::remove_dir(dossier)?;
    }
    Ok(vide)
}

impl Support for Dossier {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.passer_par_tmp(nom, octets, |neuf, cible| fs::rename(neuf, cible))
    }

    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.passer_par_tmp(nom, octets, |neuf, cible| {
            lier(neuf, cible, octets, &self.avance)
        })
    }

    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        let (mut f, total) = self.ouvrir_fichier(nom)?;
        if debut
            .checked_add(taille as u64)
            .is_none_or(|fin| fin > total)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        f.seek(SeekFrom::Start(debut))?;
        let mut octets = vec![0; taille];
        self.remplir(&mut f, &mut octets)?;
        Ok(octets)
    }

    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        let (f, total) = self.ouvrir_fichier(nom)?;
        if total > max as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut octets = Vec::with_capacity(total as usize);
        // Il a pu grandir depuis.
        let mut f = f.take(max as u64 + 1);
        while f.by_ref().take(TRANCHE as u64).read_to_end(&mut octets)? > 0 {
            self.avance.pas();
        }
        if octets.len() > max {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(octets)
    }

    fn derouler(&self, nom: &str, vu: &mut dyn FnMut(&[u8]) -> ControlFlow<()>) -> io::Result<()> {
        let (mut f, _) = self.ouvrir_fichier(nom)?;
        // Encore en mémoire, il cacherait ce que le disque a fait ; et l'y laisser en
        // chasserait ce qui sert aux services. Un refus ne change rien d'autre.
        let oublier = |f: &File| {
            let _ = fadvise(f, 0, None, Advice::DontNeed);
        };
        oublier(&f);
        let mut tranche = vec![0; DEROULE];
        loop {
            let n = f.read(&mut tranche)?;
            self.avance.pas();
            if n == 0 || vu(&tranche[..n]).is_break() {
                break;
            }
        }
        oublier(&f);
        Ok(())
    }

    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        let chemin = self.chemin(dossier)?;
        let mut liste = Vec::new();
        if vrai_dossier(&chemin)? {
            let vu = &mut |nom: &str, m: Option<&fs::Metadata>| {
                liste.push((nom.to_owned(), m.map_or(0, fs::Metadata::len)));
                Ok(())
            };
            parcourir(&chemin, "", vu, &self.avance)?;
        }
        Ok(liste)
    }

    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        fs::symlink_metadata(self.chemin(nom)?)?.modified()
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        let chemin = self.chemin(nom)?;
        fs::remove_file(&chemin)?;
        self.synchroniser(chemin.parent().ok_or(io::ErrorKind::InvalidInput)?)
    }

    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        let (source, cible) = (self.chemin(de)?, self.chemin(vers)?);
        if !fs::symlink_metadata(&source)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pas un fichier ordinaire",
            ));
        }
        let parent = |p: &Path| p.parent().map(Path::to_owned);
        let (d, v) = parent(&source)
            .zip(parent(&cible))
            .ok_or(io::ErrorKind::InvalidInput)?;
        self.creer_dossier(&v)?;
        fs::rename(&source, &cible)?;
        // L'arrivée d'abord : coupé entre les deux, le fichier a deux noms, pas zéro.
        self.synchroniser(&v)?;
        self.synchroniser(&d)
    }

    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        let chemin = self.chemin(dossier)?;
        if vrai_dossier(&chemin)? {
            effacer_vides(&chemin, &self.avance)?;
        }
        Ok(())
    }

    fn nettoyer(&self) -> io::Result<()> {
        let maintenant = SystemTime::now();
        for (nom, _) in self.lister(ATTENTE)? {
            // Seulement nos noms : 16 octets en hexadécimal.
            let a_nous = nom.len() == 32 && data_encoding::HEXLOWER.decode(nom.as_bytes()).is_ok();
            let chemin = self.racine.join(ATTENTE).join(&nom);
            let vieux = |m: fs::Metadata| {
                let age = maintenant.duration_since(m.modified().ok()?).ok()?;
                Some(m.is_file() && age > OUBLIE)
            };
            if a_nous && fs::symlink_metadata(&chemin).ok().and_then(vieux) == Some(true) {
                fs::remove_file(&chemin)?;
                self.avance.pas();
            }
        }
        Ok(())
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

    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        if self.fichiers.lock().unwrap().contains_key(nom) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.ecrire(nom, octets)
    }

    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        let debut = debut as usize;
        let f = self.fichiers.lock().unwrap();
        let octets = f.get(nom).ok_or(io::ErrorKind::NotFound)?;
        let voulu = octets.get(debut..debut + taille);
        Ok(voulu.ok_or(io::ErrorKind::UnexpectedEof)?.to_vec())
    }

    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        let f = self.fichiers.lock().unwrap();
        let octets = f.get(nom).ok_or(io::ErrorKind::NotFound)?;
        if octets.len() > max {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(octets.clone())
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

    fn date(&self, _: &str) -> io::Result<SystemTime> {
        Ok(SystemTime::now())
    }

    fn effacer(&self, nom: &str) -> io::Result<()> {
        let mut f = self.fichiers.lock().unwrap();
        f.remove(nom).ok_or(io::ErrorKind::NotFound)?;
        Ok(())
    }

    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        let mut f = self.fichiers.lock().unwrap();
        let octets = f.remove(de).ok_or(io::ErrorKind::NotFound)?;
        f.insert(vers.into(), octets);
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
        assert_eq!(d.lire("data/ab/abcd", 2, 3).unwrap(), b"234");
        for (debut, taille) in [(8, 3), (11, 0), (u64::MAX, 1), (0, usize::MAX)] {
            let e = d.lire("data/ab/abcd", debut, taille).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        }
        assert_eq!(d.lire_tout("data/ab/abcd", 10).unwrap(), b"0123456789");
        let e = d.lire_tout("data/ab/abcd", 9).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        let e = d.ecrire_neuf("data/ab/abcd", b"x").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(d.lire_tout("data/ab/abcd", 10).unwrap(), b"0123456789");
        assert_eq!(d.lister("data").unwrap(), [("ab/abcd".to_owned(), 10)]);
        assert_eq!(d.lister("tmp").unwrap(), []);
        assert_eq!(d.lister("absent").unwrap(), []);
        for (de, vers) in [("data/ab/abcd", "../dehors"), ("/etc/passwd", "x")] {
            let e = d.deplacer(de, vers).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{de} {vers}");
        }
        d.deplacer("data/ab/abcd", "corbeille/j/data/ab/abcd")
            .unwrap();
        assert_eq!(d.lister("data").unwrap(), []);
        d.effacer_vides("corbeille/j").unwrap();
        assert_eq!(d.lister("corbeille").unwrap().len(), 1);
        d.effacer("corbeille/j/data/ab/abcd").unwrap();
        d.effacer_vides("corbeille/j").unwrap();
        assert!(!racine.join("corbeille/j").exists() && racine.join("corbeille").exists());
        fs::remove_dir_all(&racine).unwrap();
        assert!(Dossier::ouvrir(&racine).is_err());
    }

    /// Un appel long se voit avancer : par tranche écrite ou lue, par entrée listée.
    #[test]
    fn long_calls_are_seen_moving() {
        let racine =
            std::env::temp_dir().join(format!("ruche-coffre-avance-{}", std::process::id()));
        fs::create_dir_all(&racine).unwrap();
        let avance = Avance::default();
        let d = Dossier::suivi(&racine, avance.clone()).unwrap();
        // Les dossiers d'abord : les créer compte aussi.
        d.ecrire("data/ab/petit", b"x").unwrap();
        let pas = |f: &dyn Fn()| {
            let avant = avance.lire();
            f();
            avance.lire() - avant
        };
        let gros: Vec<u8> = (0..4 * TRANCHE + 1).map(|i| (i / 7) as u8).collect();
        // Cinq tranches, puis le dossier.
        assert_eq!(pas(&|| d.ecrire("data/ab/gros", &gros).unwrap()), 6);
        assert_eq!(pas(&|| d.ecrire("data/ab/petit", b"y").unwrap()), 2);
        let lire = || assert!(d.lire("data/ab/gros", 0, gros.len()).unwrap() == gros);
        assert_eq!(pas(&lire), 5);
        let lire = || assert!(d.lire_tout("data/ab/gros", gros.len()).unwrap() == gros);
        assert_eq!(pas(&lire), 5);
        // `ab`, et ses deux fichiers.
        let lister = || assert_eq!(d.lister("data").unwrap().len(), 2);
        assert_eq!(pas(&lister), 3);
        fs::remove_dir_all(&racine).unwrap();
    }

    #[test]
    fn disk_without_hard_links_still_refuses_to_replace() {
        let racine = std::env::temp_dir().join(format!("ruche-coffre-fat-{}", std::process::id()));
        fs::create_dir_all(&racine).unwrap();
        // Lier un dossier rend la même erreur (EPERM) qu'un disque FAT.
        let cible = racine.join("config");
        let avance = Avance::default();
        lier(&racine, &cible, b"premier", &avance).unwrap();
        let e = lier(&racine, &cible, b"second", &avance).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&cible).unwrap(), b"premier");
        fs::remove_dir_all(&racine).unwrap();
    }

    /// Plus de descripteurs libres : l'ouverture échoue alors que le fichier
    /// d'un autre est déjà là. Dans un processus à part, bridé par `ulimit`.
    #[test]
    fn failed_open_never_erases_the_file_of_another() {
        if let Ok(racine) = std::env::var("COFFRE_BRIDE") {
            let racine = Path::new(&racine);
            let _ouverts: Vec<File> = (0..).map_while(|_| File::open("/dev/null").ok()).collect();
            assert!(ecrire_ici(&racine.join("config"), b"second", &Avance::default()).is_err());
            return;
        }
        let racine =
            std::env::temp_dir().join(format!("ruche-coffre-bride-{}", std::process::id()));
        fs::create_dir_all(&racine).unwrap();
        fs::write(racine.join("config"), b"premier").unwrap();
        let fait = std::process::Command::new("sh")
            .args(["-c", "ulimit -n 32; exec \"$0\" --exact \"$1\""])
            .arg(std::env::current_exe().unwrap())
            .arg("support::tests::failed_open_never_erases_the_file_of_another")
            .env("COFFRE_BRIDE", &racine)
            .status()
            .unwrap();
        assert!(fait.success());
        assert_eq!(fs::read(racine.join("config")).unwrap(), b"premier");
        fs::remove_dir_all(&racine).unwrap();
    }
}
