//! Copies automatiques, avec une horloge que le test règle.

use std::time::SystemTime;

use ruche_api::Trail;
use ruche_runtime::montages::Montes;
use ruche_state::Forme;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::super::horaire::Horloge;
use super::super::machine::MACHINE;
use super::*;

/// 28 décembre 2026, 02:00 UTC : 03:00 à Paris.
pub(super) const NUIT: i64 = 1_798_423_200;
pub(super) const JOUR: i64 = 24 * 3600;
pub(super) const HEURE: &str = "heure = \"03:00\"\nfuseau = \"Europe/Paris\"\n";

#[derive(Debug, Clone, Copy)]
struct Temps {
    heure: i64,
    ecoule: u64,
    sauts: u32,
}

/// Avancée ou déréglée à la main.
#[derive(Debug)]
pub(super) struct Fausse(watch::Sender<Temps>, watch::Sender<Montes>);

impl Fausse {
    pub(super) fn new(heure: i64) -> Arc<Self> {
        let t = Temps {
            heure,
            ecoule: 0,
            sauts: 0,
        };
        Arc::new(Fausse(watch::Sender::new(t), watch::Sender::default()))
    }

    /// Le temps passe jusqu'à cette heure.
    pub(super) fn passe(&self, heure: i64) {
        self.0.send_modify(|t| {
            t.ecoule += u64::try_from(heure - t.heure).unwrap();
            t.heure = heure;
        });
    }

    /// Un disque se monte là.
    fn monte(&self, dossier: &Path) {
        self.1.send_modify(|m| {
            m.insert(m.len() as u64 + 1, dossier.to_owned());
        });
    }

    /// Quelqu'un change l'heure.
    fn regle(&self, heure: i64) {
        self.0.send_modify(|t| {
            t.heure = heure;
            t.sauts += 1;
        });
    }
}

impl Horloge for Fausse {
    fn maintenant(&self) -> i64 {
        self.0.borrow().heure
    }

    fn ecoule(&self) -> Duration {
        Duration::from_secs(self.0.borrow().ecoule)
    }

    fn jusqu_a(&self, heure: Option<i64>) -> BoxFuture<'_, ()> {
        let mut vu = self.0.subscribe();
        let sauts = vu.borrow().sauts;
        Box::pin(async move {
            let fini = |t: &Temps| t.sauts != sauts || heure.is_some_and(|h| t.heure >= h);
            let _ = vu.wait_for(fini).await;
        })
    }

    fn pendant(&self, duree: Duration) -> BoxFuture<'_, ()> {
        let mut vu = self.0.subscribe();
        let fin = vu.borrow().ecoule + duree.as_secs();
        Box::pin(async move {
            let _ = vu.wait_for(|t| t.ecoule >= fin).await;
        })
    }

    fn montes(&self) -> Montes {
        self.1.borrow().clone()
    }

    fn montage(&self) -> BoxFuture<'_, ()> {
        let mut vu = self.1.subscribe();
        Box::pin(async move {
            let _ = vu.changed().await;
        })
    }
}

pub(super) fn suivre(
    coffre: &Arc<Coffre>,
    h: &Arc<Fausse>,
    audit: &Arc<FileTrail>,
) -> JoinHandle<()> {
    let (coffre, h, audit) = (coffre.clone(), h.clone(), audit.clone());
    tokio::spawn(async move { coffre.suivre_l_horaire(&*h, &*audit).await })
}

impl Essais {
    /// Le disque `coffre`, avec cet horaire.
    pub(super) async fn disque_a(&self, quand: &str) {
        let dossier = self.disque.path().display();
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"{dossier}\"\nusage = \"sauvegarde\"\n{quand}",
        ))
        .await;
    }

    /// Passages inscrits dans l'audit : qui, et sur quoi.
    fn passages(&self) -> Vec<(String, String)> {
        let mut vus = vec![];
        let mut noter = |e: ruche_audit::LoggedEntry| {
            if e.action == "sauvegarde-lancer" {
                vus.push((e.actor, e.target));
            }
        };
        self.audit.visit(&mut noter).unwrap();
        vus
    }

    fn faite(&self, service: &str) -> Option<String> {
        let t = self.coffre.suivis().lire();
        match &t.get(service)?.get("coffre")?.essai {
            Essai::Faite(c) => Some(c.instantane.clone()),
            _ => None,
        }
    }

    fn copie_de(&self, coffre: &Coffre, service: &str) -> Value {
        let l = coffre.tableau().into_iter();
        let l = l.filter(|l| l["service"] == service).collect::<Vec<_>>();
        l.first().map_or(Value::Null, |l| l["copies"][0].clone())
    }
}

