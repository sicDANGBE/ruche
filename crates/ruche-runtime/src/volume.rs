//! Volumes chiffrés par namespace (fscrypt v2, AES-256-XTS / AES-256-CTS)
//! et fichier d'époque d'isolement.
//!
//! La clé d'un namespace est ajoutée au trousseau du système de fichiers
//! (`FS_IOC_ADD_ENCRYPTION_KEY`) ; le noyau renvoie son identifiant, posé
//! comme politique sur le dossier vide du volume. Retirer la clé rend le
//! contenu illisible, noms de fichiers compris.

use std::fs::{self, File};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, RenameFlags, StatxFlags};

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

/// Début du nom d'un volume écarté, en cours d'effacement.
const ECARTE: &str = ".efface-";

/// Met de côté le volume `root/<owner>/<name>` : son nom est libre aussitôt, et
/// [`finir_effacements`] rend sa place. Rien s'il n'existe pas. Le fichier
/// d'époque reste : l'ancienne instance ne reprendrait pas un volume du même nom.
pub fn ecarter(root: &Path, owner: &str, name: &str) -> Result<(), RuntimeError> {
    let dir = volume_dir(root, owner, name);
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(RuntimeError::io(&dir, e)),
        Ok(_) => {}
    }
    let parent = dir.parent().unwrap_or(root);
    // Le même nom peut être écarté deux fois avant d'être effacé.
    let depuis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let unique = depuis.map_or(0, |d| d.as_nanos());
    let vers = parent.join(format!("{ECARTE}{name}-{unique:x}"));
    fs::rename(&dir, &vers).map_err(|e| RuntimeError::io(&dir, e))?;
    // Sur le disque avant de dire que c'est fait.
    let synchro = File::open(parent).and_then(|d| d.sync_all());
    synchro.map_err(|e| RuntimeError::io(parent, e))
}

