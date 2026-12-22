use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ruche_api::{ApiClient, ApiContext, Locked, Sealer, serve};
use ruche_audit::AuditLog;
use ruche_authz::{Identity, Role, RoleBinding};
use ruche_config::{ObjectKey, SecretSource};
use ruche_state::{Options, StateNode};
use serde_json::Value;

const PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn service_toml(ns: &str, name: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{ns}\"\n[image]\nref = \"docker.io/x/y@sha256:{PIN}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n"
    )
}

struct FakeSealer {
    locked: bool,
}

impl Sealer for FakeSealer {
    fn seal(&self, _key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked> {
        if self.locked {
            return Err(Locked);
        }
        Ok(SecretSource::Sealed {
            nonce: vec![0; 24],
            ciphertext: plaintext.iter().map(|b| b ^ 0xAA).collect(),
        })
    }
    fn is_locked(&self) -> bool {
        self.locked
    }
}

struct Env {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    audit: PathBuf,
}

async fn start(identity: Identity, locked: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(
        StateNode::open(&dir.path().join("state"), 1, Options::default())
            .await
            .unwrap(),
    );
    let audit_path = dir.path().join("audit.log");
    let audit = Arc::new(Mutex::new(AuditLog::open(&audit_path).unwrap()));
    let socket = dir.path().join("api.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let ctx = ApiContext {
        state,
        audit,
        sealer: Arc::new(FakeSealer { locked }),
        resolve: Arc::new(move |_uid, _gid| identity.clone()),
        // Refuse tout service nommé « refuse », en lisant l'état.
        validate: Arc::new(|store, o| match o {
            ruche_config::Object::Service(s) if s.name.as_str() == "refuse" => {
                let n = store.list(ruche_config::Kind::Service, None).len();
                let mut d =
                    ruche_config::Diagnostic::error("R0701", format!("refusé ({n} services)"));
                d.help = Some("aide de test".into());
                vec![d]
            }
            _ => vec![],
        }),
    };
    tokio::spawn(serve(listener, ctx));
    Env {
        _dir: dir,
        socket,
        audit: audit_path,
    }
}

fn admin() -> Identity {
    Identity {
        name: "uid:0".into(),
        roles: vec![RoleBinding {
            role: Role::PlatformAdmin,
            scope: "plateforme".parse().unwrap(),
        }],
    }
}

fn member(scope: &str) -> Identity {
    Identity {
        name: "uid:1000".into(),
        roles: vec![RoleBinding {
            role: Role::Member,
            scope: scope.parse().unwrap(),
        }],
    }
}

async fn apply(c: &ApiClient, file: &str, body: &str) -> (u16, Value) {
    let (status, bytes) = c
        .request(
            "POST",
            "/v1/apply",
            Some(body.as_bytes().to_vec()),
            &[("x-ruche-file", file)],
        )
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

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
