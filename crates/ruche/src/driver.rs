//! Pilote du réconciliateur sur le runtime réel : image, racine, réseau du
//! projet, volumes chiffrés, puis lancement du conteneur.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ruche_api::{LogFile, NoeudError, Running, SignalError, Tools};
use ruche_config::{EnvValue, ImageRef, Kind, Probe, ServiceSpec};
use ruche_core::{Cpu, Memory, Name, NamespacePath, human};
use ruche_debug::ps::{self, Proc};
use ruche_image::{ImageConfig, Keep, LABEL_TMPFS, Swept, declared};
use ruche_net::ProjectNet;
use ruche_net::link;
use ruche_proxy::egress::EGRESS_PORT;
use ruche_reconcile::{
    Added, Driver, ProbeFuture, RuntimeState, instance_prefix, service_prefix, task_prefix,
};
use ruche_runtime::spec::{
    BindMount, Confidentiel, ContainerConfig, ContainerSpec, Join, UidRange, VolumeMount,
    build_spec,
};
use ruche_runtime::{InstanceStatus, Runtime, quota, rootfs, volume};
use ruche_state::{Local, StateNode, VolumeKey};
use serde::{Deserialize, Serialize};

#[path = "pod.rs"]
mod pod;

use crate::alloc::Alloc;
use crate::groupes::{self, Groupes};
use crate::images::{Garde, NodeImages, allowed_registries};
use crate::journal::Archive;
use crate::keyring::Keyring;

/// Fichier décrivant le réseau d'une instance, dans son dossier.
const NET_FILE: &str = "net.json";
/// Fin de journal lue pour citer les dernières lignes d'une instance.
pub(crate) const LAST_WORDS: u64 = 64 << 10;
/// Volumes des copies, sous celui des volumes : `_` n'ouvre aucun namespace.
const COPIES: &str = "_copies";
/// Quand la place manque, une image servie depuis plus longtemps peut partir :
/// le temps qu'un envoi en cours l'utilise.
const IMAGES_MENAGE: Duration = Duration::from_secs(600);
/// Étiquette de dérivation de la clé des volumes d'un namespace.
pub(crate) const VOLUME_LABEL: &str = "volumes";

/// Dossiers du nœud.
#[derive(Debug, Clone)]
pub struct Paths {
    /// Magasin d'images.
    pub images: PathBuf,
    /// Dossiers d'instance.
    pub instances: PathBuf,
    /// Dossiers des conteneurs ajoutés aux instances.
    pub added: PathBuf,
    /// Namespaces réseau (montages liés).
    pub netns: PathBuf,
    /// Volumes chiffrés.
    pub volumes: PathBuf,
    /// Journal de la dernière instance retirée de chaque service.
    pub journaux: PathBuf,
}

impl Paths {
    /// Disposition sous le dossier de données.
    pub fn under(data: &Path) -> Self {
        Self {
            images: data.join("images"),
            instances: data.join("instances"),
            added: data.join("annexes"),
            netns: data.join("netns"),
            volumes: data.join("volumes"),
            journaux: data.join("journaux"),
        }
    }
}

/// Réseau d'une instance, écrit dans son dossier pour la reprise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetInfo {
    /// Namespace (projet).
    pub namespace: String,
    /// Adresse.
    pub addr: Ipv4Addr,
    /// Accord de traçage du service au lancement de cette instance.
    #[serde(default)]
    pub trace: bool,
}

/// Réseau d'une session jumelle.
#[derive(Debug, Clone)]
pub struct Twin {
    /// Projet.
    pub namespace: NamespacePath,
    /// Adresse.
    pub addr: Ipv4Addr,
    /// Passerelle du projet.
    pub gateway: Ipv4Addr,
    /// Sortie vers les dépôts de paquets.
    pub packages: bool,
}

/// Une instance en marche, vue par une session de débogage.
#[derive(Debug)]
pub struct DebugTarget {
    /// Racine montée.
    pub rootfs: PathBuf,
    /// Volumes.
    pub volumes: Vec<VolumeMount>,
    /// Namespace réseau.
    pub netns: PathBuf,
    /// Résolution de noms, à partager.
    pub etc: Vec<BindMount>,
}

/// De quoi assembler une instance.
struct Build<'a> {
    id: &'a str,
    dir: &'a Path,
    spec: &'a ServiceSpec,
    layers: ruche_image::RootfsLayers,
    range: UidRange,
    volumes: Vec<VolumeMount>,
    /// Il décide du propriétaire des volumes neufs.
    owns: bool,
    netns: &'a Path,
    addr: Ipv4Addr,
    gateway: Ipv4Addr,
    env: &'a [(String, String)],
    files: &'a [(String, String)],
}

#[derive(Debug)]
struct Inner {
    rt: Runtime,
    /// Conteneurs ajoutés : à part, pour n'être pris pour aucune instance.
    annexes: Runtime,
    /// Instances à plusieurs conteneurs.
    pods: Mutex<BTreeMap<String, pod::Pod>>,
    helper: PathBuf,
    images: NodeImages,
    archive: Archive,
    paths: Paths,
    state: Arc<StateNode>,
    local: Arc<Local>,
    keyring: Arc<Keyring>,
    alloc: tokio::sync::Mutex<Alloc>,
    nets: Mutex<BTreeMap<String, NetInfo>>,
    /// Instances arrêtées par nous (cgroup retiré : `Exited` sûr).
    stopped: Mutex<BTreeSet<String>>,
    /// Sessions de débogage en réseau jumeau.
    twins: Mutex<BTreeMap<String, Twin>>,
    /// Fins d'instance déjà journalisées.
    reported: Mutex<BTreeSet<String>>,
    /// Dernier échec journalisé de la sonde `exec` de chaque instance.
    probes: Mutex<BTreeMap<String, String>>,
    /// Le disque sait plafonner les volumes.
    quotas: bool,
    /// Images en train d'arriver.
    arrivees: Mutex<BTreeMap<(NamespacePath, String), Arrivee>>,
    /// Un volume ne se crée pas pendant qu'un autre s'efface.
    volumes: tokio::sync::Mutex<()>,
    /// Processeur et débit des équipes.
    groupes: Mutex<Groupes>,
}

/// Téléchargement en cours, qui se poursuit seul.
type Arrivee = tokio::task::JoinHandle<Result<(), String>>;

/// Attente d'une image à chaque passage : assez pour une image déjà là.
const IMAGE_PRETE: Duration = Duration::from_millis(200);

/// Pilote partagé (clonable : réconciliateur, DNS, proxy).
#[derive(Debug, Clone)]
pub struct RuntimeDriver(Arc<Inner>, Depart);

/// Quand le programme d'une instance démarre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depart {
    Aussitot,
    /// Une fois que le DNS de son projet lui répond. Jamais pour un service :
    /// la boucle qui ouvre ce DNS attend la création des services.
    DnsPret,
}

/// Attente au plus du DNS d'un projet ; ensuite la tâche démarre quand même.
const DNS_PRET: Duration = Duration::from_secs(60);

fn err(code: &str, e: impl std::fmt::Display) -> String {
    format!("error[{code}]: {e}")
}

fn runtime_err(e: ruche_runtime::RuntimeError) -> String {
    err(e.code(), e)
}

/// Préfixe des espaces réseau où Ruche écoute pour un projet. `!` n'est permis
/// dans aucun nom de service, donc dans aucune instance.
const PASSAGES: &str = "!passages-";
/// Première adresse de cet espace réseau, qui ne mène à aucun service.
const PORTEUR: &str = "";

fn net_err(e: ruche_net::NetError) -> String {
    err(e.code(), e)
}

/// Volume sans plafond alors qu'il devrait en avoir un, ou presque plein.
fn size_warning(name: &str, size: u64, usage: Option<quota::Usage>) -> Option<String> {
    let max = human(size);
    match usage {
        Some(u) if u.limit.is_some_and(|l| l > size) => Some(format!(
            "volume `{name}` : {} occupés pour une taille de {max}, il ne peut plus grossir ; augmentez `size`, ou libérez de la place",
            human(u.used)
        )),
        Some(u) if u.limit.is_some_and(|l| u.used / 9 >= l / 10) => Some(format!(
            "volume `{name}` presque plein : {} sur {max}",
            human(u.used)
        )),
        Some(u) if u.limit.is_some() => None,
        Some(u) if u.used > size => Some(format!(
            "volume `{name}` : {} occupés pour une taille de {max}, laissé sans plafond ; augmentez `size`, ou libérez de la place puis `ruche restart`",
            human(u.used)
        )),
        _ => Some(format!(
            "volume `{name}` : taille de {max} imposée au prochain `ruche restart`"
        )),
    }
}

