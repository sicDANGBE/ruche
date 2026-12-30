//! Essais de restauration, sur des dossiers ordinaires. Les vraies instances :
//! `tests/coffre_vm.rs`.

use ruche_api::{Trail, TrailError};
use ruche_audit::AuditEntry;
use ruche_debug::trame::Trame;
use tokio::task::JoinHandle;

use super::super::essai::{Essai as Mise, Resultat};
use super::horaire::{Fausse, JOUR, NUIT};
use super::restaurer::{abimer, base, base_de, base_vers, demande, suite};
use super::*;

const SEMAINE: i64 = 7 * JOUR;
const FIDELE: &str = "sed 's/restrict a/restrict b/' > base";

impl Essais {
    pub(super) async fn mise(&self, a: i64) -> Mise {
        let k = cle_de("base");
        self.coffre.essayer_base(&k, None, a).await.unwrap()
    }

    /// Essaie `base` et `site`, leur disque débranché de plus en plus tard : tout est reporté,
    /// et rien n'est gardé.
    pub(super) async fn debrancher_en_route(&self, depot: &Path) {
        let fil = depot.with_file_name("debranche");
        let coupe = |n: u32| std::fs::write(&fil, n.to_string()).unwrap();
        let site = cle_de("site");
        let projet = "m".parse().unwrap();
        let mut vus = [0; 3];
        for n in 0..6 {
            coupe(n);
            let r = self.mise(NUIT).await;
            // Il a pu rendre juste ce qu'il fallait.
            if matches!(r.resultat, Resultat::Reporte(_)) {
                assert!(reporte(&r).contains("ne répond plus"), "{n} : {r:?}");
                vus[0] += 1;
            }
            coupe(n);
            let v = self.coffre.essayer_service(&site, None, NUIT).await;
            let v = v.unwrap();
            vus[1] += u32::from(v["resultat"] == "reporte");
            let suspects = super::relecture::codes(&self.coffre, "W1690");
            assert!(suspects.is_empty() && v["mauvais"] != true, "{n} : {v}");
            assert!(self.mauvais().is_empty(), "{n} : {:?}", self.mauvais());
            coupe(n);
            let v = self.coffre.essayer_projet(&projet, NUIT);
            let v = v.await.unwrap();
            vus[2] += u32::from(v["resultat"] == "reporte");
            assert!(
                v["resultat"] != "echec" && v["mauvais"] != true,
                "{n} : {v}"
            );
        }
        assert!(vus.iter().all(|n| *n > 1), "{vus:?}");
        std::fs::remove_file(&fil).unwrap();
    }

    /// Codes et titres de ce qui ne va pas dans les essais.
    pub(super) fn mauvais(&self) -> Vec<Value> {
        let p = self.coffre.problemes().into_iter();
        let codes = ["R1687", "W1688", "W1689"];
        p.filter(|p| codes.contains(&p["code"].as_str().unwrap()))
            .collect()
    }

    fn essai_dit(&self) -> Value {
        self.montre("m/base")
    }

    fn montre(&self, service: &str) -> Value {
        self.ligne_de(service)["essai"].clone()
    }

    fn reprise(&self, service: &str) -> Value {
        self.ligne_de(service)["reprise"].clone()
    }

    fn ligne_de(&self, service: &str) -> Value {
        let l = self.coffre.tableau().into_iter();
        l.filter(|l| l["service"] == service).collect::<Vec<_>>()[0].clone()
    }

    /// Le service et son volume n'ont pas bougé, et rien ne traîne.
    fn intacte(&self) {
        let v = self.volume_de("base");
        assert_eq!(std::fs::read_to_string(v.join("base")).unwrap(), "perdue\n");
        assert!(self.hote.arrets.lock().unwrap().is_empty());
        assert!(!self.hote.volumes.join("_neufs/m_base").exists());
        assert!(!self.hote.volumes.join("_gardes/m_base").exists());
    }

    /// Une base dont la recharge attend `va` ; elle dit `dedans`.
    pub(super) async fn lente(&self) -> [PathBuf; 2] {
        let f = ["dedans", "va"].map(|n| self.env.dir.path().join(n));
        let load = format!(
            "cat > base; touch {}; while ! test -e {}; do sleep 0.05; done",
            f[0].display(),
            f[1].display()
        );
        base(self, &load).await;
        f
    }

    pub(super) fn suivre_essais(&self, h: &Arc<Fausse>) -> JoinHandle<()> {
        suivre(&self.coffre, h, self.audit.clone())
    }

    /// Le calendrier est parti : rend la date du premier essai.
    pub(super) async fn premier_moment(&self, service: &str) -> i64 {
        let cle = format!("coffre/essai/{service}");
        attendre(|| self.local.lire(&cle).unwrap().is_some()).await;
        let moment = self.montre(service)["prochain"].as_i64();
        // Celui de l'horloge du test, et non de la machine : au même moment de la semaine.
        NUIT + (moment.unwrap() - NUIT).rem_euclid(SEMAINE)
    }

