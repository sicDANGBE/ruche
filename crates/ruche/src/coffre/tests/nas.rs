//! Un disque NFS, sans montage : l'export est un dossier d'ici. Le vrai montage, son
//! isolement et un serveur muet : `coffre_vm.rs`.

use super::super::serveur::choix::lire;
use super::super::serveur::lointain::{comprendre, rendre, trouver};
use super::restaurer::{accepter, demande, suite};
use super::serveur::Neuf;
use super::*;

/// Le disque local remplacé par un export, au même endroit.
async fn nas(e: &Essais) {
    let k = ObjectKey {
        kind: Kind::Disque,
        namespace: "plateforme".parse().unwrap(),
        name: "coffre".parse().unwrap(),
    };
    e.env.state.write(Command::Delete(k)).await.unwrap();
    e.poser(&format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"nas\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"nas\"\nexport = \"{}\"\nusage = \"sauvegarde\"\ndefaut = true\n",
        e.disque.path().display()
    ))
    .await;
}

async fn garni(e: &Essais, texte: &str) {
    e.service(
        "site",
        "exemple.org/site",
        "[sauvegarde]\nvers = [\"nas\"]\n",
    )
    .await;
    let v = e.hote.volumes.join("m_site/v");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("page"), texte).unwrap();
    e.copier("site").await.unwrap();
}

async fn mesure(e: &Essais) -> Value {
    let coffre = Arc::downgrade(&e.coffre);
    let sonde: Sonde = Box::new(move |c, tuer| {
        let coffre = coffre.clone();
        match c.distant.clone() {
            Some(nom) => Box::pin(super::super::mesure::sonder_distant(coffre, nom, tuer)),
            None => Box::pin(async move { mesurer(&c.dossier, None) }),
        }
    });
    let m = Mesureur::new(e.env.state.clone(), e.env.dir.path().into(), sonde);
    let mut v = m.mesurer(&"nas".parse().unwrap()).await.unwrap();
    v["disques"][0].take()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_is_copied_and_restored() {
    let e = Essais::new().await;
    nas(&e).await;
    garni(&e, "bonjour").await;
    assert_eq!(e.relire().await.len(), 1);
    let v = e.hote.volumes.join("m_site/v/page");
    std::fs::write(&v, "perdu").unwrap();
    let mut l = e.coffre.clone().restaurer(demande("site"));
    let (dit, fin) = suite(&mut l).await;
    assert_eq!(fin, None, "{dit}");
    assert_eq!(accepter(&mut l).await.1, 0);
    assert_eq!(std::fs::read_to_string(v).unwrap(), "bonjour");
}

/// Mesuré comme un dossier, place libre comprise ; ce qui manque est toujours dit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_delayed_deletion_is_said() {
    let e = Essais::new().await;
    nas(&e).await;
    let dit = |v: &Value| {
        v["remarques"]
            .to_string()
            .contains("pas d'effacement différé")
    };
    let v = mesure(&e).await;
    assert!(v["etat"] == "attente" && dit(&v), "{v}");
    garni(&e, "bonjour").await;
    let v = mesure(&e).await;
    assert_eq!(
        (&v["type"], &v["signe"]),
        (&json!("nfs"), &json!("✓")),
        "{v}"
    );
    assert!(dit(&v) && v["libre"].is_number(), "{v}");
    assert!(v["ecriture_ms"].is_number(), "{v}");
    // L'export d'un autre : l'erreur le nomme, et pas là où il est monté.
    std::fs::rename(e.depot(), e.disque.path().join("ailleurs")).unwrap();
    let v = mesure(&e).await;
    let r = v["remarques"][0].as_str().unwrap();
    assert!(v["signe"] == "✗" && r.contains("nfs://nas/"), "{v}");
}

/// Un serveur neuf, sans rien déclarer ; l'ancien n'écrit plus, sauf si on y renonce.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_server_gets_everything_back() {
    let e = Essais::new().await;
    ruche_lien::Identite::ouvrir(e.env.dir.path()).unwrap();
    nas(&e).await;
    garni(&e, "bonjour").await;
    e.etat_copie().await;
    let generation = || std::fs::read_to_string(e.depot().join(GENERATION)).unwrap();

    let ou = format!("nfs://nas{}", e.disque.path().display());
    let ou = comprendre(&ou, None, false).unwrap().unwrap();
    let depots = trouver(&Lanceur::Fil, &ou, None).await.unwrap();
    let parts = crate::keyring::parse(&e.env.shares[..2]).unwrap();
    let c = lire(&Lanceur::Fil, &depots, &parts, None).await.unwrap();
    let neuf = Neuf::new().await;
    neuf.poser(&e, &c, false).await.unwrap();
    assert_eq!(generation(), "0\n");
    let m = neuf.demarrer().await;
    m.ring.unlock(&e.env.shares[1..]).unwrap();
    let (v, code) = m.suite(Value::Null).await;
    assert_eq!((code, &v["rendus"]), (0, &json!(1)), "{v}");
    assert_eq!(m.lu("site").as_deref(), Some("bonjour"));
    assert_eq!(generation(), "1\n");
    assert_eq!(e.copier("site").await.unwrap_err().code, "R1713");
    rendre(&Lanceur::Fil, &ou, None, 1, 1).await.unwrap();
    e.copier("site").await.unwrap();
}

/// Le même export pour deux Ruche : le second n'écrit rien, et sait quoi faire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_ruche_is_told_to_take_its_own_export() {
    let (un, deux) = (Essais::new().await, Essais::new().await);
    nas(&un).await;
    garni(&un, "bonjour").await;
    let sien = deux.disque.path().display().to_string();
    nas(&deux).await;
    let export = |de: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"nas\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"nas\"\nexport = \"{de}\"\nusage = \"sauvegarde\"\ndefaut = true\n"
        )
    };
    let autre = un.disque.path();
    deux.poser(&export(&autre.display().to_string())).await;
    let vers = "[sauvegarde]\nvers = [\"nas\"]\n";
    deux.service("site", "exemple.org/site", vers).await;
    let r = deux.copier("site").await.unwrap_err();
    assert!(r.code == "R1744" && r.aide().contains("export"), "{r}");
    deux.coffre.renouveler().await.unwrap();
    assert_eq!(deux.copier("site").await.unwrap_err().code, "R1744");
    assert_eq!(std::fs::read_dir(autre).unwrap().count(), 1);
    deux.poser(&export(&sien)).await;
    garni(&deux, "autre").await;
}

/// Le partage se coupe au milieu d'un essai : la copie n'y est pour rien.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn share_lost_midway_is_not_a_bad_copy() {
    let e = Essais::new().await;
    nas(&e).await;
    garni(&e, &"bonjour".repeat(20_000)).await;
    super::restaurer::base_vers(&e, "cat > base", "nas").await;
    e.debrancher_en_route(&e.depot()).await;
}
