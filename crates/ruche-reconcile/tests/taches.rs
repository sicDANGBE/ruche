//! Les tâches, avec une horloge et un pilote simulés.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ruche_config::{ConfigSpec, Object, Probe, ServiceSpec, TacheSpec};
use ruche_core::{Cpu, Issue, Memory, Name, NamespacePath, Resultat};
use ruche_reconcile::{
    Added, Driver, Fencer, ProbeFuture, RuntimeState, SecretError, Secrets, Taches,
};
use ruche_state::{Bus, Local, Store};

/// Lundi 28 décembre 2026, 02:00 à Paris.
const DEBUT: i64 = 1_798_419_600;
const H: i64 = 3600;

#[derive(Default)]
struct Monde {
    etats: BTreeMap<String, (RuntimeState, Option<i32>)>,
    crees: Vec<String>,
    env: Vec<(String, String)>,
    arrets: Vec<String>,
    refus: Option<String>,
}

#[derive(Clone, Default)]
struct Faux(Arc<Mutex<Monde>>);

impl Faux {
    fn m(&self) -> std::sync::MutexGuard<'_, Monde> {
        self.0.lock().unwrap()
    }

    fn crees(&self) -> usize {
        self.m().crees.len()
    }

    /// La dernière lancée finit.
    fn finir(&self, code: Option<i32>) {
        let mut m = self.m();
        let id = m.crees.last().unwrap().clone();
        m.etats.insert(id, (RuntimeState::Exited, code));
    }
}

impl Driver for Faux {
    async fn list(&self) -> Result<Vec<String>, String> {
        Ok(self.m().etats.keys().cloned().collect())
    }
    async fn create(
        &self,
        id: &str,
        _: &ServiceSpec,
        env: &[(String, String)],
        _: &[(String, String)],
        _: &[Added],
        _: Option<u64>,
    ) -> Result<(), String> {
        let mut m = self.m();
        if let Some(e) = &m.refus {
            return Err(e.clone());
        }
        m.crees.push(id.into());
        m.env = env.to_vec();
        m.etats.insert(id.into(), (RuntimeState::Running, None));
        Ok(())
    }
    async fn status(&self, id: &str) -> RuntimeState {
        self.m()
            .etats
            .get(id)
            .map_or(RuntimeState::Unknown, |e| e.0)
    }
    fn exit_code(&self, id: &str) -> Option<i32> {
        self.m().etats.get(id)?.1
    }
    async fn stop(&self, id: &str, _: Duration) -> Result<(), String> {
        let mut m = self.m();
        m.arrets.push(id.into());
        m.etats.insert(id.into(), (RuntimeState::Exited, Some(143)));
        Ok(())
    }
    async fn tend(&self, _: &str, _: &[Added]) -> Result<(), String> {
        Ok(())
    }
    async fn resize(&self, _: &str, _: Cpu, _: Memory) -> Result<(), String> {
        Ok(())
    }
    async fn remove(&self, id: &str) -> Result<(), String> {
        self.m().etats.remove(id);
        Ok(())
    }
    fn probe(&self, _: &str, _: &Probe, _: Duration) -> ProbeFuture {
        Box::pin(async { panic!("une tâche n'a pas de sonde") })
    }
}

#[derive(Clone, Default)]
struct Coffre(Arc<Mutex<bool>>);

impl Secrets for Coffre {
    fn resolve(&self, _: &NamespacePath, name: &Name) -> Result<String, SecretError> {
        match (*self.0.lock().unwrap(), name.as_str()) {
            (true, _) => Err(SecretError::Locked),
            (_, "absent") => Err(SecretError::Missing),
            _ => Ok("chut".into()),
        }
    }
    fn config(&self, _: &NamespacePath, _: &Name) -> Option<ConfigSpec> {
        None
    }
}

#[derive(Clone)]
struct Jeton;

impl Fencer for Jeton {
    async fn acquire(&self, _: &ServiceSpec) -> Result<u64, String> {
        Ok(1)
    }
}

struct Banc {
    faux: Faux,
    coffre: Coffre,
    dossier: tempfile::TempDir,
    taches: Option<Taches<Faux, Coffre, Jeton>>,
    voulues: Vec<TacheSpec>,
    arretees: BTreeSet<(NamespacePath, Name)>,
    t: i64,
}

