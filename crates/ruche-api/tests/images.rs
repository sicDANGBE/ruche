//! `POST /v1/images/check`.
mod common;

use common::{PIN, admin, call, member, start};
use ruche_api::ApiClient;
use ruche_image::{Detail, Rule, Status, Verdict};
use serde_json::json;

fn verdict(rule: Rule, status: Status) -> Verdict {
    Verdict {
        rule,
        status,
        details: vec![Detail {
            sujet: "/bin/su".into(),
            note: None,
        }],
        fix: Some("quoi faire".into()),
    }
}

fn image(registry: &str) -> String {
    format!("{registry}/x/y@sha256:{PIN}")
}

#[tokio::test]
async fn check_returns_every_verdict_with_its_code() {
    let env = start(member("maison"), false).await;
    let c = ApiClient::new(&env.socket);
    *env.images.verdicts.lock().unwrap() = vec![
        verdict(Rule::P2, Status::Manque),
        verdict(Rule::P8, Status::Averti),
    ];
    let body = json!({ "image": image("docker.io"), "namespace": "maison" });
    let (s, v) = call(&c, "POST", "/v1/images/check", body).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["conforme"], false);
    assert_eq!(
        v["regles"][0],
        json!({
            "regle": "P2", "code": "R0802", "etat": "manque", "bloquante": true,
            "titre": "aucun fichier setuid, aucune capacité de fichier",
            "details": [{ "sujet": "/bin/su", "note": null }], "aide": "quoi faire",
        })
    );
    *env.images.verdicts.lock().unwrap() = vec![verdict(Rule::P8, Status::Averti)];
    let body = json!({ "image": image("docker.io"), "namespace": "maison" });
    let (_, v) = call(&c, "POST", "/v1/images/check", body).await;
    assert_eq!(v["conforme"], true, "un avertissement ne bloque pas");
    assert_eq!(
        env.images.asked.lock().unwrap()[0].0.as_deref(),
        Some("maison")
    );
}

#[tokio::test]
async fn check_needs_write_in_the_namespace() {
    let env = start(member("maison"), false).await;
    let c = ApiClient::new(&env.socket);
    for body in [
        json!({ "image": image("docker.io"), "namespace": "autre" }),
        // Sans namespace, n'importe quel registre : réservé à la plateforme.
        json!({ "image": image("docker.io") }),
    ] {
        let (s, v) = call(&c, "POST", "/v1/images/check", body).await;
        assert_eq!(s, 403, "{v}");
    }
    assert!(
        env.images.asked.lock().unwrap().is_empty(),
        "rien n'est tiré"
    );
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let body = json!({ "image": image("docker.io") });
    let (s, v) = call(&c, "POST", "/v1/images/check", body).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test]
async fn bad_reference_and_registry_are_explained() {
    let env = start(member("maison"), false).await;
    let c = ApiClient::new(&env.socket);
    let ask = async |image: String| {
        let body = json!({ "image": image, "namespace": "maison" });
        call(&c, "POST", "/v1/images/check", body).await
    };
    let (s, v) = ask("nginx:1.27".into()).await;
    assert_eq!((s, v["code"].as_str()), (400, Some("R0210")), "{v}");
    assert!(v["aide"].as_str().unwrap().contains("@sha256:"));
    let (s, v) = ask(image("ghcr.io")).await;
    assert_eq!((s, v["code"].as_str()), (422, Some("R0300")), "{v}");
}
