//! `ruche __garde <cgroup> <secondes>` : arrête une session de débogage à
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

/// Point d'entrée.
pub fn garde_main(args: &[String]) -> ExitCode {
    let [dir, secs] = args else {
        eprintln!("usage : ruche __garde <dossier cgroup> <secondes>");
        return ExitCode::from(2);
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
    pub(crate) fn arm(helper: &Path, cgroup: &Path, ttl: Duration) -> Result<Self, RuntimeError> {
        let child = tokio::process::Command::new(helper)
            .arg("__garde")
            .arg(cgroup)
            .arg(ttl.as_secs().max(1).to_string())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| RuntimeError::io(helper, e))?;
        Ok(Garde { _child: child })
    }
}
