//! Sauvegardes : droits, audit et refus.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{Broken, COPIES, DONNES, admin, member, start};
use ruche_api::ApiClient;

const CLE: &str = "/v1/sauvegarde/cle";

async fn demander(socket: &Path, parts: &str) -> (u16, String) {
    demander_a(socket, CLE, parts).await
}

async fn demander_a(socket: &Path, chemin: &str, parts: &str) -> (u16, String) {
    let c = ApiClient::new(socket);
    let r = c.request("POST", chemin, Some(parts.into()), &[]).await;
    let (s, b) = r.unwrap();
    (s, String::from_utf8(b.to_vec()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_needs_an_admin_two_shares_and_a_written_trace() {
    let env = start(admin(), false).await;
    let (s, b) = demander(&env.socket, "a\n b \n").await;
    assert_eq!(s, 200, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        (&v["machine"], &v["mot_de_passe"]),
        (&3.into(), &COPIES.into())
    );

    let membre = env.as_identity(member("plateforme")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    let ferme = env.listen("ferme", env.trail.clone(), admin(), true);
    for (socket, parts, statut, code) in [
        (&membre, "a\nb", 403, ""),
        (&env.socket, "a\nx", 422, "R1401"),
        (&env.socket, "", 422, "R1401"),
        (&ferme, "a\nb", 503, "R1400"),
        // Audit en panne : le mot de passe ne sort pas.
        (&casse, "a\nb", 503, "disque plein"),
    ] {
        let (s, b) = demander(socket, parts).await;
        assert_eq!(s, statut, "{b}");
        assert!(b.contains(code), "{b}");
        assert!(!b.contains(COPIES), "{b}");
        // Aucune clé créée sans trace, ni pour qui n'y a pas droit.
        assert_eq!(*DONNES.lock().unwrap(), [3], "{code}");
    }

    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert_eq!(audit.matches("sauvegarde-cle").count(), 5, "{audit}");
    assert!(audit.contains(r#"{"machine":3}"#), "{audit}");
    assert!(!audit.contains(COPIES), "{audit}");

    // Une autre machine du cluster.
    let autre = |q: &'static str| {
        let socket = env.socket.clone();
        async move { demander_a(&socket, &format!("{CLE}?{q}"), "a\nb").await }
    };
    let (s, b) = autre("machine=pc").await;
    assert!(s == 200 && b.contains(r#""machine":4"#), "{b}");
    let (s, b) = autre("machine=nas").await;
    assert!(s == 404 && b.contains("R1719") && b.contains("nas"), "{b}");
    assert_eq!(autre("qui=pc").await.0, 400);
    assert_eq!(*DONNES.lock().unwrap(), [3, 4]);
}

/// Un administrateur seulement, et jamais sans trace écrite avant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_need_an_admin_and_a_written_trace() {
    const LANCER: &str = "/v1/sauvegarde/lancer";
    const ACCEPTER: &str = "/v1/disques/coffre/accepter";
    const RENOUVELER: &str = "/v1/sauvegarde/cle/renouveler";
    let env = start(admin(), false).await;
    let fait = || std::mem::take(&mut *env.copies.0.lock().unwrap());
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    for (socket, statut) in [(&membre, 403), (&casse, 503)] {
        for (chemin, corps) in [
            (LANCER, r#"{"namespace":"maison"}"#),
            (ACCEPTER, ""),
            (RENOUVELER, ""),
        ] {
            let (s, b) = demander_a(socket, chemin, corps).await;
            assert_eq!(s, statut, "{chemin} : {b}");
        }
    }
    assert!(fait().is_empty());
    let ferme = env.listen("ferme", env.trail.clone(), admin(), true);
    assert_eq!(demander_a(&ferme, RENOUVELER, "").await.0, 503);
    assert!(fait().is_empty());

    let (s, b) = demander_a(&env.socket, LANCER, r#"{"namespace":"maison"}"#).await;
    assert_eq!(
        (s, b.as_str()),
        (200, r#"{"copies":[{"service":"base"},{"service":"site"}]}"#)
    );
    let un = r#"{"namespace":"maison","service":"site"}"#;
    assert_eq!(demander_a(&env.socket, LANCER, un).await.0, 200);
    let copier = |n: &str| format!("copier service/maison/{n}");
    assert_eq!(fait(), [copier("base"), copier("site"), copier("site")]);
    for (corps, statut) in [
        ("", 409),
        (r#"{"service":"site"}"#, 400),
        (r#"{"x":1}"#, 400),
    ] {
        assert_eq!(
            demander_a(&env.socket, LANCER, corps).await.0,
            statut,
            "{corps}"
        );
    }
    // Sans projet ni service, l'état de Ruche en est, même seul.
    env.copies
        .1
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (s, b) = demander_a(&env.socket, LANCER, "").await;
    assert!(s == 200 && b.contains("ruche/machine"), "{b}");
    assert_eq!(demander_a(&env.socket, LANCER, un).await.0, 200);
    assert_eq!(demander_a(&casse, LANCER, "").await.0, 503);
    assert_eq!(demander_a(&membre, LANCER, "").await.0, 403);
    assert_eq!(fait(), ["tout 0".to_owned(), copier("site")]);
    assert_eq!(demander_a(&env.socket, ACCEPTER, "").await.0, 200);
    assert_eq!(
        demander_a(&env.socket, "/v1/disques/autre/accepter", "")
            .await
            .0,
        404
    );
    assert_eq!(demander_a(&env.socket, RENOUVELER, "").await.0, 200);
    assert_eq!(fait(), ["accepter coffre", "accepter autre", "renouveler"]);
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert!(audit.contains(r#""etat":true"#), "{audit}");
    for action in [
        "sauvegarde-lancer",
        "disque-accepter",
        "sauvegarde-cle-renouveler",
    ] {
        assert!(audit.contains(action), "{action}");
    }
}

/// Lire les disques suit les droits ; mesurer : administrateur, avec trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measuring_a_disk_needs_an_admin_and_a_written_trace() {
    const MESURER: &str = "/v1/disques/coffre/mesurer";
    let env = start(admin(), false).await;
    let lire = async |socket: &Path| {
        let c = ApiClient::new(socket);
        c.request("GET", "/v1/disques", None, &[]).await.unwrap().0
    };
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    assert_eq!(lire(&env.socket).await, 200);
    assert_eq!(lire(&membre).await, 403);
    assert_eq!(demander_a(&membre, MESURER, "").await.0, 403);
    assert_eq!(demander_a(&casse, MESURER, "").await.0, 503);
    // `SansDisques` ne connaît aucun disque, mais la demande est inscrite.
    assert_eq!(demander_a(&env.socket, MESURER, "").await.0, 404);
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert!(audit.contains("disque-mesurer"), "{audit}");
}
