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
