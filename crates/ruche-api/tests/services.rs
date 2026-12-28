//! Exploitation d'un service : état, journaux, relance.

mod common;

use std::io::Write;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use common::*;
use ruche_api::{ApiClient, LogFile, ServiceView};
use serde_json::{Value, json};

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
            warnings: vec![],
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

/// Le journal du démon : filtré par niveau, suivi, réservé à la plateforme.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_journal_is_for_the_platform_admin() {
    use ruche_journal::Level;
    let env = start(admin(), false).await;
    ruche_journal::open(env.dir.path()).unwrap();
    let c = ApiClient::new(&env.socket);
    ruche_journal::keep(Level::Error, "panne");
    ruche_journal::keep(Level::Info, "routine");

    let texts = |b: &[u8]| -> Vec<String> {
        let lines = b.split(|c| *c == b'\n').filter(|l| !l.is_empty());
        let v = lines.map(|l| serde_json::from_slice::<Value>(l).unwrap());
        v.map(|v| v["texte"].as_str().unwrap().to_owned()).collect()
    };
    let get = async |p: &str| c.request("GET", p, None, &[]).await.unwrap();
    let (s, b) = get("/v1/journal?niveau=erreur").await;
    assert_eq!((s, texts(&b)), (200, vec!["panne".to_owned()]));
    // Le journal est commun au programme : les autres tests y écrivent aussi.
    let mut all = texts(&get("/v1/journal").await.1);
    all.retain(|t| t == "panne" || t == "routine");
    assert_eq!(all, ["panne", "routine"]);

    // Suivi, puis un appel visible seulement dans les détails.
    let mut follow = c
        .stream("/v1/journal?lignes=0&niveau=detail&suivre=1")
        .await
        .unwrap()
        .unwrap();
    apply(&c, "n.toml", &service_toml("a/x", "web")).await;
    // Un autre test peut écrire l'une des deux lignes avant celui-ci.
    let expected = [
        "API : POST /v1/apply : 200 (uid:0)",
        "service/a/x/web enregistré par uid:0",
    ];
    let mut seen = String::new();
    while !expected.iter().all(|e| seen.contains(e)) {
        let l = tokio::time::timeout(std::time::Duration::from_secs(10), follow.next_line());
        seen += &l.await.expect("suivi muet").unwrap().unwrap();
    }
    assert!(!seen.contains("/v1/journal"), "{seen}");
    let info = texts(&get("/v1/journal").await.1);
    assert!(info.iter().all(|t| !t.starts_with("API")), "{info:?}");

    for q in ["niveau=fort", "precedente=1", "instance=x"] {
        assert_eq!(get(&format!("/v1/journal?{q}")).await.0, 400, "{q}");
    }
    assert_eq!(get("/v1/logs/a/x/web?niveau=erreur").await.0, 400);

    // Il cite tous les services : un membre d'un projet ne le lit pas.
    let m = ApiClient::new(&env.as_identity(member("a")).await);
    let (s, b) = m.request("GET", "/v1/journal", None, &[]).await.unwrap();
    assert_eq!(s, 403);
    assert!(String::from_utf8_lossy(&b).contains("R1305"));
    let trail = std::fs::read_to_string(&env.audit).unwrap();
    assert!(trail.contains("\"journal\""), "refus non inscrit");
}