    /// Un essai du calendrier, réussi ou non : dit, et rien ne repart avant une heure.
    pub(super) async fn une_fois(&self, service: &str, audit: Arc<dyn Trail>) -> Value {
        let h = Fausse::new(NUIT);
        let boucle = suivre(&self.coffre, &h, audit);
        let moment = self.premier_moment(service).await;
        h.passe(moment);
        let vu = || {
            let v = self.montre(service);
            v["reporte"].is_string() || v["resultat"] != "jamais"
        };
        attendre(vu).await;
        let faits = (self.lances(), self.inscrits());
        assert!(faits.0 <= 1 && faits.1 <= 1, "{faits:?}");
        h.passe(moment + 3599);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!((self.lances(), self.inscrits()), faits);
        boucle.abort();
        self.montre(service)
    }

    /// Disques essayés, du plus ancien au plus récent, d'après ce qui est gardé.
    fn essayes(&self) -> Vec<String> {
        let garde = self.local.lire("coffre/essai/m/base").unwrap().unwrap();
        let garde: Value = serde_json::from_slice(&garde).unwrap();
        let essais = garde["essais"].as_array().unwrap().iter();
        essais
            .map(|e| e["disque"].as_str().unwrap().to_owned())
            .collect()
    }

    pub(super) fn lances(&self) -> usize {
        self.hote.a_part.load(SeqCst)
    }

    /// Essais automatiques inscrits dans l'audit.
    pub(super) fn inscrits(&self) -> usize {
        let mut n = 0;
        let mut noter = |e: ruche_audit::LoggedEntry| {
            n += usize::from(e.action == "sauvegarde-essayer" && e.actor == "ruche");
        };
        self.audit.visit(&mut noter).unwrap();
        n
    }
}

fn suivre(coffre: &Arc<Coffre>, h: &Arc<Fausse>, audit: Arc<dyn Trail>) -> JoinHandle<()> {
    let (coffre, h) = (coffre.clone(), h.clone());
    tokio::spawn(async move { coffre.suivre_les_essais(&*h, &*audit).await })
}

/// Un journal d'audit où rien ne s'écrit.
#[derive(Default)]
struct Refuse(AtomicUsize);

impl Trail for Refuse {
    fn record(&self, _: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        self.0.fetch_add(1, SeqCst);
        Box::pin(async { Err(TrailError::Write("plein".into())) })
    }
    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        self.record(e)
    }
    fn visit(
        &self,
        _: &mut dyn FnMut(ruche_audit::LoggedEntry),
    ) -> Result<ruche_audit::VerifyReport, ruche_audit::AuditError> {
        unreachable!()
    }
}