/// Attend que la prochaine copie prévue soit à cette heure.
pub(super) async fn prevue(e: &Essais, coffre: &Coffre, service: &str, heure: i64) {
    attendre(|| e.copie_de(coffre, service)["prochaine"] == heure).await;
}

/// L'horaire du disque emporte les services et l'état, par le même chemin qu'à la main,
/// au nom de Ruche. Le service qui a le sien le suit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_run_copies_services_then_state() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    e.fichiers("appli", "toutes_les = \"24h\"\n").await;
    let h = Fausse::new(NUIT - JOUR / 2);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    prevue(&e, &e.coffre, MACHINE, NUIT).await;
    // Minuit UTC.
    prevue(&e, &e.coffre, "m/appli", NUIT - 2 * 3600).await;
    assert!(e.passages().is_empty() && vide(e.disque.path()));

    h.passe(NUIT - 2 * 3600);
    prevue(&e, &e.coffre, "m/appli", NUIT + 22 * 3600).await;
    assert!(e.faite("m/appli").is_some() && e.faite("m/site").is_none());
    assert!(e.faite(MACHINE).is_some(), "l'état part avec");

    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    assert!(e.faite("m/site").is_some());
    let passage = ("ruche".to_owned(), "plateforme".to_owned());
    assert_eq!(e.passages(), vec![passage; 2]);
    e.relire().await;

    e.coffre.arreter().await;
    boucle.await.unwrap();
}

/// Sans horaire, rien ne part, et c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_starts_without_a_schedule() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let h = Fausse::new(NUIT);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.passe(NUIT + 30 * JOUR);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(vide(e.disque.path()) && e.passages().is_empty());
    let c = e.copie_de(&e.coffre, "m/site");
    assert_eq!(
        (&c["horaire"], &c["prochaine"]),
        (&json!(false), &Value::Null)
    );
    // Un horaire ajouté en marche est suivi, à partir de là.
    e.disque_a(HEURE).await;
    prevue(&e, &e.coffre, "m/site", NUIT + 31 * JOUR).await;
    assert!(vide(e.disque.path()));
    boucle.abort();
}

/// Un passage plus long que son intervalle, et une copie demandée au même moment :
/// jamais deux à la fois, et un seul rattrapage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_two_at_once() {
    let e = Essais::new().await;
    let [dedans, deux, fois, va] =
        ["dedans", "deux", "fois", "va"].map(|n| e.env.dir.path().join(n));
    let script = format!(
        "mkdir {0} || touch {1}; echo x >> {2}; while ! test -e {3}; do sleep 0.05; done; rmdir {0}; echo donnees",
        dedans.display(),
        deux.display(),
        fois.display(),
        va.display()
    );
    e.export("base", &script).await;
    e.disque_a("toutes_les = \"1h\"\n").await;
    let h = Fausse::new(NUIT + 60);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/base", NUIT + 3600).await;
    h.passe(NUIT + 3600);
    attendre(|| dedans.exists()).await;
    // Trois heures sonnent pendant ce temps, et quelqu'un lance tout.
    let coffre = e.coffre.clone();
    let main = tokio::spawn(async move { coffre.tout(&[cle_de("base")]).await });
    for n in 2..=4 {
        h.passe(NUIT + n * 3600);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(&va, "").unwrap();
    main.await.unwrap();
    prevue(&e, &e.coffre, "m/base", NUIT + 5 * 3600).await;
    assert!(!deux.exists(), "deux copies à la fois");
    let fois = std::fs::read_to_string(&fois).unwrap();
    assert_eq!(fois.lines().count(), 3, "à l'heure, à la main, rattrapée");
    assert_eq!(e.passages().len(), 2);
    boucle.abort();
}

