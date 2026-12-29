//! Filtre seccomp des conteneurs : liste de refus (EPERM), le reste passe.
//!
//! Une liste de refus casse moins d'images qu'une liste d'autorisation et
//! couvre ce qui compte vraiment ici : trousseau du noyau, BPF, modules,
//! montages, création de namespaces, traçage, horloge, redémarrage.
//! `clone3` répond ENOSYS pour que la libc retombe sur `clone`, dont on peut
//! filtrer les drapeaux de namespace.

use std::collections::BTreeMap;

use crate::execwatch::{RET_ERRNO_EPERM, X32_BIT};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// Appels système refusés (EPERM) dans tous les conteneurs.
pub const DENIED: &[&str] = &[
    "keyctl",
    "add_key",
    "request_key",
    "bpf",
    "perf_event_open",
    "userfaultfd",
    "kexec_load",
    "kexec_file_load",
    "init_module",
    "finit_module",
    "delete_module",
    "mount",
    "umount2",
    "pivot_root",
    "move_mount",
    "open_tree",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
    "mount_setattr",
    "unshare",
    "setns",
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "kcmp",
    "open_by_handle_at",
    "name_to_handle_at",
    "swapon",
    "swapoff",
    "reboot",
    "acct",
    "settimeofday",
    "clock_settime",
    "clock_adjtime",
    "adjtimex",
    "syslog",
    "quotactl",
    "vhangup",
    "fanotify_init",
    "personality",
    // Ses opérations se font hors de la vue de seccomp, et il a servi à sortir
    // de conteneurs ; Docker et containerd le refusent aussi.
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
];

/// Ce qu'une session de traçage a de plus, et rien d'autre.
const TRACING: &[&str] = &["ptrace", "process_vm_readv", "process_vm_writev"];

/// Refusé en plus au processus de sauvegarde : il ne lance rien et ne parle à
/// personne. `open_by_handle_at`, qui ouvrirait n'importe quel fichier du disque
/// avec `CAP_DAC_READ_SEARCH`, est déjà dans [`DENIED`]. `ioctl` retirerait les
/// clés des volumes chiffrés ; seuls les deux de la bibliothèque standard restent.
/// Il peut avoir reçu des connexions : elles restent où elles mènent.
const COFFRE: &[&str] = &[
    "execve",
    "execveat",
    "socket",
    "connect",
    "bind",
    "listen",
    "chroot",
    "pidfd_getfd",
];

/// À qui s'applique le filtre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Applications et sessions de débogage.
    Normal,
    /// Session de traçage : elle attache et lit la mémoire.
    Trace,
    /// Processus de sauvegarde (`ruche __coffre`).
    Coffre,
}

/// `libc` n'expose pas ce numéro pour aarch64-musl ; le noyau le fixe à 294
/// dans la table générique (include/uapi/asm-generic/unistd.h).
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: i64 = 294;
#[cfg(not(target_arch = "aarch64"))]
const SYS_KEXEC_FILE_LOAD: i64 = libc::SYS_kexec_file_load;

fn number(name: &str) -> Option<i64> {
    let n = match name {
        "keyctl" => libc::SYS_keyctl,
        "add_key" => libc::SYS_add_key,
        "request_key" => libc::SYS_request_key,
        "bpf" => libc::SYS_bpf,
        "perf_event_open" => libc::SYS_perf_event_open,
        "userfaultfd" => libc::SYS_userfaultfd,
        "kexec_load" => libc::SYS_kexec_load,
        "kexec_file_load" => SYS_KEXEC_FILE_LOAD,
        "init_module" => libc::SYS_init_module,
        "finit_module" => libc::SYS_finit_module,
        "delete_module" => libc::SYS_delete_module,
        "mount" => libc::SYS_mount,
        "umount2" => libc::SYS_umount2,
        "pivot_root" => libc::SYS_pivot_root,
        "move_mount" => libc::SYS_move_mount,
        "open_tree" => libc::SYS_open_tree,
        "fsopen" => libc::SYS_fsopen,
        "fsconfig" => libc::SYS_fsconfig,
        "fsmount" => libc::SYS_fsmount,
        "fspick" => libc::SYS_fspick,
        "mount_setattr" => libc::SYS_mount_setattr,
        "unshare" => libc::SYS_unshare,
        "setns" => libc::SYS_setns,
        "ptrace" => libc::SYS_ptrace,
        "process_vm_readv" => libc::SYS_process_vm_readv,
        "process_vm_writev" => libc::SYS_process_vm_writev,
        "kcmp" => libc::SYS_kcmp,
        "open_by_handle_at" => libc::SYS_open_by_handle_at,
        "name_to_handle_at" => libc::SYS_name_to_handle_at,
        "swapon" => libc::SYS_swapon,
        "swapoff" => libc::SYS_swapoff,
        "reboot" => libc::SYS_reboot,
        "acct" => libc::SYS_acct,
        "settimeofday" => libc::SYS_settimeofday,
        "clock_settime" => libc::SYS_clock_settime,
        "clock_adjtime" => libc::SYS_clock_adjtime,
        "adjtimex" => libc::SYS_adjtimex,
        "syslog" => libc::SYS_syslog,
        "quotactl" => libc::SYS_quotactl,
        "vhangup" => libc::SYS_vhangup,
        "fanotify_init" => libc::SYS_fanotify_init,
        "personality" => libc::SYS_personality,
        "io_uring_setup" => libc::SYS_io_uring_setup,
        "io_uring_enter" => libc::SYS_io_uring_enter,
        "io_uring_register" => libc::SYS_io_uring_register,
        "execve" => libc::SYS_execve,
        "execveat" => libc::SYS_execveat,
        "socket" => libc::SYS_socket,
        "connect" => libc::SYS_connect,
        "bind" => libc::SYS_bind,
        "listen" => libc::SYS_listen,
        "chroot" => libc::SYS_chroot,
        "pidfd_getfd" => libc::SYS_pidfd_getfd,
        _ => return None,
    };
    Some(n)
}

