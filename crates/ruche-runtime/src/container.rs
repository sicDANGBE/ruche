//! Assistant de lancement `ruche __run <instance> <cgroup>`.
//!
//! Il tourne dans un processus neuf (relancé par le démon), donc avec un
//! seul fil d'exécution : `fork` y est sûr. Chaîne de processus :
//!
//! ```text
//! P0 assistant (root hôte)   cgroup, uid_map, attend le résultat puis sort
//!  └ P1 (nouveau userns)     rejoint le netns, crée mnt/pid/uts/ipc/cgroup ns, sort
//!     └ P2 init (pid 1)      montages, pivot_root, droits réduits, seccomp ;
//!        │                    attend la charge, relaie les signaux, écrit le code de sortie
//!        └ charge utile       Landlock puis exec
//! ```
//!
//! Les erreurs de P1, P2 et de la charge (avant `exec`) remontent à P0 par
//! un tube fermé à l'`exec` : tube vide = démarrage réussi.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::ExitCode;

use nix::sched::CloneFlags;
use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use nix::sys::wait::{WaitPidFlag, WaitStatus};
use nix::unistd::{ForkResult, Pid};
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use rustix::thread::{CapabilitySet, CapabilitySets};

use crate::cgroup::Cgroup;
use crate::spec::{Confidentiel, ContainerSpec, FichierSecret, Join, SECRETS_DIR};

/// Fichiers de l'instance (dossier d'état).
pub(crate) const SPEC_FILE: &str = "spec.json";
pub(crate) const PID_FILE: &str = "pid";
/// Démarrage de la machine pendant lequel l'instance a été créée.
pub(crate) const BOOT_FILE: &str = "boot";
pub(crate) const EXIT_FILE: &str = "exit";
pub(crate) const LOG_FILE: &str = "output.log";

/// Signaux relayés par l'init à la charge utile.
const FORWARDED: [Signal; 7] = [
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGHUP,
    Signal::SIGQUIT,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
    Signal::SIGWINCH,
];

pub(crate) type Res<T> = Result<T, String>;

pub(crate) fn ctx<T, E: std::fmt::Display>(
    r: Result<T, E>,
    what: impl FnOnce() -> String,
) -> Res<T> {
    r.map_err(|e| format!("{} : {e}", what()))
}

pub(crate) enum Forked {
    Parent(Pid),
    Child,
}

#[allow(unsafe_code)]
pub(crate) fn fork() -> Res<Forked> {
    // SAFETY: l'assistant est un processus relancé par `exec`, sans runtime
    // asynchrone ni autre fil : après `fork`, l'enfant n'hérite d'aucun
    // verrou tenu par un autre fil. Aucune bibliothèque utilisée ici ne
    // démarre de fil en arrière-plan.
    match unsafe { nix::unistd::fork() } {
        Ok(ForkResult::Parent { child }) => Ok(Forked::Parent(child)),
        Ok(ForkResult::Child) => Ok(Forked::Child),
        Err(e) => Err(format!("fork : {e}")),
    }
}

/// Écrit l'erreur dans le tube de compte rendu et termine le processus.
pub(crate) fn die(report: &OwnedFd, msg: &str) -> ! {
    let _ = rustix::io::write(report, msg.as_bytes());
    std::process::exit(1)
}

