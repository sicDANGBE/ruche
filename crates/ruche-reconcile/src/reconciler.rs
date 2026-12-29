//! Boucle de réconciliation : observe le runtime, sonde, planifie et agit.
//!
//! Le temps est passé explicitement à [`Reconciler::tick`] (durée depuis le
//! démarrage du démon), ce qui rend la boucle testable sans horloge réelle.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ruche_config::{ConfigSpec, EnvValue, Probe, ServiceSpec};
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::plan::{Action, Desired, Instance, InstanceState, plan, restart_delay};

/// Délai d'arrêt propre par défaut.
pub const STOP_GRACE: Duration = Duration::from_secs(10);
/// Entre le retrait d'une instance du proxy et du DNS et son arrêt : plus que la
/// durée de vie d'une réponse DNS, pour que personne ne garde son adresse.
pub const DRAIN_PAUSE: Duration = Duration::from_secs(6);
/// Attente d'une sonde qui part. Une réponse normale arrive avant, et compte
/// dans le même passage ; une plus lente est relevée aux suivants.
const PROBE_WAIT: Duration = Duration::from_millis(100);
/// Entre deux essais, au lancement.
const LAUNCH_INTERVAL: Duration = Duration::from_secs(1);
/// Attente de la première sonde d'une instance reprise.
const ADOPTED_WAIT: Duration = Duration::from_secs(2);

/// État d'une instance vu par le runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeState {
    /// Processus vivant.
    Running,
    /// Processus terminé.
    Exited,
    /// Illisible : on ne conclut rien.
    Unknown,
}