/// Verrouillé à l'heure dite : rien n'est essayé, c'est dit, et une seule copie part
/// après `ruche unlock`, une fois les services revenus.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_ruche_waits_and_says_so() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let ring = e.env.restarted();
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), ring.clone());
    let h = Fausse::new(NUIT - 60);
    let boucle = suivre(&coffre, &h, &e.audit);
    prevue(&e, &coffre, "m/site", NUIT).await;
    h.passe(NUIT + 3 * JOUR);
    attendre(|| e.copie_de(&coffre, "m/site")["verrouille"] == true).await;
    assert!(vide(e.disque.path()) && e.passages().is_empty());
    assert_eq!(e.copie_de(&coffre, "m/site")["etat"], "jamais");

    ring.unlock(&e.env.shares[..2]).unwrap();
    let retour = NUIT + 3 * JOUR + 300;
    prevue(&e, &coffre, "m/site", retour).await;
    assert!(vide(e.disque.path()), "les services reviennent d'abord");
    h.passe(retour);
    prevue(&e, &coffre, "m/site", NUIT + 4 * JOUR).await;
    assert_eq!(e.passages().len(), 1);
    assert_eq!(coffre.suivis().lire()["m/site"].len(), 1);
    assert_eq!(e.relire().await.len(), 3, "l'état, le service, l'état");
    boucle.abort();
}

/// Éteinte à l'heure dite, puis coupée en plein rattrapage : la copie se refait une
/// fois, et une seule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cut_by_a_stop_is_caught_up_after_it() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    let la = e.env.dir.path().join("la");
    e.export("base", &format!("touch {}; sleep 60", la.display()))
        .await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/base", NUIT).await;
    h.passe(NUIT);
    attendre(|| la.exists()).await;
    e.coffre.arreter().await;
    boucle.await.unwrap();

    e.export("base", "echo bon").await;
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(NUIT + 2 * JOUR + 3600);
    let boucle = suivre(&coffre, &h, &e.audit);
    let retour = NUIT + 2 * JOUR + 3600 + 300;
    prevue(&e, &coffre, "m/base", retour).await;
    h.passe(retour);
    prevue(&e, &coffre, "m/base", NUIT + 3 * JOUR).await;
    assert_eq!(e.passages().len(), 2);
    let s = coffre.suivis().lire()["m/base"]["coffre"].clone();
    assert!(s.bonne.is_some(), "{s:?}");
    boucle.abort();
}

/// Coupé au milieu d'un passage : au retour, seul ce qui n'était pas fait part, puis
/// l'état.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cut_in_the_middle_goes_on_where_it_stopped() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    let [fois, la] = ["fois", "la"].map(|n| e.env.dir.path().join(n));
    let premier = format!("echo x >> {}; echo a", fois.display());
    e.export("a", &premier).await;
    e.export("b", &format!("touch {}; sleep 60", la.display()))
        .await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/b", NUIT).await;
    h.passe(NUIT);
    attendre(|| la.exists()).await;
    e.coffre.arreter().await;
    boucle.await.unwrap();

    e.export("b", "echo bon").await;
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(NUIT + 3600);
    let boucle = suivre(&coffre, &h, &e.audit);
    prevue(&e, &coffre, "m/b", NUIT + 3900).await;
    prevue(&e, &coffre, MACHINE, NUIT + 3900).await;
    prevue(&e, &coffre, "m/a", NUIT + JOUR).await;
    h.passe(NUIT + 3900);
    prevue(&e, &coffre, "m/b", NUIT + JOUR).await;
    prevue(&e, &coffre, MACHINE, NUIT + JOUR).await;
    let fois = std::fs::read_to_string(&fois).unwrap();
    assert_eq!(fois.lines().count(), 1, "`a` n'est pas refait");
    assert!(coffre.suivis().lire()["m/b"]["coffre"].bonne.is_some());
    boucle.abort();
}

/// Au démarrage d'un cluster, la machine ne sait pas encore ce qu'elle fait tourner.
/// Dès qu'elle le sait, la copie manquée est prévue : ni oubliée, ni une heure après.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missed_run_is_planned_once_the_machine_knows_its_services() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    e.coffre.arreter().await;
    boucle.await.unwrap();

    // Sans registre, comme une copie de l'état qui n'a pas tout reçu.
    let forme = |temoin| e.env.state.changer_forme(Forme::Cluster { temoin });
    forme(false).await.unwrap();
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(NUIT + 7200);
    let boucle = suivre(&coffre, &h, &e.audit);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.copie_de(&coffre, "m/site")["prochaine"], Value::Null);
    e.en_cluster().await;
    forme(true).await.unwrap();
    forme(false).await.unwrap();
    prevue(&e, &coffre, "m/site", NUIT + 7500).await;
    boucle.abort();
}