/// Point d'entrée de `ruche __run <dossier d'instance> <dossier cgroup>`.
pub fn run_main(args: &[String]) -> ExitCode {
    let [instance, cgroup] = args else {
        eprintln!("usage : ruche __run <dossier d'instance> <dossier cgroup>");
        return ExitCode::from(2);
    };
    match run(Path::new(instance), Path::new(cgroup)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(instance: &Path, cgroup_dir: &Path) -> Res<()> {
    let raw = ctx(fs::read(instance.join(SPEC_FILE)), || {
        format!("{}", instance.join(SPEC_FILE).display())
    })?;
    let spec: ContainerSpec = ctx(serde_json::from_slice(&raw), || "spec illisible".into())?;
    let secret = ctx(Confidentiel::lire(std::io::stdin().lock()), || {
        "environnement non reçu".into()
    })?;
    // Session de débogage : l'entrée standard est un canal vers le démon, qui
    // recevra par là le terminal.
    let channel = if spec.tty {
        Some(ctx(std::io::stdin().as_fd().try_clone_to_owned(), || {
            "canal du démon".into()
        })?)
    } else {
        None
    };
    let (profile, join) = match &spec.join {
        Some(j) => (crate::seccomp::Profile::Trace, Some(open_join(j)?)),
        None => (crate::seccomp::Profile::Normal, None),
    };
    let seccomp = crate::seccomp::build_filter(profile)?;

    // Cgroup d'abord : tous les descendants y naissent.
    let cg = Cgroup::new(cgroup_dir.to_path_buf());
    let home = own_cgroup();
    cg.create().map_err(|e| e.to_string())?;
    cg.set_limits(spec.cpu_millis, spec.memory_max, spec.pids_max)
        .map_err(|e| e.to_string())?;
    cg.add_process(std::process::id())
        .map_err(|e| e.to_string())?;

    let log = ctx(
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(instance.join(LOG_FILE)),
        || "journal".into(),
    )?;
    // La charge utile rouvre parfois sa sortie par /proc/self/fd/1
    // (nginx : error.log -> /dev/stderr) : le journal lui appartient.
    ctx(
        std::os::unix::fs::fchown(
            &log,
            Some(spec.uid_range.start + spec.uid),
            Some(spec.uid_range.start + spec.gid),
        ),
        || "propriétaire du journal".into(),
    )?;
    let exit_file = ctx(
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(instance.join(EXIT_FILE)),
        || "fichier de sortie".into(),
    )?;
    let _ = fs::remove_file(instance.join(PID_FILE));
    let netns = match &spec.netns {
        Some(p) => Some(ctx(File::open(p), || format!("netns {}", p.display()))?),
        None => None,
    };

    let pipe = || {
        ctx(
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC),
            || "pipe".into(),
        )
    };
    let (ready_r, ready_w) = pipe()?;
    let (mapped_r, mapped_w) = pipe()?;
    let (pid_r, pid_w) = pipe()?;
    let (report_r, report_w) = pipe()?;

    match fork()? {
        Forked::Child => {
            drop((ready_r, mapped_w, pid_r, report_r));
            stage1(
                &spec, secret, netns, join, ready_w, mapped_r, pid_w, report_w, log, exit_file,
                channel, &seccomp,
            )
        }
        Forked::Parent(p1) => {
            drop(secret);
            drop((
                ready_w, mapped_r, pid_w, report_w, log, exit_file, netns, join, channel,
            ));
            // P0 quitte le cgroup de l'instance : un cgroup.kill ne doit pas l'atteindre.
            if let Some(home) = &home {
                let _ = fs::write(home.join("cgroup.procs"), std::process::id().to_string());
            }
            let result = parent(&spec, p1, ready_r, mapped_w, pid_r, report_r);
            let _ = nix::sys::wait::waitpid(p1, None);
            match result {
                Ok(pid) => {
                    ctx(fs::write(instance.join(PID_FILE), pid.to_string()), || {
                        "fichier pid".into()
                    })?;
                    Ok(())
                }
                Err(e) => {
                    let _ = cg.kill();
                    Err(e)
                }
            }
        }
    }
}

/// Tient le conteneur à rejoindre par un descripteur, puis vérifie que c'est
/// bien lui : un pid réutilisé n'est plus dans son cgroup.
pub(crate) fn open_join(j: &Join) -> Res<OwnedFd> {
    let gone = || format!("le conteneur du processus {} n'est plus en marche", j.pid);
    let raw = i32::try_from(j.pid).ok();
    let pid = raw
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(gone)?;
    let fd = ctx(
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()),
        gone,
    )?;
    let procs = ctx(fs::read_to_string(j.cgroup.join("cgroup.procs")), gone)?;
    if procs.lines().any(|l| l == j.pid.to_string()) {
        Ok(fd)
    } else {
        Err(gone())
    }
}

/// Cgroup courant du processus (`/proc/self/cgroup`, ligne `0::`).
fn own_cgroup() -> Option<std::path::PathBuf> {
    let s = fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = s.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/')))
}

