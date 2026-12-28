//! Ce qu'une restauration rend de moins, ou de plus vieux : jamais sans le dire.

use std::collections::BTreeSet;

use super::restaurer::{abimer_paquet, demande, suite};
use super::serveur::{Neuf, noms};
use super::*;
use crate::coffre::restaurer::du_futur;
use crate::coffre::serveur::choix::lire;
use crate::coffre::serveur::{Contenu, trouver};
use crate::keyring;

impl Essais {
    /// Comme la commande : tous les dépôts du disque.
    async fn chercher(&self, parts: &[String]) -> Result<Contenu, Echec> {
        let parts = keyring::parse(parts).unwrap();
        let depots = trouver(self.disque.path()).unwrap();
        lire(&Lanceur::Fil, &depots, &parts, None).await
    }

    /// Paquets de ce dépôt.
    fn paquets(depot: &Path) -> BTreeSet<PathBuf> {
        let d = std::fs::read_dir(depot.join("data")).unwrap().flatten();
        d.flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .map(|f| f.path())
            .collect()
    }

    async fn rekey(&self) -> Vec<String> {
        let neuves = self.env.ring.rekey_begin(&self.env.shares[..2]).unwrap();
        self.env.ring.rekey_confirm(&neuves[..2]).await.unwrap();
        neuves
    }

    /// Service `m/site`, avec les volumes `v` et `w`, tous deux à garder.
    async fn deux_volumes(&self, cles: &str, regle: &str) {
        let zeros = "0".repeat(64);
        self.poser(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"site\"\nnamespace = \"m\"\n{cles}[image]\nref = \"exemple.org/site@sha256:{zeros}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\nstart_period = \"1s\"\n[volumes.v]\npath = \"/v\"\n[volumes.w]\npath = \"/w\"\n[sauvegarde]\nvers = [\"coffre\"]\n{regle}\n",
        ))
        .await;
    }
}

fn contient(l: &[String], mot: &str) -> bool {
    l.iter().any(|t| t.contains(mot))
}

/// Deux copies ne se rangent qu'à la seconde, et celles de la seconde où l'état est posé
/// ne comptent pas.
async fn une_seconde() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

/// Après `ruche rekey` puis `cle --renouveler`, chaque dépôt a ses parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_repository_is_tried_with_the_given_shares() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let neuves = e.rekey().await;
    e.coffre.renouveler().await.unwrap();
    e.etat_copie().await;

    let c = e.chercher(&neuves[..2]).await.unwrap();
    assert_eq!(c.source.numero, 2);
    assert!(contient(&c.alertes, "machine-1-1"), "{:?}", c.alertes);
    let c = e.chercher(&e.env.shares[..2]).await.unwrap();
    assert_eq!(c.source.numero, 1);
    assert!(contient(&c.alertes, "machine-1-2"), "{:?}", c.alertes);
    assert_eq!(c.plus_recent, None, "il en a une, mais ne s'ouvre pas");

    let ailleurs = Neuf::new().await;
    let r = e.chercher(&ailleurs.parts[..2]).await.unwrap_err();
    assert_eq!(r.code, "R1401");
    for m in ["machine-1-1", "machine-1-2", "celles qui servaient le"] {
        assert!(r.texte.contains(m), "{m} : {r}");
    }

    // Une création coupée : ni `ruche.cle`, ni copie.
    let coupe = e.disque.path().join("machine-1-3");
    std::fs::create_dir(&coupe).unwrap();
    std::fs::write(coupe.join("config"), "").unwrap();
    let c = e.chercher(&neuves[..2]).await.unwrap();
    assert_eq!(c.source.numero, 2);
    assert!(contient(&c.alertes, "machine-1-3"), "{:?}", c.alertes);
}