/// L'heure reculée pendant l'attente : le réveil suit, sans copie en double.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_clock_moves_the_wake_up() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    h.regle(NUIT - 600);
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.passe(NUIT + 60);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.passages().len(), 1);
    // Trop loin en arrière pour attendre d'y revenir.
    h.regle(NUIT - 30 * JOUR + 60);
    prevue(&e, &e.coffre, "m/site", NUIT - 29 * JOUR).await;
    assert_eq!(e.passages().len(), 1);
    boucle.abort();
}

/// Dans un cluster, chaque machine ne prévoit que les siens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_machine_schedules_its_own_services() {
    let e = Essais::new().await;
    e.en_cluster().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    assert!(e.coffre.horaires_voulus().unwrap().contains_key("m/site"));
    let o = {
        let state = e.env.state.read();
        state.get(&cle_de("site")).unwrap().value.clone()
    };
    let ruche_config::Object::Service(mut s) = o else {
        unreachable!()
    };
    s.node = Some("dsm01".parse().unwrap());
    let put = Command::Put(Box::new(ruche_config::Object::Service(s)));
    e.env.state.write(put).await.unwrap();
    let voulus = e.coffre.horaires_voulus().unwrap();
    assert_eq!(voulus.keys().collect::<Vec<_>>(), [MACHINE]);
}

/// Une copie ratée est dite manquée, et la suivante reste prévue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_run_is_shown_and_the_next_one_stays() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.export("base", "exit 3").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/base", NUIT).await;
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/base", NUIT + JOUR).await;
    let c = e.copie_de(&e.coffre, "m/base");
    assert_eq!(c["etat"], "manquee", "{c}");
    assert!(c["raison"].as_str().unwrap().contains("code 3"), "{c}");
    boucle.abort();
}

const MINUTE: i64 = 60;

/// Un disque qu'on débranche et rebranche.
struct Prise(PathBuf);

impl Prise {
    /// Le débranche.
    fn tirer(e: &Essais) -> Prise {
        let ailleurs = e.disque.path().with_extension("debranche");
        std::fs::rename(e.disque.path(), &ailleurs).unwrap();
        Prise(ailleurs)
    }

    fn remettre(self, e: &Essais) {
        std::fs::rename(self.0, e.disque.path()).unwrap();
    }
}

fn arrets(e: &Essais) -> usize {
    let a = e.hote.arrets.lock().unwrap();
    a.iter().filter(|a| **a == "arrêté").count()
}

/// Disque débranché : 15 min, 30 min, 1 h, puis toutes les 2 h, sans dépasser le passage
/// suivant. Le service n'est jamais arrêté pour rien.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_copy_is_tried_again_less_and_less_often() {
    let e = Essais::new().await;
    e.disque_a("toutes_les = \"8h\"\n").await;
    e.fichiers("site", "arret = true\n").await;
    let h = Fausse::new(NUIT + MINUTE);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    let debut = NUIT + 6 * 3600;
    prevue(&e, &e.coffre, "m/site", debut).await;
    let _prise = Prise::tirer(&e);
    let mut quand = debut;
    h.passe(quand);
    for attente in [15, 30, 60, 120, 120, 120] {
        quand += attente * MINUTE;
        prevue(&e, &e.coffre, "m/site", quand).await;
        let c = e.copie_de(&e.coffre, "m/site");
        assert_eq!(
            (&c["encore"], &c["etat"]),
            (&json!(true), &json!("manquee"))
        );
        h.passe(quand);
    }
    // Le suivant tomberait après l'heure prévue.
    prevue(&e, &e.coffre, "m/site", debut + 8 * 3600).await;
    let c = e.copie_de(&e.coffre, "m/site");
    assert_eq!(c["encore"], Value::Null, "{c}");
    assert_eq!(arrets(&e), 0, "le disque n'était pas là");
    // Sept essais, un seul passage manqué.
    assert_eq!(e.passages().len(), 7);
    assert_eq!(e.essai("site").manques, 1);
    boucle.abort();
}

