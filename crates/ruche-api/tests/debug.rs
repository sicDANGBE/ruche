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
        uid: Some(1001),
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

const SESSION: &str = "/v1/debug/a/x/web/session";

/// Audit que le test peut retenir ou mettre en panne à partir d'une action.
struct Held {
    inner: std::sync::Arc<dyn ruche_api::Trail>,
    /// 0 : normal ; 1 : attend ; 2 : échoue ; 3 : copie impossible.
    state: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ruche_api::Trail for Held {
    fn record(
        &self,
        e: ruche_audit::AuditEntry,
    ) -> futures::future::BoxFuture<'_, Result<u64, ruche_api::TrailError>> {
        self.inner.record(e)
    }
    fn commit(
        &self,
        e: ruche_audit::AuditEntry,
    ) -> futures::future::BoxFuture<'_, Result<u64, ruche_api::TrailError>> {
        Box::pin(async move {
            while e.action.starts_with("trace-") && self.state.load(SeqCst) == 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if self.state.load(SeqCst) == 2 {
                return Err(ruche_api::TrailError::Write("disque plein".into()));
            }
            let traced = e.action.starts_with("trace-");
            let seq = self.inner.commit(e).await?;
            if traced && self.state.load(SeqCst) == 3 {
                return Err(ruche_api::TrailError::Copy("pas de réponse".into()));
            }
            Ok(seq)
        })
    }
    fn visit(
        &self,
        f: &mut dyn FnMut(ruche_audit::LoggedEntry),
    ) -> Result<ruche_audit::VerifyReport, ruche_audit::AuditError> {
        self.inner.visit(f)
    }
}

struct Traced {
    s: Setup,
    held: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Traced {
    async fn new() -> Self {
        let mut s = setup().await;
        let root = ApiClient::new(&s.env.socket);
        for (f, b) in [
            ("p.toml", format!("api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\n[debug]\noutils = \"ghcr.io/moi/outils@sha256:{PIN}\"\noutils_trace = \"ghcr.io/moi/traceurs@sha256:{PIN}\"\n")),
            ("j.toml", "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"a/x\"\ngenerer = 32\n".into()),
            ("w.toml", service_toml("a/x", "web").replace("[image]", "trace = \"autorise\"\n[image]") + "[env]\nTOKEN = { secret = \"jeton\" }\n"),
        ] {
            let (st, v) = apply(&root, f, &b).await;
            assert_eq!(st, 200, "{v}");
        }
        let held = std::sync::Arc::<std::sync::atomic::AtomicU64>::default();
        let trail = std::sync::Arc::new(Held {
            inner: s.env.trail.clone(),
            state: held.clone(),
        });
        s.alice = ApiClient::new(&s.env.listen("trace", trail, tracer(), false));
        Traced { s, held }
    }

    async fn key(&self) -> String {
        let (st, v) = self.s.ask().await;
        assert_eq!(st, 200, "{v}");
        v["cle"].as_str().unwrap().to_owned()
    }

    async fn open(&self, key: &str) -> Result<ruche_api::SessionStream, (u16, Value)> {
        let body = json!({ "tracer": true, "cle": key });
        self.s.alice.session(SESSION, &body).await.unwrap()
    }

    fn log(&self, action: &str) -> Vec<Value> {
        let l = self.s.log().into_iter();
        l.filter(|e| e["action"] == action).collect()
    }
}

/// Prochaine trame, ou `None` si rien n'arrive en 300 ms.
async fn next(
    io: &mut ruche_api::SessionStream,
    d: &mut ruche_debug::trame::Decodeur,
) -> Option<ruche_debug::trame::Trame> {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 1024];
    loop {
        if let Some(t) = d.suivante().unwrap() {
            // Où va la trace : testé à part.
            if matches!(&t, ruche_debug::trame::Trame::Avis(a) if a.starts_with("trace ")) {
                continue;
            }
            return Some(t);
        }
        let read = tokio::time::timeout(Duration::from_millis(300), io.read(&mut buf));
        match read.await {
            Ok(Ok(n)) if n > 0 => d.push(&buf[..n]),
            _ => return None,
        }
    }
}

