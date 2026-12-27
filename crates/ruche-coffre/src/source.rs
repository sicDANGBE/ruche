//! Lecture d'un volume. Un conteneur y écrit pendant que nous lisons, et peut
//! nous être hostile : aucune ouverture ne suit de lien ni ne sort du dossier.

use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, OwnedFd};

use data_encoding::BASE64;
use rustix::fs::{Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::{Errno, Result};

use crate::arbre::{Attribut, Genre, Noeud, citer, date, mode};

/// Ce que l'instance voit d'un propriétaire hors de sa plage : personne.
const PERSONNE: u32 = 65_534;
/// Plus grande liste d'attributs, et plus grande valeur, pour le noyau.
const MAX_ATTRIBUT: usize = 64 << 10;

/// Ouvre `chemin` sous `dossier`, pour le lire. Un lien, où qu'il soit, est une
/// erreur, et un tube n'attend pas.
pub(crate) fn ouvrir(
    dossier: impl AsFd,
    chemin: impl rustix::path::Arg,
    genre: Genre,
) -> Result<OwnedFd> {
    let mut options = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if genre == Genre::Dossier {
        options |= OFlags::DIRECTORY;
    }
    let dedans = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    rustix::fs::openat2(dossier, chemin, options, Mode::empty(), dedans)
}

/// Vrai si l'erreur dit que le fichier vient d'être effacé ou remplacé.
pub(crate) fn deplace(e: Errno) -> bool {
    matches!(
        e,
        Errno::NOENT
            | Errno::LOOP
            | Errno::NOTDIR
            | Errno::ISDIR
            | Errno::NXIO
            | Errno::XDEV
            | Errno::AGAIN
    )
}

/// Noms d'un dossier, triés, et vrai pour ceux qui semblent être des dossiers.
#[inline(never)]
pub(crate) fn lister(dossier: impl AsFd) -> Result<Vec<(CString, bool)>> {
    let mut noms = Vec::new();
    for entree in Dir::read_from(&dossier)? {
        let entree = entree?;
        let nom = entree.file_name();
        if matches!(nom.to_bytes(), b"." | b"..") {
            continue;
        }
        // Certains disques ne le disent pas dans la liste.
        let genre = match entree.file_type() {
            FileType::Unknown => infos(&dossier, nom).map_or(FileType::Unknown, |s| type_de(&s)),
            genre => genre,
        };
        noms.push((nom.to_owned(), genre == FileType::Directory));
    }
    noms.sort_unstable();
    noms.dedup_by(|a, b| a.0 == b.0);
    Ok(noms)
}

/// Informations d'un fichier, ou du lien lui-même.
pub(crate) fn infos(dossier: impl AsFd, nom: &CStr) -> Result<Stat> {
    rustix::fs::statat(dossier, nom, rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
}

pub(crate) fn type_de(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

/// Propriétaire vu de l'instance dont la plage commence à `base`.
fn relatif(id: u32, base: u32) -> u32 {
    id.checked_sub(base).unwrap_or(PERSONNE)
}

/// Dates de contenu et de description : elles changent à chaque écriture.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
pub(crate) fn dates(stat: &Stat) -> [(i64, i32); 2] {
    [
        (stat.st_mtime as i64, stat.st_mtime_nsec as i32),
        (stat.st_ctime as i64, stat.st_ctime_nsec as i32),
    ]
}

/// Nœud d'un fichier, sans son contenu ni ses attributs.
#[inline(never)]
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
pub(crate) fn noeud(nom: &[u8], genre: Genre, stat: &Stat, base: u32) -> Box<Noeud> {
    let [mtime, ctime] = dates(stat).map(|(s, n)| date(s, n));
    let special = matches!(genre, Genre::Bloc | Genre::Caractere);
    Box::new(Noeud {
        name: citer(nom),
        genre,
        mode: mode(stat.st_mode, genre),
        // Comme restic : lire un fichier change sa date d'accès, l'arbre
        // serait neuf à chaque copie.
        atime: mtime.clone(),
        mtime,
        ctime,
        uid: relatif(stat.st_uid, base),
        gid: relatif(stat.st_gid, base),
        inode: stat.st_ino as u64,
        device_id: stat.st_dev as u64,
        size: if genre == Genre::Fichier {
            stat.st_size as u64
        } else {
            0
        },
        links: if genre == Genre::Dossier {
            0
        } else {
            stat.st_nlink as u64
        },
        device: if special { stat.st_rdev as u64 } else { 0 },
        ..Noeud::default()
    })
}

/// Attributs étendus d'un fichier ouvert, triés par nom.
pub(crate) fn attributs(fichier: impl AsFd, base: u32) -> Result<Vec<Attribut>> {
    match rustix::fs::flistxattr_query(&fichier) {
        Ok(0) | Err(Errno::NOTSUP) => return Ok(Vec::new()),
        autre => autre?,
    };
    let mut noms = vec![0; MAX_ATTRIBUT];
    let taille = rustix::fs::flistxattr(&fichier, &mut noms)?;
    let mut valeur = vec![0; MAX_ATTRIBUT];
    let mut liste = Vec::new();
    for nom in noms[..taille].split(|o| *o == 0) {
        if nom.is_empty() || !utile(nom) {
            continue;
        }
        let taille = match rustix::fs::fgetxattr(&fichier, nom, &mut valeur) {
            // Enlevé depuis la liste.
            Err(Errno::NODATA) => continue,
            autre => autre?,
        };
        let valeur = &mut valeur[..taille];
        deplacer(nom, valeur, base);
        liste.push(Attribut {
            name: String::from_utf8_lossy(nom).into_owned(),
            value: BASE64.encode(valeur),
        });
    }
    liste.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(liste)
}

const CAPACITES: &[u8] = b"security.capability";
const DROITS: [&[u8]; 2] = [b"system.posix_acl_access", b"system.posix_acl_default"];

/// Faux pour ce que le noyau pose pour lui-même : étiquettes SELinux, sceaux
/// IMA, notes d'overlayfs. Ailleurs, cela n'a pas de sens ou est refusé.
fn utile(nom: &[u8]) -> bool {
    nom == CAPACITES
        || DROITS.contains(&nom)
        || ![&b"security."[..], b"system.", b"trusted.overlay."]
            .iter()
            .any(|p| nom.starts_with(p))
}

/// Rend relatifs les propriétaires écrits dans la valeur : la plage de
/// l'instance aura changé à la restauration.
fn deplacer(nom: &[u8], valeur: &mut [u8], base: u32) {
    let changer = |id: &mut [u8]| {
        if let Ok(lu) = <[u8; 4]>::try_from(&*id) {
            id.copy_from_slice(&relatif(u32::from_le_bytes(lu), base).to_le_bytes());
        }
    };
    if DROITS.contains(&nom) {
        // Version (4), puis sorte (2), droits (2) et identité (4). Seules les
        // sortes 2 (utilisateur) et 8 (groupe) nomment quelqu'un.
        for entree in valeur.get_mut(4..).unwrap_or_default().chunks_mut(8) {
            if let [2 | 8, 0, _, _, id @ ..] = entree {
                changer(id);
            }
        }
    } else if nom == CAPACITES && valeur.len() == 24 {
        // Version 3 : le root pour qui la capacité vaut est à la fin.
        changer(&mut valeur[20..]);
    }
}
