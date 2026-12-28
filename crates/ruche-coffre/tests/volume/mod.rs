//! Volumes d'essai et leur copie, pour `ecrire` et `lire`.
#![allow(dead_code)] // chacun n'en emploie qu'une partie

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, lchown};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use ruche_coffre::{Choix, CoffreError, Copie, Depot, Empreinte, Instantane, Origine};
use rustix::fs::XattrFlags;

use crate::commun::Essai;

pub const BASE: u32 = 300_000;

/// Octets sans motif, toujours les mêmes pour une graine.
pub struct Hasard(pub u64);

impl Read for Hasard {
    fn read(&mut self, tampon: &mut [u8]) -> io::Result<usize> {
        for morceau in tampon.chunks_mut(8) {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            morceau.copy_from_slice(&self.0.to_le_bytes()[..morceau.len()]);
        }
        Ok(tampon.len())
    }
}

pub fn hasard(taille: usize, graine: u64) -> Vec<u8> {
    let mut octets = vec![0; taille];
    Hasard(graine).read_exact(&mut octets).unwrap();
    octets
}

pub fn volume(essai: &Essai) -> PathBuf {
    let v = essai.0.join("volume");
    fs::create_dir(&v).unwrap();
    v
}

pub fn ouvrir(dossier: &Path) -> OwnedFd {
    File::open(dossier).unwrap().into()
}

pub fn origine() -> Origine {
    Origine {
        machine: "dsm01".into(),
        service: "essai/web".into(),
        // Les fichiers d'essai viennent d'être écrits : sans cette avance,
        // la copie suivante les relirait par prudence.
        date: SystemTime::now() + Duration::from_secs(5),
    }
}

pub fn choix(dossiers: &[&str], exclure: &[&str]) -> Choix {
    let liste = |l: &[&str]| l.iter().map(|d| (*d).to_owned()).collect();
    Choix {
        dossiers: liste(dossiers),
        exclure: liste(exclure),
        base_uid: 0,
    }
}

/// Copie `volume` sous le nom `data`.
pub fn copier(depot: &mut Depot, volume: &Path, choix: &Choix) -> Result<Instantane, CoffreError> {
    let mut copie = Copie::commencer(depot, origine())?;
    copie.dossier(ouvrir(volume), "data", choix)?;
    copie.finir()
}

pub fn attribut(chemin: &Path, nom: &str, valeur: &[u8]) {
    rustix::fs::lsetxattr(chemin, nom, valeur, XattrFlags::empty()).unwrap();
}

pub fn attribut_lu(chemin: &Path, nom: &str) -> Option<Vec<u8>> {
    let mut valeur = vec![0; 65536];
    let n = rustix::fs::lgetxattr(chemin, nom, &mut valeur).ok()?;
    valeur.truncate(n);
    Some(valeur)
}

/// Tout ce qu'une restauration doit rendre, une ligne par fichier.
pub fn etat(dossier: &Path, base: u32) -> Vec<String> {
    fn suivre(d: &Path, racine: &Path, base: u32, lignes: &mut Vec<String>) {
        let m = fs::symlink_metadata(d).unwrap();
        let contenu = if m.is_file() {
            Empreinte::de(&fs::read(d).unwrap()).to_string()
        } else if m.is_symlink() {
            format!("{:?}", fs::read_link(d).unwrap())
        } else {
            String::new()
        };
        lignes.push(format!(
            "{:?} {:o} {}:{} {}.{} {:x} {:?} {contenu}",
            d.strip_prefix(racine).unwrap(),
            m.mode(),
            m.uid() - base,
            m.gid() - base,
            m.mtime(),
            m.mtime_nsec(),
            m.rdev(),
            attribut_lu(d, "user.essai"),
        ));
        if m.is_dir() {
            for e in fs::read_dir(d).unwrap() {
                suivre(&e.unwrap().path(), racine, base, lignes);
            }
        }
    }
    let mut lignes = Vec::new();
    suivre(dossier, dossier, base, &mut lignes);
    lignes.sort();
    lignes
}

pub fn donner(d: &Path) {
    let m = fs::symlink_metadata(d).unwrap();
    lchown(d, Some(BASE + m.uid()), Some(BASE + m.gid())).unwrap();
    if m.is_dir() {
        for e in fs::read_dir(d).unwrap() {
            donner(&e.unwrap().path());
        }
    }
    if !m.is_symlink() {
        fs::set_permissions(d, m.permissions()).unwrap();
    }
}

/// Dossier où monter quelque chose, démonté à la fin.
pub struct Monte(PathBuf);

impl Monte {
    pub fn new(args: &[&str], ici: &Path) -> Self {
        fs::create_dir_all(ici).unwrap();
        let s = Command::new("mount").args(args).arg(ici).status();
        assert!(s.unwrap().success(), "mount demande root");
        Monte(ici.to_owned())
    }

    pub fn tmpfs(ici: &Path) -> Self {
        Self::new(&["-t", "tmpfs", "essai"], ici)
    }
}

impl Drop for Monte {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.0).status();
    }
}
