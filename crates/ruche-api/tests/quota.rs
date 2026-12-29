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
    poser(&c, &[equipe("cpu = \"2\"\ndebit_disque = \"50Mi\"")]).await;
    let cpu = |n: &str| namespace("b", "site", &format!("[quota]\ncpu = \"{n}\"\n"));
    let (_, v) = apply(&c, "x.toml", &cpu("2500m")).await;
    let (code, texte) = refus(&v);
    assert_eq!(code, "R0836");
    assert!(texte.contains("2,5 cœurs pour 2 cœurs"), "{texte}");
    poser(&c, &[cpu("500m")]).await;
    let (_, v) = lire(&c, "/v1/quota/b").await;
    let b = &v["equipes"][0];
    assert_eq!(b["processeur"]["accorde"], 2000, "{b}");
    assert_eq!(b["debit_disque"]["accorde"], 50 << 20, "{b}");
    assert_eq!(b["detail"][0]["processeur"]["accorde"], 500, "{b}");
    poser(&c, &[equipe("memory = \"2Gi\"")]).await;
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
    let attendu = json!([{ "namespace": "b", "ressource": "mémoire", "promis": mi(900), "accorde": mi(1000) }]);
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

fn avec_volume(nom: &str, volume: &str, taille: Option<&str>) -> String {
    let size = taille.map_or(String::new(), |t| format!("size = \"{t}\"\n"));
    let s = service_toml("b/site", nom);
    format!("{s}[volumes.{volume}]\npath = \"/d\"\n{size}")
}

async fn supprimer(c: &ApiClient, nom: &str) {
    let (s, v) = call(
        c,
        "DELETE",
        &format!("/v1/objects/service/b/site/{nom}"),
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
}

async fn disque(c: &ApiClient) -> u64 {
    let (_, v) = lire(c, "/v1/quota/b").await;
    v["equipes"][0]["disque"]["promis"].as_u64().unwrap() >> 30
}

#[tokio::test]
async fn deleting_a_service_keeps_counting_its_volume() {
    // Compté même sans quota : la limite peut venir plus tard.
    let (_env, c) = avec("memory = \"8Gi\"").await;
    poser(&c, &[avec_volume("base", "data", Some("5Gi"))]).await;
    supprimer(&c, "base").await;
    assert_eq!(disque(&c).await, 5);
    poser(&c, &[equipe("disque = \"8Gi\"")]).await;
    let (s, v) = apply(&c, "x.toml", &avec_volume("autre", "data", Some("4Gi"))).await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (422, "R0834"), "{v}");
    assert!(
        texte.contains("8 Gio accordés, 5 Gio déjà promis, 4 Gio de plus"),
        "{texte}"
    );
    // Revenu, il ne compte pas deux fois.
    poser(&c, &[avec_volume("base", "data", Some("6Gi"))]).await;
    assert_eq!(disque(&c).await, 6);
}

#[tokio::test]
async fn renaming_a_volume_leaves_the_old_one() {
    for limite in ["memory = \"8Gi\"", "disque = \"20Gi\""] {
        let (_env, c) = avec(limite).await;
        poser(&c, &[avec_volume("base", "un", Some("5Gi"))]).await;
        poser(&c, &[avec_volume("base", "deux", Some("5Gi"))]).await;
        assert_eq!(disque(&c).await, 10, "{limite}");
    }
    // Sans aucun quota, c'est noté aussi.
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let espaces = [namespace("plateforme", "b", ""), namespace("b", "site", "")];
    poser(&c, &espaces).await;
    poser(&c, &[avec_volume("base", "un", Some("5Gi"))]).await;
    poser(&c, &[avec_volume("base", "deux", Some("5Gi"))]).await;
    assert_eq!(disque(&c).await, 10);
}

#[tokio::test]
async fn create_and_delete_in_a_loop_hits_the_quota() {
    let (_env, c) = avec("disque = \"3Gi\"").await;
    for n in 0..3 {
        poser(&c, &[avec_volume(&format!("s{n}"), "data", Some("1Gi"))]).await;
        supprimer(&c, &format!("s{n}")).await;
    }
    let (s, v) = apply(&c, "x.toml", &avec_volume("s3", "data", Some("1Gi"))).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0834"), "{v}");
}

#[tokio::test]
async fn a_removed_set_leaves_its_volumes() {
    let (_env, c) = avec("disque = \"8Gi\"").await;
    let (base, autre) = (
        avec_volume("base", "data", Some("5Gi")),
        avec_volume("autre", "data", Some("4Gi")),
    );
    let (s, v) = dossier(&c, std::slice::from_ref(&base), &[]).await;
    assert_eq!(s, 200, "{v}");
    // Remplacer l'un par l'autre ne libère rien : les données restent.
    let (s, v) = dossier(&c, &[autre], &["retirer"]).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0834"), "{v}");
    let (s, v) = dossier(&c, &[service("web", "64Mi")], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(disque(&c).await, 5);
}

#[tokio::test]
async fn size_is_required_under_a_disk_quota() {
    let (_env, c) = avec("disque = \"8Gi\"").await;
    let nu = avec_volume("base", "data", None);
    let (s, v) = apply(&c, "x.toml", &nu).await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (422, "R0835"), "{v}");
    assert!(
        texte.contains("size = ") && texte.contains("[volumes.data]"),
        "{texte}"
    );
    let (s, v) = dossier(&c, &[nu], &[]).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0835"), "{v}");
}

