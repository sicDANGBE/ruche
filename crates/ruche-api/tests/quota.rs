//! Quotas : ce qui dépasse est refusé, même envoyé en même temps.
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use futures::future::BoxFuture;
use ruche_api::{ApiClient, Trail, TrailError};
use ruche_audit::{AuditEntry, AuditError, LoggedEntry, VerifyReport};
use ruche_authz::{Identity, Role, RoleBinding};
use serde_json::{Value, json};
use tokio::sync::Notify;

fn namespace(parent: &str, nom: &str, suite: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"{parent}\"\n{suite}"
    )
}

fn equipe(quota: &str) -> String {
    namespace("plateforme", "b", &format!("[quota]\n{quota}\n"))
}

fn service(nom: &str, memoire: &str) -> String {
    service_toml("b/site", nom).replace("64Mi", memoire)
}

async fn poser(c: &ApiClient, textes: &[String]) {
    for t in textes {
        let (s, v) = apply(c, "x.toml", t).await;
        assert_eq!(s, 200, "{t}\n{v}");
    }
}

/// Une équipe avec ce quota, et son projet `site`.
async fn avec(quota: &str) -> (Env, ApiClient) {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    poser(&c, &[equipe(quota), namespace("b", "site", "")]).await;
    (env, c)
}

/// Code du premier diagnostic, et son texte avec l'aide.
fn refus(v: &Value) -> (String, String) {
    let d = match v["diagnostics"].as_array() {
        Some(l) => &l[0],
        None => v,
    };
    let code = d["code"].as_str().unwrap_or_else(|| panic!("{v}"));
    (code.to_owned(), d.to_string())
}

async fn dossier(c: &ApiClient, fichiers: &[String], options: &[&str]) -> (u16, Value) {
    let fichiers = fichiers.iter().enumerate();
    let fichiers = fichiers.map(|(i, t)| json!({ "nom": format!("{}.toml", i + 1), "texte": t }));
    let mut v = json!({ "nom": "tout", "fichiers": fichiers.collect::<Vec<_>>() });
    for o in options {
        v[*o] = json!(true);
    }
    call(c, "POST", "/v1/ensemble", v).await
}

fn role(role: Role, scope: &str) -> Identity {
    Identity {
        name: "uid:1000".into(),
        roles: vec![RoleBinding {
            role,
            scope: scope.parse().unwrap(),
        }],
        ..Identity::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sends_for_the_last_room() {
    let (env, _) = avec("memory = \"8Gi\"").await;
    let envois = (0..20).map(|i| {
        let c = ApiClient::new(&env.socket);
        async move { apply(&c, "x.toml", &service(&format!("s{i}"), "1Gi")).await }
    });
    let rendus = futures::future::join_all(envois).await;
    let ok = rendus.iter().filter(|(s, _)| *s == 200).count();
    let trop = rendus.iter().filter(|(s, _)| *s == 422);
    let trop: Vec<_> = trop.map(|(_, v)| refus(v).0).collect();
    assert_eq!((ok, trop), (8, vec!["R0834".to_owned(); 12]));
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    let siens = journal.lines().filter(|l| l.contains("service/b/site/s"));
    let (faits, refuses): (Vec<_>, Vec<_>) = siens.partition(|l| l.contains("\"ok\""));
    assert_eq!((faits.len(), refuses.len()), (8, 12), "{journal}");
}

#[tokio::test]
async fn the_refusal_says_what_to_do() {
    let (_env, c) = avec("memory = \"8Gi\"").await;
    poser(&c, &[service("web", "7Gi")]).await;
    let (s, v) = apply(&c, "x.toml", &service("api", "2Gi")).await;
    assert_eq!(s, 422, "{v}");
    let (code, texte) = refus(&v);
    assert_eq!(code, "R0834");
    for t in [
        "mémoire de l'équipe `b` dépassée",
        "8 Gio accordés, 7 Gio déjà promis, 2 Gio de plus demandés par `b/site/api`",
        "ruche stop",
    ] {
        assert!(texte.contains(t), "{t} : {texte}");
    }
    // L'image n'est pas tirée pour rien.
    assert_eq!(*_env.images.submitted.lock().unwrap(), ["web"]);
}

#[tokio::test]
async fn an_accepted_send_keeps_its_version() {
    let (_env, c) = avec("memory = \"8Gi\"").await;
    poser(&c, &[service("web", "1Gi"), service("web", "2Gi")]).await;
    let (s, v) = call(&c, "GET", "/v1/historique/b/site/web", Value::Null).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["versions"].as_array().unwrap().len(), 2, "{v}");
}

#[tokio::test]
async fn start_checks_again() {
    let (_env, c) = avec("memory = \"2Gi\"").await;
    poser(&c, &[service("web", "2Gi")]).await;
    let agir = async |quoi: &str, nom: &str| {
        call(&c, "POST", &format!("/v1/{quoi}/b/site/{nom}"), Value::Null).await
    };
    assert_eq!(agir("stop", "web").await.0, 200);
    poser(&c, &[service("api", "1Gi")]).await;
    let (s, v) = agir("start", "web").await;
    assert_eq!((s, refus(&v).0.as_str()), (409, "R0834"), "{v}");
    assert_eq!(agir("stop", "api").await.0, 200);
    let (s, v) = agir("start", "web").await;
    assert_eq!((s, &v["change"]), (200, &json!(true)), "{v}");
    assert_eq!(agir("start", "api").await.0, 409);
}

#[tokio::test]
async fn stop_never_fails_for_a_quota() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let trop = [
        namespace("plateforme", "b", ""),
        service("web", "2Gi"),
        service("api", "2Gi"),
        equipe("memory = \"1Gi\""),
    ];
    poser(&c, &trop).await;
    let (s, v) = call(&c, "POST", "/v1/stop/b/site/web", Value::Null).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test]
