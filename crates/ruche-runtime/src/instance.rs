//! Côté démon : lancer, observer, redimensionner et arrêter des instances.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::RuntimeError;
use crate::cgroup::Cgroup;
use crate::container::{EXIT_FILE, PID_FILE, SPEC_FILE};
use crate::spec::ContainerSpec;

/// État observé d'une instance. Jamais déduit : lu dans le cgroup et dans
/// le fichier de sortie écrit par l'init du conteneur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStatus {
    /// Des processus tournent ; pid hôte de l'init.
    Running(u32),
    /// Plus aucun processus ; code de sortie s'il a pu être écrit
    /// (absent si l'init a été tué brutalement).
    Exited(Option<i32>),
    /// Impossible de savoir (cgroup illisible ou absent sans trace).
    Unknown,
}

/// Runtime de conteneurs.
#[derive(Debug, Clone)]
pub struct Runtime {
    state_root: PathBuf,
    cgroup_root: PathBuf,
    helper: PathBuf,
}

fn check_id(id: &str) -> Result<(), RuntimeError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(RuntimeError::InvalidId(id.to_string()))
    }
}

impl Runtime {
    /// `state_root` : dossiers d'instance ; `cgroup_root` : cgroup parent
    /// (délégué) ; `helper` : binaire `ruche` qui porte `__run`.
    pub fn new(
        state_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        helper: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        let rt = Self {
            state_root: state_root.into(),
            cgroup_root: cgroup_root.into(),
            helper: helper.into(),
        };
        // 0711 : traversable par les uid des conteneurs, pas listable.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(&rt.state_root)
            .map_err(|e| RuntimeError::io(&rt.state_root, e))?;
        Ok(rt)
    }

    /// Crée le cgroup parent et y délègue cpu, memory et pids.
    pub fn prepare_cgroups(&self) -> Result<(), RuntimeError> {
        let cg = Cgroup::new(self.cgroup_root.clone());
        cg.create()?;
        fs::write(
            self.cgroup_root.join("cgroup.subtree_control"),
            "+cpu +memory +pids",
        )
        .map_err(|e| RuntimeError::Cgroup {
            path: self.cgroup_root.clone(),
            message: format!("délégation des contrôleurs : {e}"),
        })
    }

    fn instance_dir(&self, id: &str) -> PathBuf {
        self.state_root.join(id)
    }

    fn cgroup(&self, id: &str) -> Cgroup {
        Cgroup::new(self.cgroup_root.join(id))
    }