pub(super) fn reporte(e: &Mise) -> &str {
    match &e.resultat {
        Resultat::Reporte(r) => r,
        r => panic!("{r:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn good_copy_is_identical() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    assert_eq!(e.essai_dit()["resultat"], "jamais");
    assert_eq!(e.reprise("m/base")["secondes"], Value::Null, "inconnue");
    let r = e.mise(NUIT).await;
    assert_eq!(r.resultat, Resultat::Identique);
    assert_eq!((r.a, r.disque.as_str()), (NUIT, "coffre"));
    assert!(r.octets > 0 && r.duree > Duration::ZERO);
    let Essai::Faite(c) = &e.essai("base").essai else {
        panic!("copiée")
    };
    assert_eq!((&r.copie, r.prise), (&c.instantane, c.date));
    e.intacte();
    assert!(e.mauvais().is_empty());
    // Gardé, et relu au départ suivant.
    let coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let l = coffre.tableau();
    let l = l.iter().find(|l| l["service"] == "m/base").unwrap();
    assert_eq!(l["essai"]["resultat"], "identique");
    assert_eq!(l["essai"]["a"], NUIT);
    assert!(l["reprise"]["secondes"].as_u64().unwrap() >= 1);
}

/// Une ligne perdue à la recharge : dite, sans montrer de donnée, jusqu'au bon essai
/// suivant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_line_is_reported_without_data() {
    let e = Essais::new().await;
    base(&e, "sed s/2/secret/ | sed 2d > base").await;
    let r = e.mise(NUIT).await;
    let Resultat::Different { avant, apres } = &r.resultat else {
        panic!("{r:?}")
    };
    assert_eq!((avant.lignes, apres.lignes), (2, 1));
    let [p] = &e.mauvais()[..] else {
        panic!("{:?}", e.mauvais())
    };
    assert_eq!(p["code"], "W1688");
    assert!(p["titre"].as_str().unwrap().contains("m/base"), "{p}");
    let garde = e.local.lire("coffre/essai/m/base").unwrap().unwrap();
    let garde = String::from_utf8(garde).unwrap();
    assert!(!garde.contains("secret") && !p.to_string().contains("secret"));
    assert_eq!(e.essai_dit()["resultat"], "different");
    e.intacte();

    base(&e, FIDELE).await;
    assert_eq!(e.mise(NUIT + 1).await.resultat, Resultat::Identique);
    assert!(e.mauvais().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_that_does_not_reload_is_a_failure() {
    let e = Essais::new().await;
    base(&e, "cat > /dev/null; exit 3").await;
    let r = e.mise(NUIT).await;
    assert!(
        matches!(&r.resultat, Resultat::Echec(t) if t.starts_with("R1729") && t.contains("code 3")),
        "{r:?}"
    );
    assert_eq!(e.mauvais()[0]["code"], "R1687");
    e.intacte();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn altered_copy_is_a_failure() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    abimer(&e.depot());
    let r = e.mise(NUIT).await;
    assert!(matches!(r.resultat, Resultat::Echec(_)), "{r:?}");
    assert_eq!(e.mauvais()[0]["code"], "R1687");
    e.intacte();
    // Rien ne se lit : pas de date inventée.
    let copies = std::fs::read_dir(e.depot().join("snapshots")).unwrap();
    copies.for_each(|f| std::fs::write(f.unwrap().path(), "abîmé").unwrap());
    let r = e.mise(NUIT + 1).await;
    assert!(matches!(r.resultat, Resultat::Echec(_)), "{r:?}");
    assert!(!e.mauvais()[0].to_string().contains("1970"));
}

/// Un disque débranché au milieu d'un essai ne dit rien de la copie : ni base, ni fichiers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_unplugged_midway_is_not_a_bad_copy() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 100_000)
        .await;
    // Plusieurs fichiers : les premiers reviennent, les autres non.
    for n in 0..4u8 {
        let f = e.page().with_file_name(n.to_string());
        std::fs::write(f, vec![n; 1 << 20]).unwrap();
    }
    e.tout_copier().await;
    e.debrancher_en_route(&e.depot()).await;
    assert_eq!(e.mise(NUIT + 1).await.resultat, Resultat::Identique);
}

/// Le registre refuse l'image, ou elle ne tient pas sur le disque : la copie n'y est pour
/// rien, seule ou dans son projet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_that_cannot_be_fetched_postpones() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    e.hote.sans_image.store(true, SeqCst);
    let r = e.mise(NUIT).await;
    assert!(reporte(&r).contains("R0838"), "{r:?}");
    let projet = "m".parse().unwrap();
    let v = e.coffre.essayer_projet(&projet, NUIT).await.unwrap();
    assert_eq!(v["resultat"], "reporte", "{v}");
    assert!(e.mauvais().is_empty() && e.coffre.projets_essayes().is_empty());
    e.intacte();
}

/// Ni l'ordre des lignes, ni un export qui change à chaque fois, n'est un problème.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harmless_differences_do_not_alert() {
    let e = Essais::new().await;
    base_de(&e, "sort -r > base", "coffre", "1\n2\n3\n").await;
    let r = e.mise(NUIT).await;
    assert!(r.explique.as_deref().unwrap().contains("autre ordre"));
    assert!(e.mauvais().is_empty());

    let v = e.volume_de("base");
    std::fs::write(v.join("base"), "ligne\n".repeat(20)).unwrap();
    let change = |ou: &str| {
        let export = json!(["/bin/sh", "-c", format!("{ou} cat base; date +%N")]);
        let load = json!(["/bin/sh", "-c", "head -n 20 > base; cat > /dev/null"]);
        format!("[sauvegarde]\nvers = [\"coffre\"]\nexport = {export}\n[load]\ncommand = {load}\n")
    };
    let ici = change(&format!("cd {};", v.display()));
    e.service("base", "exemple.org/postgres", &ici).await;
    e.copier("base").await.unwrap();
    e.service("base", "exemple.org/postgres", &change("")).await;
    let r = e.mise(NUIT + 1).await;
    assert!(r.explique.as_deref().unwrap().contains("change"), "{r:?}");
    assert_eq!(e.essai_dit()["resultat"], "incomparable");
    assert!(e.mauvais().is_empty());

    // Il change toujours, mais il en manque : cela se voit quand même.
    std::fs::write(v.join("base"), "ligne\n".repeat(100)).unwrap();
    let perd = |ou: &str| change(ou).replace("-n 20", "-n 92");
    let ici = perd(&format!("cd {};", v.display()));
    e.service("base", "exemple.org/postgres", &ici).await;
    e.copier("base").await.unwrap();
    e.service("base", "exemple.org/postgres", &perd("")).await;
    let r = e.mise(NUIT + 2).await;
    assert!(matches!(r.resultat, Resultat::Different { .. }), "{r:?}");
    assert_eq!(e.mauvais()[0]["code"], "W1688");

    // « Non comparable » ne dit pas qu'elle est bonne : l'alerte reste jusqu'à un essai qui
    // l'est.
    std::fs::write(v.join("base"), "ligne\n".repeat(20)).unwrap();
    e.service(
        "base",
        "exemple.org/postgres",
        &change(&format!("cd {};", v.display())),
    )
    .await;
    e.copier("base").await.unwrap();
    e.service("base", "exemple.org/postgres", &change("")).await;
    let r = e.mise(NUIT + 3).await;
    assert!(matches!(r.resultat, Resultat::Incomparable { .. }), "{r:?}");
    assert_eq!(e.mauvais()[0]["code"], "W1688");
    assert_eq!(e.essai_dit()["resultat"], "different");
    base_de(&e, FIDELE, "coffre", "1\n2\n").await;
    assert_eq!(e.mise(NUIT + 4).await.resultat, Resultat::Identique);
    assert!(e.mauvais().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_enough_memory_or_disk_postpones() {
    let e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    e.hote.memoire.store(99, SeqCst);
    assert!(reporte(&e.mise(NUIT).await).contains("10 %"));
    assert_eq!(e.lances(), 0);
    e.hote.memoire.store(0, SeqCst);
    e.hote.libre.store(1, SeqCst);
    assert!(reporte(&e.mise(NUIT).await).contains("place"));
    assert_eq!(e.lances(), 0);
    e.hote.libre.store(0, SeqCst);
    // La mémoire manque en route.
    e.hote.memoire.store(500, SeqCst);
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        e.hote.memoire.store(99, SeqCst);
    });
    assert!(reporte(&r).contains("10 %"));
    e.intacte();
    e.hote.memoire.store(0, SeqCst);
    let avant = e.lances();
    // Elle tiendrait, mais ne laisserait rien aux bases en service.
    e.hote.taille.store(100 << 30, SeqCst);
    e.hote.libre.store((10 << 30) + (10 << 20), SeqCst);
    assert!(reporte(&e.mise(NUIT).await).contains("place"));
    assert_eq!(e.lances(), avant);
    // Un grand disque n'a pas à garder des centaines de Gio.
    e.hote.taille.store(4 << 40, SeqCst);
    e.hote.libre.store(21 << 30, SeqCst);
    std::fs::remove_file(&dedans).unwrap();
    // La place fond en route.
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        e.hote.libre.store(19 << 30, SeqCst);
    });
    assert!(reporte(&r).contains("disque"), "{r:?}");
    e.intacte();
    assert!(e.mauvais().is_empty());
    std::fs::write(va, "").unwrap();
}

