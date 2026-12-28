//! Copies automatiques, avec une horloge que le test règle.

use ruche_api::Trail;
use ruche_state::Forme;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::super::horaire::Horloge;
use super::super::machine::MACHINE;
use super::*;

/// 28 décembre 2026, 02:00 UTC : 03:00 à Paris.
const NUIT: i64 = 1_798_423_200;
const JOUR: i64 = 24 * 3600;
const HEURE: &str = "heure = \"03:00\"\nfuseau = \"Europe/Paris\"\n";

#[derive(Debug, Clone, Copy)]
struct Temps {
    heure: i64,
    ecoule: u64,
    sauts: u32,
}

/// Avancée ou déréglée à la main.
#[derive(Debug)]
struct Fausse(watch::Sender<Temps>);

impl Fausse {
    fn new(heure: i64) -> Arc<Self> {
        let t = Temps {
            heure,
            ecoule: 0,
            sauts: 0,
        };
        Arc::new(Fausse(watch::Sender::new(t)))
    }

    /// Le temps passe jusqu'à cette heure.
    fn passe(&self, heure: i64) {
        self.0.send_modify(|t| {
            t.ecoule += u64::try_from(heure - t.heure).unwrap();
            t.heure = heure;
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
}

fn suivre(coffre: &Arc<Coffre>, h: &Arc<Fausse>, audit: &Arc<FileTrail>) -> JoinHandle<()> {
    let (coffre, h, audit) = (coffre.clone(), h.clone(), audit.clone());
    tokio::spawn(async move { coffre.suivre_l_horaire(&*h, &*audit).await })
}

impl Essais {
    /// Le disque `coffre`, avec cet horaire.
    async fn disque_a(&self, quand: &str) {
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
async fn prevue(e: &Essais, coffre: &Coffre, service: &str, heure: i64) {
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
