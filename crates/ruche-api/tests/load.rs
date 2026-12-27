//! `ruche load` à travers l'API : qui, vers quoi, et ce qu'il en reste.
mod common;

use std::time::Duration;

use common::*;
use ruche_api::{ApiClient, SessionStream};
use ruche_audit::AuditEntry;
use ruche_authz::Identity;
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LOAD: &str = "/v1/load/a/x/db";
const DATA: &[u8] = b"CREATE ROLE u PASSWORD 'donnee-confidentielle';\n";

struct Setup {
    env: Env,
    alice: ApiClient,
}

async fn setup() -> Setup {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    let db = service_toml("a/x", "db")
        + "[load]\ncommand = [\"psql\", \"postgres://u:motdepasse@localhost/x\"]\n";
    for (f, body) in [("db.toml", db), ("web.toml", service_toml("a/x", "web"))] {
        let h = [("x-ruche-file", f)];
        let r = root.request("POST", "/v1/apply", Some(body.into_bytes()), &h);
        let (s, v) = r.await.unwrap();
        assert_eq!(s, 200, "{}", String::from_utf8_lossy(&v));
    }
    *env.operator.ready.lock().unwrap() = vec!["db-1".into()];
    let alice = ApiClient::new(&env.as_identity(member("a/x")).await);
    Setup { env, alice }
}

impl Setup {
    async fn open(&self) -> SessionStream {
        let r = self.alice.session(LOAD, &Value::Null).await.unwrap();
        r.unwrap_or_else(|e| panic!("{e:?}"))
    }