fn parent(
    spec: &ContainerSpec,
    p1: Pid,
    ready: OwnedFd,
    mapped: OwnedFd,
    pid_r: OwnedFd,
    report: OwnedFd,
) -> Res<u32> {
    let mut b = [0u8; 1];
    let mut ready = File::from(ready);
    if ready.read(&mut b).unwrap_or(0) != 1 {
        return Err(read_report(report).unwrap_or_else(|| "l'étape userns a échoué".into()));
    }
    // Un espace rejoint a déjà ses correspondances.
    if spec.join.is_none() {
        let map = format!("0 {} {}\n", spec.uid_range.start, spec.uid_range.len);
        ctx(fs::write(format!("/proc/{p1}/uid_map"), &map), || {
            "uid_map".into()
        })?;
        ctx(fs::write(format!("/proc/{p1}/gid_map"), &map), || {
            "gid_map".into()
        })?;
    }
    ctx(File::from(mapped).write_all(b"m"), || {
        "synchronisation".into()
    })?;

    let mut pid = String::new();
    let _ = File::from(pid_r).read_to_string(&mut pid);
    if let Some(msg) = read_report(report) {
        return Err(msg);
    }
    pid.trim()
        .parse()
        .map_err(|_| "pid de l'init non reçu".to_string())
}

pub(crate) fn read_report(report: OwnedFd) -> Option<String> {
    let mut msg = String::new();
    let _ = File::from(report).read_to_string(&mut msg);
    (!msg.is_empty()).then_some(msg)
}

#[allow(clippy::too_many_arguments)]
fn stage1(
    spec: &ContainerSpec,
    secret: Confidentiel,
    netns: Option<File>,
    join: Option<OwnedFd>,
    ready: OwnedFd,
    mapped: OwnedFd,
    pid_w: OwnedFd,
    report: OwnedFd,
    log: File,
    exit_file: File,
    channel: Option<OwnedFd>,
    seccomp: &[seccompiler::BpfProgram],
) -> ! {
    let r = (|| -> Res<()> {
        if let Some(ns) = netns {
            ctx(
                nix::sched::setns(ns.as_fd(), CloneFlags::CLONE_NEWNET),
                || "rejoindre le netns".into(),
            )?;
        }
        match &join {
            Some(target) => ctx(
                nix::sched::setns(
                    target.as_fd(),
                    CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWPID,
                ),
                || "rejoindre l'instance".into(),
            )?,
            None => ctx(nix::sched::unshare(CloneFlags::CLONE_NEWUSER), || {
                "userns".into()
            })?,
        }
        ctx(rustix::io::write(&ready, b"r"), || "synchronisation".into())?;
        let mut b = [0u8; 1];
        if rustix::io::read(&mapped, &mut b).unwrap_or(0) != 1 {
            return Err("plage d'uid non posée".into());
        }
        become_root()?;
        let mut flags = CloneFlags::CLONE_NEWNS
            | CloneFlags::CLONE_NEWUTS
            | CloneFlags::CLONE_NEWIPC
            | CloneFlags::CLONE_NEWCGROUP;
        if join.is_none() {
            flags |= CloneFlags::CLONE_NEWPID;
        }
        if spec.netns.is_none() {
            flags |= CloneFlags::CLONE_NEWNET;
        }
        ctx(nix::sched::unshare(flags), || "namespaces".into())
    })();
    if let Err(e) = r {
        die(&report, &e);
    }
    match fork() {
        Ok(Forked::Child) => {
            drop(pid_w);
            init(spec, secret, report, log, exit_file, channel, seccomp)
        }
        Ok(Forked::Parent(p2)) => {
            let _ = rustix::io::write(&pid_w, p2.as_raw().to_string().as_bytes());
            std::process::exit(0)
        }
        Err(e) => die(&report, &e),
    }
}

pub(crate) fn become_root() -> Res<()> {
    let zero_g = rustix::process::Gid::from_raw(0);
    let zero_u = rustix::process::Uid::from_raw(0);
    ctx(
        rustix::thread::set_thread_res_gid(zero_g, zero_g, zero_g),
        || "setresgid".into(),
    )?;
    ctx(rustix::thread::set_thread_groups(&[]), || {
        "setgroups".into()
    })?;
    ctx(
        rustix::thread::set_thread_res_uid(zero_u, zero_u, zero_u),
        || "setresuid".into(),
    )
}

