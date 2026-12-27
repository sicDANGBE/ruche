//! Lancer un programme dans une instance en marche : sonde `exec`, `ruche load`.
//!
//! Le programme rejoint tous les espaces de l'instance et son cgroup, avec
//! l'utilisateur, les capacités, le filtre seccomp et la règle Landlock de
//! l'application. Il ne peut donc rien de plus qu'elle.
//!
//! ```text
//! démon ── trames ──> assistant `ruche __exec` (hôte, hors du cgroup) ── tube ──> programme
//! ```
//!
//! L'entrée passe par des trames : longueur sur 4 octets (gros-boutiste), puis
//! les données ; une longueur nulle annonce la fin. Si le démon s'arrête ou
//! abandonne avant la sortie du programme, celui-ci est tué. Il ne voit une fin
//! de fichier que si tout est arrivé : une sauvegarde coupée ne passe jamais
//! pour complète.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use nix::sched::CloneFlags;
use nix::sys::signal::{SigSet, SigmaskHow, Signal};
use nix::sys::wait::WaitStatus;
use nix::unistd::Pid;
use rustix::event::{PollFd, PollFlags, poll};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::container::{
    Forked, Res, SPEC_FILE, become_root, ctx, die, fork, open_join, read_report, restrict,
};
use crate::instance::Runtime;
use crate::spec::{ContainerSpec, Join};
use crate::{RuntimeError, seccomp};

/// Données d'une trame, au plus.
const FRAME: usize = 64 * 1024;
/// Code de l'assistant quand le programme n'a pas pu être lancé ou suivi ; la
/// raison est sur sa sortie d'erreur, qui ne sert qu'à cela.
const FAILED: u8 = 125;
/// Temps laissé pour lire ce qu'un programme sorti a écrit.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// Entrée du programme. La détruire avant sa sortie le tue.
#[derive(Debug)]
pub struct Input(tokio::process::ChildStdin);

impl Input {
    /// Envoie des données ; attend quand le programme ne lit pas.
    pub async fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        for part in data.chunks(FRAME) {
            self.0.write_all(&(part.len() as u32).to_be_bytes()).await?;
            self.0.write_all(part).await?;
        }
        Ok(())
    }

    /// Annonce que tout est envoyé : le programme verra la fin de fichier.
    pub async fn close(&mut self) -> std::io::Result<()> {
        self.0.write_all(&[0; 4]).await
    }
}

/// Programme en cours dans une instance.
#[derive(Debug)]
pub struct Program {
    id: String,
    child: tokio::process::Child,
    output: Option<tokio::process::ChildStdout>,
    /// Fin de lecture, une fois le programme sorti.
    until: Option<Instant>,
}

impl Program {
    /// Ce qu'il écrit, sorties normale et d'erreur mêlées ; 0 à la fin.
    pub async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(o) = &mut self.output else {
            return Ok(0);
        };
        let until = match self.until {
            Some(t) => t,
            None => tokio::select! {
                biased;
                n = o.read(buf) => return n,
                _ = self.child.wait() => *self.until.insert(Instant::now() + LAST_WORDS),
            },
        };
        // Un enfant qui a changé de session garde la sortie ouverte.
        tokio::time::timeout_at(until, o.read(buf))
            .await
            .unwrap_or(Ok(0))
    }

    /// Attend sa fin et rend son code (128 + n s'il est tué par le signal n).
    pub async fn wait(mut self) -> Result<i32, RuntimeError> {
        drop(self.output.take());
        let failed = |message: String| RuntimeError::Exec {
            id: self.id.clone(),
            message,
        };
        let mut why = String::new();
        if let Some(e) = &mut self.child.stderr {
            let _ = e.read_to_string(&mut why).await;
        }
        let status = self.child.wait().await;
        let status = status.map_err(|e| failed(e.to_string()))?;
        match status.code() {
            Some(c) if why.is_empty() => Ok(c),
            _ if why.is_empty() => Err(failed("assistant interrompu".into())),
            _ => Err(failed(why.trim().to_owned())),
        }
    }
}

impl Runtime {
    /// Lance `args` dans l'instance `id`. Sans `output`, ce qu'il écrit est jeté.
    pub fn exec(
        &self,
        id: &str,
        args: &[String],
        output: bool,
    ) -> Result<(Input, Program), RuntimeError> {
        let join = self
            .join(id)
            .ok_or_else(|| RuntimeError::NotFound(id.to_owned()))?;
        let mut child = tokio::process::Command::new(&self.helper)
            .arg("__exec")
            .arg(self.instance_dir(id))
            .arg(&join.cgroup)
            .arg(join.pid.to_string())
            .args(args)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(if output {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RuntimeError::io(&self.helper, e))?;
        let input = Input(child.stdin.take().expect("entrée pipée"));
        let output = child.stdout.take();
        Ok((
            input,
            Program {
                id: id.to_owned(),
                child,
                output,
                until: None,
            },
        ))
    }
}

/// Point d'entrée de `ruche __exec <instance> <cgroup> <pid> <programme> [arg…]`.
pub fn exec_main(args: &[String]) -> ExitCode {
    let [instance, cgroup, pid, program @ ..] = args else {
        eprintln!("usage : ruche __exec <instance> <cgroup> <pid> <programme> [arg…]");
        return ExitCode::from(FAILED);
    };
    let r = pid.parse().map_err(|_| "pid illisible".to_string());
    let r = r.and_then(|pid| {
        let join = Join {
            pid,
            cgroup: cgroup.into(),
            watch: false,
        };
        run(Path::new(instance), &join, program)
    });
    match r {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(FAILED)
        }
    }
}

