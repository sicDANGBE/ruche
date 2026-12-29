//! Décompression d'une couche dans un dossier neuf, au format attendu par
//! overlayfs (marqueurs de suppression en périphériques caractère 0:0,
//! dossiers opaques en attribut étendu `trusted.overlay.opaque`).
//!
//! Règles de sécurité :
//! - tout chemin contenant `..` est refusé ;
//! - on n'écrit jamais à travers un lien symbolique : chaque parent est
//!   vérifié sans suivre les liens, et les fichiers sont créés avec
//!   `O_EXCL` après suppression de l'entrée précédente ;
//! - les bits setuid et setgid des fichiers sont retirés, les capacités de
//!   fichier (xattr `security.capability`) ne sont pas recopiées ;
//! - les nœuds de périphérique sont ignorés : le runtime fournit `/dev`.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::faits::{Collector, Entry};
use crate::place::Suivi;
use crate::{ImageError, LayerFacts};

const WHITEOUT_PREFIX: &str = ".wh.";
const OPAQUE_MARKER: &str = ".wh..wh..opq";
/// En-tête pax qui porte les capacités d'un fichier.
const CAPS_PAX: &[u8] = b"SCHILY.xattr.security.capability";
pub(crate) const OPAQUE_XATTR: &str = "trusted.overlay.opaque";

/// Décompresse `blob` (tar, éventuellement gzip) dans `dest`, qui doit
/// exister et être vide, et relève les faits de la couche.
pub(crate) fn extract_layer(
    blob: &Path,
    dest: &Path,
    layer: &str,
    suivi: &Suivi,
) -> Result<LayerFacts, ImageError> {
    let suivi = Some(suivi);
    Extractor { dest, layer, suivi }.run(open_tar(blob, layer)?)
}

/// Relève les faits d'une couche sans rien écrire.
pub(crate) fn scan_layer(blob: &Path, layer: &str) -> Result<LayerFacts, ImageError> {
    let (dest, suivi) = (Path::new(""), None);
    Extractor { dest, layer, suivi }.run(open_tar(blob, layer)?)
}

fn open_tar(blob: &Path, layer: &str) -> Result<Box<dyn Read>, ImageError> {
    let mut file = File::open(blob).map_err(|e| ImageError::io(blob, e))?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).map_err(|e| ImageError::io(blob, e))?;
    drop(file);
    let file = BufReader::new(File::open(blob).map_err(|e| ImageError::io(blob, e))?);
    match &magic[..n] {
        [0x1f, 0x8b, ..] => Ok(Box::new(flate2::read::MultiGzDecoder::new(file))),
        [0x28, 0xb5, 0x2f, 0xfd] => Err(ImageError::Unsupported(format!(
            "couche {layer} compressée en zstd"
        ))),
        _ => Ok(Box::new(file)),
    }
}

pub(crate) fn is_file(kind: tar::EntryType) -> bool {
    use tar::EntryType as T;
    matches!(kind, T::Regular | T::Continuous | T::GNUSparse)
}

struct Extractor<'a> {
    dest: &'a Path,
    layer: &'a str,
    /// `None` : rien n'est écrit.
    suivi: Option<&'a Suivi<'a>>,
}