/// Revenu entre-temps : la copie se fait une fois, l'état la suit, et plus rien jusqu'au
/// passage suivant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_makes_the_copy_and_the_state_once() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    e.fichiers("appli", "").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    let prise = Prise::tirer(&e);
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + 15 * MINUTE).await;
    prevue(&e, &e.coffre, MACHINE, NUIT + 15 * MINUTE).await;
    prise.remettre(&e);
    // Quelqu'un en refait une à la main : elle n'est plus à réessayer.
    e.copier("appli").await.unwrap();
    prevue(&e, &e.coffre, "m/appli", NUIT + JOUR).await;
    h.passe(NUIT + 15 * MINUTE);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    prevue(&e, &e.coffre, MACHINE, NUIT + JOUR).await;
    h.passe(NUIT + 12 * 3600);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.passages().len(), 2);
    assert_eq!(e.relire().await.len(), 3, "deux services, et l'état");
    assert_eq!(e.essai("site").manques, 0);
    boucle.abort();
}

/// Le noyau annonce le disque : la copie part aussitôt. Un autre disque ne compte pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugged_disk_starts_the_missed_copy() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    let prise = Prise::tirer(&e);
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + 15 * MINUTE).await;
    h.monte(Path::new("/mnt/photos"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.passages().len(), 1);
    prise.remettre(&e);
    h.monte(e.disque.path());
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    assert!(e.faite("m/site").is_some());
    assert_eq!(e.passages().len(), 2);
    boucle.abort();
}

/// Un service qui s'arrête pour sa copie ne s'arrête qu'une fois de plus en dehors de son
/// heure, même si le disque lâche encore.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_service_is_tried_again_only_once() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "arret = true\n").await;
    e.copier("site").await.unwrap();
    assert_eq!(arrets(&e), 1);
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    let gel = e.disque.path().join("gel");
    let geler = |contenu: &str| {
        let _ = std::fs::remove_dir(&gel);
        std::fs::write(e.hote.volumes.join("v/neuf"), contenu).unwrap();
        *e.hote.gele.lock().unwrap() = Some(gel.clone());
    };
    geler("un");
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + 15 * MINUTE).await;
    assert_eq!(arrets(&e), 2);
    geler("deux");
    h.passe(NUIT + 15 * MINUTE);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    assert_eq!(arrets(&e), 3);
    assert_eq!(e.essai("site").echec.unwrap().code, "R1720");
    std::fs::remove_dir(&gel).unwrap();
    boucle.abort();
}

/// Le verrou d'un autre programme, ou celui qu'une coupure a laissé, passe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_repository_is_tried_again() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    // Illisible, il compte comme celui d'un autre tant qu'il est récent.
    let verrou = e.depot().join("locks").join("a".repeat(64));
    std::fs::write(&verrou, "abime").unwrap();
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + 15 * MINUTE).await;
    assert_eq!(e.essai("site").echec.unwrap().code, "R1740");
    std::fs::remove_file(&verrou).unwrap();
    h.passe(NUIT + 15 * MINUTE);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    assert_eq!(e.essai("site").echec, None);
    boucle.abort();
}

/// Un droit refusé, ou un disque retiré, ne se réessaie pas.
#[test]
fn only_what_can_pass_is_tried_again() {
    for code in ["R1400", "R1720", "R1721", "R1740", "R1742"] {
        assert!(Echec::new(code, "").passager(), "{code}");
        assert!(!Echec::new(code, "").fixe(true).passager(), "{code}");
    }
    for code in ["R1722", "R1723", "R1726", "R1727"] {
        assert!(!Echec::new(code, "").passager(), "{code}");
    }
}

/// Un essai prévu survit à un redémarrage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planned_retry_survives_a_restart() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    let prise = Prise::tirer(&e);
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + 15 * MINUTE).await;
    e.coffre.arreter().await;
    boucle.await.unwrap();
    prise.remettre(&e);
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(NUIT + 20 * MINUTE);
    let boucle = suivre(&coffre, &h, &e.audit);
    let retour = NUIT + 25 * MINUTE;
    prevue(&e, &coffre, "m/site", retour).await;
    h.passe(retour);
    prevue(&e, &coffre, "m/site", NUIT + JOUR).await;
    assert!(coffre.suivis().faite("m/site", "coffre"));
    boucle.abort();
}