async fn going_back_checks_again() {
    let (_env, c) = avec("memory = \"3Gi\"").await;
    let suite = [
        service("web", "2Gi"),
        service("web", "1Gi"),
        service("api", "2Gi"),
    ];
    poser(&c, &suite).await;
    let (s, v) = call(&c, "POST", "/v1/revenir/b/site/web", json!({})).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0834"), "{v}");
}

#[tokio::test]
async fn a_folder_over_quota_changes_nothing() {
    let (env, c) = avec("memory = \"2Gi\"").await;
    let avant = env.state.read().revision();
    let f = [service("un", "1Gi"), service("deux", "1536Mi")];
    for options in [&["essai"][..], &[]] {
        let (s, v) = dossier(&c, &f, options).await;
        let (code, texte) = refus(&v);
        assert_eq!((s, code.as_str()), (422, "R0834"), "{v}");
        assert!(texte.contains("2,5 Gio de plus demandés"), "{texte}");
        assert_eq!(v["diagnostics"][0]["fichier"], "ensemble tout");
        assert_eq!(env.state.read().revision(), avant);
    }
    // Ce qui part du dossier fait de la place à ce qui arrive.
    let (s, v) = dossier(&c, &f[..1], &[]).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = dossier(&c, &f[1..], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test]
async fn too_many_projects() {
    let (_env, c) = avec("projets = 2").await;
    poser(
        &c,
        &[namespace("b", "deux", ""), namespace("b", "site", "")],
    )
    .await;
    let (s, v) = apply(&c, "x.toml", &namespace("b", "trois", "")).await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (422, "R0834"), "{v}");
    assert!(texte.contains("2 accordés, 2 déjà créés"), "{texte}");
}

#[tokio::test]
async fn a_team_admin_cannot_raise_its_own_quota() {
    let (env, _) = avec("memory = \"2Gi\"").await;
    let chef = env.as_identity(role(Role::ProjectAdmin, "b")).await;
    let chef = ApiClient::new(&chef);
    let (s, v) = apply(&chef, "x.toml", &equipe("memory = \"9Gi\"")).await;
    assert_eq!(s, 403, "{v}");
    // Mais il partage l'enveloppe entre ses projets.
    let projet = namespace("b", "neuf", "[quota]\nmemory = \"1Gi\"\n");
    poser(&chef, &[projet]).await;
}

#[tokio::test]
async fn a_project_quota_above_its_team_is_refused() {
    let (_env, c) = avec("memory = \"2Gi\"").await;
    let projet = |m: &str| namespace("b", "site", &format!("[quota]\nmemory = \"{m}\"\n"));
    let (s, v) = apply(&c, "x.toml", &projet("3Gi")).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0836"), "{v}");
    let (s, v) = dossier(&c, &[projet("3Gi")], &["prendre"]).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0836"), "{v}");
    // Dans un dossier, celui de l'équipe envoyé avec lui compte.
    let ensemble = [projet("3Gi"), equipe("memory = \"3Gi\"")];
    assert_eq!(dossier(&c, &ensemble, &["prendre", "essai"]).await.0, 200);
    // Le quota de l'équipe baissé après : le même fichier passe encore.
    poser(
        &c,
        &[projet("2Gi"), equipe("memory = \"1Gi\""), projet("2Gi")],
    )
    .await;
}

