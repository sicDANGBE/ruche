//! Description complète d'un conteneur, écrite par le démon dans le
//! dossier de l'instance et lue par l'assistant `__run`.
//!
//! Format propre à Ruche (JSON), plus petit que la spec OCI : il ne porte
//! que ce que notre runtime sait appliquer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ruche_core::{Cpu, Memory};
use ruche_image::ImageConfig;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::RuntimeError;

/// Capacités gardées (ensembles bornant, permis, effectif) pour le root du conteneur.
pub const ALLOWED_CAPS: [&str; 7] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "SETUID",
    "SETGID",
    "NET_BIND_SERVICE",
    "KILL",
];

/// Fichiers masqués (montage de `/dev/null` par-dessus).
pub const MASKED_FILES: &[&str] = &[
    "/proc/kcore",
    "/proc/keys",
    "/proc/timer_list",
    "/proc/sched_debug",
    "/proc/latency_stats",
    "/proc/sysrq-trigger",
];
/// Dossiers masqués (tmpfs vide en lecture seule).
pub const MASKED_DIRS: &[&str] = &["/proc/acpi", "/proc/scsi", "/sys/firmware"];
/// Chemins remontés en lecture seule.
pub const READONLY_PATHS: &[&str] = &["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys"];

/// Dossier des secrets montés en fichiers (tmpfs en lecture seule).
pub const SECRETS_DIR: &str = "/run/secrets";

const FIRST_UID: u32 = 100_000;
const RANGE_LEN: u32 = 65_536;
const TMPFS_SIZE: u64 = 64 * 1024 * 1024;
const PIDS_MAX: u64 = 4096;
const NOFILE: u64 = 65_536;

/// Plage d'identifiants hôte attribuée à un namespace : uid 0 du conteneur
/// = `start` sur l'hôte, 65 536 identifiants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UidRange {
    /// Premier uid hôte.
    pub start: u32,
    /// Nombre d'identifiants.
    pub len: u32,
}

impl UidRange {
    /// Plage numéro `slot` : 100 000 + slot × 65 536.
    pub fn for_slot(slot: u32) -> Self {
        Self {
            start: FIRST_UID + slot * RANGE_LEN,
            len: RANGE_LEN,
        }
    }
}

/// Volume monté dans le conteneur.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    /// Dossier sur l'hôte.
    pub host: PathBuf,
    /// Chemin absolu dans le conteneur.
    pub target: String,
}

/// Montage lié (fichier ou dossier).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindMount {
    /// Source sur l'hôte.
    pub source: PathBuf,
    /// Chemin absolu dans le conteneur.
    pub target: String,
    /// Lecture seule.
    pub readonly: bool,
    /// Rien ne s'y exécute.
    #[serde(default)]
    pub noexec: bool,
}

/// tmpfs borné.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tmpfs {
    /// Chemin absolu dans le conteneur.
    pub target: String,
    /// Taille maximale en octets (comptée dans la mémoire du cgroup).
    pub size: u64,
}

/// Ce que le démon sait d'un conteneur à lancer.
#[derive(Debug, Clone)]
pub struct ContainerConfig<'a> {
    /// Identifiant d'instance (`[a-z0-9-]`).
    pub id: String,
    /// Nom d'hôte vu par le conteneur.
    pub hostname: String,
    /// Configuration de l'image.
    pub image: &'a ImageConfig,
    /// Environnement du service (secrets déjà résolus), prioritaire sur l'image.
    pub env: Vec<(String, String)>,
    /// Secrets à monter en fichiers : (chemin sous [`SECRETS_DIR`], valeur).
    pub files: Vec<(String, String)>,
    /// CPU.
    pub cpu: Cpu,
    /// Mémoire.
    pub memory: Memory,
    /// Volumes.
    pub volumes: Vec<VolumeMount>,
}

/// Ce qui ne doit jamais toucher le disque : passé à l'assistant par son
/// entrée standard, effacé de la mémoire à la destruction.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Confidentiel {
    /// Environnement `CLE=valeur`, secrets résolus compris.
    pub env: Vec<String>,
    /// Secrets montés en fichiers.
    pub fichiers: Vec<FichierSecret>,
}

/// Un secret écrit dans [`SECRETS_DIR`], en mémoire seulement.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct FichierSecret {
    /// Chemin absolu, directement dans [`SECRETS_DIR`].
    pub chemin: String,
    /// Contenu.
    pub contenu: Vec<u8>,
}

impl std::fmt::Debug for FichierSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FichierSecret({})", self.chemin)
    }
}

impl std::fmt::Debug for Confidentiel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Confidentiel({} variable(s), {:?})",
            self.env.len(),
            self.fichiers
        )
    }
}

