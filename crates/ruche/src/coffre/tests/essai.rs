//! Essais de restauration, sur des dossiers ordinaires. Les vraies instances :
//! `tests/coffre_vm.rs`.

use ruche_api::Trail;
use ruche_debug::trame::Trame;
use tokio::task::JoinHandle;

use super::super::essai::{Essai as Mise, Resultat};
use super::horaire::{Fausse, JOUR, NUIT};
use super::restaurer::{abimer, base, demande, suite};
use super::*;

const SEMAINE: i64 = 7 * JOUR;
const FIDELE: &str = "sed 's/restrict a/restrict b/' > base";

impl Essais {
    async fn mise(&self, a: i64) -> Mise {
        let k = cle_de("base");
        self.coffre.essayer_base(&k, None, a).await.unwrap()
    }

    /// Codes et titres de ce qui ne va pas dans les essais.
    fn mauvais(&self) -> Vec<Value> {
        let p = self.coffre.problemes().into_iter();
        let codes = ["R1687", "W1688", "W1689"];
        p.filter(|p| codes.contains(&p["code"].as_str().unwrap()))
            .collect()
    }

    fn essai_dit(&self) -> Value {
        let l = self.coffre.tableau().into_iter();
        l.filter(|l| l["service"] == "m/base").collect::<Vec<_>>()[0]["essai"].clone()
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
    async fn lente(&self) -> [PathBuf; 2] {
        let f = ["dedans", "va"].map(|n| self.env.dir.path().join(n));
        let load = format!(
            "cat > base; touch {}; while ! test -e {}; do sleep 0.05; done",
            f[0].display(),
            f[1].display()
        );
        base(self, &load).await;
        f
    }

    fn suivre_essais(&self, h: &Arc<Fausse>) -> JoinHandle<()> {
        let (coffre, h, audit) = (self.coffre.clone(), h.clone(), self.audit.clone());
        tokio::spawn(async move { coffre.suivre_les_essais(&*h, &*audit).await })
    }

    fn lances(&self) -> usize {
        self.hote.a_part.load(SeqCst)
    }

    /// Essais automatiques inscrits dans l'audit.
    fn inscrits(&self) -> usize {
        let mut n = 0;
        let mut noter = |e: ruche_audit::LoggedEntry| {
            n += usize::from(e.action == "sauvegarde-essayer" && e.actor == "ruche");
        };
        self.audit.visit(&mut noter).unwrap();
        n
    }
}

fn reporte(e: &Mise) -> &str {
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
}

/// Ni l'ordre des lignes, ni un export qui change à chaque fois, n'est un problème.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harmless_differences_do_not_alert() {
    let e = Essais::new().await;
    base(&e, "sort -r > base").await;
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
    assert!(e.mauvais().is_empty());
    std::fs::write(va, "").unwrap();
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
        let bases = e.coffre.bases().unwrap();
        e.coffre.essais.soucis(&bases, false, a).sans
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