#[tokio::test]
async fn the_message_does_not_name_services_the_caller_cannot_read() {
    let (env, c) = avec("memory = \"2Gi\"").await;
    let cache = service_toml("b/prive", "confidentiel").replace("64Mi", "2Gi");
    poser(&c, &[cache]).await;
    let membre = env.as_identity(member("b/site")).await;
    let (s, v) = apply(&ApiClient::new(&membre), "x.toml", &service("web", "1Gi")).await;
    assert_eq!(s, 422, "{v}");
    let texte = v.to_string();
    assert!(
        !texte.contains("confidentiel") && !texte.contains("prive"),
        "{texte}"
    );
}

#[tokio::test]
async fn a_team_runs_out_of_dedicated_ports() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let deux = "ports_tcp = 1\n";
    let equipe = namespace("plateforme", "b", deux);
    let projets = [namespace("b", "site", deux), namespace("b", "neuf", deux)];
    poser(&c, &[&[equipe][..], &projets].concat()).await;
    let porte = |ns: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"pg\"\nnamespace = \"b/{ns}\"\n[ecoute]\ntype = \"tls\"\nhote = \"pg.example.org\"\n[vers]\nservice = \"web\"\nport = 5432\n"
        )
    };
    poser(&c, &[porte("site"), porte("site")]).await;
    let (s, v) = apply(&c, "x.toml", &porte("neuf")).await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (422, "R0704"), "{v}");
    assert!(
        texte.contains("de l'équipe `b` dépassés : 1 accordés, 1 déjà pris"),
        "{texte}"
    );
    let (s, v) = dossier(&c, &[porte("neuf")], &[]).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0704"), "{v}");
}

async fn lire(c: &ApiClient, chemin: &str) -> (u16, Value) {
    call(c, "GET", chemin, Value::Null).await
}

