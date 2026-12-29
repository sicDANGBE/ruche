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

fn disque(nom: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"dsm01\"\ndossier = \"/mnt/{nom}\"\nusage = \"sauvegarde\"\n"
    )
}

/// Un service copié vers `vers`.
fn copie(nom: &str, vers: &str) -> String {
    format!(
        "{}[sauvegarde]\nvers = [\"{vers}\"]\nexport = [\"/bin/export\"]\n",
        service_toml("a/x", nom)
    )
}

/// Un dossier ne contourne pas ce que `apply` refuse à un membre.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_changes_no_backup_section_without_a_platform_admin() {
    let env = start(admin(), false).await;
    let root = ApiClient::new(&env.socket);
    let c = ApiClient::new(&env.as_identity(member("a/x")).await);
    let sans = service_toml("a/x", "web");
    let refuse = async |web: &str, cas: &str| {
        let avant = env.state.read().empreinte();
        for options in [&[][..], &["essai"], &["prendre"], &["retirer", "prendre"]] {
            // Le service en cause n'est pas le premier fichier.
            let f = [config("a/x", "un", "1"), web.to_owned()];
            let (s, v) = envoyer(&c, "maison", &f, options).await;
            assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{cas} : {v}");
            assert!(v["aide"].is_string(), "{v}");
        }
        // Sous un autre nom d'ensemble non plus.
        let (s, v) = envoyer(&c, "autre", &[web.to_owned()], &["prendre"]).await;
        assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{cas} : {v}");
        assert_eq!(env.state.read().empreinte(), avant, "{cas}");
    };
    refuse(&copie("web", "coffre"), "neuf").await;
    let un = config("a/x", "un", "1");
    let dossier = |web: &str| [un.clone(), web.to_owned()];
    assert_eq!(envoyer(&c, "maison", &dossier(&sans), &[]).await.0, 200);
    refuse(&copie("web", "coffre"), "ajout").await;
    let avec = copie("web", "coffre");
    assert_eq!(envoyer(&root, "maison", &dossier(&avec), &[]).await.0, 200);
    refuse(&copie("web", "pc"), "changement").await;
    refuse(&sans, "retrait").await;
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    let refus = journal.lines().filter(|l| l.contains("\"refus\""));
    assert_eq!(refus.count(), 4 * 5, "{journal}");

    // Le reste du service lui appartient toujours.
    let plus = dossier(&avec.replace("64Mi", "128Mi"));
    let (s, v) = envoyer(&c, "maison", &plus, &[]).await;
    assert_eq!(
        (s, effets(&v)),
        (200, vec!["inchange un".into(), "change web".into()])
    );
    // Supprimer le service entier reste permis, comme avec `ruche delete`.
    let (s, v) = envoyer(&c, "maison", &[un], &["retirer"]).await;
    assert_eq!(
        (s, effets(&v)),
        (200, vec!["inchange un".into(), "retire web".into()])
    );
}

/// La section était la bonne quand le dossier est parti.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_folder_does_not_undo_a_backup_change() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.as_identity(member("a/x")).await);
    let sans = service_toml("a/x", "web");
    assert_eq!(
        envoyer(&c, "maison", std::slice::from_ref(&sans), &[])
            .await
            .0,
        200
    );
    let gate = env.images.gate.clone().lock_owned().await;
    env.images.submitted.lock().unwrap().clear();
    let plus = [sans.replace("64Mi", "128Mi")];
    let tard = envoyer(&c, "maison", &plus, &[]);
    let change = async {
        while env.images.submitted.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let t = copie("web", "coffre");
        let o = ruche_config::load(std::path::Path::new("t.toml"), &t).unwrap();
        let put = ruche_state::Command::Put(Box::new(o.object));
        env.state.write(put).await.unwrap();
        drop(gate);
    };
    let ((s, v), ()) = tokio::join!(tard, change);
    assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{v}");
    let (_, v) = lu(&c, "service/a/x/web").await;
    assert!(v.to_string().contains("coffre"), "{v}");
}

/// Un disque ne part pas sous un service qui s'y copie, sauf si le même dossier
/// retire aussi la citation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disk_in_use_is_not_removed_with_a_folder() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let un = config("a/x", "un", "1");
    let tout = [un.clone(), disque("coffre"), copie("web", "coffre")];
    assert_eq!(envoyer(&c, "maison", &tout, &[]).await.0, 200);
    // Un service d'un autre dossier compte aussi.
    let ailleurs = [copie("api", "coffre")];
    assert_eq!(envoyer(&c, "jardin", &ailleurs, &[]).await.0, 200);

    let (s, v) = envoyer(&c, "maison", std::slice::from_ref(&un), &["retirer"]).await;
    assert_eq!((s, &v["code"]), (409, &json!("R1708")), "{v}");
    let dit = v.to_string();
    assert!(dit.contains("a/x/api") && !dit.contains("a/x/web"), "{dit}");
    assert_eq!(lu(&c, "service/a/x/web").await.0, 200, "rien n'a changé");

    let ailleurs = [service_toml("a/x", "api")];
    assert_eq!(envoyer(&c, "jardin", &ailleurs, &[]).await.0, 200);
    // La citation part avec le disque.
    let sans = [un.clone(), service_toml("a/x", "web")];
    let (s, v) = envoyer(&c, "maison", &sans, &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(effets(&v), ["inchange un", "change web", "retire coffre"]);
    // Ou le service entier.
    assert_eq!(envoyer(&c, "maison", &tout, &[]).await.0, 200);
    let (s, v) = envoyer(&c, "maison", &[un], &["retirer"]).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(lu(&c, "disque/plateforme/coffre").await.0, 404);
}