/// Une tâche se lance, s'arrête et se lit comme un service, sans en être un.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_is_launched_suspended_and_shown_apart() {
    let (env, c) = with_web().await;
    let post = async |c: &ApiClient, action: &str, name: &str| {
        let path = format!("/v1/{action}/a/x/{name}");
        let (s, b) = c.request("POST", &path, None, &[]).await.unwrap();
        (s, serde_json::from_slice::<Value>(&b).unwrap())
    };
    let (s, b) = apply(&c, "nuit.toml", &tache_toml("nuit")).await;
    assert_eq!(s, 200, "{b}");
    let etat = ruche_core::EtatTache {
        prochain: Some(60),
        ..Default::default()
    };
    let nuit = || "a/x/nuit".to_owned();
    env.operator
        .taches
        .lock()
        .unwrap()
        .insert(nuit(), etat.clone());
    let statut = async |c: &ApiClient| {
        let v: Value = serde_json::from_str(&get(c, "/v1/status").await.1).unwrap();
        v
    };
    let v = statut(&c).await;
    assert_eq!(v["services"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["taches"][0]["nom"], "nuit");
    assert_eq!(v["taches"][0]["etat"]["prochain"], 60);

    let stranger = ApiClient::new(&env.as_identity(member("b/y")).await);
    assert_eq!(post(&stranger, "lancer", "nuit").await.0, 403);
    assert_eq!(statut(&stranger).await["taches"], serde_json::json!([]));
    assert_eq!(post(&c, "lancer", "web").await.0, 404, "un service");
    let (s, b) = post(&c, "restart", "nuit").await;
    assert!(
        s == 404
            && b["aide"]
                .as_str()
                .unwrap()
                .contains("ruche tache nuit -n a/x")
    );
    assert_eq!(post(&c, "lancer", "nuit").await.0, 200);
    assert_eq!(*env.operator.lancees.lock().unwrap(), [nuit()]);
    assert!(env.operator.restarted.lock().unwrap().is_empty());

    let en_cours = ruche_core::EnCours {
        instance: "x".into(),
        debut: 0,
    };
    let etat = ruche_core::EtatTache {
        en_cours: Some(en_cours),
        ..etat
    };
    env.operator.taches.lock().unwrap().insert(nuit(), etat);
    let (s, b) = post(&c, "lancer", "nuit").await;
    assert_eq!((s, &b["code"]), (409, &Value::from("R1311")), "{b}");

    let (s, b) = post(&c, "stop", "nuit").await;
    assert_eq!((s, &b["key"]), (200, &Value::from("tache/a/x/nuit")), "{b}");
    assert!(statut(&c).await["taches"][0]["arrete"].is_string());
    assert_eq!(post(&c, "lancer", "nuit").await.1["code"], "R1310");
    assert_eq!(post(&c, "start", "nuit").await.1["change"], true);
}

/// `ruche logs x` ne doit jamais avoir deux réponses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_and_a_service_never_share_a_name() {
    let (_env, c) = with_web().await;
    let (s, b) = apply(&c, "web.toml", &tache_toml("web")).await;
    assert_eq!(
        (s, &b["diagnostics"][0]["code"]),
        (422, &Value::from("R0833")),
        "{b}"
    );
}

/// Arrêt et relance : droits, audit, et ce que deviennent `apply` et `restart`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_lasts_until_start() {
    let (env, c) = with_web().await;
    let post = async |c: &ApiClient, action: &str, name: &str| {
        let path = format!("/v1/{action}/a/x/{name}");
        let (s, b) = c.request("POST", &path, None, &[]).await.unwrap();
        (s, serde_json::from_slice::<Value>(&b).unwrap())
    };
    let stopped = async || {
        let v: Value = serde_json::from_str(&get(&c, "/v1/status").await.1).unwrap();
        v["services"][0]["arrete"].clone()
    };
    let stranger = ApiClient::new(&env.as_identity(member("b/y")).await);
    for action in ["stop", "start"] {
        assert_eq!(post(&stranger, action, "web").await.0, 403);
        assert_eq!(post(&c, action, "absent").await.0, 404);
    }
    assert_eq!(stopped().await, Value::Null);

    let (s, b) = post(&c, "stop", "web").await;
    assert_eq!((s, &b["change"]), (200, &Value::Bool(true)), "{b}");
    let by = stopped().await;
    assert!(by.is_string(), "{by}");
    let (s, b) = post(&c, "stop", "web").await;
    assert_eq!((s, &b["change"]), (200, &Value::Bool(false)), "{b}");

    // Une nouvelle déclaration est gardée, sans relancer, et le dit.
    let (s, b) = apply(&c, "web.toml", &service_toml("a/x", "web")).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["avertissements"][0]["code"], "W0243", "{b}");
    assert_eq!(stopped().await, by);
    let (s, b) = post(&c, "restart", "web").await;
    assert_eq!((s, &b["code"]), (409, &Value::from("R1310")), "{b}");
    assert!(
        b["aide"]
            .as_str()
            .unwrap()
            .contains("ruche start web -n a/x")
    );
    assert!(env.operator.restarted.lock().unwrap().is_empty());

    assert_eq!(post(&c, "start", "web").await.1["change"], true);
    assert_eq!(stopped().await, Value::Null);
    assert_eq!(post(&c, "start", "web").await.1["change"], false);
    assert_eq!(post(&c, "restart", "web").await.0, 200);
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    for action in ["stop", "start"] {
        let line = |o| {
            format!("\"action\":\"{action}\",\"target\":\"service/a/x/web\",\"outcome\":\"{o}\"")
        };
        assert!(audit.contains(&line("ok")), "{audit}");
        assert!(audit.contains(&line("refus")), "{audit}");
    }
}

/// `ruche doctor` y lit les noms des sites : réservé à la plateforme.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_is_for_the_platform_admin() {
    let env = start(admin(), false).await;
    let (s, b) = get(&ApiClient::new(&env.socket), "/v1/sante").await;
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!((s, &v["certificats"]), (200, &serde_json::json!([])));
    assert!(v["version"].is_string());
    let m = ApiClient::new(&env.as_identity(member("a")).await);
    assert_eq!(get(&m, "/v1/sante").await.0, 403);
}