/// Accès au runtime de conteneurs.
///
/// `stop` doit rendre la main vite : l'envoi du signal d'arrêt est immédiat,
/// la mise à mort après `grace` se fait en tâche de fond.
pub trait Driver {
    /// Identifiants des instances présentes sur le nœud.
    fn list(&self) -> impl Future<Output = Result<Vec<String>, String>> + Send;
    /// Met sur ce nœud les images qu'il faut à une instance. Rend la main vite :
    /// `Ok(false)` tant qu'elles arrivent.
    fn prepare(
        &self,
        _spec: &ServiceSpec,
        _added: &[Added],
    ) -> impl Future<Output = Result<bool, String>> + Send {
        async { Ok(true) }
    }
    /// Crée et démarre une instance. `files` : secrets à monter (chemin,
    /// valeur) ; `added` : conteneurs à lancer avant le principal ; `epoch` :
    /// jeton d'isolement des volumes.
    fn create(
        &self,
        id: &str,
        spec: &ServiceSpec,
        env: &[(String, String)],
        files: &[(String, String)],
        added: &[Added],
        epoch: Option<u64>,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// État d'une instance.
    fn status(&self, id: &str) -> impl Future<Output = RuntimeState> + Send;
    /// Code de sortie d'une instance finie ; `None` : tuée, ou inconnu.
    fn exit_code(&self, _id: &str) -> Option<i32> {
        None
    }
    /// Demande l'arrêt.
    fn stop(&self, id: &str, grace: Duration) -> impl Future<Output = Result<(), String>> + Send;
    /// Relance les conteneurs ajoutés d'une instance en marche qui se sont
    /// arrêtés. L'erreur dit lequel ne tourne pas.
    fn tend(&self, id: &str, added: &[Added]) -> impl Future<Output = Result<(), String>> + Send;
    /// Redimensionne à chaud.
    fn resize(
        &self,
        id: &str,
        cpu: Cpu,
        memory: Memory,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// Nettoie une instance arrêtée.
    fn remove(&self, id: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// Exécute une sonde, en échec au-delà de `timeout`. L'erreur dit pourquoi en
    /// clair ; elle est journalisée : ni secret ni contenu renvoyé par le service.
    fn probe(&self, id: &str, probe: &Probe, timeout: Duration) -> ProbeFuture;
}

/// Conteneur ajouté à une instance, prêt à être lancé.
#[derive(Clone, PartialEq, Eq)]
pub struct Added {
    /// Son nom dans le service.
    pub name: Name,
    /// Ce qu'il est, sous la forme d'un service ([`ServiceSpec::container`]).
    pub spec: ServiceSpec,
    /// Environnement, secrets résolus.
    pub env: Vec<(String, String)>,
    /// Secrets à monter (chemin, valeur).
    pub files: Vec<(String, String)>,
}

// Sans les valeurs : elles peuvent être des secrets.
impl std::fmt::Debug for Added {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Added")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Sonde en cours : elle vit à côté de la boucle, qui ne l'attend pas.
pub type ProbeFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Erreur de résolution d'un secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    /// Ruche est verrouillé : les secrets ne sont pas lisibles.
    Locked,
    /// Cette machine n'a pas la clé maître : une autre doit le lui donner.
    Awaited,
    /// Secret absent.
    Missing,
}

/// Lecture des secrets.
pub trait Secrets {
    /// Valeur du secret `name` du namespace `ns`.
    fn resolve(&self, ns: &NamespacePath, name: &Name) -> Result<String, SecretError>;
    /// Objet `config` `name` du namespace `ns`.
    fn config(&self, ns: &NamespacePath, name: &Name) -> Option<ConfigSpec>;
}

/// Prise du jeton d'isolement avant de démarrer un service avec état.
pub trait Fencer {
    /// Incrémente l'époque des volumes du service et la renvoie.
    fn acquire(&self, spec: &ServiceSpec) -> impl Future<Output = Result<u64, String>> + Send;
}

/// État publié d'un service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Instances prêtes.
    pub ready: Vec<String>,
    /// Dernier message (attente, erreur).
    pub message: Option<String>,
    /// Vrai si ce message est un échec, pas une simple attente.
    pub problem: bool,
    /// Instances présentes et leur état.
    pub instances: BTreeMap<String, InstanceState>,
    /// Échecs depuis le démarrage de Ruche : arrêts imprévus, sondes muettes
    /// jusqu'à la relance, créations ratées. Ne redescend pas.
    pub echecs: u64,
}

/// Pourquoi un service attend un secret.
pub(crate) struct Unresolved {
    pub(crate) message: String,
    /// Faux si Ruche est verrouillé : il l'est à chaque démarrage.
    pub(crate) problem: bool,
}

impl ServiceStatus {
    fn failed(&mut self, msg: String) {
        self.message = Some(msg);
        self.problem = true;
    }
}

/// Retrait d'une instance remplacée, avant son arrêt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drain {
    /// Décidé à ce passage : le proxy et le DNS l'apprennent à sa fin.
    Asked,
    /// Connu d'eux depuis ce moment.
    Since(Duration),
}

#[derive(Debug)]
struct Tracked {
    config: String,
    state: InstanceState,
    cpu: Cpu,
    memory: Memory,
    started: Duration,
    last_probe: Option<Duration>,
    /// Sonde en cours, abandonnée avec l'instance.
    probe: JoinSet<Probed>,
    probe_failures: u32,
    /// Dernier échec de sonde compté : la sonde et sa raison.
    probe_error: Option<(Probe, String)>,
    /// A déjà reçu des visiteurs.
    served: bool,
    /// N'en reçoit plus depuis ce moment, faute de répondre.
    cut: Option<Duration>,
    stop_requested: bool,
    /// À remplacer par une instance neuve de la même configuration.
    replace: bool,
    /// Prête, mais retirée du service.
    drain: Option<Drain>,
    spec: Option<ServiceSpec>,
}

/// Réponse d'une sonde, avec la version et la sonde qui l'ont donnée.
#[derive(Debug)]
struct Probed {
    result: Result<(), String>,
    spec: ServiceSpec,
    probe: Probe,
}

#[derive(Debug, Default)]
struct Svc {
    instances: BTreeMap<String, Tracked>,
    next_n: u64,
    failures: u32,
    /// Tous les échecs, jamais remis à zéro.
    echecs: u64,
    last_failure: Option<Duration>,
    failed_config: Option<String>,
    last_good: Option<(String, ServiceSpec)>,
    /// Version jamais prête encore, et son premier lancement.
    trial: Option<(String, Duration)>,
    /// Image qui n'a pas pu être téléchargée.
    image: Option<ImageAbsente>,
    status: ServiceStatus,
}

/// Téléchargement en échec.
#[derive(Debug)]
struct ImageAbsente {
    /// Version qui en a besoin.
    config: String,
    raison: String,
    essais: u32,
    dernier: Duration,
}

/// Valeurs résolues d'un service.
#[derive(Default)]
pub(crate) struct Resolved {
    pub(crate) env: Vec<(String, String)>,
    pub(crate) files: Vec<(String, String)>,
    pub(crate) added: Vec<Added>,
}

fn resolve_secret(
    secrets: &impl Secrets,
    spec: &ServiceSpec,
    name: &Name,
) -> Result<String, Unresolved> {
    secrets
        .resolve(&spec.namespace, name)
        .map_err(|e| match e {
            SecretError::Locked => Unresolved {
                message: "en attente : ruche verrouillé (lancez `ruche unlock`)".into(),
                problem: false,
            },
            SecretError::Awaited => Unresolved {
                message: "en attente de ses secrets : aucune machine de confiance déverrouillée ne les a encore donnés".into(),
                problem: false,
            },
            SecretError::Missing => Unresolved {
                message: format!("en attente : secret « {name} » absent"),
                problem: true,
            },
        })
}

fn resolve(secrets: &impl Secrets, spec: &ServiceSpec) -> Result<Resolved, Unresolved> {
    let mut env = Vec::with_capacity(spec.env.len());
    for (k, v) in &spec.env {
        let val = match v {
            EnvValue::Plain(s) => s.clone(),
            EnvValue::Secret(name) => resolve_secret(secrets, spec, name)?,
        };
        env.push((k.clone(), val));
    }
    let files = spec
        .secret_files
        .iter()
        .map(|(name, path)| Ok((path.clone(), resolve_secret(secrets, spec, name)?)))
        .collect::<Result<_, Unresolved>>()?;
    let mut added = Vec::with_capacity(spec.containers.len());
    for name in spec.containers.keys() {
        let Some(own) = spec.container(name) else {
            continue;
        };
        let r = resolve(secrets, &own)?;
        added.push(Added {
            name: name.clone(),
            spec: own,
            env: r.env,
            files: r.files,
        });
    }
    Ok(Resolved { env, files, added })
}

/// Ce service avec ses `config`, et ses valeurs résolues.
pub(crate) fn prepare(
    secrets: &impl Secrets,
    spec: &ServiceSpec,
) -> Result<(Resolved, ServiceSpec), Unresolved> {
    let full = spec
        .with_configs(|n| secrets.config(&spec.namespace, n))
        .map_err(|e| Unresolved {
            message: format!("en attente : {e}"),
            problem: true,
        })?;
    Ok((resolve(secrets, &full)?, full))
}

impl Svc {
    fn fail(&mut self, now: Duration) {
        self.failures = self.failures.saturating_add(1);
        self.echecs += 1;
        self.last_failure = Some(now);
    }

    /// Vrai si cette version s'arrête à chaque lancement depuis plus longtemps
    /// que le délai admis, et qu'une autre a déjà servi.
    fn never_starts(&self, t: &Tracked, now: Duration) -> bool {
        let limit = t.spec.as_ref().map(launch_limit);
        let first = self.trial.as_ref().filter(|(c, _)| *c == t.config);
        let other = self.last_good.as_ref().is_some_and(|(g, _)| *g != t.config);
        !t.served
            && other
            && limit
                .zip(first)
                .is_some_and(|(l, (_, first))| now >= *first + l)
    }