#[tokio::test]
async fn existing_volume_without_size_keeps_running_and_is_shown() {
    let (env, c) = avec("memory = \"8Gi\"").await;
    let nu = avec_volume("base", "data", None);
    poser(&c, &[nu.clone(), equipe("disque = \"8Gi\"")]).await;
    let (_, v) = lire(&c, "/v1/quota").await;
    assert_eq!(v["equipes"][0]["non_comptes"], json!(["b/site/base/data"]));
    let ailleurs = ApiClient::new(&env.as_identity(member("b/autre")).await);
    poser(&c, &[namespace("b", "autre", "")]).await;
    let (_, v) = lire(&ailleurs, "/v1/quota").await;
    assert_eq!(v["equipes"][0]["non_comptes"], json!([]));
    // Le même fichier, renvoyé tel quel, passe ; changé, il lui faut `size`.
    poser(&c, std::slice::from_ref(&nu)).await;
    let (s, v) = apply(&c, "x.toml", &nu.replace("64Mi", "65Mi")).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0835"), "{v}");
}

#[tokio::test]
async fn growing_a_volume_over_quota_is_refused() {
    let (_env, c) = avec("disque = \"8Gi\"").await;
    let base = |t: &str| avec_volume("base", "data", Some(t));
    poser(&c, &[base("8Gi")]).await;
    let (s, v) = apply(&c, "x.toml", &base("9Gi")).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0834"), "{v}");
    // Le quota baisse : réduire passe toujours, même au-dessus.
    poser(&c, &[equipe("disque = \"4Gi\""), base("6Gi")]).await;
    // Arrêté, il garde son disque.
    let (s, _) = call(&c, "POST", "/v1/stop/b/site/base", json!({})).await;
    assert_eq!(s, 200);
    assert_eq!(disque(&c).await, 6);
}

#[tokio::test]
async fn quotas_above_the_disk_warn_the_admin() {
    let (env, c) = avec("memory = \"6Gi\"").await;
    env.operator
        .disque
        .store(100 << 30, std::sync::atomic::Ordering::SeqCst);
    let (_, v) = apply(&c, "x.toml", &equipe("disque = \"100Gi\"")).await;
    assert_eq!(v["avertissements"], json!([]));
    let (_, v) = apply(&c, "x.toml", &equipe("disque = \"101Gi\"")).await;
    let a = v["avertissements"].to_string();
    assert!(
        a.contains("W0835") && a.contains("101 Gio, pour 100 Gio de disque"),
        "{a}"
    );
    // Celui d'un projet reste sous celui de son équipe.
    let projet = namespace("b", "site", "[quota]\ndisque = \"102Gi\"\n");
    let (_, v) = apply(&c, "x.toml", &projet).await;
    let (code, texte) = refus(&v);
    assert!(code == "R0836" && texte.contains("`disque`"), "{texte}");
}

/// Un volume laissé par `vieux`, et un service `base` qui garde le sien.
async fn avec_un_reste() -> (Env, ApiClient) {
    let (env, c) = avec("disque = \"10Gi\"").await;
    let volumes = ["vieux", "base"].map(|s| avec_volume(s, "data", Some("5Gi")));
    poser(&c, &volumes).await;
    let (s, v) = call(
        &c,
        "DELETE",
        "/v1/objects/service/b/site/vieux",
        Value::Null,
    )
    .await;
    assert_eq!((s, &v["volumes"]), (200, &json!(["data"])));
    (env, c)
}

async fn effacer(c: &ApiClient, service: &str) -> (u16, Value) {
    let chemin = format!("/v1/volumes/b/site/{service}/data");
    call(c, "DELETE", &chemin, Value::Null).await
}

#[tokio::test]
async fn a_leftover_is_listed_then_deleted() {
    let (env, c) = avec_un_reste().await;
    let (_, v) = lire(&c, "/v1/volumes/b").await;
    let v = v["volumes"].as_array().unwrap();
    assert_eq!(v.len(), 2);
    assert!(
        v[0]["service"] == "base" && v[0]["laisse"].is_null(),
        "{v:?}"
    );
    assert!(
        v[1]["service"] == "vieux" && v[1]["laisse"].is_u64(),
        "{v:?}"
    );
    assert_eq!(v[1]["taille"], 5u64 << 30);
    assert_eq!(disque(&c).await, 10);
    let (s, v) = effacer(&c, "vieux").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(*env.operator.effaces.lock().unwrap(), ["b/site/vieux/data"]);
    assert_eq!(disque(&c).await, 5);
    let (s, v) = effacer(&c, "vieux").await;
    assert_eq!((s, refus(&v).0.as_str()), (404, "R0839"));
}

