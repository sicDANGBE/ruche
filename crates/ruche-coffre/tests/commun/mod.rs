//! Dossier d'essai et vrai programme `restic`, pour tous les tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ruche_coffre::{CoffreError, Depot, Dossier};

pub const MOT_DE_PASSE: &str = "un mot de passe d'essai";

/// Dossier d'essai, effacé à la fin.
pub struct Essai(pub PathBuf);

impl Essai {
    pub fn new() -> Self {
        static SUIVANT: AtomicU32 = AtomicU32::new(0);
        let n = SUIVANT.fetch_add(1, Ordering::Relaxed);
        let dossier = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("coffre-{}-{n}", std::process::id()));
        fs::create_dir_all(dossier.join("depot")).unwrap();
        Essai(dossier)
    }

    pub fn depot(&self) -> PathBuf {
        self.0.join("depot")
    }

    pub fn support(&self) -> Arc<Dossier> {
        Arc::new(Dossier::ouvrir(&self.depot()).unwrap())
    }

    pub fn creer(&self) -> Depot {
        Depot::creer(self.support(), MOT_DE_PASSE).unwrap()
    }

    pub fn ouvrir(&self) -> Result<Depot, CoffreError> {
        Depot::ouvrir(self.support(), MOT_DE_PASSE)
    }

    pub fn restic(&self, args: &[&str]) -> Output {
        Command::new("restic")
            .arg("--no-cache")
            .arg("-r")
            .arg(self.depot())
            .args(args)
            .env("RESTIC_PASSWORD", MOT_DE_PASSE)
            .output()
            .expect("le programme `restic` doit être installé (apt install restic)")
    }

    /// Lance restic, qui doit réussir, et rend sa sortie.
    pub fn restic_ok(&self, args: &[&str]) -> Vec<u8> {
        let s = self.restic(args);
        assert!(
            s.status.success(),
            "restic {args:?} : {}{}",
            String::from_utf8_lossy(&s.stdout),
            String::from_utf8_lossy(&s.stderr)
        );
        s.stdout
    }

    /// Fichiers d'un dossier du dépôt, sous-dossiers compris.
    pub fn fichiers(&self, dossier: &str) -> Vec<PathBuf> {
        fn suivre(d: &Path, liste: &mut Vec<PathBuf>) {
            for e in fs::read_dir(d).into_iter().flatten() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    suivre(&p, liste);
                } else {
                    liste.push(p);
                }
            }
        }
        let mut liste = Vec::new();
        suivre(&self.depot().join(dossier), &mut liste);
        liste
    }
}

impl Drop for Essai {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
