//! Journal de la dernière instance retirée de chaque service : sans lui, la
//! raison d'un arrêt disparaîtrait avec l'instance.

use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, chown};
use std::path::{Path, PathBuf};

use ruche_reconcile::instance_prefix;
use ruche_runtime::journal::{LOG_KEEP, trim};

/// Dossier des journaux gardés, un par service.
#[derive(Debug, Clone)]
pub struct Archive(PathBuf);

impl Archive {
    /// Dans `dir`, créé au premier besoin et réservé à root.
    pub fn new(dir: PathBuf) -> Self {
        Archive(dir)
    }

    fn entries(&self) -> Vec<(String, PathBuf)> {
        let dir = std::fs::read_dir(&self.0).into_iter().flatten().flatten();
        dir.filter_map(|e| {
            let id = e.file_name().to_str()?.strip_suffix(".log")?.to_owned();
            Some((id, e.path()))
        })
        .collect()
    }

    /// Garde le journal `log` de l'instance `id`, à la place du précédent.
    pub fn keep(&self, id: &str, log: &Path) -> std::io::Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.0)?;
        let to = self.0.join(format!("{id}.log"));
        match std::fs::rename(log, &to) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            r => r?,
        }
        // Il appartenait à l'utilisateur du conteneur.
        chown(&to, Some(0), Some(0))?;
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
        for (other, path) in self.entries() {
            if other != id && instance_prefix(&other) == instance_prefix(id) {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    /// Borne les journaux gardés par une version antérieure.
    pub fn trim(&self) {
        for (_, path) in self.entries() {
            if let Err(e) = trim(&path, LOG_KEEP) {
                ruche_journal::warn!("{} : {e}", path.display());
            }
        }
    }

    /// Instance et journal gardés pour un service (préfixe de ses instances).
    pub fn get(&self, prefix: &str) -> Option<(String, PathBuf)> {
        let mut all = self.entries().into_iter();
        all.find(|(id, _)| instance_prefix(id) == Some(prefix))
    }

    /// Efface les journaux des services qui n'existent plus.
    pub fn prune(&self, exists: impl Fn(&str) -> bool) {
        for (id, path) in self.entries() {
            if !instance_prefix(&id).is_some_and(&exists)
                && let Err(e) = std::fs::remove_file(&path)
            {
                ruche_journal::warn!("{} : {e}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_one_log_per_service_until_it_is_deleted() {
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let a = Archive::new(d.path().join("journaux"));
        let keep = |id: &str| {
            let log = d.path().join("output.log");
            std::fs::write(&log, id).unwrap();
            a.keep(id, &log).unwrap();
            assert!(!log.exists());
        };
        let (web0, web1) = ("web-01234567-89abcdef-0", "web-01234567-89abcdef-1");
        keep(web0);
        keep(web1);
        keep("api-01234567-89abcdef-0");
        let (id, path) = a.get("web-01234567").unwrap();
        assert_eq!(id, web1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), web1);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        a.keep(web1, &d.path().join("absent")).unwrap();
        a.prune(|p| p == "api-01234567");
        assert!(a.get("web-01234567").is_none());
        assert!(a.get("api-01234567").is_some());
    }
}
