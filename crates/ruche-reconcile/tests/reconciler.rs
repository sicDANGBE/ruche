use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ruche_config::{
    ConfigSpec, EnvValue, ImageRef, Probe, ProbeTiming, Resources, ServiceSpec, SideSpec,
    VolumeSpec,
};
use ruche_core::{Cpu, Memory, Name, NamespacePath};
use ruche_reconcile::{
    Added, DRAIN_PAUSE, Driver, Fencer, ProbeFuture, Reconciler, RuntimeState, SecretError,
    Secrets, service_prefix,
};

const MIB: u64 = 1024 * 1024;

#[derive(Default)]
struct World {
    running: BTreeMap<String, RuntimeState>,
    unhealthy: BTreeSet<String>,
    /// Temps de réponse des sondes, par morceau d'identifiant.
    slow: BTreeMap<String, Duration>,
    log: Vec<String>,
    /// Instances créées et leur image.
    created: Vec<(String, String)>,
    resized: Vec<(String, Cpu, Memory)>,
    epoch: u64,
    /// Conteneurs ajoutés tombés, par morceau d'identifiant d'instance.
    fallen: BTreeMap<String, String>,
    /// Panne à l'arrêt.
    stuck: bool,
    /// Images qui arrivent encore (`None`), ou en échec, par empreinte.
    images: BTreeMap<String, Option<String>>,
    /// Images demandées.
    asked: usize,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<World>>);

impl Fake {
    fn w(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }
    fn running(&self) -> Vec<String> {
        self.w()
            .running
            .iter()
            .filter(|(_, s)| **s == RuntimeState::Running)
            .map(|(i, _)| i.clone())
            .collect()
    }
    fn crash(&self, id: &str) {
        self.w().running.insert(id.into(), RuntimeState::Exited);
    }
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.w().log)
    }
}

impl Driver for Fake {
    async fn list(&self) -> Result<Vec<String>, String> {
        Ok(self.w().running.keys().cloned().collect())
    }
    async fn prepare(&self, spec: &ServiceSpec, _: &[Added]) -> Result<bool, String> {
        let mut w = self.w();
        w.asked += 1;
        match w.images.get(&spec.image.digest) {
            None => Ok(true),
            Some(None) => Ok(false),
            Some(Some(e)) => Err(e.clone()),
        }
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
        let mut w = self.w();
        w.created.push((id.into(), spec.image.digest.clone()));
        w.log
            .push(format!("create {id} epoch={epoch:?} env={env:?}"));
        if !files.is_empty() {
            w.log.push(format!("files {files:?}"));
        }
        for a in added {
            w.log.push(format!(
                "avec {} env={:?} files={:?}",
                a.name, a.env, a.files
            ));
        }
        w.running.insert(id.into(), RuntimeState::Running);
        Ok(())
    }
    async fn status(&self, id: &str) -> RuntimeState {
        self.w()
            .running
            .get(id)
            .copied()
            .unwrap_or(RuntimeState::Exited)
    }
    async fn stop(&self, id: &str, grace: Duration) -> Result<(), String> {
        let mut w = self.w();
        if w.stuck {
            return Err("panne".into());
        }
        w.log.push(format!("stop {id} grace={}", grace.as_secs()));
        w.running.insert(id.into(), RuntimeState::Exited);
        Ok(())
    }
    async fn tend(&self, id: &str, added: &[Added]) -> Result<(), String> {
        let mut w = self.w();
        w.log.push(format!("veille {id} {}", added.len()));
        let hit = w.fallen.iter().find(|(k, _)| id.contains(k.as_str()));
        hit.map_or(Ok(()), |(_, name)| {
            Err(format!("conteneur `{name}` arrêté"))
        })
    }
    async fn resize(&self, id: &str, cpu: Cpu, memory: Memory) -> Result<(), String> {
        self.w().resized.push((id.into(), cpu, memory));
        Ok(())
    }
    async fn remove(&self, id: &str) -> Result<(), String> {
        self.w().running.remove(id);
        Ok(())
    }
    fn probe(&self, id: &str, probe: &Probe, timeout: Duration) -> ProbeFuture {
        let ok = match probe {
            Probe::Exec { cmd } => cmd.first().is_some_and(|c| c == "true"),
            _ => !self.w().unhealthy.iter().any(|u| id.contains(u.as_str())),
        };
        let slow = self
            .w()
            .slow
            .iter()
            .find(|(k, _)| id.contains(k.as_str()))
            .map(|(_, d)| *d);
        Box::pin(async move {
            let res = ok
                .then_some(())
                .ok_or_else(|| "réponse HTTP 503".to_string());
            let Some(d) = slow else { return res };
            tokio::time::timeout(timeout, tokio::time::sleep(d))
                .await
                .map_err(|_| "trop lent".to_string())?;
            res
        })
    }
}

impl Fencer for Fake {
    async fn acquire(&self, _s: &ServiceSpec) -> Result<u64, String> {
        let mut w = self.w();
        w.epoch += 1;
        let e = w.epoch;
        w.log.push(format!("fence {e}"));
        Ok(e)
    }
}

#[derive(Clone, Default)]
struct Vault(
    Arc<Mutex<Option<BTreeMap<String, String>>>>,
    Arc<Mutex<Option<ConfigSpec>>>,
);

impl Secrets for Vault {
    fn resolve(&self, _ns: &NamespacePath, name: &Name) -> Result<String, SecretError> {
        let g = self.0.lock().unwrap();
        let m = g.as_ref().ok_or(SecretError::Locked)?;
        m.get(name.as_str()).cloned().ok_or(SecretError::Missing)
    }
    fn config(&self, _ns: &NamespacePath, name: &Name) -> Option<ConfigSpec> {
        let c = self.1.lock().unwrap();
        c.clone().filter(|c| c.name == *name)
    }
}

fn svc(name: &str, tag: &str) -> ServiceSpec {
    ServiceSpec {
        name: Name::from_str(name).unwrap(),
        namespace: NamespacePath::from_str("equipe").unwrap(),
        image: ImageRef {
            reference: format!("acme/app@sha256:{tag}"),
            registry: "docker.io".into(),
            repository: "acme/app".into(),
            digest: format!("sha256:{tag}"),
        },
        resources: Resources {
            cpu: Cpu(500),
            memory: Memory(256 * MIB),
        },
        probe: Probe::Tcp { port: 80 },
        probe_timing: ProbeTiming {
            interval: Duration::ZERO,
            timeout: Duration::from_secs(1),
            failures: 3,
            start_period: Duration::from_secs(60),
            restart_after: Duration::from_secs(300),
        },
        env: BTreeMap::new(),
        volumes: BTreeMap::new(),
        tmpfs: vec![],
        tmpfs_sizes: BTreeMap::new(),
        ports: vec![80],
        export: false,
        secret_files: BTreeMap::new(),
        trace: false,
        image_exceptions: vec![],
        command: None,
        args: None,
        load: None,
        genre: None,
        sauvegarde: None,
        node: None,
        ailleurs: false,
        configs: BTreeMap::new(),
        env_from: vec![],
        start: None,
        copies: 1,
        containers: BTreeMap::new(),
        config_files: BTreeMap::new(),
    }
}

fn stateful(name: &str, tag: &str) -> ServiceSpec {
    let mut s = svc(name, tag);
    s.volumes.insert(
        Name::from_str("data").unwrap(),
        VolumeSpec {
            path: "/data".into(),
            size: None,
            ephemere: false,
        },
    );
    s
}

fn new(f: &Fake, v: &Vault) -> Reconciler<Fake, Vault, Fake> {
    Reconciler::new(f.clone(), v.clone(), f.clone())
}

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[tokio::test]
async fn creates_missing_instance_and_publishes_ready() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let eps = r.endpoints();
    let specs = [svc("web", "a")];
    r.tick(&specs, s(0)).await;
    assert_eq!(f.running().len(), 1);
    assert!(
        eps.borrow()["equipe/web"].is_empty(),
        "pas prêt avant la sonde"
    );
    r.tick(&specs, s(1)).await;
    assert_eq!(eps.borrow()["equipe/web"], f.running());
    r.tick(&specs, s(2)).await;
    assert_eq!(f.running().len(), 1, "pas de doublon");
}