/// Volume sans plafond de fichiers parce qu'il en a déjà trop, ou presque au bout.
fn files_warning(name: &str, size: u64, usage: Option<quota::Usage>) -> Option<String> {
    let u = usage?;
    let max = quota::file_cap(size);
    match u.file_limit {
        Some(l) if u.files >= l - l / 10 => Some(format!(
            "volume `{name}` : {} fichiers sur {l} permis ; augmentez `size`, qui en permet un par 16 Kio",
            u.files
        )),
        None if u.files > max => Some(format!(
            "volume `{name}` : {} fichiers pour {max} permis par sa taille, leur nombre est laissé sans plafond ; augmentez `size`, ou supprimez-en puis `ruche restart`",
            u.files
        )),
        _ => None,
    }
}

/// Dossiers en mémoire : ceux du service, puis ceux que l'image déclare
/// (`io.ruche.tmpfs`) là où le service ne monte rien.
fn all_tmpfs(spec: &ServiceSpec, image: &ImageConfig) -> Vec<String> {
    let mut out = spec.tmpfs.clone();
    for p in declared(image, LABEL_TMPFS) {
        let path = Path::new(&p);
        let volumes = spec.volumes.values().map(|v| v.path.as_str());
        let taken = volumes
            .chain(out.iter().map(String::as_str))
            .chain(["/tmp", "/run", "/proc", "/sys", "/dev"])
            .any(|m| path.starts_with(m) || Path::new(m).starts_with(path));
        let clean = path
            .components()
            .skip(1)
            .all(|c| matches!(c, Component::Normal(_)));
        if clean && !taken {
            out.push(p);
        }
    }
    out
}

/// Réglages de l'image, avec la commande de démarrage du service. Comme sous
/// Kubernetes, `command` remplace `ENTRYPOINT` et `CMD`, `args` le seul `CMD`.
fn started(spec: &ServiceSpec, image: &ImageConfig) -> ImageConfig {
    let mut image = image.clone();
    if let Some(c) = &spec.command {
        image.entrypoint = c.clone();
        image.cmd.clear();
    }
    if let Some(a) = &spec.args {
        image.cmd = a.clone();
    }
    image
}

/// Variables qui mènent au proxy de sortie, seul chemin vers l'extérieur.
/// `voisins` : noms courts à joindre sans lui. Ce que `declared` donne déjà, en
/// majuscules ou en minuscules, n'est pas touché.
///
/// Pas de `HTTP_PROXY` : ce proxy ne prend que des tunnels.
pub(crate) fn proxy_env<'a>(
    gateway: Ipv4Addr,
    voisins: &[String],
    declared: impl Iterator<Item = &'a str>,
) -> Vec<(String, String)> {
    let declared: Vec<String> = declared.map(str::to_ascii_lowercase).collect();
    let direct = ["localhost", "127.0.0.1", ".internal"]
        .into_iter()
        .chain(voisins.iter().map(String::as_str));
    let vars = [
        ("https_proxy", format!("http://{gateway}:{EGRESS_PORT}")),
        ("no_proxy", direct.collect::<Vec<_>>().join(",")),
    ];
    vars.into_iter()
        .filter(|(k, _)| !declared.iter().any(|d| d == k))
        .flat_map(|(k, v)| [(k.to_ascii_uppercase(), v.clone()), (k.to_owned(), v)])
        .collect()
}

/// Journalise les dernières lignes d'un conteneur terminé.
fn last_words(log: &Path) {
    let out = ruche_runtime::journal::tail(log, LAST_WORDS);
    let text = String::from_utf8_lossy(&out);
    let tail: Vec<&str> = text.lines().rev().take(5).collect();
    for l in tail.iter().rev() {
        let l: String = l.chars().take(200).collect();
        ruche_journal::warn!("  | {l}");
    }
}

fn write_file(path: &Path, content: &str) -> Result<(), String> {
    std::fs::write(path, content).map_err(|e| err("R0901", format!("{} : {e}", path.display())))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| err("R0901", format!("{} : {e}", path.display())))
}