/// Ce que disent `ruche status`, `ruche sauvegarde` et les alertes : code et titre.
fn dits(e: &Essais) -> Vec<(String, String)> {
    let p = e.coffre.problemes().into_iter();
    let texte = |v: &Value| v.as_str().unwrap().to_owned();
    p.map(|p| (texte(&p["code"]), texte(&p["titre"]))).collect()
}

/// Une copie manquée peut se rattraper ; deux de suite se disent, une seule fois et sous le
/// même titre, même pendant un nouvel essai, jusqu'à la suivante qui réussit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alert_after_two_missed_copies() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let prise = Prise::tirer(&e);
    let compter = |jour| {
        let quand = u64::try_from(NUIT + jour * JOUR).unwrap();
        e.coffre.suivis().passage("m/site", "coffre", quand);
    };
    let manquees = |titre: &str| ("R1670".to_owned(), titre.to_owned());
    let site = manquees("m/site : copies prévues manquées sur « coffre »");
    assert!(e.copier("site").await.is_err());
    compter(20_000);
    assert!(!dits(&e).contains(&site), "une seule");
    assert!(e.copier("site").await.is_err());
    compter(20_001);
    assert!(dits(&e).contains(&site), "{:?}", dits(&e));
    let p = e.coffre.problemes();
    assert!(
        p[0]["detail"].as_str().unwrap().contains("2 passages"),
        "{p:?}"
    );
    assert!(p[0]["detail"].as_str().unwrap().contains("R1720"), "{p:?}");
    e.coffre.suivis().commence("m/site", "coffre");
    assert!(dits(&e).contains(&site), "essayer encore n'est pas réussir");

    // Tous pour la même raison : une ligne pour le disque.
    e.fichiers("appli", "").await;
    for s in ["site", "appli"] {
        assert!(e.copier(s).await.is_err());
        for jour in 20_002..20_004 {
            let quand = u64::try_from(NUIT + jour * JOUR).unwrap();
            e.coffre
                .suivis()
                .passage(&format!("m/{s}"), "coffre", quand);
        }
    }
    let r1670: Vec<_> = dits(&e).into_iter().filter(|(c, _)| c == "R1670").collect();
    assert_eq!(r1670, [manquees("copies prévues manquées sur « coffre »")]);

    prise.remettre(&e);
    e.copier("site").await.unwrap();
    e.copier("appli").await.unwrap();
    assert!(dits(&e).iter().all(|(c, _)| c != "R1670"), "{:?}", dits(&e));
}

/// Un disque de cette machine ne protège ni du vol ni du feu. Une autre machine, si.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_machine_only_is_flagged() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    let la = |e: &Essais| dits(e).iter().any(|(c, _)| c == "W1673");
    assert!(la(&e));
    e.poser(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"nas\"\nexport = \"/copies\"\nusage = \"sauvegarde\"\n",
    )
    .await;
    assert!(la(&e), "déclaré, mais rien n'y va");
    let deux = "[sauvegarde]\nvers = [\"coffre\", \"loin\"]\n";
    e.service("site", "exemple.org/site", deux).await;
    assert!(!la(&e), "{:?}", dits(&e));
}

/// Un service qui garde des données et n'est copié nulle part se dit une fois. Sans disque
/// de sauvegarde, rien : l'avis déjà sur la ligne du service suffit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_backup_is_flagged() {
    let e = Essais::new().await;
    e.service("site", "exemple.org/site", "").await;
    let p = e.coffre.problemes();
    assert_eq!(p.len(), 1, "{p:?}");
    assert_eq!(
        (&p[0]["code"], &p[0]["dit"]),
        (&json!("W1672"), &json!(true))
    );
    assert!(p[0]["detail"].as_str().unwrap().contains("m/site"));
    // Un disque, mais ni horaire ni copie.
    e.fichiers("site", "").await;
    let jamais = (
        "W1672".to_owned(),
        "services jamais copiés, et sans horaire".to_owned(),
    );
    assert!(dits(&e).contains(&jamais), "{:?}", dits(&e));
    e.copier("site").await.unwrap();
    assert!(!dits(&e).contains(&jamais));

    let disque = ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "coffre".parse().unwrap(),
    };
    let ordre = Command::Delete(disque);
    e.env.state.write(ordre).await.unwrap();
    assert_eq!(dits(&e), []);
}