#[tokio::test]
async fn restart_backoff_1_2_4() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [svc("web", "a")];
    r.tick(&specs, s(0)).await;
    let first = f.running()[0].clone();
    f.crash(&first);
    r.tick(&specs, s(10)).await;
    assert!(f.running().is_empty(), "1er échec : attente de 1 s");
    assert!(
        r.status()["equipe/web"]
            .message
            .as_deref()
            .unwrap()
            .contains("redémarrage")
    );
    r.tick(&specs, s(11)).await;
    let second = f.running()[0].clone();
    f.crash(&second);
    r.tick(&specs, s(12)).await;
    r.tick(&specs, s(13)).await;
    assert!(f.running().is_empty(), "2e échec : attente de 2 s");
    r.tick(&specs, s(14)).await;
    assert_eq!(f.running().len(), 1);
}

#[tokio::test]
async fn unknown_is_never_stopped() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    let id = f.running()[0].clone();
    f.w().running.insert(id.clone(), RuntimeState::Unknown);
    f.log();
    r.tick(&[svc("web", "b")], s(1)).await;
    r.tick(&[], s(2)).await;
    assert!(
        f.log().is_empty(),
        "ni arrêt ni création tant que l'état est inconnu"
    );
}

#[tokio::test]
async fn restart_of_ruche_adopts_running_instances() {
    let (f, v) = (Fake::default(), Vault::default());
    let specs = [svc("web", "a"), stateful("db", "p")];
    let mut r = new(&f, &v);
    r.tick(&specs, s(0)).await;
    r.tick(&specs, s(1)).await;
    let before = f.running();
    assert_eq!(before.len(), 2);
    drop(r);
    f.log();
    let mut r = new(&f, &v);
    assert_eq!(r.adopt().await.unwrap(), 2);
    let eps = r.endpoints();
    r.tick(&specs, s(100)).await;
    assert!(f.log().is_empty(), "rien de recréé ni arrêté");
    assert_eq!(f.running(), before);
    assert_eq!(eps.borrow()["equipe/web"].len(), 1);
    assert_eq!(
        f.w().resized.len(),
        2,
        "ressources réappliquées à l'identique"
    );
}

#[tokio::test]
async fn stateless_rollout_overlaps() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let eps = r.endpoints();
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    let old = f.running()[0].clone();
    f.log();
    let v2 = [svc("web", "b")];
    r.tick(&v2, s(2)).await;
    assert_eq!(
        f.running().len(),
        2,
        "la nouvelle démarre à côté de l'ancienne"
    );
    assert_eq!(
        eps.borrow()["equipe/web"],
        vec![old.clone()],
        "l'ancienne sert toujours"
    );
    // La nouvelle est prête : l'ancienne quitte le proxy et le DNS, mais finit
    // de répondre à ceux qui ont encore son adresse.
    f.log();
    r.tick(&v2, s(3)).await;
    let ready = eps.borrow()["equipe/web"].clone();
    assert_eq!(ready.len(), 1);
    assert_ne!(ready[0], old, "seule la nouvelle est annoncée");
    assert_eq!(f.log(), Vec::<String>::new(), "l'ancienne tourne encore");
    // Le retrait n'est visible qu'après ce passage : l'attente part du suivant.
    r.tick(&v2, s(60)).await;
    assert_eq!(f.log(), Vec::<String>::new());
    r.tick(&v2, s(60) + DRAIN_PAUSE - Duration::from_millis(1))
        .await;
    assert_eq!(f.log(), Vec::<String>::new());
    r.tick(&v2, s(60) + DRAIN_PAUSE).await;
    assert_eq!(f.log(), [format!("stop {old} grace=30")]);
    assert_eq!(f.running(), ready);
}

/// La nouvelle instance meurt pendant que l'ancienne attend son arrêt :
/// l'ancienne reprend le service au lieu de le laisser vide.
#[tokio::test]
async fn retiring_instance_serves_again_if_the_new_one_dies() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let eps = r.endpoints();
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    let old = f.running();
    let v2 = [svc("web", "b")];
    r.tick(&v2, s(2)).await;
    r.tick(&v2, s(3)).await;
    let new_id = eps.borrow()["equipe/web"][0].clone();
    assert_ne!(new_id, old[0]);
    f.crash(&new_id);
    r.tick(&v2, s(4)).await;
    assert_eq!(eps.borrow()["equipe/web"], old);
    // Une autre nouvelle arrive : l'attente repart de zéro.
    let mut t = 5;
    while f.running() == old {
        r.tick(&v2, s(t)).await;
        t += 1;
    }
    r.tick(&v2, s(t + 100)).await;
    assert!(f.running().contains(&old[0]), "retirée, pas encore arrêtée");
    assert_ne!(eps.borrow()["equipe/web"], old);
}

/// Un service supprimé ou arrêté n'a plus rien à servir : pas d'attente.
#[tokio::test]
async fn removed_service_does_not_wait_for_retirement() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    r.tick(&[svc("web", "b")], s(2)).await;
    r.tick(&[svc("web", "b")], s(3)).await;
    assert_eq!(f.running().len(), 2);
    r.tick(&[], s(4)).await;
    assert_eq!(f.running(), Vec::<String>::new());
}

#[tokio::test]
async fn stateless_rollout_failed_keeps_old() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    let old = f.running()[0].clone();
    f.log();
    let mut bad = svc("web", "b");
    bad.probe_timing.start_period = Duration::ZERO;
    let new_prefix = ruche_reconcile::config_hash(&bad, &[], &[]);
    f.w().unhealthy.insert(new_prefix);
    let v2 = [bad];
    for t in 2..8 {
        r.tick(&v2, s(t)).await;
    }
    assert_eq!(f.running(), vec![old.clone()], "l'ancienne reste seule");
    assert!(
        r.status()["equipe/web"]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("échec"),
        "{:?}",
        r.status()
    );
    let created = f.log().iter().filter(|l| l.starts_with("create")).count();
    assert_eq!(created, 1, "pas de nouvel essai en boucle");
}

#[tokio::test]
async fn stateful_replace_waits_for_stop_then_fences() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[stateful("db", "a")], s(0)).await;
    r.tick(&[stateful("db", "a")], s(1)).await;
    let old = f.running()[0].clone();
    assert!(f.log().iter().any(|l| l == "fence 1"));
    let v2 = [stateful("db", "b")];
    r.tick(&v2, s(2)).await;
    let log = f.log();
    assert_eq!(
        log,
        vec![format!("stop {old} grace=10")],
        "jamais deux instances avec le même volume"
    );
    r.tick(&v2, s(3)).await;
    let log = f.log();
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(log[0], "fence 2");
    assert!(
        log[1].starts_with("create") && log[1].contains("epoch=Some(2)"),
        "{log:?}"
    );
}

fn message(r: &Reconciler<Fake, Vault, Fake>, service: &str) -> (Option<String>, bool) {
    let s = r.status()[service].clone();
    (s.message, s.problem)
}

/// La coupure ne dure pas le temps du téléchargement.
#[tokio::test]
async fn the_image_arrives_before_the_old_instance_stops() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    for t in 0..2 {
        r.tick(&[stateful("db", "a"), svc("web", "a")], s(t)).await;
    }
    let before = f.running();
    f.log();
    let next = [stateful("db", "b"), svc("web", "b")];
    f.w().images.insert("sha256:b".into(), None);
    for t in 2..60 {
        r.tick(&next, s(t)).await;
    }
    assert_eq!((f.log(), f.running()), (vec![], before));
    let (m, problem) = message(&r, "equipe/db");
    assert_eq!(m.as_deref(), Some("téléchargement de l'image"));
    assert!(!problem);

    f.w().images.clear();
    for t in 60..80 {
        r.tick(&next, s(t)).await;
    }
    assert!(f.log()[0].starts_with("stop db-"));
    assert!(images(&f).iter().all(|i| i == "sha256:b"));
    assert_eq!(message(&r, "equipe/db"), (None, false));
}

