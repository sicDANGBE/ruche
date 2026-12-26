//! `POST /v1/images/check`.
mod common;

use common::{Env, PIN, admin, apply, call, member, service_toml, start};
use ruche_api::ApiClient;
use ruche_config::{Diagnostic, Level, NamespaceSpec, Object};
use ruche_image::{Detail, Rule, Status, Verdict};
use ruche_state::Command;
use serde_json::{Value, json};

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
        for path in ["/v1/images/check", "/v1/images/sbom", "/v1/images/harden"] {
            let (s, v) = call(&c, "POST", path, body.clone()).await;
            assert_eq!(s, 403, "{v}");
        }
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

fn ns(parent: &str, name: &str, level: Option<&str>) -> String {
    let more = level.map_or(String::new(), |l| format!("[images]\nniveau = \"{l}\"\n"));
    format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{name}\"\nnamespace = \"{parent}\"\n{more}"
    )
}

/// Namespace tel que le jalon 1 l'a rangé : sans niveau.
async fn milestone1(env: &Env, name: &str) {
    let l = ruche_config::load("n".as_ref(), &ns("plateforme", name, None)).unwrap();
    env.state
        .write(Command::Put(Box::new(l.object)))
        .await
        .unwrap();
}

fn spec(env: &Env, path: &str) -> NamespaceSpec {
    let state = env.state.read();
    let all = state.list(ruche_config::Kind::Namespace, None).into_iter();
    all.filter_map(|v| match &v.value {
        Object::Namespace(n) if n.path.to_string() == path => Some(n.clone()),
        _ => None,
    })
    .next()
    .unwrap()
}

fn codes(v: &Value) -> Vec<&str> {
    let all = v["avertissements"].as_array().unwrap().iter();
    all.map(|d| d["code"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn new_namespace_defaults_to_durci() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (s, v) = apply(&c, "n", &ns("plateforme", "maison", None)).await;
    assert_eq!((s, codes(&v)), (200, vec![]), "{v}");
    assert_eq!(spec(&env, "maison").image_level, Some(Level::Durci));
    // Encore le même fichier : rien ne change, rien à dire.
    let (s, v) = apply(&c, "n", &ns("plateforme", "maison", None)).await;
    assert_eq!((s, codes(&v)), (200, vec![]), "{v}");
    assert_eq!(spec(&env, "maison").image_level, Some(Level::Durci));
}

#[tokio::test]
async fn child_inherits_when_unset() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "n", &ns("plateforme", "maison", Some("compat"))).await;
    let (s, v) = apply(&c, "n", &ns("maison", "site", None)).await;
    assert_eq!((s, codes(&v)), (200, vec![]), "{v}");
    assert_eq!(spec(&env, "maison/site").image_level, None);
}

#[tokio::test]
async fn reapplying_old_file_keeps_level_and_warns() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    milestone1(&env, "ancien").await;
    let (s, v) = apply(&c, "n", &ns("plateforme", "ancien", None)).await;
    assert_eq!((s, codes(&v)), (200, vec!["W0820"]), "{v}");
    let help = v["avertissements"][0]["rendu"].to_string();
    assert!(help.contains("niveau = "), "{v}");
    assert_eq!(spec(&env, "ancien").image_level, None);
    // Ligne effacée du fichier : elle ne relève ni n'abaisse rien en silence.
    apply(&c, "n", &ns("plateforme", "banc", Some("compat"))).await;
    let (_, v) = apply(&c, "n", &ns("plateforme", "banc", None)).await;
    assert_eq!(codes(&v), ["W0820"], "{v}");
    assert_eq!(spec(&env, "banc").image_level, Some(Level::Compat));
    // Dit explicitement, `compat` ne prévient plus.
    let (_, v) = apply(&c, "n", &ns("plateforme", "banc", Some("compat"))).await;
    assert!(codes(&v).is_empty(), "{v}");
}

#[tokio::test]
async fn child_cannot_relax() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "n", &ns("plateforme", "maison", Some("durci"))).await;
    let (s, v) = apply(&c, "n", &ns("maison", "site", Some("compat"))).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "R0821", "{v}");
}

#[tokio::test]
async fn raising_level_lists_noncompliant_services() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    milestone1(&env, "maison").await;
    let submitted = || std::mem::take(&mut *env.images.submitted.lock().unwrap());
    apply(&c, "n", &ns("plateforme", "maison", None)).await;
    apply(&c, "n", &ns("plateforme", "maison", Some("compat"))).await;
    assert!(submitted().is_empty(), "rien n'est relevé");
    let (s, v) = apply(&c, "n", &ns("plateforme", "maison", Some("durci"))).await;
    assert_eq!((s, codes(&v)), (200, vec!["W0821"]), "{v}");
    assert_eq!(submitted(), ["maison"]);
    let (_, v) = apply(&c, "n", &ns("plateforme", "maison", Some("durci"))).await;
    assert!(codes(&v).is_empty(), "déjà au niveau : {v}");
}

#[tokio::test]
async fn refused_image_is_not_stored_and_is_audited() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    *env.images.refusal.lock().unwrap() = Some(Diagnostic::error("R0801", "root"));
    let (s, v) = apply(&c, "web.toml", &service_toml("maison", "web")).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["diagnostics"][0]["code"], "R0801", "{v}");
    assert!(
        v["diagnostics"][0]["rendu"]
            .to_string()
            .contains("web.toml"),
        "{v}"
    );
    let list = env
        .state
        .read()
        .list(ruche_config::Kind::Service, None)
        .len();
    assert_eq!(list, 0);
    let (_, v) = call(&c, "GET", "/v1/audit", Value::Null).await;
    assert!(v.to_string().contains("refus"), "{v}");
}

#[tokio::test]
async fn used_exceptions_are_audited() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    *env.images.exceptions.lock().unwrap() = vec!["P10:/a/clef.pem".into()];
    let (s, v) = apply(&c, "web.toml", &service_toml("maison", "web")).await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = call(&c, "GET", "/v1/audit", Value::Null).await;
    assert!(v.to_string().contains("P10:/a/clef.pem"), "{v}");
}

#[tokio::test]
async fn lowering_the_level_warns_and_is_audited() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "n", &ns("plateforme", "maison", Some("durci"))).await;
    let (s, v) = apply(&c, "n", &ns("plateforme", "maison", Some("compat"))).await;
    assert_eq!((s, codes(&v)), (200, vec!["W0824"]), "{v}");
    let (_, v) = call(&c, "GET", "/v1/audit", Value::Null).await;
    let t = v.to_string();
    assert!(
        t.contains("\"avant\":\"durci\"") && t.contains("compat"),
        "{v}"
    );
    // Sans changement, rien de plus que l'habituel.
    let (_, v) = apply(&c, "n", &ns("plateforme", "maison", Some("compat"))).await;
    assert!(codes(&v).is_empty(), "{v}");
}
