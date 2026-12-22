//! Boucle de réconciliation : observe le runtime, sonde, planifie et agit.
//!
//! Le temps est passé explicitement à [`Reconciler::tick`] (durée depuis le
//! démarrage du démon), ce qui rend la boucle testable sans horloge réelle.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use ruche_config::{EnvValue, Probe, ServiceSpec};
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use tokio::sync::watch;

use crate::plan::{Action, Desired, Instance, InstanceState, plan, restart_delay};

/// Délai d'arrêt propre par défaut.
pub const STOP_GRACE: Duration = Duration::from_secs(10);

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
    /// Crée et démarre une instance. `epoch` : jeton d'isolement des volumes.
    fn create(
        &self,
        id: &str,
        spec: &ServiceSpec,
        env: &[(String, String)],
        epoch: Option<u64>,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// État d'une instance.
    fn status(&self, id: &str) -> impl Future<Output = RuntimeState> + Send;
    /// Demande l'arrêt.
    fn stop(&self, id: &str, grace: Duration) -> impl Future<Output = Result<(), String>> + Send;
    /// Redimensionne à chaud.
    fn resize(
        &self,
        id: &str,
        cpu: Cpu,
        memory: Memory,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// Nettoie une instance arrêtée.
    fn remove(&self, id: &str) -> impl Future<Output = Result<(), String>> + Send;
    /// Exécute une sonde ; en échec, renvoie la raison en clair (journalisée :
    /// ni secret ni contenu renvoyé par le service).
    fn probe(&self, id: &str, probe: &Probe) -> impl Future<Output = Result<(), String>> + Send;
}

/// Erreur de résolution d'un secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    /// Ruche est verrouillé : les secrets ne sont pas lisibles.
    Locked,
    /// Secret absent.
    Missing,
}

/// Lecture des secrets.
pub trait Secrets {
    /// Valeur du secret `name` du namespace `ns`.
    fn resolve(&self, ns: &NamespacePath, name: &Name) -> Result<String, SecretError>;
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
}

#[derive(Debug, Clone)]
struct Tracked {
    config: String,
    state: InstanceState,
    cpu: Cpu,
    memory: Memory,
    started: Duration,
    last_probe: Option<Duration>,
    probe_failures: u32,
    /// Raison du dernier échec de sonde compté.
    probe_error: Option<String>,
    stop_requested: bool,
    spec: Option<ServiceSpec>,
}

#[derive(Debug, Default)]
struct Svc {
    instances: BTreeMap<String, Tracked>,
    next_n: u64,
    failures: u32,
    last_failure: Option<Duration>,
    failed_config: Option<String>,
    last_good: Option<(String, ServiceSpec)>,
    status: ServiceStatus,
}

