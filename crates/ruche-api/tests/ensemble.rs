//! `POST /v1/ensemble` : tout un dossier, ou rien.
mod common;

use common::*;
use ruche_api::ApiClient;
use serde_json::{Value, json};

fn config(ns: &str, nom: &str, valeur: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"config\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\n[valeurs]\nA = \"{valeur}\"\n"
    )
}

fn secret(nom: &str, reste: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{nom}\"\nnamespace = \"a/x\"\n{reste}\n"
    )
}

/// Envoie `fichiers` dans l'ensemble `nom` ; `options` : `retirer`, `prendre`
/// ou `essai`.
async fn envoyer(c: &ApiClient, nom: &str, fichiers: &[String], options: &[&str]) -> (u16, Value) {
    let fichiers = fichiers.iter().enumerate();
    let fichiers = fichiers.map(|(i, t)| json!({ "nom": format!("{}.toml", i + 1), "texte": t }));
    let mut v = json!({ "nom": nom, "fichiers": fichiers.collect::<Vec<_>>() });
    for o in options {
        v[*o] = json!(true);
    }
    let corps = Some(v.to_string().into_bytes());
    let (s, b) = c.request("POST", "/v1/ensemble", corps, &[]).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap())
}

/// `action nom`, dans l'ordre de la réponse.
fn effets(v: &Value) -> Vec<String> {
    let objets = v["objets"].as_array().unwrap_or_else(|| panic!("{v}"));
    let un = |o: &Value| {
        let nom = o["key"].as_str().unwrap().rsplit('/').next().unwrap();
        format!("{} {nom}", o["action"].as_str().unwrap())
    };
    objets.iter().map(un).collect()
}

fn codes(v: &Value) -> Vec<&str> {
    let d = v["diagnostics"].as_array().unwrap_or_else(|| panic!("{v}"));
    d.iter().map(|d| d["code"].as_str().unwrap()).collect()
}