#[tokio::test]
async fn a_declared_volume_is_never_deleted() {
    let (env, c) = avec_un_reste().await;
    call(&c, "POST", "/v1/stop/b/site/base", json!({})).await;
    let (s, v) = effacer(&c, "base").await;
    assert_eq!((s, refus(&v).0.as_str()), (409, "R0837"), "{v}");
    // Revenu, le service retrouve ses données.
    poser(&c, &[avec_volume("vieux", "data", Some("5Gi"))]).await;
    let (s, v) = effacer(&c, "vieux").await;
    assert_eq!((s, refus(&v).0.as_str()), (409, "R0837"), "{v}");
    assert!(env.operator.effaces.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stranger_neither_sees_nor_deletes_them() {
    let (env, c) = avec_un_reste().await;
    let voisin = ApiClient::new(&env.as_identity(member("b/autre")).await);
    let (_, v) = lire(&voisin, "/v1/volumes").await;
    assert_eq!(v["volumes"], json!([]));
    assert_eq!(effacer(&voisin, "vieux").await.0, 403);
    assert!(env.operator.effaces.lock().unwrap().is_empty());
    let mut membre = member("b/site");
    membre.name = "uid:1001".into();
    let membre = ApiClient::new(&env.as_identity(membre).await);
    let (_, v) = lire(&membre, "/v1/volumes").await;
    assert_eq!(v["volumes"].as_array().unwrap().len(), 2);
    assert_eq!(effacer(&membre, "vieux").await.0, 200);
    assert_eq!(disque(&c).await, 5);
}

#[tokio::test]
async fn a_volume_being_deleted_is_not_taken_back() {
    let (env, c) = avec_un_reste().await;
    let vieux = avec_volume("vieux", "data", Some("5Gi"));
    // Résultat inconnu : la même commande doit le confirmer.
    *env.operator.refus.lock().unwrap() = Some("R0842");
    let (s, v) = effacer(&c, "vieux").await;
    assert_eq!((s, refus(&v).0.as_str()), (409, "R0842"), "{v}");
    let (_, v) = lire(&c, "/v1/volumes").await;
    assert_eq!(v["volumes"][1]["effacement"], true);
    // Avec ou sans quota, seul ou dans un dossier.
    for q in ["disque = \"10Gi\"", "projets = 3"] {
        poser(&c, &[equipe(q)]).await;
        let (s, v) = apply(&c, "x.toml", &vieux).await;
        let (code, texte) = refus(&v);
        assert_eq!((s, code.as_str()), (422, "R0841"), "{v}");
        assert!(texte.contains("ruche volume delete vieux/data"), "{texte}");
        let (s, v) = dossier(&c, std::slice::from_ref(&vieux), &[]).await;
        assert_eq!((s, refus(&v).0.as_str()), (422, "R0841"), "{v}");
    }
    // Refusé pour de bon : le service peut revenir avec ses données.
    *env.operator.refus.lock().unwrap() = Some("R0837");
    assert_eq!(effacer(&c, "vieux").await.0, 409);
    poser(&c, &[vieux]).await;
    assert!(env.operator.effaces.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_size_below_what_is_used_is_refused() {
    let (env, c) = avec("disque = \"8Gi\"").await;
    let base = |t: &str| avec_volume("base", "data", Some(t));
    poser(&c, &[base("8Gi")]).await;
    let occupe = std::collections::BTreeMap::from([("b/site/base/data".to_owned(), 7u64 << 30)]);
    *env.operator.places.lock().unwrap() = occupe;
    let (s, v) = apply(&c, "x.toml", &base("1Mi")).await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (422, "R0843"), "{v}");
    assert!(texte.contains("occupe déjà 7 Gio"), "{texte}");
    let (s, v) = dossier(&c, &[base("1Mi")], &["prendre"]).await;
    assert_eq!((s, refus(&v).0.as_str()), (422, "R0843"), "{v}");
    poser(&c, &[base("7Gi")]).await;
    // Ni en supprimant le service pour le refaire plus petit.
    call(&c, "DELETE", "/v1/objects/service/b/site/base", Value::Null).await;
    assert_eq!(apply(&c, "x.toml", &base("1Mi")).await.0, 422);
}

#[tokio::test]
async fn a_namespace_keeps_its_name_while_data_remains() {
    let (_env, c) = avec_un_reste().await;
    call(&c, "DELETE", "/v1/objects/service/b/site/base", Value::Null).await;
    let supprimer = || call(&c, "DELETE", "/v1/objects/namespace/b/site", Value::Null);
    let (s, v) = supprimer().await;
    let (code, texte) = refus(&v);
    assert_eq!((s, code.as_str()), (409, "R0824"), "{v}");
    assert!(texte.contains("volume/b/site/vieux/data"), "{texte}");
    assert!(texte.contains("ruche volume delete"), "{texte}");
    for s in ["base", "vieux"] {
        assert_eq!(effacer(&c, s).await.0, 200);
    }
    assert_eq!(supprimer().await.0, 200);
}