    fn audit(&self, action: &str) -> Vec<Value> {
        let raw = std::fs::read_to_string(&self.env.audit).unwrap();
        raw.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["action"] == action || v["entry"]["action"] == action)
            .map(|v| {
                if v["entry"].is_object() {
                    v["entry"].clone()
                } else {
                    v
                }
            })
            .collect()
    }

    /// La fin s'inscrit après la clôture.
    async fn ended(&self) -> Value {
        for _ in 0..500 {
            if let [e] = &self.audit("load-fin")[..] {
                return e.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("fin non inscrite");
    }
}

async fn answer(io: &mut SessionStream) -> (Vec<u8>, String, i32) {
    let (mut d, mut out, mut buf) = (Decodeur::default(), vec![], [0u8; 4096]);
    loop {
        while let Some(t) = d.suivante().unwrap() {
            match t {
                Trame::Donnees(b) => out.extend(b),
                Trame::Cloture { raison, code } => return (out, raison, code),
                Trame::Avis(a) => assert_eq!(a, ""),
                t => panic!("{t:?}"),
            }
        }
        let n = io.read(&mut buf).await.unwrap();
        assert!(n > 0, "coupé");
        d.push(&buf[..n]);
    }
}

#[tokio::test]
async fn data_reaches_the_declared_command_and_only_its_print_is_kept() {
    let s = setup().await;
    let mut io = s.open().await;
    io.write_all(&encode(&Trame::Donnees(DATA.to_vec())))
        .await
        .unwrap();
    io.write_all(&encode(&Trame::Donnees(b"fin".to_vec())))
        .await
        .unwrap();
    io.write_all(&encode(&Trame::Fin)).await.unwrap();
    let (out, _, code) = answer(&mut io).await;
    assert_eq!((&out[..], code), (&b"sortie-confidentielle\n"[..], 0));
    let got = s.env.operator.loads.lock().unwrap()[0].clone();
    assert_eq!((got.instance.as_str(), got.whole), ("db-1", true));
    assert_eq!(got.command[0], "psql");
    assert_eq!(got.data, [DATA, b"fin"].concat());

    let end = s.ended().await;
    let start = &s.audit("load")[0];
    assert_eq!(start["actor"], "uid:1000");
    assert_eq!(start["target"], "service/a/x/db");
    assert_eq!(
        start["details"],
        json!({ "instance": "db-1", "commande": ["psql", "***"] })
    );
    let sha = "0e36ce0a9fe0d47e67f9ef4072e8ef6740203d17737a26d701c4ae3634e74d6f";
    assert_eq!(end["outcome"], "ok");
    assert_eq!(end["details"]["octets"], DATA.len() + 3);
    assert_eq!(end["details"]["sha256"], sha);
    assert_eq!(end["details"]["complet"], true);
    assert_eq!(end["details"]["code"], 0);
    // Ni les données, ni la sortie, ni le mot de passe de la commande.
    let raw = std::fs::read_to_string(&s.env.audit).unwrap();
    for w in ["donnee-conf", "sortie-conf", "motdepasse"] {
        assert!(!raw.contains(w), "{w}");
    }
}

/// Le poste part au milieu : la commande est abandonnée, jamais terminée
/// comme si tout était arrivé.
#[tokio::test]
async fn a_cut_transfer_is_never_taken_for_a_whole_one() {
    let s = setup().await;
    let mut io = s.open().await;
    io.write_all(&encode(&Trame::Donnees(DATA.to_vec())))
        .await
        .unwrap();
    drop(io);
    let end = s.ended().await;
    assert_eq!(end["outcome"], "erreur");
    assert_eq!(end["details"]["complet"], false);
    for _ in 0..500 {
        let l = s.env.operator.loads.lock().unwrap()[0].clone();
        if l.over {
            assert!(!l.whole);
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("commande non abandonnée");
}

/// La commande sort avant d'avoir tout lu : le poste l'apprend quand même.
#[tokio::test]
async fn an_early_failure_is_reported_while_data_is_still_coming() {
    let s = setup().await;
    let io = s.open().await;
    let (mut rx, mut tx) = tokio::io::split(io);
    tx.write_all(&encode(&Trame::Donnees(b"STOP".to_vec())))
        .await
        .unwrap();
    let more = tokio::spawn(async move {
        while tx
            .write_all(&encode(&Trame::Donnees(vec![0; 60_000])))
            .await
            .is_ok()
        {}
        tx
    });
    let (mut d, mut buf) = (Decodeur::default(), [0u8; 4096]);
    let code = 'fin: loop {
        while let Some(t) = d.suivante().unwrap() {
            if let Trame::Cloture { code, .. } = t {
                break 'fin code;
            }
        }
        let n = rx.read(&mut buf).await.unwrap();
        assert!(n > 0, "coupé sans réponse");
        d.push(&buf[..n]);
    };
    assert_eq!(code, 3);
    more.await.unwrap();
    let end = s.ended().await;
    assert_eq!(
        (&end["outcome"], &end["details"]["code"]),
        (&json!("erreur"), &json!(3))
    );
}

#[tokio::test]
async fn refusals_say_what_to_do() {
    let s = setup().await;
    let refused =
        async |c: &ApiClient, path: &str| match c.session(path, &Value::Null).await.unwrap() {
            Ok(_) => panic!("accepté"),
            Err((status, v)) => (status, v["code"].as_str().unwrap_or("").to_owned()),
        };
    let other = ApiClient::new(
        &s.env
            .as_identity(Identity {
                name: "uid:2000".into(),
                ..member("b")
            })
            .await,
    );
    assert_eq!(refused(&other, LOAD).await.0, 403);
    assert_eq!(s.audit("load").len(), 1, "refus inscrit");
    let code = async |path: &str| refused(&s.alice, path).await;
    assert_eq!(code("/v1/load/a/x/absent").await, (404, "R1301".into()));
    assert_eq!(code("/v1/load/a/x/web").await, (409, "R1306".into()));
    for ready in [&[][..], &["db-1", "db-2"]] {
        *s.env.operator.ready.lock().unwrap() = ready.iter().map(|s| (*s).into()).collect();
        assert_eq!(code(LOAD).await, (409, "R1307".into()));
    }
    *s.env.operator.ready.lock().unwrap() = vec!["cassee".into()];
    assert_eq!(code(LOAD).await, (502, "R1308".into()));
    assert!(s.env.operator.loads.lock().unwrap().is_empty());
    // Sans bascule de protocole.
    let (status, _) = s.alice.request("POST", LOAD, None, &[]).await.unwrap();
    assert_eq!(status, 426);
}

/// Sans trace possible, rien n'est chargé.
#[tokio::test]
async fn nothing_is_loaded_without_a_trail() {
    struct Broken(std::sync::Arc<dyn ruche_api::Trail>);
    impl ruche_api::Trail for Broken {
        fn record(
            &self,
            e: AuditEntry,
        ) -> futures::future::BoxFuture<'_, Result<u64, ruche_api::TrailError>> {
            self.0.record(e)
        }
        fn commit(
            &self,
            _: AuditEntry,
        ) -> futures::future::BoxFuture<'_, Result<u64, ruche_api::TrailError>> {
            Box::pin(async { Err(ruche_api::TrailError::Write("plein".into())) })
        }
        fn visit(
            &self,
            f: &mut dyn FnMut(ruche_audit::LoggedEntry),
        ) -> Result<ruche_audit::VerifyReport, ruche_audit::AuditError> {
            self.0.visit(f)
        }
    }
    let s = setup().await;
    let socket = s.env.with_trail(|t| std::sync::Arc::new(Broken(t))).await;
    let c = ApiClient::new(&socket);
    let r = c.session(LOAD, &Value::Null).await.unwrap();
    assert_eq!(r.err().unwrap().0, 503);
    assert!(s.env.operator.loads.lock().unwrap().is_empty());
}