/// Une image introuvable ne coupe rien, et n'est pas redemandée sans arrêt.
#[tokio::test]
async fn a_missing_image_leaves_the_old_instance_alone() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    for t in 0..2 {
        r.tick(&[stateful("db", "a")], s(t)).await;
    }
    let before = f.running();
    let absent = Some("introuvable".to_owned());
    f.w().images.insert("sha256:b".into(), absent);
    f.w().asked = 0;
    for t in 2..102 {
        r.tick(&[stateful("db", "b")], s(t)).await;
        let (m, problem) = message(&r, "equipe/db");
        assert!(problem && m.unwrap().contains("introuvable"));
    }
    assert_eq!(f.running(), before);
    assert!((5..=8).contains(&f.w().asked), "{}", f.w().asked);
    // Revenir à l'ancienne version ne coupe rien non plus.
    r.tick(&[stateful("db", "a")], s(102)).await;
    assert_eq!(f.running(), before);
    assert_eq!(message(&r, "equipe/db"), (None, false));
}

#[tokio::test]
async fn stateful_rollback_on_probe_failure() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let good = stateful("db", "a");
    r.tick(std::slice::from_ref(&good), s(0)).await;
    r.tick(std::slice::from_ref(&good), s(1)).await;
    let mut bad = stateful("db", "b");
    bad.probe_timing.start_period = Duration::ZERO;
    let bad_cfg = ruche_reconcile::config_hash(&bad, &[], &[]);
    let good_cfg = ruche_reconcile::config_hash(&good, &[], &[]);
    f.w().unhealthy.insert(bad_cfg.clone());
    let v2 = [bad];
    for t in 2..12 {
        r.tick(&v2, s(t)).await;
    }
    let running = f.running();
    assert_eq!(running.len(), 1);
    assert!(
        running[0].contains(&good_cfg),
        "retour à la version saine : {running:?}"
    );
    assert!(r.status()["equipe/db"].ready.len() == 1);
}

fn reglages(text: &str) -> Option<ConfigSpec> {
    Some(ConfigSpec {
        name: Name::from_str("reglages").unwrap(),
        namespace: NamespacePath::from_str("equipe").unwrap(),
        files: [("app.conf".into(), text.into())].into(),
        values: [("LANGUE".into(), text.into())].into(),
    })
}

/// L'instance d'un service qui reçoit ces réglages.
fn configured(app: &ServiceSpec, c: &Option<ConfigSpec>) -> String {
    let full = app.with_configs(|_| c.clone()).unwrap();
    let env: Vec<_> = full
        .env
        .iter()
        .map(|(k, v)| match v {
            EnvValue::Plain(v) => (k.clone(), v.clone()),
            EnvValue::Secret(_) => unreachable!(),
        })
        .collect();
    ruche_reconcile::config_hash(&full, &env, &[])
}

/// Changer une `config` remplace l'instance ; si la nouvelle échoue, la
/// version saine revient avec ses anciens réglages, même arrêtée entre-temps.
#[tokio::test]
async fn a_changed_config_replaces_and_rolls_back() {
    for stateful_app in [false, true] {
        let (f, v) = (Fake::default(), Vault::default());
        let mut r = new(&f, &v);
        let mut app = match stateful_app {
            true => stateful("app", "a"),
            false => svc("app", "a"),
        };
        app.probe_timing.start_period = Duration::ZERO;
        let name = Name::from_str("reglages").unwrap();
        app.configs.insert(name.clone(), "/etc/app".into());
        app.env_from.push(name);
        let specs = [app.clone()];

        // Absente : le service attend et le dit.
        r.tick(&specs, s(0)).await;
        let st = r.status()["equipe/app"].clone();
        assert_eq!(
            st.message.as_deref(),
            Some("en attente : config « reglages » absente")
        );
        assert!(st.problem && f.running().is_empty());

        let run = async |r: &mut Reconciler<_, _, _>, from: u64| {
            for t in from..from + 12 {
                r.tick(&specs, s(t)).await;
            }
        };
        let (un, deux, trois) = (reglages("un"), reglages("deux"), reglages("trois"));
        for (i, c) in [&un, &deux].into_iter().enumerate() {
            *v.1.lock().unwrap() = c.clone();
            run(&mut r, 1 + 20 * i as u64).await;
            let up = f.running();
            assert_eq!(up.len(), 1, "{up:?}");
            assert!(up[0].contains(&configured(&app, c)), "{up:?}");
        }
        f.w().unhealthy.insert(configured(&app, &trois));
        *v.1.lock().unwrap() = trois;
        run(&mut r, 41).await;
        let up = f.running();
        assert_eq!(up.len(), 1, "{up:?}");
        assert!(up[0].contains(&configured(&app, &deux)), "{up:?}");

        // Supprimée : ce qui sert continue de servir.
        *v.1.lock().unwrap() = None;
        run(&mut r, 61).await;
        assert_eq!(f.running(), up);
        assert_eq!(r.status()["equipe/app"].ready.len(), 1);
    }
}

#[tokio::test]
async fn locked_secrets_wait_not_fail() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut app = svc("app", "a");
    app.env.insert(
        "DB_PASSWORD".into(),
        EnvValue::Secret(Name::from_str("db").unwrap()),
    );
    let specs = [app, svc("web", "a")];
    r.tick(&specs, s(0)).await;
    let st = r.status();
    assert!(
        st["equipe/app"]
            .message
            .as_deref()
            .unwrap()
            .contains("ruche verrouillé"),
        "{st:?}"
    );
    assert!(!st["equipe/app"].problem, "une attente, pas un échec");
    assert_eq!(f.running().len(), 1, "les autres services démarrent");
    *v.0.lock().unwrap() = Some(BTreeMap::from([("db".to_string(), "s3cret".to_string())]));
    r.tick(&specs, s(1)).await;
    assert_eq!(f.running().len(), 2);
    assert!(
        f.log()
            .iter()
            .any(|l| l.contains("DB_PASSWORD") && l.contains("s3cret"))
    );
    // Reverrouillé : les instances en place continuent.
    *v.0.lock().unwrap() = None;
    r.tick(&specs, s(2)).await;
    assert_eq!(f.running().len(), 2);
}

#[tokio::test]
async fn probe_exec_through_driver() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut ok = svc("ok", "a");
    ok.probe = Probe::Exec {
        cmd: vec!["true".into()],
    };
    let mut ko = svc("ko", "a");
    ko.probe = Probe::Exec {
        cmd: vec!["false".into()],
    };
    let eps = r.endpoints();
    r.tick(&[ok.clone(), ko.clone()], s(0)).await;
    r.tick(&[ok, ko], s(1)).await;
    assert_eq!(eps.borrow()["equipe/ok"].len(), 1);
    assert!(eps.borrow()["equipe/ko"].is_empty());
}

#[tokio::test]
async fn hot_resize_emits_resize_not_restart() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[stateful("db", "a")], s(0)).await;
    let id = f.running()[0].clone();
    f.log();
    let mut big = stateful("db", "a");
    big.resources = Resources {
        cpu: Cpu(1000),
        memory: Memory(512 * MIB),
    };
    r.tick(&[big.clone()], s(1)).await;
    r.tick(&[big], s(2)).await;
    assert!(f.log().is_empty(), "ni arrêt ni recréation");
    assert_eq!(
        f.w().resized,
        vec![(id.clone(), Cpu(1000), Memory(512 * MIB))],
        "un seul redimensionnement"
    );
    assert_eq!(f.running(), vec![id]);
}