fn arch() -> Result<TargetArch, String> {
    TargetArch::try_from(std::env::consts::ARCH).map_err(|e| e.to_string())
}

/// Construit les programmes BPF, à appliquer tous juste avant `exec`
/// (le noyau empile les filtres ; le plus strict l'emporte).
pub fn build_filter(profile: Profile) -> Result<Vec<BpfProgram>, String> {
    let eperm = SeccompAction::Errno(libc::EPERM as u32);
    let mut deny: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    let en_plus = match profile {
        Profile::Coffre => COFFRE,
        Profile::Normal | Profile::Trace => &[],
    };
    for name in DENIED.iter().chain(en_plus) {
        if profile == Profile::Trace && TRACING.contains(name) {
            continue;
        }
        let n = number(name).ok_or_else(|| format!("appel système inconnu : {name}"))?;
        deny.insert(n, vec![]);
    }
    if profile == Profile::Coffre {
        let sauf = |permis: u64| {
            SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, permis)
                .map_err(|e| e.to_string())
        };
        // Leur type dépend de la libc.
        #[allow(clippy::unnecessary_cast)]
        let regle = vec![sauf(libc::FIONBIO as u64)?, sauf(libc::FIOCLEX as u64)?];
        let regle = SeccompRule::new(regle).map_err(|e| e.to_string())?;
        deny.insert(libc::SYS_ioctl, vec![regle]);
    }
    // `personality` : seule la valeur par défaut (et la lecture 0xffffffff) passe.
    let persona = |v: u64| {
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, v)
            .map_err(|e| e.to_string())
    };
    deny.insert(
        libc::SYS_personality,
        vec![
            SeccompRule::new(vec![
                persona(0)?,
                persona(0xffff_ffff)?,
                persona(0x0800_0000)?,
            ])
            .map_err(|e| e.to_string())?,
        ],
    );
    // `clone` avec un drapeau de namespace : refusé.
    for f in [
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWNS,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWUTS,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWCGROUP,
    ] {
        let cond = SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(f as u64),
            f as u64,
        )
        .map_err(|e| e.to_string())?;
        deny.entry(libc::SYS_clone)
            .or_default()
            .push(SeccompRule::new(vec![cond]).map_err(|e| e.to_string())?);
    }
    let arch = arch()?;
    let main =
        SeccompFilter::new(deny, SeccompAction::Allow, eperm, arch).map_err(|e| e.to_string())?;
    let main: BpfProgram = main
        .try_into()
        .map_err(|e: seccompiler::BackendError| e.to_string())?;
    // clone3 → ENOSYS, dans un second filtre.
    let mut enosys = BTreeMap::new();
    enosys.insert(libc::SYS_clone3, vec![]);
    let pre = SeccompFilter::new(
        enosys,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        arch,
    )
    .map_err(|e| e.to_string())?;
    let pre: BpfProgram = pre
        .try_into()
        .map_err(|e: seccompiler::BackendError| e.to_string())?;
    let mut tous = vec![main, pre];
    if cfg!(target_arch = "x86_64") {
        tous.push(sans_x32());
    }
    Ok(tous)
}

/// Refuse les appels x32 : le même noyau, sous d'autres numéros, que les deux
/// autres filtres ne connaissent pas. −1, qui n'est aucun appel, passe : le
/// noyau y répond `ENOSYS`.
fn sans_x32() -> BpfProgram {
    let ligne = |code: u32, jt, jf, k| seccompiler::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let saut = |op| libc::BPF_JMP | op | libc::BPF_K;
    let rendre = libc::BPF_RET | libc::BPF_K;
    vec![
        // `seccomp_data.nr` ; l'architecture est déjà vérifiée par les autres.
        ligne(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        ligne(saut(libc::BPF_JGE), 0, 2, X32_BIT),
        ligne(saut(libc::BPF_JEQ), 1, 0, u32::MAX),
        ligne(rendre, 0, 0, RET_ERRNO_EPERM),
        ligne(rendre, 0, 0, libc::SECCOMP_RET_ALLOW),
    ]
}