/// Aucun échec, quel qu'il soit, ne fait repartir l'essai sans attendre.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_failure_tries_again_at_once() {
    const QUOI: [&str; 12] = [
        "charge",
        "export",
        "abîmée",
        "dépôt",
        "disque",
        "mémoire",
        "place",
        "volume neuf",
        "audit",
        "occupé",
        "pas un export",
        "fichiers",
    ];
    for quoi in QUOI {
        let e = Essais::new().await;
        let perdu = e.disque.path().join("parti");
        let service = match quoi {
            "charge" => {
                base(&e, "cat > /dev/null; exit 3").await;
                "m/base"
            }
            "fichiers" => {
                e.fichiers("site", "").await;
                e.copier("site").await.unwrap();
                "m/site"
            }
            "pas un export" => {
                e.fichiers("base", "").await;
                e.copier("base").await.unwrap();
                let s = "[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/bin/true\"]\n[load]\ncommand = [\"/bin/cat\"]\n";
                e.service("base", "exemple.org/postgres", s).await;
                "m/base"
            }
            _ => {
                base(&e, FIDELE).await;
                "m/base"
            }
        };
        let mut audit: Arc<dyn Trail> = e.audit.clone();
        let refuse = Arc::new(Refuse::default());
        let mut _tour = None;
        match quoi {
            "export" => {
                let s = "[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/bin/false\"]\n[load]\ncommand = [\"/bin/sh\", \"-c\", \"cat > base\"]\n";
                e.service("base", "exemple.org/postgres", s).await;
            }
            "abîmée" => abimer(&e.depot()),
            "dépôt" | "fichiers" => std::fs::rename(e.depot(), perdu).unwrap(),
            "disque" => std::fs::remove_dir_all(e.disque.path()).unwrap(),
            "mémoire" => e.hote.memoire.store(99, SeqCst),
            "place" => e.hote.libre.store(1, SeqCst),
            "volume neuf" => e.hote.neufs_rate.store(1, SeqCst),
            "audit" => audit = refuse.clone(),
            "occupé" => _tour = Some(e.coffre.essais.prendre().unwrap()),
            _ => {}
        }
        let v = e.une_fois(service, audit).await;
        let mauvais = ["charge", "export", "abîmée"].contains(&quoi);
        assert_eq!(v["resultat"] == "echec", mauvais, "{quoi} : {v}");
        assert_eq!(v["reporte"].is_string(), !mauvais, "{quoi} : {v}");
        assert_eq!(e.mauvais().len(), usize::from(mauvais), "{quoi}");
        assert!(refuse.0.load(SeqCst) <= 1, "{quoi}");
    }
}

