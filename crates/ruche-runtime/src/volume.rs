//! Volumes chiffrés par namespace (fscrypt v2, AES-256-XTS / AES-256-CTS)
//! et fichier d'époque d'isolement.
//!
//! La clé d'un namespace est ajoutée au trousseau du système de fichiers
//! (`FS_IOC_ADD_ENCRYPTION_KEY`) ; le noyau renvoie son identifiant, posé
//! comme politique sur le dossier vide du volume. Retirer la clé rend le
//! contenu illisible, noms de fichiers compris.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::RenameFlags;

use crate::RuntimeError;
use crate::spec::UidRange;

/// Taille d'une clé de namespace (512 bits, comme fscrypt l'attend pour XTS).
pub const KEY_LEN: usize = 64;

const FS_IOC_SET_ENCRYPTION_POLICY: libc::c_ulong = 0x800C_6613;
const FS_IOC_ADD_ENCRYPTION_KEY: libc::c_ulong = 0xC050_6617;
const FS_IOC_REMOVE_ENCRYPTION_KEY: libc::c_ulong = 0xC040_6618;
const KEY_SPEC_TYPE_IDENTIFIER: u32 = 2;
const MODE_AES_256_XTS: u8 = 1;
const MODE_AES_256_CTS: u8 = 4;
const POLICY_FLAGS_PAD_32: u8 = 0x03;

#[repr(C)]
struct KeySpecifier {
    ty: u32,
    reserved: u32,
    u: [u8; 32],
}

#[repr(C)]
struct AddKeyArg {
    key_spec: KeySpecifier,
    raw_size: u32,
    key_id: u32,
    reserved: [u32; 8],
    raw: [u8; KEY_LEN],
}

#[repr(C)]
struct RemoveKeyArg {
    key_spec: KeySpecifier,
    removal_status_flags: u32,
    reserved: [u32; 5],
}

#[repr(C)]
struct PolicyV2 {
    version: u8,
    contents_mode: u8,
    filenames_mode: u8,
    flags: u8,
    reserved: [u8; 4],
    identifier: [u8; 16],
}

#[allow(unsafe_code)]
fn ioctl<T>(fd: &File, request: libc::c_ulong, arg: &mut T) -> std::io::Result<()> {
    // SAFETY: `arg` est une structure #[repr(C)] conforme à l'en-tête
    // <linux/fscrypt.h> pour cette requête, vivante pendant l'appel ; le
    // descripteur est ouvert. Le noyau ne lit ou n'écrit que sa taille.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg as *mut T) };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Ajoute la clé au système de fichiers qui contient `fs_path` ; renvoie son identifiant.
pub fn add_key(fs_path: &Path, key: &[u8; KEY_LEN]) -> Result<[u8; 16], RuntimeError> {
    let f = File::open(fs_path).map_err(|e| RuntimeError::io(fs_path, e))?;
    let mut arg = AddKeyArg {
        key_spec: KeySpecifier {
            ty: KEY_SPEC_TYPE_IDENTIFIER,
            reserved: 0,
            u: [0; 32],
        },
        raw_size: KEY_LEN as u32,
        key_id: 0,
        reserved: [0; 8],
        raw: *key,
    };
    let r = ioctl(&f, FS_IOC_ADD_ENCRYPTION_KEY, &mut arg);
    arg.raw = [0; KEY_LEN];
    r.map_err(|e| RuntimeError::io(fs_path, e))?;
    let mut id = [0u8; 16];
    id.copy_from_slice(&arg.key_spec.u[..16]);
    Ok(id)
}

/// Retire la clé (verrouille tous les volumes qui l'utilisent).
pub fn remove_key(fs_path: &Path, identifier: &[u8; 16]) -> Result<(), RuntimeError> {
    let f = File::open(fs_path).map_err(|e| RuntimeError::io(fs_path, e))?;
    let mut u = [0u8; 32];
    u[..16].copy_from_slice(identifier);
    let mut arg = RemoveKeyArg {
        key_spec: KeySpecifier {
            ty: KEY_SPEC_TYPE_IDENTIFIER,
            reserved: 0,
            u,
        },
        removal_status_flags: 0,
        reserved: [0; 5],
    };
    ioctl(&f, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut arg).map_err(|e| RuntimeError::io(fs_path, e))
}

/// Emplacement du volume `root/<namespace>/<nom>`.
pub fn volume_dir(root: &Path, namespace: &str, name: &str) -> PathBuf {
    root.join(namespace.replace('/', "_")).join(name)
}

/// Dossier chiffré du volume `root/<namespace>/<nom>`, créé au besoin, possédé
/// par le root du conteneur. La clé du namespace doit déjà être ajoutée
/// (`add_key`) ; `identifier` est son identifiant.
pub fn ensure_volume(
    root: &Path,
    namespace: &str,
    name: &str,
    identifier: &[u8; 16],
    range: UidRange,
) -> Result<PathBuf, RuntimeError> {
    let dir = volume_dir(root, namespace, name);
    let ns_dir = dir.parent().unwrap_or(root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o711)
        .create(ns_dir)
        .map_err(|e| RuntimeError::io(ns_dir, e))?;
    let fresh = !dir.exists();
    if fresh {
        fs::create_dir(&dir).map_err(|e| RuntimeError::io(&dir, e))?;
        let f = File::open(&dir).map_err(|e| RuntimeError::io(&dir, e))?;
        let mut policy = PolicyV2 {
            version: 2,
            contents_mode: MODE_AES_256_XTS,
            filenames_mode: MODE_AES_256_CTS,
            flags: POLICY_FLAGS_PAD_32,
            reserved: [0; 4],
            identifier: *identifier,
        };
        if let Err(e) = ioctl(&f, FS_IOC_SET_ENCRYPTION_POLICY, &mut policy) {
            let _ = fs::remove_dir(&dir);
            return Err(RuntimeError::io(&dir, e));
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| RuntimeError::io(&dir, e))?;
        std::os::unix::fs::chown(&dir, Some(range.start), Some(range.start))
            .map_err(|e| RuntimeError::io(&dir, e))?;
    }
    Ok(dir)
}

/// Fichier d'époque, à côté du volume (hors de portée du conteneur).
fn fence_file(vol: &Path) -> PathBuf {
    let mut name = vol
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".fence");
    vol.with_file_name(name)
}

