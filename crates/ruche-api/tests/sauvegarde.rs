//! `POST /v1/sauvegarde/cle` : droits, audit et refus.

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
