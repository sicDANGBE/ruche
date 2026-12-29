//! `ruche.generation` : à la racine d'un dépôt, le numéro du serveur qui a le droit d'y
//! écrire. Ce qui le lit ou l'écrit hors du processus enfermé est root sur l'hôte : un
//! disque de sauvegarde peut être hostile, aucun lien n'y est suivi, et seul un fichier
//! ordinaire est lu.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};

use super::processus::GENERATION;

/// Au-delà, un numéro n'est jamais lu : il reste de quoi augmenter sans fin.
pub const MAX: u64 = 1 << 40;
/// Avance qu'un disque peut avoir sur la copie de l'état. Le numéro monte d'un à chaque
/// restauration, et personne ne le signe : plus loin, quelqu'un l'a changé.
const SAUT: u64 = 1000;
/// Nos petits fichiers ne dépassent jamais cette taille.
const PETIT: u64 = 4 << 10;

/// Ce qu'un dépôt en dit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Lue {
    /// Aucun numéro : un dépôt d'avant, ou tout neuf.
    Absente,
    /// Celui-ci.
    Numero(u64),
    /// Un nombre, trop grand pour venir de Ruche.
    Absurde,
    /// Un fichier qui n'est pas de Ruche, ou abîmé.
    Illisible,
}

/// Ce que dit ce contenu.
pub fn comprendre(octets: &[u8]) -> Lue {
    let t = std::str::from_utf8(octets).unwrap_or_default().trim();
    match t.parse::<u64>() {
        Ok(n) if n <= MAX => Lue::Numero(n),
        Ok(_) => Lue::Absurde,
        Err(_) => Lue::Illisible,
    }
}

/// Si un disque peut porter `n` quand l'état, lui sûr, porte `sur`.
pub fn plausible(n: u64, sur: u64) -> bool {
    n <= sur.saturating_add(SAUT)
}

/// Dossier du dépôt `nom` d'un disque. Un lien n'en est pas un.
pub fn depot(disque: &Path, nom: &str) -> io::Result<OwnedFd> {
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC;
    let racine = rustix::fs::open(disque, flags, Mode::empty())?;
    Ok(rustix::fs::openat(
        &racine,
        nom,
        flags | OFlags::NOFOLLOW,
        Mode::empty(),
    )?)
}

/// Contenu d'un de nos petits fichiers. `InvalidData` : ce n'en est pas un.
pub fn petit(depot: BorrowedFd<'_>, nom: &str) -> io::Result<Vec<u8>> {
    let faux = || io::Error::new(io::ErrorKind::InvalidData, "pas un fichier ordinaire");
    // Ouvrir un tube n'attend pas, et ne lit rien.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = rustix::fs::openat(depot, nom, flags, Mode::empty());
    let f = f.map_err(|e| match e {
        rustix::io::Errno::LOOP => faux(),
        e => e.into(),
    })?;
    if !FileType::from_raw_mode(rustix::fs::fstat(&f)?.st_mode).is_file() {
        return Err(faux());
    }
    let mut octets = vec![];
    File::from(f).take(PETIT + 1).read_to_end(&mut octets)?;
    match octets.len() as u64 > PETIT {
        true => Err(faux()),
        false => Ok(octets),
    }
}

/// Le numéro de ce dépôt. L'erreur : le disque ne répond pas bien.
pub fn lire(depot: BorrowedFd<'_>) -> io::Result<Lue> {
    match petit(depot, GENERATION) {
        Ok(b) => Ok(comprendre(&b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Lue::Absente),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(Lue::Illisible),
        Err(e) => Err(e),
    }
}

/// L'écrit, entier ou pas du tout, à la place de ce qui y est.
pub fn ecrire(depot: BorrowedFd<'_>, n: u64) -> io::Result<()> {
    let neuf = format!("{GENERATION}.neuf");
    match rustix::fs::unlinkat(depot, &neuf, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let f = rustix::fs::openat(depot, &neuf, flags, Mode::RUSR | Mode::WUSR)?;
    let mut f = File::from(f);
    writeln!(f, "{n}")?;
    f.sync_all()?;
    rustix::fs::renameat(depot, &neuf, depot, GENERATION)?;
    Ok(rustix::fs::fsync(depot)?)
}

/// Comme [`lire`], par le nom du dépôt.
pub fn lire_dans(disque: &Path, nom: &str) -> io::Result<Lue> {
    lire(depot(disque, nom)?.as_fd())
}

/// Comme [`ecrire`], par le nom du dépôt.
pub fn ecrire_dans(disque: &Path, nom: &str, n: u64) -> io::Result<()> {
    ecrire(depot(disque, nom)?.as_fd(), n)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn only_a_plain_file_with_a_sane_number_is_read() {
        let d = tempfile::tempdir().unwrap();
        let depot_ici = d.path().join("machine-1-1");
        std::fs::create_dir(&depot_ici).unwrap();
        let f = depot_ici.join(GENERATION);
        let lue = || lire_dans(d.path(), "machine-1-1").unwrap();
        assert_eq!(lue(), Lue::Absente);
        for (texte, voulue) in [
            ("3\n".to_owned(), Lue::Numero(3)),
            (MAX.to_string(), Lue::Numero(MAX)),
            ((MAX + 1).to_string(), Lue::Absurde),
            (u64::MAX.to_string(), Lue::Absurde),
            (format!("{}0", u64::MAX), Lue::Illisible),
            ("x".into(), Lue::Illisible),
            (String::new(), Lue::Illisible),
            (" ".repeat(9000), Lue::Illisible),
        ] {
            std::fs::write(&f, &texte).unwrap();
            assert_eq!(lue(), voulue, "{texte}");
        }
        std::fs::remove_file(&f).unwrap();
        let victime = d.path().join("victime");
        std::fs::write(&victime, "5\n").unwrap();
        symlink(&victime, &f).unwrap();
        assert_eq!(lue(), Lue::Illisible);
        // Un tube : ni attente, ni lecture.
        std::fs::remove_file(&f).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &f,
            FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        assert_eq!(lue(), Lue::Illisible);

        ecrire_dans(d.path(), "machine-1-1", 8).unwrap();
        assert_eq!(lue(), Lue::Numero(8));
        assert_eq!(std::fs::read(&victime).unwrap(), b"5\n");
        symlink(&depot_ici, d.path().join("machine-1-2")).unwrap();
        assert!(lire_dans(d.path(), "machine-1-2").is_err());
        assert!(ecrire_dans(d.path(), "machine-1-2", 9).is_err());
    }
}
