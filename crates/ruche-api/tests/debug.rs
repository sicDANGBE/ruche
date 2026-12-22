//! Clés de traçage à travers l'API.
mod common;

use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, UNIX_EPOCH};

use common::*;
use ruche_api::{ApiClient, Running};
use ruche_authz::{Grant, Identity, Right};
use serde_json::{Value, json};

const CLE: &str = "/v1/debug/a/x/web/cle";

fn tracer() -> Identity {
    Identity {
        grants: vec![Grant {
            right: Right::DebugTracer,
            scope: "a".parse().unwrap(),
            by: "bob".into(),
            at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }],
        ..alice()
    }
}

struct Setup {
    env: Env,
    alice: ApiClient,
    secret: String,
}

impl Setup {
    /// Prochain code valable : avance l'horloge d'un pas.
    fn code(&self) -> String {
        let t = self.env.clock.fetch_add(30, SeqCst) + 30;
        code_of(&self.secret, t)
    }

    async fn ask(&self) -> (u16, Value) {
        let code = self.code();
        call(&self.alice, "POST", CLE, json!({ "code": code })).await
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.env.audit)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// Service `a/x/web` autorisé au traçage, une instance en marche, alice enrôlée.
async fn setup() -> Setup {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    apply(&root, "a.toml", ALICE).await;
    let web = service_toml("a/x", "web").replace("[image]", "trace = \"autorise\"\n[image]");
    assert_eq!(apply(&root, "web.toml", &web).await.0, 200);
    *env.debugger.0.lock().unwrap() = vec![Running {
        id: "web-1".into(),
        trace: true,
    }];
    let alice = ApiClient::new(&env.as_identity(tracer()).await);
    let secret = enrol(&root, &alice).await;
    Setup { env, alice, secret }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_is_issued_after_mfa_and_commit() {
    let s = setup().await;
    let (st, v) = s.ask().await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["instance"], "web-1");
    let now = s.env.clock.load(SeqCst);
    assert_eq!(v["expire"], now + 900);
    let key = v["cle"].as_str().unwrap();
    let log = s.log();
    let e = log.last().unwrap();
    assert_eq!(e["action"], "debug-cle");
    assert_eq!(e["target"], "service/a/x/web");
    let d = &e["details"];
    assert_eq!(d["instance"], "web-1");
    assert_eq!(d["mfa"], "totp");
    assert_eq!(d["droit"]["par"], "bob");
    assert_eq!(d["droit"]["le"], 1_700_000_000);
    assert_eq!(d["expire"], now + 900);
    let print = d["cle"].as_str().unwrap();
    assert!(!print.is_empty() && !key.contains(print), "empreinte seule");
    let head = s.env.state.read().audit_head().unwrap().0;
    assert_eq!(head, log.len() as u64, "validée dans l'état");
}

/// Un code TOTP n'ouvre qu'une clé.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_code_gives_one_key() {
    let s = setup().await;
    let code = json!({ "code": s.code() });
    assert_eq!(call(&s.alice, "POST", CLE, code.clone()).await.0, 200);
    let (st, v) = call(&s.alice, "POST", CLE, code).await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1113")), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_when_vault_locked() {
    let s = setup().await;
    let sock = s.env.listen("v", s.env.trail.clone(), tracer(), true);
    let body = json!({ "code": s.code() });
    let (st, v) = call(&ApiClient::new(&sock), "POST", CLE, body).await;
    assert_eq!((st, v["code"].as_str()), (503, Some("R1020")), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_without_trace_optin() {
    let s = setup().await;
    let root = ApiClient::new(&s.env.socket);
    apply(&root, "web.toml", &service_toml("a/x", "web")).await;
    s.env.debugger.0.lock().unwrap()[0].trace = false;
    let (st, v) = s.ask().await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1021")), "{v}");
    assert!(v["aide"].as_str().unwrap().contains("trace = \"autorise\""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optin_checked_on_running_instance_not_only_on_config() {
    let s = setup().await;
    // La configuration autorise, mais l'instance date d'avant.
    s.env.debugger.0.lock().unwrap()[0].trace = false;
    let (st, v) = s.ask().await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1021")), "{v}");
    assert!(v["erreur"].as_str().unwrap().contains("web-1"), "{v}");
    // Et l'inverse : l'accord retiré vaut tout de suite.
    s.env.debugger.0.lock().unwrap()[0].trace = true;
    let root = ApiClient::new(&s.env.socket);
    apply(&root, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(s.ask().await.1["code"], "R1021");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_needs_a_running_instance() {
    let s = setup().await;
    let body = json!({ "code": s.code(), "instance": "web-9" });
    let (st, v) = call(&s.alice, "POST", CLE, body).await;
    assert_eq!((st, v["code"].as_str()), (404, Some("R1003")), "{v}");
    s.env.debugger.0.lock().unwrap().clear();
    assert_eq!(s.ask().await.1["code"], "R1003");
    let (st, _) = call(&s.alice, "POST", "/v1/debug/a/x/autre/cle", json!({})).await;
    assert_eq!(st, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_are_audited() {
    let s = setup().await;
    // Mauvais code.
    let (st, v) = call(&s.alice, "POST", CLE, json!({ "code": "0" })).await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1113")));
    // root lui-même n'a pas le droit de tracer.
    let root = ApiClient::new(&s.env.socket);
    let (st, v) = call(&root, "POST", CLE, json!({ "code": "0" })).await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1001")), "{v}");
    // Le droit `debug` ne suffit pas.
    let mut d = tracer();
    d.name = "simple".into();
    d.grants[0].right = Right::Debug;
    let c = ApiClient::new(&s.env.as_identity(d).await);
    let body = json!({ "code": s.code() });
    assert_eq!(call(&c, "POST", CLE, body).await.1["code"], "R1001");
    let log = s.log();
    let last: Vec<_> = log[log.len() - 3..]
        .iter()
        .map(|e| {
            (
                e["actor"].as_str().unwrap(),
                e["outcome"].as_str().unwrap(),
                e["details"]["raison"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        last,
        [
            ("alice", "refus", "R1113"),
            ("uid:0", "refus", "R1001"),
            ("simple", "refus", "R1001")
        ]
    );
    let head = s.env.state.read().audit_head().unwrap().0;
    assert_eq!(head, log.len() as u64, "refus validés aussi");
}

/// Clé non inscrite à l'audit : jamais remise, et donc jamais utilisable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_when_audit_fails() {
    let s = setup().await;
    let broken = std::sync::Arc::new(Broken(s.env.trail.clone()));
    let c = ApiClient::new(&s.env.listen("b", broken, tracer(), false));
    let (st, v) = call(&c, "POST", CLE, json!({ "code": s.code() })).await;
    assert_eq!((st, v["code"].as_str()), (503, Some("R1201")), "{v}");
    assert!(v.get("cle").is_none());
}

/// Chaque namespace a son autorité ; une clé ne sert qu'une fois, et pas
/// après un redémarrage du démon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issued_key_opens_one_session_only() {
    use ruche_debug::cle::KeyError;
    let s = setup().await;
    let ctx = s.env.context(tracer(), false);
    let keys = ctx.keys.clone();
    let sock = s.env.dir.path().join("k.sock");
    tokio::spawn(ruche_api::serve(
        tokio::net::UnixListener::bind(&sock).unwrap(),
        ctx,
    ));
    let c = ApiClient::new(&sock);
    let (st, v) = call(&c, "POST", CLE, json!({ "code": s.code() })).await;
    assert_eq!(st, 200, "{v}");
    let key = v["cle"].as_str().unwrap();
    let ns = "a/x".parse().unwrap();
    let restarted = s.env.context(tracer(), false).keys;
    assert_eq!(restarted.redeem(&ns, "web-1", key), Err(KeyError::Unknown));
    let other = "a/y".parse().unwrap();
    assert_eq!(keys.redeem(&other, "web-1", key), Err(KeyError::Invalid));
    assert_eq!(
        keys.redeem(&ns, "web-1", key).unwrap().person.as_str(),
        "alice"
    );
    assert_eq!(keys.redeem(&ns, "web-1", key), Err(KeyError::Used));
}