impl RuntimeDriver {
    /// Prépare le pilote : cgroup parent, magasin d'images, reprise des
    /// réseaux des instances existantes.
    pub fn new(
        paths: Paths,
        cgroup: PathBuf,
        images: NodeImages,
        state: Arc<StateNode>,
        local: Arc<Local>,
        keyring: Arc<Keyring>,
    ) -> Result<Self, String> {
        let helper = std::env::current_exe().map_err(|e| err("R0901", e))?;
        let annexes = Runtime::new(&paths.added, &cgroup, &helper).map_err(runtime_err)?;
        let rt = Runtime::new(&paths.instances, cgroup, &helper).map_err(runtime_err)?;
        rt.prepare_cgroups().map_err(runtime_err)?;
        let alloc = Alloc::load(&local)
            .map_err(|e| err("R0903", format!("attributions du nœud illisibles : {e}")))?;
        let mut nets = BTreeMap::new();
        if let Ok(dir) = std::fs::read_dir(&paths.instances) {
            for e in dir.flatten() {
                if let Some(n) = std::fs::read(e.path().join(NET_FILE))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<NetInfo>(&b).ok())
                {
                    nets.insert(e.file_name().to_string_lossy().into_owned(), n);
                }
            }
        }
        std::fs::create_dir_all(&paths.volumes).map_err(|e| err("R0901", e))?;
        let quotas = quota::enable(&paths.volumes);
        if let Err(e) = &quotas {
            ruche_journal::warn!(
                "la taille des volumes ne sera pas imposée, ce disque n'a pas de quotas : {e}"
            );
        }
        let archive = Archive::new(paths.journaux.clone());
        archive.trim();
        let inner = Arc::new(Inner {
            rt,
            annexes,
            pods: Mutex::new(BTreeMap::new()),
            helper,
            images,
            archive,
            paths,
            state,
            local,
            keyring,
            alloc: tokio::sync::Mutex::new(alloc),
            nets: Mutex::new(nets),
            stopped: Mutex::new(BTreeSet::new()),
            twins: Mutex::new(BTreeMap::new()),
            volumes: tokio::sync::Mutex::default(),
            groupes: Mutex::default(),
            reported: Mutex::new(BTreeSet::new()),
            probes: Mutex::new(BTreeMap::new()),
            quotas: quotas.is_ok(),
            arrivees: Mutex::new(BTreeMap::new()),
        });
        let pilote = Self(inner, Depart::Aussitot);
        pilote.garder_place();
        Ok(pilote)
    }

    /// Retire les secrets des spécifications écrites par une version antérieure.
    pub fn purger_specs(&self) -> usize {
        self.0.rt.purger_specs()
    }

    /// Adresse d'une instance.
    pub fn addr(&self, id: &str) -> Option<Ipv4Addr> {
        self.0
            .nets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|n| n.addr)
    }

    /// Instances en marche d'un service, avec leur accord de traçage.
    pub fn running(&self, ns: &NamespacePath, service: &Name) -> Vec<Running> {
        let prefix = service_prefix(ns, service);
        let nets = self.0.nets.lock().unwrap_or_else(|e| e.into_inner());
        nets.iter()
            .filter(|(id, _)| instance_prefix(id) == Some(prefix.as_str()))
            .filter(|(id, _)| matches!(self.0.rt.status(id), InstanceStatus::Running(_)))
            .map(|(id, n)| Running {
                id: id.clone(),
                trace: n.trace,
            })
            .collect()
    }

    /// Vrai tant qu'un conteneur de ce service tourne ou va partir. Un conteneur
    /// ajouté s'arrête après le principal, et écrit peut-être encore dans un
    /// volume.
    pub fn occupe(&self, ns: &NamespacePath, service: &Name) -> bool {
        let prefix = service_prefix(ns, service);
        let ids: Vec<String> = {
            let nets = self.0.nets.lock().unwrap_or_else(|e| e.into_inner());
            let siens = nets.keys();
            let siens = siens.filter(|id| instance_prefix(id) == Some(prefix.as_str()));
            siens.cloned().collect()
        };
        let tourne = |rt: &Runtime, id: &str| matches!(rt.status(id), InstanceStatus::Running(_));
        ids.iter().any(|id| {
            let ajoutes = self.added(id).into_iter();
            let mut ajoutes = ajoutes.map(|n| pod::added_id(id, &n));
            self.busy(id) || tourne(&self.0.rt, id) || ajoutes.any(|a| tourne(&self.0.annexes, &a))
        })
    }

    /// Journaux des instances présentes d'un service, en marche ou non.
    pub fn logs(&self, ns: &NamespacePath, service: &Name) -> Vec<LogFile> {
        let prefix = service_prefix(ns, service);
        let nets = self.0.nets.lock().unwrap_or_else(|e| e.into_inner());
        nets.keys()
            .filter(|id| instance_prefix(id) == Some(prefix.as_str()))
            .flat_map(|id| {
                let main = LogFile {
                    instance: id.clone(),
                    path: self.0.rt.log_path(id),
                };
                std::iter::once(main).chain(self.added_logs(id))
            })
            .filter(|l| l.path.exists())
            .collect()
    }

    /// Journal gardé de la dernière instance retirée d'un service.
    pub fn previous_log(&self, ns: &NamespacePath, service: &Name) -> Option<LogFile> {
        let (instance, path) = self.0.archive.get(&service_prefix(ns, service))?;
        Some(LogFile { instance, path })
    }

    /// Borne le journal de chaque instance. Renvoie les échecs.
    pub fn trim_logs(&self) -> Vec<String> {
        let mut failed = self.0.rt.trim_logs();
        failed.extend(self.0.annexes.trim_logs());
        failed
    }

    /// Efface les journaux gardés des services qui ne sont plus déclarés.
    pub fn prune_logs(&self) {
        let declared = self.declared();
        self.0.archive.prune(|p| declared.contains(p));
    }

    /// Garde aux volumes la place qui leur est promise sur ce disque, si le
    /// noyau y compte leur place et si les images y sont aussi.
    fn garder_place(&self) {
        use std::os::unix::fs::MetadataExt;
        let paths = &self.0.paths;
        let disque = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        if !self.0.quotas || disque(&paths.images) != disque(&paths.volumes) {
            return;
        }
        let (state, racine) = (self.0.state.clone(), paths.volumes.clone());
        let pilote = Arc::downgrade(&self.0);
        let mesures = Mutex::default();
        self.0.images.garder(Garde {
            place: Arc::new(move || crate::restes::place_des_images(&state, &racine, &mesures)),
            menage: Box::new(move || {
                let pilote = pilote.upgrade().map(|p| RuntimeDriver(p, Depart::Aussitot));
                Box::pin(async move {
                    let Some(p) = pilote else {
                        return false;
                    };
                    // Un autre tirage le retient : lui laisser un peu de temps.
                    for _ in 0..5 {
                        match p.clean_images(IMAGES_MENAGE).await {
                            Ok(Some(fait)) => return fait.bytes > 0,
                            Ok(None) => tokio::time::sleep(Duration::from_secs(1)).await,
                            Err(e) => {
                                ruche_journal::error!("images non nettoyées : {e}");
                                return false;
                            }
                        }
                    }
                    false
                })
            }),
        });
    }

    /// Efface les images dont plus rien ne se sert. `None` : à refaire plus
    /// tard, un tirage ou un démarrage est en cours.
    pub async fn clean_images(&self, recent: Duration) -> Result<Option<Swept>, String> {
        let services: BTreeMap<String, String> = {
            let state = self.0.state.read();
            let all = state.programmes(None);
            all.flat_map(|s| {
                let service = service_prefix(&s.namespace, &s.name);
                let added = s.containers.iter();
                let added = added
                    .map(|(n, c)| (format!("{service}/{n}"), c.image.digest.clone()))
                    .collect::<Vec<_>>();
                std::iter::once((service, s.image.digest.clone())).chain(added)
            })
            .collect()
        };
        let mountinfo = "/proc/self/mountinfo";
        let text = std::fs::read_to_string(mountinfo)
            .map_err(|e| err("R0901", format!("{mountinfo} : {e}")))?;
        let mounted = rootfs::mounted_layers(&text);
        for id in self.list().await? {
            let dir = self.0.paths.instances.join(&id);
            let seen = mounted.iter().any(|(_, at)| at.starts_with(&dir));
            // Une instance dont on ne voit pas les couches : on ne sait pas
            // tout ce qui sert.
            if !seen && !matches!(self.0.rt.status(&id), InstanceStatus::Exited(_)) {
                return Ok(None);
            }
        }
        let keep = Keep {
            services,
            layers: mounted.into_iter().map(|(hex, _)| hex).collect(),
            recent,
        };
        let store = self.0.images.store.clone();
        tokio::task::spawn_blocking(move || store.gc(&keep))
            .await
            .map_err(|e| err("R0901", e))?
            .map_err(|e| err(e.code(), e))
    }

    /// Préfixes d'instance des services et des tâches déclarés.
    fn declared(&self) -> BTreeSet<String> {
        let state = self.0.state.read();
        let all = state.programmes(None);
        all.map(|s| service_prefix(&s.namespace, &s.name)).collect()
    }

    /// Vrai tant que l'instance tourne.
    pub fn alive(&self, id: &str) -> bool {
        matches!(self.0.rt.status(id), InstanceStatus::Running(_))
    }

    /// Lance une commande dans une instance, avec les droits de l'application.
    pub fn exec(
        &self,
        id: &str,
        cmd: &[String],
    ) -> Result<(ruche_runtime::Input, ruche_runtime::Program), String> {
        self.0.rt.exec(id, cmd, true).map_err(runtime_err)
    }

    /// Lance un export dans une instance : sa sortie normale va dans `sortie`.
    pub fn exporter(
        &self,
        id: &str,
        cmd: &[String],
        sortie: std::os::fd::OwnedFd,
    ) -> Result<ruche_runtime::Export, String> {
        let e = self.0.rt.exec_flux(id, cmd, sortie);
        e.map_err(runtime_err)
    }

    /// Plage d'uid d'une instance.
    pub fn range(&self, id: &str) -> Result<UidRange, String> {
        let spec = self.0.rt.spec(id);
        spec.map(|s| s.uid_range)
            .ok_or_else(|| err("R1003", format!("instance `{id}` illisible")))
    }

    /// De quoi rejoindre une instance en marche.
    pub fn join(&self, id: &str) -> Option<Join> {
        self.0.rt.join(id)
    }

    /// Un fil au moins de l'instance est tenu par un traceur.
    pub fn traced(&self, id: &str) -> bool {
        let held = |pid: u32| {
            let tasks = std::fs::read_dir(format!("/proc/{pid}/task"));
            tasks.into_iter().flatten().flatten().any(|t| {
                let s = std::fs::read_to_string(t.path().join("status")).unwrap_or_default();
                ps::traced(&s)
            })
        };
        self.0.rt.pids(id).into_iter().any(held)
    }

    /// Relance ce qu'un traçage aurait laissé arrêté.
    pub fn resume(&self, id: &str) {
        let stopped = |pid: u32| {
            std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|s| ps::stopped(&s))
        };
        if self.0.rt.pids(id).into_iter().any(stopped) {
            self.0.rt.signal(id, rustix::process::Signal::CONT);
        }
    }

    /// Processus d'une instance.
    pub fn processes(&self, id: &str) -> Vec<Proc> {
        let Some(range) = self.0.rt.spec(id).map(|s| s.uid_range) else {
            return vec![];
        };
        let pids = self.0.rt.pids(id).into_iter();
        let mut all: Vec<Proc> = pids
            .filter_map(|p| ps::read(Path::new("/proc"), p, range.start))
            .collect();
        all.sort_by_key(|p| p.pid);
        all
    }

    /// Envoie `SIGQUIT` au programme d'une instance s'il l'intercepte.
    pub fn quit(&self, id: &str) -> Result<(), SignalError> {
        const SIGQUIT: u32 = 3;
        match self.0.rt.quit(id, |status| ps::catches(status, SIGQUIT)) {
            Some(true) => Ok(()),
            Some(false) => Err(SignalError::NotCaught),
            None => Err(SignalError::Gone),
        }
    }

    /// Ce qu'une session de débogage voit d'une instance en marche.
    pub fn debug_target(&self, id: &str) -> Result<DebugTarget, String> {
        let spec = self
            .0
            .rt
            .spec(id)
            .ok_or_else(|| err("R1003", format!("instance `{id}` illisible")))?;
        let dir = self.0.paths.instances.join(id);
        let netns = link::netns_path(&self.0.paths.netns, id);
        Ok(self.target_of(spec, &dir, netns))
    }

    /// Ce qu'une session voit d'un conteneur : sa racine et ses volumes.
    pub fn target_of(&self, spec: ContainerSpec, dir: &Path, netns: PathBuf) -> DebugTarget {
        let mounts = spec.mounts.into_iter();
        DebugTarget {
            rootfs: spec.rootfs,
            // Les volumes, et rien d'autre : jamais `/run/secrets`.
            volumes: mounts
                .filter(|m| m.source.starts_with(&self.0.paths.volumes))
                .map(|m| VolumeMount {
                    host: m.source,
                    target: m.target,
                })
                .collect(),
            netns,
            etc: ["resolv.conf", "hosts"]
                .into_iter()
                .map(|f| BindMount {
                    source: dir.join(f),
                    target: format!("/etc/{f}"),
                    readonly: true,
                    noexec: true,
                })
                .collect(),
        }
    }

    /// Tire les images d'outils. Réglages de la première, couches de toutes,
    /// la première par-dessus.
    pub async fn debug_tools(
        &self,
        ns: &NamespacePath,
        tools: &[Tools],
    ) -> Result<(ImageConfig, Vec<PathBuf>), String> {
        let mut config = None;
        let mut dirs = Vec::new();
        for t in tools {
            let allowed = if t.anywhere {
                vec![t.image.registry.clone()]
            } else {
                allowed_registries(&self.0.state, ns)
            };
            let l = self.0.images.tirer(&t.image, &allowed).await;
            let l = l.map_err(|e| err(e.code(), e))?;
            config.get_or_insert(l.config);
            dirs.extend(l.lower_dirs);
        }
        let config = config.ok_or_else(|| err("R1002", "aucune image d'outils"))?;
        Ok((config, dirs))
    }

    /// Plage d'uid d'un projet, enregistrée avant usage.
    pub async fn project_range(&self, ns: &NamespacePath) -> Result<UidRange, String> {
        let mut alloc = self.0.alloc.lock().await;
        let avant = alloc.clone();
        let plage = alloc.uid_range(ns);
        if *alloc != avant {
            self.save_alloc(&alloc)?;
        }
        Ok(plage)
    }

    /// Réseau d'un projet, enregistré avant usage.
    pub async fn project_net(&self, ns: &NamespacePath) -> Result<ProjectNet, String> {
        let mut alloc = self.0.alloc.lock().await;
        let avant = alloc.clone();
        let net = alloc.ipam.project(ns).map_err(net_err)?;
        if *alloc != avant {
            self.save_alloc(&alloc)?;
        }
        Ok(net)
    }

    /// Plage d'uid d'une session, enregistrée avant usage.
    pub async fn session_range(&self, session: &str) -> Result<UidRange, String> {
        let mut alloc = self.0.alloc.lock().await;
        let range = alloc.session_range(session);
        self.save_alloc(&alloc)?;
        Ok(range)
    }

    /// Donne à une session son propre réseau dans le projet.
    pub async fn twin(
        &self,
        ns: &NamespacePath,
        session: &str,
        packages: bool,
    ) -> Result<(PathBuf, Twin), String> {
        let (net, addr) = {
            let mut alloc = self.0.alloc.lock().await;
            let r = alloc.session_addr(ns, session).map_err(net_err)?;
            self.save_alloc(&alloc)?;
            r
        };
        let twin = Twin {
            namespace: ns.clone(),
            addr,
            gateway: net.gateway,
            packages,
        };
        let path = link::netns_path(&self.0.paths.netns, session);
        let (p, s) = (path.clone(), session.to_owned());
        tokio::task::spawn_blocking(move || {
            link::create_netns(&p)?;
            link::ensure_bridge(&net)?;
            link::attach(&s, &p, &net, addr)
        })
        .await
        .map_err(|e| err("R0901", e))?
        .map_err(net_err)?;
        self.twins().insert(session.to_owned(), twin.clone());
        Ok((path, twin))
    }

    fn twins(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Twin>> {
        self.0.twins.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Rend tout ce qu'une session finie tenait : volumes de sa copie, réseau
    /// jumeau, adresse, uid.
    pub async fn release_session(&self, session: &str) {
        let copies = self.0.paths.volumes.join(COPIES).join(session);
        let gone = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&copies) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                ruche_journal::warn!("{} : {e}", copies.display());
            }
            _ => {}
        });
        let _ = gone.await;
        self.twins().remove(session);
        let netns = link::netns_path(&self.0.paths.netns, session);
        for r in [
            link::delete_link(&link::host_veth(session)),
            link::delete_netns(&netns),
        ] {
            if let Err(e) = r {
                ruche_journal::warn!("session {session} : {}", net_err(e));
            }
        }
        let mut alloc = self.0.alloc.lock().await;
        let before = alloc.clone();
        alloc.release_session(session);
        if *alloc != before
            && let Err(e) = self.save_alloc(&alloc)
        {
            ruche_journal::error!("{e}");
        }
    }

    /// Rend ce que tenaient les sessions d'un démon précédent.
    pub async fn release_old_sessions(&self) {
        let old = self.0.alloc.lock().await.sessions();
        for s in old {
            self.release_session(&s).await;
        }
    }

    /// Espace réseau branché sur le pont du projet, où Ruche écoute pour lui.
    /// Son dossier sert à [`Self::ouvrir_passage`].
    pub async fn brancher_passages(
        &self,
        ns: &NamespacePath,
        net: &ProjectNet,
    ) -> Result<PathBuf, String> {
        let addr = self.adresse_passage(ns, PORTEUR).await?;
        let id = format!("{PASSAGES}{}", net.bridge);
        let path = link::netns_path(&self.0.paths.netns, &id);
        let (p, net) = (path.clone(), net.clone());
        tokio::task::spawn_blocking(move || {
            // Reste d'un essai manqué : un montage empêcherait de le refaire.
            link::delete_netns(&p)?;
            link::create_netns(&p)?;
            link::ensure_bridge(&net)?;
            link::attach(&id, &p, &net, addr)
        })
        .await
        .map_err(|e| err("R0901", e))?
        .map_err(net_err)?;
        Ok(path)
    }

    async fn adresse_passage(&self, ns: &NamespacePath, id: &str) -> Result<Ipv4Addr, String> {
        let mut alloc = self.0.alloc.lock().await;
        let avant = alloc.clone();
        let addr = alloc.ipam.passage(ns, id).map_err(net_err)?;
        if *alloc != avant {
            self.save_alloc(&alloc)?;
        }
        Ok(addr)
    }

    /// Donne au service `id` son adresse de passage dans le projet `ns`.
    pub async fn ouvrir_passage(
        &self,
        ns: &NamespacePath,
        netns: &Path,
        id: &str,
    ) -> Result<Ipv4Addr, String> {
        let addr = self.adresse_passage(ns, id).await?;
        let netns = netns.to_owned();
        tokio::task::spawn_blocking(move || link::add_extra(&netns, addr))
            .await
            .map_err(|e| err("R0901", e))?
            .map_err(net_err)?;
        Ok(addr)
    }

    /// Rend l'adresse d'un passage fermé.
    pub async fn fermer_passage(&self, ns: &NamespacePath, netns: &Path, id: &str) {
        let addr = self.0.alloc.lock().await.ipam.passages(ns).remove(id);
        if let Some(addr) = addr {
            let netns = netns.to_owned();
            let retrait = tokio::task::spawn_blocking(move || link::del_extra(&netns, addr));
            if let Ok(Err(e)) = retrait.await {
                ruche_journal::warn!("passage vers {id} : {}", net_err(e));
            }
        }
        self.garder_passages(|n, i| n != ns || i != id).await;
    }

    /// Rend les adresses de passage que `garder` ne retient pas.
    pub async fn garder_passages(&self, garder: impl Fn(&NamespacePath, &str) -> bool) {
        let mut alloc = self.0.alloc.lock().await;
        let avant = alloc.clone();
        for ns in alloc.ipam.projets() {
            for id in alloc.ipam.passages(&ns).into_keys() {
                if id != PORTEUR && !garder(&ns, &id) {
                    alloc.ipam.release_passage(&ns, &id);
                }
            }
        }
        if *alloc != avant
            && let Err(e) = self.save_alloc(&alloc)
        {
            ruche_journal::error!("{e}");
        }
    }

    /// Retire les espaces réseau des passages : un seul, ou tous ceux d'un
    /// démon précédent.
    pub async fn debrancher_passages(&self, pont: Option<&str>) {
        let dossier = self.0.paths.netns.clone();
        let un = pont.map(|p| format!("{PASSAGES}{p}"));
        let retrait = tokio::task::spawn_blocking(move || {
            let ids = match un {
                Some(id) => vec![id],
                None => std::fs::read_dir(&dossier)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with(PASSAGES))
                    .collect(),
            };
            for id in ids {
                let netns = link::netns_path(&dossier, &id);
                for r in [
                    link::delete_link(&link::host_veth(&id)),
                    link::delete_netns(&netns),
                ] {
                    if let Err(e) = r {
                        ruche_journal::warn!("{id} : {}", net_err(e));
                    }
                }
            }
        });
        let _ = retrait.await;
    }

    /// Ponts de tous les projets connus de ce nœud.
    pub async fn bridges(&self) -> Vec<String> {
        self.0.alloc.lock().await.ipam.bridges()
    }

    /// Réseaux des projets qui ont au moins une instance ou une session jumelle.
    pub async fn projects(&self) -> Vec<(NamespacePath, ProjectNet)> {
        let namespaces: BTreeSet<String> = self
            .0
            .nets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|n| n.namespace.clone())
            .chain(self.twins().values().map(|t| t.namespace.to_string()))
            .collect();
        let alloc = self.0.alloc.lock().await;
        namespaces
            .iter()
            .filter_map(|s| {
                let ns: NamespacePath = s.parse().ok()?;
                let net = alloc.ipam.get(&ns)?;
                Some((ns, net))
            })
            .collect()
    }

    /// Table de routage du proxy ; attribue les ports dédiés (enregistrés).
    pub async fn route_table(
        &self,
        endpoints: &BTreeMap<String, Vec<String>>,
    ) -> (ruche_proxy::RouteTable, Vec<String>) {
        let projects = self.projects().await;
        let subnets: Vec<(NamespacePath, ruche_proxy::cidr::Cidr)> = projects
            .iter()
            .filter_map(|(ns, net)| {
                Some((
                    ns.clone(),
                    format!("{}/{}", net.subnet, net.prefix).parse().ok()?,
                ))
            })
            .collect();
        let twins: Vec<(NamespacePath, Ipv4Addr)> = self
            .twins()
            .values()
            .filter(|t| t.packages)
            .map(|t| (t.namespace.clone(), t.addr))
            .collect();
        let addr = |id: &str| self.addr(id);
        let live = crate::routes::Live {
            endpoints,
            addr: &addr,
            subnets: &subnets,
            twins: &twins,
        };
        let mut alloc = self.0.alloc.lock().await;
        let before = alloc.ports.clone();
        let (table, mut log) = {
            let etat = self.0.state.read();
            let place = self.0.state.placement(&etat);
            crate::routes::table(&etat, &place, &live, &mut alloc.ports)
        };
        if alloc.ports != before
            && let Err(e) = self.save_alloc(&alloc)
        {
            log.push(e);
        }
        (table, log)
    }

    fn save_alloc(&self, alloc: &Alloc) -> Result<(), String> {
        alloc
            .save(&self.0.local)
            .map_err(|e| err("R0903", format!("attributions du nœud : {e}")))
    }

    async fn volumes(
        &self,
        spec: &ServiceSpec,
        root: PathBuf,
        owner: String,
        range: UidRange,
        epoch: Option<u64>,
    ) -> Result<Vec<VolumeMount>, String> {
        if spec.volumes.is_empty() {
            return Ok(vec![]);
        }
        let key = self
            .0
            .keyring
            .volume_key(&spec.namespace, VOLUME_LABEL)
            .await
            .map_err(|_| {
                let msg = match ruche_api::Sealer::temoin(&*self.0.keyring) {
                    true => "clé des volumes attendue d'une machine de confiance déverrouillée",
                    false => "Ruche est verrouillé : volumes inaccessibles",
                };
                err("R0904", msg)
            })?;
        let _volumes = self.0.volumes.lock().await;
        let quotas = self.0.quotas;
        let ferme = ruche_state::quota::disque_limite(&self.0.state.read(), &spec.namespace);
        let wanted: Vec<_> = spec
            .volumes
            .iter()
            .map(|(n, v)| (n.to_string(), v.path.clone(), v.size))
            .collect();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&root).map_err(|e| err("R0901", e))?;
            let id = volume::add_key(&root, &key).map_err(runtime_err)?;
            let mut out = Vec::new();
            for (name, target, size) in wanted {
                let host =
                    volume::ensure_volume(&root, &owner, &name, &id, range).map_err(runtime_err)?;
                if let Some(e) = epoch {
                    volume::write_fence(&host, e).map_err(runtime_err)?;
                }
                if quotas {
                    // Sans plafond, le service marche : le dire vaut mieux que l'arrêter.
                    if let Err(e) = quota::prepare(&host, size.map(|s| s.0), ferme) {
                        ruche_journal::error!("taille du volume {owner}/{name} non imposée : {e}");
                    }
                }
                out.push(VolumeMount { host, target });
            }
            Ok(out)
        })
        .await
        .map_err(|e| err("R0901", e))?
    }

    /// Consommation d'une instance depuis son lancement, conteneurs ajoutés
    /// compris.
    pub fn mesure(&self, id: &str) -> Option<ruche_api::MesureInstance> {
        let (mut cpu_us, mut memoire) = self.0.rt.consomme(id)?;
        for nom in self.added(id) {
            let un = self.0.annexes.consomme(&pod::added_id(id, &nom));
            let (c, m) = un.unwrap_or_default();
            cpu_us += c;
            memoire += m;
        }
        // Vu de l'hôte : ce qu'il reçoit de la paire est ce que l'instance envoie.
        let octets = |sens: &str| {
            let v = ruche_net::link::host_veth(id);
            let t = std::fs::read_to_string(format!("/sys/class/net/{v}/statistics/{sens}_bytes"));
            t.ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0)
        };
        Some(ruche_api::MesureInstance {
            cpu_us,
            memoire,
            recu: octets("tx"),
            envoye: octets("rx"),
        })
    }

    /// Place prise par les volumes d'un service, et leur taille promise.
    pub fn place(&self, spec: &ServiceSpec) -> Option<[u64; 2]> {
        if !self.0.quotas {
            return None;
        }
        let owner = format!("{}/{}", spec.namespace, spec.name);
        let mut total = None;
        for (name, v) in &spec.volumes {
            let dir = volume::volume_dir(&self.0.paths.volumes, &owner, name.as_str());
            let (Some(size), Ok(Some(u))) = (v.size, quota::usage(&dir)) else {
                continue;
            };
            let t = total.get_or_insert([0, 0]);
            t[0] += u.used;
            t[1] += size.0;
        }
        total
    }

    /// Occupation du disque de Ruche.
    pub fn disque(&self) -> Option<[u64; 2]> {
        let v = rustix::fs::statvfs(&self.0.paths.volumes).ok()?;
        let total = v.f_blocks * v.f_frsize;
        Some([total.saturating_sub(v.f_bavail * v.f_frsize), total])
    }

    fn groupes(&self) -> std::sync::MutexGuard<'_, Groupes> {
        self.0.groupes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Met le processeur et le débit des équipes au niveau de leurs quotas.
    pub fn tenir_groupes(&self) {
        let voulus = groupes::voulus(&self.0.state.read());
        let mut g = self.groupes();
        g.tenir(&self.0.rt, &self.0.paths.volumes, &voulus);
    }

    /// Place une instance préparée dans le groupe de son équipe.
    fn placer(&self, rt: &Runtime, id: &str, ns: &NamespacePath) -> Result<(), String> {
        let voulus = groupes::voulus(&self.0.state.read());
        let mut g = self.groupes();
        let g = g.accueillir(&self.0.rt, &self.0.paths.volumes, &voulus, ns);
        rt.placer(id, g.as_ref()).map_err(runtime_err)
    }

    /// Dossier des volumes.
    pub fn racine_volumes(&self) -> &Path {
        &self.0.paths.volumes
    }

    /// Efface un volume de ce disque, s'il n'est ni déclaré ni utilisé.
    pub async fn effacer(&self, v: &VolumeKey) -> Result<(), NoeudError> {
        let _volumes = self.0.volumes.lock().await;
        let (this, v) = (self.clone(), v.clone());
        let fait = tokio::task::spawn_blocking(move || {
            let racine = this.racine_volumes();
            let de = format!("{}/{}", v.namespace, v.service);
            let dossier = volume::volume_dir(racine, &de, v.volume.as_str());
            let instance = this.0.rt.utilise(&dossier);
            if let Some(i) = instance.or_else(|| this.0.annexes.utilise(&dossier)) {
                let msg = format!("volume `{}` encore utilisé par l'instance {i}", v.volume);
                let aide = "attendez la fin de son arrêt, puis recommencez";
                return Err(NoeudError::new("R0837", msg, aide));
            }
            crate::restes::ecarter(&this.0.state, racine, &v)
        });
        let e = |e: tokio::task::JoinError| NoeudError::new("R0901", e.to_string(), "");
        fait.await.map_err(e)??;
        let racine = self.racine_volumes().to_owned();
        tokio::task::spawn_blocking(move || crate::restes::finir(&racine));
        Ok(())
    }

    /// Ce qu'il faut savoir du disque d'un service : place de ses volumes, et
    /// débit de son équipe.
    pub fn disk_warnings(&self, spec: &ServiceSpec) -> Vec<String> {
        let limite = || {
            let chaine = self.0.state.read().chain(&spec.namespace);
            let mut quotas = chaine.into_iter().filter_map(|n| n.quota);
            quotas.any(|q| q.debit_disque.is_some())
        };
        let manque = self.groupes().debit_manque().map(str::to_owned);
        let debit = manque
            .filter(|_| limite())
            .map(|e| format!("débit du disque non imposé : {e}"));
        let owner = format!("{}/{}", spec.namespace, spec.name);
        let sized = spec
            .volumes
            .iter()
            .filter_map(|(n, v)| Some((n, v.size?.0)));
        let places = sized.flat_map(|(name, size)| {
            if !self.0.quotas {
                return vec![format!(
                    "volume `{name}` : taille non imposée, le disque de Ruche n'a pas de quotas"
                )];
            }
            let dir = volume::volume_dir(&self.0.paths.volumes, &owner, name.as_str());
            // Illisible : la création du volume l'a déjà dit au journal.
            let Ok(usage) = quota::usage(&dir) else {
                return vec![];
            };
            if usage.is_none() && !dir.exists() {
                return vec![];
            }
            let place = size_warning(name.as_str(), size, usage);
            let fichiers = files_warning(name.as_str(), size, usage);
            place.into_iter().chain(fichiers).collect()
        });
        debit.into_iter().chain(places).collect()
    }

    /// Image présente sur ce nœud ? Sinon, son téléchargement commence ou
    /// continue, sans retenir les autres services.
    async fn arrivee(&self, ns: &NamespacePath, image: &ImageRef) -> Result<bool, String> {
        let arrivees = || self.0.arrivees.lock().unwrap_or_else(|e| e.into_inner());
        let cle = (ns.clone(), image.reference.clone());
        let en_cours = arrivees().remove(&cle);
        let mut tache = en_cours.unwrap_or_else(|| {
            let (moi, ns, image) = (self.clone(), ns.clone(), image.clone());
            tokio::spawn(async move { moi.tirer(&ns, &image).await.map(drop) })
        });
        let Ok(fin) = tokio::time::timeout(IMAGE_PRETE, &mut tache).await else {
            let mut a = arrivees();
            // Une image dont plus personne ne veut a fini d'arriver.
            a.retain(|_, t| !t.is_finished());
            a.insert(cle, tache);
            return Ok(false);
        };
        fin.map_err(|e| err("R0901", e))?.map(|()| true)
    }

    /// Couches de l'image d'un service, tirée au besoin.
    async fn layers(&self, spec: &ServiceSpec) -> Result<ruche_image::RootfsLayers, String> {
        self.tirer(&spec.namespace, &spec.image).await
    }

    /// Va chercher l'image de `spec` si elle n'est pas déjà là, sans rien lancer.
    pub async fn obtenir(&self, spec: &ServiceSpec) -> Result<(), String> {
        self.layers(spec).await.map(|_| ())
    }

    async fn tirer(
        &self,
        ns: &NamespacePath,
        image: &ImageRef,
    ) -> Result<ruche_image::RootfsLayers, String> {
        let allowed = allowed_registries(&self.0.state, ns);
        let l = self.0.images.tirer(image, &allowed).await;
        l.map_err(|e| err(e.code(), e))
    }

    /// Réseau du projet, adresse de l'instance et plage d'uid.
    async fn adresser(
        &self,
        ns: &NamespacePath,
        id: &str,
    ) -> Result<(ProjectNet, Ipv4Addr, UidRange), String> {
        let mut alloc = self.0.alloc.lock().await;
        let before = alloc.clone();
        let net = alloc.ipam.project(ns).map_err(net_err)?;
        let addr = alloc.ipam.instance(ns, id).map_err(net_err)?;
        let range = alloc.uid_range(ns);
        if *alloc != before {
            self.save_alloc(&alloc)?;
        }
        Ok((net, addr, range))
    }

    /// Le même, pour les tâches : une tâche ratée n'est pas relancée, elle doit
    /// donc trouver ses services dès sa première question.
    pub fn pour_taches(&self) -> Self {
        RuntimeDriver(self.0.clone(), Depart::DnsPret)
    }

    /// Demande depuis le réseau de l'instance : le pare-feu doit la laisser
    /// passer aussi.
    async fn attendre_dns(&self, id: &str, netns: &Path, passerelle: Ipv4Addr) {
        let netns = netns.to_owned();
        let sock = tokio::task::spawn_blocking(move || {
            link::in_netns(&netns, || {
                Ok(std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))
            })
        });
        let pret = match sock.await {
            Ok(Ok(Ok(s))) => ruche_dns::attendre(s, (passerelle, 53).into(), DNS_PRET).await,
            _ => false,
        };
        if !pret {
            ruche_journal::warn!("{id} : le DNS de son projet ne répond pas, elle démarre sans");
        }
    }

    async fn create_inner(
        &self,
        id: &str,
        spec: &ServiceSpec,
        env: &[(String, String)],
        files: &[(String, String)],
        added: &[Added],
        epoch: Option<u64>,
    ) -> Result<(), String> {
        let ns = &spec.namespace;
        let layers = self.layers(spec).await?;
        let (net, addr, range) = self.adresser(ns, id).await?;
        let owner = format!("{}/{}", spec.namespace, spec.name);
        let root = self.0.paths.volumes.clone();
        let volumes = self.volumes(spec, root, owner, range, epoch).await?;

        let dir = self.0.rt.prepare_instance(id).map_err(runtime_err)?;
        let info = NetInfo {
            namespace: ns.to_string(),
            addr,
            trace: spec.trace,
        };
        write_file(
            &dir.join(NET_FILE),
            &serde_json::to_string(&info).expect("sérialisable"),
        )?;
        self.0
            .nets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), info);
        let netns = link::netns_path(&self.0.paths.netns, id);
        let (iid, ns2) = (id.to_string(), netns.clone());
        let gateway = net.gateway;
        tokio::task::spawn_blocking(move || {
            link::create_netns(&ns2)?;
            link::ensure_bridge(&net)?;
            link::attach(&iid, &ns2, &net, addr)
        })
        .await
        .map_err(|e| err("R0901", e))?
        .map_err(net_err)?;
        if self.1 == Depart::DnsPret {
            self.attendre_dns(id, &netns, gateway).await;
        }
        let (cs, secret) = self
            .assemble(Build {
                id,
                dir: &dir,
                spec,
                layers,
                range,
                volumes,
                owns: true,
                netns: &netns,
                addr,
                gateway,
                env,
                files,
            })
            .await?;
        self.stopped().remove(id);
        if !added.is_empty() {
            return self.launch_pod(id, ns, &dir, added, (cs, secret)).await;
        }
        self.placer(&self.0.rt, id, ns)?;
        self.0.rt.create(&cs, secret).await.map_err(runtime_err)?;
        Ok(())
    }

    /// Copie d'un service pour une session : même image, mêmes réglages,
    /// volumes neufs et vides, et les valeurs données. Inconnue du
    /// réconciliateur, du DNS et du proxy.
    #[allow(clippy::too_many_arguments)]
    pub async fn copy(
        &self,
        session: &str,
        id: &str,
        dir: &Path,
        spec: &ServiceSpec,
        range: UidRange,
        net: (&Path, &Twin),
        env: &[(String, String)],
        files: &[(String, String)],
    ) -> Result<(ContainerSpec, Confidentiel), String> {
        let layers = self.layers(spec).await?;
        let root = self.0.paths.volumes.join(COPIES);
        let volumes = self
            .volumes(spec, root, session.to_owned(), range, None)
            .await?;
        std::fs::create_dir_all(dir).map_err(|e| err("R0901", e))?;
        self.assemble(Build {
            id,
            dir,
            spec,
            layers,
            range,
            volumes,
            owns: true,
            netns: net.0,
            addr: net.1.addr,
            gateway: net.1.gateway,
            env,
            files,
        })
        .await
    }

    /// Instance d'un service à part, sur les volumes donnés. `reseau` : son espace, son
    /// adresse et celle de son DNS, que rien ne relie à celui de la machine. Inconnue du
    /// réconciliateur, du DNS et du proxy.
    #[allow(clippy::too_many_arguments)]
    pub async fn apart(
        &self,
        id: &str,
        dir: &Path,
        spec: &ServiceSpec,
        range: UidRange,
        volumes: Vec<VolumeMount>,
        reseau: (&Path, Ipv4Addr, Ipv4Addr),
        env: &[(String, String)],
        files: &[(String, String)],
    ) -> Result<(ContainerSpec, Confidentiel), String> {
        let (netns, addr, gateway) = reseau;
        let layers = self.layers(spec).await?;
        std::fs::create_dir_all(dir).map_err(|e| err("R0901", e))?;
        self.assemble(Build {
            id,
            dir,
            spec,
            layers,
            range,
            volumes,
            owns: true,
            netns,
            addr,
            gateway,
            env,
            files,
        })
        .await
    }

    /// Espace réseau d'une instance de ce nœud.
    pub fn netns(&self, id: &str) -> PathBuf {
        link::netns_path(&self.0.paths.netns, id)
    }

    /// Racine, fichiers de noms, volumes et spécification d'une instance dont
    /// le réseau est prêt.
    async fn assemble(&self, b: Build<'_>) -> Result<(ContainerSpec, Confidentiel), String> {
        let Build {
            id,
            dir,
            spec,
            layers,
            range,
            volumes,
            owns,
            netns,
            addr,
            gateway,
            env,
            files,
        } = b;
        write_file(
            &dir.join("resolv.conf"),
            &format!(
                "nameserver {}\nsearch {}\noptions ndots:1\n",
                gateway,
                ruche_dns::domain_of(&spec.namespace)
            ),
        )?;
        write_file(
            &dir.join("hosts"),
            &format!("127.0.0.1 localhost\n{addr} {}\n", spec.name),
        )?;
        write_file(&dir.join("hostname"), &format!("{}\n", spec.name))?;

        let tmpfs = all_tmpfs(spec, &layers.config);
        let (helper, lowers, mountpoints) = (
            self.0.helper.clone(),
            layers.lower_dirs.clone(),
            volumes
                .iter()
                .map(|v| v.target.clone())
                .chain(tmpfs.iter().cloned())
                .collect::<Vec<_>>(),
        );
        let d2 = dir.to_path_buf();
        let configs = spec.config_files.clone();
        let rootfs = tokio::task::spawn_blocking(move || {
            rootfs::mount_rootfs(&helper, &d2, &lowers, range, &mountpoints, &configs)
        })
        .await
        .map_err(|e| err("R0901", e))?
        .map_err(runtime_err)?;

        let image = started(spec, &layers.config);
        let mut env = env.to_vec();
        let of_image = layers.config.env.iter();
        let declared = of_image
            .filter_map(|e| Some(e.split_once('=')?.0))
            .chain(env.iter().map(|(k, _)| k.as_str()));
        let proxy = proxy_env(gateway, &self.service_names(&spec.namespace), declared);
        env.extend(proxy.iter().cloned());
        let cfg = ContainerConfig {
            id: id.to_string(),
            hostname: spec.name.to_string(),
            image: &image,
            env,
            files: files.to_vec(),
            cpu: spec.resources.cpu,
            memory: spec.resources.memory,
            volumes,
        };
        let (mut cs, secret) =
            build_spec(&cfg, &rootfs, range, Some(netns)).map_err(runtime_err)?;
        cs.exec_env
            .extend(spec.env.iter().filter_map(|(k, v)| match v {
                EnvValue::Plain(v) => Some(format!("{k}={v}")),
                EnvValue::Secret(_) => None,
            }));
        cs.exec_env
            .extend(proxy.iter().map(|(k, v)| format!("{k}={v}")));
        // Un volume neuf prend le propriétaire et le mode du dossier de l'image
        // à ce chemin (postgres : 1777, l'entrée passe ensuite en uid 70),
        // sinon l'utilisateur de l'image (n8n : uid 1000). Un volume déjà
        // rempli garde ses propriétaires.
        for v in cfg.volumes.iter().filter(|_| owns) {
            let empty = std::fs::read_dir(&v.host).is_ok_and(|mut d| d.next().is_none());
            if empty {
                let (u, g, mode) = rootfs::image_dir_owner(&layers.lower_dirs, &v.target)
                    .unwrap_or((cs.uid, cs.gid, 0o700));
                let (u, g) = (range.start + u, range.start + g);
                std::os::unix::fs::chown(&v.host, Some(u), Some(g))
                    .map_err(|e| err("R0901", format!("{} : {e}", v.host.display())))?;
                std::fs::set_permissions(&v.host, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| err("R0901", format!("{} : {e}", v.host.display())))?;
            }
        }
        for t in &tmpfs {
            ruche_runtime::spec::add_tmpfs(&mut cs, t, spec.tmpfs_sizes.get(t).map(|m| m.0));
        }
        for f in ["resolv.conf", "hosts", "hostname"] {
            cs.mounts.push(BindMount {
                source: dir.join(f),
                target: format!("/etc/{f}"),
                readonly: true,
                noexec: false,
            });
        }
        Ok((cs, secret))
    }

    /// Services du projet, joignables par leur nom court.
    pub(crate) fn service_names(&self, ns: &NamespacePath) -> Vec<String> {
        let state = self.0.state.read();
        let services = state.list(Kind::Service, Some(ns));
        services
            .into_iter()
            .map(|v| v.value.key().name.to_string())
            .collect()
    }

    fn stopped(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.0.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cleanup(&self, id: &str) -> Result<(), String> {
        self.clean_added(id)?;
        let dir = self.0.paths.instances.join(id);
        rootfs::unmount_rootfs(&dir).map_err(runtime_err)?;
        link::delete_link(&link::host_veth(id)).map_err(net_err)?;
        link::delete_netns(&link::netns_path(&self.0.paths.netns, id)).map_err(net_err)?;
        self.0.rt.remove(id).map_err(runtime_err)
    }
}

