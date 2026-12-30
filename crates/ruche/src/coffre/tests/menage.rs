//! Le ménage vu du démon : quand il tourne, qui passe devant, et ce qu'il dit.

use std::fs::File;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_api::Sauvegardes;
use ruche_coffre::{Choix, CoffreError, Copie, Depot, Dossier, Origine};

use super::super::service::{Coffre, Delais, Lanceur};
use super::*;

const JOUR: Duration = Duration::from_secs(24 * 3600);
/// Entre deux lectures d'un dépôt.
const PAUSE: Duration = Duration::from_millis(100);

impl Essais {
    /// Comme `new`, avec un ménage qui n'attend presque pas.
    pub(super) async fn avec_menage() -> Essais {
        let mut e = Essais::new().await;
        e.coffre = e.presse();
        e
    }

    pub(super) fn presse(&self) -> Arc<Coffre> {
        Coffre::new(
            self.env.state.clone(),
            self.env.ring.clone(),
            ici(&self.env, &self.local, &self.audit),
            Box::new(self.hote.clone()),
            Lanceur::Fil,
            Delais {
                menage_apres: Duration::from_millis(50),
                ..delais()
            },
        )
    }

    async fn ouvrir(&self) -> Depot {
        let mot = self.mot().await;
        // Sans verrou, un ménage peut remplacer l'index entre sa liste et sa lecture.
        for _ in 0..20 {
            let support = Arc::new(Dossier::ouvrir(&self.depot()).unwrap());
            match Depot::ouvrir(support, &mot) {
                Err(CoffreError::Support { .. }) => tokio::time::sleep(PAUSE).await,
                r => return r.unwrap(),
            }
        }
        panic!("dépôt illisible");
    }

    /// Copies d'il y a tant de jours, de cette taille, faites sans le démon.
    pub(super) async fn vieilles(&self, service: &str, copies: &[(u32, usize)]) {
        let mut depot = self.ouvrir().await;
        let machine = depot.instantanes().unwrap().instantanes[0].machine.clone();
        let d = tempfile::tempdir().unwrap();
        let choix = Choix {
            dossiers: vec![],
            exclure: vec![],
            base_uid: 0,
        };
        for (n, (jours, taille)) in copies.iter().enumerate() {
            std::fs::write(d.path().join("page"), vec![n as u8; *taille]).unwrap();
            let origine = Origine {
                machine: machine.clone(),
                service: format!("m/{service}"),
                date: SystemTime::now() - JOUR * *jours,
            };
            // Le démon peut tenir le dépôt un instant, pour l'essayer ou le relire.
            let mut essais = 0..100;
            while let Err(CoffreError::Verrouille { .. }) =
                Copie::commencer(&mut depot, origine.clone()).map(drop)
            {
                essais.next().expect("dépôt toujours tenu");
                tokio::time::sleep(PAUSE).await;
            }
            let mut copie = Copie::commencer(&mut depot, origine).unwrap();
            let racine = File::open(d.path()).unwrap();
            copie.dossier(racine.into(), "v", &choix).unwrap();
            copie.finir().unwrap();
        }
    }

    pub(super) async fn combien(&self) -> usize {
        self.ouvrir().await.instantanes().unwrap().instantanes.len()
    }