fn tache(horaire: &str, fin: &str) -> TacheSpec {
    let t = format!(
        "api = \"ruche/v1\"\nkind = \"tache\"\nname = \"net\"\nnamespace = \"a/x\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[horaire]\n{horaire}\n{fin}",
        "0".repeat(64)
    );
    match ruche_config::load(std::path::Path::new("t"), &t)
        .unwrap()
        .object
    {
        Object::Tache(t) => t,
        o => panic!("{o:?}"),
    }
}

const TROIS_HEURES: &str = "heure = \"03:00\"\nfuseau = \"Europe/Paris\"\n";

impl Banc {
    fn new(horaire: &str) -> Banc {
        let mut b = Banc {
            faux: Faux::default(),
            coffre: Coffre::default(),
            dossier: tempfile::tempdir().unwrap(),
            taches: None,
            voulues: vec![tache(horaire, "")],
            arretees: BTreeSet::new(),
            t: DEBUT,
        };
        b.allumer();
        b
    }

    fn allumer(&mut self) {
        self.taches = None;
        let local = Local::ouvrir(self.dossier.path(), &Store::new(Bus::new(1))).unwrap();
        self.taches = Some(Taches::new(
            self.faux.clone(),
            self.coffre.clone(),
            Jeton,
            Arc::new(local),
        ));
    }

    /// Un passage à l'instant `t`, puis un autre une seconde après : le
    /// lancement a lieu à côté.
    async fn a(&mut self, t: i64) {
        self.demander(t, &[]).await;
    }

    async fn demander(&mut self, t: i64, demandes: &[&str]) {
        let d = demandes
            .iter()
            .map(|n| ("a/x".parse().unwrap(), n.parse().unwrap()));
        let taches = self.taches.as_mut().unwrap();
        taches
            .tick(&self.voulues, &self.arretees, d.collect(), t)
            .await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        taches
            .tick(&self.voulues, &self.arretees, BTreeSet::new(), t + 1)
            .await;
        self.t = t + 1;
    }

    fn issues(&self) -> Vec<Issue> {
        self.resultats().into_iter().map(|r| r.issue).collect()
    }

    fn resultats(&self) -> Vec<Resultat> {
        self.taches.as_ref().unwrap().etats(self.t)["a/x/net"]
            .resultats
            .clone()
    }
}

#[tokio::test]
async fn it_runs_once_at_its_time_and_keeps_its_result() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    let e = b.taches.as_ref().unwrap().etats(DEBUT)["a/x/net"].clone();
    assert_eq!(e.prochain, Some(DEBUT + H));
    b.a(DEBUT + H - 5).await;
    assert_eq!(b.faux.crees(), 0, "pas encore l'heure");
    b.a(DEBUT + H).await;
    assert_eq!(b.faux.crees(), 1);
    let e = b.taches.as_ref().unwrap().etats(b.t)["a/x/net"].clone();
    assert_eq!(e.en_cours.map(|c| c.debut), Some(DEBUT + H));
    b.faux.finir(Some(0));
    b.a(DEBUT + H + 60).await;
    assert_eq!(b.issues(), [Issue::Reussie]);
    let r = &b.resultats()[0];
    assert_eq!(
        (r.prevu, r.debut, r.fin),
        (Some(DEBUT + H), DEBUT + H, DEBUT + H + 60)
    );
    assert!(b.faux.m().etats.is_empty(), "l'instance est retirée");
    b.a(DEBUT + 2 * H).await;
    assert_eq!(b.faux.crees(), 1, "une seule fois");
    b.a(DEBUT + 25 * H).await;
    assert_eq!(b.faux.crees(), 2, "et le lendemain");
    b.faux.finir(Some(3));
    b.a(DEBUT + 25 * H + 9).await;
    assert_eq!(b.issues(), [Issue::Echec { code: Some(3) }, Issue::Reussie]);
}

#[tokio::test]
async fn only_the_last_ten_results_are_kept() {
    let mut b = Banc::new("toutes_les = \"1h\"");
    b.a(DEBUT).await;
    for n in 1..=12 {
        b.a(DEBUT + n * H).await;
        b.faux.finir(Some(n as i32));
        b.a(DEBUT + n * H + 10).await;
    }
    let i = b.issues();
    assert_eq!(i.len(), 10);
    assert_eq!(i[0], Issue::Echec { code: Some(12) });
    assert_eq!(i[9], Issue::Echec { code: Some(3) });
}