impl Driver for RuntimeDriver {
    async fn list(&self) -> Result<Vec<String>, String> {
        let dir = match std::fs::read_dir(&self.0.paths.instances) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(err("R0901", e)),
        };
        Ok(dir
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect())
    }

    async fn prepare(&self, spec: &ServiceSpec, added: &[Added]) -> Result<bool, String> {
        let images = added.iter().map(|a| &a.spec.image);
        let mut toutes = true;
        for image in images.chain([&spec.image]) {
            toutes &= self.arrivee(&spec.namespace, image).await?;
        }
        Ok(toutes)
    }

    async fn create(
        &self,
        id: &str,
        spec: &ServiceSpec,
        env: &[(String, String)],
        files: &[(String, String)],
        added: &[Added],
        epoch: Option<u64>,
    ) -> Result<(), String> {
        let start = std::time::Instant::now();
        let r = self.create_inner(id, spec, env, files, added, epoch).await;
        if r.is_ok() {
            let ms = start.elapsed().as_millis();
            ruche_journal::detail!("instance {id} créée en {ms} ms");
            let service = service_prefix(&spec.namespace, &spec.name);
            if let Err(e) = self.0.images.store.started(&service, &spec.image.digest) {
                ruche_journal::warn!("version de {id} non notée : {e}");
            }
        } else {
            // Rien ne doit rester à moitié monté ; le réconciliateur réessaiera.
            let _ = self.0.rt.stop(id, Duration::from_secs(1)).await;
            self.stop_added(id, Duration::from_secs(1)).await;
            let _ = self.cleanup(id);
            self.forget(id, &spec.namespace).await;
        }
        r
    }

    async fn status(&self, id: &str) -> RuntimeState {
        if self.busy(id) {
            return RuntimeState::Running;
        }
        match self.0.rt.status(id) {
            InstanceStatus::Running(_) => RuntimeState::Running,
            InstanceStatus::Exited(code) => {
                self.report_exit(id, code);
                RuntimeState::Exited
            }
            InstanceStatus::Unknown if self.stopped().contains(id) => RuntimeState::Exited,
            // Ruche s'est arrêté pendant que le principal attendait les autres.
            InstanceStatus::Unknown if self.0.rt.never_ran(id) && !self.added(id).is_empty() => {
                RuntimeState::Exited
            }
            // Le réconciliateur ne demande jamais l'état pendant une création.
            InstanceStatus::Unknown if self.0.rt.never_launched(id) => {
                ruche_journal::warn!("{id} : création interrompue, l'instance sera refaite");
                RuntimeState::Exited
            }
            InstanceStatus::Unknown => RuntimeState::Unknown,
        }
    }

    fn exit_code(&self, id: &str) -> Option<i32> {
        match self.0.rt.status(id) {
            InstanceStatus::Exited(code) => code,
            _ => None,
        }
    }

    async fn stop(&self, id: &str, grace: Duration) -> Result<(), String> {
        ruche_journal::detail!("arrêt de {id} demandé, {} s au plus", grace.as_secs());
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match this.stop_all(&id, grace).await {
                Ok(()) => {
                    this.stopped().insert(id);
                }
                Err(e) => ruche_journal::error!("arrêt de {id} : {e}"),
            }
        });
        Ok(())
    }

    async fn tend(&self, id: &str, added: &[Added]) -> Result<(), String> {
        match self.busy(id) {
            true => Ok(()),
            false => self.watch(id, added).await,
        }
    }

    async fn resize(&self, id: &str, cpu: Cpu, memory: Memory) -> Result<(), String> {
        self.0
            .rt
            .set_resources(id, cpu, memory)
            .map_err(runtime_err)
    }

    async fn remove(&self, id: &str) -> Result<(), String> {
        let ns = self
            .0
            .nets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .and_then(|n| n.namespace.parse::<NamespacePath>().ok());
        let log = self.0.rt.log_path(id);
        // Écrit depuis le dernier passage ; un journal absent se voit plus bas.
        let _ = ruche_runtime::journal::trim(&log, ruche_runtime::journal::LOG_KEEP);
        if instance_prefix(id).is_some_and(|p| self.declared().contains(p))
            && let Err(e) = self.0.archive.keep(id, &log)
        {
            ruche_journal::warn!("journal de {id} non gardé : {e}");
        }
        self.stop_added(id, pod::LEFTOVER).await;
        self.cleanup(id)?;
        ruche_journal::detail!("instance {id} retirée");
        if let Some(ns) = ns {
            self.forget(id, &ns).await;
        }
        self.0
            .stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.0
            .reported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.probes().remove(id);
        Ok(())
    }

    fn probe(&self, id: &str, probe: &Probe, timeout: Duration) -> ProbeFuture {
        let (this, id, probe) = (self.clone(), id.to_owned(), probe.clone());
        let ip = self.addr(&id);
        let waits = self.waits(&id);
        Box::pin(async move {
            if let Some(name) = waits {
                return Err(format!("conteneur `{name}` pas encore prêt"));
            }
            let at = |port: u16| match ip {
                Some(ip) => Ok(SocketAddr::from((ip, port))),
                None => Err("instance sans adresse réseau".to_string()),
            };
            match probe {
                Probe::Tcp { port } => ruche_reconcile::probe::tcp(at(port)?, timeout).await,
                Probe::Http { path, port } => {
                    ruche_reconcile::probe::http(at(port)?, &path, timeout).await
                }
                Probe::Exec { cmd } => this.probe_exec(&id, &cmd, timeout).await,
            }
        })
    }
}

