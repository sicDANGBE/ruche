//! Sessions de débogage à travers l'API.
mod common;

use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, UNIX_EPOCH};

use common::*;
use ruche_api::{ApiClient, Net, Running, SessionStream};
use ruche_authz::{Grant, Identity, Right};
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SESSION: &str = "/v1/debug/a/x/web/session";

fn debugger() -> Identity {
    Identity {
        grants: vec![Grant {
            right: Right::Debug,
            scope: "a/x".parse().unwrap(),
            by: "bob".into(),
            at: UNIX_EPOCH,
        }],
        ..alice()
    }
}

fn policy() -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"policy\"\nname = \"socle\"\nnamespace = \"plateforme\"\n[debug]\noutils = \"ghcr.io/moi/outils@sha256:{PIN}\"\n"
    )
}

fn secret(name: &str, usage: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{name}\"\nnamespace = \"a/x\"\ngenerer = 32\nusage = \"{usage}\"\n"
    )
}

struct Setup {
    env: Env,
    root: ApiClient,
    alice: ApiClient,
}

async fn setup() -> Setup {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    for (f, body) in [
        ("web.toml", service_toml("a/x", "web")),
        ("policy.toml", policy()),
    ] {
        let (s, v) = apply(&root, f, &body).await;
        assert_eq!(s, 200, "{v}");
    }
    *env.debugger.0.lock().unwrap() = vec![Running {
        id: "web-1".into(),
        trace: false,
    }];
    let alice = ApiClient::new(&env.as_identity(debugger()).await);
    Setup { env, root, alice }
}

impl Setup {
    async fn open(&self, body: Value) -> SessionStream {
        self.alice.session(SESSION, &body).await.unwrap().unwrap()
    }

    /// Refus attendu : code HTTP et corps.
    async fn refused(&self, body: Value) -> (u16, Value) {
        match self.alice.session(SESSION, &body).await.unwrap() {
            Ok(_) => panic!("session ouverte : {body}"),
            Err(r) => r,
        }
    }