/// L'attente compte depuis la fin : un long essai coupé ne repart pas aussitôt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_counts_from_the_end() {
    let e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    let moment = e.premier_moment("m/base").await;
    h.passe(moment);
    attendre(|| dedans.exists()).await;
    h.passe(moment + 5 * 3600);
    let copie = e.coffre.occuper();
    attendre(|| e.essai_dit()["reporte"].is_string()).await;
    drop(copie);
    h.passe(moment + 6 * 3600 - 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.lances(), 1);
    h.passe(moment + 6 * 3600);
    attendre(|| e.lances() == 2).await;
    std::fs::write(va, "").unwrap();
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    boucle.abort();
}

/// Un essai trop long n'est pas une mauvaise copie. Il attend un jour.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endless_trial_is_not_a_bad_copy() {
    let mut e = Essais::new().await;
    let [_, va] = e.lente().await;
    e.coffre = e.regle(Delais {
        essai: Duration::from_secs(1),
        ..delais()
    });
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    let moment = e.premier_moment("m/base").await;
    h.passe(moment);
    attendre(|| e.essai_dit()["reporte"].is_string()).await;
    assert!(e.essai_dit()["reporte"].as_str().unwrap().contains("24 h"));
    assert!(e.mauvais().is_empty());
    h.passe(moment + JOUR - 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.lances(), 1);
    std::fs::write(va, "").unwrap();
    h.passe(moment + JOUR);
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    boucle.abort();
}

/// Si la machine tombe pendant un essai, le même ne recommence pas dès son retour.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_during_a_trial_counts_as_postponed() {
    let mut e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    let moment = e.premier_moment("m/base").await;
    h.passe(moment);
    attendre(|| dedans.exists()).await;
    boucle.abort();
    let _ = boucle.await;
    e.coffre = e.avec(ici(&e.env, &e.local, &e.audit), e.env.ring.clone());
    let h = Fausse::new(moment + 60);
    let boucle = e.suivre_essais(&h);
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.passe(moment + 3600);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.lances(), 1);
    assert!(
        e.essai_dit()["reporte"]
            .as_str()
            .unwrap()
            .contains("arrêté")
    );
    std::fs::write(va, "").unwrap();
    h.passe(moment + 60 + 3600);
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    boucle.abort();
}

/// Pendant une recharge, qui peut durer des heures, les copies se listent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copies_are_listed_during_a_trial() {
    let e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        let k = cle_de("base");
        let l = tokio::time::timeout(Duration::from_secs(5), e.coffre.lister(&k)).await;
        std::fs::write(&va, "").unwrap();
        assert!(!l.expect("sans attendre l'essai").is_empty());
    });
    assert_eq!(r.resultat, Resultat::Identique);
}

/// Réparés, des fichiers s'essaient de nouveau. Si cela ne se fait jamais, c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repaired_but_never_tried_again_is_a_warning() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    e.mise(NUIT).await;
    e.coffre.essais.refaire("m/base");
    e.hote.memoire.store(99, SeqCst);
    let h = Fausse::new(NUIT + 60);
    let boucle = e.suivre_essais(&h);
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.passe(NUIT + 400);
    attendre(|| e.essai_dit()["reporte"].is_string()).await;
    boucle.abort();
    let sujets = e.coffre.sujets().unwrap();
    let sans = |a: i64| e.coffre.essais.soucis(&sujets, false, a).sans;
    assert!(sans(NUIT + 14 * JOUR - 1).is_empty());
    assert_eq!(sans(NUIT + 14 * JOUR).len(), 1);
}

/// Un disque toujours mauvais ne prend qu'une semaine sur deux.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_disk_does_not_take_every_week() {
    let e = Essais::new().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    base_vers(&e, FIDELE, "coffre\", \"usb").await;
    abimer(&usb.path().join("machine-1-1"));
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    let moment = e.premier_moment("m/base").await;
    for n in 0..6 {
        h.passe(moment + n * SEMAINE);
        attendre(|| e.essayes().len() as i64 == n + 1).await;
    }
    boucle.abort();
    let vus = e.essayes();
    assert_eq!(vus.iter().filter(|d| *d == "usb").count(), 3, "{vus:?}");
    // À la demande, le mauvais d'abord : quelqu'un vient de le corriger.
    assert_eq!(e.mise(moment + 7 * SEMAINE).await.disque, "usb");
}

