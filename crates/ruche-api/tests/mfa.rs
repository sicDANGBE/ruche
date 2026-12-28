//! Second facteur à travers l'API.
mod common;

use std::sync::Arc;

use common::*;
use ruche_api::{ApiClient, Mfa};
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrol_without_invitation_refused() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let bad = serde_json::json!({ "invitation": "AAAAAAAAAAAAAAAA" });
    let (s, v) = call(&c, "POST", "/v1/mfa/enrolement", bad).await;
    assert_eq!((s, v["code"].as_str()), (403, Some("R1110")), "{v}");
    // Seul l'admin de la plateforme invite ou réinitialise.
    let (s, _) = call(&c, "POST", "/v1/mfa/alice/invitation", Value::Null).await;
    assert_eq!(s, 403);
    assert_eq!(
        call(&c, "DELETE", "/v1/mfa/alice", Value::Null).await.0,
        403
    );
    let (s, v) = call(&root, "POST", "/v1/mfa/bob/invitation", Value::Null).await;
    assert_eq!((s, v["code"].as_str()), (404, Some("R1104")));
    // root n'est pas une personne : pas de second facteur pour lui.
    let any = serde_json::json!({ "invitation": "X" });
    let (s, v) = call(&root, "POST", "/v1/mfa/enrolement", any).await;
    assert_eq!((s, v["code"].as_str()), (403, Some("R1115")), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_first_code_does_not_enrol() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let (_, v) = call(&root, "POST", "/v1/mfa/alice/invitation", Value::Null).await;
    let inv = serde_json::json!({ "invitation": v["code"] });
    let (_, v) = call(&c, "POST", "/v1/mfa/enrolement", inv).await;
    let bad = serde_json::json!({ "code": "0" });
    let (s, r) = call(&c, "POST", "/v1/mfa/confirmation", bad).await;
    assert_eq!((s, r["code"].as_str()), (403, Some("R1113")), "{r}");
    let now = NOW;
    let mfa = Mfa::new(
        env.state.clone(),
        Arc::new(FakeSealer {
            state: None,
            locked: false,
            temoin: false,
        }),
    );
    let code = code_of(v["secret"].as_str().unwrap(), now);
    let e = mfa.verify(&"alice".parse().unwrap(), &code).await;
    assert_eq!(e.unwrap_err().code(), "R1112", "pas encore enrôlée");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_survives_restart() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let secret = enrol(&root, &c).await;
    let later = NOW + 60;
    // Une instance neuve n'a en mémoire rien de la précédente.
    let mfa = || {
        let sealer = Arc::new(FakeSealer {
            state: None,
            locked: false,
            temoin: false,
        });
        Mfa::with_clock(env.state.clone(), sealer, Arc::new(move || later))
    };
    let name = "alice".parse().unwrap();
    for _ in 0..5 {
        assert!(mfa().verify(&name, "0").await.is_err());
    }
    let good = code_of(&secret, later);
    let e = mfa().verify(&name, &good).await.unwrap_err();
    assert_eq!(e.code(), "R1114", "{e}");
    let (s, _) = call(&root, "DELETE", "/v1/mfa/alice", Value::Null).await;
    assert_eq!(s, 200);
    assert_eq!(
        mfa().verify(&name, &good).await.unwrap_err().code(),
        "R1112"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn used_code_is_remembered_across_restart() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let secret = enrol(&root, &c).await;
    let later = NOW + 60;
    let good = code_of(&secret, later);
    let mfa = || {
        let sealer = Arc::new(FakeSealer {
            state: None,
            locked: false,
            temoin: false,
        });
        Mfa::with_clock(env.state.clone(), sealer, Arc::new(move || later))
    };
    let name = "alice".parse().unwrap();
    // Deux demandes simultanées avec le même code : une seule passe.
    let shared = mfa();
    let (a, b) = tokio::join!(shared.verify(&name, &good), shared.verify(&name, &good));
    assert!(a.is_ok() != b.is_ok());
    assert!(mfa().verify(&name, &good).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_vault_refuses_mfa() {
    let env = start(admin(), true).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let (_, v) = call(&root, "POST", "/v1/mfa/alice/invitation", Value::Null).await;
    let sock = env.listen("l", env.trail.clone(), alice(), true);
    let c = ApiClient::new(&sock);
    let inv = serde_json::json!({ "invitation": v["code"] });
    let (s, v) = call(&c, "POST", "/v1/mfa/enrolement", inv.clone()).await;
    assert_eq!((s, v["code"].as_str()), (503, Some("R1020")), "{v}");
    // L'invitation n'a pas été perdue pour autant.
    let c = ApiClient::new(&env.as_identity(alice()).await);
    assert_eq!(call(&c, "POST", "/v1/mfa/enrolement", inv).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mfa_events_committed_without_secret_or_code() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let (_, v) = call(&root, "POST", "/v1/mfa/alice/invitation", Value::Null).await;
    let invitation = v["code"].as_str().unwrap().to_owned();
    let inv = serde_json::json!({ "invitation": invitation });
    let (_, v) = call(&c, "POST", "/v1/mfa/enrolement", inv).await;
    let secret = v["secret"].as_str().unwrap().to_owned();
    assert!(v["adresse"].as_str().unwrap().contains(&secret));
    let code = code_of(&secret, NOW);
    let body = serde_json::json!({ "code": code });
    assert_eq!(call(&c, "POST", "/v1/mfa/confirmation", body).await.0, 200);
    call(&root, "DELETE", "/v1/mfa/alice", Value::Null).await;
    let log = std::fs::read_to_string(&env.audit).unwrap();
    for a in [
        "mfa-inviter",
        "mfa-enroler",
        "mfa-confirmer",
        "mfa-reinitialiser",
    ] {
        assert_eq!(log.matches(&format!("\"{a}\"")).count(), 1, "{a}\n{log}");
    }
    for s in [&invitation, &secret, &code] {
        assert!(!log.contains(s.as_str()), "{s} dans l'audit");
    }
    assert_eq!(env.state.read().audit_head().unwrap().0, 5, "tous validés");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_person_forgets_their_second_factor() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let c = ApiClient::new(&env.as_identity(alice()).await);
    let secret = enrol(&root, &c).await;
    root.request("DELETE", "/v1/objects/personne/plateforme/alice", None, &[])
        .await
        .unwrap();
    let mfa = Mfa::new(
        env.state.clone(),
        Arc::new(FakeSealer {
            state: None,
            locked: false,
            temoin: false,
        }),
    );
    let e = mfa
        .verify(&"alice".parse().unwrap(), &code_of(&secret, 0))
        .await;
    assert_eq!(e.unwrap_err().code(), "R1112");
}