impl Confidentiel {
    /// Trame pour l'assistant : longueur (4 octets, gros-boutiste) puis JSON.
    pub(crate) fn trame(&self) -> std::io::Result<Zeroizing<Vec<u8>>> {
        let json = Zeroizing::new(serde_json::to_vec(self)?);
        let len = u32::try_from(json.len()).map_err(std::io::Error::other)?;
        let mut out = Zeroizing::new(Vec::with_capacity(4 + json.len()));
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&json);
        Ok(out)
    }

    /// Lit une trame ; une trame tronquée est une erreur.
    pub(crate) fn lire(mut r: impl std::io::Read) -> std::io::Result<Self> {
        let mut len = [0u8; 4];
        r.read_exact(&mut len)?;
        let mut json = Zeroizing::new(vec![0u8; u32::from_be_bytes(len) as usize]);
        r.read_exact(&mut json)?;
        Ok(serde_json::from_slice(&json)?)
    }
}

/// Spécification exécutable d'un conteneur. Écrite sur le disque : aucune
/// valeur d'environnement ici, elles sont dans [`Confidentiel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSpec {
    /// Identifiant d'instance.
    pub id: String,
    /// Racine (déjà montée par le démon).
    pub rootfs: PathBuf,
    /// Racine en lecture seule.
    pub readonly_rootfs: bool,
    /// Programme et arguments.
    pub args: Vec<String>,
    /// Dossier de travail.
    pub cwd: String,
    /// uid dans le conteneur.
    pub uid: u32,
    /// gid dans le conteneur.
    pub gid: u32,
    /// Groupes supplémentaires.
    pub groups: Vec<u32>,
    /// Nom d'hôte.
    pub hostname: String,
    /// Plage d'identifiants hôte.
    pub uid_range: UidRange,
    /// `PR_SET_NO_NEW_PRIVS`.
    pub no_new_privs: bool,
    /// Capacités gardées (noms sans `CAP_`).
    pub capabilities: Vec<String>,
    /// Namespace réseau à rejoindre (fichier lié) ; absent : namespace isolé vide.
    pub netns: Option<PathBuf>,
    /// Montages liés (volumes, fichiers DNS).
    pub mounts: Vec<BindMount>,
    /// tmpfs.
    pub tmpfs: Vec<Tmpfs>,
    /// Chemins où l'écriture est permise par Landlock.
    pub writable_paths: Vec<String>,
    /// `memory.max` en octets.
    pub memory_max: u64,
    /// CPU en millièmes de cœur.
    pub cpu_millis: u32,
    /// `pids.max`.
    pub pids_max: u64,
    /// `RLIMIT_NOFILE`.
    pub nofile: u64,
    /// Session de débogage : terminal remis au démon.
    #[serde(default)]
    pub tty: bool,
    /// Session de traçage : conteneur dont elle rejoint les espaces
    /// d'utilisateurs et de processus. Absent : espaces neufs.
    #[serde(default)]
    pub join: Option<Join>,
}

/// Conteneur à rejoindre.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Join {
    /// Pid hôte de son init.
    pub pid: u32,
    /// Son cgroup : preuve que ce pid est encore le sien.
    pub cgroup: PathBuf,
    /// Suspendre chaque programme lancé jusqu'à l'accord du démon.
    #[serde(default)]
    pub watch: bool,
}

impl ContainerSpec {
    /// uid du processus vu depuis l'hôte.
    pub fn host_uid(&self) -> u32 {
        self.uid_range.start + self.uid
    }
}

/// Construit la spécification durcie d'un conteneur, et à part ce qui est confidentiel.
pub fn build_spec(
    cfg: &ContainerConfig<'_>,
    rootfs: &Path,
    uid_range: UidRange,
    netns: Option<&Path>,
) -> Result<(ContainerSpec, Confidentiel), RuntimeError> {
    let args: Vec<String> = cfg
        .image
        .entrypoint
        .iter()
        .chain(&cfg.image.cmd)
        .cloned()
        .collect();
    if args.is_empty() {
        return Err(RuntimeError::EmptyCommand(cfg.id.clone()));
    }
    let (uid, gid, groups, home) =
        resolve_user(rootfs, cfg.image.user.as_deref().unwrap_or("0"), uid_range)?;

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for e in &cfg.image.env {
        let (k, v) = e.split_once('=').unwrap_or((e, ""));
        if env.insert(k.to_string(), v.to_string()).is_none() {
            order.push(k.to_string());
        }
    }
    for (k, v) in &cfg.env {
        if env.insert(k.clone(), v.clone()).is_none() {
            order.push(k.clone());
        }
    }
    if !env.contains_key("HOME") {
        env.insert(
            "HOME".into(),
            home.unwrap_or_else(|| if uid == 0 { "/root".into() } else { "/".into() }),
        );
        order.push("HOME".into());
    }
    let env = order.iter().map(|k| format!("{k}={}", env[k])).collect();

    let tmpfs = vec![
        Tmpfs {
            target: "/tmp".into(),
            size: TMPFS_SIZE,
        },
        Tmpfs {
            target: "/run".into(),
            size: TMPFS_SIZE,
        },
    ];
    let mounts: Vec<BindMount> = cfg
        .volumes
        .iter()
        .map(|v| BindMount {
            source: v.host.clone(),
            target: v.target.clone(),
            readonly: false,
            noexec: false,
        })
        .collect();
    let mut writable_paths: Vec<String> =
        vec!["/tmp".into(), "/run".into(), "/dev".into(), "/proc".into()];
    writable_paths.extend(cfg.volumes.iter().map(|v| v.target.clone()));

    let spec = ContainerSpec {
        id: cfg.id.clone(),
        rootfs: rootfs.to_path_buf(),
        readonly_rootfs: true,
        args,
        cwd: cfg.image.working_dir.clone().unwrap_or_else(|| "/".into()),
        uid,
        gid,
        groups,
        hostname: cfg.hostname.clone(),
        uid_range,
        no_new_privs: true,
        capabilities: ALLOWED_CAPS.iter().map(|c| c.to_string()).collect(),
        netns: netns.map(Path::to_path_buf),
        mounts,
        tmpfs,
        writable_paths,
        memory_max: cfg.memory.0,
        cpu_millis: cfg.cpu.0,
        pids_max: PIDS_MAX,
        nofile: NOFILE,
        tty: false,
        join: None,
    };
    let fichiers = cfg
        .files
        .iter()
        .map(|(chemin, v)| FichierSecret {
            chemin: chemin.clone(),
            contenu: v.clone().into_bytes(),
        })
        .collect();
    Ok((spec, Confidentiel { env, fichiers }))
}