/// La dernière copie de l'état ne se lit pas : la précédente sert, et c'est dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_state_copy_is_told_before_the_agreement() {
    let e = Essais::new().await;
    let premiere = e.etat_copie().await;
    let avant = Essais::paquets(&e.depot());
    e.fichiers("site", "").await;
    let derniere = e.etat_copie().await;
    for p in Essais::paquets(&e.depot()).difference(&avant) {
        abimer_paquet(p);
    }
    let c = e.contenu(None).await;
    assert_eq!((c.copie.id, c.limite), (premiere.id, None));
    assert!(contient(&c.alertes, "abîmée"), "{:?}", c.alertes);
    let id = derniere.id.to_string();
    let r = e.contenu_avec(&e.env.shares[..2], Some(&id)).await;
    assert_eq!(r.unwrap_err().code, "R1728", "demandée, elle seule compte");

    // Même sa fiche ne se lit plus : seul le nombre se sait.
    let fiche = e.depot().join("snapshots").join(&id);
    std::fs::remove_file(&fiche).unwrap();
    std::fs::write(&fiche, "abime").unwrap();
    let c = e.contenu(None).await;
    assert_eq!(c.copie.id, premiere.id);
    assert!(contient(&c.alertes, "illisible"), "{:?}", c.alertes);
}

/// La copie de l'état a été prise avant la fiche du second disque, qui a la copie la
/// plus récente du service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newest_copy_wins_even_on_a_disk_the_state_does_not_know() {
    let e = Essais::new().await;
    e.garni("site", "vieux").await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    e.etat_copie().await;
    let c = e.contenu(None).await;
    // Sans sa fiche : l'état copié ne sait pas que ce disque a servi.
    let fiche = c.relue.etat().blob("coffre/disque/usb");
    assert!(fiche.is_none_or(<[u8]>::is_empty));
    une_seconde().await;
    let s = "[sauvegarde]\nvers = [\"usb\"]\n";
    e.service("site", "exemple.org/site", s).await;
    std::fs::write(e.hote.volumes.join("m_site/v/page"), "neuf").unwrap();
    e.copier("site").await.unwrap();
    une_seconde().await;

    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, m.lu("site").as_deref()), (0, Some("neuf")), "{v}");
    assert!(v["copies"][0]["date"].is_u64(), "{v}");
    // Un service seul : aucun suivi ne dit encore quel disque est à jour.
    let (p, _) = suite(&mut m.coffre.clone().restaurer(demande("site"))).await;
    assert_eq!(p["disque"], "usb", "{p}");
    m.eteindre().await;

    // Débranché : l'état ne sait pas que ce disque a servi, mais il est nommé.
    drop(usb);
    assert!(contient(&c.a_brancher(), "« usb »"), "{:?}", c.a_brancher());
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, _) = m.suite(Value::Null).await;
    assert!(v["pannes"].to_string().contains("« usb »"), "{v}");
}

/// L'état se copie encore une fois les fiches écrites.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_copy_knows_the_disks_that_were_used() {
    let e = Essais::new().await;
    let usb = tempfile::tempdir_in("/dev/shm").unwrap();
    e.declarer_disque("usb", usb.path()).await;
    e.fichiers("site", "").await;
    e.coffre.tout(&[cle_de("site")]).await;
    let c = e.contenu(None).await;
    for d in ["coffre", "usb"] {
        let f = c.relue.etat().blob(&format!("coffre/disque/{d}"));
        assert!(f.is_some_and(|f| !f.is_empty()), "{d}");
    }
}

/// Un volume que la copie n'a pas : dit à la copie, et jamais un succès au retour.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_missing_from_the_copy_is_not_a_success() {
    let load = "[load]\ncommand = [\"/bin/sh\", \"-c\", \"cat > page\"]\n";
    for (cles, regle) in [
        ("", "dossiers = [\"v\"]"),
        (load, "export = [\"echo\", \"bonjour\"]"),
    ] {
        let e = Essais::new().await;
        std::fs::create_dir_all(e.hote.volumes.join("w")).unwrap();
        e.deux_volumes(cles, regle).await;
        let faits = e.coffre.copier(&cle_de("site")).await.unwrap();
        assert!(faits[0].resultat.is_ok(), "{faits:?}");
        assert!(contient(&faits[0].infos, "`w`"), "{faits:?}");
        assert!(e.essai("site").bonne.is_some(), "la copie, elle, est bonne");
        e.etat_copie().await;
        let neuf = Neuf::new().await;
        neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
        let m = neuf.demarrer().await;
        m.ring.unlock(&e.env.shares[..2]).unwrap();
        let (v, code) = m.suite(Value::Null).await;
        assert_eq!((code, noms(&v["incomplets"])), (1, vec!["m/site"]), "{v}");
    }
}