/// Enregistre l'époque de l'instance qui prend le volume.
pub fn write_fence(vol: &Path, epoch: u64) -> Result<(), RuntimeError> {
    let path = fence_file(vol);
    let tmp = path.with_extension("fence.tmp");
    fs::write(&tmp, epoch.to_string()).map_err(|e| RuntimeError::io(&tmp, e))?;
    fs::rename(&tmp, &path).map_err(|e| RuntimeError::io(&path, e))
}

/// Époque périmée : une instance plus récente a pris le volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("époque {mine} périmée : le volume appartient à l'époque {current}")]
pub struct Stale {
    /// Époque de l'appelant.
    pub mine: u64,
    /// Époque enregistrée.
    pub current: u64,
}

/// Vérifie que `epoch` est toujours la plus récente pour ce volume.
pub fn check_fence(vol: &Path, epoch: u64) -> Result<(), Stale> {
    let current = fs::read_to_string(fence_file(vol))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if current > epoch {
        Err(Stale {
            mine: epoch,
            current,
        })
    } else {
        Ok(())
    }
}

/// Inode d'un dossier : il le suit d'un endroit à l'autre. `None` s'il n'est
/// pas là.
pub fn numero(dir: &Path) -> Result<Option<u64>, RuntimeError> {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(dir) {
        Ok(m) => Ok(Some(m.ino())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RuntimeError::io(dir, e)),
    }
}

fn renommer(de: &Path, vers: &Path, flags: RenameFlags) -> Result<(), RuntimeError> {
    let ici = rustix::fs::CWD;
    rustix::fs::renameat_with(ici, de, ici, vers, flags)
        .map_err(|e| RuntimeError::io(vers, e.into()))?;
    // Sur le disque avant la suite : une coupure de courant ne doit pas rendre
    // l'ordre des étapes.
    for d in [vers.parent(), de.parent()].into_iter().flatten() {
        let ouvert = File::open(d).and_then(|f| f.sync_all());
        ouvert.map_err(|e| RuntimeError::io(d, e))?;
    }
    Ok(())
}

fn deplacer(de: &Path, vers: &Path) -> Result<(), RuntimeError> {
    if let Some(d) = vers.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(d)
            .map_err(|e| RuntimeError::io(d, e))?;
    }
    renommer(de, vers, RenameFlags::NOREPLACE)
}

/// Met le volume `neuf` à la place d'`actuel`, qui va dans `garde`. L'un des
/// deux peut manquer. `garde` ne doit pas exister ; son dossier est créé.
///
/// Le service doit être arrêté. Il a toujours un volume entier à sa place : le
/// neuf passe d'abord par `garde`, puis les deux s'échangent d'un coup. L'ancien
/// n'est donc jamais dans `neuf`, qu'une reprise efface. Une coupure se défait
/// avec [`defaire`].
pub fn echanger(actuel: &Path, neuf: &Path, garde: &Path) -> Result<(), RuntimeError> {
    match (numero(actuel)?, numero(neuf)?) {
        (Some(_), Some(_)) => {
            deplacer(neuf, garde)?;
            renommer(garde, actuel, RenameFlags::EXCHANGE)
        }
        (None, Some(_)) => deplacer(neuf, actuel),
        (Some(_), None) => deplacer(actuel, garde),
        (None, None) => Ok(()),
    }
}