    pub(super) async fn attendre_combien(&self, voulu: usize) {
        for _ in 0..200 {
            if self.combien().await == voulu {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{} copies au lieu de {voulu}", self.combien().await);
    }

    /// Ce que `ruche sauvegarde` dit du ménage, service par service.
    fn dit(&self) -> String {
        let lignes = self.coffre.tableau();
        let copies = lignes.iter().flat_map(|l| l["copies"].as_array().unwrap());
        copies.map(|c| c["menage"].to_string()).collect()
    }
}

/// Dix copies du même jour, il y a trois jours : la dernière seule compte.
pub(super) const DIX: [(u32, usize); 10] = [(3, 10); 10];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_copies_leave_after_a_good_one() {
    let mut e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let i = e.copier("site").await.unwrap();
    // Un premier ménage, qui n'a rien à faire ; le suivant n'est que demain.
    tokio::time::sleep(Duration::from_secs(2)).await;
    e.vieilles("site", &DIX).await;
    e.copier("site").await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(e.combien().await, 12);
    // Demain : il l'a oublié.
    e.local.ecrire("coffre/menage", b"{}").unwrap();
    e.coffre = e.presse();
    e.copier("site").await.unwrap();
    e.attendre_combien(2).await;
    // Une par jour : la première d'aujourd'hui est partie aussi.
    let restent = e.relire().await;
    assert!(restent.iter().all(|s| s["id"] != i.id.to_string()));
    let mot = e.mot().await;
    let lu = e.restic(&e.depot(), &mot, &["dump", "latest", "/v/page"]);
    assert_eq!(lu, b"bonjour");
    assert_eq!(e.dit(), "null");
    // Ce qui est parti revient, comme le guide le dit.
    let s = std::process::Command::new("sh")
        .args(["-c", "cp -a corbeille/*/. ."])
        .current_dir(e.depot())
        .status();
    assert!(s.unwrap().success());
    assert_eq!(e.relire().await.len(), 13);
    e.copier("site").await.unwrap();
}

/// Une copie ou une lecture qui veut le disque passe devant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_waits_for_everyone_else() {
    let e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.ecarter("coffre").await;
    e.copier("site").await.unwrap();
    e.vieilles("site", &DIX).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(e.combien().await, 11);
    // Une restauration attend un accord : la copie choisie ne doit pas partir.
    let mut l = e.coffre.clone().restaurer(restaurer::demande("site"));
    assert!(restaurer::suite(&mut l).await.1.is_none());
    drop(appel);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(e.combien().await, 11);
    drop(l);
    e.attendre_combien(2).await;
    e.relire().await;
}

/// Le verrou d'un autre programme : rien ne change, et c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_repository_is_told_and_tried_again() {
    let e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.appeler("coffre");
    e.copier("site").await.unwrap();
    e.vieilles("site", &DIX).await;
    let mut autre = e.ouvrir().await;
    autre.verrouiller().unwrap();
    drop(appel);
    for _ in 0..100 {
        if e.dit().contains("R1740") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(e.dit().contains("R1740"), "{}", e.dit());
    assert_eq!(e.combien().await, 11);
    autre.cloturer().unwrap();
    e.attendre_combien(2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(e.dit(), "null");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_repository_is_never_cleaned() {
    let e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.appeler("coffre");
    e.copier("site").await.unwrap();
    e.vieilles("site", &DIX).await;
    let faux = format!("snapshots/{}", "0".repeat(64));
    std::fs::write(e.depot().join(&faux), "?").unwrap();
    drop(appel);
    for _ in 0..100 {
        if e.dit().contains("R1741") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let dit = e.dit();
    assert!(
        dit.contains("R1741") && dit.contains("restic check"),
        "{dit}"
    );
    assert_eq!(e.combien().await, 11);
    assert!(!e.depot().join("corbeille").exists());
}

/// Un volume vidé par erreur : les bonnes copies sont les vieilles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shrunk_by_half_waits_for_someone_to_accept() {
    let e = Essais::avec_menage().await;
    let site = cle_de("site");
    e.fichiers("site", "").await;
    e.fichiers("autre", "").await;
    let refus = |s: &str, vues: &[String]| {
        let r = e.coffre.accepter_petite(&cle_de(s), vues);
        assert_eq!(r.unwrap_err().code, "R1724");
    };
    refus("site", &[]);
    let appel = e.coffre.menages.appeler("coffre");
    e.copier("site").await.unwrap();
    e.copier("autre").await.unwrap();
    e.vieilles("site", &[(3, 1000); 10]).await;
    e.vieilles("autre", &DIX).await;
    drop(appel);
    // Seul l'autre service est nettoyé.
    e.attendre_combien(1 + 10 + 2).await;
    for _ in 0..50 {
        if !e.coffre.alertes().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let alertes = e.coffre.alertes();
    assert_eq!(alertes.len(), 1);
    let dite = &alertes["m/site"][0];
    assert!(dite.contains("de 0,9 Kio à 0 Kio"), "{dite}");
    assert!(dite.contains("accepter site -n m"), "{dite}");
    assert!(e.dit().contains("accepter site -n m"));
    // Gardé malgré un redémarrage.
    assert_eq!(e.presse().alertes(), alertes);
    refus("autre", &[]);
    // Rien n'est accepté sans avoir été montré.
    refus("site", &[]);
    refus("site", &[dite.replace("0,9", "0,8")]);
    let lignes = e.coffre.tableau();
    let vues = lignes.iter().find_map(|l| l["copies"][0].get("a_accepter"));
    let vues: Vec<String> = serde_json::from_value(vues.unwrap().clone()).unwrap();
    Sauvegardes::accepter_petite(&*e.coffre, &site, &vues).unwrap();
    assert!(e.coffre.alertes().is_empty());
    e.attendre_combien(2 + 2).await;
    e.relire().await;

    // Un ménage commencé avant l'accord finit après : l'alerte ne revient pas.
    let appel = e.coffre.menages.appeler("coffre");
    let petite = |apres| super::super::menage::Range {
        petites: vec![super::super::menage::Petite {
            service: "m/site".into(),
            avant: (1, 5000),
            apres: (apres, 100),
        }],
        ..Default::default()
    };
    e.coffre.menage_fini("coffre", Ok(petite(2)));
    assert!(e.coffre.alertes().is_empty());
    let bientot = SystemTime::now() + JOUR;
    let bientot = bientot.duration_since(std::time::UNIX_EPOCH).unwrap();
    e.coffre
        .menage_fini("coffre", Ok(petite(bientot.as_secs())));
    assert_eq!(e.coffre.alertes().len(), 1);
    drop(appel);
}

/// Remonté ailleurs, ce serveur ne touche plus à ces copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_taken_over_elsewhere_are_not_cleaned() {
    let e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.appeler("coffre");
    e.copier("site").await.unwrap();
    e.vieilles("site", &DIX).await;
    std::fs::write(e.depot().join(GENERATION), "7\n").unwrap();
    drop(appel);
    for _ in 0..100 {
        if e.dit().contains("R1713") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(e.dit().contains("R1713"), "{}", e.dit());
    assert_eq!(e.combien().await, 11);
}

impl Essais {
    async fn attendre_note(&self, quoi: &str) -> String {
        for _ in 0..200 {
            let dit = self.dit();
            if dit.contains(quoi) {
                return dit;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pas de {quoi} : {}", self.dit());
    }
}

/// Un ménage tué laisse un verrou exclusif : la copie suivante ne l'attend pas, même
/// après un redémarrage. Celui d'une autre machine compte toujours.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_cleanup_never_blocks_the_next_copy() {
    let mut e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    e.copier("site").await.unwrap();
    let locks = e.depot().join("locks");
    let voler = async |e: &Essais, jeton: Option<ruche_coffre::Jeton>| {
        // Le verrou d'un ménage en cours, gardé comme s'il avait été tué.
        let mut depot = e.ouvrir().await;
        jeton.into_iter().for_each(|j| depot.signer(j));
        let regle = ruche_coffre::Regle::new("personne");
        let tri = depot.a_garder(regle, SystemTime::now()).unwrap();
        let bornes = ruche_coffre::Bornes {
            temps: JOUR,
            recrits: 0,
        };
        let mut vole = None;
        // Le ménage du démon a pu commencer : attendre qu'il finisse.
        while vole.is_none() {
            let _ = depot.menage(
                &tri,
                bornes,
                (&mut Default::default(), &mut |_| ()),
                &mut || {
                    let f = std::fs::read_dir(&locks).unwrap().next().unwrap().unwrap();
                    vole.get_or_insert((f.path(), std::fs::read(f.path()).unwrap()));
                    std::ops::ControlFlow::Break(())
                },
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (ou, quoi) = vole.unwrap();
        std::fs::write(ou, quoi).unwrap();
    };
    let (jeton, tenu) = e.coffre.jetons.donner().unwrap();
    voler(&e, Some(jeton.clone())).await;
    // Tant qu'il tourne, il compte.
    let r = e.copier("site").await.unwrap_err();
    assert!(r.texte.contains("réservé"), "{r}");
    drop(tenu);
    e.copier("site").await.unwrap();
    assert_eq!(std::fs::read_dir(&locks).unwrap().count(), 0);
    // Le démon aussi a été tué.
    voler(&e, Some(e.coffre.jetons.donner().unwrap().0)).await;
    e.coffre = e.presse();
    e.copier("site").await.unwrap();
    let ailleurs = ruche_coffre::Jeton {
        installation: "ailleurs".into(),
        ..jeton
    };
    for jeton in [Some(ailleurs), None] {
        voler(&e, jeton).await;
        assert!(e.copier("site").await.is_err());
        let f = std::fs::read_dir(&locks).unwrap().next().unwrap().unwrap();
        std::fs::remove_file(f.path()).unwrap();
    }
}

/// Un bloc abîmé : le service est nommé, et le remède du guide lève l'alerte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_data_is_told_until_a_copy_heals_it() {
    let e = Essais::avec_menage().await;
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.appeler("coffre");
    let page = e.hote.volumes.join("v/page");
    let motif = |n: u32| {
        (0..n)
            .flat_map(|i| (i * n).to_le_bytes())
            .collect::<Vec<u8>>()
    };
    std::fs::write(e.hote.volumes.join("v/garde"), motif(20_000)).unwrap();
    std::fs::write(&page, motif(60_000)).unwrap();
    e.copier("site").await.unwrap();
    let data = walk(&e.depot().join("data"));
    let gros = data.iter().max_by_key(|f| f.metadata().unwrap().len());
    let gros = gros.unwrap().clone();
    std::fs::write(&page, motif(50_000)).unwrap();
    e.copier("site").await.unwrap();
    let mut octets = std::fs::read(&gros).unwrap();
    octets.iter_mut().step_by(100).for_each(|o| *o ^= 1);
    std::fs::write(&gros, octets).unwrap();
    drop(appel);
    let dit = e.attendre_note("R1741").await;
    assert!(dit.contains("lancer site -n m"), "{dit}");
    assert_eq!(e.combien().await, 2);
    // Ce qu'on accepterait : combien de blocs, et dans quelles copies.
    let lignes = e.coffre.tableau();
    let vues = lignes.iter().find_map(|l| l["copies"][0].get("a_accepter"));
    let vues = vues.unwrap()[0].as_str().unwrap().to_owned();
    assert!(vues.contains(" bloc(s) abîmé(s) (liste "), "{vues}");
    for i in &e.ouvrir().await.instantanes().unwrap().instantanes {
        assert!(vues.contains(&i.id.to_string()[..8]), "{vues}");
    }
    // Cette copie renvoie tout. Le ménage d'après, un autre jour, le voit.
    e.copier("site").await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(e.combien().await, 3, "pas un ménage par copie");
    e.coffre.demander_menage(&"coffre".parse().unwrap(), true);
    e.attendre_combien(1).await;
    for _ in 0..100 {
        if e.dit() == "null" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(e.dit(), "null");
    e.relire().await;
}

fn walk(d: &std::path::Path) -> Vec<std::path::PathBuf> {
    let entrees = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path());
    entrees
        .flat_map(|p| if p.is_dir() { walk(&p) } else { vec![p] })
        .collect()
}

/// Ce que `ruche status` dit : une panne, un dépôt occupé depuis longtemps, l'état de
/// Ruche. Un disque qui n'est plus déclaré se tait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_tells_what_lasts() {
    let mut e = Essais::avec_menage().await;
    let hier = SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let maintenant = hier.unwrap().as_secs();
    let mut pannes = |disque: &str, note: serde_json::Value| {
        let notes = serde_json::json!({ disque: note });
        let octets = serde_json::to_vec(&notes).unwrap();
        e.local.ecrire("coffre/menage", &octets).unwrap();
        e.coffre = e.presse();
        Sauvegardes::menage(&*e.coffre)
    };
    let panne = |code: &str, il_y_a: u64| serde_json::json!({ "dit": "la cause", "code": code, "depuis": maintenant - il_y_a });
    assert_eq!(pannes("coffre", panne("R1741", 0)).len(), 1);
    assert!(pannes("coffre", panne("R1740", 3600)).is_empty());
    let dit = pannes("coffre", panne("R1740", 25 * 3600));
    assert_eq!(dit, ["ménage des copies sur « coffre » : la cause"]);
    assert!(pannes("parti", panne("R1741", 0)).is_empty());
    let petite = |s: &str| {
        serde_json::json!({ "petites": [
            { "service": s, "avant": [1, 5000], "apres": [2, 100] },
        ] })
    };
    assert!(pannes("coffre", petite("m/site")).is_empty());
    let dit = pannes("coffre", petite("ruche/machine"));
    assert!(dit[0].contains("accepter machine -n ruche"), "{dit:?}");
}

/// Renoncer à des blocs abîmés ne vaut que pour eux, et que pour ce qui a été montré.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_blocks_shown_are_given_up() {
    let mut e = Essais::avec_menage().await;
    let bloc = |n: u8| ruche_coffre::Empreinte::de(&[n]);
    let range = |blocs: &[u8]| super::super::menage::Range {
        abimes: vec![super::super::menage::Abimee {
            service: "m/site".into(),
            blocs: blocs.iter().map(|n| bloc(*n)).collect(),
            copies: vec![("1bac5920".into(), 0)],
        }],
        ..Default::default()
    };
    let site = cle_de("site");
    let vues = |e: &Essais| -> Vec<String> {
        let mut l =
            [serde_json::json!({ "service": "m/site", "copies": [{ "disque": "coffre" }] })];
        e.coffre.ajouter_menage(&mut l);
        serde_json::from_value(l[0]["copies"][0]["a_accepter"].clone()).unwrap_or_default()
    };
    e.coffre.menage_fini("coffre", Ok(range(&[1, 2])));
    let avant = vues(&e);
    assert!(avant[0].contains("2 bloc") && avant[0].contains("1bac5920 du 1970-01-01"));
    // Autant de blocs, mais pas les mêmes.
    e.coffre.menage_fini("coffre", Ok(range(&[1, 3])));
    assert!(e.coffre.accepter_petite(&site, &avant).is_err());
    e.coffre.accepter_petite(&site, &vues(&e)).unwrap();
    assert!(e.coffre.alertes().is_empty());
    // Le même ménage finit après l'accord ; puis un bloc de plus s'abîme.
    e.coffre.menage_fini("coffre", Ok(range(&[1, 3])));
    assert!(e.coffre.alertes().is_empty());
    e.coffre = e.presse();
    e.coffre.menage_fini("coffre", Ok(range(&[1, 3, 4])));
    assert!(vues(&e)[0].contains("1 bloc"), "{:?}", vues(&e));

    // Ceux de copies que Ruche ne trie pas : dit, sans alerte ni rien à accepter.
    let mut ailleurs = range(&[5]);
    ailleurs.abimes[0].service.clear();
    e.coffre.menage_fini("coffre", Ok(ailleurs));
    assert!(e.coffre.alertes().is_empty() && vues(&e).is_empty());
    assert!(Sauvegardes::menage(&*e.coffre).is_empty());
}

/// Accepté pendant que l'horloge avançait, puis l'heure corrigée : l'alerte reste, et
/// s'accepte de nouveau.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn future_acceptance_can_be_made_again() {
    let mut e = Essais::avec_menage().await;
    let demain = SystemTime::now() + JOUR * 400;
    let demain = demain.duration_since(std::time::UNIX_EPOCH).unwrap();
    let notes = serde_json::json!({ "coffre": { "acceptes": { "m/site": demain.as_secs() } } });
    let octets = serde_json::to_vec(&notes).unwrap();
    e.local.ecrire("coffre/menage", &octets).unwrap();
    e.coffre = e.presse();
    e.fichiers("site", "").await;
    let appel = e.coffre.menages.appeler("coffre");
    e.copier("site").await.unwrap();
    e.vieilles("site", &[(3, 1000); 10]).await;
    drop(appel);
    e.attendre_note("accepter site -n m").await;
    assert_eq!(e.combien().await, 11);
    let lignes = e.coffre.tableau();
    let vues = lignes.iter().find_map(|l| l["copies"][0].get("a_accepter"));
    let vues: Vec<String> = serde_json::from_value(vues.unwrap().clone()).unwrap();
    e.coffre.accepter_petite(&cle_de("site"), &vues).unwrap();
    e.attendre_combien(2).await;
}