impl RuntimeDriver {
    /// Réussit si `cmd`, lancée dans l'instance, sort avec le code 0 dans le délai ;
    /// au-delà, elle est tuée. L'erreur dit pourquoi. Ce qu'elle écrit n'est gardé nulle part.
    async fn probe_exec(&self, id: &str, cmd: &[String], timeout: Duration) -> Result<(), String> {
        let run = async {
            let (mut input, program) = self.0.rt.exec(id, cmd, false)?;
            // L'assistant a pu partir déjà : son message dira pourquoi.
            let _ = input.close().await;
            program.wait().await
        };
        let (broken, why) = match tokio::time::timeout(timeout, run).await {
            Ok(Ok(0)) => {
                self.probes().remove(id);
                return Ok(());
            }
            Ok(Ok(code)) => (false, format!("code {code}")),
            Ok(Err(e)) => (true, runtime_err(e)),
            Err(_) => (
                false,
                format!("sans réponse en {} s", timeout.as_secs_f32()),
            ),
        };
        // La même sonde échoue à chaque passage : une ligne suffit.
        let known = self.probes().insert(id.to_owned(), why.clone());
        if known.as_ref() != Some(&why) {
            if broken && self.alive(id) {
                ruche_journal::warn!("sonde de {id} : {why}");
            } else {
                ruche_journal::detail!("sonde de {id} en échec : {why}");
            }
        }
        Err(why)
    }