/// P2 : pid 1 du conteneur, ou simple processus de l'espace rejoint.
fn init(
    spec: &ContainerSpec,
    secret: Confidentiel,
    report: OwnedFd,
    log: File,
    exit_file: File,
    channel: Option<OwnedFd>,
    seccomp: &[seccompiler::BpfProgram],
) -> ! {
    if let Err(e) = prepare(spec, &secret.fichiers, &log) {
        die(&report, &e);
    }
    let tty = match channel.as_ref().map(open_tty).transpose() {
        Ok(t) => t,
        Err(e) => die(&report, &e),
    };
    // Signaux bloqués avant le fork : aucun ne se perd entre les deux.
    let mut set = SigSet::empty();
    set.add(Signal::SIGCHLD);
    for s in FORWARDED {
        set.add(s);
    }
    if let Err(e) = nix::sys::signal::sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None) {
        die(&report, &format!("masque de signaux : {e}"));
    }
    for p in seccomp {
        if let Err(e) = seccompiler::apply_filter(p) {
            die(&report, &format!("seccomp : {e}"));
        }
    }
    let child = match fork() {
        Ok(Forked::Child) => {
            drop(exit_file);
            let _ = nix::sys::signal::sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&set), None);
            let r = match &tty {
                // Le noyau refuse `ptrace` à un traceur sous Landlock.
                Some(t) if spec.join.is_some() => take_tty(t).and_then(|()| {
                    let watch = spec.join.as_ref().is_some_and(|j| j.watch);
                    match channel.filter(|_| watch) {
                        Some(c) => submit_execs(&c),
                        None => Ok(()),
                    }
                }),
                Some(t) => take_tty(t)
                    .and_then(|()| crate::landlock::restrict(&session_writable(), Some(&log))),
                None => crate::landlock::restrict(&spec.writable_paths, Some(&log)),
            };
            if let Err(e) = r {
                die(&report, &e);
            }
            let err = std::process::Command::new(&spec.args[0])
                .args(&spec.args[1..])
                .env_clear()
                .envs(
                    secret
                        .env
                        .iter()
                        .map(|e| e.split_once('=').unwrap_or((e, ""))),
                )
                .exec();
            die(&report, &format!("exécution de {} : {err}", spec.args[0]))
        }
        Ok(Forked::Parent(c)) => c,
        Err(e) => die(&report, &e),
    };
    // L'init vit aussi longtemps que la charge : il oublie les secrets.
    drop(secret);
    // Plus rien à signaler : seule la charge garde le tube jusqu'à son exec.
    drop(report);
    // Seule la session tient le terminal : il se ferme avec elle.
    drop(tty);
    supervise(child, &set, exit_file)
}

/// À partir d'ici, tout `exec`, à commencer par celui de la session, attend
/// l'accord du démon.
fn submit_execs(channel: &OwnedFd) -> Res<()> {
    let what = || "surveillance des programmes".to_string();
    let listener = ctx(crate::execwatch::install(), what)?;
    ctx(crate::debug::send_fd(channel, listener.as_fd()), what)
}

/// Ouvre un terminal dans le `devpts` du conteneur, envoie le côté maître au
/// démon et garde l'autre pour la session.
fn open_tty(channel: &OwnedFd) -> Res<OwnedFd> {
    use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = ctx(openpt(flags), || "terminal".into())?;
    ctx(unlockpt(&master), || "terminal".into())?;
    let slave = ctx(ioctl_tiocgptpeer(&master, flags), || "terminal".into())?;
    ctx(crate::debug::send_fd(channel, master.as_fd()), || {
        "envoi du terminal au démon".into()
    })?;
    Ok(slave)
}

/// Prend le terminal comme terminal de contrôle et comme entrées-sorties.
fn take_tty(slave: &OwnedFd) -> Res<()> {
    let what = || "terminal de contrôle".to_string();
    ctx(rustix::process::setsid(), what)?;
    ctx(rustix::process::ioctl_tiocsctty(slave), what)?;
    ctx(rustix::stdio::dup2_stdin(slave), what)?;
    ctx(rustix::stdio::dup2_stdout(slave), what)?;
    ctx(rustix::stdio::dup2_stderr(slave), what)
}

/// Une session écrit partout chez elle, jamais dans la racine de l'application.
fn session_writable() -> Vec<String> {
    fs::read_dir("/")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().display().to_string())
        .filter(|p| p != crate::debug::CIBLE)
        .collect()
}