async fn send(io: &mut ruche_api::SessionStream, t: ruche_debug::trame::Trame) {
    use tokio::io::AsyncWriteExt;
    io.write_all(&ruche_debug::trame::encode(&t)).await.unwrap();
    io.flush().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn line_committed_before_forwarded() {
    use ruche_debug::trame::{Decodeur, Trame};
    let t = Traced::new().await;
    let mut io = t.open(&t.key().await).await.unwrap();
    let mut d = Decodeur::default();
    t.held.store(1, SeqCst);
    send(&mut io, Trame::Ligne("strace -p 2".into())).await;
    assert_eq!(next(&mut io, &mut d).await, None, "transmise avant l'audit");
    t.held.store(0, SeqCst);
    // La session de test répète ce qu'elle reçoit.
    let got = next(&mut io, &mut d).await;
    assert_eq!(got, Some(Trame::Donnees(b"strace -p 2\n".to_vec())));
    let l = &t.log("trace-ligne")[0]["details"];
    assert_eq!(l["ligne"], "strace -p 2");
    assert_eq!(
        l["session"],
        t.log("trace-ouverture")[0]["details"]["session"]
    );
    // Seulement ce qui est tapé, jamais ce qui s'affiche.
    assert_eq!(t.log("trace-ligne").len(), 1);

    // Un programme n'a son accord qu'une fois inscrit.
    let temoin = t.s.env.debugger.1.lock().unwrap()[0].trace.clone().unwrap();
    let p = ruche_debug::programme::Programme {
        path: "/usr/bin/strace".into(),
        args: vec!["strace".into(), "-p".into(), "2".into()],
        truncated: true,
    };
    assert!(temoin.voit(p.clone()).await);
    let l = &t.log("trace-programme")[0]["details"];
    assert_eq!(l["programme"], "/usr/bin/strace");
    assert_eq!(l["arguments"], json!(["strace", "-p", "2"]));
    assert_eq!(l["coupe"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_failure_closes_session() {
    use ruche_debug::trame::{Decodeur, Trame};
    let t = Traced::new().await;
    for by_line in [true, false] {
        t.held.store(0, SeqCst);
        let mut io = t.open(&t.key().await).await.unwrap();
        let mut d = Decodeur::default();
        t.held.store(2, SeqCst);
        if by_line {
            send(&mut io, Trame::Ligne("ls".into())).await;
        } else {
            let temoin = t.s.env.debugger.1.lock().unwrap()[1].trace.clone().unwrap();
            assert!(!temoin.voit(Default::default()).await, "refusé");
        }
        let end = next(&mut io, &mut d).await;
        assert!(
            matches!(&end, Some(Trame::Cloture { raison, .. }) if raison.contains("audit")),
            "{end:?}"
        );
        t.s.env.wait_sessions(0).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_keys_and_control_characters_close_tracing() {
    use ruche_debug::trame::{Decodeur, Trame};
    let t = Traced::new().await;
    for bad in [
        Trame::Donnees(b"ls\n".to_vec()),
        Trame::Ligne("ls\nrm".into()),
        Trame::Ligne("/bi\t".into()),
        Trame::Ligne("a".repeat(4001)),
    ] {
        let mut io = t.open(&t.key().await).await.unwrap();
        send(&mut io, bad).await;
        let end = next(&mut io, &mut Decodeur::default()).await;
        assert!(matches!(end, Some(Trame::Cloture { .. })), "{end:?}");
        t.s.env.wait_sessions(0).await;
    }
    assert!(t.log("trace-ligne").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_entry_complete() {
    let t = Traced::new().await;
    let key = t.key().await;
    let _io = t.open(&key).await.unwrap();
    let e = &t.log("trace-ouverture")[0];
    assert_eq!(e["actor"], "alice");
    let d = &e["details"];
    assert_eq!(d["personne"], "alice");
    assert_eq!(d["uid"], 1001);
    assert_eq!(d["mfa"], "totp");
    assert_eq!(d["droit"], json!({ "par": "bob", "le": 1_700_000_000 }));
    assert_eq!(d["instance"], "web-1");
    assert!(d["image"].as_str().unwrap().ends_with(PIN));
    assert!(d["outils"][0].as_str().unwrap().contains("traceurs"));
    assert_eq!(d["cle"], t.log("debug-cle")[0]["details"]["cle"]);
    assert!(d["exposes"]["jeton"].as_u64().unwrap() > 0);
    assert!(!e.to_string().contains(&key));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_session_same_instance_refused() {
    let t = Traced::new().await;
    let io = t.open(&t.key().await).await.unwrap();
    let second = t.key().await;
    let (st, v) = t.open(&second).await.unwrap_err();
    assert_eq!((st, v["code"].as_str()), (409, Some("R1022")), "{v}");
    drop(io);
    // Le refus n'a pas consommé la clé.
    t.s.env.wait_sessions(0).await;
    assert!(t.open(&second).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_tracing_without_a_fresh_key() {
    let t = Traced::new().await;
    for key in ["", "RUCHET1.faux.faux"] {
        let (st, v) = t.open(key).await.unwrap_err();
        assert_eq!((st, v["code"].as_str()), (403, Some("R1023")), "{v}");
    }
    let key = t.key().await;
    drop(t.open(&key).await.unwrap());
    t.s.env.wait_sessions(0).await;
    let (_, v) = t.open(&key).await.unwrap_err();
    assert_eq!(v["code"], "R1023", "usage unique : {v}");
    assert_eq!(t.log("trace-ouverture").len(), 4, "refus inscrits");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_closes_after_15_minutes() {
    let t = Traced::new().await;
    let key = t.key().await;
    t.s.env.clock.fetch_add(14 * 60, SeqCst);
    let io = t.open(&key).await.unwrap();
    let left = t.s.env.debugger.1.lock().unwrap()[0].ttl;
    assert_eq!(left.as_secs(), 60, "la session finit avec la clé");
    // Une échéance, pas une durée : le temps de préparation compte.
    let spec = t.s.env.debugger.1.lock().unwrap()[0].clone();
    let at = |s: u64| spec.left(std::time::Instant::now() + Duration::from_secs(s));
    assert!(at(20).unwrap() <= Duration::from_secs(40));
    assert_eq!(at(61), None, "clé expirée pendant la préparation");
    let old = t.key().await;
    t.s.env.clock.fetch_add(15 * 60, SeqCst);
    drop(io);
    t.s.env.wait_sessions(0).await;
    let (_, v) = t.open(&old).await.unwrap_err();
    assert_eq!(v["code"], "R1023", "{v}");
    assert!(v["erreur"].as_str().unwrap().contains("expirée"), "{v}");
}

/// Raison de la clôture d'une session, si elle arrive.
async fn closed(io: &mut ruche_api::SessionStream) -> Option<String> {
    use ruche_debug::trame::{Decodeur, Trame};
    match next(io, &mut Decodeur::default()).await {
        Some(Trame::Cloture { raison, .. }) => Some(raison),
        _ => None,
    }
}

const REVOKE: &str = "/v1/debug/a/x/web/revocation";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoke_closes_live_session_and_pending_keys() {
    let t = Traced::new().await;
    // Les clés d'un même serveur : l'admin et alice partagent le registre.
    let mut both = tracer();
    both.name = "bob".into();
    both.roles = admin().roles;
    let ctx = t.s.env.context(both, false);
    let sock = t.s.env.dir.path().join("bob.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(ruche_api::serve(l, ctx));
    let bob = ApiClient::new(&sock);
    let key = async || {
        let body = json!({ "code": t.s.code() });
        let (st, v) = call(&bob, "POST", CLE, body).await;
        assert_eq!(st, 200, "{v}");
        json!({ "tracer": true, "cle": v["cle"] })
    };
    let (first, pending) = (key().await, key().await);
    let mut traced = bob.session(SESSION, &first).await.unwrap().unwrap();
    let mut plain = bob.session(SESSION, &json!({})).await.unwrap().unwrap();

    let (_, v) = call(&bob, "GET", "/v1/debug/sessions", Value::Null).await;
    let list = v["sessions"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{v}");
    let l = list.iter().find(|l| l["genre"] == "trace").unwrap();
    assert_eq!(l["personne"], "bob");
    assert_eq!(l["service"], "a/x/web");
    assert_eq!(l["instance"], "web-1");
    // Alice n'administre rien : elle ne voit que ses propres sessions.
    let (_, v) = call(&t.s.alice, "GET", "/v1/debug/sessions", Value::Null).await;
    assert_eq!(v["sessions"], json!([]));
    let (st, v) = call(&t.s.alice, "POST", REVOKE, Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (403, Some("R1024")), "{v}");
    assert_eq!(closed(&mut plain).await, None, "toujours ouverte");

    let (st, v) = call(&bob, "POST", REVOKE, Value::Null).await;
    assert_eq!((st, &v), (200, &json!({ "sessions": 2, "cles": 1 })));
    for io in [&mut traced, &mut plain] {
        let why = closed(io).await.expect("session fermée");
        assert!(why.contains("révoquée par bob"), "{why}");
    }
    // La place se libère une fois la fin inscrite.
    t.s.env.wait_sessions(0).await;
    let (_, v) = bob.session(SESSION, &pending).await.unwrap().unwrap_err();
    assert_eq!(v["code"], "R1023", "{v}");
    let e = t.log("debug-revocation").pop().unwrap();
    assert_eq!(
        (&e["actor"], &e["details"]["cles"]),
        (&json!("bob"), &json!(1))
    );
}

/// Couper passe avant la trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoke_works_when_audit_fails() {
    let t = Traced::new().await;
    let mut io = t.open(&t.key().await).await.unwrap();
    let broken = std::sync::Arc::new(Broken(t.s.env.trail.clone()));
    let root = ApiClient::new(&t.s.env.listen("casse", broken, admin(), false));
    let (st, v) = call(&root, "POST", REVOKE, Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (503, Some("R1201")), "{v}");
    assert!(closed(&mut io).await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_checked_again_at_opening() {
    let t = Traced::new().await;
    let key = t.key().await;
    // L'accord de l'instance a disparu entre la clé et l'ouverture.
    t.s.env.debugger.0.lock().unwrap()[0].trace = false;
    assert_eq!(t.open(&key).await.unwrap_err().1["code"], "R1021");

    // Une clé ne sert qu'à la personne qui l'a demandée.
    t.s.env.debugger.0.lock().unwrap()[0].trace = true;
    let who = std::sync::Arc::new(std::sync::Mutex::new(tracer()));
    let mut ctx = t.s.env.context(tracer(), false);
    let w = who.clone();
    ctx.resolve = std::sync::Arc::new(move |_, _| w.lock().unwrap().clone());
    let sock = t.s.env.dir.path().join("deux.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(ruche_api::serve(l, ctx));
    let c = ApiClient::new(&sock);
    let v = call(&c, "POST", CLE, json!({ "code": t.s.code() })).await.1;
    {
        let mut w = who.lock().unwrap();
        w.name = "carol".into();
        w.person = Some("carol".parse().unwrap());
    }
    let body = json!({ "tracer": true, "cle": v["cle"] });
    let (_, v) = c.session(SESSION, &body).await.unwrap().unwrap_err();
    assert_eq!(v["code"], "R1023", "{v}");
    assert!(v["erreur"].as_str().unwrap().contains("autre"), "{v}");
}

/// Une session d'alice, dont le droit et la fiche sont ceux de l'état.
async fn live_right() -> (Traced, ruche_api::SessionStream) {
    let mut t = Traced::new().await;
    let root = ApiClient::new(&t.s.env.socket);
    let (st, v) = apply(&root, "d.toml", &droit("a/x", "\"debug-tracer\"")).await;
    assert_eq!(st, 200, "{v}");
    t.s.alice = t.s.env.listen_live("vif", t.s.env.trail.clone(), tracer());
    let mut io = t.open(&t.key().await).await.unwrap();
    // Un changement sans rapport ne ferme rien.
    apply(&root, "autre.toml", &service_toml("a/x", "autre")).await;
    assert_eq!(closed(&mut io).await, None);
    (t, io)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_right_closes_session() {
    let (t, mut io) = live_right().await;
    let root = ApiClient::new(&t.s.env.socket);
    let (st, _) = call(
        &root,
        "DELETE",
        "/v1/objects/droit/a/x/alice-x",
        Value::Null,
    )
    .await;
    assert_eq!(st, 200);
    let why = closed(&mut io).await.expect("session fermée");
    assert!(why.contains("droit"), "{why}");
    t.s.env.wait_sessions(0).await;
    assert_eq!(t.log("trace-fin").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_person_closes_session() {
    let (t, mut io) = live_right().await;
    let root = ApiClient::new(&t.s.env.socket);
    let path = "/v1/objects/personne/plateforme/alice";
    assert_eq!(call(&root, "DELETE", path, Value::Null).await.0, 200);
    assert!(closed(&mut io).await.is_some());
}

/// L'uid passe à quelqu'un d'autre, qui a le même droit : la session n'est
/// pas la sienne.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reassigned_uid_closes_session() {
    let mut t = Traced::new().await;
    let who = std::sync::Arc::new(std::sync::Mutex::new(tracer()));
    let mut ctx = t.s.env.context(tracer(), false);
    let w = who.clone();
    ctx.resolve = std::sync::Arc::new(move |_, _| w.lock().unwrap().clone());
    let sock = t.s.env.dir.path().join("uid.sock");
    let l = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(ruche_api::serve(l, ctx));
    t.s.alice = ApiClient::new(&sock);
    let mut io = t.open(&t.key().await).await.unwrap();
    who.lock().unwrap().person = Some("carol".parse().unwrap());
    let root = ApiClient::new(&t.s.env.socket);
    let moved = ALICE.replace("1001", "1002");
    assert_eq!(apply(&root, "a.toml", &moved).await.0, 200);
    assert!(closed(&mut io).await.is_some());
}

/// Secrets signalés par `/v1/status`.
async fn exposed(c: &ApiClient) -> Value {
    call(c, "GET", "/v1/status", Value::Null).await.1["exposes"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_lists_exposed_secrets() {
    let t = Traced::new().await;
    let root = ApiClient::new(&t.s.env.socket);
    // Une session ordinaire ou une copie n'expose rien.
    drop(t.s.alice.session(SESSION, &json!({})).await.unwrap());
    assert_eq!(exposed(&root).await, json!([]));
    drop(t.open(&t.key().await).await.unwrap());
    let one = json!([{
        "namespace": "a/x", "nom": "jeton", "genere": true, "services": ["web"],
    }]);
    assert_eq!(exposed(&root).await, one);
    // Qui ne peut pas lire ce secret n'apprend pas qu'il existe.
    let other = ApiClient::new(&t.s.env.as_identity(member("b")).await);
    assert_eq!(exposed(&other).await, json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_secret_revision_clears_exposure() {
    let t = Traced::new().await;
    let root = ApiClient::new(&t.s.env.socket);
    drop(t.open(&t.key().await).await.unwrap());
    let path = "/v1/objects/secret/a/x/jeton";
    let before = call(&root, "GET", path, Value::Null).await.1;
    let (st, v) = call(&root, "POST", "/v1/secrets/a/x/jeton/rotation", Value::Null).await;
    assert_eq!(st, 200, "{v}");
    let after = call(&root, "GET", path, Value::Null).await.1;
    assert!(after["revision"].as_u64() > before["revision"].as_u64());
    assert_eq!(after["objet"]["Secret"]["generated"], 32);
    assert_eq!(exposed(&root).await, json!([]));
    assert_eq!(t.log("secret-rotation").len(), 1);
}

/// Réappliquer garde la valeur, donc le secret vu pendant un traçage reste à
/// changer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reapplying_a_secret_keeps_its_exposure() {
    let t = Traced::new().await;
    let root = ApiClient::new(&t.s.env.socket);
    drop(t.open(&t.key().await).await.unwrap());
    for n in [32, 16] {
        let src = format!(
            "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"a/x\"\ngenerer = {n}\n"
        );
        assert_eq!(apply(&root, "j.toml", &src).await.0, 200);
        assert_eq!(exposed(&root).await[0]["nom"], "jeton", "generer = {n}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotate_refuses_non_generated_secret() {
    let t = Traced::new().await;
    let root = ApiClient::new(&t.s.env.socket);
    let rotate = "/v1/secrets/a/x/cle-api/rotation";
    let set = "/v1/secrets/a/x/cle-api/valeur";
    assert_eq!(call(&root, "POST", rotate, Value::Null).await.0, 404);
    // `set` crée le secret, puis le remplace en gardant sa destination.
    let (st, v) = call(&root, "POST", set, json!({ "valeur": "un" })).await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = call(&root, "POST", rotate, Value::Null).await;
    assert_eq!((st, v["code"].as_str()), (409, Some("R1030")), "{v}");
    assert!(
        v["aide"]
            .as_str()
            .unwrap()
            .contains("ruche secret set cle-api")
    );
    let debug = "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton-debug\"\nnamespace = \"a/x\"\nusage = \"debug\"\nremplace = \"jeton\"\nvaleur = \"deux\"\n";
    assert_eq!(apply(&root, "d.toml", debug).await.0, 200);
    let set = "/v1/secrets/a/x/jeton-debug/valeur";
    assert_eq!(
        call(&root, "POST", set, json!({ "valeur": "trois" }))
            .await
            .0,
        200
    );
    let path = "/v1/objects/secret/a/x/jeton-debug";
    let v = call(&root, "GET", path, Value::Null).await.1;
    let s = &v["objet"]["Secret"];
    assert_eq!(
        (&s["usage"], &s["replaces"]),
        (&json!("Debug"), &json!("jeton")),
        "{v}"
    );
    // Ni valeur vide, ni personne sans droit d'écriture.
    assert_eq!(
        call(&root, "POST", set, json!({ "valeur": "" })).await.0,
        400
    );
    let (st, _) = call(&t.s.alice, "POST", set, json!({ "valeur": "x" })).await;
    assert_eq!(st, 403);
    assert!(
        !std::fs::read_to_string(&t.s.env.audit)
            .unwrap()
            .contains("trois")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracing_works_without_destination_and_says_so() {
    use ruche_debug::trame::{Decodeur, Trame};
    use tokio::io::AsyncReadExt;
    let t = Traced::new().await;
    let mut io = t.open(&t.key().await).await.unwrap();
    let (mut d, mut buf) = (Decodeur::default(), [0u8; 512]);
    let n = io.read(&mut buf).await.unwrap();
    d.push(&buf[..n]);
    let first = d.suivante().unwrap();
    assert!(
        matches!(&first, Some(Trame::Avis(a)) if a.contains("effaçable localement")),
        "{first:?}"
    );
    let root = ApiClient::new(&t.s.env.socket);
    let v = call(&root, "GET", "/v1/status", Value::Null).await.1;
    assert_eq!(v["traces_effacables"], json!(["a/x/web"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreachable_destination_refuses_session() {
    let t = Traced::new().await;
    let key = t.key().await;
    t.held.store(3, SeqCst);
    let (st, v) = t.open(&key).await.unwrap_err();
    assert_eq!((st, v["code"].as_str()), (503, Some("R1210")), "{v}");
    assert!(t.s.env.debugger.1.lock().unwrap().is_empty(), "rien ouvert");
    // Le journal local ne laisse pas croire à une session ouverte.
    let end = &t.log("trace-fin")[0];
    assert_eq!(
        (&end["outcome"], &end["details"]["raison"]),
        (&json!("refus"), &json!("R1210"))
    );
}