    fn probes(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, String>> {
        self.0.probes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Journalise une fin d'instance non demandée : code et dernières lignes
    /// de sa sortie, pour que l'exploitant voie pourquoi elle redémarre.
    fn report_exit(&self, id: &str, code: Option<i32>) {
        if self
            .0
            .stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
            || !self
                .0
                .reported
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.to_string())
        {
            return;
        }
        if code == Some(0) && task_prefix(id).is_some() {
            return;
        }
        let code = code.map_or("inconnu (tué)".to_string(), |c| c.to_string());
        ruche_journal::warn!("instance {id} terminée, code {code}");
        last_words(&self.0.rt.log_path(id));
    }

    async fn forget(&self, id: &str, ns: &NamespacePath) {
        self.0
            .nets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        let mut alloc = self.0.alloc.lock().await;
        let before = alloc.clone();
        alloc.ipam.release_instance(ns, id);
        if *alloc != before
            && let Err(e) = self.save_alloc(&alloc)
        {
            ruche_journal::error!("{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_warnings_name_the_remedy() {
        const G: u64 = 1 << 30;
        let usage = |used, limit| quota::Usage {
            used,
            limit,
            files: 0,
            file_limit: None,
        };
        let w = |used, limit| size_warning("data", 5 * G, Some(usage(used, limit)));
        assert_eq!(w(4 * G, Some(5 * G)), None);
        let full = w(5 * G - G / 4, Some(5 * G)).unwrap();
        assert!(full.contains("presque plein : 4,7 Gio sur 5 Gio"), "{full}");
        let over = w(6 * G, None).unwrap();
        assert!(over.contains("sans plafond") && over.contains("`size`"));
        // De la place a été libérée, ou volume pas encore pris en compte.
        assert!(w(4 * G, None).unwrap().contains("ruche restart"));
        let new = size_warning("data", 5 * G, None);
        assert!(new.unwrap().contains("ruche restart"));
    }

    #[test]
    fn ruche_status_says_files_are_nearly_out() {
        let w = |files, file_limit| {
            let u = quota::Usage {
                used: 0,
                limit: None,
                files,
                file_limit,
            };
            files_warning("data", 64 << 20, Some(u))
        };
        assert_eq!(w(3685, Some(4096)), None);
        let presque = w(3687, Some(4096)).unwrap();
        assert!(presque.contains("3687 fichiers sur 4096"), "{presque}");
        let trop = w(5000, None).unwrap();
        assert!(
            trop.contains("sans plafond") && trop.contains("4096"),
            "{trop}"
        );
        // Plafond pas encore posé : il le sera au prochain lancement.
        assert_eq!(w(10, None), None);
    }

    #[test]
    fn proxy_env_leaves_declared_variables_alone() {
        let gw = Ipv4Addr::new(10, 88, 3, 1);
        let names = |e: Vec<(String, String)>| e.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        let all = proxy_env(gw, &["postgres".into()], ["PORT"].into_iter());
        let (url, direct) = (
            "http://10.88.3.1:3128",
            "localhost,127.0.0.1,.internal,postgres",
        );
        let want = [
            ("HTTPS_PROXY", url),
            ("https_proxy", url),
            ("NO_PROXY", direct),
            ("no_proxy", direct),
        ];
        assert_eq!(all, want.map(|(k, v)| (k.to_owned(), v.to_owned())));
        // Les outils préfèrent l'une ou l'autre casse : les deux restent au service.
        let e = proxy_env(gw, &[], ["HTTPS_PROXY"].into_iter());
        assert_eq!(names(e), ["NO_PROXY", "no_proxy"]);
        let e = proxy_env(gw, &[], ["https_proxy", "No_Proxy"].into_iter());
        assert!(e.is_empty());
    }

    #[test]
    fn service_command_replaces_that_of_the_image() {
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let image = ImageConfig {
            entrypoint: words(&["entree.sh"]),
            cmd: words(&["postgres"]),
            ..ImageConfig::default()
        };
        let mut s = service("");
        for (command, args, want) in [
            (None, None, &["entree.sh", "postgres"][..]),
            (
                None,
                Some(&["postgres", "-c", "x=1"][..]),
                &["entree.sh", "postgres", "-c", "x=1"],
            ),
            (None, Some(&[][..]), &["entree.sh"]),
            (Some(&["autre"][..]), None, &["autre"]),
            (Some(&["autre"][..]), Some(&["a"][..]), &["autre", "a"]),
        ] {
            (s.command, s.args) = (command.map(words), args.map(words));
            let i = started(&s, &image);
            assert_eq!([i.entrypoint, i.cmd].concat(), want);
        }
    }

    fn service(top: &str) -> ServiceSpec {
        let pin = "0".repeat(64);
        let src = format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison\"\n{top}\n[image]\nref = \"docker.io/x/y@sha256:{pin}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n[volumes.d]\npath = \"/data\"\n"
        );
        let l = ruche_config::load(Path::new("s"), &src).unwrap();
        match l.object {
            ruche_config::Object::Service(s) => s,
            _ => unreachable!(),
        }
    }

    #[test]
    fn image_tmpfs_labels_join_those_of_the_service() {
        let s = service("tmpfs = [\"/var/log/x\"]");
        let mut image = ImageConfig::default();
        assert_eq!(all_tmpfs(&s, &image), ["/var/log/x"]);
        let label = "/var/cache/nginx,/data/tmp,/data,/var/log,/run/x,/proc/x,/a/../etc,/var/cache/nginx,relatif";
        image.labels.insert(LABEL_TMPFS.into(), label.into());
        assert_eq!(all_tmpfs(&s, &image), ["/var/log/x", "/var/cache/nginx"]);
    }
}
