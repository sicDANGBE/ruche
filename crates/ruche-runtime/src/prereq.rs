//! `ruche check` : prérequis du noyau et du système, avec des messages clairs.

use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Noyau minimal : cgroups v2 complets, user namespaces, Landlock, `clone3`.
pub const MIN_KERNEL: (u32, u32) = (5, 19);

/// Gravité d'un constat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Ruche refuse de démarrer.
    Error,
    /// Ruche démarre, avec une protection en moins.
    Warning,
}

/// Un constat de `ruche check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Code stable.
    pub code: &'static str,
    /// Gravité.
    pub severity: Severity,
    /// Message.
    pub message: String,
    /// Explication.
    pub note: String,
    /// Correction proposée.
    pub help: String,
}

impl Finding {
    /// Rendu dans le style des diagnostics de Ruche.
    pub fn render(&self) -> String {
        let head = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let mut s = String::new();
        let _ = writeln!(s, "{head}[{}]: {}", self.code, self.message);
        let _ = writeln!(s, "  = {}", self.note);
        let _ = writeln!(s, "  = aide : {}", self.help);
        s
    }
}

/// Ce que `check` interroge sur l'hôte (remplaçable en test).
pub trait HostProbe {
    /// `uname -r`.
    fn kernel_release(&self) -> String;
    /// cgroups v2 monté sur /sys/fs/cgroup.
    fn cgroup2_mounted(&self) -> bool;
    /// Création de user namespaces permise.
    fn userns_allowed(&self) -> bool;
    /// Landlock actif (version d'ABI si connue).
    fn landlock_abi(&self) -> Option<u8>;
    /// `kernel.yama.ptrace_scope`, si le module Yama est actif.
    fn yama_scope(&self) -> Option<u8>;
    /// Le chemin est sur un périphérique chiffré (dm-crypt).
    fn path_encrypted(&self, p: &Path) -> bool;
    /// Le système de fichiers du chemin permet fscrypt.
    fn fscrypt_supported(&self, p: &Path) -> bool;
}

/// Options de `check`.
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions {
    /// Accepter un disque non chiffré (journalisé dans l'audit).
    pub allow_unencrypted_disk: bool,
}

fn parse_kernel(release: &str) -> Option<(u32, u32)> {
    let mut it = release.split(|c: char| !c.is_ascii_digit());
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    Some((major, minor))
}

/// Services traçables dont la trace peut être effacée.
pub fn erasable_trace(services: &[String]) -> Option<Finding> {
    (!services.is_empty()).then(|| Finding {
        code: "W0008",
        severity: Severity::Warning,
        message: format!("trace effaçable : {}", services.join(", ")),
        note: "root peut effacer le journal de cette machine ; `ruche audit verify` le verrait, sans pouvoir le rendre".into(),
        help: "facultatif : ajoutez au namespace une section `[trace]` vers un stockage S3 à verrouillage d'objets".into(),
    })
}

