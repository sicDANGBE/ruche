//! Taille des volumes, imposée par les quotas de projet d'ext4.
//!
//! Chaque volume porte un numéro de projet, celui de l'inode de son dossier :
//! rien à attribuer ni à retenir. Le noyau compte ce que le projet occupe et
//! refuse d'écrire au-delà du plafond (`EDQUOT`). Un conteneur ne peut pas
//! changer ce numéro : il faudrait être root hors de son user namespace.
//!
//! Le système de fichiers doit avoir les options `quota` et `project`, qui ne
//! s'ajoutent que démonté. Sans elles, les volumes marchent sans plafond.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::RuntimeError;

const FS_IOC_FSGETXATTR: libc::c_ulong = 0x801C_581F;
const FS_IOC_FSSETXATTR: libc::c_ulong = 0x401C_5820;
/// Ce qui naît dans ce dossier prend son projet.
const FS_XFLAG_PROJINHERIT: u32 = 0x200;

const PRJQUOTA: libc::c_int = 2;
const Q_QUOTAON: libc::c_int = 0x80_0002;
const Q_GETQUOTA: libc::c_int = 0x80_0007;
const Q_SETQUOTA: libc::c_int = 0x80_0008;
/// Seuls les plafonds en octets sont donnés.
const QIF_BLIMITS: u32 = 1;
/// Unité des plafonds.
const BLOCK: u64 = 1024;

/// `struct fsxattr` de `<linux/fs.h>`.
#[repr(C)]
#[derive(Default)]
struct FsXattr {
    xflags: u32,
    extsize: u32,
    nextents: u32,
    projid: u32,
    cowextsize: u32,
    pad: [u8; 8],
}

/// `struct if_dqblk` de `<linux/quota.h>`.
#[repr(C)]
#[derive(Default)]
struct IfDqblk {
    bhardlimit: u64,
    bsoftlimit: u64,
    curspace: u64,
    ihardlimit: u64,
    isoftlimit: u64,
    curinodes: u64,
    btime: u64,
    itime: u64,
    valid: u32,
}

/// Place d'un volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Octets occupés.
    pub used: u64,
    /// Plafond imposé par le noyau, en octets.
    pub limit: Option<u64>,
}