/// Boucle de l'init : relaie les signaux, ramasse les zombies, écrit le code de sortie.
fn supervise(child: Pid, set: &SigSet, mut exit_file: File) -> ! {
    loop {
        let Ok(sig) = set.wait() else { continue };
        if sig != Signal::SIGCHLD {
            let _ = nix::sys::signal::kill(child, sig);
            continue;
        }
        loop {
            match nix::sys::wait::waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::Exited(pid, code)) if pid == child => finish(&mut exit_file, code),
                Ok(WaitStatus::Signaled(pid, s, _)) if pid == child => {
                    finish(&mut exit_file, 128 + s as i32)
                }
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

fn finish(exit_file: &mut File, code: i32) -> ! {
    let _ = exit_file.write_all(code.to_string().as_bytes());
    let _ = exit_file.sync_all();
    std::process::exit(code)
}

/// Montages, pivot_root, nom d'hôte, sorties, limites, identité, capacités.
fn prepare(spec: &ContainerSpec, secrets: &[FichierSecret], log: &File) -> Res<()> {
    let root = &spec.rootfs;
    ctx(
        rustix::mount::mount_change(
            "/",
            MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
        ),
        || "propagation privée".into(),
    )?;
    ctx(rustix::mount::mount_bind_recursive(root, root), || {
        format!("racine {}", root.display())
    })?;

    let at = |p: &str| root.join(p.trim_start_matches('/'));
    let nosuid = MountFlags::NOSUID | MountFlags::NODEV;
    mount_fs(
        "proc",
        &at("/proc"),
        "proc",
        nosuid | MountFlags::NOEXEC,
        None,
    )?;
    mount_fs(
        "tmpfs",
        &at("/dev"),
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some("mode=755,size=65536k"),
    )?;
    for dev in ["null", "zero", "full", "random", "urandom", "tty"] {
        let target = at(&format!("/dev/{dev}"));
        ctx(File::create(&target), || format!("{}", target.display()))?;
        ctx(
            rustix::mount::mount_bind(format!("/dev/{dev}"), &target),
            || format!("/dev/{dev}"),
        )?;
    }
    mkdir(&at("/dev/pts"))?;
    mount_fs(
        "devpts",
        &at("/dev/pts"),
        "devpts",
        MountFlags::NOSUID | MountFlags::NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )?;
    mkdir(&at("/dev/shm"))?;
    mount_fs(
        "shm",
        &at("/dev/shm"),
        "tmpfs",
        nosuid | MountFlags::NOEXEC,
        Some("mode=1777,size=65536k"),
    )?;
    mkdir(&at("/dev/mqueue"))?;
    mount_fs(
        "mqueue",
        &at("/dev/mqueue"),
        "mqueue",
        nosuid | MountFlags::NOEXEC,
        None,
    )?;
    for (link, target) in [
        ("/dev/ptmx", "pts/ptmx"),
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
    ] {
        ctx(std::os::unix::fs::symlink(target, at(link)), || {
            link.to_string()
        })?;
    }

    // /sys : tmpfs vide en lecture seule, avec seulement le cgroup de l'instance.
    mount_fs(
        "tmpfs",
        &at("/sys"),
        "tmpfs",
        nosuid | MountFlags::NOEXEC,
        Some("mode=755,size=16k"),
    )?;
    mkdir(&at("/sys/fs"))?;
    mkdir(&at("/sys/fs/cgroup"))?;
    mount_fs(
        "cgroup2",
        &at("/sys/fs/cgroup"),
        "cgroup2",
        nosuid | MountFlags::NOEXEC | MountFlags::RDONLY,
        None,
    )?;
    remount_ro(&at("/sys"))?;

    for t in &spec.tmpfs {
        let opts = format!("mode=1777,size={}", t.size);
        mount_fs("tmpfs", &at(&t.target), "tmpfs", nosuid, Some(&opts))?;
    }
    for b in &spec.mounts {
        let target = at(&b.target);
        if !target.exists() {
            return Err(format!("point de montage {} absent de l'image", b.target));
        }
        ctx(rustix::mount::mount_bind(&b.source, &target), || {
            format!("volume {}", b.source.display())
        })?;
        let mut flags = MountFlags::BIND | nosuid;
        if b.readonly {
            flags |= MountFlags::RDONLY;
        }
        if b.noexec {
            flags |= MountFlags::NOEXEC;
        }
        remount(&target, flags)?;
    }
    if !secrets.is_empty() {
        mount_secrets(root, secrets, spec.uid, spec.gid)?;
    }
    for f in crate::spec::MASKED_FILES {
        let target = at(f);
        if target.exists() {
            ctx(rustix::mount::mount_bind(at("/dev/null"), &target), || {
                format!("masque {f}")
            })?;
        }
    }
    for d in crate::spec::MASKED_DIRS {
        let target = at(d);
        if target.is_dir() {
            mount_fs(
                "tmpfs",
                &target,
                "tmpfs",
                nosuid | MountFlags::RDONLY,
                Some("size=0"),
            )?;
        }
    }
    for p in crate::spec::READONLY_PATHS {
        let target = at(p);
        if target.exists() {
            ctx(
                rustix::mount::mount_bind_recursive(&target, &target),
                || format!("lecture seule {p}"),
            )?;
            remount_ro(&target)?;
        }
    }

    ctx(std::env::set_current_dir(root), || "chdir racine".into())?;
    ctx(rustix::process::pivot_root(".", "."), || {
        "pivot_root".into()
    })?;
    ctx(rustix::mount::unmount(".", UnmountFlags::DETACH), || {
        "détachement de l'ancienne racine".into()
    })?;
    ctx(std::env::set_current_dir("/"), || "chdir /".into())?;
    if spec.readonly_rootfs {
        remount_ro(Path::new("/"))?;
    }
    ctx(
        rustix::system::sethostname(spec.hostname.as_bytes()),
        || "nom d'hôte".into(),
    )?;

    // Sorties vers le journal de l'instance, entrée vide.
    let null = ctx(File::open("/dev/null"), || "/dev/null".into())?;
    ctx(rustix::stdio::dup2_stdin(&null), || "stdin".into())?;
    ctx(rustix::stdio::dup2_stdout(log), || "stdout".into())?;
    ctx(rustix::stdio::dup2_stderr(log), || "stderr".into())?;

    restrict(spec)?;
    ctx(std::env::set_current_dir(&spec.cwd), || {
        format!("dossier de travail {}", spec.cwd)
    })?;
    Ok(())
}

/// Limites, identité et capacités de l'application, sans retour possible.
pub(crate) fn restrict(spec: &ContainerSpec) -> Res<()> {
    let lim = rustix::process::Rlimit {
        current: Some(spec.nofile),
        maximum: Some(spec.nofile),
    };
    ctx(
        rustix::process::setrlimit(rustix::process::Resource::Nofile, lim),
        || "RLIMIT_NOFILE".into(),
    )?;

    // Un vidage mémoire écrirait les secrets de l'application sur l'hôte.
    ctx(
        rustix::process::setrlimit(
            rustix::process::Resource::Core,
            rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        ),
        || "RLIMIT_CORE".into(),
    )?;

    drop_privileges(spec)?;
    if spec.no_new_privs {
        ctx(rustix::thread::set_no_new_privs(true), || {
            "no_new_privs".into()
        })?;
    }
    Ok(())
}

/// Écrit les secrets dans un tmpfs de l'instance, puis le passe en lecture
/// seule. Le dossier se traverse mais ne se liste pas (0711) ; chaque fichier
/// n'est lisible que de l'utilisateur de l'application.
fn mount_secrets(root: &Path, secrets: &[FichierSecret], uid: u32, gid: u32) -> Res<()> {
    let dir = root.join(SECRETS_DIR.trim_start_matches('/'));
    mkdir(&dir)?;
    mount_fs(
        "tmpfs",
        &dir,
        "tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        Some("mode=711,size=1m"),
    )?;
    for s in secrets {
        let name = Path::new(&s.chemin)
            .strip_prefix(SECRETS_DIR)
            .ok()
            .and_then(Path::to_str)
            .filter(|n| !n.is_empty() && *n != ".." && !n.contains('/'))
            .ok_or_else(|| format!("chemin de secret refusé : {}", s.chemin))?;
        let what = || format!("secret {}", s.chemin);
        let mut f = ctx(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(dir.join(name)),
            what,
        )?;
        ctx(f.write_all(&s.contenu), what)?;
        ctx(std::os::unix::fs::fchown(&f, Some(uid), Some(gid)), what)?;
    }
    remount_ro(&dir)
}

fn allowed_caps(spec: &ContainerSpec) -> Res<CapabilitySet> {
    let mut set = CapabilitySet::empty();
    for c in &spec.capabilities {
        set |= CapabilitySet::from_name(c).ok_or_else(|| format!("capacité inconnue : {c}"))?;
    }
    Ok(set)
}

pub(crate) fn drop_privileges(spec: &ContainerSpec) -> Res<()> {
    let keep = allowed_caps(spec)?;
    for cap in CapabilitySet::all().iter() {
        if !keep.contains(cap) {
            match rustix::thread::remove_capability_from_bounding_set(cap) {
                Ok(()) | Err(rustix::io::Errno::INVAL) => {}
                Err(e) => return Err(format!("ensemble bornant : {e}")),
            }
        }
    }
    let tracer = spec.join.is_some();
    if tracer {
        // Sans quoi quitter l'uid 0 les effacerait.
        ctx(rustix::thread::set_keep_capabilities(true), || {
            "capacités".into()
        })?;
    }
    let gid = rustix::process::Gid::from_raw(spec.gid);
    let uid = rustix::process::Uid::from_raw(spec.uid);
    let groups: Vec<_> = spec
        .groups
        .iter()
        .map(|g| rustix::process::Gid::from_raw(*g))
        .collect();
    ctx(rustix::thread::set_thread_groups(&groups), || {
        "groupes".into()
    })?;
    ctx(rustix::thread::set_thread_res_gid(gid, gid, gid), || {
        "gid".into()
    })?;
    ctx(rustix::thread::set_thread_res_uid(uid, uid, uid), || {
        "uid".into()
    })?;
    let effective = if spec.uid == 0 || tracer {
        keep
    } else {
        CapabilitySet::empty()
    };
    let sets = CapabilitySets {
        effective,
        permitted: effective,
        inheritable: if tracer {
            effective
        } else {
            CapabilitySet::empty()
        },
    };
    ctx(rustix::thread::set_capabilities(None, sets), || {
        "capacités".into()
    })?;
    ctx(rustix::thread::clear_ambient_capability_set(), || {
        "capacités ambiantes".into()
    })?;
    if tracer {
        for cap in effective.iter() {
            ctx(
                rustix::thread::configure_capability_in_ambient_set(cap, true),
                || "capacités ambiantes".into(),
            )?;
        }
    }
    Ok(())
}

pub(crate) fn mkdir(p: &Path) -> Res<()> {
    match fs::create_dir(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("{} : {e}", p.display())),
    }
}

pub(crate) fn mount_fs(
    source: &str,
    target: &Path,
    fstype: &str,
    flags: MountFlags,
    data: Option<&str>,
) -> Res<()> {
    if !target.is_dir() {
        // Le chemin vu de l'image, pas celui de l'hôte.
        let inside = target.to_string_lossy();
        let inside = inside.split_once("/rootfs/").map_or(&*inside, |(_, p)| p);
        return Err(format!(
            "point de montage /{} absent de l'image",
            inside.trim_start_matches('/')
        ));
    }
    let data = data.map(|d| CString::new(d).expect("options sans octet nul"));
    ctx(
        rustix::mount::mount(source, target, fstype, flags, data.as_deref()),
        || format!("montage {fstype} sur {}", target.display()),
    )
}

/// Remontage en gardant les drapeaux verrouillés du montage d'origine.
pub(crate) fn remount(target: &Path, flags: MountFlags) -> Res<()> {
    let st = ctx(rustix::fs::statvfs(target), || {
        format!("statvfs {}", target.display())
    })?;
    use rustix::fs::StatVfsMountFlags as F;
    let mut all = flags | MountFlags::BIND;
    for (have, want) in [
        (F::NOSUID, MountFlags::NOSUID),
        (F::NODEV, MountFlags::NODEV),
        (F::NOEXEC, MountFlags::NOEXEC),
        (F::NOATIME, MountFlags::NOATIME),
        (F::NODIRATIME, MountFlags::NODIRATIME),
        (F::RELATIME, MountFlags::RELATIME),
    ] {
        if st.f_flag.contains(have) {
            all |= want;
        }
    }
    ctx(rustix::mount::mount_remount(target, all, ""), || {
        format!("remontage {}", target.display())
    })
}

fn remount_ro(target: &Path) -> Res<()> {
    remount(target, MountFlags::RDONLY)
}