impl Extractor<'_> {
    fn traversal(&self, path: &Path) -> ImageError {
        ImageError::PathTraversal {
            layer: self.layer.to_string(),
            path: path.display().to_string(),
        }
    }

    fn invalid(&self, message: impl Into<String>) -> ImageError {
        ImageError::InvalidLayer {
            layer: self.layer.to_string(),
            message: message.into(),
        }
    }

    fn io(&self, path: &Path) -> impl FnOnce(std::io::Error) -> ImageError {
        let path = path.to_path_buf();
        move |e| ImageError::io(path, e)
    }

    /// Lit toutes les entrées, et les pose dans `dest` s'il y a un suivi.
    fn run(&self, reader: Box<dyn Read>) -> Result<LayerFacts, ImageError> {
        let mut facts = Collector::default();
        let mut archive = tar::Archive::new(reader);
        let entries = archive.entries().map_err(|e| self.invalid(e.to_string()))?;
        for entry in entries {
            let mut entry = entry.map_err(|e| self.invalid(e.to_string()))?;
            let raw = entry.path_bytes().into_owned();
            let Some(rel) = self.normalize(Path::new(OsStr::from_bytes(&raw)))? else {
                continue;
            };
            let name = rel
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent = rel.parent().unwrap_or(Path::new("")).to_path_buf();
            match self.suivi {
                Some(s) => s.entree()?,
                None if name.starts_with(WHITEOUT_PREFIX) => continue,
                None => {}
            }
            if name == OPAQUE_MARKER {
                let dir = self.ensure_dir(&parent)?;
                rustix::fs::lsetxattr(&dir, OPAQUE_XATTR, b"y", rustix::fs::XattrFlags::empty())
                    .map_err(|e| ImageError::io(&dir, e.into()))?;
                continue;
            }
            if let Some(hidden) = name.strip_prefix(WHITEOUT_PREFIX) {
                if hidden.is_empty() || hidden == "." || hidden == ".." {
                    return Err(self.traversal(&rel));
                }
                let dir = self.ensure_dir(&parent)?;
                let target = dir.join(hidden);
                self.remove_existing(&target, false)?;
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    &target,
                    rustix::fs::FileType::CharacterDevice,
                    rustix::fs::Mode::empty(),
                    rustix::fs::makedev(0, 0),
                )
                .map_err(|e| ImageError::io(&target, e.into()))?;
                continue;
            }
            let header = entry.header().clone();
            let mode = header.mode().unwrap_or(0o644);
            let kind = header.entry_type();
            let link = if kind == tar::EntryType::Link {
                let link = entry
                    .link_name_bytes()
                    .ok_or_else(|| self.invalid(format!("lien sans cible : {}", rel.display())))?
                    .into_owned();
                let link = self.normalize(Path::new(OsStr::from_bytes(&link)))?;
                Some(link.ok_or_else(|| self.traversal(&rel))?)
            } else {
                None
            };
            let caps = entry
                .pax_extensions()
                .map_err(|e| self.invalid(e.to_string()))?
                .into_iter()
                .flatten()
                .flatten()
                .any(|x| x.key_bytes() == CAPS_PAX);
            facts.entry(&Entry {
                path: &rel,
                kind,
                mode,
                mtime: header.mtime().ok(),
                caps,
                link: link.as_deref(),
            });
            let Some(suivi) = self.suivi else {
                if is_file(kind) {
                    facts
                        .copy(&rel, &mut entry, &mut std::io::sink())
                        .map_err(|e| self.invalid(e.to_string()))?;
                }
                continue;
            };
            let dir = self.ensure_dir(&parent)?;
            let target = dir.join(&name);
            match kind {
                tar::EntryType::Directory => {
                    match fs::symlink_metadata(&target) {
                        Ok(m) if m.is_dir() => {}
                        Ok(_) => {
                            self.remove_existing(&target, false)?;
                            fs::create_dir(&target).map_err(self.io(&target))?;
                        }
                        Err(_) => fs::create_dir(&target).map_err(self.io(&target))?,
                    }
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o7777))
                        .map_err(self.io(&target))?;
                }
                k if is_file(k) => {
                    self.remove_existing(&target, true)?;
                    let out = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&target)
                        .map_err(self.io(&target))?;
                    facts
                        .copy(&rel, &mut entry, &mut suivi.suivre(out))
                        .map_err(|e| suivi.cause(ImageError::io(&target, e)))?;
                    // Retire setuid/setgid : défense en profondeur, en plus de no_new_privs.
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o1777))
                        .map_err(self.io(&target))?;
                }
                tar::EntryType::Symlink => {
                    let link = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            self.invalid(format!("lien sans cible : {}", rel.display()))
                        })?
                        .into_owned();
                    self.remove_existing(&target, true)?;
                    std::os::unix::fs::symlink(OsStr::from_bytes(&link), &target)
                        .map_err(self.io(&target))?;
                }
                tar::EntryType::Link => {
                    let src = self.check_existing(link.as_deref().unwrap_or(&rel))?;
                    self.remove_existing(&target, true)?;
                    fs::hard_link(&src, &target).map_err(self.io(&target))?;
                }
                // Périphériques, FIFO, en-têtes globaux : ignorés.
                _ => continue,
            }
            // Propriétaire d'origine ; sans droits suffisants (tests sans root) on garde le nôtre.
            let uid = header.uid().ok().and_then(|u| u32::try_from(u).ok());
            let gid = header.gid().ok().and_then(|g| u32::try_from(g).ok());
            if let (Some(uid), Some(gid)) = (uid, gid) {
                let r = rustix::fs::chownat(
                    rustix::fs::CWD,
                    &target,
                    Some(rustix::fs::Uid::from_raw(uid)),
                    Some(rustix::fs::Gid::from_raw(gid)),
                    rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
                );
                if let Err(e) = r
                    && e != rustix::io::Errno::PERM
                {
                    return Err(ImageError::io(&target, e.into()));
                }
                // chown efface setuid/setgid des dossiers : on remet le mode.
                if kind == tar::EntryType::Directory {
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o7777))
                        .map_err(self.io(&target))?;
                }
            }
        }
        Ok(facts.finish())
    }

    /// Chemin relatif sans `.` ni `/` initial ; `..` refusé ; `None` pour la racine.
    fn normalize(&self, path: &Path) -> Result<Option<PathBuf>, ImageError> {
        let mut out = PathBuf::new();
        for c in path.components() {
            match c {
                Component::Normal(p) => out.push(p),
                Component::CurDir | Component::RootDir => {}
                Component::ParentDir | Component::Prefix(_) => return Err(self.traversal(path)),
            }
        }
        Ok((!out.as_os_str().is_empty()).then_some(out))
    }

    /// Crée les dossiers parents en refusant tout lien symbolique en chemin.
    fn ensure_dir(&self, rel: &Path) -> Result<PathBuf, ImageError> {
        let mut cur = self.dest.to_path_buf();
        for c in rel.components() {
            cur.push(c);
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => return Err(self.traversal(rel)),
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(self.invalid(format!("{} n'est pas un dossier", rel.display())));
                }
                Err(_) => fs::create_dir(&cur).map_err(self.io(&cur))?,
            }
        }
        Ok(cur)
    }

    /// Vérifie qu'un chemin existe dans la couche sans traverser de lien.
    fn check_existing(&self, rel: &Path) -> Result<PathBuf, ImageError> {
        let mut cur = self.dest.to_path_buf();
        let n = rel.components().count();
        for (i, c) in rel.components().enumerate() {
            cur.push(c);
            match fs::symlink_metadata(&cur) {
                Ok(m) if i + 1 < n && !m.is_dir() => return Err(self.traversal(rel)),
                Ok(_) => {}
                Err(_) => {
                    return Err(self.invalid(format!(
                        "lien physique vers {} absent de cette couche (non pris en charge)",
                        rel.display()
                    )));
                }
            }
        }
        Ok(cur)
    }

    /// Supprime l'entrée précédente du même nom (sans suivre les liens).
    fn remove_existing(&self, target: &Path, keep_dirs: bool) -> Result<(), ImageError> {
        match fs::symlink_metadata(target) {
            Ok(m) if m.is_dir() && keep_dirs => Err(self.invalid(format!(
                "{} remplace un dossier par un fichier",
                target.display()
            ))),
            Ok(m) if m.is_dir() => fs::remove_dir_all(target).map_err(self.io(target)),
            Ok(_) => fs::remove_file(target).map_err(self.io(target)),
            Err(_) => Ok(()),
        }
    }
}
