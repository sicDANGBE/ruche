//! Côté démon : lancer, observer, redimensionner et arrêter des instances.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::RuntimeError;
use crate::cgroup::Cgroup;
use crate::container::{BOOT_FILE, EXIT_FILE, PID_FILE, SPEC_FILE};
use crate::spec::{Confidentiel, ContainerSpec, Join};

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
    pub(crate) state_root: PathBuf,
    pub(crate) cgroup_root: PathBuf,
    pub(crate) helper: PathBuf,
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

    /// Ce qu'une instance a consommé : microsecondes de processeur, et octets
    /// de mémoire sans le cache que le noyau peut reprendre. `None` : elle ne
    /// tourne pas.
    pub fn consomme(&self, id: &str) -> Option<(u64, u64)> {
        let dir = self.cgroup_root.join(id);
        let lire = |f: &str| fs::read_to_string(dir.join(f)).ok();
        let champ = |t: &str, nom: &str| -> Option<u64> {
            let l = t
                .lines()
                .find_map(|l| l.strip_prefix(nom)?.strip_prefix(' '))?;
            l.trim().parse().ok()
        };
        let cpu = champ(&lire("cpu.stat")?, "usage_usec")?;
        let memoire: u64 = lire("memory.current")?.trim().parse().ok()?;
        let cache = lire("memory.stat").and_then(|t| champ(&t, "inactive_file"));
        Some((cpu, memoire.saturating_sub(cache.unwrap_or(0))))
    }

    /// Crée le cgroup parent et y délègue cpu, memory et pids.
    pub fn prepare_cgroups(&self) -> Result<(), RuntimeError> {
        let root = &self.cgroup_root;
        Cgroup::new(root.clone()).create()?;
        let deleguer = |dir: &Path| {
            let file = dir.join("cgroup.subtree_control");
            fs::write(file, "+cpu +memory +pids").map_err(|e| RuntimeError::Cgroup {
                path: dir.to_owned(),
                message: format!("délégation des contrôleurs : {e}"),
            })
        };
        // Sur Debian 13, systemd n'active `cpu` qu'à la première session ouverte.
        let actifs = fs::read_to_string(root.join("cgroup.controllers")).unwrap_or_default();
        let manque = ["cpu", "memory", "pids"]
            .iter()
            .any(|c| !actifs.split_whitespace().any(|a| a == *c));
        if let (true, Some(parent)) = (manque, root.parent()) {
            deleguer(parent)?;
        }
        deleguer(root)
    }

    pub(crate) fn instance_dir(&self, id: &str) -> PathBuf {
        self.state_root.join(id)
    }

    pub(crate) fn cgroup(&self, id: &str) -> Cgroup {
        Cgroup::new(self.cgroup_root.join(id))
    }

    /// Lance le conteneur ; renvoie le pid hôte de son init. Les erreurs de
    /// préparation et d'`exec` remontent ici. `secret` passe par l'entrée
    /// standard de l'assistant, jamais par le disque ni la ligne de commande.
    pub async fn create(
        &self,
        spec: &ContainerSpec,
        secret: Confidentiel,
    ) -> Result<u32, RuntimeError> {
        // 0711 : traversable par les uid du conteneur, pas listable.
        let dir = self.write_spec(spec, 0o711)?;
        let mut child = self.helper(&spec.id, Stdio::piped())?;
        let stdin = child.stdin.take().expect("entrée pipée");
        self.launch(&dir, spec, secret, child, stdin).await
    }

    /// Comme [`Runtime::create`], mais l'entrée standard de l'assistant est un
    /// canal (socket) gardé par l'appelant : il y recevra le terminal.
    pub(crate) async fn create_session(
        &self,
        spec: &ContainerSpec,
        secret: Confidentiel,
        channel: &mut tokio::net::UnixStream,
        peer: std::os::unix::net::UnixStream,
    ) -> Result<u32, RuntimeError> {
        let dir = self.write_spec(spec, 0o700)?;
        let child = self.helper(&spec.id, Stdio::from(std::os::fd::OwnedFd::from(peer)))?;
        self.launch(&dir, spec, secret, child, channel).await
    }

    /// Crée le dossier d'une instance et y note le démarrage en cours de la
    /// machine : après une coupure de courant, `status` sait ainsi que plus
    /// rien n'en reste.
    pub fn prepare_instance(&self, id: &str) -> Result<PathBuf, RuntimeError> {
        check_id(id)?;
        let dir = self.instance_dir(id);
        // 0711 : traversable par les uid du conteneur, pas listable.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o711)
            .create(&dir)
            .map_err(|e| RuntimeError::io(&dir, e))?;
        let boot = boot_id().map_err(|e| RuntimeError::io(BOOT_ID, e))?;
        write_private(&dir.join(BOOT_FILE), boot.as_bytes())
            .map_err(|e| RuntimeError::io(dir.join(BOOT_FILE), e))?;
        Ok(dir)
    }

    fn write_spec(&self, spec: &ContainerSpec, mode: u32) -> Result<PathBuf, RuntimeError> {
        let dir = self.prepare_instance(&spec.id)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))
            .map_err(|e| RuntimeError::io(&dir, e))?;
        let json = serde_json::to_vec_pretty(spec).map_err(|e| RuntimeError::io(&dir, e.into()))?;
        write_private(&dir.join(SPEC_FILE), &json)
            .map_err(|e| RuntimeError::io(dir.join(SPEC_FILE), e))?;
        Ok(dir)
    }

    fn helper(&self, id: &str, stdin: Stdio) -> Result<tokio::process::Child, RuntimeError> {
        tokio::process::Command::new(&self.helper)
            .arg("__run")
            .arg(self.instance_dir(id))
            .arg(self.cgroup(id).dir())
            .env_clear()
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RuntimeError::io(&self.helper, e))
    }

    async fn launch(
        &self,
        dir: &Path,
        spec: &ContainerSpec,
        secret: Confidentiel,
        child: tokio::process::Child,
        mut stdin: impl tokio::io::AsyncWrite + Unpin,
    ) -> Result<u32, RuntimeError> {
        let trame = secret.trame().map_err(|e| RuntimeError::io(dir, e))?;
        drop(secret);
        // Un assistant mort avant d'avoir tout lu dit pourquoi sur sa
        // sortie d'erreur : c'est ce message qui compte.
        let _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, &trame).await;
        drop((trame, stdin));
        let out = child
            .wait_with_output()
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
        read_pid(dir).ok_or_else(|| RuntimeError::Start {
            id: spec.id.clone(),
            message: "pid absent".into(),
        })
    }

    /// Retire l'environnement (secrets résolus) des `spec.json` écrits par le
    /// jalon 1 et les rend privés. Rien ne relit ces fichiers une fois le
    /// conteneur lancé. Renvoie le nombre de fichiers corrigés.
    pub fn purger_specs(&self) -> usize {
        let Ok(dirs) = fs::read_dir(&self.state_root) else {
            return 0;
        };
        dirs.flatten()
            .map(|d| d.path().join(SPEC_FILE))
            .filter(|f| match purge_spec(f) {
                Ok(changed) => changed,
                Err(e) => {
                    ruche_journal::error!("{} : purge impossible : {e}", f.display());
                    false
                }
            })
            .count()
    }

    /// Instance en marche qui a monté ce volume.
    pub fn utilise(&self, volume: &Path) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct Montes {
            volumes: Vec<crate::spec::VolumeMount>,
        }
        let monte = |id: &String| {
            let spec = fs::read(self.instance_dir(id).join(SPEC_FILE)).ok();
            let spec = spec.and_then(|t| serde_json::from_slice::<Montes>(&t).ok());
            spec.is_some_and(|s| s.volumes.iter().any(|v| v.host == volume))
        };
        let ids = fs::read_dir(&self.state_root)
            .into_iter()
            .flatten()
            .flatten();
        let mut ids = ids.filter_map(|d| d.file_name().into_string().ok());
        ids.find(|id| monte(id) && !matches!(self.status(id), InstanceStatus::Exited(_)))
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
                None if of_earlier_boot(&dir) || init_gone(&dir, id) => {
                    InstanceStatus::Exited(None)
                }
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

    /// Vrai si Ruche a été coupé pendant qu'il créait l'instance : son dossier
    /// existe, mais rien n'y a démarré et plus aucun assistant ne s'en charge.
    /// À ne pas demander pendant une création en cours, qui y ressemble.
    pub fn never_launched(&self, id: &str) -> bool {
        let dir = self.instance_dir(id);
        let ne = |p: PathBuf| matches!(p.try_exists(), Ok(false));
        of_this_boot(&dir)
            && read_pid(&dir).is_none()
            && !helper_alive(&dir)
            // Après l'assistant : il a pu créer le cgroup juste avant de finir.
            && ne(self.cgroup(id).dir().to_path_buf())
            && ne(dir.join(PID_FILE))
    }

    /// Vrai si rien ne tourne sous cet identifiant : son cgroup n'existe pas.
    pub fn absent(&self, id: &str) -> bool {
        !self.cgroup(id).dir().exists()
    }

    /// Vrai si l'instance est préparée mais n'a jamais été lancée.
    pub fn never_ran(&self, id: &str) -> bool {
        let dir = self.instance_dir(id);
        self.absent(id) && dir.exists() && !dir.join(SPEC_FILE).exists()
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

    /// De quoi rejoindre une instance en marche.
    pub fn join(&self, id: &str) -> Option<Join> {
        let InstanceStatus::Running(pid) = self.status(id) else {
            return None;
        };
        Some(Join {
            pid,
            cgroup: self.cgroup(id).dir().to_path_buf(),
            watch: false,
        })
    }

    /// Envoie un signal à tous les processus d'une instance.
    pub fn signal(&self, id: &str, signal: rustix::process::Signal) {
        for pid in self.pids(id) {
            let pid = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw);
            if let Some(pid) = pid {
                let _ = rustix::process::kill_process(pid, signal);
            }
        }
    }

    /// Code écrit par l'init à la fin de son programme.
    pub(crate) fn exit_code(&self, id: &str) -> Option<i32> {
        read_exit(&self.instance_dir(id))
    }

    /// Pids hôte des processus d'une instance, et rien d'autre.
    pub fn pids(&self, id: &str) -> Vec<u32> {
        self.cgroup(id).procs().unwrap_or_default()
    }

    /// Programme de l'instance (l'enfant direct de son init), pid hôte.
    fn payload(&self, id: &str) -> Option<u32> {
        let InstanceStatus::Running(init) = self.status(id) else {
            return None;
        };
        // Le plus petit pid du conteneur : les autres enfants de l'init sont
        // des orphelins adoptés.
        let child = |pid: u32| {
            let s = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let last = |k: &str| -> Option<u32> {
                let l = s.lines().find_map(|l| l.strip_prefix(k))?;
                l.split_whitespace().last()?.parse().ok()
            };
            (last("PPid:")? == init).then_some((last("NSpid:")?, pid))
        };
        let children = self.pids(id).into_iter().filter_map(child);
        children.min().map(|(_, pid)| pid)
    }

    /// Envoie `SIGQUIT` au programme de l'instance si `accept`, qui reçoit
    /// son `/proc/<pid>/status`, le permet. `None` : plus de programme.
    pub fn quit(&self, id: &str, accept: impl Fn(&str) -> bool) -> Option<bool> {
        let raw = i32::try_from(self.payload(id)?).ok()?;
        let pid = rustix::process::Pid::from_raw(raw)?;
        // Tenu avant les contrôles : un pid réutilisé ne reçoit rien.
        let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()?;
        if self.payload(id) != Some(raw as u32) {
            return None;
        }
        if !accept(&fs::read_to_string(format!("/proc/{raw}/status")).ok()?) {
            return Some(false);
        }
        rustix::process::pidfd_send_signal(&fd, rustix::process::Signal::QUIT).ok()?;
        Some(true)
    }

    /// Spécification écrite au lancement d'une instance.
    pub fn spec(&self, id: &str) -> Option<ContainerSpec> {
        check_id(id).ok()?;
        let raw = fs::read(self.instance_dir(id).join(SPEC_FILE)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Borne le journal de chaque instance. Renvoie les échecs.
    pub fn trim_logs(&self) -> Vec<String> {
        let dirs = fs::read_dir(&self.state_root).into_iter().flatten();
        dirs.flatten()
            .filter_map(|d| {
                let log = d.path().join(crate::container::LOG_FILE);
                match crate::journal::trim(&log, crate::journal::LOG_KEEP) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        Some(format!("{} : {e}", log.display()))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// Chemin du journal de l'instance.
    pub fn log_path(&self, id: &str) -> PathBuf {
        self.instance_dir(id).join(crate::container::LOG_FILE)
    }
}

/// Écrit un fichier lisible par son seul propriétaire dès sa création, puis
/// le met en place d'un coup.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

fn purge_spec(path: &Path) -> std::io::Result<bool> {
    let raw = match fs::read(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let Ok(serde_json::Value::Object(mut spec)) = serde_json::from_slice(&raw) else {
        fs::remove_file(path)?;
        return Ok(true);
    };
    let private = fs::metadata(path)?.permissions().mode() & 0o077 == 0;
    if spec.remove("env").is_none() && private {
        return Ok(false);
    }
    write_private(path, &serde_json::to_vec_pretty(&spec)?)?;
    Ok(true)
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
/// Seulement si c'est bien un zombie d'un autre espace de pid : jamais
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
    // Une session de traçage n'est pas pid 1 : elle a rejoint un autre espace.
    let container_init = nspid.len() >= 2;
    if zombie && ours && container_init {
        let _ = nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(pid as i32),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG),
        );
    }
}

/// Identifiant du démarrage en cours, tiré par le noyau.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

fn boot_id() -> std::io::Result<String> {
    Ok(fs::read_to_string(BOOT_ID)?.trim().to_owned())
}

/// Vrai si la machine a redémarré depuis la création de l'instance. Dans le
/// doute (fichier absent ou vide), faux.
fn of_earlier_boot(dir: &Path) -> bool {
    let created = fs::read_to_string(dir.join(BOOT_FILE)).unwrap_or_default();
    let created = created.trim();
    !created.is_empty() && boot_id().is_ok_and(|now| now != created)
}

/// Vrai si le dossier a été préparé depuis le démarrage de la machine.
fn of_this_boot(dir: &Path) -> bool {
    fs::read_to_string(dir.join(BOOT_FILE))
        .is_ok_and(|created| boot_id().is_ok_and(|now| now == created.trim()))
}

/// Vrai si un assistant (`ruche __run <dossier>`) prépare encore cette
/// instance, ou si l'on ne peut pas le savoir.
fn helper_alive(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(procs) = fs::read_dir("/proc") else {
        return true;
    };
    procs.flatten().any(|p| {
        let line = fs::read(p.path().join("cmdline")).unwrap_or_default();
        let mut args = line.split(|b| *b == 0).skip(1);
        args.next() == Some(b"__run") && args.next() == Some(dir.as_os_str().as_bytes())
    })
}

/// Vrai si l'init de l'instance n'existe plus : le noyau tue alors tout ce qui
/// restait dans son espace de pid. Sans pid noté, on ne sait pas.
fn init_gone(dir: &Path, id: &str) -> bool {
    let Some(pid) = read_pid(dir) else {
        return false;
    };
    match fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        // Un autre programme a pu reprendre ce pid.
        Ok(groups) => !groups.lines().any(|l| l.ends_with(&format!("/{id}"))),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Debian 13 au démarrage : `cpu` n'est pas encore actif à la racine.
    #[test]
    fn a_missing_controller_is_enabled_in_the_parent_first() {
        let d = tempfile::tempdir().unwrap();
        let racine = d.path().join("cgroup");
        let ruche = racine.join("ruche");
        fs::create_dir_all(&ruche).unwrap();
        let rt = Runtime::new(d.path().join("etat"), &ruche, "/bin/true").unwrap();
        let parent = racine.join("cgroup.subtree_control");

        fs::write(ruche.join("cgroup.controllers"), "cpu memory pids").unwrap();
        rt.prepare_cgroups().unwrap();
        assert!(
            !parent.exists(),
            "rien à activer : le parent reste tel quel"
        );

        fs::write(ruche.join("cgroup.controllers"), "memory pids").unwrap();
        rt.prepare_cgroups().unwrap();
        assert_eq!(fs::read_to_string(parent).unwrap(), "+cpu +memory +pids");
    }
}
