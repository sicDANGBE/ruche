//! `POST /v1/sauvegarde/cle` : droits, audit et refus.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{Broken, COPIES, admin, member, start};
use ruche_api::ApiClient;

const CLE: &str = "/v1/sauvegarde/cle";

async fn demander(socket: &Path, parts: &str) -> (u16, String) {
    let c = ApiClient::new(socket);
    let r = c.request("POST", CLE, Some(parts.into()), &[]).await;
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
    }

    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert_eq!(audit.matches("sauvegarde-cle").count(), 5, "{audit}");
    assert!(audit.contains(r#"{"machine":3}"#), "{audit}");
    assert!(!audit.contains(COPIES), "{audit}");
}