fn run(instance: &Path, join: &Join, program: &[String]) -> Res<i32> {
    if program.is_empty() {
        return Err("aucun programme".into());
    }
    // Rien de ce processus n'est lisible depuis l'instance.
    ctx(
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable),
        || "protection de l'assistant".into(),
    )?;
    let raw = ctx(std::fs::read(instance.join(SPEC_FILE)), || {
        "spécification de l'instance".into()
    })?;
    let spec: ContainerSpec = ctx(serde_json::from_slice(&raw), || "spec illisible".into())?;
    let filters = seccomp::build_filter(seccomp::Profile::Normal)?;
    let procs = join.cgroup.join("cgroup.procs");
    let procs = ctx(OpenOptions::new().write(true).open(&procs), || {
        procs.display().to_string()
    })?;
    // L'arrêt du démon ferme l'entrée, ce qui tue le programme : ces signaux
    // ne doivent pas faire partir l'assistant avant.
    let mut held = SigSet::empty();
    for s in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        held.add(s);
    }
    ctx(
        nix::sys::signal::sigprocmask(SigmaskHow::SIG_BLOCK, Some(&held), None),
        || "signaux".into(),
    )?;
    let target = open_join(join)?;
    ctx(
        nix::sched::setns(
            target.as_fd(),
            CloneFlags::CLONE_NEWUSER
                | CloneFlags::CLONE_NEWNS
                | CloneFlags::CLONE_NEWPID
                | CloneFlags::CLONE_NEWNET
                | CloneFlags::CLONE_NEWUTS
                | CloneFlags::CLONE_NEWIPC
                | CloneFlags::CLONE_NEWCGROUP,
        ),
        || "rejoindre l'instance".into(),
    )?;
    let pipe = || {
        ctx(
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC),
            || "pipe".into(),
        )
    };
    let (data_r, data_w) = pipe()?;
    let (report_r, report_w) = pipe()?;
    // Seul l'enfant naît dans l'espace de processus de l'instance.
    match fork()? {
        Forked::Child => {
            drop((data_w, report_r, target));
            let e = enter(&spec, program, procs, data_r, &held, &filters);
            die(&report_w, &e)
        }
        Forked::Parent(child) => {
            drop((data_r, report_w, procs, target));
            if let Some(why) = read_report(report_r) {
                let _ = nix::sys::wait::waitpid(child, None);
                return Err(why);
            }
            let r = feed(child, data_w);
            end(child, r)
        }
    }
}

/// Devient le programme ; ne revient qu'avec une erreur.
fn enter(
    spec: &ContainerSpec,
    program: &[String],
    mut procs: File,
    input: OwnedFd,
    held: &SigSet,
    filters: &[seccompiler::BpfProgram],
) -> String {
    let r = (|| -> Res<()> {
        // `0` : le processus qui écrit.
        ctx(procs.write_all(b"0"), || "cgroup de l'instance".into())?;
        ctx(rustix::process::setsid(), || "session".into())?;
        ctx(rustix::stdio::dup2_stdin(&input), || "entrée".into())?;
        // La sortie d'erreur de l'assistant est réservée à ses propres messages.
        ctx(rustix::stdio::dup2_stderr(std::io::stdout()), || {
            "sortie".into()
        })?;
        become_root()?;
        restrict(spec)?;
        ctx(
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL)),
            || "lien avec l'assistant".into(),
        )?;
        ctx(std::env::set_current_dir(&spec.cwd), || {
            format!("dossier de travail {}", spec.cwd)
        })?;
        for p in filters {
            ctx(seccompiler::apply_filter(p), || "seccomp".into())?;
        }
        crate::landlock::restrict(&spec.writable_paths, None::<&File>)?;
        ctx(
            nix::sys::signal::sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(held), None),
            || "signaux".into(),
        )
    })();
    if let Err(e) = r {
        return e;
    }
    let env = spec.exec_env.iter();
    let err = std::process::Command::new(&program[0])
        .args(&program[1..])
        .env_clear()
        .envs(env.map(|e| e.split_once('=').unwrap_or((e, ""))))
        .exec();
    format!("exécution de {} : {err}", program[0])
}