/// Chaque service tient dans sa limite, mais pas tous ensemble dans la machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_memory_promised_than_the_machine_has_is_said() {
    const GIB: u64 = 1 << 30;
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let toml = |name: &str, memory: &str| {
        service_toml("a/x", name).replace("memory = \"64Mi\"", &format!("memory = \"{memory}\""))
    };
    let warned = async |src: String| {
        let (s, b) = apply(&c, "s.toml", &src).await;
        assert_eq!(s, 200, "refuser casserait des machines qui tournent : {b}");
        let w = b["avertissements"].as_array().unwrap().clone();
        let w = w.iter().find(|w| w["code"] == "W0244");
        w.map(|w| w["message"].as_str().unwrap().to_owned())
    };
    // Taille de la machine inconnue : rien à en dire.
    assert_eq!(warned(toml("db", "2Gi")).await, None);
    env.operator.memory.store(4 * GIB, SeqCst);
    assert_eq!(warned(toml("web", "1Gi")).await, None);
    // 4 Gio en tout, mais le système en garde un dixième.
    let m = warned(toml("cache", "1Gi")).await.expect("averti");
    assert!(m.contains("4 Gio promis"), "{m}");
    assert!(m.contains("3,6 Gio"), "{m}");
    // Déjà dit, et rien de plus n'est promis.
    assert_eq!(warned(toml("cache", "1Gi")).await, None);
    assert_eq!(warned(toml("cache", "900Mi")).await, None);
    // Un service arrêté ne prend rien.
    let (s, _) = c
        .request("POST", "/v1/stop/a/x/db", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 200);
    assert_eq!(warned(toml("cache", "1Gi")).await, None);
    // Lui-même arrêté : sa déclaration ne lance rien.
    assert_eq!(warned(toml("db", "64Gi")).await, None);
    // À elle seule, plus que la machine.
    let m = warned(toml("gros", "8Gi")).await.expect("averti");
    assert!(m.contains("10 Gio promis"), "{m}");
    // Chaque copie compte.
    let src = toml("trio", "100Mi").replace("[image]", "copies = 10\n[image]");
    let m = warned(src).await.expect("averti");
    assert!(m.contains("10,9 Gio promis"), "{m}");
    let v: Value = serde_json::from_str(&get(&c, "/v1/status").await.1).unwrap();
    let all = v["services"].as_array().unwrap();
    let s = all.iter().find(|s| s["nom"] == "trio").unwrap();
    assert_eq!(s["copies"], 10);
}