#[tokio::test]
async fn a_stop_gives_one_catch_up_within_the_delay() {
    let mut b = Banc::new(&format!("{TROIS_HEURES}rattrapage = \"2h\""));
    b.a(DEBUT).await;
    // Éteinte trois jours, rallumée une heure après le quatrième passage.
    b.allumer();
    b.a(DEBUT + 74 * H).await;
    assert_eq!(b.faux.crees(), 1, "une seule, pas quatre");
    let r = b.resultats();
    assert_eq!((r[0].issue.clone(), r[0].fois), (Issue::Manquee, 3));
    assert_eq!(r[0].prevu, Some(DEBUT + 49 * H), "le dernier manqué");
    b.faux.finir(Some(0));
    b.a(DEBUT + 74 * H + 5).await;
    assert_eq!(b.faux.crees(), 1);
}

#[tokio::test]
async fn too_late_is_written_and_not_run() {
    for (horaire, retard, lancees) in [
        (format!("{TROIS_HEURES}rattrapage = \"2h\""), 2 * H + 2, 0),
        (TROIS_HEURES.to_owned(), 90, 0),
        (TROIS_HEURES.to_owned(), 40, 1),
    ] {
        let mut b = Banc::new(&horaire);
        b.a(DEBUT).await;
        b.allumer();
        b.a(DEBUT + H + retard).await;
        assert_eq!(b.faux.crees(), lancees, "{horaire} {retard}");
        assert_eq!(b.issues() == [Issue::Manquee], lancees == 0);
    }
}

#[tokio::test]
async fn two_runs_never_overlap() {
    let mut b = Banc::new("toutes_les = \"1m\"");
    b.a(DEBUT).await;
    for n in 1..=4 {
        b.a(DEBUT + n * 60).await;
    }
    assert_eq!(b.faux.crees(), 1);
    let r = b.resultats();
    assert_eq!(
        (r[0].issue.clone(), r[0].fois, r.len()),
        (Issue::Sautee, 3, 1)
    );
    b.faux.finir(Some(0));
    b.a(DEBUT + 4 * 60 + 5).await;
    assert_eq!(b.faux.crees(), 1, "le passage sauté ne revient pas");
    b.a(DEBUT + 5 * 60).await;
    assert_eq!(b.faux.crees(), 2);
}

#[tokio::test]
async fn too_long_is_stopped() {
    let mut b = Banc::new(&format!("{TROIS_HEURES}duree_max = \"30m\""));
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.a(DEBUT + H + 1790).await;
    assert!(b.faux.m().arrets.is_empty());
    b.a(DEBUT + H + 1800).await;
    assert_eq!(b.faux.m().arrets.len(), 1);
    assert_eq!(b.issues(), [Issue::TropLongue]);
}

#[tokio::test]
async fn a_run_survives_a_restart_of_ruche() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.allumer();
    b.a(DEBUT + H + 20).await;
    assert_eq!(b.faux.crees(), 1, "reprise, pas doublée");
    b.faux.finir(Some(0));
    b.a(DEBUT + H + 40).await;
    assert_eq!(b.issues(), [Issue::Reussie]);
}

#[tokio::test]
async fn a_run_cut_by_a_reboot_is_said_interrupted() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.faux.finir(None);
    b.allumer();
    b.a(DEBUT + H + 20).await;
    assert_eq!(b.issues(), [Issue::Interrompue]);
    // De même si rien n'a eu le temps d'être créé.
    b.a(DEBUT + 25 * H).await;
    b.faux.m().etats.clear();
    b.allumer();
    b.a(DEBUT + 25 * H + 5).await;
    assert_eq!(b.issues()[0], Issue::Interrompue);
    assert_eq!(b.faux.crees(), 2);
}

#[tokio::test]
async fn locked_waits_then_gives_up() {
    let secret = "[secrets]\nmdp = \"/run/secrets/mdp\"\n";
    let mut b = Banc::new(TROIS_HEURES);
    b.voulues = vec![tache(&format!("{TROIS_HEURES}rattrapage = \"1h\""), secret)];
    *b.coffre.0.lock().unwrap() = true;
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    assert_eq!(b.faux.crees(), 0);
    let e = b.taches.as_ref().unwrap().etats(b.t)["a/x/net"].clone();
    assert!(e.message.unwrap().contains("verrouillé"));
    assert!(e.resultats.is_empty());
    *b.coffre.0.lock().unwrap() = false;
    b.a(DEBUT + H + 600).await;
    assert_eq!(b.faux.crees(), 1);
    b.faux.finir(Some(0));
    b.a(DEBUT + H + 700).await;
    let e = b.taches.as_ref().unwrap().etats(b.t)["a/x/net"].clone();
    assert_eq!(e.message, None);
    *b.coffre.0.lock().unwrap() = true;
    b.a(DEBUT + 25 * H).await;
    b.a(DEBUT + 27 * H).await;
    assert_eq!(b.issues(), [Issue::Manquee, Issue::Reussie]);
}