/// Au démarrage d'un cluster, cette machine ne sait pas encore ce qu'elle fait tourner :
/// l'horaire n'est pas connu, ce qui n'est pas « pas d'horaire ».
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_placement_is_not_shown_as_no_schedule() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let forme = Forme::Cluster { temoin: false };
    e.env.state.changer_forme(forme).await.unwrap();
    assert_eq!(e.coffre.horaires_voulus().map(|_| ()), None);
    let c = e.copie_de(&e.coffre, "m/site");
    assert_eq!(
        (&c["etat"], &c["horaire"]),
        (&json!("bonne"), &Value::Null),
        "{c}"
    );
}

/// Une copie écrite mais incomplète, une fois encore ; une vieille copie sans horaire ; un
/// disque qui se remplit ; un ménage arrêté.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_copies_full_disk_and_stopped_cleanup_are_told() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    let s = "[sauvegarde]\nvers = [\"coffre\"]\n";
    e.service("base", "exemple.org/postgres", s).await;
    e.copier("base").await.unwrap();
    assert_eq!(e.essai("base").bonne, None);
    let maintenant = SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let maintenant = maintenant.unwrap().as_secs();
    let la = |code: &str| dits(&e).iter().any(|(c, _)| c == code);
    for _ in 0..2 {
        assert!(!la("W1671"));
        // Une base copiée en marche, sans export : la copie a une alerte.
        e.coffre.suivis().passage("m/base", "coffre", maintenant);
    }
    assert!(la("W1671"), "{:?}", dits(&e));
    assert!(!la("R1670"), "elle est écrite");

    assert!(!la("W1674"));
    for j in 0..6 {
        let quand = maintenant + 1000 + j * 24 * 3600;
        let place = ((100 - 10 * j) << 30, 1000 << 30);
        e.coffre.suivis().relever("coffre", quand, place);
    }
    assert!(la("W1674"), "{:?}", dits(&e));

    let panne = Echec::new("R1741", "des index manquent");
    e.coffre.menage_fini("coffre", Err(panne));
    let titre = "ménage des copies sur « coffre » : les vieilles copies ne partent plus";
    assert!(
        dits(&e).contains(&("W1675".into(), titre.into())),
        "{:?}",
        dits(&e)
    );
}

/// Ce qu'une mise à jour doit laisser finir.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_in_progress_is_known_until_its_end() {
    let e = Essais::new().await;
    let va = e.env.dir.path().join("va");
    let script = format!(
        "while ! test -e {}; do sleep 0.05; done; echo a",
        va.display()
    );
    e.export("base", &script).await;
    assert_eq!(e.coffre.occupation(), None);
    let coffre = e.coffre.clone();
    let copie = tokio::spawn(async move { coffre.copier(&cle_de("base")).await });
    attendre(|| e.coffre.occupation() == Some("copie")).await;
    std::fs::write(&va, "").unwrap();
    copie.await.unwrap().unwrap();
    assert_eq!(e.coffre.occupation(), None);
}

/// Deux nuits de suite, l'état de Ruche seul ne part pas : l'horaire est celui du service,
/// qui, lui, est copié. Sans l'état, on ne remonte pas le serveur : c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_missed_with_a_service_schedule_is_told() {
    let e = Essais::new().await;
    e.fichiers("site", HEURE).await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/site", NUIT).await;
    let images = crate::driver::Paths::under(e.env.dir.path()).images;
    std::fs::write(images.join("services.json"), "abime").unwrap();
    let etat = || e.coffre.suivis().lire()[MACHINE]["coffre"].clone();
    let dit = || dits(&e).into_iter().find(|(c, _)| c == "R1670");
    h.passe(NUIT);
    prevue(&e, &e.coffre, "m/site", NUIT + JOUR).await;
    assert_eq!(etat().manques, 1, "{:?}", etat());
    h.passe(NUIT + JOUR);
    prevue(&e, &e.coffre, "m/site", NUIT + 2 * JOUR).await;
    assert!(e.essai("site").bonne.is_some());
    assert_eq!((etat().manques, e.essai("site").manques), (2, 0));
    assert!(dit().unwrap().1.starts_with("ruche/machine"), "{:?}", dit());
    boucle.abort();
}

