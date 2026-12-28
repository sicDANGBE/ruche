//! Le ménage vu du démon : quand il tourne, qui passe devant, et ce qu'il dit.

use std::fs::File;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ruche_api::Sauvegardes;
use ruche_coffre::{Choix, Copie, Depot, Dossier, Origine};

use super::super::service::{Coffre, Delais, Lanceur};
use super::*;

const JOUR: Duration = Duration::from_secs(24 * 3600);

impl Essais {
    /// Comme `new`, avec un ménage qui n'attend presque pas.
    async fn avec_menage() -> Essais {
        let mut e = Essais::new().await;
        e.coffre = e.presse();
        e
    }

    fn presse(&self) -> Arc<Coffre> {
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
        let support = Arc::new(Dossier::ouvrir(&self.depot()).unwrap());
        Depot::ouvrir(support, &self.mot().await).unwrap()
    }

    /// Copies d'il y a tant de jours, de cette taille, faites sans le démon.
    async fn vieilles(&self, service: &str, copies: &[(u32, usize)]) {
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
            let mut copie = Copie::commencer(&mut depot, origine).unwrap();
            let racine = File::open(d.path()).unwrap();
            copie.dossier(racine.into(), "v", &choix).unwrap();
            copie.finir().unwrap();
        }
    }

    async fn combien(&self) -> usize {
        self.ouvrir().await.instantanes().unwrap().instantanes.len()
    }

    async fn attendre_combien(&self, voulu: usize) {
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
const DIX: [(u32, usize); 10] = [(3, 10); 10];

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
    assert_eq!(e.coffre.accepter_petite(&site).unwrap_err().code, "R1724");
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
    assert_eq!(
        e.coffre.accepter_petite(&cle_de("autre")).unwrap_err().code,
        "R1724"
    );
    Sauvegardes::accepter_petite(&*e.coffre, &site).unwrap();
    assert!(e.coffre.alertes().is_empty());
    e.attendre_combien(2 + 2).await;
    e.relire().await;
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