    fn log(&self, action: &str) -> Vec<Value> {
        std::fs::read_to_string(&self.env.audit)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|e| e["action"] == action)
            .collect()
    }

    /// Attend `n` entrées d'une action.
    async fn wait_log(&self, action: &str, n: usize) -> Vec<Value> {
        for _ in 0..200 {
            let l = self.log(action);
            if l.len() >= n {
                return l;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{action} : {:?}", self.log(action));
    }
}

async fn next(s: &mut SessionStream, d: &mut Decodeur) -> Trame {
    let mut buf = [0u8; 1024];
    loop {
        if let Some(t) = d.suivante().unwrap() {
            return t;
        }
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .expect("trame attendue")
            .unwrap();
        assert!(n > 0, "flux fermé");
        d.push(&buf[..n]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_without_debug_right_is_403_and_audited() {
    let s = setup().await;
    let bob = ApiClient::new(&s.env.as_identity(member("a")).await);
    let (st, v) = bob.session(SESSION, &json!({})).await.unwrap().unwrap_err();
    assert_eq!((st, v["code"].as_str()), (403, Some("R1001")), "{v}");
    let l = s.log("debug-ouverture");
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["outcome"], "refus");
    assert_eq!(l[0]["actor"], "uid:1000");
    assert_eq!(l[0]["details"]["raison"], "R1001");
    assert!(s.env.debugger.1.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_and_close_audited() {
    let s = setup().await;
    apply(&s.root, "s.toml", &secret("db-lecture", "debug")).await;
    let mut io = s
        .open(json!({
            "ttl": "10m",
            "env": { "NIVEAU": "valeur-tapee" },
            "secrets": ["db-lecture"],
        }))
        .await;
    let mut d = Decodeur::default();
    for t in [
        Trame::Donnees(b"bonjour".to_vec()),
        Trame::Taille { cols: 80, rows: 24 },
    ] {
        io.write_all(&encode(&t)).await.unwrap();
        assert_eq!(next(&mut io, &mut d).await, t);
    }
    // L'ouverture est inscrite avant la fin.
    let l = s.log("debug-ouverture");
    assert_eq!(l.len(), 1);
    let e = &l[0];
    assert_eq!(e["actor"], "alice");
    assert_eq!(e["target"], "service/a/x/web");
    assert_eq!(e["outcome"], "ok");
    let det = &e["details"];
    assert_eq!(det["instance"], "web-1");
    assert_eq!(
        det["outils"],
        json!([format!("ghcr.io/moi/outils@sha256:{PIN}")])
    );
    assert_eq!(det["env"], json!(["NIVEAU"]));
    assert_eq!(det["secrets"], json!(["db-lecture"]));
    assert_eq!(det["ttl"], 600);
    let id = det["session"].as_str().unwrap().to_owned();

    io.write_all(&encode(&Trame::Donnees(b"exit".to_vec())))
        .await
        .unwrap();
    let end = next(&mut io, &mut d).await;
    assert_eq!(
        end,
        Trame::Cloture {
            raison: "terminée".into(),
            code: 3
        }
    );
    let c = &s.wait_log("debug-fermeture", 1).await[0]["details"];
    assert_eq!(c["session"], id.as_str());
    assert_eq!(c["raison"], "terminée");
    assert_eq!(c["code"], 3);
    assert!(c["duree"].is_u64(), "{c}");
    let raw = std::fs::read_to_string(&s.env.audit).unwrap();
    assert!(!raw.contains("valeur-tapee"));
    assert!(!raw.contains("bonjour"));

    // Ce que reçoit le nœud.
    let specs = s.env.debugger.1.lock().unwrap();
    assert_eq!(specs[0].id, id);
    assert_eq!(specs[0].env, [("NIVEAU".into(), "valeur-tapee".into())]);
    assert_eq!(specs[0].ttl, Duration::from_secs(600));
    assert!(specs[0].tools[0].anywhere, "image de la policy");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_secret_refused_only_debug_secret_accepted() {
    let s = setup().await;
    apply(&s.root, "s.toml", &secret("pg", "service")).await;
    for name in ["pg", "absent"] {
        let (st, v) = s.refused(json!({ "secrets": [name] })).await;
        assert_eq!((st, v["code"].as_str()), (403, Some("R1005")), "{v}");
    }
    assert!(s.env.debugger.1.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ttl_above_4h_refused() {
    let s = setup().await;
    for ttl in ["241m", "0s", "demain"] {
        let (st, v) = s.refused(json!({ "ttl": ttl })).await;
        assert_eq!((st, v["code"].as_str()), (400, Some("R1004")), "{v}");
    }
    drop(s.open(json!({ "ttl": "4h" })).await);
    // 30 minutes par défaut.
    drop(s.open(json!({})).await);
    let specs = s.env.debugger.1.lock().unwrap();
    assert_eq!(specs[1].ttl, Duration::from_secs(1800));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_request_refused() {
    let s = setup().await;
    for body in [
        json!({ "env": { "A=B": "x" } }),
        json!({ "env": { "A": "x\u{0}y" } }),
        json!({ "env": ["A"] }),
        json!({ "ttl": 30 }),
        json!({ "outils": ["alpine:3"] }),
        json!({ "outil": ["faute de frappe"] }),
    ] {
        let (st, v) = s.refused(body.clone()).await;
        assert_eq!((st, v["code"].as_str()), (400, Some("R1004")), "{body} {v}");
    }
    // Sans `Upgrade`, pas de session.
    let (st, v) = call(&s.alice, "POST", SESSION, json!({})).await;
    assert_eq!((st, v["code"].as_str()), (400, Some("R1004")), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_egress_requires_twin() {
    let s = setup().await;
    let code = |r: (u16, Value)| (r.0, r.1["code"].as_str().unwrap_or("").to_owned());
    let bad = |c: &str| (400, c.to_owned());
    let ask = |net: &str| json!({ "net": net, "sortie_paquets": true });
    assert_eq!(code(s.refused(ask("partage")).await), bad("R1007"));
    // Aucun dépôt dans la policy : rien à ouvrir.
    assert_eq!(code(s.refused(ask("jumeau")).await), bad("R1007"));
    let policy = policy() + "depots = [\"depot.example.net\"]\n";
    assert_eq!(apply(&s.root, "p.toml", &policy).await.0, 200);
    drop(s.open(ask("jumeau")).await);
    drop(s.open(json!({ "net": "jumeau" })).await);
    drop(s.open(json!({})).await);
    let nets: Vec<_> = s
        .env
        .debugger
        .1
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.net)
        .collect();
    let twin = |packages| Net::Jumeau { packages };
    assert_eq!(nets, [twin(true), twin(false), Net::Partage]);
    let logged: Vec<Value> = s
        .log("debug-ouverture")
        .iter()
        .filter(|e| e["outcome"] == "ok")
        .map(|e| e["details"]["net"].clone())
        .collect();
    assert_eq!(
        logged,
        ["jumeau, sortie vers les dépôts", "jumeau", "partage"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifth_session_refused() {
    let s = setup().await;
    let mut live = vec![];
    for _ in 0..4 {
        live.push(s.open(json!({})).await);
    }
    let (st, v) = s.refused(json!({})).await;
    assert_eq!((st, v["code"].as_str()), (429, Some("R1006")), "{v}");
    // Une place se libère quand un poste part.
    live.pop();
    let c = s.wait_log("debug-fermeture", 1).await;
    assert_eq!(c[0]["details"]["raison"], "poste déconnecté");
    s.env.wait_sessions(3).await;
    s.open(json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_tools_image_configured() {
    let s = setup().await;
    let (st, _) = call(
        &s.root,
        "DELETE",
        "/v1/objects/policy/plateforme/socle",
        Value::Null,
    )
    .await;
    assert_eq!(st, 200);
    let (st, v) = s.refused(json!({})).await;
    assert_eq!((st, v["code"].as_str()), (409, Some("R1002")), "{v}");
    let help = v["aide"].as_str().unwrap();
    assert!(
        help.contains("[debug]") && help.contains("outils = "),
        "{help}"
    );
    // Une image choisie passe par les registres du namespace.
    let pin = format!("ghcr.io/moi/autre@sha256:{PIN}");
    drop(s.open(json!({ "outils": [pin] })).await);
    let specs = s.env.debugger.1.lock().unwrap();
    assert_eq!(specs[0].tools[0].image.reference, pin);
    assert!(!specs[0].tools[0].anywhere);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_running_instance_suggests_copie() {
    let s = setup().await;
    let (st, v) = s.refused(json!({ "instance": "web-9" })).await;
    assert_eq!((st, v["code"].as_str()), (404, Some("R1003")), "{v}");
    assert!(v["aide"].as_str().unwrap().contains("web-1"));
    s.env.debugger.0.lock().unwrap().clear();
    let (st, v) = s.refused(json!({})).await;
    assert_eq!((st, v["code"].as_str()), (404, Some("R1003")), "{v}");
    assert!(v["aide"].as_str().unwrap().contains("--copie"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_session_without_a_trace() {
    let s = setup().await;
    let sock = s.env.listen(
        "casse",
        std::sync::Arc::new(Broken(s.env.trail.clone())),
        debugger(),
        false,
    );
    let (st, v) = ApiClient::new(&sock)
        .session(SESSION, &json!({}))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!((st, v["code"].as_str()), (503, Some("R1201")), "{v}");
    assert!(s.env.debugger.1.lock().unwrap().is_empty());
}

async fn get(c: &ApiClient, path: &str) -> (u16, Value) {
    call(c, "GET", path, Value::Null).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_shows_names_revision_and_date_not_value() {
    let s = setup().await;
    for (f, body) in [
        ("db.toml", secret("db", "service")),
        (
            "pg.toml",
            secret("pg", "service").replace("generer = 32", "valeur = \"tres-secret\""),
        ),
        (
            "web.toml",
            service_toml("a/x", "web")
                + "[env]\nNODE_ENV = \"production\"\nDB = { secret = \"db\" }\nABSENT = { secret = \"rien\" }\n[secrets]\npg = \"/run/secrets/pg\"\n",
        ),
    ] {
        let (st, v) = apply(&s.root, f, &body).await;
        assert_eq!(st, 200, "{v}");
    }
    let (st, v) = get(&s.alice, "/v1/debug/a/x/web/env").await;
    assert_eq!(st, 200, "{v}");
    let by = |n: &str| {
        let all = v["env"].as_array().unwrap().iter();
        all.clone()
            .find(|e| e["nom"] == n)
            .unwrap_or_else(|| panic!("{n} : {v}"))
            .clone()
    };
    assert_eq!(
        by("NODE_ENV"),
        json!({ "nom": "NODE_ENV", "valeur": "production" })
    );
    for (nom, sec) in [("DB", "db"), ("/run/secrets/pg", "pg")] {
        let e = by(nom);
        assert_eq!(e["secret"], sec);
        assert!(e["revision"].as_u64().unwrap() > 0, "{e}");
        assert!(e["modifie"].as_u64().unwrap() > 1_700_000_000, "{e}");
        assert!(e.get("valeur").is_none(), "{e}");
    }
    assert_eq!(by("ABSENT")["absent"], true);
    assert!(!v.to_string().contains("tres-secret"));
    let bob = ApiClient::new(&s.env.as_identity(member("a")).await);
    assert_eq!(get(&bob, "/v1/debug/a/x/web/env").await.0, 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_value_that_looks_secret_is_masked() {
    let s = setup().await;
    let web = service_toml("a/x", "web")
        + "[env]\nDB_PASSWORD = \"en-clair-1\"\nURL = \"postgres://u:en-clair-2@h/db\"\n";
    assert_eq!(apply(&s.root, "web.toml", &web).await.0, 200);
    let (_, v) = get(&s.alice, "/v1/debug/a/x/web/env").await;
    assert_eq!(
        v["env"],
        json!([{ "nom": "DB_PASSWORD", "masque": true }, { "nom": "URL", "masque": true }])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ps_lists_running_instances() {
    let s = setup().await;
    let (st, v) = get(&s.alice, "/v1/debug/a/x/web/ps").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["instances"][0]["instance"], "web-1");
    assert_eq!(v["instances"][0]["processus"][0]["name"], "node");
    let bob = ApiClient::new(&s.env.as_identity(member("a")).await);
    assert_eq!(get(&bob, "/v1/debug/a/x/web/ps").await.0, 403);
}

const SIGNAL: &str = "/v1/debug/a/x/web/signal";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_quit_allowed() {
    let s = setup().await;
    for sig in ["USR1", "KILL", "quit", ""] {
        let (st, v) = call(&s.alice, "POST", SIGNAL, json!({ "signal": sig })).await;
        assert_eq!((st, v["code"].as_str()), (400, Some("R1008")), "{sig} {v}");
    }
    assert_eq!(s.env.debugger.2.load(SeqCst), 0, "rien d'envoyé");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_is_audited() {
    let s = setup().await;
    let quit = json!({ "signal": "QUIT" });
    let (st, v) = call(&s.alice, "POST", SIGNAL, quit.clone()).await;
    assert_eq!((st, v["instance"].as_str()), (200, Some("web-1")), "{v}");
    let l = s.log("debug-signal");
    assert_eq!(l.len(), 1);
    assert_eq!(l[0]["outcome"], "ok");
    assert_eq!(
        l[0]["details"],
        json!({ "instance": "web-1", "signal": "QUIT" })
    );

    // Le programme ne l'intercepte pas : il mourrait.
    s.env.debugger.0.lock().unwrap()[0].id = "sourd".into();
    let (st, v) = call(&s.alice, "POST", SIGNAL, quit.clone()).await;
    assert_eq!((st, v["code"].as_str()), (409, Some("R1008")), "{v}");
    assert_eq!(s.log("debug-signal").last().unwrap()["outcome"], "refus");

    // Sans trace possible, pas de signal.
    let sent = s.env.debugger.2.load(SeqCst);
    let broken = std::sync::Arc::new(Broken(s.env.trail.clone()));
    let sock = s.env.listen("casse", broken, debugger(), false);
    let (st, v) = call(&ApiClient::new(&sock), "POST", SIGNAL, quit).await;
    assert_eq!((st, v["code"].as_str()), (503, Some("R1201")), "{v}");
    assert_eq!(s.env.debugger.2.load(SeqCst), sent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_audited() {
    let s = setup().await;
    let path = "/v1/debug/a/x/web/capture";
    let mut io = s.alice.session(path, &json!({})).await.unwrap().unwrap();
    let t = next(&mut io, &mut Decodeur::default()).await;
    assert_eq!(t, Trame::Donnees(b"pcap".to_vec()));
    let o = &s.log("debug-capture")[0];
    assert_eq!(
        (&o["actor"], &o["outcome"]),
        (&json!("alice"), &json!("ok"))
    );
    assert_eq!(o["details"]["instance"], "web-1");
    assert_eq!(o["details"]["ttl"], 60);
    drop(io);
    let f = s.wait_log("debug-capture-fin", 1).await;
    assert_eq!(f[0]["details"]["session"], o["details"]["session"]);

    let bob = ApiClient::new(&s.env.as_identity(member("a")).await);
    let (st, v) = bob.session(path, &json!({})).await.unwrap().unwrap_err();
    assert_eq!((st, v["code"].as_str()), (403, Some("R1001")));
    assert_eq!(s.log("debug-capture")[1]["outcome"], "refus");
}

fn copied_service() -> String {
    service_toml("a/x", "copie")
        + "[env]\nMODE = \"prod\"\nTOKEN = { secret = \"jeton\" }\n[secrets]\ndb = \"/run/secrets/db\"\n"
}

fn replacement(real: &str) -> String {
    secret(&format!("{real}-essai"), "debug") + &format!("remplace = \"{real}\"\n")
}

const COPIE: &str = "/v1/debug/a/x/copie/session";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_debug_secret_lists_all() {
    let s = setup().await;
    apply(&s.root, "c.toml", &copied_service()).await;
    let ask = json!({ "copie": true });
    let (st, v) = s.alice.session(COPIE, &ask).await.unwrap().unwrap_err();
    assert_eq!((st, v["code"].as_str()), (409, Some("R1010")), "{v}");
    let msg = v["erreur"].as_str().unwrap();
    assert!(msg.contains("`db`, `jeton`"), "{v}");
    let help = v["aide"].as_str().unwrap();
    assert!(help.contains("remplace = \"db\"") && help.contains("remplace = \"jeton\""));
    // Un secret de service, même bien nommé, ne remplace rien.
    apply(&s.root, "f.toml", &secret("db-essai", "service")).await;
    let (_, v) = s.alice.session(COPIE, &ask).await.unwrap().unwrap_err();
    assert_eq!(v["code"], "R1010");
    assert!(s.env.debugger.1.lock().unwrap().is_empty());
    assert_eq!(s.log("debug-ouverture")[0]["details"]["raison"], "R1010");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_opens_without_running_instance() {
    let s = setup().await;
    let more = format!("outils_trace = \"ghcr.io/moi/traceurs@sha256:{PIN}\"\n");
    for (f, b) in [
        ("c.toml", copied_service()),
        ("j.toml", replacement("jeton")),
        ("d.toml", replacement("db")),
        ("p.toml", policy() + &more),
    ] {
        let (st, v) = apply(&s.root, f, &b).await;
        assert_eq!(st, 200, "{v}");
    }
    s.env.debugger.0.lock().unwrap().clear();
    let ask = json!({ "copie": true });
    let io = s.alice.session(COPIE, &ask).await.unwrap().unwrap();
    let spec = s.env.debugger.1.lock().unwrap()[0].clone();
    let copy: Vec<String> = spec
        .copy
        .unwrap()
        .iter()
        .map(|(a, b)| format!("{a}={b}"))
        .collect();
    assert_eq!(copy, ["db=db-essai", "jeton=jeton-essai"]);
    assert_eq!(spec.net, Net::Jumeau { packages: false });
    assert_eq!(spec.instance, format!("{}-copie", spec.id));
    assert!(spec.tools[0].image.reference.contains("traceurs"));
    let l = &s.wait_log("debug-ouverture", 1).await[0]["details"];
    assert_eq!(l["copie"]["jeton"], "jeton-essai");
    drop(io);

    // Une session ordinaire garde les outils ordinaires.
    *s.env.debugger.0.lock().unwrap() = vec![Running {
        id: "web-1".into(),
        trace: false,
    }];
    let _io = s.open(json!({})).await;
    let spec = s.env.debugger.1.lock().unwrap()[1].clone();
    assert!(spec.copy.is_none() && spec.tools[0].image.reference.contains("outils"));
    let (st, v) = s
        .refused(json!({ "copie": true, "instance": "web-1" }))
        .await;
    assert_eq!((st, v["code"].as_str()), (400, Some("R1004")), "{v}");
}

/// Une copie montre son environnement à qui la débogue : un mot de passe écrit
/// en clair dans le service ne doit pas y arriver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_refused_with_plain_password_in_env() {
    let s = setup().await;
    let web = service_toml("a/x", "web")
        + "[env]\nDB_PASS = \"en-clair-1\"\nURL = \"postgres://u:en-clair-2@h/db\"\nMODE = \"prod\"\n";
    assert_eq!(apply(&s.root, "web.toml", &web).await.0, 200);
    let (st, v) = s.refused(json!({ "copie": true })).await;
    assert_eq!((st, v["code"].as_str()), (409, Some("R1010")), "{v}");
    let msg = v["erreur"].as_str().unwrap();
    assert!(msg.contains("`DB_PASS`, `URL`"), "{v}");
    let help = v["aide"].as_str().unwrap();
    assert!(
        help.contains("DB_PASS = { secret = \"db-pass\" }"),
        "{help}"
    );
    assert!(!v.to_string().contains("en-clair"), "{v}");
    assert!(s.env.debugger.1.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_refused_when_memory_short() {
    let s = setup().await;
    // 64 Mio pour le service, 128 pour la session.
    s.env.debugger.3.store((192 << 20) - 1, SeqCst);
    let (st, v) = s.refused(json!({ "copie": true })).await;
    assert_eq!((st, v["code"].as_str()), (507, Some("R1011")), "{v}");
    let _plain = s.open(json!({})).await;
    s.env.debugger.3.store(192 << 20, SeqCst);
    let _io = s.open(json!({ "copie": true })).await;
}

/// Le programme ne lit plus rien : le départ du poste doit se voir quand même.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_seen_while_input_is_full() {
    let s = setup().await;
    let mut io = s.open(json!({})).await;
    let mut all = encode(&Trame::Donnees(b"sourd".to_vec()));
    for _ in 0..100 {
        all.extend(encode(&Trame::Donnees(b"x".to_vec())));
    }
    io.write_all(&all).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(s.log("debug-fermeture").is_empty(), "encore ouverte");
    drop(io);
    assert_eq!(
        s.wait_log("debug-fermeture", 1).await[0]["details"]["raison"],
        "poste déconnecté"
    );
}
