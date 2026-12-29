mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use ruche_api::{ApiClient, ApiContext, FileTrail, Trail, TrailError, serve};
use ruche_audit::{AuditEntry, Outcome};
use ruche_authz::{Identity, Role, RoleBinding};
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_valid_service_returns_revision() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (status, body) = apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 1);
    let (status, bytes) = c
        .request("GET", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert_eq!(status, 200);
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["key"], "service/a/x/web");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_invalid_returns_422_with_diagnostics() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let bad = service_toml("a/x", "web").replace("memory", "memroy");
    let (status, body) = apply(&c, "web.toml", &bad).await;
    assert_eq!(status, 422);
    let d = &body["diagnostics"][0];
    assert_eq!(d["code"], "R0104");
    assert!(d["rendu"].as_str().unwrap().contains("--> web.toml:"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_validator_refusal_is_422_and_audited() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    assert_eq!(
        apply(&c, "web.toml", &service_toml("a/x", "web")).await.0,
        200
    );
    let (status, body) = apply(&c, "refuse.toml", &service_toml("a/x", "refuse")).await;
    assert_eq!(status, 422, "{body}");
    let d = &body["diagnostics"][0];
    assert_eq!(d["code"], "R0701");
    assert_eq!(d["message"], "refusé (1 services)");
    assert!(d["rendu"].as_str().unwrap().contains("refuse.toml"), "{d}");
    assert!(d["rendu"].as_str().unwrap().contains("aide de test"), "{d}");
    let (status, _) = c
        .request("GET", "/v1/objects/service/a/x/refuse", None, &[])
        .await
        .unwrap();
    assert_eq!(status, 404, "rien d'écrit");
    let log = std::fs::read_to_string(&env.audit).unwrap();
    assert!(log.contains("refuse") && log.contains("refus"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_uid_gets_403_and_is_audited() {
    let env = start(member("a/x"), false).await;
    let c = ApiClient::new(&env.socket);
    let (status, body) = apply(&c, "web.toml", &service_toml("b/y", "web")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body["erreur"].as_str().unwrap().contains("b/y"));
    let log = std::fs::read_to_string(&env.audit).unwrap();
    assert!(log.contains("\"outcome\":\"refus\""), "{log}");
    let (status, _) = apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_secret_has_no_value() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let src = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"a/x\"\nvaleur = \"supersecret\"\n";
    let (status, body) = apply(&c, "pg.toml", src).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["avertissements"][0]["code"], "W0210");
    let (_, bytes) = c
        .request("GET", "/v1/objects/secret/a/x/pg", None, &[])
        .await
        .unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains("supersecret"));
    assert!(!text.contains("ciphertext"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secret_refused_while_locked() {
    let env = start(admin(), true).await;
    let c = ApiClient::new(&env.socket);
    let src =
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"a/x\"\ngenerer = 16\n";
    let (status, body) = apply(&c, "pg.toml", src).await;
    assert_eq!(status, 503);
    assert!(body["aide"].as_str().unwrap().contains("ruche unlock"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_then_404() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    let (s, _) = c
        .request("DELETE", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 200);
    let (s, _) = c
        .request("GET", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_filters_by_rights() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "a.toml", &service_toml("a/x", "web")).await;
    apply(&c, "b.toml", &service_toml("b/y", "web")).await;
    let (_, bytes) = c
        .request("GET", "/v1/objects/service", None, &[])
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
    let (_, bytes) = c
        .request("GET", "/v1/objects/service?namespace=a/x", None, &[])
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_streams_changes() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let mut lines = c.watch().await.unwrap();
    apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["type"], "modifie");
    assert_eq!(v["key"], "service/a/x/web");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_api_version_path_is_404_with_hint() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (s, bytes) = c.request("GET", "/v9/status", None, &[]).await.unwrap();
    assert_eq!(s, 404);
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(v["aide"].as_str().unwrap().contains("/v1/"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_lock() {
    let env = start(admin(), true).await;
    let c = ApiClient::new(&env.socket);
    let (s, bytes) = c.request("GET", "/v1/status", None, &[]).await.unwrap();
    assert_eq!(s, 200);
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["verrouille"], true);
}

/// Pour `ruche debug env` : longueur et date, jamais la valeur.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_dates_secrets_and_keeps_generated_length() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (s, _) = apply(
        &c,
        "s.toml",
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pw\"\nnamespace = \"a/x\"\ngenerer = 32\n",
    )
    .await;
    assert_eq!(s, 200);
    let (_, bytes) = c
        .request("GET", "/v1/objects/secret/a/x/pw", None, &[])
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    let o = &v["objet"]["Secret"];
    assert_eq!(o["source"], "***");
    assert_eq!(o["generated"], 32);
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let at = o["modified"]["secs_since_epoch"].as_u64().unwrap();
    assert!(now - at < 60, "{at}");
}

async fn get(c: &ApiClient, path: &str) -> (u16, Value) {
    let (s, b) = c.request("GET", path, None, &[]).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_fails_when_audit_fails() {
    let env = start_with(admin(), false, |t| Arc::new(Broken(t))).await;
    let c = ApiClient::new(&env.socket);
    let (s, body) = apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(s, 503, "{body}");
    assert_eq!(body["code"], "R1201");
    assert_eq!(get(&c, "/v1/objects/service/a/x/web").await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_fails_when_audit_fails() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    // Même état, audit en panne : la suppression est refusée.
    let broken = env.with_trail(|t| Arc::new(Broken(t))).await;
    let b = ApiClient::new(&broken);
    let (s, bytes) = b
        .request("DELETE", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 503, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(get(&c, "/v1/objects/service/a/x/web").await.0, 200);
}

fn commit_entry(i: u64) -> AuditEntry {
    AuditEntry {
        at: std::time::SystemTime::now(),
        actor: "alice".into(),
        action: "debug-tracer".into(),
        target: "service/a/x/web".into(),
        outcome: Outcome::Ok,
        details: Some(serde_json::json!({ "n": i })),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_puts_every_head_in_raft() {
    let env = start(admin(), false).await;
    for i in 1..=3 {
        assert_eq!(env.trail.commit(commit_entry(i)).await.unwrap(), i);
        assert_eq!(env.state.read().audit_head().unwrap().0, i);
    }
    // `record` seul n'écrit dans l'état que toutes les 100 entrées.
    env.trail.record(commit_entry(4)).await.unwrap();
    assert_eq!(env.state.read().audit_head().unwrap().0, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_fails_when_file_cannot_be_written() {
    let env = start(admin(), false).await;
    let t = FileTrail::open(
        std::path::Path::new("/dev/full"),
        env.state.clone(),
        env.local.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(
        t.commit(commit_entry(1)).await,
        Err(TrailError::Write(_))
    ));
    assert_eq!(env.state.read().audit_head(), None);
}

fn cut_last_line(p: &std::path::Path) {
    let text = std::fs::read_to_string(p).unwrap();
    let mut l: Vec<&str> = text.lines().collect();
    l.pop();
    std::fs::write(p, l.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_via_api_detects_truncation() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    for i in 0..3 {
        env.trail.commit(commit_entry(i)).await.unwrap();
    }
    let (s, v) = get(&c, "/v1/audit/verify").await;
    assert_eq!((s, &v["entrees"]), (200, &serde_json::json!(3)));
    cut_last_line(&env.audit);
    let (s, v) = get(&c, "/v1/audit/verify").await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["code"], "R1202");
}

/// Un journal altéré n'empêche pas Ruche de démarrer, mais la rupture reste
/// écrite pour toujours et l'ancien fichier est gardé.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_log_is_set_aside_and_reported() {
    let env = start(admin(), false).await;
    for i in 0..3 {
        env.trail.commit(commit_entry(i)).await.unwrap();
    }
    cut_last_line(&env.audit);
    let socket = env.with_trail(|t| t).await;
    let c = ApiClient::new(&socket);
    let (s, v) = get(&c, "/v1/audit/verify").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["ruptures"], 1);
    let (_, v) = get(&c, "/v1/audit?action=audit-rompu").await;
    let e = &v["entrees"][0];
    assert!(e["details"]["raison"].as_str().unwrap().contains("tronqué"));
    let kept = e["details"]["ancien_fichier"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(kept).unwrap().lines().count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_list_hides_other_namespaces() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    for ns in ["a/x", "a/y", "b/x"] {
        apply(&c, "web.toml", &service_toml(ns, "web")).await;
        apply(&c, "api.toml", &service_toml(ns, "api")).await;
    }
    let count = |v: &Value| v["entrees"].as_array().unwrap().len();
    let (_, v) = get(&c, "/v1/audit").await;
    assert_eq!(count(&v), 6);
    let (_, v) = get(
        &c,
        "/v1/audit?namespace=a/x&service=web&action=apply&depuis=1h",
    )
    .await;
    assert_eq!(count(&v), 1, "{v}");
    assert_eq!(v["entrees"][0]["target"], "service/a/x/web");
    let (_, v) = get(&c, "/v1/audit?namespace=a").await;
    assert_eq!(count(&v), 4, "un namespace couvre ses projets");
    assert_eq!(get(&c, "/v1/audit?depuis=hier").await.0, 400);

    let project = Identity {
        name: "uid:1001".into(),
        roles: vec![RoleBinding {
            role: Role::ProjectAdmin,
            scope: "a".parse().unwrap(),
        }],
        ..Identity::default()
    };
    let c = ApiClient::new(&env.as_identity(project).await);
    let (s, v) = get(&c, "/v1/audit").await;
    assert_eq!((s, count(&v)), (200, 4), "{v}");

    let c = ApiClient::new(&env.as_identity(member("a/x")).await);
    assert_eq!(get(&c, "/v1/audit").await.0, 403);
    assert_eq!(get(&c, "/v1/audit/verify").await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_stop_pins_the_end_of_the_log() {
    let env = start(admin(), false).await;
    let t = FileTrail::open(&env.audit, env.state.clone(), env.local.clone())
        .await
        .unwrap();
    t.record(commit_entry(1)).await.unwrap();
    t.record(commit_entry(2)).await.unwrap();
    assert_eq!(env.state.read().audit_head(), None);
    t.checkpoint().await;
    assert_eq!(env.state.read().audit_head().unwrap().0, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grant_records_giver_and_date() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (s, b) = apply(&c, "d.toml", &droit("a/x", "\"debug\"")).await;
    assert_eq!(s, 200, "{b}");
    let (_, v) = get(&c, "/v1/objects/droit/a/x/alice-x").await;
    let d = &v["objet"]["Droit"];
    assert_eq!(d["granted_by"], "uid:0");
    assert!(d["granted_at"]["secs_since_epoch"].as_u64().unwrap() > 1_700_000_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn droit_change_is_committed_to_audit() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(env.state.read().audit_head(), None);
    apply(&c, "a.toml", ALICE).await;
    apply(&c, "d.toml", &droit("a/x", "\"debug-tracer\"")).await;
    assert_eq!(env.state.read().audit_head().unwrap().0, 3);
    let (_, v) = get(&c, "/v1/audit?namespace=a/x").await;
    let e = v["entrees"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(e["details"]["personne"], "alice");
    assert_eq!(e["details"]["droits"][0], "debug-tracer");
    c.request("DELETE", "/v1/objects/droit/a/x/alice-x", None, &[])
        .await
        .unwrap();
    assert_eq!(env.state.read().audit_head().unwrap().0, 4);
}

/// Un admin de projet ne touche pas à un droit d'admin, même déjà écrit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_admin_cannot_replace_or_delete_an_admin_grant() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "d.toml", &droit("a", "\"admin\"")).await;
    let pa = Identity {
        name: "bob".into(),
        roles: vec![RoleBinding {
            role: Role::ProjectAdmin,
            scope: "a".parse().unwrap(),
        }],
        ..Identity::default()
    };
    let c = ApiClient::new(&env.as_identity(pa).await);
    let new = droit("a", "\"admin\"").replace("alice-x", "autre");
    assert_eq!(apply(&c, "d.toml", &new).await.0, 403, "nouveau droit");
    assert_eq!(apply(&c, "d.toml", &droit("a", "\"debug\"")).await.0, 403);
    let (s, _) = c
        .request("DELETE", "/v1/objects/droit/a/alice-x", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 403);
    assert_eq!(apply(&c, "d.toml", &droit("a/x", "\"debug\"")).await.0, 200);
}

/// Sinon une nouvelle personne du même nom hériterait des droits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_person_deletes_their_rights() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "a.toml", ALICE).await;
    apply(&c, "d.toml", &droit("a/x", "\"debug\"")).await;
    let (s, _) = c
        .request("DELETE", "/v1/objects/personne/plateforme/alice", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 200);
    assert_eq!(get(&c, "/v1/objects/droit/a/x/alice-x").await.0, 404);
}

fn namespace_toml(parent: &str, name: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{name}\"\nnamespace = \"{parent}\"\n"
    )
}

/// Ses services tourneraient encore, sans domaines, ni registres, ni niveau.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_is_not_deleted_with_its_content() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let secret =
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"pg\"\nnamespace = \"a/x\"\ngenerer = 16\n";
    for src in [
        namespace_toml("plateforme", "a"),
        namespace_toml("a", "x"),
        // Même début de nom : ce n'est pas son contenu.
        namespace_toml("plateforme", "ab"),
        service_toml("a/x", "web"),
        secret.into(),
    ] {
        let (s, b) = apply(&c, "o.toml", &src).await;
        assert_eq!(s, 200, "{b}");
    }
    let delete = async |path: &str| {
        let path = format!("/v1/objects/{path}");
        let r = c.request("DELETE", &path, None, &[]).await;
        let (s, b) = r.unwrap();
        (s, String::from_utf8(b.to_vec()).unwrap())
    };
    let (s, b) = delete("namespace/a/x").await;
    assert_eq!(s, 409, "{b}");
    for part in ["R0824", "service/a/x/web", "secret/a/x/pg", "ruche delete"] {
        assert!(b.contains(part), "{part} absent : {b}");
    }
    let (s, b) = delete("namespace/plateforme/a").await;
    assert_eq!(s, 409, "{b}");
    assert!(b.contains("namespace/a/x"), "{b}");
    assert_eq!(get(&c, "/v1/objects/namespace/a/x").await.0, 200);

    assert_eq!(delete("namespace/plateforme/ab").await.0, 200);
    for path in [
        "service/a/x/web",
        "secret/a/x/pg",
        "namespace/a/x",
        "namespace/plateforme/a",
    ] {
        let (s, b) = delete(path).await;
        assert_eq!(s, 200, "{path} : {b}");
    }
}

/// Ni une tâche.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_used_by_a_task_is_not_deleted() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let config = "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"a/x\"\n[valeurs]\nLANGUE = \"fr\"\n";
    let nuit = tache_toml("nuit").replacen("[image]", "env_de = [\"reglages\"]\n[image]", 1);
    for src in [config, &nuit] {
        let (s, b) = apply(&c, "o.toml", src).await;
        assert_eq!(s, 200, "{b}");
    }
    let path = "/v1/objects/config/a/x/reglages";
    let (s, b) = c.request("DELETE", path, None, &[]).await.unwrap();
    let b = String::from_utf8(b.to_vec()).unwrap();
    assert!(s == 409 && b.contains("R0825") && b.contains("nuit"), "{b}");
}

fn disque_toml(name: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{name}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/{name}\"\nusage = \"sauvegarde\"\n"
    )
}

/// Sans sa clé, un disque S3 ne sert à rien : c'est dit à la déclaration, et elle ne part
/// pas avant lui.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_of_a_disk_is_asked_for_and_kept() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let disque = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"https://s3.example.org\"\nregion = \"r\"\nseau = \"s\"\nsecret = \"cle\"\nusage = \"sauvegarde\"\n";
    let secret = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle\"\nnamespace = \"plateforme\"\nvaleur = \"a:b\"\n";
    let (s, b) = apply(&c, "o.toml", disque).await;
    assert_eq!(
        (s, b["avertissements"][0]["code"].as_str()),
        (200, Some("W0251"))
    );
    assert_eq!(apply(&c, "o.toml", secret).await.0, 200);
    let (s, b) = apply(&c, "o.toml", disque).await;
    assert_eq!((s, b.to_string().contains("W0251")), (200, false), "{b}");
    let delete = async |path: &str| {
        let path = format!("/v1/objects/{path}");
        let r = c.request("DELETE", &path, None, &[]).await;
        let (s, b) = r.unwrap();
        (s, String::from_utf8(b.to_vec()).unwrap())
    };
    let (s, b) = delete("secret/plateforme/cle").await;
    assert!(s == 409 && b.contains("R1708") && b.contains("loin"), "{b}");
    assert_eq!(delete("disque/plateforme/loin").await.0, 200);
    assert_eq!(delete("secret/plateforme/cle").await.0, 200);
}

/// Les copies du service s'arrêteraient sans bruit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_is_not_deleted_while_a_service_uses_it() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let web = format!(
        "{}\n[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/bin/export\"]\n",
        service_toml("a/x", "web")
    );
    for src in [
        namespace_toml("plateforme", "a"),
        namespace_toml("a", "x"),
        disque_toml("coffre"),
        disque_toml("pc"),
        web.clone(),
    ] {
        let (s, b) = apply(&c, "o.toml", &src).await;
        assert_eq!(s, 200, "{b}");
    }
    let (s, v) = get(&c, "/v1/objects/disque").await;
    assert_eq!((s, v.as_array().unwrap().len()), (200, 2), "{v}");
    let delete = async |path: &str| {
        let path = format!("/v1/objects/{path}");
        let r = c.request("DELETE", &path, None, &[]).await;
        let (s, b) = r.unwrap();
        (s, String::from_utf8(b.to_vec()).unwrap())
    };
    let (s, b) = delete("disque/plateforme/coffre").await;
    assert_eq!(s, 409, "{b}");
    for part in ["R1708", "a/x/web", "vers"] {
        assert!(b.contains(part), "{part} absent : {b}");
    }
    assert_eq!(delete("disque/plateforme/pc").await.0, 200);
    assert_eq!(delete("service/a/x/web").await.0, 200);
    assert_eq!(delete("disque/plateforme/coffre").await.0, 200);
}

fn sauvegarde_toml(vers: &str) -> String {
    format!(
        "{}\n[sauvegarde]\nvers = [\"{vers}\"]\nexport = [\"/bin/export\"]\n",
        service_toml("a/x", "web")
    )
}

/// Choisir ce qui est copié, et où, revient à l'administrateur de la plateforme.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_platform_admin_changes_the_backup_section() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    let chef = Identity {
        name: "chef".into(),
        roles: vec![RoleBinding {
            role: Role::ProjectAdmin,
            scope: "a".parse().unwrap(),
        }],
        ..Identity::default()
    };
    let sans = service_toml("a/x", "web");
    let (coffre, pc) = (sauvegarde_toml("coffre"), sauvegarde_toml("pc"));
    for id in [member("a/x"), chef] {
        let nom = id.name.clone();
        let c = ApiClient::new(&env.as_identity(id).await);
        let refuse = async |src: &str, cas: &str| {
            let (s, v) = apply(&c, "web.toml", src).await;
            assert_eq!((s, v["code"].as_str()), (403, Some("R1709")), "{nom} {cas}");
            assert!(v["aide"].is_string(), "{v}");
        };
        // Service neuf, puis service sans section.
        refuse(&coffre, "neuf").await;
        assert_eq!(apply(&c, "web.toml", &sans).await.0, 200);
        assert_eq!(apply(&c, "web.toml", &sans).await.0, 200);
        refuse(&coffre, "ajout").await;
        assert_eq!(apply(&root, "web.toml", &coffre).await.0, 200);
        refuse(&pc, "changement").await;
        refuse(&sans, "retrait").await;
        // Le reste du service lui appartient toujours.
        let ailleurs = coffre.replace("64Mi", "128Mi");
        assert_eq!(apply(&c, "web.toml", &ailleurs).await.0, 200);
        let (_, v) = get(&root, "/v1/audit?action=apply").await;
        let refus = v["entrees"].as_array().unwrap().iter();
        let refus = refus.filter(|e| {
            e["target"] == "service/a/x/web" && e["outcome"] == "refus" && e["actor"] == *nom
        });
        assert_eq!(refus.count(), 4, "{v}");
        // Supprimer le service entier reste permis.
        let r = c.request("DELETE", "/v1/objects/service/a/x/web", None, &[]);
        assert_eq!(r.await.unwrap().0, 200);
    }
}

/// La section renvoyée par le membre était la bonne quand il l'a envoyée.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_apply_does_not_undo_a_backup_change() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    let c = ApiClient::new(&env.as_identity(member("a/x")).await);
    let sans = service_toml("a/x", "web");
    assert_eq!(apply(&root, "web.toml", &sans).await.0, 200);
    let gate = env.images.gate.clone().lock_owned().await;
    env.images.submitted.lock().unwrap().clear();
    let late = async { apply(&c, "web.toml", &sans).await };
    let change = async {
        while env.images.submitted.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let neuf = ruche_config::load(std::path::Path::new("t.toml"), &sauvegarde_toml("coffre"));
        let put = ruche_state::Command::Put(Box::new(neuf.unwrap().object));
        env.state.write(put).await.unwrap();
        drop(gate);
    };
    let ((s, v), ()) = tokio::join!(late, change);
    assert_eq!((s, v["code"].as_str()), (403, Some("R1709")), "{v}");
    let (_, v) = get(&root, "/v1/objects/service/a/x/web").await;
    assert!(v.to_string().contains("coffre"), "{v}");
}

/// De même si le disque part pendant que l'image du service est lue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_is_refused_if_its_disk_left_meanwhile() {
    let env = start(admin(), false).await;
    let ctx = ApiContext {
        validate: Arc::new(|store, o| {
            let sans_disque = matches!(o, ruche_config::Object::Service(_))
                && store.list(ruche_config::Kind::Disque, None).is_empty();
            let refus = ruche_config::Diagnostic::error("R1706", "disque inconnu");
            sans_disque.then_some(refus).into_iter().collect()
        }),
        ..env.context(admin(), false)
    };
    let socket = env.dir.path().join("disques.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(serve(listener, ctx));
    let c = ApiClient::new(&socket);
    apply(&c, "n.toml", &namespace_toml("plateforme", "a")).await;
    apply(&c, "d.toml", &disque_toml("coffre")).await;
    let gate = env.images.gate.clone().lock_owned().await;
    let toml = format!(
        "{}\n[sauvegarde]\nvers = [\"coffre\"]\nexport = [\"/bin/export\"]\n",
        service_toml("a", "web")
    );
    let late = async { apply(&c, "web.toml", &toml).await };
    let gone = async {
        while env.images.submitted.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let r = c.request("DELETE", "/v1/objects/disque/plateforme/coffre", None, &[]);
        assert_eq!(r.await.unwrap().0, 200);
        drop(gate);
    };
    let ((s, b), ()) = tokio::join!(late, gone);
    assert_eq!(s, 422, "{b}");
    assert!(b.to_string().contains("R1706"), "{b}");
    assert_eq!(get(&c, "/v1/objects/service/a/web").await.0, 404);
}

/// Un service sans ses réglages ne redémarrerait plus.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_in_use_is_not_deleted() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let web = service_toml("a", "web");
    let using = web.replacen("[image]", "env_de = [\"reglages\"]\n[image]", 1);
    assert_ne!(web, using);
    let config = "api = \"ruche/v1\"\nkind = \"config\"\nname = \"reglages\"\nnamespace = \"a\"\n[valeurs]\nLANGUE = \"fr\"\n";
    for src in [&namespace_toml("plateforme", "a"), config, &using] {
        let (s, b) = apply(&c, "o.toml", src).await;
        assert_eq!(s, 200, "{b}");
    }
    let delete = async || {
        let path = "/v1/objects/config/a/reglages";
        let (s, b) = c.request("DELETE", path, None, &[]).await.unwrap();
        (s, String::from_utf8(b.to_vec()).unwrap())
    };
    let (s, b) = delete().await;
    assert_eq!(s, 409, "{b}");
    assert!(b.contains("R0825") && b.contains("web"), "{b}");
    assert_eq!(apply(&c, "o.toml", &web).await.0, 200);
    let (s, b) = delete().await;
    assert_eq!(s, 200, "{b}");
}

/// Lire une image peut durer : le namespace peut partir pendant ce temps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_is_refused_if_its_namespace_left_meanwhile() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    apply(&c, "n.toml", &namespace_toml("plateforme", "a")).await;
    let gate = env.images.gate.clone().lock_owned().await;
    let toml = service_toml("a", "web");
    let late = async { apply(&c, "web.toml", &toml).await };
    let gone = async {
        while env.images.submitted.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let r = c.request("DELETE", "/v1/objects/namespace/plateforme/a", None, &[]);
        assert_eq!(r.await.unwrap().0, 200);
        drop(gate);
    };
    let ((s, b), ()) = tokio::join!(late, gone);
    assert_eq!(s, 409, "{b}");
    assert_eq!(get(&c, "/v1/objects/service/a/web").await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_over_1_mib_refused() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    for path in ["/v1/apply", "/v1/unlock"] {
        let (s, _) = c
            .request("POST", path, Some(vec![b'#'; (1 << 20) + 1]), &[])
            .await
            .unwrap();
        assert_eq!(s, 413, "{path}");
    }
}

/// Un droit retiré l'est à la requête suivante, même sur une connexion ouverte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_is_resolved_at_each_request() {
    use std::io::{Read, Write};
    let env = start(admin(), false).await;
    let who = Arc::new(std::sync::Mutex::new(admin()));
    let socket = env.dir.path().join("dyn.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let w = who.clone();
    let ctx = ApiContext {
        resolve: Arc::new(move |_, _| w.lock().unwrap().clone()),
        ..env.context(admin(), false)
    };
    tokio::spawn(serve(listener, ctx));
    tokio::task::spawn_blocking(move || {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        let mut ask = || {
            write!(s, "GET /v1/audit/verify HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
            let mut b = [0u8; 4096];
            let n = s.read(&mut b).unwrap();
            String::from_utf8_lossy(&b[..n]).into_owned()
        };
        assert!(ask().starts_with("HTTP/1.1 200"));
        *who.lock().unwrap() = Identity::default();
        assert!(ask().starts_with("HTTP/1.1 403"));
    })
    .await
    .unwrap();
}

/// Un compte sans droit ne remplit pas le journal : au-delà d'un plafond, ses
/// refus sont comptés, et le compte est inscrit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flood_of_refusals_is_counted_not_logged() {
    let env = start(member("a/x"), false).await;
    let c = ApiClient::new(&env.socket);
    for _ in 0..100 {
        let r = get(&c, "/v1/debug/b/y/web/env").await;
        assert_eq!(r.0, 403);
    }
    let read = || -> Vec<Value> {
        std::fs::read_to_string(&env.audit)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };
    let one_by_one = |l: &[Value]| l.iter().filter(|e| e["action"] == "debug-env").count();
    assert_eq!(one_by_one(&read()), 20);
    let start = std::time::Instant::now();
    loop {
        let log = read();
        if let Some(e) = log.iter().find(|e| e["action"] == "refus-omis") {
            assert_eq!(e["details"]["omis"], 80, "{e}");
            assert_eq!(
                (&e["actor"], &e["outcome"]),
                (&"uid:1000".into(), &"refus".into())
            );
            break;
        }
        assert!(start.elapsed().as_secs() < 10, "{log:?}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Fenêtre passée : les refus s'inscrivent de nouveau, sous le plafond.
    for n in [15, 30] {
        for _ in 0..15 {
            get(&c, "/v1/debug/b/y/web/env").await;
        }
        assert_eq!(one_by_one(&read()), 20 + n);
        tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
    }
}

/// Un compte ne prend qu'une part des connexions, et une connexion muette
/// n'est pas gardée.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_connections_are_capped_then_dropped() {
    use tokio::io::AsyncReadExt;
    let env = start(admin(), false).await;
    let mut idle = Vec::new();
    for _ in 0..32 {
        idle.push(tokio::net::UnixStream::connect(&env.socket).await.unwrap());
    }
    let c = ApiClient::new(&env.socket);
    let (st, v) = get(&c, "/v1/status").await;
    assert_eq!((st, v["code"].as_str()), (503, Some("R1025")), "{v}");
    let mut b = [0u8; 256];
    let limit = std::time::Duration::from_secs(20);
    for mut s in idle {
        let r = tokio::time::timeout(limit, s.read(&mut b)).await;
        assert!(r.is_ok(), "connexion muette gardée");
    }
    assert_eq!(get(&c, "/v1/status").await.0, 200);
}

fn secret_toml(name: &str, rest: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{name}\"\nnamespace = \"a/x\"\n{rest}\n"
    )
}

/// Une base déjà créée garde son mot de passe : le changer coupe son accès.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reapplying_a_generated_secret_keeps_its_value() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let stored = || {
        let key = "secret/a/x/pw";
        let state = env.state.read();
        let all = state.list(ruche_config::Kind::Secret, None);
        let v = all.into_iter().find(|v| v.value.key().to_string() == key);
        let v = v.expect("secret absent");
        let ruche_config::Object::Secret(s) = &v.value else {
            unreachable!()
        };
        (v.revision, s.clone())
    };
    let put = async |rest: &str| {
        let (s, b) = apply(&c, "s.toml", &secret_toml("pw", rest)).await;
        assert_eq!(s, 200, "{b}");
        b
    };
    put("generer = 32").await;
    let first = stored();
    let again = put("generer = 32").await;
    assert_eq!(stored(), first, "rien n'a changé, pas même la révision");
    assert_eq!(again["revision"], first.0);
    assert_eq!(again["avertissements"], serde_json::json!([]));

    // Autre longueur : la valeur reste, et le prochain renouvellement la suit.
    let b = put("generer = 16").await;
    assert_eq!(b["avertissements"][0]["code"], "W0241", "{b}");
    let resized = stored().1;
    assert_eq!(resized.source, first.1.source);
    assert_eq!(resized.modified, first.1.modified);
    assert_eq!(resized.generated, Some(16));

    // Une valeur donnée à la main n'est pas écrasée non plus.
    let set = Some(serde_json::json!({ "valeur": "main" }).to_string());
    let r = c.request(
        "POST",
        "/v1/secrets/a/x/pw/valeur",
        set.map(Into::into),
        &[],
    );
    assert_eq!(r.await.unwrap().0, 200);
    let by_hand = stored().1;
    assert_ne!(by_hand.source, first.1.source);
    put("generer = 16").await;
    assert_eq!(stored().1.source, by_hand.source);

    // Un secret de service ne devient pas lisible par le débogage.
    let b = put("generer = 16\nusage = \"debug\"").await;
    assert_eq!(b["avertissements"][0]["code"], "W0242", "{b}");
    assert_ne!(stored().1.source, by_hand.source);
}