/// `GET /v1/historique/…` et `POST /v1/revenir/…`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_goes_back_to_an_earlier_version() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let toml = |cpu: &str| {
        service_toml("a/x", "web").replace("[probe]", &format!("[env]\nV = \"{cpu}\"\n[probe]"))
    };
    let history = async |c: &ApiClient| {
        let (s, b) = get(c, "/v1/historique/a/x/web").await;
        let v: Value = serde_json::from_str(&b).unwrap_or_default();
        (s, v["versions"].as_array().cloned().unwrap_or_default())
    };
    let back = async |c: &ApiClient, body: Value| {
        let (s, b) = c
            .request(
                "POST",
                "/v1/revenir/a/x/web",
                Some(body.to_string().into_bytes()),
                &[],
            )
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap_or_default();
        (s, v)
    };
    let value = async || {
        let b = get(&c, "/v1/objects/service/a/x/web").await.1;
        let v: Value = serde_json::from_str(&b).unwrap();
        v["objet"]["Service"]["env"]["V"]["Plain"]
            .as_str()
            .map(str::to_owned)
    };
    assert_eq!(history(&c).await.0, 404);
    assert_eq!(apply(&c, "s.toml", &toml("un")).await.0, 200);
    let (s, b) = back(&c, json!({})).await;
    assert_eq!((s, b["code"].as_str()), (409, Some("R1320")), "{b}");
    assert_eq!(apply(&c, "s.toml", &toml("deux")).await.0, 200);
    assert_eq!(apply(&c, "s.toml", &toml("deux")).await.0, 200);

    let (_, v) = history(&c).await;
    assert_eq!(v.len(), 2, "{v:?}");
    assert_eq!(
        (v[0]["version"].as_u64(), v[1]["version"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(v[0]["change"], json!(["env"]));
    assert!(v[0]["par"].is_string() && v[0]["quand"].is_u64(), "{v:?}");
    assert!(v[0]["image"].as_str().unwrap().contains("@sha256:"));

    let (s, b) = back(&c, json!({})).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(1)), "{b}");
    assert_eq!(value().await.as_deref(), Some("un"));
    // Une nouvelle version : rien n'est perdu, et « revenir » deux fois remet
    // ce qu'il y avait.
    assert_eq!(history(&c).await.1.len(), 3);
    assert_eq!(back(&c, json!({})).await.0, 200);
    assert_eq!(value().await.as_deref(), Some("deux"));
    assert_eq!(back(&c, json!({ "version": 1 })).await.0, 200);
    assert_eq!(value().await.as_deref(), Some("un"));
    let (s, b) = back(&c, json!({ "version": 99 })).await;
    assert_eq!((s, b["code"].as_str()), (404, Some("R1321")), "{b}");

    // Mêmes droits que `apply` et `get`.
    let stranger = ApiClient::new(&env.as_identity(member("b/y")).await);
    assert_eq!(history(&stranger).await.0, 403);
    assert_eq!(back(&stranger, json!({})).await.0, 403);

    let (s, _) = c
        .request("DELETE", "/v1/objects/service/a/x/web", None, &[])
        .await
        .unwrap();
    assert_eq!(s, 200);
    assert_eq!(apply(&c, "s.toml", &toml("trois")).await.0, 200);
    assert_eq!(history(&c).await.1.len(), 1, "l'ancien service est oublié");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn going_back_out_of_a_set_is_asked_for() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let send = async |cpu: &str| {
        let src = service_toml("a/x", "web")
            .replace("[probe]", &format!("[env]\nV = \"{cpu}\"\n[probe]"));
        let ns = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"x\"\nnamespace = \"a\"\n[images]\nniveau = \"compat\"\n";
        let body = json!({ "nom": "maison", "fichiers": [
            { "nom": "ns.toml", "texte": ns },
            { "nom": "web.toml", "texte": src },
        ], "prendre": true });
        c.request(
            "POST",
            "/v1/ensemble",
            Some(body.to_string().into_bytes()),
            &[],
        )
        .await
        .unwrap()
    };
    for v in ["un", "deux"] {
        let (s, b) = send(v).await;
        assert_eq!(s, 200, "{}", String::from_utf8_lossy(&b));
    }
    let back = async |body: Value| {
        c.request(
            "POST",
            "/v1/revenir/a/x/web",
            Some(body.to_string().into_bytes()),
            &[],
        )
        .await
        .unwrap()
    };
    let (s, b) = back(json!({})).await;
    let b = String::from_utf8_lossy(&b).into_owned();
    assert!(s == 409 && b.contains("R0826"), "{s} {b}");
    assert_eq!(back(json!({ "prendre": true })).await.0, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_measures_of_a_service_say_whether_ruche_is_locked() {
    let (_env, c) = with_web().await;
    let (s, body) = get(&c, "/v1/mesures").await;
    assert_eq!(s, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["verrouille"], false);
    assert_eq!(v["services"][0]["nom"], "web");
    assert_eq!(v["services"][0]["memoire_max"], 64 << 20);
}

/// La consommation est celle de toutes les copies, conteneurs ajoutés compris :
/// la limite aussi.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_limits_count_every_copy() {
    let (_env, c) = with_web().await;
    let src = service_toml("a/x", "trio").replace("[image]", "copies = 3\n[image]");
    assert_eq!(apply(&c, "trio.toml", &src).await.0, 200);
    let v: Value = serde_json::from_str(&get(&c, "/v1/mesures").await.1).unwrap();
    let all = v["services"].as_array().unwrap();
    let trio = all.iter().find(|s| s["nom"] == "trio").unwrap();
    assert_eq!(trio["memoire_max"], 192u64 << 20);
    let web = all.iter().find(|s| s["nom"] == "web").unwrap();
    let one = web["cpu_max"].as_u64().unwrap();
    assert_eq!(trio["cpu_max"], one * 3);
    let image = src.lines().find_map(|l| l.strip_prefix("ref = ")).unwrap();
    let side =
        format!("\n[containers.cache]\nimage = {image}\ncpu = \"100m\"\nmemory = \"32Mi\"\n");
    assert_eq!(apply(&c, "trio.toml", &(src + &side)).await.0, 200);
    let v: Value = serde_json::from_str(&get(&c, "/v1/mesures").await.1).unwrap();
    let all = v["services"].as_array().unwrap();
    let trio = all.iter().find(|s| s["nom"] == "trio").unwrap();
    assert_eq!(trio["memoire_max"], (96u64 << 20) * 3);
    assert_eq!(trio["cpu_max"], (one + 100) * 3);
}