/// Un service servi maintenant par une autre machine : le DNS et le proxy
/// l'apprennent avant que son instance s'arrête.
#[tokio::test]
async fn service_gone_elsewhere_stops_once_the_dns_has_forgotten_it() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    let w = svc("web", "a");
    r.set_partis(&BTreeSet::from([(w.namespace, w.name)]));
    for t in [2, 3, 8] {
        r.tick(&[], s(t)).await;
        assert_eq!(f.running().len(), 1, "{t} s");
    }
    r.tick(&[], s(9)).await;
    assert!(f.running().is_empty());
}

#[tokio::test]
async fn removed_service_is_stopped() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[], s(1)).await;
    assert!(f.running().is_empty());
    r.tick(&[], s(2)).await;
    assert!(f.w().running.is_empty(), "instance nettoyée");
    assert!(r.status().is_empty());
}

#[test]
fn instance_ids_fit_runtime_limits() {
    let ns = NamespacePath::from_str("equipe").unwrap();
    let name = Name::from_str(&"a".repeat(32)).unwrap();
    let id = format!("{}-{}-{}", service_prefix(&ns, &name), "0123abcd", u32::MAX);
    assert!(id.len() <= 64, "{}", id.len());
}

#[tokio::test]
async fn unhealthy_replacement_reports_reason_once() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut web = svc("web", "a");
    web.probe = Probe::Http {
        path: "/health?token=abc".into(),
        port: 80,
    };
    web.probe_timing.restart_after = Duration::ZERO;
    let specs = [web];
    r.tick(&specs, s(0)).await;
    r.tick(&specs, s(1)).await;
    let id = f.running()[0].clone();
    f.w().unhealthy.insert(id.clone());
    r.tick(&specs, s(2)).await;
    r.tick(&specs, s(3)).await;
    assert!(r.take_events().is_empty(), "sous le seuil : rien à dire");
    for t in 4..8 {
        r.tick(&specs, s(t)).await;
    }
    assert_eq!(
        r.take_events(),
        vec![format!(
            "equipe/web : instance {id} malsaine, arrêtée pour être remplacée : \
             sonde HTTP /health (port 80) en échec 3 fois de suite, dernière erreur : réponse HTTP 503"
        )]
    );
    assert_eq!(f.running().len(), 1, "remplaçante lancée");
    assert_ne!(f.running()[0], id);
    assert!(r.take_events().is_empty(), "événements déjà lus");
}

#[tokio::test]
async fn failed_rollout_reports_reason() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[svc("web", "a")], s(1)).await;
    let mut bad = svc("web", "b");
    bad.probe_timing.start_period = Duration::ZERO;
    f.w()
        .unhealthy
        .insert(ruche_reconcile::config_hash(&bad, &[], &[]));
    for t in 2..8 {
        r.tick(std::slice::from_ref(&bad), s(t)).await;
    }
    let ev = r.take_events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(
        ev[0].contains("arrêtée, retour à la version précédente : sonde TCP (port 80) en échec"),
        "{ev:?}"
    );
}

/// Reprise au redémarrage de Ruche : la sonde reste nommée dans le journal.
#[tokio::test]
async fn unhealthy_adopted_instance_names_its_probe() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut web = svc("web", "a");
    web.probe_timing.start_period = Duration::ZERO;
    web.probe_timing.restart_after = Duration::ZERO;
    let specs = [web];
    new(&f, &v).tick(&specs, s(0)).await;
    f.w().unhealthy.insert("web".into());
    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    for t in 100..103 {
        r.tick(&specs, s(t)).await;
    }
    let ev = r.take_events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(
        ev[0].contains("sonde TCP (port 80) en échec 3 fois"),
        "{ev:?}"
    );
}

#[tokio::test]
async fn removed_service_reports_no_replacement() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    r.tick(&[svc("web", "a")], s(0)).await;
    r.tick(&[], s(1)).await;
    r.tick(&[], s(2)).await;
    assert!(r.take_events().is_empty());
}

fn pair(k: &str, v: &str) -> (String, String) {
    (k.into(), v.into())
}

/// Valeur calculée par le jalon 1 : une mise à jour de Ruche ne remplace
/// aucune instance en marche.
#[test]
fn config_hash_unchanged_for_milestone1_specs() {
    let mut s = stateful("web", "aa");
    s.env.insert("A".into(), EnvValue::Plain("1".into()));
    assert_eq!(
        ruche_reconcile::config_hash(&s, &[pair("A", "1")], &[]),
        "90986ba7"
    );
}

/// L'accord de traçage vaut pour l'instance en marche : le changer en crée une autre.
#[test]
fn trace_change_replaces_instance() {
    let mut s = svc("web", "aa");
    let before = ruche_reconcile::config_hash(&s, &[], &[]);
    s.trace = true;
    assert_ne!(ruche_reconcile::config_hash(&s, &[], &[]), before);
}

/// Un tmpfs trop petit fait échouer l'application : l'agrandir doit la relancer.
#[test]
fn tmpfs_size_change_replaces_instance() {
    let mut s = svc("web", "aa");
    s.tmpfs = vec!["/cache".into()];
    let mut seen = vec![ruche_reconcile::config_hash(&s, &[], &[])];
    for mib in [128, 256] {
        s.tmpfs_sizes.insert("/cache".into(), Memory(mib * MIB));
        seen.push(ruche_reconcile::config_hash(&s, &[], &[]));
    }
    assert!(seen[0] != seen[1] && seen[1] != seen[2], "{seen:?}");
}

#[tokio::test]
async fn secret_files_reach_the_driver_and_rotation_replaces() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut web = svc("web", "a");
    web.secret_files
        .insert("db-url".parse().unwrap(), "/run/secrets/db".into());
    let specs = [web];
    r.tick(&specs, s(0)).await;
    assert!(f.running().is_empty(), "verrouillé : on attend");
    let set = |x: &str| {
        *v.0.lock().unwrap() = Some(BTreeMap::from([("db-url".to_string(), x.to_string())]));
    };
    set("v1");
    r.tick(&specs, s(1)).await;
    let log = f.log();
    assert!(
        log.contains(&"files [(\"/run/secrets/db\", \"v1\")]".to_string()),
        "{log:?}"
    );
    r.tick(&specs, s(2)).await;
    assert_eq!(f.running().len(), 1);
    set("v2");
    r.tick(&specs, s(3)).await;
    assert_eq!(f.running().len(), 2, "nouvelle valeur, nouvelle instance");
}

fn web() -> (NamespacePath, Name) {
    ("equipe".parse().unwrap(), "web".parse().unwrap())
}

/// Sans volume, l'ancienne instance sert jusqu'à ce que la nouvelle soit prête.
#[tokio::test]
async fn restart_overlaps_stateless_and_stops_stateful_first() {
    for (spec, overlap) in [(svc("web", "a"), true), (stateful("web", "a"), false)] {
        let (f, v) = (Fake::default(), Vault::default());
        let mut r = new(&f, &v);
        let specs = [spec];
        r.tick(&specs, s(0)).await;
        r.tick(&specs, s(1)).await;
        let old = f.running();
        assert_eq!(old.len(), 1);
        let (ns, name) = web();
        r.restart(&ns, &name);
        r.tick(&specs, s(2)).await;
        assert_eq!(f.running().contains(&old[0]), overlap, "{:?}", f.running());
        for t in 3..12 {
            r.tick(&specs, s(t)).await;
            assert!(f.running().len() <= if overlap { 2 } else { 1 });
        }
        let now = f.running();
        assert_eq!(now.len(), 1);
        assert_ne!(now, old, "instance neuve");
        assert_eq!(r.status()["equipe/web"].ready, now);
        assert_eq!(r.status()["equipe/web"].message, None);
    }
}