async fn lu(c: &ApiClient, chemin: &str) -> (u16, Value) {
    let chemin = format!("/v1/objects/{chemin}");
    let (s, b) = c.request("GET", &chemin, None, &[]).await.unwrap();
    (s, serde_json::from_slice(&b).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_the_fifth_file_changes_nothing() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let mut f: Vec<String> = (1..5)
        .map(|i| config("a/x", &format!("c{i}"), "1"))
        .collect();
    f.push(config("a/x", "c5", "1").replace("valeurs", "valeures"));
    f.push(service_toml("a/x", "web").replace("memory", "memroy"));
    let (s, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!(s, 422, "{v}");
    let rendus: Vec<&str> = v["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["fichier"].as_str().unwrap())
        .collect();
    assert!(
        rendus.contains(&"5.toml") && rendus.contains(&"6.toml"),
        "les deux erreurs d'un coup : {rendus:?}"
    );
    assert_eq!(env.state.read().revision(), 0);

    // Refusé par l'état et non à la lecture : pareil.
    f.truncate(4);
    f.push(service_toml("a/x", "refuse"));
    let (s, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0701"]));
    assert_eq!(env.state.read().revision(), 0);

    // Et par l'image.
    *env.images.refusal.lock().unwrap() = Some(ruche_config::Diagnostic::error("R0811", "non"));
    f[4] = service_toml("a/x", "web");
    let (s, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0811"]));
    assert_eq!(env.state.read().revision(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_is_written_shown_and_cleaned() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let f = [
        config("a/x", "un", "1"),
        config("a/x", "deux", "1"),
        secret("pg", "generer = 16"),
    ];
    let (s, v) = envoyer(&c, "maison", &f, &["essai"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(effets(&v), ["cree un", "cree deux", "cree pg"]);
    assert_eq!(env.state.read().revision(), 0, "un essai n'écrit rien");
    let (s, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!(
        (s, &v["revision"]),
        (200, &json!(1)),
        "une seule révision : {v}"
    );
    assert_eq!(lu(&c, "config/a/x/un").await.1["ensemble"], "maison");

    // Le même dossier ne réécrit rien, pas même le secret généré.
    let (_, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!(effets(&v), ["inchange un", "inchange deux", "inchange pg"]);
    assert_eq!(env.state.read().revision(), 1);

    // Un objet absent du dossier est signalé et reste, sauf demande.
    let f = [config("a/x", "un", "2")];
    let (_, v) = envoyer(&c, "maison", &f, &[]).await;
    assert_eq!(effets(&v), ["change un", "en-trop pg", "en-trop deux"]);
    assert_eq!(lu(&c, "config/a/x/deux").await.0, 200);
    let (_, v) = envoyer(&c, "maison", &f, &["retirer", "essai"]).await;
    assert_eq!(effets(&v), ["inchange un", "retire pg", "retire deux"]);
    assert_eq!(lu(&c, "config/a/x/deux").await.0, 200);
    let (s, v) = envoyer(&c, "maison", &f, &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(lu(&c, "config/a/x/deux").await.0, 404);
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    assert_eq!(journal.matches("\"delete\"").count(), 2, "{journal}");

    // Un dossier vide ne vide pas l'ensemble.
    let (s, v) = envoyer(&c, "maison", &[], &["retirer"]).await;
    assert_eq!((s, &v["code"]), (422, &json!("R0827")));
    assert_eq!(lu(&c, "config/a/x/un").await.0, 200);

    let double = [config("a/x", "un", "1"), config("a/x", "un", "2")];
    let (_, v) = envoyer(&c, "maison", &double, &[]).await;
    assert_eq!(codes(&v), ["R0828"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_object_is_not_taken_from_another_set() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let un = |v: &str| config("a/x", "un", v);
    assert_eq!(envoyer(&c, "maison", &[un("1")], &[]).await.0, 200);

    // Même identique : deux dossiers ne tiennent pas le même objet.
    let (s, v) = envoyer(&c, "jardin", &[un("1")], &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0826"]));
    let (s, v) = apply(&c, "un.toml", &un("2")).await;
    assert_eq!((s, &v["code"]), (409, &json!("R0826")));
    assert_eq!(env.state.read().revision(), 1);

    let (s, v) = envoyer(&c, "jardin", &[un("1")], &["prendre"]).await;
    assert_eq!((s, &v["objets"][0]["de"]), (200, &json!("maison")), "{v}");
    assert_eq!(lu(&c, "config/a/x/un").await.1["ensemble"], "jardin");
    assert!(
        std::fs::read_to_string(&env.audit)
            .unwrap()
            .contains("\"prendre\"")
    );

    let corps = Some(un("2").into_bytes());
    let r = c.request("POST", "/v1/apply?prendre=1", corps, &[]).await;
    assert_eq!(r.unwrap().0, 200);
    assert_eq!(lu(&c, "config/a/x/un").await.1["ensemble"], Value::Null);

    // Sans ensemble : repris s'il est identique, demandé s'il diffère.
    let (s, v) = envoyer(&c, "maison", &[un("3")], &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0826"]));
    let (s, v) = envoyer(&c, "maison", &[un("2")], &[]).await;
    assert_eq!((s, effets(&v)), (200, vec!["inchange un".to_owned()]));
    assert_eq!(lu(&c, "config/a/x/un").await.1["ensemble"], "maison");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sends_at_once_do_not_mix() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let dossier =
        |v: &str| -> Vec<String> { (0..8).map(|i| config("a/x", &format!("c{i}"), v)).collect() };
    for tour in 0..10 {
        let (a, b) = (format!("a{tour}"), format!("b{tour}"));
        let (fa, fb) = (dossier(&a), dossier(&b));
        let (ra, rb) = tokio::join!(
            envoyer(&c, "maison", &fa, &[]),
            envoyer(&c, "maison", &fb, &[])
        );
        assert_eq!((ra.0, rb.0), (200, 200), "{ra:?} {rb:?}");
        let etat = env.state.read();
        let vus = etat.list(ruche_config::Kind::Config, None).into_iter();
        let vus: std::collections::BTreeSet<String> = vus
            .map(|v| match &v.value {
                ruche_config::Object::Config(c) => c.values["A"].clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(vus.len(), 1, "mélangés : {vus:?}");
    }
}

/// Un nom d'ensemble ne donne ni accès ni information sur ce qu'il contient.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_asks_for_every_right_it_uses() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let f = [config("a/x", "un", "1"), config("b/y", "intime", "1")];
    assert_eq!(envoyer(&c, "maison", &f, &[]).await.0, 200);

    let bob = ApiClient::new(&env.as_identity(member("a/x")).await);
    let (s, v) = envoyer(&bob, "autre", &f, &["prendre"]).await;
    assert_eq!(s, 403, "{v}");
    for options in [&[][..], &["essai"], &["retirer"]] {
        let (s, v) = envoyer(&bob, "maison", &f[..1], options).await;
        assert_eq!(s, 403, "{v}");
        assert!(!v.to_string().contains("intime"), "{v}");
    }
    assert_eq!(env.state.read().revision(), 1);
    let (s, v) = envoyer(&bob, "bob", &[config("a/x", "deux", "1")], &[]).await;
    assert_eq!(s, 200, "{v}");
}

/// Un retrait suit les mêmes règles que `ruche delete`, sur l'état final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removal_looks_at_the_final_state() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let ns = "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"b\"\nnamespace = \"plateforme\"\n"
        .to_owned();
    let web = format!(
        "{}[configs]\nreglages = \"/etc/web\"\n",
        service_toml("b", "web")
    );
    // L'ordre des fichiers ne compte pas.
    let tout = [
        web.clone(),
        config("b", "reglages", "1"),
        config("a/x", "un", "1"),
        ns.clone(),
    ];
    let (s, v) = envoyer(&c, "maison", &tout, &[]).await;
    assert_eq!(s, 200, "{v}");

    let sans_config = [web, tout[2].clone(), ns];
    let (s, v) = envoyer(&c, "maison", &sans_config, &["retirer"]).await;
    assert_eq!((s, &v["code"]), (409, &json!("R0825")), "{v}");

    // Un objet hors de l'ensemble garde son namespace.
    apply(&c, "z.toml", &config("b", "z", "1")).await;
    let (s, v) = envoyer(&c, "maison", &tout[2..3], &["retirer"]).await;
    assert_eq!((s, &v["code"]), (409, &json!("R0824")), "{v}");
    let r = c
        .request("DELETE", "/v1/objects/config/b/z", None, &[])
        .await;
    assert_eq!(r.unwrap().0, 200);
    let (s, v) = envoyer(&c, "maison", &tout[2..3], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(lu(&c, "namespace/plateforme/b").await.0, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_person_leaves_no_right_behind() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let alice = "api = \"ruche/v1\"\nkind = \"personne\"\nname = \"alice\"\nnamespace = \"plateforme\"\nuid = 1001\n".to_owned();
    let f = [alice, config("a/x", "un", "1")];
    assert_eq!(envoyer(&c, "maison", &f, &[]).await.0, 200);
    let (s, v) = apply(&c, "d.toml", &droit("a", "\"admin\"")).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = envoyer(&c, "maison", &f[1..], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        effets(&v),
        ["inchange un", "retire alice", "retire alice-x"]
    );
    assert_eq!(lu(&c, "droit/a/alice-x").await.0, 404);
}

/// Une tâche et un service du même nom : refusés ensemble, admis si l'un
/// remplace l'autre.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_may_replace_a_service_but_not_stand_beside_it() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (service, tache) = (service_toml("a/x", "nuit"), tache_toml("nuit"));
    let deux = [service.clone(), tache.clone()];
    let (s, v) = envoyer(&c, "nuit", &deux, &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0833"; 2]), "{v}");
    let (s, v) = envoyer(&c, "nuit", &[service], &[]).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = envoyer(&c, "nuit", std::slice::from_ref(&tache), &[]).await;
    assert_eq!((s, codes(&v)), (422, vec!["R0833"]), "{v}");
    let (s, v) = envoyer(&c, "nuit", &[tache], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(lu(&c, "service/a/x/nuit").await.0, 404);
    assert_eq!(lu(&c, "tache/a/x/nuit").await.0, 200);
}