#[allow(unsafe_code)]
fn quotactl<T>(f: &File, cmd: libc::c_int, id: u32, arg: &mut T) -> io::Result<()> {
    let cmd = (cmd << 8) | PRJQUOTA;
    // SAFETY: `arg` est une structure #[repr(C)] conforme à <linux/quota.h>
    // pour cette commande, vivante pendant l'appel ; le descripteur est ouvert.
    let r = unsafe { libc::syscall(libc::SYS_quotactl_fd, f.as_raw_fd(), cmd, id, arg as *mut T) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(unsafe_code)]
fn xattr(f: &File, request: libc::c_ulong, arg: &mut FsXattr) -> io::Result<()> {
    // SAFETY: `arg` a la forme attendue par ces deux requêtes, le descripteur
    // est ouvert ; le noyau ne lit ou n'écrit que sa taille.
    let r = unsafe { libc::ioctl(f.as_raw_fd(), request as _, arg as *mut FsXattr) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn open(p: &Path) -> Result<File, RuntimeError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .map_err(|e| RuntimeError::io(p, e))
}

/// Projet d'un fichier, et s'il le transmet à ce qui naît dedans.
fn project(p: &Path) -> Result<(u32, bool), RuntimeError> {
    let mut a = FsXattr::default();
    xattr(&open(p)?, FS_IOC_FSGETXATTR, &mut a).map_err(|e| RuntimeError::io(p, e))?;
    Ok((a.projid, a.xflags & FS_XFLAG_PROJINHERIT != 0))
}

fn set_project(p: &Path, id: u32, inherit: bool) -> Result<(), RuntimeError> {
    let f = open(p)?;
    let mut a = FsXattr::default();
    let done = xattr(&f, FS_IOC_FSGETXATTR, &mut a).and_then(|()| {
        let flags = match inherit {
            true => a.xflags | FS_XFLAG_PROJINHERIT,
            false => a.xflags & !FS_XFLAG_PROJINHERIT,
        };
        if (a.projid, a.xflags) == (id, flags) {
            return Ok(());
        }
        (a.projid, a.xflags) = (id, flags);
        xattr(&f, FS_IOC_FSSETXATTR, &mut a)
    });
    done.map_err(|e| RuntimeError::io(p, e))
}

/// Numéro de projet du volume `vol` : son inode, unique sur le système de
/// fichiers et sur 32 bits avec ext4.
fn project_of(vol: &Path) -> Result<u32, RuntimeError> {
    let ino = fs::metadata(vol)
        .map_err(|e| RuntimeError::io(vol, e))?
        .ino();
    u32::try_from(ino).map_err(|e| RuntimeError::io(vol, io::Error::other(e)))
}

/// Fait respecter les plafonds sur le système de fichiers de `root`. Échoue si
/// les options `quota` et `project` manquent.
pub fn enable(root: &Path) -> Result<(), RuntimeError> {
    match quotactl(&open(root)?, Q_QUOTAON, 0, &mut IfDqblk::default()) {
        // Déjà en vigueur : Ruche redémarre, ou option de montage `prjquota`.
        // ext4 répond EEXIST ; EBUSY est la réponse documentée.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EEXIST | libc::EBUSY)) => Ok(()),
        r => r.map_err(|e| RuntimeError::io(root, e)),
    }
}

/// Range dans le projet `id` tout ce que contient `vol`.
///
/// En deux temps, car ext4 refuse (`EXDEV`) de renommer un fichier d'un autre
/// projet vers un dossier qui transmet le sien : un rangement interrompu avant
/// la seconde étape ne gêne pas l'application. Le dossier du volume passe en
/// dernier, et témoigne que tout est fait. Liens symboliques, sockets et tubes
/// ne se rangent pas ; ils n'occupent presque rien.
fn adopt(vol: &Path, id: u32) -> Result<(), RuntimeError> {
    let mut dirs = vec![vol.to_path_buf()];
    let mut next = 0;
    while let Some(dir) = dirs.get(next).cloned() {
        next += 1;
        for e in fs::read_dir(&dir).map_err(|e| RuntimeError::io(&dir, e))? {
            let e = e.map_err(|e| RuntimeError::io(&dir, e))?;
            let kind = e
                .file_type()
                .map_err(|err| RuntimeError::io(e.path(), err))?;
            if kind.is_dir() {
                dirs.push(e.path());
            } else if kind.is_file() {
                set_project(&e.path(), id, false)?;
            }
        }
        set_project(&dir, id, false)?;
    }
    let done = dirs.iter().rev().try_for_each(|d| set_project(d, id, true));
    if done.is_err() {
        for d in &dirs {
            let _ = set_project(d, id, false);
        }
    }
    done
}

/// Plafonne `vol` à `size` octets, avant de lancer l'instance qui l'utilise :
/// aucun programme ne doit y écrire pendant ce temps.
///
/// Un volume qui dépasse déjà `size` reste **sans plafond** : le bloquer
/// arrêterait l'application, une base de données en premier.
pub fn prepare(vol: &Path, size: Option<u64>) -> Result<Usage, RuntimeError> {
    let id = project_of(vol)?;
    let ready = project(vol)? == (id, true);
    if !ready {
        // Sans taille demandée, rien à compter.
        if size.is_none() {
            return Ok(Usage {
                used: 0,
                limit: None,
            });
        }
        adopt(vol, id)?;
    }
    let f = open(vol)?;
    let mut q = IfDqblk::default();
    quotactl(&f, Q_GETQUOTA, id, &mut q).map_err(|e| RuntimeError::io(vol, e))?;
    let used = q.curspace;
    let limit = size.filter(|s| used <= *s);
    let mut q = IfDqblk {
        bhardlimit: limit.unwrap_or(0).div_ceil(BLOCK),
        valid: QIF_BLIMITS,
        ..IfDqblk::default()
    };
    quotactl(&f, Q_SETQUOTA, id, &mut q).map_err(|e| RuntimeError::io(vol, e))?;
    Ok(Usage { used, limit })
}

/// Compte dans le volume `vol` ce que contient `atelier` : un dossier à côté de lui, d'où
/// des fichiers y seront renommés. Sans cela, ext4 refuserait ces renommages (`EXDEV`),
/// et le plafond ne compterait pas ce qui attend.
pub fn joindre(vol: &Path, atelier: &Path) -> Result<(), RuntimeError> {
    let voulu = project(vol)?;
    match voulu {
        v if v == project(atelier)? => Ok(()),
        (id, true) => adopt(atelier, id),
        // Un volume sans plafond accepte tout.
        (_, false) => Ok(()),
    }
}

/// Place occupée et plafond en vigueur. `None` : volume absent, ou pas encore
/// passé par [`prepare`].
pub fn usage(vol: &Path) -> Result<Option<Usage>, RuntimeError> {
    if !vol.exists() {
        return Ok(None);
    }
    let id = project_of(vol)?;
    if project(vol)? != (id, true) {
        return Ok(None);
    }
    let mut q = IfDqblk::default();
    quotactl(&open(vol)?, Q_GETQUOTA, id, &mut q).map_err(|e| RuntimeError::io(vol, e))?;
    Ok(Some(Usage {
        used: q.curspace,
        limit: (q.bhardlimit > 0).then_some(q.bhardlimit * BLOCK),
    }))
}
