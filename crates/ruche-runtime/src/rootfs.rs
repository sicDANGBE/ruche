//! Racine d'une instance : overlay en lecture seule des couches de l'image,
//! chacune montée avec un décalage d'identifiants (montage « idmappé ») pour
//! que l'uid 0 de l'image devienne `uid_range.start` sur l'hôte, sans copie
//! ni `chown` : les couches restent partagées entre instances.
//!
//! Au-dessus, une couche « squelette » propre à l'instance fournit les
//! points de montage (`/proc`, `/dev`, `/tmp`, volumes…) qui manquent à
//! certaines images.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::mount::{MountFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags};

use crate::RuntimeError;
use crate::spec::UidRange;

/// Dossiers toujours présents dans le squelette.
const BASE_DIRS: [&str; 7] = ["proc", "dev", "sys", "tmp", "run", "etc", "root"];
/// Fichiers vides créés dans le squelette (cibles de montages liés).
const BASE_FILES: [&str; 3] = ["etc/resolv.conf", "etc/hosts", "etc/hostname"];

/// Couche haute en mémoire d'une session de débogage.
const UPPER: &str = "up";

const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

#[allow(unsafe_code)]
fn mount_setattr_idmap(tree: &OwnedFd, userns: &OwnedFd) -> std::io::Result<()> {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_IDMAP | MOUNT_ATTR_RDONLY,
        attr_clr: 0,
        propagation: 0,
        userns_fd: userns.as_raw_fd() as u64,
    };
    let empty = c"";
    // SAFETY: `attr` vit jusqu'au retour de l'appel et sa taille est passée ;
    // `empty` est une chaîne C valide ; les deux descripteurs sont ouverts.
    // rustix n'expose pas encore mount_setattr(2).
    let r = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_EMPTY_PATH,
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if r < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Processus tenant un namespace utilisateur avec la plage voulue, le temps
/// d'en ouvrir le descripteur (`ruche __userns`).
struct UsernsHolder {
    child: std::process::Child,
}

impl UsernsHolder {
    fn spawn(helper: &Path, range: UidRange) -> Result<(Self, OwnedFd), RuntimeError> {
        let mut child = Command::new(helper)
            .arg("__userns")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env_clear()
            .spawn()
            .map_err(|e| RuntimeError::io(helper, e))?;
        let mut line = String::new();
        let stdout = child.stdout.take().expect("stdout pipé");
        let _ = BufReader::new(stdout).read_line(&mut line);
        let holder = Self { child };
        if line.trim() != "ok" {
            return Err(RuntimeError::Start {
                id: "-".into(),
                message: format!("userns : {}", line.trim()),
            });
        }
        let pid = holder.child.id();
        let map = format!("0 {} {}\n", range.start, range.len);
        for f in ["uid_map", "gid_map"] {
            let p = format!("/proc/{pid}/{f}");
            fs::write(&p, &map).map_err(|e| RuntimeError::io(p, e))?;
        }
        let p = format!("/proc/{pid}/ns/user");
        let fd = fs::File::open(&p).map_err(|e| RuntimeError::io(p, e))?;
        Ok((holder, fd.into()))
    }
}