/// Une relance ratée garde l'ancienne instance ; si celle-ci meurt à son tour,
/// le service est relancé au lieu de rester à l'arrêt.
#[tokio::test]
async fn failed_restart_keeps_the_old_instance_then_recovers() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [svc("web", "a")];
    r.tick(&specs, s(0)).await;
    r.tick(&specs, s(1)).await;
    let old = f.running();
    let (ns, name) = web();
    r.restart(&ns, &name);
    r.tick(&specs, s(2)).await;
    let new_id = f.running().into_iter().find(|i| *i != old[0]).unwrap();
    f.w().unhealthy.insert(new_id);
    for t in 0..20 {
        r.tick(&specs, s(100 + t)).await;
    }
    assert_eq!(f.running(), old, "l'ancienne sert toujours");
    let ev = r.take_events();
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert!(
        ev[0].contains("arrêtée, l'instance précédente reste en service"),
        "{ev:?}"
    );
    f.w().unhealthy.clear();
    f.crash(&old[0]);
    for t in 0..20 {
        r.tick(&specs, s(1000 + t)).await;
    }
    assert_eq!(f.running().len(), 1, "service relancé");
    assert_eq!(r.status()["equipe/web"].ready.len(), 1);
}

/// L'état publié dit où en est chaque instance.
#[tokio::test]
async fn status_lists_instances() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [svc("web", "a")];
    f.w().unhealthy.insert("web".into());
    r.tick(&specs, s(0)).await;
    r.tick(&specs, s(1)).await;
    let st = &r.status()["equipe/web"];
    assert!(st.ready.is_empty());
    let states: Vec<_> = st.instances.values().copied().collect();
    assert_eq!(states, [ruche_reconcile::InstanceState::Starting]);
}

/// `timeout = "30s"` vaut 30 s, et l'attente ne retient pas les autres services.
#[tokio::test(start_paused = true)]
async fn slow_probe_gets_its_full_timeout_without_holding_the_loop() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    f.w().slow.insert("lent".into(), Duration::from_secs(20));
    let mut slow = svc("lent", "a");
    slow.probe_timing = ProbeTiming {
        interval: Duration::from_secs(10),
        timeout: Duration::from_secs(30),
        failures: 1,
        start_period: Duration::ZERO,
        restart_after: Duration::ZERO,
    };
    let specs = [slow, svc("web", "b")];
    let start = tokio::time::Instant::now();
    let mut ready_at = BTreeMap::new();
    for _ in 0..60 {
        let before = tokio::time::Instant::now();
        r.tick(&specs, start.elapsed()).await;
        assert!(
            before.elapsed() < Duration::from_millis(500),
            "boucle retenue"
        );
        for (name, s) in r.status() {
            assert!(s.instances.len() <= 1, "{name} remplacé à tort");
            if !s.ready.is_empty() {
                ready_at.entry(name).or_insert(start.elapsed());
            }
        }
        tokio::time::sleep(s(1)).await;
    }
    assert!(ready_at["equipe/web"] < s(3), "{ready_at:?}");
    let at = ready_at["equipe/lent"];
    assert!(at > s(20) && at < s(24), "{at:?}");
}

#[tokio::test(start_paused = true)]
async fn probe_slower_than_its_timeout_fails() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    f.w().slow.insert("lent".into(), Duration::from_secs(20));
    let mut slow = svc("lent", "a");
    slow.probe_timing.timeout = Duration::from_secs(5);
    slow.probe_timing.failures = 2;
    slow.probe_timing.start_period = Duration::ZERO;
    let specs = [slow];
    let start = tokio::time::Instant::now();
    while !f.w().log.iter().any(|l| l.starts_with("stop")) {
        r.tick(&specs, start.elapsed()).await;
        tokio::time::sleep(s(1)).await;
        assert!(start.elapsed() < s(30), "jamais arrêtée");
    }
    assert!(
        start.elapsed() > s(10),
        "deux délais de 5 s : {:?}",
        start.elapsed()
    );
}

/// Le retour arrière relance la version sondée, pas celle appliquée pendant
/// que la sonde courait.
#[tokio::test(start_paused = true)]
async fn rollback_keeps_the_version_that_was_probed() {
    let (f, v) = (Fake::default(), Vault::default());
    let good = {
        let mut g = svc("web", "aa");
        g.probe_timing.timeout = s(30);
        g.probe_timing.failures = 1;
        g.probe_timing.start_period = Duration::ZERO;
        g
    };
    let mut bad = good.clone();
    bad.image = svc("web", "bb").image;
    let start = tokio::time::Instant::now();
    new(&f, &v).tick(std::slice::from_ref(&good), s(0)).await;
    let old = f.running().remove(0);
    // Redémarrage de Ruche, puis nouvelle version pendant la première sonde.
    f.w().slow.insert(old.clone(), s(20));
    let config = ruche_reconcile::config_hash(&bad, &[], &[]);
    f.w().unhealthy.insert(config);
    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    r.tick(std::slice::from_ref(&good), start.elapsed()).await;
    for _ in 0..40 {
        r.tick(std::slice::from_ref(&bad), start.elapsed()).await;
        tokio::time::sleep(s(1)).await;
    }
    f.crash(&old);
    for _ in 0..40 {
        r.tick(std::slice::from_ref(&bad), start.elapsed()).await;
        tokio::time::sleep(s(1)).await;
    }
    let made = f.w().created.clone();
    let config = old.rsplit('-').nth(1).unwrap().to_owned();
    for (id, image) in made.iter().filter(|(id, _)| id.contains(&config)) {
        assert!(image.ends_with("aa"), "{id} : {image}");
    }
    assert!(made.len() >= 3, "{made:?}");
}

/// Reprise au redémarrage de Ruche : le service ne sort pas du proxy.
#[tokio::test(start_paused = true)]
async fn adopted_instance_is_published_on_the_first_pass() {
    let (f, v) = (Fake::default(), Vault::default());
    let specs = [svc("web", "aa")];
    new(&f, &v).tick(&specs, s(0)).await;
    f.w().slow.insert("web".into(), Duration::from_millis(800));
    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    r.tick(&specs, s(1)).await;
    assert_eq!(r.endpoints().borrow()["equipe/web"].len(), 1);

    // Retrouvée sans attendre le lancement des autres services.
    f.log();
    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    let specs = [svc("neuf", "aa"), svc("web", "aa")];
    r.retrouver(&specs, s(1)).await;
    assert_eq!(r.endpoints().borrow()["equipe/web"].len(), 1);
    assert!(f.log().is_empty(), "rien n'est lancé");
    r.tick(&specs, s(1)).await;
    assert_eq!(r.endpoints().borrow()["equipe/web"].len(), 1);

    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    r.set_stopped(&BTreeSet::from([web()]));
    r.retrouver(&specs, s(1)).await;
    assert!(r.endpoints().borrow()["equipe/web"].is_empty(), "arrêté");
}

/// Changer la commande de démarrage remplace l'instance ; déclarer un
/// chargement, non. Une mise à jour de Ruche n'en remplace aucune.
#[test]
fn start_command_is_part_of_the_config_but_load_is_not() {
    let hash = |s: &ServiceSpec| ruche_reconcile::config_hash(s, &[], &[]);
    let base = svc("db", "a");
    assert_eq!(hash(&base), "09376c74");
    let mut s = base.clone();
    s.load = Some(vec!["psql".into()]);
    assert_eq!(hash(&s), hash(&base));
    let mut args = base.clone();
    args.args = Some(vec!["x".into()]);
    let mut command = base.clone();
    command.command = Some(vec!["x".into()]);
    let mut none = base.clone();
    none.args = Some(vec![]);
    let all = [&base, &args, &command, &none].map(hash);
    for (i, a) in all.iter().enumerate() {
        assert!(!all[i + 1..].contains(a), "{all:?}");
    }
}