/// La dernière copie est abîmée, une plus ancienne la remplace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_copy_in_place_of_a_damaged_one_is_not_a_success() {
    for fiche_aussi in [false, true] {
        let e = Essais::new().await;
        e.garni("site", "vieux").await;
        let usb = tempfile::tempdir_in("/dev/shm").unwrap();
        e.declarer_disque("usb", usb.path()).await;
        une_seconde().await;
        let s = "[sauvegarde]\nvers = [\"usb\"]\n";
        e.service("site", "exemple.org/site", s).await;
        let i = e.copier("site").await.unwrap();
        e.etat_copie().await;
        let c = e.contenu(None).await;
        let depot = usb.path().join("machine-1-1");
        match fiche_aussi {
            false => super::restaurer::abimer(&depot),
            true => {
                let f = depot.join("snapshots").join(i.id.to_string());
                std::fs::remove_file(&f).unwrap();
                std::fs::write(&f, "abime").unwrap();
            }
        }
        une_seconde().await;
        let neuf = Neuf::new().await;
        neuf.poser(&e, &c, false).await.unwrap();
        let m = neuf.demarrer().await;
        m.ring.unlock(&e.env.shares[..2]).unwrap();
        let (v, code) = m.suite(Value::Null).await;
        assert_eq!(m.lu("site").as_deref(), Some("vieux"), "{v}");
        assert_eq!((code, noms(&v["incomplets"])), (1, vec!["m/site"]), "{v}");
    }
}

/// Un verrou abîmé n'empêche ni de remonter un serveur, ni de rendre un service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_lock_never_stops_a_restore() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let verrou = e.depot().join("locks").join("a".repeat(64));
    std::fs::write(&verrou, "abime").unwrap();
    let r = e.copier("site").await.unwrap_err();
    assert!(r.texte.contains("restic unlock --remove-all"), "{r}");
    let c = e.contenu(None).await;
    assert!(contient(&c.alertes, "sans verrou"), "{:?}", c.alertes);
    let (p, _) = suite(&mut e.coffre.clone().restaurer(demande("site"))).await;
    let dit = p["avertissements"].to_string();
    assert!(
        dit.contains("sans verrou") && dit.contains("verrou abîmé"),
        "{p}"
    );
}

/// Un dossier déjà là, que l'état ne connaît pas, ne se reprend jamais.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_repository_number_skips_folders_already_there() {
    let e = Essais::new().await;
    e.garni("site", "un").await;
    let deja = e.disque.path().join("machine-1-4");
    std::fs::create_dir(&deja).unwrap();
    std::fs::write(deja.join("config"), "").unwrap();
    std::fs::create_dir(e.disque.path().join("machine-2-9")).unwrap();
    assert_eq!(e.coffre.renouveler().await.unwrap(), "machine-1-5");
    e.copier("site").await.unwrap();
}

/// L'ancien serveur renouvelle sa clé après avoir été remplacé : son dépôt neuf n'a pas
/// de numéro, celui d'à côté le dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_server_cannot_start_a_new_repository() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    let neuf = Neuf::new().await;
    neuf.poser(&e, &e.contenu(None).await, false).await.unwrap();
    e.coffre.renouveler().await.unwrap();
    assert_eq!(code(e.copier("site").await), "R1713");
    assert!(!e.disque.path().join("machine-1-2").exists());
}

/// Remonté depuis une copie d'avant `cle --renouveler`, il reprend la clé remplacée.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_key_in_use_again_is_told() {
    let e = Essais::new().await;
    e.garni("site", "bonjour").await;
    e.etat_copie().await;
    e.coffre.renouveler().await.unwrap();
    e.copier("site").await.unwrap();
    let c = e.chercher(&e.env.shares[..2]).await.unwrap();
    assert_eq!(c.source.numero, 1);
    let vide = e.disque.path().join("machine-1-2");
    assert_eq!(c.plus_recent, Some(vide));
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[..2]).unwrap();
    let (v, _) = m.suite(Value::Null).await;
    assert_eq!(v["cle_remplacee"], true, "{v}");
}

#[test]
fn copy_dated_in_the_future_is_told() {
    let t = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_416_000);
    assert_eq!(du_futur(t, t + Duration::from_secs(1)), None);
    assert_eq!(du_futur(t + Duration::from_secs(300), t), None);
    let dit = du_futur(t + Duration::from_secs(3600), t).unwrap();
    assert!(dit.contains("dans le futur"), "{dit}");
}
