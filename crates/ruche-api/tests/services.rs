//! Exploitation d'un service : état, journaux, relance.

mod common;

use std::io::Write;
use std::time::Duration;

use common::*;
use ruche_api::{ApiClient, LogFile, ServiceView};
use serde_json::Value;

async fn with_web() -> (Env, ApiClient) {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (status, body) = apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(status, 200, "{body}");
    (env, c)
}

fn log(env: &Env, id: &str, text: &str) -> LogFile {
    let path = env.dir.path().join(format!("{id}.log"));
    std::fs::write(&path, text).unwrap();
    LogFile {
        instance: id.into(),
        path,
    }
}

async fn get(c: &ApiClient, path: &str) -> (u16, String) {
    let (s, b) = c.request("GET", path, None, &[]).await.unwrap();
    (s, String::from_utf8(b).unwrap())
}

fn lines(body: &str) -> Vec<(String, bool)> {
    body.lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            let t = v["ligne"].as_str().unwrap().to_owned();
            (t, v["precedente"] == true)
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_give_the_last_lines_or_those_of_the_previous_instance() {
    let (env, c) = with_web().await;
    let (s, body) = get(&c, "/v1/logs/a/x/web").await;
    assert_eq!(s, 404, "{body}");
    assert!(body.contains("R1302") && body.contains("ruche status"));

    // Entre deux redémarrages, la réponse est dans la précédente.
    *env.operator.previous.lock().unwrap() = Some(log(&env, "web-0", "boum\n"));
    let (s, body) = get(&c, "/v1/logs/a/x/web").await;
    assert_eq!((s, lines(&body)), (200, vec![("boum".into(), true)]));

    *env.operator.logs.lock().unwrap() = vec![log(&env, "web-1", "un\ndeux\ntrois\n")];
    let (_, body) = get(&c, "/v1/logs/a/x/web?lignes=2").await;
    let expect = vec![("deux".into(), false), ("trois".into(), false)];
    assert_eq!(lines(&body), expect);
    let (_, body) = get(&c, "/v1/logs/a/x/web?precedente=1").await;
    assert_eq!(lines(&body), vec![("boum".into(), true)]);
    let (_, body) = get(&c, "/v1/logs/a/x/web?instance=web-0").await;
    assert_eq!(lines(&body), vec![("boum".into(), true)]);
    let (s, body) = get(&c, "/v1/logs/a/x/web?instance=web-9").await;
    assert!(s == 404 && body.contains("web-1, web-0"), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_survives_replacement_and_ends_with_the_service() {
    let (env, c) = with_web().await;
    let old = log(&env, "web-1", "un\n");
    *env.operator.logs.lock().unwrap() = vec![old.clone()];
    let mut s = c
        .stream("/v1/logs/a/x/web?suivre=1")
        .await
        .unwrap()
        .unwrap();
    let mut next = async || {
        let l = tokio::time::timeout(Duration::from_secs(10), s.next_line()).await;
        let l = l.expect("rien reçu").unwrap();
        l.map(|l| serde_json::from_str::<Value>(&l).unwrap())
    };
    assert_eq!(next().await.unwrap()["ligne"], "un");
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&old.path)
        .unwrap();
    writeln!(f, "deux").unwrap();
    assert_eq!(next().await.unwrap()["ligne"], "deux");
    // Dernier mot, puis retrait : rien ne se perd.
    write!(f, "adieu").unwrap();
    std::fs::remove_file(&old.path).unwrap();
    *env.operator.logs.lock().unwrap() = vec![log(&env, "web-2", "bonjour\n")];
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(next().await.unwrap());
    }
    assert!(seen.iter().any(|v| v["ligne"] == "adieu"), "{seen:?}");
    assert!(
        seen.iter()
            .any(|v| v["fin"] == true && v["instance"] == "web-1"),
        "{seen:?}"
    );
    assert!(seen.iter().any(|v| v["ligne"] == "bonjour"), "{seen:?}");
    c.request("DELETE", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert!(next().await.is_none(), "service supprimé : fin du suivi");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rights_apply_to_logs_restart_and_status() {
    let (env, admin) = with_web().await;
    *env.operator.logs.lock().unwrap() = vec![log(&env, "web-1", "privé\n")];
    env.operator.views.lock().unwrap().insert(
        "a/x/web".into(),
        ServiceView {
            instances: vec![("web-1".into(), "démarrage".into())],
            ready: 0,
            message: Some("redémarrage dans 4 s".into()),
        },
    );
    let post = |c: ApiClient| async move {
        let r = c.request("POST", "/v1/restart/a/x/web", None, &[]).await;
        r.unwrap().0
    };
    let stranger = ApiClient::new(&env.as_identity(member("b/y")).await);
    assert_eq!(get(&stranger, "/v1/logs/a/x/web").await.0, 403);
    // Un nom inconnu ne se distingue pas d'un nom interdit.
    assert_eq!(get(&stranger, "/v1/logs/a/x/autre").await.0, 403);
    assert_eq!(post(stranger.clone()).await, 403);
    let (_, st) = get(&stranger, "/v1/status").await;
    let st: Value = serde_json::from_str(&st).unwrap();
    assert_eq!(st["services"], serde_json::json!([]));
    assert!(env.operator.restarted.lock().unwrap().is_empty());

    let (_, st) = get(&admin, "/v1/status").await;
    let st: Value = serde_json::from_str(&st).unwrap();
    let web = &st["services"][0];
    assert_eq!(web["nom"], "web");
    assert_eq!(web["instances"][0]["etat"], "démarrage");
    assert_eq!(web["message"], "redémarrage dans 4 s");
    assert_eq!(post(admin.clone()).await, 200);
    assert_eq!(*env.operator.restarted.lock().unwrap(), ["a/x/web"]);
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert!(
        audit.contains("\"action\":\"restart\",\"target\":\"service/a/x/web\",\"outcome\":\"ok\""),
        "{audit}"
    );
}