/// Dire ce qu'il faut garder ou copier ne change rien dans le conteneur.
#[test]
fn backup_settings_do_not_restart_the_instance() {
    let hash = |s: &ServiceSpec| ruche_reconcile::config_hash(s, &[], &[]);
    let base = stateful("db", "a");
    assert_eq!(
        hash(&base),
        "24d453f5",
        "mettre Ruche à jour ne relance rien"
    );
    let mut genre = base.clone();
    genre.genre = Some(ruche_config::Genre::Stateful);
    let mut sauvegarde = base.clone();
    sauvegarde.sauvegarde = Some(ruche_config::SauvegardeSpec {
        vers: vec!["coffre".parse().unwrap()],
        export: None,
        dossiers: vec![],
        exclure: vec![],
        arret: true,
        quand: Some(ruche_config::Quand::ToutesLes(Duration::from_secs(3600))),
        demarrer_apres: vec!["donnees/x".into()],
    });
    let mut ephemere = base.clone();
    ephemere
        .volumes
        .values_mut()
        .for_each(|v| v.ephemere = true);
    for s in [&genre, &sauvegarde, &ephemere] {
        assert_eq!(hash(s), hash(&base), "{s:?}");
    }
    let mut chemin = base.clone();
    chemin
        .volumes
        .values_mut()
        .for_each(|v| v.path = "/b".into());
    assert_ne!(hash(&chemin), hash(&base));
}

/// Un service arrêté le reste, sort du proxy et reste connu ; relancé, il
/// repart de zéro, une seule instance à la fois s'il a un volume.
#[tokio::test]
async fn stopped_service_stays_down_until_started() {
    for spec in [svc("web", "a"), stateful("web", "a")] {
        let (f, v) = (Fake::default(), Vault::default());
        let mut r = new(&f, &v);
        let eps = r.endpoints();
        let specs = [spec];
        r.tick(&specs, s(0)).await;
        r.tick(&specs, s(1)).await;
        let old = f.running();
        assert_eq!(old.len(), 1);

        r.set_stopped(&BTreeSet::from([web()]));
        r.tick(&specs, s(2)).await;
        assert!(f.log().contains(&format!("stop {} grace=10", old[0])));
        assert!(eps.borrow()["equipe/web"].is_empty());
        for t in 3..6 {
            r.tick(&specs, s(t)).await;
        }
        let st = r.status()["equipe/web"].clone();
        assert!(st.instances.is_empty() && st.message.is_none(), "{st:?}");
        assert!(f.w().running.is_empty() && f.log().is_empty());

        r.set_stopped(&BTreeSet::new());
        r.tick(&specs, s(6)).await;
        r.tick(&specs, s(7)).await;
        assert_eq!(f.running().len(), 1);
        assert_ne!(f.running(), old);
        assert_eq!(eps.borrow()["equipe/web"], f.running());
    }
}

/// Arrêter n'a besoin d'aucun secret, et vaut aussi pour les instances
/// reprises au redémarrage de Ruche.
#[tokio::test]
async fn stop_works_locked_and_on_adopted_instances() {
    let (f, v) = (Fake::default(), Vault::default());
    *v.0.lock().unwrap() = Some(BTreeMap::from([("mdp".into(), "x".into())]));
    let mut spec = svc("web", "a");
    let secret = EnvValue::Secret("mdp".parse().unwrap());
    spec.env.insert("MDP".into(), secret);
    let specs = [spec];
    new(&f, &v).tick(&specs, s(0)).await;
    assert_eq!(f.running().len(), 1);
    *v.0.lock().unwrap() = None;

    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    r.set_stopped(&BTreeSet::from([web()]));
    for t in 0..3 {
        r.tick(&specs, s(t)).await;
    }
    assert!(f.w().running.is_empty());
    assert_eq!(r.status()["equipe/web"].message, None);
}

/// Un service arrêté alors qu'il échouait en boucle repart sans attendre.
#[tokio::test]
async fn start_forgets_past_failures() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [svc("web", "a")];
    for t in 0..40 {
        r.tick(&specs, s(t)).await;
        for id in f.running() {
            f.crash(&id);
        }
    }
    r.set_stopped(&BTreeSet::from([web()]));
    r.tick(&specs, s(40)).await;
    r.set_stopped(&BTreeSet::new());
    r.tick(&specs, s(41)).await;
    assert_eq!(f.running().len(), 1);
}

/// Un arrêt qui échoue se voit, et il est retenté.
#[tokio::test]
async fn failed_stop_is_reported_and_retried() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [svc("web", "a")];
    r.tick(&specs, s(0)).await;
    f.w().stuck = true;
    r.set_stopped(&BTreeSet::from([web()]));
    r.tick(&specs, s(1)).await;
    let st = r.status()["equipe/web"].clone();
    assert!(st.problem && st.message.unwrap().contains("panne"));
    f.w().stuck = false;
    r.tick(&specs, s(2)).await;
    assert!(f.running().is_empty());
    assert_eq!(r.status()["equipe/web"].message, None);
}

/// Passe chaque seconde de `from` à `to`, et rend les images lancées.
async fn run(r: &mut Reconciler<Fake, Vault, Fake>, specs: &[ServiceSpec], from: u64, to: u64) {
    for t in from..to {
        r.tick(specs, s(t)).await;
    }
}

/// La preuve principale : une base coupée deux minutes ne relance personne.
#[tokio::test]
async fn a_dependency_down_two_minutes_restarts_nothing() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut specs = [svc("web", "a"), svc("api", "a"), stateful("file", "a")];
    for s in &mut specs {
        s.probe_timing.interval = Duration::from_secs(10);
    }
    run(&mut r, &specs, 0, 20).await;
    let before = f.running();
    let eps = r.endpoints();
    assert_eq!(eps.borrow()["equipe/web"].len(), 1);
    f.log();
    f.w()
        .unhealthy
        .extend(["web", "api", "file"].map(String::from));
    run(&mut r, &specs, 20, 60).await;
    assert!(eps.borrow().values().all(Vec::is_empty), "trafic coupé");
    let st = r.status()["equipe/web"].clone();
    let states: Vec<_> = st.instances.values().copied().collect();
    assert_eq!(states, [ruche_reconcile::InstanceState::Cut]);
    let why = st.message.unwrap();
    assert!(why.contains("ne répond plus"), "{why}");
    run(&mut r, &specs, 60, 140).await;
    f.w().unhealthy.clear();
    run(&mut r, &specs, 140, 152).await;
    assert_eq!(f.log(), Vec::<String>::new(), "rien n'est relancé");
    assert_eq!(r.status()["equipe/web"].echecs, 0);
    assert_eq!(f.running(), before);
    assert!(eps.borrow().values().all(|i| i.len() == 1), "trafic revenu");
    let ev = r.take_events();
    assert_eq!(ev.len(), 6, "une coupure et un retour chacun : {ev:#?}");
    assert!(
        ev.iter().any(|e| e.starts_with("equipe/web : ")
            && e.contains("ne reçoit plus de visiteurs")
            && e.contains("sonde TCP (port 80) en échec 3 fois de suite")
            && e.contains("réponse HTTP 503")),
        "{ev:#?}"
    );
    assert!(
        ev.iter()
            .any(|e| e.starts_with("equipe/web : ") && e.contains("répond de nouveau")),
        "{ev:#?}"
    );
}

#[tokio::test]
async fn an_instance_silent_for_too_long_is_restarted() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut web = svc("web", "a");
    web.probe_timing.restart_after = Duration::from_secs(100);
    let specs = [web];
    run(&mut r, &specs, 0, 10).await;
    let id = f.running()[0].clone();
    f.w().unhealthy.insert(id.clone());
    run(&mut r, &specs, 10, 111).await;
    assert_eq!(
        f.running(),
        std::slice::from_ref(&id),
        "coupée depuis moins de 100 s"
    );
    run(&mut r, &specs, 111, 120).await;
    assert_eq!(f.running().len(), 1);
    assert_ne!(f.running()[0], id, "remplacée");
    assert_eq!(r.status()["equipe/web"].ready.len(), 1);
    assert_eq!(r.status()["equipe/web"].echecs, 1);
}