#[tokio::test]
async fn what_cannot_start_is_a_failure_that_says_why() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    b.faux.m().refus = Some("registre injoignable".into());
    b.a(DEBUT + H).await;
    let Issue::NonLancee { raison } = b.issues()[0].clone() else {
        panic!("{:?}", b.issues())
    };
    assert!(raison.contains("registre injoignable"));
    b.voulues = vec![tache(
        TROIS_HEURES,
        "[secrets]\nabsent = \"/run/secrets/a\"\n",
    )];
    b.a(DEBUT + 25 * H).await;
    let Issue::NonLancee { raison } = b.issues()[0].clone() else {
        panic!("{:?}", b.issues())
    };
    assert!(raison.contains("absent"));
}

#[tokio::test]
async fn it_runs_now_when_asked() {
    let mut b = Banc::new(TROIS_HEURES);
    b.demander(DEBUT, &["net", "inconnue"]).await;
    assert_eq!(b.faux.crees(), 1);
    b.demander(DEBUT + 10, &["net"]).await;
    assert_eq!(b.faux.crees(), 1, "déjà en cours");
    b.faux.finir(Some(0));
    b.a(DEBUT + 20).await;
    assert_eq!(b.resultats()[0].prevu, None);
    b.a(DEBUT + H).await;
    assert_eq!(b.faux.crees(), 2, "l'heure dite reste");
}

#[tokio::test]
async fn a_suspended_task_stops_and_catches_nothing_up() {
    let mut b = Banc::new(&format!("{TROIS_HEURES}rattrapage = \"6h\""));
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.arretees
        .insert(("a/x".parse().unwrap(), "net".parse().unwrap()));
    b.a(DEBUT + H + 5).await;
    assert_eq!(b.issues(), [Issue::Arretee]);
    let e = b.taches.as_ref().unwrap().etats(b.t)["a/x/net"].clone();
    assert_eq!(e.prochain, None);
    b.a(DEBUT + 25 * H).await;
    b.arretees.clear();
    b.a(DEBUT + 25 * H + 60).await;
    assert_eq!(b.faux.crees(), 1);
    assert_eq!(b.issues().len(), 1);
}

#[tokio::test]
async fn a_new_time_catches_nothing_up() {
    let mut b = Banc::new(&format!("{TROIS_HEURES}rattrapage = \"6h\""));
    b.a(DEBUT + 10 * H).await;
    let plus_tot = "heure = \"08:00\"\nfuseau = \"Europe/Paris\"\nrattrapage = \"12h\"";
    b.voulues = vec![tache(plus_tot, "")];
    b.a(DEBUT + 10 * H + 5).await;
    assert_eq!(b.faux.crees(), 0);
    assert!(b.issues().is_empty());
}

#[tokio::test]
async fn a_removed_task_leaves_nothing() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.voulues.clear();
    b.a(DEBUT + H + 5).await;
    b.a(DEBUT + H + 10).await;
    assert!(b.faux.m().etats.is_empty());
    assert!(b.taches.as_ref().unwrap().etats(b.t).is_empty());
    // Un reste inconnu, d'un Ruche arrêté brutalement.
    b.faux.m().etats.insert(
        "vieux-01234567-tache-5".into(),
        (RuntimeState::Running, None),
    );
    b.faux.m().etats.insert(
        "web-01234567-89abcdef-1".into(),
        (RuntimeState::Running, None),
    );
    b.allumer();
    b.a(DEBUT + H + 20).await;
    b.a(DEBUT + H + 30).await;
    let restent: Vec<String> = b.faux.m().etats.keys().cloned().collect();
    assert_eq!(
        restent,
        ["web-01234567-89abcdef-1"],
        "un service n'est pas touché"
    );
}

#[tokio::test]
async fn a_clock_set_back_does_not_run_twice() {
    let mut b = Banc::new(TROIS_HEURES);
    b.a(DEBUT).await;
    b.a(DEBUT + H).await;
    b.faux.finir(Some(0));
    b.a(DEBUT + H + 5).await;
    b.a(DEBUT + H - 120).await;
    b.a(DEBUT + H + 1).await;
    assert_eq!(b.faux.crees(), 1);
}