impl Drop for UsernsHolder {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// `ruche __userns` : crée un namespace utilisateur, répond `ok`, attend la fin de stdin.
pub fn userns_main() -> std::process::ExitCode {
    let mut out = std::io::stdout();
    match nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWUSER) {
        Ok(()) => {
            let _ = writeln!(out, "ok");
            let _ = out.flush();
            let mut sink = String::new();
            let _ = std::io::stdin().read_line(&mut sink);
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(out, "{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn mkdir_all(p: &Path, mode: u32) -> Result<(), RuntimeError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(p)
        .map_err(|e| RuntimeError::io(p, e))
}

/// Couches sans doublon, la plus haute gardée. Une image peut répéter une
/// couche (souvent la couche vide) ; overlayfs refuse alors le montage
/// (ELOOP, couches qui se chevauchent). Garder l'occurrence la plus haute ne
/// change pas le résultat : une couche identique plus bas n'apporte rien.
pub fn unique_layers(lower_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    lower_dirs
        .iter()
        .filter(|p| seen.insert(p.as_path()))
        .cloned()
        .collect()
}

/// Propriétaire et mode (`uid`, `gid`, bits 0o1777) du dossier `path` dans
/// l'image, couche la plus haute d'abord. `None` si absent, si ce n'est pas un
/// dossier, ou si un composant est un lien symbolique ou `..` (jamais suivi :
/// les couches viennent d'un registre).
pub fn image_dir_owner(lower_dirs: &[PathBuf], path: &str) -> Option<(u32, u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|c| *c == ".." || *c == ".") {
        return None;
    }
    for layer in lower_dirs {
        let mut p = layer.clone();
        let mut found = true;
        for c in &parts {
            p.push(c);
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                _ => {
                    found = false;
                    break;
                }
            }
        }
        if found {
            let m = fs::symlink_metadata(&p).ok()?;
            return Some((m.uid(), m.gid(), m.mode() & 0o1777));
        }
        // Absent ici : couche suivante. Un fichier ou un lien masque la suite.
        if fs::symlink_metadata(&p).is_ok() {
            return None;
        }
    }
    None
}

/// Monte la racine de l'instance dans `dir/rootfs` et la renvoie.
///
/// `lower_dirs` : couches de l'image, du haut vers le bas ; `mountpoints` :
/// chemins absolus supplémentaires à garantir (volumes) ; `files` : fichiers à
/// poser par-dessus ceux de l'image, chemin absolu → contenu.
pub fn mount_rootfs(
    helper: &Path,
    dir: &Path,
    lower_dirs: &[PathBuf],
    range: UidRange,
    mountpoints: &[String],
    files: &BTreeMap<String, String>,
) -> Result<PathBuf, RuntimeError> {
    let lowers = lower_mounts(helper, dir, lower_dirs, range, mountpoints, files)?;
    overlay(dir, &format!("lowerdir={lowers}"), MountFlags::RDONLY)
}

/// Racine d'une session de débogage : mêmes couches, plus une couche haute
/// inscriptible en mémoire (`size` octets au plus, comptés dans le cgroup de
/// la session), qui disparaît avec elle.
pub fn mount_debug_rootfs(
    helper: &Path,
    dir: &Path,
    lower_dirs: &[PathBuf],
    range: UidRange,
    size: u64,
) -> Result<PathBuf, RuntimeError> {
    let mountpoints = [crate::debug::CIBLE.to_string()];
    let lowers = lower_mounts(
        helper,
        dir,
        lower_dirs,
        range,
        &mountpoints,
        &BTreeMap::new(),
    )?;
    let up = dir.join(UPPER);
    mkdir_all(&up, 0o711)?;
    let opts = CString::new(format!("mode=711,size={size}")).expect("sans octet nul");
    rustix::mount::mount(
        "tmpfs",
        &up,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        opts.as_c_str(),
    )
    .map_err(|e| RuntimeError::io(&up, e.into()))?;
    let (upper, work) = (up.join("u"), up.join("w"));
    let owner = Some(range.start);
    for p in [&upper, &work] {
        mkdir_all(p, 0o755)?;
        std::os::unix::fs::chown(p, owner, owner).map_err(|e| RuntimeError::io(p, e))?;
    }
    let opts = format!(
        "lowerdir={lowers},upperdir={},workdir={}",
        upper.display(),
        work.display()
    );
    overlay(dir, &opts, MountFlags::NOSUID)
}

fn overlay(dir: &Path, opts: &str, flags: MountFlags) -> Result<PathBuf, RuntimeError> {
    let rootfs = dir.join("rootfs");
    let opts = CString::new(opts).expect("chemins sans octet nul");
    rustix::mount::mount(
        "overlay",
        &rootfs,
        "overlay",
        flags | MountFlags::NODEV,
        opts.as_c_str(),
    )
    .map_err(|e| RuntimeError::io(&rootfs, e.into()))?;
    Ok(rootfs)
}

/// Ce que l'image a de plus haut à `path`, sans suivre de lien.
fn in_image(lower_dirs: &[PathBuf], path: &Path) -> Option<fs::Metadata> {
    let mut found = lower_dirs.iter();
    found.find_map(|l| fs::symlink_metadata(l.join(path)).ok())
}

/// Pose un fichier dans le squelette, au-dessus des couches de l'image. Un
/// dossier de l'image garde son propriétaire, son mode et ses autres fichiers.
fn put_file(
    skel: &Path,
    lower_dirs: &[PathBuf],
    range: UidRange,
    path: &str,
    text: &str,
) -> Result<(), RuntimeError> {
    let rel = Path::new(path.trim_start_matches('/'));
    let refuse = |what: &Path, why: &str| {
        let what = Path::new("/").join(what);
        Err(RuntimeError::io(
            what,
            std::io::Error::other(why.to_owned()),
        ))
    };
    let mut dir = PathBuf::new();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        dir.push(part);
        let p = skel.join(&dir);
        if p.is_dir() {
            continue;
        }
        // Un dossier posé ici masquerait le lien, et tout ce qu'il désigne.
        if in_image(lower_dirs, &dir).is_some_and(|m| m.is_symlink()) {
            return refuse(
                &dir,
                "c'est un lien dans l'image : donnez dans [configs] le dossier qu'il désigne",
            );
        }
        let (uid, gid, mode) =
            image_dir_owner(lower_dirs, &dir.to_string_lossy()).unwrap_or((0, 0, 0o755));
        // Hors de la plage, l'identifiant serait celui d'un compte de l'hôte.
        let inside = |id: u32| Some(range.start + if id < range.len { id } else { 0 });
        fs::create_dir(&p).map_err(|e| RuntimeError::io(&p, e))?;
        std::os::unix::fs::chown(&p, inside(uid), inside(gid))
            .map_err(|e| RuntimeError::io(&p, e))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(mode))
            .map_err(|e| RuntimeError::io(&p, e))?;
    }
    if in_image(lower_dirs, rel).is_some_and(|m| m.is_dir()) {
        return refuse(rel, "c'est un dossier dans l'image, pas un fichier");
    }
    let p = skel.join(rel);
    fs::write(&p, text).map_err(|e| RuntimeError::io(&p, e))?;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644))
        .map_err(|e| RuntimeError::io(&p, e))?;
    std::os::unix::fs::chown(&p, Some(range.start), Some(range.start))
        .map_err(|e| RuntimeError::io(&p, e))
}