/// Supprime les volumes écartés, ceux d'un effacement coupé compris. Un lien
/// est supprimé, jamais suivi. Rend ce qui n'a pas pu l'être.
pub fn finir_effacements(root: &Path) -> Vec<RuntimeError> {
    let lire = |d: &Path| fs::read_dir(d).into_iter().flatten().flatten();
    let services = lire(root).filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
    let ecartes = services.flat_map(|s| lire(&s.path()));
    let ecartes = ecartes.filter(|e| e.file_name().to_string_lossy().starts_with(ECARTE));
    ecartes
        .filter_map(|e| match fs::remove_dir_all(e.path()) {
            Err(erreur) if erreur.kind() != std::io::ErrorKind::NotFound => {
                Some(RuntimeError::io(e.path(), erreur))
            }
            _ => None,
        })
        .collect()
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

/// Ce qui reconnaît un dossier d'un endroit à l'autre. L'inode seul ne suffit pas : libéré,
/// il sert au dossier suivant. L'heure de naissance les distingue.
#[derive(Debug, Clone, Copy)]
pub struct Identite {
    /// Son inode.
    pub inode: u64,
    /// Sa naissance, en nanosecondes Unix ; `None` si le système ne la dit pas, ou si
    /// personne ne l'avait notée.
    pub ne: Option<u64>,
}

impl Identite {
    /// Celle d'un dossier ouvert.
    pub fn de(dossier: impl AsFd) -> std::io::Result<Self> {
        Self::lire(dossier.as_fd(), Path::new(""), AtFlags::EMPTY_PATH)
    }

    fn lire(d: BorrowedFd<'_>, p: &Path, comment: AtFlags) -> std::io::Result<Self> {
        let s = rustix::fs::statx(d, p, comment, StatxFlags::INO | StatxFlags::BTIME)?;
        let connue = s.stx_mask & StatxFlags::BTIME.bits() != 0;
        let ne = u64::try_from(s.stx_btime.tv_sec).ok().filter(|_| connue);
        let ne = ne.and_then(|t| t.checked_mul(1_000_000_000));
        Ok(Identite {
            inode: s.stx_ino,
            ne: ne.map(|t| t.saturating_add(s.stx_btime.tv_nsec.into())),
        })
    }

    /// Vrai si c'est le même dossier. Sans l'une des deux naissances, l'inode décide.
    pub fn est(self, autre: Self) -> bool {
        let nes = self.ne.zip(autre.ne);
        self.inode == autre.inode && nes.is_none_or(|(a, b)| a == b)
    }
}

/// Vrai si c'est le même dossier, ou aucun des deux fois.
pub fn memes(a: Option<Identite>, b: Option<Identite>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.est(b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Identité d'un dossier : elle le suit d'un endroit à l'autre. `None` s'il n'est pas là.
pub fn identite(dir: &Path) -> Result<Option<Identite>, RuntimeError> {
    match Identite::lire(rustix::fs::CWD, dir, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(i) => Ok(Some(i)),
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

/// Déplace un dossier d'un coup. `vers` ne doit pas exister ; son parent est créé.
pub fn deplacer(de: &Path, vers: &Path) -> Result<(), RuntimeError> {
    if let Some(d) = vers.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(d)
            .map_err(|e| RuntimeError::io(d, e))?;
    }
    renommer(de, vers, RenameFlags::NOREPLACE)
}

/// Échange ce qu'il y a à deux endroits, d'un coup. L'un des deux peut être vide :
/// l'autre y va. Le refaire remet tout comme avant.
///
/// Le service doit être arrêté.
pub fn echanger(a: &Path, b: &Path) -> Result<(), RuntimeError> {
    match (identite(a)?, identite(b)?) {
        (Some(_), Some(_)) => renommer(b, a, RenameFlags::EXCHANGE),
        (None, Some(_)) => deplacer(b, a),
        (Some(_), None) => deplacer(a, b),
        (None, None) => Ok(()),
    }
}

/// Attend que tout ce qui est écrit sur le système de fichiers de `dir` soit sur le
/// disque.
pub fn confirmer(dir: &Path) -> Result<(), RuntimeError> {
    let f = File::open(dir).map_err(|e| RuntimeError::io(dir, e))?;
    rustix::fs::syncfs(&f).map_err(|e| RuntimeError::io(dir, e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poser(d: &Path, quoi: &str) {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("quoi"), quoi).unwrap();
    }

    fn lu(d: &Path) -> Option<String> {
        fs::read_to_string(d.join("quoi")).ok()
    }

    #[test]
    fn same_inode_is_not_enough() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        fs::create_dir(&a).unwrap();
        let i = identite(&a).unwrap().unwrap();
        assert!(i.ne.is_some(), "{i:?}");
        deplacer(&a, &b).unwrap();
        // Il se reconnaît ailleurs, même ouvert, ou d'après une note plus ancienne.
        assert!(memes(identite(&b).unwrap(), Some(i)));
        assert!(Identite::de(File::open(&b).unwrap()).unwrap().est(i));
        assert!(i.est(Identite { ne: None, ..i }));
        let suivant = i.ne.map(|n| n + 1);
        assert!(!i.est(Identite { ne: suivant, ..i }));
        assert!(!memes(identite(&a).unwrap(), Some(i)));
        assert!(memes(identite(&a).unwrap(), None));
    }

    #[test]
    fn swapping_twice_changes_nothing() {
        for (en_place, garde) in [(true, true), (true, false), (false, true), (false, false)] {
            let t = tempfile::tempdir().unwrap();
            let (a, b) = (t.path().join("a/data"), t.path().join("b/data"));
            for (d, oui, quoi) in [(&a, en_place, "a"), (&b, garde, "b")] {
                if oui {
                    poser(d, quoi);
                }
            }
            let avant = [lu(&a), lu(&b)];
            echanger(&a, &b).unwrap();
            assert_eq!([lu(&b), lu(&a)], avant);
            echanger(&a, &b).unwrap();
            assert_eq!([lu(&a), lu(&b)], avant);
        }
    }

    /// Un volume déjà là n'est jamais écrasé.
    #[test]
    fn moving_never_overwrites() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        poser(&a, "a");
        poser(&b, "b");
        deplacer(&a, &b).unwrap_err();
        assert_eq!(
            [lu(&a).as_deref(), lu(&b).as_deref()],
            [Some("a"), Some("b")]
        );
    }

    /// L'époque reste à côté du volume en place : une instance d'avant l'échange
    /// n'écrit pas dans le neuf.
    #[test]
    fn epoch_stays_with_the_place() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a/data"), t.path().join("b/data"));
        poser(&a, "ancien");
        poser(&b, "neuf");
        write_fence(&a, 7).unwrap();
        echanger(&a, &b).unwrap();
        assert_eq!(lu(&a).as_deref(), Some("neuf"));
        assert_eq!(check_fence(&a, 6).unwrap_err().current, 7);
    }

    fn volume(root: &Path) -> PathBuf {
        let vol = volume_dir(root, "b/base", "data");
        fs::create_dir_all(vol.join("sous")).unwrap();
        fs::write(vol.join("sous/f"), "x").unwrap();
        write_fence(&vol, 4).unwrap();
        vol
    }

    fn noms(d: &Path) -> Vec<String> {
        let tous = fs::read_dir(d).unwrap().flatten();
        let mut tous: Vec<_> = tous.map(|e| e.file_name().into_string().unwrap()).collect();
        tous.sort();
        tous
    }

    #[test]
    fn cut_deletion_finishes_at_startup() {
        let d = tempfile::tempdir().unwrap();
        let vol = volume(d.path());
        let parent = vol.parent().unwrap();
        ecarter(d.path(), "b/base", "data").unwrap();
        // Coupé ici : le nom est déjà libre.
        assert!(!vol.exists() && noms(parent)[0].starts_with(".efface-data-"));
        fs::create_dir(&vol).unwrap();
        assert!(finir_effacements(d.path()).is_empty());
        assert_eq!(noms(parent), ["data", "data.fence"]);
        assert!(check_fence(&vol, 3).is_err(), "l'époque reste");
        // Déjà effacé : rien à faire.
        fs::remove_dir(&vol).unwrap();
        ecarter(d.path(), "b/base", "data").unwrap();
    }

    #[test]
    fn a_link_inside_the_volume_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let (root, dehors) = (d.path().join("volumes"), d.path().join("dehors"));
        fs::create_dir(&dehors).unwrap();
        fs::write(dehors.join("precieux"), "x").unwrap();
        let vol = volume(&root);
        std::os::unix::fs::symlink(&dehors, vol.join("lien")).unwrap();
        ecarter(&root, "b/base", "data").unwrap();
        assert!(finir_effacements(&root).is_empty());
        assert!(dehors.join("precieux").exists());
        assert_eq!(noms(vol.parent().unwrap()), ["data.fence"]);
    }
}