fn started(max: u64) -> ServiceSpec {
    let mut web = svc("web", "a");
    web.probe_timing.interval = Duration::from_secs(10);
    web.start = Some(ruche_config::StartProbe {
        probe: Probe::Exec {
            cmd: vec!["true".into()],
        },
        timeout: Duration::from_secs(1),
        max: Duration::from_secs(max),
    });
    web
}

/// `[demarrage]` décide des premiers visiteurs, `[probe]` de la suite.
#[tokio::test]
async fn the_start_probe_then_the_state_probe() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [started(60)];
    // `[probe]` échoue : elle ne compte pas encore.
    f.w().unhealthy.insert("web".into());
    run(&mut r, &specs, 0, 2).await;
    assert_eq!(r.status()["equipe/web"].ready.len(), 1);
    run(&mut r, &specs, 2, 45).await;
    assert!(
        r.status()["equipe/web"].ready.is_empty(),
        "`[probe]` échoue"
    );
}

/// Prête à la 4e seconde, servie à la 5e, sans attendre `interval`.
#[tokio::test]
async fn a_starting_instance_is_probed_every_second() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut web = svc("web", "a");
    web.probe_timing.interval = Duration::from_secs(10);
    let specs = [web];
    f.w().unhealthy.insert("web".into());
    run(&mut r, &specs, 0, 4).await;
    f.w().unhealthy.clear();
    run(&mut r, &specs, 4, 6).await;
    assert_eq!(r.status()["equipe/web"].ready.len(), 1);
}

#[tokio::test]
async fn a_version_not_ready_in_time_goes_back() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let old = [stateful("web", "a")];
    run(&mut r, &old, 0, 5).await;
    let mut new = started(120);
    new.volumes = old[0].volumes.clone();
    new.image = svc("web", "b").image;
    new.start.as_mut().unwrap().probe = Probe::Exec {
        cmd: vec!["false".into()],
    };
    let new = [new];
    run(&mut r, &new, 5, 120).await;
    let made = |f: &Fake| f.w().created.last().unwrap().1.clone();
    assert_eq!(made(&f), "sha256:b", "`max` n'est pas passé");
    run(&mut r, &new, 120, 140).await;
    assert_eq!(made(&f), "sha256:a");
    let st = &r.status()["equipe/web"];
    assert_eq!(st.ready.len(), 1);
    assert!(
        st.message.as_deref().unwrap().contains("en échec"),
        "{st:?}"
    );
}

/// Elle s'arrête à chaque lancement : sans retour, un service à volume
/// resterait éteint.
#[tokio::test]
async fn a_version_that_keeps_exiting_goes_back() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let old = [stateful("db", "a")];
    run(&mut r, &old, 0, 5).await;
    f.w()
        .unhealthy
        .insert(ruche_reconcile::config_hash(&stateful("db", "b"), &[], &[]));
    let bad = [stateful("db", "b")];
    for t in 5..200 {
        r.tick(&bad, s(t)).await;
        let last = f.w().created.last().unwrap().clone();
        if last.1 == "sha256:b" {
            f.crash(&last.0);
        }
    }
    assert_eq!(f.w().created.last().unwrap().1, "sha256:a");
    assert_eq!(r.status()["equipe/db"].ready.len(), 1);
    let ev = r.take_events();
    assert!(
        ev.iter()
            .any(|e| e.contains("s'arrête à chaque lancement") && e.contains("version précédente")),
        "{ev:#?}"
    );
    // Elle n'est pas réessayée sans fin.
    let n = f.w().created.len();
    for t in 200..400 {
        r.tick(&bad, s(t)).await;
    }
    assert_eq!(f.w().created.len(), n);
}

/// Ruche relancé pendant une panne : on attend, comme s'il avait tout vu.
#[tokio::test]
async fn adopting_a_silent_instance_does_not_restart_it() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut web = svc("web", "a");
    web.probe_timing.start_period = Duration::ZERO;
    let specs = [web];
    let mut r = new(&f, &v);
    run(&mut r, &specs, 0, 5).await;
    let before = f.running();
    f.w().unhealthy.insert("web".into());
    let mut r = new(&f, &v);
    r.adopt().await.unwrap();
    run(&mut r, &specs, 0, 120).await;
    assert_eq!(f.running(), before);
    f.w().unhealthy.clear();
    run(&mut r, &specs, 120, 122).await;
    assert_eq!(r.status()["equipe/web"].ready, before);
}

/// Ajouter ces champs à Ruche ne remplace aucune instance en marche.
#[test]
fn the_start_probe_is_part_of_the_config_only_when_used() {
    let hash = |s: &ServiceSpec| ruche_reconcile::config_hash(s, &[], &[]);
    let base = svc("web", "a");
    let mut other = base.clone();
    other.start = started(60).start;
    assert_ne!(hash(&base), hash(&other));
    let mut other = base.clone();
    other.probe_timing.restart_after = Duration::from_secs(5);
    assert_ne!(hash(&base), hash(&other));
}

fn many(tag: &str, copies: u32) -> [ServiceSpec; 1] {
    let mut web = svc("web", tag);
    web.copies = copies;
    [web]
}

fn images(f: &Fake) -> Vec<String> {
    let made: BTreeMap<_, _> = f.w().created.iter().cloned().collect();
    f.running().iter().map(|i| made[i].clone()).collect()
}

/// Toujours autant d'instances annoncées que demandé, jamais plus d'une de trop.
#[tokio::test]
async fn an_update_replaces_copies_one_by_one() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let eps = r.endpoints();
    run(&mut r, &many("a", 3), 0, 3).await;
    assert_eq!(eps.borrow()["equipe/web"].len(), 3);
    for t in 3..60 {
        r.tick(&many("b", 3), s(t)).await;
        assert!(eps.borrow()["equipe/web"].len() >= 3, "à {t} s");
        assert!(f.running().len() <= 4, "à {t} s : {:?}", f.running());
    }
    assert_eq!(images(&f), ["sha256:b"; 3]);
}

#[tokio::test]
async fn changing_copies_replaces_nothing() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    run(&mut r, &many("a", 2), 0, 3).await;
    let two = f.running();
    run(&mut r, &many("a", 3), 3, 6).await;
    let three = f.running();
    assert_eq!(three.len(), 3);
    assert!(two.iter().all(|i| three.contains(i)));
    run(&mut r, &many("a", 1), 6, 20).await;
    assert_eq!(f.running(), three[..1]);
    assert_eq!(r.status()["equipe/web"].ready, three[..1]);
}

/// La version n'est bonne qu'une fois toutes ses copies prêtes : la deuxième
/// échoue, et la première ne reste pas.
#[tokio::test]
async fn a_copy_that_fails_brings_every_copy_back() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    run(&mut r, &many("a", 2), 0, 3).await;
    let mut bad = many("b", 2);
    bad[0].probe_timing.start_period = Duration::ZERO;
    let eps = r.endpoints();
    for t in 3..60 {
        r.tick(&bad, s(t)).await;
        let made = f.w().created.clone();
        let b: Vec<_> = made.iter().filter(|c| c.1 == "sha256:b").collect();
        if let Some((second, _)) = b.get(1) {
            f.w().unhealthy.insert(second.clone());
        }
        assert!(eps.borrow()["equipe/web"].len() >= 2, "à {t} s");
    }
    assert_eq!(images(&f), ["sha256:a"; 2]);
    assert!(r.status()["equipe/web"].problem);
}

/// Toutes muettes depuis trop longtemps : une seule est relancée. Les autres
/// restent sondées, et reviennent seules.
#[tokio::test]
async fn silent_copies_keep_their_chance_while_one_restarts() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let mut specs = many("a", 3);
    specs[0].probe_timing.restart_after = Duration::from_secs(20);
    run(&mut r, &specs, 0, 3).await;
    let before = f.running();
    f.w().unhealthy.insert("web".into());
    run(&mut r, &specs, 3, 60).await;
    let kept = |f: &Fake| before.iter().filter(|i| f.running().contains(i)).count();
    assert_eq!(kept(&f), 2, "une seule relancée");
    f.w().unhealthy.clear();
    run(&mut r, &specs, 60, 63).await;
    assert_eq!(kept(&f), 2);
    assert_eq!(r.status()["equipe/web"].ready.len(), 3);
}