/// Ce que `apply` dit des copies, un dossier le dit aussi, sur l'état final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_warns_about_data_without_a_copy() {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let dits = |v: &Value| -> Vec<String> {
        let l = v["avertissements"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"));
        let un = |w: &Value| format!("{} {}", w["code"].as_str().unwrap(), w["fichier"]);
        l.iter().map(un).collect()
    };
    let base = format!(
        "{}[volumes.data]\npath = \"/data\"\n",
        service_toml("a/x", "base")
    );
    let defaut = disque("coffre") + "defaut = true\n";
    let sans = [base.clone()];
    for options in [&["essai"][..], &[]] {
        let (s, v) = envoyer(&c, "maison", &sans, options).await;
        assert_eq!((s, dits(&v)), (200, vec!["W0245 \"1.toml\"".into()]), "{v}");
    }
    // Le disque arrive avec, après le service.
    let avec = [base.clone(), defaut];
    let (s, v) = envoyer(&c, "maison", &avec, &[]).await;
    assert_eq!((s, dits(&v)), (200, vec![]), "{v}");
    // Le service ne change pas, mais ses données n'ont plus où aller.
    let (s, v) = envoyer(&c, "maison", &sans, &["retirer"]).await;
    assert_eq!((s, dits(&v)), (200, vec!["W0245 \"1.toml\"".into()]), "{v}");

    let oubli = format!(
        "{base}[volumes.reste]\npath = \"/reste\"\n[sauvegarde]\nvers = [\"coffre\"]\ndossiers = [\"data\"]\n"
    );
    let (s, v) = envoyer(&c, "maison", &[oubli, disque("coffre")], &[]).await;
    assert_eq!((s, dits(&v)), (200, vec!["W0249 \"1.toml\"".into()]), "{v}");
}

/// Un autre dossier, ou une autre part, arrête les copies des autres machines : c'est dit
/// avant, par `apply` comme par un dossier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_backup_disk_says_it_must_be_confirmed_again() {
    use ruche_lien::{ClePublique, Role};
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let dits = |v: &Value| -> Vec<String> {
        let l = v["avertissements"].as_array().cloned().unwrap_or_default();
        let codes = l.iter().map(|w| w["code"].as_str().unwrap().to_owned());
        codes.collect()
    };
    let part = |n: u8| format!("{}part_max = {n}\n", disque("coffre"));
    assert_eq!(apply(&c, "d.toml", &disque("coffre")).await.0, 200);
    // Seule, la machine n'ouvre rien à personne.
    let (s, v) = apply(&c, "d.toml", &part(40)).await;
    assert_eq!((s, dits(&v)), (200, vec![]), "{v}");

    let k = |n: u8| ClePublique::depuis([n; 32]);
    let mut r = ruche_state::Registre::nouveau("dsm01".parse().unwrap(), k(1), vec![]);
    r.ajouter("pc".parse().unwrap(), k(2), Role::Confiance, vec![]);
    env.state.write(r.ecriture()).await.unwrap();
    // La même, puis 50, qui est la part d'un disque qui n'en dit pas.
    for (toml, attendu) in [
        (part(40), vec![]),
        (part(50), vec!["W0250"]),
        (disque("coffre"), vec![]),
        (disque("coffre").replace("/mnt/", "/srv/"), vec!["W0250"]),
        (part(60).replace("/mnt/", "/srv/"), vec!["W0250"]),
        (
            part(60).replace("/mnt/", "/srv/") + "defaut = true\n",
            vec![],
        ),
    ] {
        let (s, v) = apply(&c, "d.toml", &toml).await;
        assert_eq!(
            (s, dits(&v)),
            (200, attendu.iter().map(ToString::to_string).collect()),
            "{toml}{v}"
        );
    }
    let (s, v) = envoyer(&c, "maison", &[disque("coffre")], &["prendre", "essai"]).await;
    assert_eq!((s, dits(&v)), (200, vec!["W0250".to_owned()]), "{v}");
    let dit = v["avertissements"][0].to_string();
    assert!(
        dit.contains("sudo ruche disque accepter coffre") && dit.contains("dsm01"),
        "{dit}"
    );
}