/// Liste des problèmes trouvés. Vide : l'hôte convient.
pub fn check(host: &dyn HostProbe, data_dir: &Path, opts: &CheckOptions) -> Vec<Finding> {
    let mut out = Vec::new();
    let release = host.kernel_release();
    let version = parse_kernel(&release);
    if version.is_none_or(|v| v < MIN_KERNEL) {
        let short = version.map_or(release.clone(), |_| {
            release
                .split(['-', '+'])
                .next()
                .unwrap_or(&release)
                .to_owned()
        });
        out.push(Finding {
            code: "R0001",
            severity: Severity::Error,
            message: format!("noyau {short} trop ancien"),
            note: format!(
                "Ruche a besoin d'un noyau {}.{} ou plus récent (cgroups v2, user namespaces, Landlock)",
                MIN_KERNEL.0, MIN_KERNEL.1
            ),
            help: "Debian 12, Ubuntu 24.04 et Ubuntu 22.04 avec noyau HWE conviennent".into(),
        });
    }
    if !host.cgroup2_mounted() {
        out.push(Finding {
            code: "R0002",
            severity: Severity::Error,
            message: "cgroups v2 absents".into(),
            note: "Ruche limite et mesure CPU et mémoire avec les cgroups v2 uniquement".into(),
            help: "démarrez avec `systemd.unified_cgroup_hierarchy=1` sur la ligne de commande du noyau".into(),
        });
    }
    if !host.userns_allowed() {
        out.push(Finding {
            code: "R0003",
            severity: Severity::Error,
            message: "user namespaces désactivés".into(),
            note: "chaque conteneur tourne dans son propre user namespace, sans uid privilégié sur l'hôte".into(),
            help: "`sysctl -w user.max_user_namespaces=15000` (et dans /etc/sysctl.d/ pour le garder)".into(),
        });
    }
    if !host.path_encrypted(data_dir) {
        out.push(Finding {
            code: if opts.allow_unencrypted_disk {
                "W0004"
            } else {
                "R0004"
            },
            severity: if opts.allow_unencrypted_disk {
                Severity::Warning
            } else {
                Severity::Error
            },
            message: format!("{} n'est pas sur un disque chiffré", data_dir.display()),
            note: "l'état, les volumes et le journal doivent être chiffrés au repos".into(),
            help:
                "installez le système sur LUKS, ou passez `--allow-unencrypted-disk` (journalisé)"
                    .into(),
        });
    }
    if host.landlock_abi().is_none() {
        out.push(Finding {
            code: "W0005",
            severity: Severity::Warning,
            message: "Landlock indisponible".into(),
            note: "les conteneurs perdent une couche de confinement du système de fichiers".into(),
            help: "ajoutez `landlock` à `lsm=` sur la ligne de commande du noyau".into(),
        });
    }
    if host.yama_scope().is_some_and(|s| s >= 3) {
        out.push(Finding {
            code: "W0007",
            severity: Severity::Warning,
            message: "traçage interdit par le noyau (Yama, niveau 3)".into(),
            note: "`ruche debug --tracer` et `--copie` ne pourront attacher ni strace ni gdb".into(),
            help: "mettez `kernel.yama.ptrace_scope = 2` au plus dans /etc/sysctl.d/, puis redémarrez : ce niveau ne se baisse pas à chaud".into(),
        });
    }
    if !host.fscrypt_supported(data_dir) {
        out.push(Finding {
            code: "R0006",
            severity: Severity::Error,
            message: format!("{} ne permet pas le chiffrement par dossier (fscrypt)", data_dir.display()),
            note: "chaque namespace a ses volumes chiffrés avec sa propre clé".into(),
            help: "utilisez ext4 (option `encrypt` : `tune2fs -O encrypt`) ou f2fs pour /var/lib/ruche".into(),
        });
    }
    out
}

/// Sondes sur le vrai système (lecture de /proc et /sys uniquement).
#[derive(Debug, Clone, Copy, Default)]
pub struct RealHost;

fn read(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_owned())
}

fn block_dev_dir(path: &Path) -> Option<PathBuf> {
    let dev = std::fs::metadata(path).ok()?.dev();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    Some(PathBuf::from(format!("/sys/dev/block/{major}:{minor}")))
}

fn is_crypt(dir: &Path, depth: u8) -> bool {
    if depth > 8 {
        return false;
    }
    if std::fs::read_to_string(dir.join("dm/uuid")).is_ok_and(|u| u.starts_with("CRYPT-")) {
        return true;
    }
    // Partition : remonter au disque parent ; LVM ou RAID : suivre les esclaves.
    let mut next: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir.join("slaves")) {
        next.extend(entries.flatten().map(|e| e.path()));
    }
    next.iter()
        .any(|d| is_crypt(&std::fs::canonicalize(d).unwrap_or(d.clone()), depth + 1))
}

fn mount_fstype(path: &Path) -> Option<String> {
    let canon = std::fs::canonicalize(path).ok()?;
    let mounts = std::fs::read_to_string("/proc/self/mounts").ok()?;
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let _src = f.next()?;
            let target = f.next()?.replace("\\040", " ");
            let fstype = f.next()?;
            canon
                .starts_with(&target)
                .then(|| (target.len(), fstype.to_owned()))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, t)| t)
}

impl HostProbe for RealHost {
    fn kernel_release(&self) -> String {
        read("/proc/sys/kernel/osrelease").unwrap_or_default()
    }

    fn cgroup2_mounted(&self) -> bool {
        Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
    }

    fn userns_allowed(&self) -> bool {
        read("/proc/sys/user/max_user_namespaces")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            > 0
    }

    fn landlock_abi(&self) -> Option<u8> {
        read("/sys/kernel/security/lsm")?
            .split(',')
            .any(|m| m == "landlock")
            .then_some(1)
    }

    fn yama_scope(&self) -> Option<u8> {
        read("/proc/sys/kernel/yama/ptrace_scope")?.parse().ok()
    }

    fn path_encrypted(&self, p: &Path) -> bool {
        block_dev_dir(p).is_some_and(|d| is_crypt(&std::fs::canonicalize(&d).unwrap_or(d), 0))
    }

    fn fscrypt_supported(&self, p: &Path) -> bool {
        match mount_fstype(p).as_deref() {
            Some("ext4") => Path::new("/sys/fs/ext4/features/encryption").exists(),
            Some("f2fs") => Path::new("/sys/fs/f2fs/features/encryption").exists(),
            _ => false,
        }
    }
}