/// Prépare le squelette et monte les couches ; renvoie la valeur de `lowerdir`.
/// Une seule couche basse est refusée par overlay : le squelette en fait
/// toujours une deuxième.
fn lower_mounts(
    helper: &Path,
    dir: &Path,
    lower_dirs: &[PathBuf],
    range: UidRange,
    mountpoints: &[String],
    files: &BTreeMap<String, String>,
) -> Result<String, RuntimeError> {
    let skel = dir.join("skel");
    let layers = dir.join("l");
    let rootfs = dir.join("rootfs");
    for p in [&skel, &layers, &rootfs] {
        mkdir_all(p, 0o711)?;
    }
    // Squelette, possédé par le root du conteneur.
    let owner = Some(range.start);
    for d in BASE_DIRS.iter().map(|d| d.to_string()).chain(
        mountpoints
            .iter()
            .map(|m| m.trim_start_matches('/').to_string()),
    ) {
        let p = skel.join(&d);
        mkdir_all(&p, 0o755)?;
        std::os::unix::fs::chown(&p, owner, owner).map_err(|e| RuntimeError::io(&p, e))?;
    }
    for f in BASE_FILES {
        let p = skel.join(f);
        fs::write(&p, b"").map_err(|e| RuntimeError::io(&p, e))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644))
            .map_err(|e| RuntimeError::io(&p, e))?;
    }
    let tmp = skel.join("tmp");
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o1777))
        .map_err(|e| RuntimeError::io(&tmp, e))?;
    for (path, text) in files {
        put_file(&skel, lower_dirs, range, path, text)?;
    }

    let (holder, userns) = UsernsHolder::spawn(helper, range)?;
    let mut lowers = vec![skel.display().to_string()];
    for (i, layer) in unique_layers(lower_dirs).iter().enumerate() {
        let target = layers.join(i.to_string());
        mkdir_all(&target, 0o711)?;
        let tree = rustix::fs::CWD;
        let fd = rustix::mount::open_tree(
            tree,
            layer,
            OpenTreeFlags::OPEN_TREE_CLONE | OpenTreeFlags::OPEN_TREE_CLOEXEC,
        )
        .map_err(|e| RuntimeError::io(layer, e.into()))?;
        mount_setattr_idmap(&fd, &userns).map_err(|e| RuntimeError::io(layer, e))?;
        rustix::mount::move_mount(
            &fd,
            "",
            rustix::fs::CWD,
            &target,
            MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
        )
        .map_err(|e| RuntimeError::io(&target, e.into()))?;
        lowers.push(target.display().to_string());
    }
    drop(holder);
    Ok(lowers.join(":"))
}

/// Couches montées d'après `/proc/self/mountinfo` : nom de leur dossier dans le
/// magasin (hexadécimal de l'empreinte), et où elles sont montées.
pub fn mounted_layers(mountinfo: &str) -> Vec<(String, PathBuf)> {
    let line = |l: &str| {
        let mut f = l.split(' ').skip(3);
        let (root, at) = (f.next()?, f.next()?);
        // Le reste du chemin dépend du disque qui porte les données.
        let hex = root.rsplit_once("/layers/sha256/")?.1.get(..64)?;
        let ok = hex.bytes().all(|b| b.is_ascii_hexdigit());
        ok.then(|| (hex.to_owned(), PathBuf::from(at)))
    };
    mountinfo.lines().filter_map(line).collect()
}

/// Démonte la racine et les couches d'une instance (sans erreur si déjà fait).
pub fn unmount_rootfs(dir: &Path) -> Result<(), RuntimeError> {
    let _ = rustix::mount::unmount(dir.join("rootfs"), UnmountFlags::DETACH);
    let _ = rustix::mount::unmount(dir.join(UPPER), UnmountFlags::DETACH);
    if let Ok(entries) = fs::read_dir(dir.join("l")) {
        for e in entries.flatten() {
            let _ = rustix::mount::unmount(e.path(), UnmountFlags::DETACH);
        }
    }
    Ok(())
}