/// Défait [`echanger`], même coupé en route : l'ancien volume revient, et le neuf
/// retourne dans `neuf`. `numero_neuf` : son [`numero`] d'avant l'échange. Le
/// refaire ne change rien.
pub fn defaire(
    actuel: &Path,
    neuf: &Path,
    garde: &Path,
    numero_neuf: Option<u64>,
) -> Result<(), RuntimeError> {
    let Some(n) = numero_neuf else {
        return match (numero(actuel)?, numero(garde)?) {
            (None, Some(_)) => deplacer(garde, actuel),
            _ => Ok(()),
        };
    };
    if numero(actuel)? == Some(n) {
        if numero(garde)?.is_none() {
            return deplacer(actuel, neuf);
        }
        renommer(garde, actuel, RenameFlags::EXCHANGE)?;
    }
    match numero(garde)? == Some(n) {
        true => deplacer(garde, neuf),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `actuel`, `neuf` et `garde`, dans trois dossiers à part.
    struct Lieux(tempfile::TempDir);

    impl Lieux {
        fn new(presents: &[&str]) -> Self {
            let l = Lieux(tempfile::tempdir().unwrap());
            for n in presents {
                fs::create_dir_all(l.chemin(n)).unwrap();
                fs::write(l.chemin(n).join("quoi"), n).unwrap();
            }
            l
        }

        fn chemin(&self, n: &str) -> PathBuf {
            self.0.path().join(n).join("data")
        }

        fn trois(&self) -> [PathBuf; 3] {
            ["actuel", "neuf", "garde"].map(|n| self.chemin(n))
        }

        /// Ce qu'il y a aux trois endroits.
        fn vu(&self) -> [Option<String>; 3] {
            self.trois()
                .map(|p| fs::read_to_string(p.join("quoi")).ok())
        }
    }

    fn mots(m: [&str; 3]) -> [Option<String>; 3] {
        m.map(|m| (!m.is_empty()).then(|| m.to_owned()))
    }

    #[test]
    fn swap_puts_the_new_volume_in_place_and_keeps_the_old_one() {
        let cas: [(&[&str], [&str; 3]); 3] = [
            (&["actuel", "neuf"], ["neuf", "", "actuel"]),
            // Le volume n'avait jamais été créé.
            (&["neuf"], ["neuf", "", ""]),
            // Rien ne le remplace : il est seulement mis de côté.
            (&["actuel"], ["", "", "actuel"]),
        ];
        for (presents, voulu) in cas {
            let l = Lieux::new(presents);
            let [a, n, g] = l.trois();
            let ino = numero(&n).unwrap();
            echanger(&a, &n, &g).unwrap();
            assert_eq!(l.vu(), mots(voulu), "{presents:?}");
            defaire(&a, &n, &g, ino).unwrap();
            let avant = ["actuel", "neuf", ""].map(|m| if presents.contains(&m) { m } else { "" });
            assert_eq!(l.vu(), mots(avant), "{presents:?} défait");
            // Le refaire ne change rien.
            defaire(&a, &n, &g, ino).unwrap();
            assert_eq!(l.vu(), mots(avant), "{presents:?} défait deux fois");
        }
    }

    /// Coupé entre ses deux étapes, l'échange n'a encore rien changé pour le
    /// service, et se défait.
    #[test]
    fn swap_cut_halfway_is_undone() {
        let l = Lieux::new(&["actuel", "neuf"]);
        let [a, n, g] = l.trois();
        let ino = numero(&n).unwrap();
        fs::create_dir_all(g.parent().unwrap()).unwrap();
        fs::rename(&n, &g).unwrap();
        defaire(&a, &n, &g, ino).unwrap();
        assert_eq!(l.vu(), mots(["actuel", "neuf", ""]));
    }

    /// Un volume déjà gardé là n'est jamais écrasé.
    #[test]
    fn swap_never_overwrites_a_kept_volume() {
        let l = Lieux::new(&["actuel", "neuf", "garde"]);
        let [a, n, g] = l.trois();
        echanger(&a, &n, &g).unwrap_err();
        assert_eq!(l.vu(), mots(["actuel", "neuf", "garde"]));
    }

    /// L'époque reste à côté du volume en place : une instance d'avant l'échange
    /// n'écrit pas dans le neuf.
    #[test]
    fn epoch_stays_with_the_place() {
        let l = Lieux::new(&["actuel", "neuf"]);
        let [a, n, g] = l.trois();
        write_fence(&a, 7).unwrap();
        echanger(&a, &n, &g).unwrap();
        assert_eq!(l.vu()[0].as_deref(), Some("neuf"));
        assert_eq!(check_fence(&a, 6).unwrap_err().current, 7);
    }
}
