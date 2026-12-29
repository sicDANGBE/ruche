//! `ruche restaurer` et la lecture des copies à travers l'API : qui, l'accord, et
//! ce qu'il en reste.
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use ruche_api::{ApiClient, SessionStream};
use ruche_authz::Identity;
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const RESTAURER: &str = "/v1/restaurer/maison/site";
const LISTER: &str = "/v1/sauvegarde/copies/maison/site";

async fn setup() -> (Env, ApiClient) {
    let env = start(admin(), false).await;
    let c = ApiClient::new(&env.socket);
    let (s, v) = apply(&c, "site.toml", &service_toml("maison", "site")).await;
    assert_eq!(s, 200, "{v}");
    (env, c)
}

fn audit(env: &Env) -> Vec<Value> {
    let raw = std::fs::read_to_string(&env.audit).unwrap();
    let lignes = raw.lines().map(|l| {
        let v: Value = serde_json::from_str(l).unwrap();
        match v["entry"].is_object() {
            true => v["entry"].clone(),
            false => v,
        }
    });
    lignes
        .filter(|v| v["action"].as_str().unwrap_or("").contains("restaur"))
        .collect()
}

/// Attend que ces actions soient inscrites, dans cet ordre.
async fn inscrites(env: &Env, voulues: &[(&str, &str)]) -> Vec<Value> {
    let mut vues = vec![];
    for _ in 0..500 {
        vues = audit(env);
        if vues.len() >= voulues.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let paires: Vec<_> = vues
        .iter()
        .map(|v| {
            (
                v["action"].as_str().unwrap(),
                v["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(paires, voulues, "{vues:?}");
    vues
}

fn demandes(env: &Env) -> Vec<String> {
    env.copies.0.lock().unwrap().clone()
}

async fn trame(io: &mut SessionStream, d: &mut Decodeur) -> Trame {
    let mut buf = [0u8; 4096];
    loop {
        match d.suivante().unwrap() {
            Some(Trame::Avis(a)) if a.is_empty() => {}
            Some(t) => return t,
            None => {
                let n = io.read(&mut buf).await.unwrap();
                assert!(n > 0, "coupé");
                d.push(&buf[..n]);
            }
        }
    }
}

fn objet(t: &Trame) -> Value {
    match t {
        Trame::Donnees(b) => serde_json::from_slice(b).unwrap(),
        t => panic!("{t:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_is_written_before_it_starts_and_before_it_swaps() {
    let (env, c) = setup().await;
    let corps = json!({ "copie": "ab12", "depuis": "coffre", "avant": 1_766_000_000 });
    let mut io = c.session(RESTAURER, &corps).await.unwrap().unwrap();
    let mut d = Decodeur::default();
    assert_eq!(
        objet(&trame(&mut io, &mut d).await)["proposition"],
        "restaurer"
    );
    let debut = inscrites(&env, &[("restaurer", "ok")]).await;
    assert_eq!(debut[0]["target"], "service/maison/site");
    assert_eq!(
        debut[0]["details"],
        json!({ "copie": "ab12", "depuis": "coffre", "annuler": false, "renoncer": false, "avant": 1_766_000_000 })
    );

    io.write_all(&encode(&Trame::Ligne("oui".into())))
        .await
        .unwrap();
    assert_eq!(objet(&trame(&mut io, &mut d).await)["fait"], "restauré");
    let fin = trame(&mut io, &mut d).await;
    assert!(matches!(fin, Trame::Cloture { code: 0, .. }), "{fin:?}");
    let tout = inscrites(
        &env,
        &[
            ("restaurer", "ok"),
            ("restaurer-accord", "ok"),
            ("restaurer-fin", "ok"),
        ],
    )
    .await;
    assert_eq!(
        tout[1]["details"],
        json!({ "copie": "abcd", "disque": "coffre", "complet": false, "manquants": 2 })
    );
    assert_eq!(
        demandes(&env),
        [
            "restaurer service/maison/site Some(\"ab12\") Some(\"coffre\") false",
            "reçu Some(Ligne(\"oui\"))"
        ]
    );
    // Aucun nom de fichier dans l'audit, qui ne s'efface pas.
    assert!(!format!("{tout:?}").contains("confidentiel"), "{tout:?}");
}

/// Ctrl-C, poste parti, droit retiré ou audit en panne avant l'accord : rien n'est
/// échangé, et la fin est inscrite quand elle peut l'être.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_client_or_right_is_a_refusal() {
    let (env, c) = setup().await;
    let mut io = c.session(RESTAURER, &json!({})).await.unwrap().unwrap();
    let mut d = Decodeur::default();
    trame(&mut io, &mut d).await;
    io.write_all(&encode(&Trame::Interruption)).await.unwrap();
    assert_eq!(objet(&trame(&mut io, &mut d).await)["code"], "R1730");
    let fin = [("restaurer", "ok"), ("restaurer-fin", "erreur")];
    let vues = inscrites(&env, &fin).await;
    assert_eq!(vues[1]["details"]["code"], "R1730");
    assert!(!format!("{vues:?}").contains("confidentiel"), "{vues:?}");

    let mut io = c.session(RESTAURER, &json!({})).await.unwrap().unwrap();
    trame(&mut io, &mut Decodeur::default()).await;
    drop(io);
    inscrites(&env, &[fin, fin].concat()).await;
    assert!(!format!("{:?}", demandes(&env)).contains("oui"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reader_role_is_refused() {
    let (env, _) = setup().await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    let lecteur = env.as_identity(Identity::default()).await;
    let membre = env.as_identity(member("maison")).await;
    for (socket, statut) in [(&lecteur, 403), (&membre, 403), (&casse, 503)] {
        let c = ApiClient::new(socket);
        let r = c.session(RESTAURER, &json!({})).await.unwrap();
        assert_eq!(r.err().unwrap().0, statut);
        let (s, _) = c.request("GET", LISTER, None, &[]).await.unwrap();
        assert!(s == statut || s == 200 && statut == 503, "{s}");
    }
    let refus = audit(&env);
    assert_eq!(refus.len(), 2, "{refus:?}");
    assert!(refus.iter().all(|v| v["outcome"] == "refus"), "{refus:?}");
    assert!(!format!("{:?}", demandes(&env)).contains("restaurer"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_service_or_field_is_refused() {
    let (env, c) = setup().await;
    for (chemin, corps, statut) in [
        ("/v1/restaurer/maison/absent", json!({}), 404),
        (RESTAURER, json!({ "vers": "ailleurs" }), 400),
        (RESTAURER, json!({ "copie": "pas-un-numero" }), 400),
        (RESTAURER, json!({ "annuler": true, "copie": "ab" }), 400),
        (RESTAURER, json!({ "renoncer": true, "copie": "ab" }), 400),
        (RESTAURER, json!({ "renoncer": true, "annuler": true }), 400),
    ] {
        let r = c.session(chemin, &corps).await.unwrap();
        assert_eq!(r.err().unwrap().0, statut, "{chemin} {corps}");
    }
    let (s, _) = c
        .request("POST", RESTAURER, Some(b"{}".to_vec()), &[])
        .await
        .unwrap();
    assert_eq!(s, 426);
    assert!(demandes(&env).is_empty());
}

/// Le tableau suit le droit de lecture ; l'état de Ruche, l'administrateur.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn table_shows_only_what_one_may_read() {
    let (env, c) = setup().await;
    let lire = async |c: &ApiClient| {
        let (s, b) = c.request("GET", "/v1/sauvegarde", None, &[]).await.unwrap();
        assert_eq!(s, 200);
        let v: Value = serde_json::from_slice(&b).unwrap();
        let l = v["services"].as_array().unwrap().clone();
        l.iter()
            .map(|l| l["service"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        lire(&c).await,
        ["ruche/machine", "maison/site", "voisin/site"]
    );
    let membre = ApiClient::new(&env.as_identity(member("maison")).await);
    assert_eq!(lire(&membre).await, ["maison/site"]);
    // Les noms des fichiers qui manquent : à qui peut lister les copies.
    for (c, voit) in [(&c, true), (&membre, false)] {
        let (_, b) = c.request("GET", "/v1/sauvegarde", None, &[]).await.unwrap();
        let dit = String::from_utf8(b.to_vec()).unwrap();
        assert!(dit.contains("\"total\":1"), "{dit}");
        assert_eq!(dit.contains("v/prive"), voit, "{dit}");
    }
    let (s, b) = c.request("GET", LISTER, None, &[]).await.unwrap();
    assert_eq!(
        (s, &b[..]),
        (200, &br#"{"disques":[{"disque":"coffre"}]}"#[..])
    );
}

/// Un service à données sans disque où aller : dit au dépôt du fichier, et dans
/// `ruche status`, tant que rien ne change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_with_data_and_no_copy_is_told() {
    let (env, c) = setup().await;
    let avec = service_toml("maison", "base") + "[volumes.data]\npath = \"/data\"\n";
    let averti = |v: &Value| {
        v["avertissements"]
            .to_string()
            .contains("aucune sauvegarde")
    };
    let (s, v) = apply(&c, "base.toml", &avec).await;
    assert!(s == 200 && averti(&v), "{v}");
    let etat = async || {
        let (_, b) = c.request("GET", "/v1/status", None, &[]).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        let l = v["services"].as_array().unwrap().clone();
        l.iter().map(averti).collect::<Vec<_>>()
    };
    assert_eq!(etat().await, [true, false], "base, puis site");
    let disque = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"/mnt/coffre\"\nusage = \"sauvegarde\"\ndefaut = true\n";
    let o = ruche_config::load(std::path::Path::new("x.toml"), disque).unwrap();
    let put = ruche_state::Command::Put(Box::new(o.object));
    env.state.write(put).await.unwrap();
    assert_eq!(etat().await, [false, false]);
}

/// `ruche restaurer --machine` : l'administrateur seul, inscrit avant d'agir.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whole_server_is_for_the_administrator_and_written_first() {
    const MACHINE: &str = "/v1/restaurer-machine";
    let (env, c) = setup().await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    let lecteur = env.as_identity(Identity::default()).await;
    let membre = env.as_identity(member("maison")).await;
    for (socket, statut) in [(&lecteur, 403), (&membre, 403), (&casse, 503)] {
        let c = ApiClient::new(socket);
        let r = c.session(MACHINE, &json!({})).await.unwrap();
        assert_eq!(r.err().unwrap().0, statut);
        let (s, _) = c.request("GET", MACHINE, None, &[]).await.unwrap();
        assert!(s == statut || s == 200 && statut == 503, "{s}");
    }
    assert!(demandes(&env).is_empty(), "{:?}", demandes(&env));
    let refus = audit(&env).len();

    let mut io = c.session(MACHINE, &json!({})).await.unwrap().unwrap();
    let fin = trame(&mut io, &mut Decodeur::default()).await;
    assert!(matches!(fin, Trame::Cloture { code: 0, .. }), "{fin:?}");
    assert_eq!(demandes(&env), ["remonter {}"]);
    for _ in 0..500 {
        if audit(&env).len() == refus + 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let vues = audit(&env);
    let faites: Vec<_> = vues[refus..]
        .iter()
        .map(|v| {
            (
                v["action"].as_str().unwrap(),
                v["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    let voulues = [("restaurer-machine", "ok"), ("restaurer-machine-fin", "ok")];
    assert_eq!(faites, voulues);
}