/// Une copie, une restauration ou l'arrêt : l'essai rend tout, et eux n'attendent pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_restores_and_shutdown_go_first() {
    let e = Essais::new().await;
    let [dedans, va] = e.lente().await;
    e.fichiers("site", "").await;
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        assert_eq!(e.coffre.occupation(), None, "une mise à jour passe avant");
        e.copier("site").await.unwrap();
    });
    assert!(reporte(&r).contains("passe avant"));
    e.intacte();

    std::fs::remove_file(&dedans).unwrap();
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        let mut l = e.coffre.clone().restaurer(demande("site"));
        let (p, _) = suite(&mut l).await;
        assert_eq!(p["proposition"], "restaurer", "{p}");
        // Pendant elle, aucun essai ne commence.
        assert!(reporte(&e.mise(NUIT).await).contains("passe avant"));
        l.input.send(Trame::Interruption).await.unwrap();
        suite(&mut l).await;
    });
    assert!(reporte(&r).contains("passe avant"));

    std::fs::remove_file(&dedans).unwrap();
    let (r, ()) = tokio::join!(e.mise(NUIT), async {
        attendre(|| dedans.exists()).await;
        e.coffre.arreter().await;
    });
    reporte(&r);
    e.intacte();
    std::fs::write(va, "").unwrap();
}

/// Un disque débranché laisse la place à l'autre ; ensuite, celui qui n'a pas été essayé
/// passe d'abord.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_disk_gets_its_turn() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    let v = e.volume_de("base");
    std::fs::write(v.join("base"), "1\n").unwrap();
    let deux = |ou: &str| {
        let export = json!(["/bin/sh", "-c", format!("{ou} cat base")]);
        format!(
            "[sauvegarde]\nvers = [\"coffre\", \"usb\"]\nexport = {export}\n[load]\ncommand = [\"/bin/sh\", \"-c\", \"cat > base\"]\n"
        )
    };
    let ici = deux(&format!("cd {};", v.display()));
    e.service("base", "exemple.org/postgres", &ici).await;
    let faits = e.coffre.copier(&cle_de("base")).await.unwrap();
    assert!(faits.iter().all(|f| f.resultat.is_ok()), "{faits:?}");
    e.service("base", "exemple.org/postgres", &deux("")).await;
    let premier = e.mise(NUIT).await;
    let second = e.mise(NUIT + 1).await;
    let mut vus = [&*premier.disque, &*second.disque];
    vus.sort_unstable();
    assert_eq!(vus, ["coffre", "usb"]);

    // Une mauvaise copie reste dite pendant que l'autre va bien.
    abimer(&usb.path().join("machine-1-1"));
    let k = cle_de("base");
    let usb_nom: Name = "usb".parse().unwrap();
    let r = e.coffre.essayer_base(&k, Some(&usb_nom), NUIT + 2);
    assert!(matches!(r.await.unwrap().resultat, Resultat::Echec(_)));
    let coffre: Name = "coffre".parse().unwrap();
    let r = e.coffre.essayer_base(&k, Some(&coffre), NUIT + 3).await;
    assert_eq!(r.unwrap().resultat, Resultat::Identique);
    assert_eq!(e.essai_dit()["disque"], "usb");
    assert!(e.mauvais()[0]["titre"].as_str().unwrap().contains("usb"));

    std::fs::rename(e.depot(), e.disque.path().join("parti")).unwrap();
    std::fs::rename(usb.path().join("machine-1-1"), usb.path().join("parti")).unwrap();
    let r = e.mise(NUIT + 4).await;
    assert!(matches!(r.resultat, Resultat::Reporte(_)), "{r:?}");
    assert_eq!(e.essai_dit()["disque"], "usb", "un report n'efface rien");
}

/// Une fois par semaine, au même moment ; éteinte trois semaines, la machine n'en
/// rattrape qu'un, une fois les services revenus.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn once_a_week_and_caught_up_after_power_off() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    attendre(|| e.local.lire("coffre/essai/m/base").unwrap().is_some()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 0, "pas dès la première copie");
    let moment = e.essai_dit()["prochain"].as_i64();
    // Celui de l'horloge du test, et non de la machine : au même moment de la semaine.
    let moment = NUIT + (moment.unwrap() - NUIT).rem_euclid(SEMAINE);
    h.passe(moment - 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 0);
    h.passe(moment);
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    assert_eq!((e.lances(), e.inscrits()), (1, 1));
    h.passe(moment + SEMAINE - 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 1);
    h.passe(moment + SEMAINE);
    attendre(|| e.essai_dit()["a"] == moment + SEMAINE).await;
    boucle.abort();
    let _ = boucle.await;

    let retour = moment + 4 * SEMAINE + 100;
    let h = Fausse::new(retour);
    let boucle = e.suivre_essais(&h);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 2, "les services reviennent d'abord");
    h.passe(retour + 300);
    attendre(|| e.essai_dit()["a"] == retour + 300).await;
    h.passe(moment + 5 * SEMAINE - 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 3);
    e.coffre.arreter().await;
    boucle.await.unwrap();
}