#[tokio::test]
async fn a_member_sees_only_its_team() {
    let (env, c) = avec("memory = \"8Gi\"\nprojets = 10").await;
    let suite = [
        namespace("b", "autre", "[quota]\nmemory = \"6Gi\"\n"),
        service("web", "2Gi"),
        service_toml("b/autre", "web").replace("64Mi", "5Gi"),
        namespace("plateforme", "voisin", ""),
        namespace("voisin", "site", ""),
    ];
    poser(&c, &suite).await;
    let (s, v) = lire(&c, "/v1/quota").await;
    assert_eq!(s, 200, "{v}");
    let noms = |v: &Value| -> Vec<String> {
        let e = v["equipes"].as_array().unwrap().iter();
        e.map(|e| e["namespace"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(noms(&v), ["b", "voisin"]);
    let gi = |n: u64| n << 30;
    let b = &v["equipes"][0];
    assert_eq!(b["memoire"], json!({ "promis": gi(7), "accorde": gi(8) }));
    assert_eq!(b["projets"], json!({ "promis": 2, "accorde": 10 }));
    assert_eq!(b["ports"], json!({ "promis": 0, "accorde": 0 }));
    assert_eq!(b["detail"][0]["namespace"], "b/autre");
    assert_eq!(
        b["detail"][0]["memoire"],
        json!({ "promis": gi(5), "accorde": gi(6) })
    );
    assert_eq!(
        b["detail"][1]["memoire"],
        json!({ "promis": gi(2), "accorde": null })
    );
    assert_eq!(v["equipes"][1]["memoire"]["accorde"], Value::Null);

    // Le membre d'un projet voit le total de son équipe, pas les autres projets.
    let membre = ApiClient::new(&env.as_identity(member("b/site")).await);
    let (s, v) = lire(&membre, "/v1/quota").await;
    assert_eq!((s, noms(&v)), (200, vec!["b".to_owned()]), "{v}");
    assert_eq!(v["equipes"][0]["memoire"]["promis"], gi(7));
    assert_eq!(v["equipes"][0]["detail"].as_array().unwrap().len(), 1);
    assert!(!v.to_string().contains("autre"), "{v}");
    for (chemin, attendu) in [
        ("b", 200),
        ("b/site", 200),
        ("b/autre", 404),
        ("voisin", 404),
    ] {
        let (s, v) = lire(&membre, &format!("/v1/quota/{chemin}")).await;
        assert_eq!(s, attendu, "{chemin} {v}");
    }
    let (_, v) = lire(&c, "/v1/quota/b/autre").await;
    assert_eq!(
        v["equipes"][0]["detail"].as_array().unwrap().len(),
        1,
        "{v}"
    );
}

#[tokio::test]
async fn warns_from_90_percent() {
    let (env, c) = avec("memory = \"1000Mi\"").await;
    poser(&c, &[service("web", "899Mi")]).await;
    let (_, v) = lire(&c, "/v1/status").await;
    assert_eq!(v["quotas"], json!([]));
    poser(&c, &[service("web", "900Mi")]).await;
    let (_, v) = lire(&c, "/v1/status").await;
    let mi = |n: u64| n << 20;
    let attendu = json!([{ "namespace": "b", "promis": mi(900), "accorde": mi(1000) }]);
    assert_eq!(v["quotas"], attendu);
    // L'équipe pleine arrête aussi les membres de ses projets.
    let membre = ApiClient::new(&env.as_identity(member("b/site")).await);
    assert_eq!(lire(&membre, "/v1/status").await.1["quotas"], attendu);
    let ailleurs = Identity {
        name: "uid:1001".into(),
        ..member("voisin")
    };
    let ailleurs = ApiClient::new(&env.as_identity(ailleurs).await);
    assert_eq!(lire(&ailleurs, "/v1/status").await.1["quotas"], json!([]));
}

#[tokio::test]
async fn a_quota_below_what_is_promised_warns() {
    let (_env, c) = avec("memory = \"4Gi\"").await;
    poser(&c, &[service("web", "3Gi")]).await;
    let (s, v) = apply(&c, "x.toml", &equipe("memory = \"2Gi\"")).await;
    assert_eq!(s, 200, "{v}");
    let a = v["avertissements"].to_string();
    assert!(
        a.contains("W0834") && a.contains("3 Gio déjà promis pour 2 Gio"),
        "{a}"
    );
    let (_, v) = apply(&c, "x.toml", &equipe("memory = \"3Gi\"")).await;
    assert_eq!(v["avertissements"], json!([]));
}

#[tokio::test]
async fn quotas_above_the_machine_warn_the_admin() {
    let (env, c) = avec("memory = \"6Gi\"").await;
    let autre = |m: &str| {
        let q = format!("[quota]\nmemory = \"{m}\"\n");
        namespace("plateforme", "c", &q)
    };
    env.operator
        .memory
        .store(8 << 30, std::sync::atomic::Ordering::SeqCst);
    let (_, v) = apply(&c, "x.toml", &autre("2Gi")).await;
    assert_eq!(v["avertissements"], json!([]));
    let (s, v) = apply(&c, "x.toml", &autre("3Gi")).await;
    let a = v["avertissements"].to_string();
    assert_eq!(s, 200, "{v}");
    assert!(
        a.contains("W0835") && a.contains("9 Gio") && a.contains("8 Gio"),
        "{a}"
    );
    // Celui d'un projet se prend dans celui de son équipe.
    let projet = namespace("b", "site", "[quota]\nmemory = \"6Gi\"\n");
    let (_, v) = apply(&c, "x.toml", &projet).await;
    assert_eq!(v["avertissements"], json!([]));
    let (_, v) = dossier(&c, &[autre("4Gi")], &["prendre"]).await;
    assert!(v["avertissements"].to_string().contains("W0835"), "{v}");
}

/// Journal qui retient une relance jusqu'au feu vert.
struct Lent {
    vrai: Arc<dyn Trail>,
    arrivee: Arc<Notify>,
    feu: Arc<Notify>,
}

impl Trail for Lent {
    fn record(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async move {
            if e.action == "start" {
                self.arrivee.notify_one();
                self.feu.notified().await;
            }
            self.vrai.record(e).await
        })
    }
    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        self.vrai.commit(e)
    }
    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError> {
        self.vrai.visit(f)
    }
}

/// Un arrêt rend toujours de la mémoire : il n'attend pas les envois en cours,
/// qui peuvent durer quand le cluster n'a plus de maître.
#[tokio::test]
async fn a_stop_never_waits_for_another_order() {
    let (env, c) = avec("memory = \"2Gi\"").await;
    poser(&c, &[service("web", "1Gi"), service("api", "1Gi")]).await;
    let (s, _) = call(&c, "POST", "/v1/stop/b/site/api", json!({})).await;
    assert_eq!(s, 200);
    let (arrivee, feu) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (a, f) = (arrivee.clone(), feu.clone());
    let lent = env.with_trail(|vrai| {
        Arc::new(Lent {
            vrai,
            arrivee: a,
            feu: f,
        })
    });
    let lent = ApiClient::new(&lent.await);
    let relance = tokio::spawn(async move {
        call(&lent, "POST", "/v1/start/b/site/api", json!({}))
            .await
            .0
    });
    arrivee.notified().await;
    let arret = call(&c, "POST", "/v1/stop/b/site/web", json!({}));
    let arret = tokio::time::timeout(Duration::from_secs(5), arret).await;
    feu.notify_one();
    assert_eq!(arret.expect("l'arrêt attend").0, 200);
    assert_eq!(relance.await.unwrap(), 200);
}