/// Tue tout ce que le programme a lancé, puis rend son code.
fn end(child: Pid, fed: Res<()>) -> Res<i32> {
    // Avant de le ramasser : son numéro ne peut pas encore resservir.
    let _ = nix::sys::signal::killpg(child, Signal::SIGKILL);
    let status = ctx(nix::sys::wait::waitpid(child, None), || "attente".into())?;
    fed?;
    match status {
        WaitStatus::Exited(_, code) => Ok(code),
        WaitStatus::Signaled(_, s, _) => Ok(128 + s as i32),
        s => Err(format!("fin inattendue : {s:?}")),
    }
}

/// Découpe l'entrée en trames.
#[derive(Default)]
struct Frames {
    head: Vec<u8>,
    /// Octets de données encore attendus.
    left: usize,
    ended: bool,
}

impl Frames {
    /// Ajoute à `out` les données contenues dans `b`.
    fn push(&mut self, mut b: &[u8], out: &mut Vec<u8>) -> Res<()> {
        while !b.is_empty() {
            if self.ended {
                return Err("données après la fin".into());
            }
            if self.left > 0 {
                let n = self.left.min(b.len());
                out.extend_from_slice(&b[..n]);
                self.left -= n;
                b = &b[n..];
                continue;
            }
            self.head.push(b[0]);
            b = &b[1..];
            if let Ok(len) = <[u8; 4]>::try_from(&self.head[..]) {
                self.left = u32::from_be_bytes(len) as usize;
                self.ended = self.left == 0;
                self.head.clear();
            }
        }
        Ok(())
    }
}

/// Donne l'entrée au programme jusqu'à ce qu'il sorte. Une erreur demande de
/// le tuer.
fn feed(child: Pid, pipe: OwnedFd) -> Res<()> {
    let pid = rustix::process::Pid::from_raw(child.as_raw()).expect("pid positif");
    let exited = ctx(
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()),
        || "suivi du programme".into(),
    )?;
    let flags = ctx(rustix::fs::fcntl_getfl(&pipe), || "tube".into())?;
    ctx(
        rustix::fs::fcntl_setfl(&pipe, flags | rustix::fs::OFlags::NONBLOCK),
        || "tube".into(),
    )?;
    // Sans le tampon de `std` : `poll` ne verrait pas ce qu'il retient.
    let input = std::io::stdin();
    let mut pipe = Some(pipe);
    let mut frames = Frames::default();
    let mut buf = vec![0u8; FRAME];
    let mut data = Vec::new();
    let mut sent = 0;
    loop {
        if sent == data.len() {
            data.clear();
            sent = 0;
            if frames.ended {
                pipe = None;
            }
        }
        // Données en attente : on ne lit pas plus loin, mais une fermeture
        // (HUP) se voit toujours.
        let want = if data.is_empty() {
            PollFlags::IN
        } else {
            PollFlags::empty()
        };
        let mut fds = vec![
            PollFd::new(&exited, PollFlags::IN),
            PollFd::new(&input, want),
        ];
        if let Some(p) = &pipe
            && !data.is_empty()
        {
            fds.push(PollFd::new(p, PollFlags::OUT));
        }
        match poll(&mut fds, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(format!("attente : {e}")),
        }
        let ready: Vec<PollFlags> = fds.iter().map(PollFd::revents).collect();
        drop(fds);
        if !ready[0].is_empty() {
            return Ok(());
        }
        if ready[1].contains(PollFlags::HUP) {
            return Err("interrompu avant la fin".into());
        }
        if ready[1].contains(PollFlags::IN) {
            let n = ctx(rustix::io::read(&input, &mut buf), || "entrée".into())?;
            if n == 0 {
                return Err("interrompu avant la fin".into());
            }
            frames.push(&buf[..n], &mut data)?;
            // Le programme ne lit plus : le reste est jeté.
            if pipe.is_none() {
                data.clear();
            }
        }
        if ready.get(2).is_some_and(|r| !r.is_empty())
            && let Some(p) = &pipe
        {
            match rustix::io::write(p, &data[sent..]) {
                Ok(n) => sent += n,
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
                Err(_) => {
                    pipe = None;
                    data.clear();
                    sent = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_rebuilt_whatever_the_cuts() {
        let mut flux = Vec::new();
        for part in [&b"abc"[..], &[9; 300], b"z"] {
            flux.extend((part.len() as u32).to_be_bytes());
            flux.extend(part);
        }
        flux.extend([0; 4]);
        let whole = [&b"abc"[..], &[9; 300], b"z"].concat();
        for cut in [1, 3, 7, flux.len()] {
            let (mut f, mut out) = (Frames::default(), Vec::new());
            for b in flux.chunks(cut) {
                assert!(!f.ended);
                f.push(b, &mut out).unwrap();
            }
            assert!(f.ended && out == whole, "{cut}");
            assert!(f.push(b"x", &mut out).is_err());
        }
    }
}
