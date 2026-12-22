use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ruche_api::{ApiClient, ApiContext, FileTrail, Locked, Sealer, Trail, TrailError, serve};
use ruche_audit::{AuditEntry, AuditError, LoggedEntry, Outcome, VerifyReport};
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
    dir: tempfile::TempDir,
    socket: PathBuf,
    audit: PathBuf,
    state: Arc<StateNode>,
    trail: Arc<dyn Trail>,
}

impl Env {
    /// Second serveur sur le même état et le même journal, rouvert.
    async fn with_trail(&self, wrap: impl FnOnce(Arc<dyn Trail>) -> Arc<dyn Trail>) -> PathBuf {
        let t = FileTrail::open(&self.audit, self.state.clone())
            .await
            .unwrap();
        let socket = self.dir.path().join("api2.sock");
        listen(&socket, self.state.clone(), wrap(t), admin(), false);
        socket
    }

    async fn as_identity(&self, id: Identity) -> PathBuf {
        let socket = self.dir.path().join(format!("{}.sock", id.name));
        listen(&socket, self.state.clone(), self.trail.clone(), id, false);
        socket
    }
}

fn listen(
    socket: &std::path::Path,
    state: Arc<StateNode>,
    audit: Arc<dyn Trail>,
    identity: Identity,
    locked: bool,
) {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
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
}

async fn start(identity: Identity, locked: bool) -> Env {
    start_with(identity, locked, |t| t).await
}

async fn start_with(
    identity: Identity,
    locked: bool,
    wrap: impl FnOnce(Arc<dyn Trail>) -> Arc<dyn Trail>,
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(
        StateNode::open(&dir.path().join("state"), 1, Options::default())
            .await
            .unwrap(),
    );
    let audit = dir.path().join("audit.log");
    let trail = wrap(FileTrail::open(&audit, state.clone()).await.unwrap());
    let socket = dir.path().join("api.sock");
    listen(&socket, state.clone(), trail.clone(), identity, locked);
    Env {
        dir,
        socket,
        audit,
        state,
        trail,
    }
}

fn admin() -> Identity {
    Identity {
        name: "uid:0".into(),
        roles: vec![RoleBinding {
            role: Role::PlatformAdmin,
            scope: "plateforme".parse().unwrap(),
        }],
        ..Identity::default()
    }
}

fn member(scope: &str) -> Identity {
    Identity {
        name: "uid:1000".into(),
        roles: vec![RoleBinding {
            role: Role::Member,
            scope: scope.parse().unwrap(),
        }],
        ..Identity::default()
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

async fn get(c: &ApiClient, path: &str) -> (u16, Value) {
    let (s, b) = c.request("GET", path, None, &[]).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap())
}

/// Audit dont l'écriture échoue toujours (disque plein).
struct Broken(Arc<dyn Trail>);

impl Trail for Broken {
    fn record(&self, _: AuditEntry) -> futures::future::BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async { Err(TrailError::Write("disque plein".into())) })
    }
    fn commit(&self, e: AuditEntry) -> futures::future::BoxFuture<'_, Result<u64, TrailError>> {
        self.record(e)
    }
    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError> {
        self.0.visit(f)
    }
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
    let t = FileTrail::open(std::path::Path::new("/dev/full"), env.state.clone())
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
    let t = FileTrail::open(&env.audit, env.state.clone())
        .await
        .unwrap();
    t.record(commit_entry(1)).await.unwrap();
    t.record(commit_entry(2)).await.unwrap();
    assert_eq!(env.state.read().audit_head(), None);
    t.checkpoint().await;
    assert_eq!(env.state.read().audit_head().unwrap().0, 2);
}

fn droit(ns: &str, rights: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"droit\"\nname = \"alice-x\"\nnamespace = \"{ns}\"\npersonne = \"alice\"\ndroits = [{rights}]\n"
    )
}

const ALICE: &str = "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n";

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
        state: env.state.clone(),
        audit: env.trail.clone(),
        sealer: Arc::new(FakeSealer { locked: false }),
        resolve: Arc::new(move |_, _| w.lock().unwrap().clone()),
        validate: Arc::new(|_, _| vec![]),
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