/// Un serveur éteint chaque soir en pleine copie : rien n'est raté pour de bon, et rien
/// n'est jamais copié. Dit au bout d'un jour, pas dès la première coupure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_cut_night_after_night_is_told() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    // Ce qui rate avant la coupure compte aussi, une fois par nuit.
    e.export("a", "exit 3").await;
    let la = e.env.dir.path().join("la");
    e.export("b", &format!("touch {}; sleep 60", la.display()))
        .await;
    e.export("c", "echo jamais atteint").await;
    // La nuit du passage, comptée en vrai : l'âge se mesure à l'heure de la machine.
    let hier = SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    let hier = hier
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let debut = hier - (hier - NUIT).rem_euclid(JOUR);
    let mut coffre = e.coffre.clone();
    let r1670 = |c: &Coffre| {
        let p = c.problemes().into_iter().find(|p| p["code"] == "R1670");
        p.map(|p| p["detail"].as_str().unwrap().to_owned())
    };
    for nuit in 0..3 {
        // Vu la veille, éteint pendant la copie, rallumé le soir.
        let h = Fausse::new(debut + nuit * JOUR - 3600);
        if nuit > 0 {
            coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
        }
        let boucle = suivre(&coffre, &h, &e.audit);
        if nuit == 0 {
            prevue(&e, &coffre, "m/b", debut).await;
            h.passe(debut);
        } else {
            attendre(|| !e.copie_de(&coffre, "m/b")["prochaine"].is_null()).await;
            if nuit == 1 {
                // « a » a raté pour de bon ; une seule coupure, elle, n'est pas dite.
                let detail = r1670(&coffre).unwrap_or_default();
                assert!(!detail.contains("R1725"), "{detail}");
            }
            h.passe(debut + nuit * JOUR);
        }
        attendre(|| la.exists()).await;
        match nuit {
            // Coupure de courant : rien n'est noté, le suivi reste « en cours ».
            1 => {
                boucle.abort();
                let _ = boucle.await;
            }
            _ => {
                coffre.arreter().await;
                boucle.await.unwrap();
            }
        }
        std::fs::remove_file(&la).unwrap();
    }
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(debut + 3 * JOUR - 3600);
    let boucle = suivre(&coffre, &h, &e.audit);
    attendre(|| !e.copie_de(&coffre, "m/b")["prochaine"].is_null()).await;
    let detail = r1670(&coffre).expect("dit");
    assert!(detail.contains("m/b, m/c : R1725"), "{detail}");
    assert!(detail.contains("m/a : R1722"), "{detail}");
    // Enfin finie : réglé.
    for s in ["a", "b"] {
        e.export(s, "echo bon").await;
    }
    h.passe(debut + 3 * JOUR);
    attendre(|| r1670(&coffre).is_none()).await;
    boucle.abort();
}

/// Une machine qui rejoint un cluster pendant sa copie ne sait plus un moment ce qu'elle
/// fait tourner : le nouvel essai reste prévu.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_is_kept_while_the_placement_is_unknown() {
    let e = Essais::new().await;
    e.disque_a(HEURE).await;
    let [la, va] = ["la", "va"].map(|n| e.env.dir.path().join(n));
    let script = format!(
        "touch {}; while ! test -e {}; do sleep 0.05; done; echo a",
        la.display(),
        va.display()
    );
    e.export("base", &script).await;
    let h = Fausse::new(NUIT - 3600);
    let boucle = suivre(&e.coffre, &h, &e.audit);
    prevue(&e, &e.coffre, "m/base", NUIT).await;
    h.passe(NUIT);
    attendre(|| la.exists()).await;
    std::fs::create_dir(e.disque.path().join("gel")).unwrap();
    std::fs::write(&va, "").unwrap();
    let forme = Forme::Cluster { temoin: false };
    e.env.state.changer_forme(forme).await.unwrap();
    attendre(|| e.essai("base").echec.is_some_and(|e| e.code == "R1720")).await;
    let essai = || {
        let b = e.local.lire("coffre/horaire").unwrap().unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        v["essais"]["m/base"]["coffre"]["a"] == NUIT + 15 * MINUTE
    };
    attendre(essai).await;
    // Son heure venue, il attend encore de savoir : ni perdu, ni lancé pour rien.
    h.passe(NUIT + 20 * MINUTE);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(essai());
    std::fs::remove_dir(e.disque.path().join("gel")).unwrap();
    boucle.abort();
}
