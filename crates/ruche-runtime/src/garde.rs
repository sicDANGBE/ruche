//! `ruche __garde <cgroup> <secondes> [lacher]` : arrête une session de débogage à
//! l'échéance, ou dès que le démon disparaît (fin de son entrée standard).
//!
//! C'est un processus à part pour que la limite tienne même si le démon est
//! tué : sans lui, une session survivrait sans personne pour la fermer.

use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};

use crate::RuntimeError;
use crate::cgroup::Cgroup;

/// Un lancement interrompu peut encore remplir le cgroup : on insiste.
const INSIST: Duration = Duration::from_secs(3);

/// Temps laissé, par signal, aux outils qui tiennent une application : tués
/// net, ils y laisseraient leurs points d'arrêt.
const LET_GO: Duration = Duration::from_millis(2500);

/// Demande aux outils de lâcher l'application, tant qu'il en reste.
fn let_go(cg: &Cgroup) {
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        for pid in cg.procs().unwrap_or_default() {
            if let Ok(pid) = i32::try_from(pid) {
                let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal);
            }
        }
        let start = Instant::now();
        while start.elapsed() < LET_GO {
            if cg.procs().is_ok_and(|p| p.is_empty()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Point d'entrée.
pub fn garde_main(args: &[String]) -> ExitCode {
    let (dir, secs, holds) = match args {
        [dir, secs] => (dir, secs, false),
        [dir, secs, l] if l == "lacher" => (dir, secs, true),
        _ => {
            eprintln!("usage : ruche __garde <dossier cgroup> <secondes> [lacher]");
            return ExitCode::from(2);
        }
    };
    let Ok(secs) = secs.parse::<u64>() else {
        return ExitCode::from(2);
    };
    // Un arrêt du service ou un Ctrl-C ne doit pas désarmer la garde.
    let _ = rustix::process::setsid();
    let mut set = SigSet::empty();
    for s in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        set.add(s);
    }
    let _ = sigprocmask(SigmaskHow::SIG_BLOCK, Some(&set), None);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Rien n'est jamais écrit : la lecture ne rend la main qu'à la fermeture.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(Duration::from_secs(secs));
    let cg = Cgroup::new(PathBuf::from(dir));
    if holds {
        let_go(&cg);
    }
    let start = Instant::now();
    while start.elapsed() < INSIST {
        if !cg.dir().exists() && start.elapsed() > INSIST / 2 {
            break;
        }
        let _ = cg.kill();
        std::thread::sleep(Duration::from_millis(50));
    }
    ExitCode::SUCCESS
}

/// Garde armée ; la détruire ferme la session.
#[derive(Debug)]
pub struct Garde {
    _child: tokio::process::Child,
}

impl Garde {
    /// `holds` : la session tient une application réelle, à lâcher d'abord.
    pub(crate) fn arm(
        helper: &Path,
        cgroup: &Path,
        ttl: Duration,
        holds: bool,
    ) -> Result<Self, RuntimeError> {
        let child = tokio::process::Command::new(helper)
            .arg("__garde")
            .arg(cgroup)
            .arg(ttl.as_secs().max(1).to_string())
            .args(holds.then_some("lacher"))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RuntimeError::io(helper, e))?;
        Ok(Garde { _child: child })
    }
}