    /// Lance le conteneur ; renvoie le pid hôte de son init. Les erreurs de
    /// préparation et d'`exec` remontent ici.
    pub async fn create(&self, spec: &ContainerSpec) -> Result<u32, RuntimeError> {
        check_id(&spec.id)?;
        let dir = self.instance_dir(&spec.id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(&dir)
            .map_err(|e| RuntimeError::io(&dir, e))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o711))
            .map_err(|e| RuntimeError::io(&dir, e))?;
        let json = serde_json::to_vec_pretty(spec).map_err(|e| RuntimeError::io(&dir, e.into()))?;
        fs::write(dir.join(SPEC_FILE), json)
            .map_err(|e| RuntimeError::io(dir.join(SPEC_FILE), e))?;
        let out = tokio::process::Command::new(&self.helper)
            .arg("__run")
            .arg(&dir)
            .arg(self.cgroup(&spec.id).dir())
            .env_clear()
            .output()
            .await
            .map_err(|e| RuntimeError::io(&self.helper, e))?;
        if !out.status.success() {
            let message = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = self.cgroup(&spec.id).remove();
            return Err(RuntimeError::Start {
                id: spec.id.clone(),
                message,
            });
        }
        read_pid(&dir).ok_or_else(|| RuntimeError::Start {
            id: spec.id.clone(),
            message: "pid absent".into(),
        })
    }

    /// État observé.
    pub fn status(&self, id: &str) -> InstanceStatus {
        let dir = self.instance_dir(id);
        let cg = self.cgroup(id);
        if !cg.dir().exists() {
            if let Some(pid) = read_pid(&dir) {
                reap_adopted_init(pid);
            }
            return match read_exit(&dir) {
                Some(code) => InstanceStatus::Exited(Some(code)),
                None => InstanceStatus::Unknown,
            };
        }
        match cg.procs() {
            Ok(procs) if procs.is_empty() => {
                if let Some(pid) = read_pid(&dir) {
                    reap_adopted_init(pid);
                }
                InstanceStatus::Exited(read_exit(&dir))
            }
            Ok(procs) => {
                let pid = read_pid(&dir)
                    .filter(|p| procs.contains(p))
                    .unwrap_or(procs[0]);
                InstanceStatus::Running(pid)
            }
            Err(_) => InstanceStatus::Unknown,
        }
    }

    /// Arrêt propre : SIGTERM à l'init (relayé à la charge), puis
    /// `cgroup.kill` après `grace`.
    pub async fn stop(&self, id: &str, grace: Duration) -> Result<(), RuntimeError> {
        check_id(id)?;
        let cg = self.cgroup(id);
        if let InstanceStatus::Running(pid) = self.status(id) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        if !wait_empty(&cg, grace).await {
            cg.kill()?;
            if !wait_empty(&cg, Duration::from_secs(10)).await {
                return Err(RuntimeError::Cgroup {
                    path: cg.dir().to_path_buf(),
                    message: "processus encore présents après cgroup.kill".into(),
                });
            }
        }
        cg.remove()
    }

    /// Change CPU et mémoire à chaud. Refuse une mémoire sous l'usage courant (R0410).
    pub fn set_resources(
        &self,
        id: &str,
        cpu: ruche_core::Cpu,
        memory: ruche_core::Memory,
    ) -> Result<(), RuntimeError> {
        check_id(id)?;
        let cg = self.cgroup(id);
        if !cg.dir().exists() {
            return Err(RuntimeError::NotFound(id.to_string()));
        }
        cg.set_memory(memory.0)?;
        cg.set_cpu(cpu.0)
    }

    /// Supprime le dossier d'une instance arrêtée.
    pub fn remove(&self, id: &str) -> Result<(), RuntimeError> {
        check_id(id)?;
        if matches!(self.status(id), InstanceStatus::Running(_)) {
            return Err(RuntimeError::Start {
                id: id.into(),
                message: "instance encore en marche".into(),
            });
        }
        let _ = self.cgroup(id).remove();
        let dir = self.instance_dir(id);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(RuntimeError::io(dir, e)),
        }
    }

    /// Chemin du journal de l'instance.
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.instance_dir(id).join(crate::container::LOG_FILE)
    }
}

async fn wait_empty(cg: &Cgroup, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match cg.procs() {
            Ok(p) if p.is_empty() => return true,
            Err(_) if !cg.dir().exists() => return true,
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Ramasse l'init d'un conteneur fini, adopté par le démon (« subreaper »).
/// Seulement si c'est bien un zombie pid 1 d'un autre espace de pid : jamais
/// un processus lancé par tokio (dont tokio attend lui-même la fin), même si
/// son pid a été réutilisé.
fn reap_adopted_init(pid: u32) {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return;
    };
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(|v| v.split_whitespace().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let zombie = field("State:").first() == Some(&"Z");
    let ours = field("PPid:").first() == Some(&std::process::id().to_string().as_str());
    let nspid = field("NSpid:");
    let container_init = nspid.len() >= 2 && nspid.last() == Some(&"1");
    if zombie && ours && container_init {
        let _ = nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(pid as i32),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
        );
    }
}

fn read_pid(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join(PID_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn read_exit(dir: &Path) -> Option<i32> {
    fs::read_to_string(dir.join(EXIT_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}