/// Ajoute un tmpfs borné inscriptible (dossier de travail éphémère d'une image).
pub fn add_tmpfs(spec: &mut ContainerSpec, target: &str) {
    spec.tmpfs.push(Tmpfs {
        target: target.to_string(),
        size: TMPFS_SIZE,
    });
    spec.writable_paths.push(target.to_string());
}

/// Résout `user[:group]` (noms ou nombres) avec `/etc/passwd` et `/etc/group` de l'image.
fn resolve_user(
    rootfs: &Path,
    spec: &str,
    range: UidRange,
) -> Result<(u32, u32, Vec<u32>, Option<String>), RuntimeError> {
    let passwd = std::fs::read_to_string(rootfs.join("etc/passwd")).unwrap_or_default();
    let group = std::fs::read_to_string(rootfs.join("etc/group")).unwrap_or_default();
    let unknown =
        |what: &str| RuntimeError::UnknownUser(format!("{what} (utilisateur « {spec} »)"));
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let entry = |file: &str, name: &str| -> Option<Vec<String>> {
        file.lines()
            .map(|l| l.split(':').map(str::to_string).collect::<Vec<_>>())
            .find(|f| f.len() >= 4 && f[0] == name)
    };
    // Dossier personnel (6e champ), s'il est absolu.
    let home_of = |f: &[String]| f.get(5).filter(|h| h.starts_with('/')).cloned();
    let (uid, name, default_gid, home) = match u.parse::<u32>() {
        Ok(n) => {
            let line = passwd
                .lines()
                .map(|l| l.split(':').map(str::to_string).collect::<Vec<_>>())
                .find(|f| f.len() >= 4 && f[2] == u);
            (
                n,
                line.as_ref().map(|f| f[0].clone()),
                line.as_ref().and_then(|f| f[3].parse().ok()),
                line.as_deref().and_then(home_of),
            )
        }
        Err(_) => {
            let f =
                entry(&passwd, u).ok_or_else(|| unknown(&format!("{u} absent de /etc/passwd")))?;
            let uid = f[2].parse().map_err(|_| unknown("uid illisible"))?;
            (uid, Some(u.to_string()), f[3].parse().ok(), home_of(&f))
        }
    };
    let gid = match g {
        Some(g) => match g.parse::<u32>() {
            Ok(n) => n,
            Err(_) => {
                let f = entry(&group, g)
                    .ok_or_else(|| unknown(&format!("groupe {g} absent de /etc/group")))?;
                f[2].parse().map_err(|_| unknown("gid illisible"))?
            }
        },
        None => default_gid.unwrap_or(uid),
    };
    let groups = match &name {
        Some(n) => group
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .filter(|f| f.len() >= 4 && f[3].split(',').any(|m| m == n))
            .filter_map(|f| f[2].parse::<u32>().ok())
            .filter(|g| *g != gid)
            .collect(),
        None => vec![],
    };
    if uid >= range.len || gid >= range.len || groups.iter().any(|g| *g >= range.len) {
        return Err(unknown(&format!(
            "identifiant hors de la plage 0–{}",
            range.len - 1
        )));
    }
    Ok((uid, gid, groups, home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidential_frame_roundtrips_and_refuses_truncation() {
        let c = Confidentiel {
            env: vec!["A=1".into(), format!("B={}", "é\n".repeat(100_000))],
            fichiers: vec![FichierSecret {
                chemin: "/run/secrets/x".into(),
                contenu: (0..=255).collect(),
            }],
        };
        let t = c.trame().unwrap();
        assert!(Confidentiel::lire(&t[..]).unwrap() == c);
        for n in [0, 3, 4, t.len() - 1] {
            assert!(Confidentiel::lire(&t[..n]).is_err(), "{n} octets");
        }
    }
}