/// Reporté, il réessaie de moins en moins souvent ; après deux semaines, c'est dit avec la
/// raison, puis l'essai réussi l'efface.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_weeks_without_a_trial_is_a_warning() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    e.hote.memoire.store(99, SeqCst);
    let sans = |a: i64| {
        let sujets = e.coffre.sujets().unwrap();
        e.coffre.essais.soucis(&sujets, false, a).sans
    };
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    attendre(|| e.local.lire("coffre/essai/m/base").unwrap().is_some()).await;
    for heure in 1..14 * 24 {
        h.passe(NUIT + heure * 3600);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    attendre(|| e.essai_dit()["reporte"].is_string()).await;
    assert_eq!((e.lances(), e.inscrits()), (0, 0));
    assert!(sans(NUIT + 14 * JOUR - 1).is_empty());
    let dit = sans(NUIT + 14 * JOUR);
    assert!(
        dit.len() == 1 && dit[0].contains("m/base") && dit[0].contains("10 %"),
        "{dit:?}"
    );
    e.hote.memoire.store(0, SeqCst);
    h.passe(NUIT + 16 * JOUR);
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    assert!(sans(NUIT + 17 * JOUR).is_empty());
    assert_eq!(e.essai_dit()["reporte"], Value::Null);
    boucle.abort();
}

/// Une copie prévue dans quelques minutes passe d'abord.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_about_to_start_goes_first() {
    let e = Essais::new().await;
    base(&e, FIDELE).await;
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    attendre(|| e.local.lire("coffre/essai/m/base").unwrap().is_some()).await;
    let moment = e.essai_dit()["prochain"].as_i64().unwrap();
    let moment = NUIT + (moment - NUIT).rem_euclid(SEMAINE);
    e.coffre
        .horaires
        .essai_prevoir("m/base", "coffre", moment + 600);
    h.passe(moment);
    attendre(|| e.essai_dit()["reporte"].is_string()).await;
    e.coffre
        .horaires
        .essai_prevoir("m/base", "coffre", moment + JOUR);
    h.passe(moment + 1499);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.lances(), 0);
    h.passe(moment + 1500);
    attendre(|| e.essai_dit()["resultat"] == "identique").await;
    boucle.abort();
}

/// Sans rechargement, sans copie, ou effacé : rien à essayer, et rien ne reste.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_to_try() {
    let e = Essais::new().await;
    e.fichiers("site", "").await;
    let essai = |k| {
        let coffre = e.coffre.clone();
        async move { code(coffre.essayer_base(&cle_de(k), None, NUIT).await) }
    };
    assert_eq!(essai("site").await, "R1724");
    let site = cle_de("site");
    let sans = e.coffre.essayer_service(&site, None, NUIT);
    assert_eq!(code(sans.await), "R1726", "pas encore copié");
    assert_eq!(essai("absent").await, "R1726");
    base(&e, FIDELE).await;
    e.mise(NUIT).await;
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    e.supprimer("base", false).await;
    attendre(|| {
        let lu = e.local.lire("coffre/essai/m/base").unwrap();
        lu.is_some_and(|l| l.is_empty())
    })
    .await;
    boucle.abort();
}

/// Des fichiers : une part, comparée à ce que chaque copie annonce, au même calendrier que
/// les bases. Le volume, lui, a changé, et ce n'est pas une erreur.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_follow_the_same_calendar() {
    let e = Essais::new().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    let deux = "[sauvegarde]\nvers = [\"coffre\", \"usb\"]\n";
    e.remplir(deux, 100_000).await;
    std::fs::write(e.page(), "modifié").unwrap();
    let h = Fausse::new(NUIT);
    let boucle = e.suivre_essais(&h);
    attendre(|| e.local.lire("coffre/essai/m/site").unwrap().is_some()).await;
    let moment = e.montre("m/site")["prochain"].as_i64();
    let moment = NUIT + (moment.unwrap() - NUIT).rem_euclid(SEMAINE);
    h.passe(moment - 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(e.montre("m/site")["resultat"], "jamais");
    h.passe(moment);
    attendre(|| e.coffre.relectures.essais().len() == 2).await;
    attendre(|| e.inscrits() == 1).await;
    let v = e.montre("m/site");
    assert_eq!(v["resultat"], "fichiers");
    assert_eq!(
        (v["a"].as_i64(), &v["mauvais"]),
        (Some(moment), &json!(false))
    );
    assert_eq!(
        (&v["octets"], &v["sur"]),
        (&json!(100_000), &json!(100_000))
    );
    h.passe(moment + SEMAINE);
    attendre(|| e.montre("m/site")["a"] == moment + SEMAINE).await;
    assert_eq!((e.lances(), e.inscrits()), (0, 2));
    // Effacé : plus rien à en dire.
    e.supprimer("site", false).await;
    attendre(|| e.coffre.relectures.essais().values().all(|s| s.is_empty())).await;
    boucle.abort();
}