impl Svc {
    fn fail(&mut self, now: Duration) {
        self.failures = self.failures.saturating_add(1);
        self.last_failure = Some(now);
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
/// changent à chaud. Inclut les valeurs résolues des secrets.
pub fn config_hash(spec: &ServiceSpec, env: &[(String, String)]) -> String {
    let v = serde_json::json!({
        "image": spec.image,
        "probe": spec.probe,
        "probe_timing": spec.probe_timing,
        "volumes": spec.volumes,
        "ports": spec.ports,
        "env": env,
    });
    blake3::hash(v.to_string().as_bytes()).to_hex()[..8].to_string()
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
                Some((display.clone(), self.services.get(prefix)?.status.clone()))
            })
            .collect()
    }

    /// Événements survenus depuis le dernier appel, à journaliser.
    pub fn take_events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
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
                    probe_failures: 0,
                    probe_error: None,
                    stop_requested: false,
                    spec: None,
                },
            );
            count += 1;
        }
        Ok(count)
    }

    /// Un passage de la boucle.
    pub async fn tick(&mut self, specs: &[ServiceSpec], now: Duration) {
        let by_prefix: BTreeMap<String, &ServiceSpec> = specs
            .iter()
            .map(|s| (service_prefix(&s.namespace, &s.name), s))
            .collect();
        for (prefix, spec) in &by_prefix {
            self.names
                .insert(prefix.clone(), format!("{}/{}", spec.namespace, spec.name));
            self.services.entry(prefix.clone()).or_default();
        }
        let prefixes: Vec<String> = self.services.keys().cloned().collect();
        for prefix in prefixes {
            self.observe(&prefix, by_prefix.get(&prefix).copied(), now)
                .await;
            match by_prefix.get(&prefix) {
                Some(spec) => self.reconcile(&prefix, spec, now).await,
                None => self.retire(&prefix).await,
            }
        }
        self.services
            .retain(|p, s| by_prefix.contains_key(p) || !s.instances.is_empty());
        self.names.retain(|p, _| by_prefix.contains_key(p));
        let eps = self
            .names
            .iter()
            .filter_map(|(p, display)| {
                Some((display.clone(), self.services.get(p)?.status.ready.clone()))
            })
            .collect();
        self.endpoints.send_replace(eps);
    }

    async fn observe(&mut self, prefix: &str, spec: Option<&ServiceSpec>, now: Duration) {
        let Some(svc) = self.services.get_mut(prefix) else {
            return;
        };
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
                        let due = t.last_probe.is_none_or(|p| now >= p + timing.interval);
                        if t.state != InstanceState::Unhealthy && due {
                            t.last_probe = Some(now);
                            let res = tokio::time::timeout(
                                timing.timeout,
                                self.driver.probe(&id, &probe_spec.probe),
                            )
                            .await
                            .unwrap_or_else(|_| Err(crate::probe::timed_out(timing.timeout)));
                            let failure = res.err();
                            if failure.is_none() {
                                t.probe_failures = 0;
                                if t.state != InstanceState::Ready {
                                    t.state = InstanceState::Ready;
                                    svc.failures = 0;
                                    svc.last_failure = None;
                                    svc.last_good = Some((t.config.clone(), probe_spec));
                                }
                            } else if t.state == InstanceState::Ready
                                || now >= t.started + timing.start_period
                            {
                                t.probe_failures += 1;
                                t.probe_error = failure;
                                if t.probe_failures >= timing.failures.max(1) {
                                    t.state = InstanceState::Unhealthy;
                                }
                            }
                        }
                    }
                }
            }
            svc.instances.insert(id, t);
        }
    }

    fn resolve_env(&self, spec: &ServiceSpec) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::with_capacity(spec.env.len());
        for (k, v) in &spec.env {
            let val = match v {
                EnvValue::Plain(s) => s.clone(),
                EnvValue::Secret(name) => match self.secrets.resolve(&spec.namespace, name) {
                    Ok(s) => s,
                    Err(SecretError::Locked) => {
                        return Err("en attente : ruche verrouillé (lancez `ruche unlock`)".into());
                    }
                    Err(SecretError::Missing) => {
                        return Err(format!("en attente : secret « {name} » absent"));
                    }
                },
            };
            out.push((k.clone(), val));
        }
        Ok(out)
    }

    async fn reconcile(&mut self, prefix: &str, spec: &ServiceSpec, now: Duration) {
        let env = match self.resolve_env(spec) {
            Ok(e) => e,
            Err(msg) => {
                // Rien n'est arrêté : les instances en place continuent de servir.
                let svc = self.services.get_mut(prefix).expect("service connu");
                svc.status.message = Some(msg);
                svc.status.ready = ready_ids(svc);
                return;
            }
        };
        let wanted = config_hash(spec, &env);
        let svc = self.services.get_mut(prefix).expect("service connu");
        if svc.failed_config.as_ref().is_some_and(|f| *f != wanted) {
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
            grace: STOP_GRACE,
            has_rollback: svc
                .last_good
                .as_ref()
                .is_some_and(|(g, _)| *g != target_config),
        };
        let actual: Vec<Instance> = svc
            .instances
            .iter()
            .map(|(id, t)| Instance {
                id: id.clone(),
                config: t.config.clone(),
                state: t.state,
                cpu: t.cpu,
                memory: t.memory,
            })
            .collect();
        let failed = svc.failed_config.clone().filter(|f| *f == target_config);
        let actions = plan(&desired, &actual, svc.backoff_left(now), failed.as_deref());
        // Tant que la version voulue est celle qui a échoué, on le dit.
        svc.status.message = (svc.failed_config.as_deref() == Some(wanted.as_str())).then(|| {
            "mise à jour en échec (sonde) : la version précédente reste en service".to_string()
        });
        let target_env = if target_config == wanted {
            env
        } else {
            self.resolve_env(&target_spec).unwrap_or_default()
        };
        for a in actions {
            self.execute(prefix, a, &target_spec, &target_env, now)
                .await;
        }
        let svc = self.services.get_mut(prefix).expect("service connu");
        svc.status.ready = ready_ids(svc);
    }

    async fn execute(
        &mut self,
        prefix: &str,
        action: Action,
        spec: &ServiceSpec,
        env: &[(String, String)],
        now: Duration,
    ) {
        match action {
            Action::Create { config } => {
                let epoch = if spec.is_stateful() {
                    match self.fencer.acquire(spec).await {
                        Ok(e) => Some(e),
                        Err(e) => {
                            self.message(prefix, format!("jeton d'isolement refusé : {e}"));
                            return;
                        }
                    }
                } else {
                    None
                };
                let svc = self.services.get_mut(prefix).expect("service connu");
                let id = format!("{prefix}-{config}-{}", svc.next_n);
                svc.next_n += 1;
                match self.driver.create(&id, spec, env, epoch).await {
                    Ok(()) => {
                        let svc = self.services.get_mut(prefix).expect("service connu");
                        svc.instances.insert(
                            id,
                            Tracked {
                                config,
                                state: InstanceState::Creating,
                                cpu: spec.resources.cpu,
                                memory: spec.resources.memory,
                                started: now,
                                last_probe: None,
                                probe_failures: 0,
                                probe_error: None,
                                stop_requested: false,
                                spec: Some(spec.clone()),
                            },
                        );
                    }
                    Err(e) => {
                        let svc = self.services.get_mut(prefix).expect("service connu");
                        svc.fail(now);
                        svc.status.message = Some(format!("création de {id} en échec : {e}"));
                    }
                }
            }
            Action::Stop { id, grace } => {
                let res = self.driver.stop(&id, grace).await;
                let svc = self.services.get_mut(prefix).expect("service connu");
                match res {
                    Ok(()) => {
                        if let Some(t) = svc.instances.get_mut(&id) {
                            if t.state == InstanceState::Unhealthy {
                                svc.failures = svc.failures.saturating_add(1);
                                svc.last_failure = Some(now);
                                let rollback = svc.failed_config.as_ref() == Some(&t.config);
                                let service = self.names.get(prefix).map_or(prefix, String::as_str);
                                self.events.push(unhealthy_event(service, &id, t, rollback));
                            }
                            t.stop_requested = true;
                            t.state = InstanceState::Stopping;
                        }
                    }
                    Err(e) => svc.status.message = Some(format!("arrêt de {id} en échec : {e}")),
                }
            }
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
                    Err(e) => {
                        svc.status.message = Some(format!("redimensionnement de {id} refusé : {e}"))
                    }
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
                svc.status.message = Some(
                    "mise à jour en échec (sonde) : la version précédente reste en service".into(),
                );
            }
            Action::Wait { reason } => self.message(prefix, reason),
        }
    }

    fn message(&mut self, prefix: &str, msg: String) {
        if let Some(svc) = self.services.get_mut(prefix)
            && svc.status.message.is_none()
        {
            svc.status.message = Some(msg);
        }
    }

    async fn retire(&mut self, prefix: &str) {
        let Some(svc) = self.services.get(prefix) else {
            return;
        };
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
                _ => {
                    if self.driver.stop(&id, STOP_GRACE).await.is_ok()
                        && let Some(t) = self
                            .services
                            .get_mut(prefix)
                            .and_then(|s| s.instances.get_mut(&id))
                    {
                        t.stop_requested = true;
                        t.state = InstanceState::Stopping;
                    }
                }
            }
        }
    }
}