    fn backoff_left(&self, now: Duration) -> Duration {
        match self.last_failure {
            Some(t) => (t + restart_delay(self.failures)).saturating_sub(now),
            None => Duration::ZERO,
        }
    }
}

/// Préfixe des instances d'un service : `{nom}-{empreinte du namespace sur 8}`.
pub fn service_prefix(ns: &NamespacePath, name: &Name) -> String {
    let h = blake3::hash(ns.to_string().as_bytes()).to_hex();
    format!("{name}-{}", &h[..8])
}

/// Empreinte de configuration (8 hex) : tout sauf les ressources, qui se
/// changent à chaud. Inclut les valeurs résolues des secrets. Un champ ajouté
/// après le jalon 1 n'y entre que s'il est utilisé : mettre Ruche à jour ne
/// remplace pas les instances en marche.
pub fn config_hash(
    spec: &ServiceSpec,
    env: &[(String, String)],
    files: &[(String, String)],
) -> String {
    // `ephemere` ne règle que les copies : rien ne change dans le conteneur.
    let mut volumes = spec.volumes.clone();
    volumes.values_mut().for_each(|v| v.ephemere = false);
    let mut v = serde_json::json!({
        "image": spec.image,
        "probe": spec.probe,
        "probe_timing": spec.probe_timing,
        "volumes": volumes,
        "ports": spec.ports,
        "env": env,
    });
    if !files.is_empty() {
        v["files"] = serde_json::json!(files);
    }
    if !spec.config_files.is_empty() {
        v["configs"] = serde_json::json!(spec.config_files);
    }
    if spec.trace {
        v["trace"] = serde_json::json!(true);
    }
    if !spec.tmpfs_sizes.is_empty() {
        v["tmpfs"] = serde_json::json!([spec.tmpfs, spec.tmpfs_sizes]);
    }
    if let Some(start) = &spec.start {
        v["demarrage"] = serde_json::json!(start);
    }
    if spec.command.is_some() || spec.args.is_some() {
        v["start"] = serde_json::json!([spec.command, spec.args]);
    }
    blake3::hash(v.to_string().as_bytes()).to_hex()[..8].to_string()
}

/// Empreinte d'une instance entière. Celle d'un service sans conteneur ajouté
/// reste [`config_hash`]. Les ressources d'un conteneur ajouté y entrent : elles
/// ne se changent pas à chaud.
fn pod_hash(spec: &ServiceSpec, values: &Resolved) -> String {
    let main = config_hash(spec, &values.env, &values.files);
    if values.added.is_empty() {
        return main;
    }
    let added = values.added.iter().map(|a| {
        let own = config_hash(&a.spec, &a.env, &a.files);
        serde_json::json!([a.name, own, a.spec.resources, a.spec.tmpfs])
    });
    let v = serde_json::json!([main, added.collect::<Vec<_>>()]);
    blake3::hash(v.to_string().as_bytes()).to_hex()[..8].to_string()
}

/// Préfixe de service ou de tâche d'un identifiant d'instance, comparable à
/// [`service_prefix`].
pub fn instance_prefix(id: &str) -> Option<&str> {
    let service = parse_id(id).map(|(prefix, _, _)| prefix);
    service.or_else(|| task_prefix(id))
}

/// De même, pour les seules exécutions de tâches : `{préfixe}-tache-{n}`. Le
/// réconciliateur ne les prend pas pour des instances de service.
pub fn task_prefix(id: &str) -> Option<&str> {
    let (rest, n) = id.rsplit_once('-')?;
    n.parse::<u64>().ok()?;
    rest.strip_suffix("-tache")
}

/// Décompose `{préfixe}-{config}-{n}`.
fn parse_id(id: &str) -> Option<(&str, &str, u64)> {
    let (rest, n) = id.rsplit_once('-')?;
    let (prefix, config) = rest.rsplit_once('-')?;
    let ok = config.len() == 8 && config.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then_some((prefix, config, n.parse().ok()?))
}

/// La boucle de réconciliation.
pub struct Reconciler<D, S, F> {
    driver: D,
    secrets: S,
    fencer: F,
    services: BTreeMap<String, Svc>,
    names: BTreeMap<String, String>,
    events: Vec<String>,
    /// Services à garder arrêtés.
    stopped: BTreeSet<String>,
    /// Services qu'une autre machine sert maintenant.
    partis: BTreeSet<String>,
    departs: BTreeMap<String, Drain>,
    /// Mémoire qui reste à promettre, par équipe ou projet qui a un quota.
    quotas: Vec<(NamespacePath, u64)>,
    endpoints: watch::Sender<BTreeMap<String, Vec<String>>>,
}

impl<D, S, F> std::fmt::Debug for Reconciler<D, S, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconciler")
            .field("services", &self.names)
            .finish_non_exhaustive()
    }
}

impl<D: Driver, S: Secrets, F: Fencer> Reconciler<D, S, F> {
    /// Nouveau réconciliateur, sans instance connue.
    pub fn new(driver: D, secrets: S, fencer: F) -> Self {
        Reconciler {
            driver,
            secrets,
            fencer,
            services: BTreeMap::new(),
            names: BTreeMap::new(),
            events: Vec::new(),
            stopped: BTreeSet::new(),
            partis: BTreeSet::new(),
            departs: BTreeMap::new(),
            quotas: Vec::new(),
            endpoints: watch::Sender::new(BTreeMap::new()),
        }
    }

    /// Instances prêtes par service (`namespace/nom`), pour le proxy et le DNS.
    pub fn endpoints(&self) -> watch::Receiver<BTreeMap<String, Vec<String>>> {
        self.endpoints.subscribe()
    }

    /// État des services, par `namespace/nom`.
    pub fn status(&self) -> BTreeMap<String, ServiceStatus> {
        self.names
            .iter()
            .filter_map(|(prefix, display)| {
                let svc = self.services.get(prefix)?;
                let mut status = svc.status.clone();
                status.echecs = svc.echecs;
                status.instances = svc
                    .instances
                    .iter()
                    .map(|(id, t)| (id.clone(), t.state))
                    .collect();
                Some((display.clone(), status))
            })
            .collect()
    }