/// À la demande : chaque disque répond. Abîmée, la copie est réparée la nuit suivante, puis
/// essayée de nouveau.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_files_are_repaired_then_tried_again() {
    use super::relecture::{attendre_nuit, codes, gater};
    let e = Essais::avec_menage().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    let deux = "[sauvegarde]\nvers = [\"coffre\", \"usb\"]\n";
    e.remplir(deux, 100_000).await;
    gater(&e.depot());
    let site = cle_de("site");
    let v = e.coffre.essayer_service(&site, None, NUIT).await.unwrap();
    assert_eq!(
        (&v["resultat"], &v["mauvais"]),
        (&json!("fichiers"), &json!(true))
    );
    let disques = v["disques"].as_array().unwrap();
    let mauvais = disques.iter().filter(|d| d["mauvais"] == true);
    assert_eq!(
        mauvais.map(|d| &d["disque"]).collect::<Vec<_>>(),
        ["coffre"]
    );
    assert_eq!(disques.len(), 2);
    assert_eq!(e.montre("m/site")["disque"], "coffre", "le mauvais d'abord");
    assert_eq!(codes(&e.coffre, "W1690").len(), 1);
    attendre_nuit(&e.coffre, NUIT / JOUR).await;
    assert!(codes(&e.coffre, "W1690").is_empty());
    let h = Fausse::new(NUIT + 100);
    let boucle = e.suivre_essais(&h);
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.passe(NUIT + 400);
    let bon = |d: &str| {
        let tous = e.coffre.relectures.essais();
        tous.get(d)
            .and_then(|s| Some(s.get("m/site")?.differents == 0))
            == Some(true)
    };
    attendre(|| bon("coffre") && bon("usb")).await;
    boucle.abort();
}

/// Comparer des fichiers n'écrit rien : un disque presque plein n'empêche pas de savoir si
/// ses copies sont bonnes. La mémoire, elle, compte toujours.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_trial_runs_on_a_nearly_full_disk() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 1000).await;
    e.hote.taille.store(100 << 30, SeqCst);
    e.hote.libre.store(9 << 30, SeqCst);
    let v = e.une_fois("m/site", e.audit.clone()).await;
    assert_eq!(v["resultat"], "fichiers", "{v}");
    let essayer = || async {
        let v = e.coffre.essayer_service(&cle_de("site"), None, NUIT).await;
        v.unwrap()
    };
    assert_eq!(essayer().await["resultat"], "fichiers");
    e.hote.memoire.store(99, SeqCst);
    assert_eq!(essayer().await["resultat"], "reporte");
}

/// Une copie qui commence passe avant : ce qui n'a pas été comparé le sera ensuite.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_trial_gives_way_to_a_copy() {
    let e = Essais::new().await;
    e.remplir("[sauvegarde]\nvers = [\"coffre\"]\n", 1000).await;
    for n in 0..300 {
        let gros = e.page().with_file_name(n.to_string());
        std::fs::write(gros, format!("{n}").repeat(40_000)).unwrap();
    }
    e.tout_copier().await;
    let c = e.regle(Delais {
        relecture_debit: 1000,
        ..delais()
    });
    let site = cle_de("site");
    let (v, ()) = tokio::join!(c.essayer_service(&site, None, NUIT), async {
        attendre(|| c.essais.en_cours()).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _copie = c.occuper();
        attendre(|| !c.essais.en_cours()).await;
        let r = c.essayer_service(&site, None, NUIT).await.unwrap();
        assert_eq!(r["resultat"], "reporte");
    });
    let v = v.unwrap();
    assert_eq!(v["resultat"], "reporte");
    assert!(v["raison"].as_str().unwrap().contains("passe avant"), "{v}");
    assert!(c.relectures.essais().values().all(|s| s.is_empty()));
}

/// `demarrer_apres` : un essai suffit pour les deux temps, sans rien restaurer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_recovery_times_come_from_a_file_trial() {
    let e = Essais::new().await;
    let tot = "[sauvegarde]\nvers = [\"coffre\"]\ndemarrer_apres = \"v/config\"\n";
    e.remplir(tot, 400).await;
    std::fs::create_dir(e.page().with_file_name("config")).unwrap();
    std::fs::write(e.page().with_file_name("config/a"), "réglage").unwrap();
    std::fs::write(e.page().with_file_name("config2"), "pas dedans").unwrap();
    e.tout_copier().await;
    assert_eq!(e.reprise("m/site")["secondes"], Value::Null);
    let site = cle_de("site");
    e.coffre.essayer_service(&site, None, NUIT).await.unwrap();
    let r = e.reprise("m/site");
    assert_eq!((&r["secondes"], &r["suite"]), (&json!(1), &json!(1)), "{r}");
    assert_eq!(
        (&r["premiers"], &r["disque"]),
        (&json!("config"), &json!("coffre"))
    );
    let garde = e.local.lire("coffre/essai/m/site").unwrap().unwrap();
    let garde: Value = serde_json::from_slice(&garde).unwrap();
    assert_eq!(garde["mesures"]["premiers"][1], "réglage".len());

    // Copié autrement, ce temps ne dit plus rien : recharger une base n'est pas lire des
    // fichiers.
    let export =
        "[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"dire\"]\n[load]\ncommand = [\"lire\"]\n";
    e.service("site", "exemple.org/site", export).await;
    assert_eq!(e.reprise("m/site")["secondes"], Value::Null);
}