/// Phrase de journal pour une instance arrêtée parce que sa sonde échoue.
fn unhealthy_event(service: &str, id: &str, t: &Tracked, rollback: bool) -> String {
    let next = if rollback {
        "arrêtée, retour à la version précédente"
    } else {
        "arrêtée pour être remplacée"
    };
    let probe = match t.spec.as_ref().map(|s| &s.probe) {
        // Sans la partie `?…`, qui peut porter un jeton.
        Some(Probe::Http { path, port }) => {
            let path = path.split('?').next().unwrap_or_default();
            format!("sonde HTTP {} (port {port})", path.escape_debug())
        }
        Some(Probe::Tcp { port }) => format!("sonde TCP (port {port})"),
        Some(Probe::Exec { .. }) => "sonde « exec »".into(),
        // Instance reprise au redémarrage de Ruche : configuration d'origine inconnue.
        None => "sonde".into(),
    };
    format!(
        "{service} : instance {id} malsaine, {next} : {probe} en échec {} fois de suite, dernière erreur : {}",
        t.probe_failures,
        t.probe_error.as_deref().unwrap_or("inconnue"),
    )
}

fn ready_ids(svc: &Svc) -> Vec<String> {
    svc.instances
        .iter()
        .filter(|(_, t)| t.state == InstanceState::Ready)
        .map(|(id, _)| id.clone())
        .collect()
}