    /// Événements survenus depuis le dernier appel, à journaliser.
    pub fn take_events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }

    /// Demande des instances neuves pour un service, comme à une mise à jour :
    /// sans volume, l'ancienne sert jusqu'à ce que la nouvelle soit prête.
    /// Oublie les échecs passés, donc relance tout de suite.
    pub fn restart(&mut self, ns: &NamespacePath, name: &Name) {
        let Some(svc) = self.services.get_mut(&service_prefix(ns, name)) else {
            return;
        };
        svc.failures = 0;
        svc.last_failure = None;
        svc.failed_config = None;
        for t in svc.instances.values_mut() {
            t.replace = true;
        }
    }

    /// Services déclarés mais arrêtés, à la place des précédents.
    pub fn set_stopped(&mut self, services: &BTreeSet<(NamespacePath, Name)>) {
        self.stopped = services
            .iter()
            .map(|(ns, name)| service_prefix(ns, name))
            .collect();
    }

    /// Services qu'une autre machine sert maintenant, à la place des
    /// précédents. Leurs instances d'ici répondent encore le temps que le DNS
    /// et le proxy les oublient.
    pub fn set_partis(&mut self, services: &BTreeSet<(NamespacePath, Name)>) {
        let prefixes = services.iter().map(|(ns, n)| service_prefix(ns, n));
        self.partis = prefixes.collect();
    }

    /// Vrai si ce service, parti ailleurs, doit encore répondre ici.
    fn sursis(&mut self, prefix: &str, now: Duration) -> bool {
        if !self.partis.contains(prefix) {
            return false;
        }
        match self.departs.get(prefix) {
            None => {
                self.departs.insert(prefix.to_owned(), Drain::Asked);
            }
            Some(Drain::Asked) => {
                self.departs.insert(prefix.to_owned(), Drain::Since(now));
            }
            Some(Drain::Since(t)) => return now < *t + DRAIN_PAUSE,
        }
        true
    }

    /// Mémoire qui reste à promettre à chaque équipe ou projet qui a un quota,
    /// à la place des précédentes.
    pub fn set_quotas(&mut self, libres: Vec<(NamespacePath, u64)>) {
        self.quotas = libres;
    }

    /// Mémoire des instances que ce service a en plus de ses copies.
    fn en_plus(&self, prefix: &str, spec: &ServiceSpec) -> u64 {
        let instances = self.services.get(prefix).map(|s| s.instances.values());
        let vivantes = instances.into_iter().flatten();
        let vivantes = vivantes.filter(|t| t.state != InstanceState::Stopped);
        let voulues = match self.stopped.contains(prefix) {
            true => 0,
            false => spec.copies as usize,
        };
        let trop = vivantes.count().saturating_sub(voulues) as u64;
        spec.pod_memory().0.saturating_mul(trop)
    }

    /// Ce service peut-il avoir une instance de plus que ses copies ? Oui si
    /// elle tient dans le quota avec celles des autres, ou si elle est la
    /// seule : une équipe pleine se met à jour, un service après l'autre.
    fn surplus(
        &self,
        prefix: &str,
        spec: &ServiceSpec,
        voisins: &BTreeMap<String, &ServiceSpec>,
    ) -> bool {
        let siens = self.quotas.iter();
        let mut siens = siens.filter(|(ns, _)| spec.namespace.is_within(ns));
        siens.all(|(ns, libre)| {
            let autres = voisins.iter();
            let autres = autres.filter(|(p, s)| *p != prefix && s.namespace.is_within(ns));
            let autres = autres.map(|(p, s)| self.en_plus(p, s));
            let autres = autres.fold(0, u64::saturating_add);
            autres == 0 || autres.saturating_add(spec.pod_memory().0) <= *libre
        })
    }

    /// Reprend les instances qui tournent déjà (redémarrage de Ruche) : elles
    /// ne sont ni recréées ni arrêtées, seulement re-sondées.
    pub async fn adopt(&mut self) -> Result<usize, String> {
        let mut count = 0;
        for id in self.driver.list().await? {
            let Some((prefix, config, n)) = parse_id(&id) else {
                continue;
            };
            let svc = self.services.entry(prefix.to_string()).or_default();
            svc.next_n = svc.next_n.max(n + 1);
            svc.instances.insert(
                id.clone(),
                Tracked {
                    config: config.to_string(),
                    state: InstanceState::Unknown,
                    cpu: Cpu(0),
                    memory: Memory(0),
                    // Pas de grâce de démarrage pour une instance déjà lancée.
                    started: Duration::ZERO,
                    last_probe: None,
                    probe: JoinSet::new(),
                    probe_failures: 0,
                    probe_error: None,
                    served: false,
                    cut: None,
                    stop_requested: false,
                    replace: false,
                    drain: None,
                    spec: None,
                },
            );
            count += 1;
        }
        Ok(count)
    }

    /// Nomme les services voulus et leur fait une place.
    fn connaitre<'a>(&mut self, specs: &'a [ServiceSpec]) -> BTreeMap<String, &'a ServiceSpec> {
        let by_prefix: BTreeMap<String, &ServiceSpec> = specs
            .iter()
            .map(|s| (service_prefix(&s.namespace, &s.name), s))
            .collect();
        for (prefix, spec) in &by_prefix {
            self.names
                .insert(prefix.clone(), format!("{}/{}", spec.namespace, spec.name));
            self.services.entry(prefix.clone()).or_default();
        }
        by_prefix
    }

    /// Après [`Reconciler::adopt`] : publie les instances qui servent déjà,
    /// sans rien lancer. Un passage complet peut tirer une image, et les sites
    /// en marche l'attendraient.
    pub async fn retrouver(&mut self, specs: &[ServiceSpec], now: Duration) {
        for (prefix, spec) in self.connaitre(specs) {
            self.observe(&prefix, Some(spec), now).await;
            if !self.stopped.contains(&prefix)
                && let Some(svc) = self.services.get_mut(&prefix)
            {
                svc.status.ready = serving(svc);
            }
        }
        self.publier();
    }

    fn publier(&self) {
        let eps = self
            .names
            .iter()
            .filter_map(|(p, display)| {
                Some((display.clone(), self.services.get(p)?.status.ready.clone()))
            })
            .collect();
        self.endpoints.send_replace(eps);
    }

    /// Un passage de la boucle.
    pub async fn tick(&mut self, specs: &[ServiceSpec], now: Duration) {
        let by_prefix = self.connaitre(specs);
        let prefixes: Vec<String> = self.services.keys().cloned().collect();
        for prefix in prefixes {
            self.observe(&prefix, by_prefix.get(&prefix).copied(), now)
                .await;
            match by_prefix.get(&prefix) {
                Some(_) if self.stopped.contains(&prefix) => self.halt(&prefix).await,
                Some(spec) => {
                    let surplus = self.surplus(&prefix, spec, &by_prefix);
                    self.reconcile(&prefix, spec, surplus, now).await;
                }
                None if self.sursis(&prefix, now) => {}
                None => {
                    self.retire(&prefix).await;
                }
            }
        }
        self.services
            .retain(|p, s| by_prefix.contains_key(p) || !s.instances.is_empty());
        self.names.retain(|p, _| by_prefix.contains_key(p));
        self.departs
            .retain(|p, _| self.partis.contains(p) && self.services.contains_key(p));
        self.publier();
    }

    async fn observe(&mut self, prefix: &str, spec: Option<&ServiceSpec>, now: Duration) {
        let Some(svc) = self.services.get_mut(prefix) else {
            return;
        };
        let service = self.names.get(prefix).map_or(prefix, String::as_str);
        let ids: Vec<String> = svc.instances.keys().cloned().collect();
        for id in ids {
            let rt = self.driver.status(&id).await;
            let Some(mut t) = svc.instances.remove(&id) else {
                continue;
            };
            match rt {
                RuntimeState::Unknown => t.state = InstanceState::Unknown,
                RuntimeState::Exited => {
                    if t.state != InstanceState::Stopped && !t.stop_requested {
                        svc.fail(now);
                        if svc.never_starts(&t, now) {
                            svc.failed_config = Some(t.config.clone());
                            svc.failures = 0;
                            svc.last_failure = None;
                            self.events.push(format!(
                                "{service} : la nouvelle version s'arrête à chaque lancement, retour à la version précédente"
                            ));
                        }
                    }
                    t.state = InstanceState::Stopped;
                }
                RuntimeState::Running if t.stop_requested => t.state = InstanceState::Stopping,
                RuntimeState::Running => {
                    if matches!(t.state, InstanceState::Unknown | InstanceState::Creating) {
                        t.state = InstanceState::Starting;
                    }
                    // Sonde : celle de la configuration de l'instance, à défaut celle voulue.
                    if let Some(probe_spec) = t.spec.clone().or_else(|| spec.cloned()) {
                        let timing = probe_spec.probe_timing;
                        // Une instance reprise a pu servir : c'est `[probe]` qui la juge.
                        let launching = !t.served && t.spec.is_some();
                        let start = probe_spec.start.as_ref().filter(|_| launching);
                        let interval = match launching {
                            true => timing.interval.min(LAUNCH_INTERVAL),
                            false => timing.interval,
                        };
                        let limit = launch_limit(&probe_spec);
                        let patient = start.is_none();
                        let due = t.last_probe.is_none_or(|p| now >= p + interval);
                        let mut wait = Duration::ZERO;
                        // Muette, mais en attente de son tour : elle peut encore revenir.
                        let judged = t.state == InstanceState::Unhealthy && t.cut.is_none();
                        if !judged && due && t.probe.is_empty() {
                            t.last_probe = Some(now);
                            // Instance reprise : elle servait, et sort du proxy tant
                            // que sa première sonde n'a pas répondu.
                            wait = match (&t.spec, t.state) {
                                (None, InstanceState::Starting) => ADOPTED_WAIT,
                                _ => PROBE_WAIT,
                            };
                            let (probe, timeout) = match start {
                                Some(s) => (s.probe.clone(), s.timeout),
                                None => (probe_spec.probe.clone(), timing.timeout),
                            };
                            let answer = self.driver.probe(&id, &probe, timeout);
                            // La version voulue peut changer avant la réponse.
                            t.probe.spawn(async move {
                                Probed {
                                    result: answer.await,
                                    spec: probe_spec,
                                    probe,
                                }
                            });
                        }
                        let done = tokio::time::timeout(wait, t.probe.join_next()).await;
                        let Ok(Some(res)) = done else {
                            svc.instances.insert(id, t);
                            continue;
                        };
                        let (result, asked) = match res {
                            Ok(p) => (p.result, Some((p.probe, p.spec))),
                            Err(_) => (Err("sonde interrompue".into()), None),
                        };
                        if let (Ok(()), Some((_, probed))) = (&result, &asked) {
                            if let Some(since) = t.cut.take()
                                && t.served
                            {
                                self.events.push(format!(
                                    "{service} : instance {id} répond de nouveau, visiteurs rétablis après {} s, sans relance",
                                    now.saturating_sub(since).as_secs()
                                ));
                            }
                            t.probe_failures = 0;
                            t.served = true;
                            if t.state != InstanceState::Ready {
                                t.state = InstanceState::Ready;
                                svc.failures = 0;
                                svc.last_failure = None;
                                svc.trial = None;
                                svc.last_good
                                    .get_or_insert_with(|| (t.config.clone(), probed.clone()));
                            }
                        } else {
                            t.probe_failures += 1;
                            t.probe_error = asked.map(|(p, _)| p).zip(result.err());
                            let enough = t.probe_failures >= timing.failures.max(1);
                            if launching {
                                if now >= t.started + limit && (enough || !patient) {
                                    svc.echecs += 1;
                                    t.state = InstanceState::Unhealthy;
                                }
                            } else if enough {
                                // Reprise, elle démarrait peut-être encore.
                                let patience = match t.served {
                                    true => timing.restart_after,
                                    false if timing.restart_after.is_zero() => Duration::ZERO,
                                    false => timing.restart_after.max(limit),
                                };
                                let first = t.cut.is_none();
                                let since = *t.cut.get_or_insert(now);
                                if now >= since + patience {
                                    svc.echecs += 1;
                                    t.state = InstanceState::Unhealthy;
                                } else {
                                    t.state = InstanceState::Cut;
                                    if first {
                                        self.events.push(format!(
                                            "{service} : instance {id} ne reçoit plus de visiteurs, relancée dans {} si elle ne répond toujours pas : {}",
                                            words(patience),
                                            probe_failure(&t)
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            svc.instances.insert(id, t);
        }
    }

    async fn reconcile(&mut self, prefix: &str, spec: &ServiceSpec, surplus: bool, now: Duration) {
        // La version retenue pour un retour arrière garde ainsi ses réglages.
        let (values, spec) = match prepare(&self.secrets, spec) {
            Ok(r) => r,
            Err(why) => {
                // Rien n'est arrêté : les instances en place continuent de servir.
                let svc = self.services.get_mut(prefix).expect("service connu");
                svc.status.message = Some(why.message);
                svc.status.problem = why.problem;
                svc.status.ready = serving(svc);
                return;
            }
        };
        let spec = &spec;
        let wanted = pod_hash(spec, &values);
        let svc = self.services.get_mut(prefix).expect("service connu");
        if svc.failed_config.as_ref().is_some_and(|f| *f != wanted) {
            svc.failed_config = None;
        }
        // Relance en échec, et l'ancienne instance est partie à son tour :
        // plus rien ne sert, on réessaie au lieu d'attendre une correction.
        let same = matches!(&svc.last_good, Some((good, _)) if *good == wanted);
        let old_serves = svc
            .instances
            .values()
            .any(|t| t.replace && t.state != InstanceState::Stopped);
        if same && !old_serves {
            svc.failed_config = None;
        }
        // Retour arrière : la dernière version saine redevient la cible.
        let (target_config, target_spec) = match (&svc.failed_config, &svc.last_good) {
            (Some(f), Some((good, good_spec))) if *f == wanted && *good != wanted => {
                let mut s = good_spec.clone();
                s.resources = spec.resources;
                (good.clone(), s)
            }
            _ => (wanted.clone(), spec.clone()),
        };
        let desired = Desired {
            config: target_config.clone(),
            cpu: spec.resources.cpu,
            memory: spec.resources.memory,
            stateful: spec.is_stateful(),
            copies: spec.copies,
            grace: STOP_GRACE,
            has_rollback: svc
                .last_good
                .as_ref()
                .is_some_and(|(g, _)| *g != target_config),
            surplus,
        };
        let actual: Vec<Instance> = svc
            .instances
            .iter()
            .map(|(id, t)| Instance {
                id: id.clone(),
                // Une instance à remplacer ne compte plus pour la version voulue.
                config: if t.replace {
                    String::new()
                } else {
                    t.config.clone()
                },
                state: t.state,
                draining: t.drain.is_some(),
                cpu: t.cpu,
                memory: t.memory,
            })
            .collect();
        let failed = svc.failed_config.clone().filter(|f| *f == target_config);
        let mut actions = plan(&desired, &actual, svc.backoff_left(now), failed.as_deref());
        // Avec un volume, l'ancienne instance s'arrête avant que la nouvelle démarre.
        let live = || {
            let all = actual.iter();
            all.filter(|i| i.state != InstanceState::Stopped)
        };
        let swap = desired.stateful
            && failed.is_none()
            && live().next().is_some()
            && live().all(|i| i.config != target_config);
        // Tant que la version voulue est celle qui a échoué, on le dit.
        svc.status.message = (svc.failed_config.as_deref() == Some(wanted.as_str()))
            .then(|| "mise à jour en échec : la version précédente reste en service".to_string());
        svc.status.problem = svc.status.message.is_some();
        let target_values = if target_config == wanted {
            values
        } else {
            resolve(&self.secrets, &target_spec).unwrap_or_default()
        };
        let create = |a: &Action| matches!(a, Action::Create { .. });
        let stop = |a: &Action| matches!(a, Action::Stop { .. });
        if (actions.iter().any(create) || swap && actions.iter().any(stop))
            && let Err(why) = self
                .image(prefix, &target_config, &target_spec, &target_values, now)
                .await
        {
            // Rien ne s'arrête pour une image qui n'est pas encore là.
            actions.retain(|a| match a {
                Action::Create { .. } => false,
                Action::Stop { .. } | Action::Wait { .. } => !swap,
                _ => true,
            });
            let svc = self.services.get_mut(prefix).expect("service connu");
            match why {
                Some(raison) => svc.status.failed(raison),
                None => self.message(prefix, "téléchargement de l'image".into()),
            }
        }
        for a in actions {
            self.execute(prefix, a, &target_spec, &target_values, now)
                .await;
        }
        let fallen = self
            .tend(prefix, &target_config, &target_values.added)
            .await;
        let svc = self.services.get_mut(prefix).expect("service connu");
        if svc.status.message.is_none()
            && let Some(e) = fallen
        {
            svc.status.failed(e);
        }
        svc.status.ready = serving(svc);
        let current = |t: &Tracked| t.config == target_config && !t.replace;
        let live = || {
            let all = svc.instances.values();
            all.filter(|t| t.state != InstanceState::Stopped)
        };
        // Une version n'est bonne qu'avec toutes ses copies, et elles seules.
        if svc.status.ready.len() >= spec.copies as usize && live().all(current) {
            svc.last_good = Some((target_config, target_spec));
        }
        let cut = |t: &&Tracked| t.state == InstanceState::Cut && !t.replace;
        if svc.status.message.is_none()
            && svc.status.ready.is_empty()
            && let Some(t) = svc.instances.values().find(cut)
        {
            let msg = format!("ne répond plus, visiteurs écartés : {}", probe_failure(t));
            svc.status.failed(msg);
        }
    }

    /// L'image de cette version est-elle sur ce nœud ? Sinon, pourquoi ; rien
    /// tant qu'elle arrive.
    async fn image(
        &mut self,
        prefix: &str,
        config: &str,
        spec: &ServiceSpec,
        values: &Resolved,
        now: Duration,
    ) -> Result<(), Option<String>> {
        let svc = self.services.get_mut(prefix).expect("service connu");
        let avant = svc.image.take().filter(|i| i.config == config);
        if let Some(i) = &avant
            && now < i.dernier + restart_delay(i.essais)
        {
            let raison = i.raison.clone();
            svc.image = avant;
            return Err(Some(raison));
        }
        let pret = self.driver.prepare(spec, &values.added).await;
        let svc = self.services.get_mut(prefix).expect("service connu");
        match pret {
            Ok(true) => Ok(()),
            Ok(false) => {
                svc.image = avant;
                Err(None)
            }
            Err(e) => {
                let raison = format!("image non téléchargée : {e}");
                svc.echecs += 1;
                svc.image = Some(ImageAbsente {
                    config: config.to_owned(),
                    raison: raison.clone(),
                    essais: avant.map_or(1, |i| i.essais.saturating_add(1)),
                    dernier: now,
                });
                Err(Some(raison))
            }
        }
    }

    /// Veille sur les conteneurs ajoutés des instances de cette version. Ceux
    /// d'une autre version partiront avec elle.
    async fn tend(&mut self, prefix: &str, config: &str, added: &[Added]) -> Option<String> {
        if added.is_empty() {
            return None;
        }
        let up = |t: &Tracked| {
            let gone = [
                InstanceState::Stopped,
                InstanceState::Stopping,
                InstanceState::Unknown,
            ];
            t.config == config && !t.stop_requested && !gone.contains(&t.state)
        };
        let all = self.services.get(prefix)?.instances.iter();
        let ids: Vec<String> = all
            .filter(|(_, t)| up(t))
            .map(|(id, _)| id.clone())
            .collect();
        let mut fallen = None;
        for id in ids {
            if let Err(e) = self.driver.tend(&id, added).await {
                fallen = Some(e);
            }
        }
        fallen
    }

    async fn execute(
        &mut self,
        prefix: &str,
        action: Action,
        spec: &ServiceSpec,
        values: &Resolved,
        now: Duration,
    ) {
        match action {
            Action::Create { config } => {
                let epoch = if spec.is_stateful() {
                    match self.fencer.acquire(spec).await {
                        Ok(e) => Some(e),
                        Err(e) => {
                            if let Some(svc) = self.services.get_mut(prefix) {
                                svc.status.failed(format!("jeton d'isolement refusé : {e}"));
                            }
                            return;
                        }
                    }
                } else {
                    None
                };
                let svc = self.services.get_mut(prefix).expect("service connu");
                let id = format!("{prefix}-{config}-{}", svc.next_n);
                svc.next_n += 1;
                match self
                    .driver
                    .create(&id, spec, &values.env, &values.files, &values.added, epoch)
                    .await
                {
                    Ok(()) => {
                        let svc = self.services.get_mut(prefix).expect("service connu");
                        if svc.trial.as_ref().is_none_or(|(c, _)| *c != config) {
                            svc.trial = Some((config.clone(), now));
                        }
                        svc.instances.insert(
                            id,
                            Tracked {
                                config,
                                state: InstanceState::Creating,
                                cpu: spec.resources.cpu,
                                memory: spec.resources.memory,
                                started: now,
                                last_probe: None,
                                probe: JoinSet::new(),
                                probe_failures: 0,
                                probe_error: None,
                                served: false,
                                cut: None,
                                stop_requested: false,
                                replace: false,
                                drain: None,
                                spec: Some(spec.clone()),
                            },
                        );
                    }
                    Err(e) => {
                        let svc = self.services.get_mut(prefix).expect("service connu");
                        svc.fail(now);
                        // L'erreur nomme souvent déjà l'instance.
                        svc.status.failed(match e.contains(id.as_str()) {
                            true => format!("création en échec : {e}"),
                            false => format!("création de {id} en échec : {e}"),
                        });
                    }
                }
            }
            Action::Retire { id, grace } => {
                let svc = self.services.get_mut(prefix).expect("service connu");
                let Some(t) = svc.instances.get_mut(&id) else {
                    return;
                };
                match t.drain {
                    None => t.drain = Some(Drain::Asked),
                    Some(Drain::Asked) => t.drain = Some(Drain::Since(now)),
                    Some(Drain::Since(d)) if now < d + DRAIN_PAUSE => {}
                    Some(Drain::Since(_)) => self.stop(prefix, id, grace, now).await,
                }
            }
            Action::Stop { id, grace } => self.stop(prefix, id, grace, now).await,
            Action::Resize { id, cpu, memory } => {
                let res = self.driver.resize(&id, cpu, memory).await;
                let svc = self.services.get_mut(prefix).expect("service connu");
                match res {
                    Ok(()) => {
                        if let Some(t) = svc.instances.get_mut(&id) {
                            t.cpu = cpu;
                            t.memory = memory;
                        }
                    }
                    Err(e) => svc
                        .status
                        .failed(format!("redimensionnement de {id} refusé : {e}")),
                }
            }
            Action::Forget { id } => {
                if self.driver.remove(&id).await.is_ok() {
                    self.services
                        .get_mut(prefix)
                        .expect("service connu")
                        .instances
                        .remove(&id);
                }
            }
            Action::RolloutFailed { config } => {
                let svc = self.services.get_mut(prefix).expect("service connu");
                svc.failed_config = Some(config);
                svc.status
                    .failed("mise à jour en échec : la version précédente reste en service".into());
            }
            Action::Wait { reason } => self.message(prefix, reason),
        }
    }

    async fn stop(&mut self, prefix: &str, id: String, grace: Duration, now: Duration) {
        let res = self.driver.stop(&id, grace).await;
        let svc = self.services.get_mut(prefix).expect("service connu");
        match res {
            Ok(()) => {
                // Une relance ratée garde l'instance qu'elle devait remplacer.
                let kept = svc
                    .instances
                    .iter()
                    .any(|(i, t)| *i != id && t.replace && t.state == InstanceState::Ready);
                if let Some(t) = svc.instances.get_mut(&id) {
                    if t.state == InstanceState::Unhealthy {
                        svc.failures = svc.failures.saturating_add(1);
                        svc.last_failure = Some(now);
                        let next = if svc.failed_config.as_ref() != Some(&t.config) {
                            "arrêtée pour être remplacée"
                        } else if kept {
                            "arrêtée, l'instance précédente reste en service"
                        } else {
                            "arrêtée, retour à la version précédente"
                        };
                        let service = self.names.get(prefix).map_or(prefix, String::as_str);
                        self.events.push(unhealthy_event(service, &id, t, next));
                    }
                    t.stop_requested = true;
                    t.state = InstanceState::Stopping;
                }
            }
            Err(e) => svc.status.failed(format!("arrêt de {id} en échec : {e}")),
        }
    }

    fn message(&mut self, prefix: &str, msg: String) {
        if let Some(svc) = self.services.get_mut(prefix)
            && svc.status.message.is_none()
        {
            svc.status.message = Some(msg);
        }
    }

    /// Arrête un service encore déclaré. Relancé, il ne paiera pas ses
    /// échecs passés.
    async fn halt(&mut self, prefix: &str) {
        let failed = self.retire(prefix).await;
        let svc = self.services.get_mut(prefix).expect("service connu");
        svc.failures = 0;
        svc.last_failure = None;
        svc.failed_config = None;
        svc.status = ServiceStatus::default();
        if let Some(e) = failed {
            svc.status.failed(e);
        }
    }

    /// Arrête puis nettoie toutes les instances. Renvoie le dernier échec.
    async fn retire(&mut self, prefix: &str) -> Option<String> {
        let svc = self.services.get(prefix)?;
        let mut failed = None;
        let todo: Vec<(String, InstanceState)> = svc
            .instances
            .iter()
            .map(|(id, t)| (id.clone(), t.state))
            .collect();
        for (id, state) in todo {
            match state {
                InstanceState::Stopped => {
                    if self.driver.remove(&id).await.is_ok()
                        && let Some(s) = self.services.get_mut(prefix)
                    {
                        s.instances.remove(&id);
                    }
                }
                InstanceState::Stopping | InstanceState::Unknown => {}
                _ => match self.driver.stop(&id, STOP_GRACE).await {
                    Ok(()) => {
                        if let Some(t) = self
                            .services
                            .get_mut(prefix)
                            .and_then(|s| s.instances.get_mut(&id))
                        {
                            t.stop_requested = true;
                            t.state = InstanceState::Stopping;
                        }
                    }
                    Err(e) => failed = Some(format!("arrêt de {id} en échec : {e}")),
                },
            }
        }
        failed
    }
}

/// Temps laissé à une version pour être prête : `max` de `[demarrage]`, ou
/// `start_period` puis les échecs admis.
fn launch_limit(spec: &ServiceSpec) -> Duration {
    let t = spec.probe_timing;
    match &spec.start {
        Some(s) => s.max,
        None => t.start_period + t.interval.saturating_mul(t.failures.max(1)),
    }
}

/// `5 min`, `90 s`.
fn words(d: Duration) -> String {
    match d.as_secs() {
        s if s >= 60 && s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

/// Phrase de journal pour une instance arrêtée parce que sa sonde échoue.
fn unhealthy_event(service: &str, id: &str, t: &Tracked, next: &str) -> String {
    format!(
        "{service} : instance {id} malsaine, {next} : {}",
        probe_failure(t)
    )
}

/// Quelle sonde échoue, combien de fois, et pourquoi.
fn probe_failure(t: &Tracked) -> String {
    let (probe, why) = match &t.probe_error {
        // Sans la partie `?…`, qui peut porter un jeton.
        Some((Probe::Http { path, port }, why)) => {
            let path = path.split('?').next().unwrap_or_default();
            let probe = format!("sonde HTTP {} (port {port})", path.escape_debug());
            (probe, why.as_str())
        }
        Some((Probe::Tcp { port }, why)) => (format!("sonde TCP (port {port})"), why.as_str()),
        Some((Probe::Exec { .. }, why)) => ("sonde « exec »".into(), why.as_str()),
        None => ("sonde".into(), "sonde interrompue"),
    };
    format!(
        "{probe} en échec {} fois de suite, dernière erreur : {why}",
        t.probe_failures,
    )
}

/// Instances à annoncer. Une instance en retrait y revient si aucune autre
/// n'est prête : celle qui la remplaçait est tombée.
fn serving(svc: &mut Svc) -> Vec<String> {
    let ready = |t: &Tracked| t.state == InstanceState::Ready;
    if !svc
        .instances
        .values()
        .any(|t| ready(t) && t.drain.is_none())
    {
        for t in svc.instances.values_mut() {
            t.drain = None;
        }
    }
    svc.instances
        .iter()
        .filter(|(_, t)| ready(t) && t.drain.is_none())
        .map(|(id, _)| id.clone())
        .collect()
}