#[tokio::test]
async fn a_crashed_copy_is_made_again_while_others_serve() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = many("a", 2);
    run(&mut r, &specs, 0, 3).await;
    let first = f.running()[0].clone();
    f.crash(&first);
    r.tick(&specs, s(3)).await;
    assert_eq!(r.endpoints().borrow()["equipe/web"].len(), 1);
    run(&mut r, &specs, 4, 8).await;
    assert_eq!(r.endpoints().borrow()["equipe/web"].len(), 2);
}

#[tokio::test]
async fn a_restart_goes_through_copies_one_by_one() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = many("a", 2);
    run(&mut r, &specs, 0, 3).await;
    let before = f.running();
    let (ns, name) = web();
    r.restart(&ns, &name);
    for t in 3..40 {
        r.tick(&specs, s(t)).await;
        assert!(r.endpoints().borrow()["equipe/web"].len() >= 2, "à {t} s");
    }
    assert_eq!(f.running().len(), 2);
    assert!(f.running().iter().all(|i| !before.contains(i)));
}

fn unlock(v: &Vault) {
    *v.0.lock().unwrap() = Some([("cle".to_owned(), "42".to_owned())].into());
}

fn with_cache(name: &str, tag: &str) -> ServiceSpec {
    let mut s = svc(name, tag);
    let cache = SideSpec {
        image: s.image.clone(),
        resources: s.resources,
        image_exceptions: vec![],
        probe_tcp: Some(6379),
        command: None,
        args: None,
        tmpfs: vec![],
        env: [("CLE".to_owned(), EnvValue::Secret("cle".parse().unwrap()))].into(),
        secret_files: BTreeMap::new(),
        volumes: BTreeMap::new(),
        configs: BTreeMap::new(),
        config_files: BTreeMap::new(),
    };
    s.containers.insert("cache".parse().unwrap(), cache);
    s
}

#[tokio::test]
async fn an_added_container_gets_its_own_secrets_and_only_them() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = [with_cache("web", "a")];
    r.tick(&specs, s(0)).await;
    assert!(f.running().is_empty(), "verrouillé : rien ne part");
    unlock(&v);
    r.tick(&specs, s(1)).await;
    let log = f.log();
    assert!(
        log[0].starts_with("create ") && log[0].ends_with("env=[]"),
        "{log:?}"
    );
    assert_eq!(log[1], "avec cache env=[(\"CLE\", \"42\")] files=[]");
}

#[tokio::test]
async fn changing_an_added_container_replaces_the_instance() {
    let (f, v) = (Fake::default(), Vault::default());
    unlock(&v);
    let mut r = new(&f, &v);
    let mut web = with_cache("web", "a");
    r.tick(&[web.clone()], s(0)).await;
    r.tick(&[web.clone()], s(1)).await;
    assert_eq!(f.w().created.len(), 1);
    let cache = web.containers.values_mut().next().unwrap();
    cache.resources.memory = Memory(99 * MIB);
    r.tick(&[web.clone()], s(2)).await;
    assert_eq!(f.w().created.len(), 2);
}

#[tokio::test]
async fn a_fallen_container_is_reported_while_the_service_goes_on() {
    let (f, v) = (Fake::default(), Vault::default());
    unlock(&v);
    let mut r = new(&f, &v);
    let specs = [with_cache("web", "a"), svc("seul", "a")];
    for t in 0..3 {
        r.tick(&specs, s(t)).await;
    }
    assert!(f.log().iter().any(|l| l.starts_with("veille web-")));
    f.w().fallen.insert("web-".into(), "cache".into());
    r.tick(&specs, s(3)).await;
    let st = &r.status()["equipe/web"];
    assert_eq!(st.message.as_deref(), Some("conteneur `cache` arrêté"));
    assert!(st.problem && st.ready.len() == 1);
    f.w().fallen.clear();
    r.tick(&specs, s(4)).await;
    assert_eq!(r.status()["equipe/web"].message, None);
    assert!(!f.log().iter().any(|l| l.starts_with("veille seul-")));
}

/// `web` et `api` en marche, puis leur nouvelle version envoyée ensemble.
/// `libre` : place laissée dans l'équipe, en Mio.
async fn deux_mises_a_jour(
    f: &Fake,
    r: &mut Reconciler<Fake, Vault, Fake>,
    libre: Option<u64>,
) -> [ServiceSpec; 2] {
    run(r, &[svc("api", "a"), svc("web", "a")], 0, 3).await;
    assert_eq!(f.running().len(), 2);
    let equipe = NamespacePath::from_str("equipe").unwrap();
    let quotas = libre.map(|l| (equipe, l * MIB));
    r.set_quotas(quotas.into_iter().collect());
    let neuves = [svc("api", "b"), svc("web", "b")];
    r.tick(&neuves, s(3)).await;
    neuves
}

/// Le plus d'instances ensemble jusqu'à ce que les deux soient à jour.
async fn jusqu_au_bout(
    f: &Fake,
    r: &mut Reconciler<Fake, Vault, Fake>,
    specs: &[ServiceSpec],
) -> usize {
    let mut plus = f.running().len();
    for t in 4..60 {
        r.tick(specs, s(t)).await;
        plus = plus.max(f.running().len());
        let prets = r.status().values().filter(|s| !s.ready.is_empty()).count();
        assert_eq!(prets, 2, "un service ne sert plus");
    }
    assert_eq!(f.running().len(), 2);
    plus
}

#[tokio::test]
async fn full_team_updates_one_service_at_a_time() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    let specs = deux_mises_a_jour(&f, &mut r, Some(0)).await;
    assert_eq!(f.running().len(), 3);
    let attend = r.status()["equipe/web"].clone();
    let texte = attend.message.unwrap();
    assert!(texte.contains("autre mise à jour"), "{texte}");
    assert!(!attend.problem);
    assert_eq!(jusqu_au_bout(&f, &mut r, &specs).await, 3);
    let neufs = f.w().created.iter().filter(|c| c.1 == "sha256:b").count();
    assert_eq!(neufs, 2, "les deux sont passées");
}

#[tokio::test]
async fn a_team_with_room_updates_in_parallel() {
    // La seconde ne tient plus si la première prend la place : 256 Mio chacune.
    for (libre, ensemble) in [(512, 4), (511, 3)] {
        let (f, v) = (Fake::default(), Vault::default());
        let mut r = new(&f, &v);
        let specs = deux_mises_a_jour(&f, &mut r, Some(libre)).await;
        assert_eq!(f.running().len(), ensemble, "{libre}");
        assert_eq!(jusqu_au_bout(&f, &mut r, &specs).await, ensemble);
    }
}

#[tokio::test]
async fn without_quota_nothing_waits() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    deux_mises_a_jour(&f, &mut r, None).await;
    assert_eq!(f.running().len(), 4);
}

#[tokio::test]
async fn a_failing_version_lets_the_next_one_through() {
    let (f, v) = (Fake::default(), Vault::default());
    let mut r = new(&f, &v);
    // La première, dans l'ordre des noms, n'est jamais prête.
    let specs = deux_mises_a_jour(&f, &mut r, Some(0)).await;
    let ratee = f.running().into_iter().find(|i| {
        let w = f.w();
        i.starts_with("api") && w.created.iter().any(|c| c.0 == *i && c.1 == "sha256:b")
    });
    let ratee = ratee.unwrap();
    f.w().unhealthy.insert(ratee.clone());
    run(&mut r, &specs, 4, 100).await;
    assert!(!f.running().contains(&ratee));
    let etat = r.status();
    assert!(etat["equipe/api"].problem);
    let web = &etat["equipe/web"].ready[0];
    let w = f.w();
    let sert = w.created.iter().find(|c| c.0 == *web).unwrap();
    assert_eq!(sert.1, "sha256:b");
}
