//! Sauvegardes : droits, audit et refus.

mod common;

use std::path::Path;
use std::sync::Arc;

use common::{Broken, COPIES, DONNES, admin, member, start};
use ruche_api::ApiClient;

const CLE: &str = "/v1/sauvegarde/cle";

async fn demander(socket: &Path, parts: &str) -> (u16, String) {
    demander_a(socket, CLE, parts).await
}

async fn demander_a(socket: &Path, chemin: &str, parts: &str) -> (u16, String) {
    let c = ApiClient::new(socket);
    let r = c.request("POST", chemin, Some(parts.into()), &[]).await;
    let (s, b) = r.unwrap();
    (s, String::from_utf8(b.to_vec()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_needs_an_admin_two_shares_and_a_written_trace() {
    let env = start(admin(), false).await;
    let (s, b) = demander(&env.socket, "a\n b \n").await;
    assert_eq!(s, 200, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        (&v["machine"], &v["mot_de_passe"]),
        (&3.into(), &COPIES.into())
    );

    let membre = env.as_identity(member("plateforme")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    let ferme = env.listen("ferme", env.trail.clone(), admin(), true);
    for (socket, parts, statut, code) in [
        (&membre, "a\nb", 403, ""),
        (&env.socket, "a\nx", 422, "R1401"),
        (&env.socket, "", 422, "R1401"),
        (&ferme, "a\nb", 503, "R1400"),
        // Audit en panne : le mot de passe ne sort pas.
        (&casse, "a\nb", 503, "disque plein"),
    ] {
        let (s, b) = demander(socket, parts).await;
        assert_eq!(s, statut, "{b}");
        assert!(b.contains(code), "{b}");
        assert!(!b.contains(COPIES), "{b}");
        // Aucune clé créée sans trace, ni pour qui n'y a pas droit.
        assert_eq!(*DONNES.lock().unwrap(), [3], "{code}");
    }

    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert_eq!(audit.matches("sauvegarde-cle").count(), 5, "{audit}");
    assert!(audit.contains(r#"{"machine":3}"#), "{audit}");
    assert!(!audit.contains(COPIES), "{audit}");

    // Une autre machine du cluster.
    let autre = |q: &'static str| {
        let socket = env.socket.clone();
        async move { demander_a(&socket, &format!("{CLE}?{q}"), "a\nb").await }
    };
    let (s, b) = autre("machine=pc").await;
    assert!(s == 200 && b.contains(r#""machine":4"#), "{b}");
    let (s, b) = autre("machine=nas").await;
    assert!(s == 404 && b.contains("R1719") && b.contains("nas"), "{b}");
    assert_eq!(autre("qui=pc").await.0, 400);
    assert_eq!(*DONNES.lock().unwrap(), [3, 4]);
}

async fn declarer_disque(state: &ruche_state::StateNode) {
    let toml = "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"/mnt/coffre\"\nusage = \"sauvegarde\"\n";
    let o = ruche_config::load(Path::new("x.toml"), toml);
    let put = ruche_state::Command::Put(Box::new(o.unwrap().object));
    state.write(put).await.unwrap();
}

/// La même demande, répétée pendant qu'une copie tourne, n'en lance qu'une de
/// plus : elle prendra tout ce qui a changé depuis le début de la première.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_waiting_requests_make_one_copy() {
    let env = start(admin(), false).await;
    let copie = env.copies.2.lock().await;
    let lancer = |nom: &str| {
        let socket = env.socket.clone();
        let corps = format!(r#"{{"namespace":"maison","service":"{nom}"}}"#);
        tokio::spawn(async move { demander_a(&socket, "/v1/sauvegarde/lancer", &corps).await })
    };
    let fait = || env.copies.0.lock().unwrap().clone();
    let inscrites = || {
        let audit = std::fs::read_to_string(&env.audit).unwrap();
        audit.matches("sauvegarde-lancer").count()
    };
    let attendre = async |f: &dyn Fn() -> bool| {
        for _ in 0..100 {
            if f() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("rien au bout de 5 s");
    };
    let mut demandes = vec![lancer("site")];
    attendre(&|| fait().len() == 1).await;
    demandes.extend((0..4).map(|_| lancer("site")));
    demandes.push(lancer("base"));
    attendre(&|| inscrites() == 6).await;
    // Inscrites, elles ont encore un pas à faire.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(copie);
    for d in demandes {
        assert_eq!(d.await.unwrap().0, 200);
    }
    let mut fait = fait();
    fait.sort();
    let copier = |n: &str| format!("copier service/maison/{n}");
    assert_eq!(fait, [copier("base"), copier("site"), copier("site")]);
}

/// Un administrateur seulement, et jamais sans trace écrite avant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_need_an_admin_and_a_written_trace() {
    const LANCER: &str = "/v1/sauvegarde/lancer";
    const ACCEPTER: &str = "/v1/disques/coffre/accepter";
    const RENOUVELER: &str = "/v1/sauvegarde/cle/renouveler";
    let env = start(admin(), false).await;
    let fait = || std::mem::take(&mut *env.copies.0.lock().unwrap());
    let membre = env.as_identity(member("maison")).await;
    // Sans disque déclaré, il n'y a pas de copies : rien ne change.
    let (s, b) = demander_a(&env.socket, RENOUVELER, "").await;
    assert!(s == 409 && b.contains("R1714"), "{b}");
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    let ligne = audit.lines().rfind(|l| l.contains("cle-renouveler"));
    assert!(ligne.unwrap().contains("refus"), "{ligne:?}");
    declarer_disque(&env.state).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    for (socket, statut) in [(&membre, 403), (&casse, 503)] {
        for (chemin, corps) in [
            (LANCER, r#"{"namespace":"maison"}"#),
            (ACCEPTER, ""),
            (RENOUVELER, ""),
        ] {
            let (s, b) = demander_a(socket, chemin, corps).await;
            assert_eq!(s, statut, "{chemin} : {b}");
        }
    }
    assert!(fait().is_empty());
    let ferme = env.listen("ferme", env.trail.clone(), admin(), true);
    assert_eq!(demander_a(&ferme, RENOUVELER, "").await.0, 503);
    assert!(fait().is_empty());

    let (s, b) = demander_a(&env.socket, LANCER, r#"{"namespace":"maison"}"#).await;
    assert_eq!(
        (s, b.as_str()),
        (
            200,
            r#"{"ailleurs":[],"copies":[{"service":"base"},{"service":"site"}]}"#
        )
    );
    let un = r#"{"namespace":"maison","service":"site"}"#;
    assert_eq!(demander_a(&env.socket, LANCER, un).await.0, 200);
    let copier = |n: &str| format!("copier service/maison/{n}");
    assert_eq!(fait(), [copier("base"), copier("site"), copier("site")]);
    for (corps, statut) in [
        ("", 409),
        (r#"{"service":"site"}"#, 400),
        (r#"{"x":1}"#, 400),
    ] {
        assert_eq!(
            demander_a(&env.socket, LANCER, corps).await.0,
            statut,
            "{corps}"
        );
    }
    // Sans projet ni service, l'état de Ruche en est, même seul.
    env.copies
        .1
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (s, b) = demander_a(&env.socket, LANCER, "").await;
    assert!(s == 200 && b.contains("ruche/machine"), "{b}");
    assert_eq!(demander_a(&env.socket, LANCER, un).await.0, 200);
    assert_eq!(demander_a(&casse, LANCER, "").await.0, 503);
    assert_eq!(demander_a(&membre, LANCER, "").await.0, 403);
    assert_eq!(fait(), ["tout 0".to_owned(), copier("site")]);
    assert_eq!(demander_a(&env.socket, ACCEPTER, "").await.0, 200);
    assert_eq!(
        demander_a(&env.socket, "/v1/disques/autre/accepter", "")
            .await
            .0,
        404
    );
    // Un échec garde son code et son aide.
    let casse = "/v1/disques/casse/accepter";
    let (s, b) = demander_a(&env.socket, casse, "").await;
    assert!(
        s == 500 && b.contains("R1799") && b.contains("quoi faire"),
        "{b}"
    );
    assert_eq!(demander_a(&env.socket, RENOUVELER, "").await.0, 200);
    assert_eq!(
        fait(),
        [
            "accepter coffre",
            "accepter autre",
            "accepter casse",
            "renouveler"
        ]
    );
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert!(audit.contains(r#""etat":true"#), "{audit}");
    for action in [
        "sauvegarde-lancer",
        "disque-accepter",
        "sauvegarde-cle-renouveler",
    ] {
        assert!(audit.contains(action), "{action}");
    }
}

/// Laisser effacer les copies d'avant : administrateur, avec trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepting_a_smaller_copy_needs_an_admin_and_a_written_trace() {
    const SITE: &str = "/v1/sauvegarde/accepter/maison/site";
    let env = start(admin(), false).await;
    let fait = || std::mem::take(&mut *env.copies.0.lock().unwrap());
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    const VUES: &str = r#"{"vues":["petite"]}"#;
    assert_eq!(demander_a(&membre, SITE, VUES).await.0, 403);
    assert_eq!(demander_a(&casse, SITE, VUES).await.0, 503);
    // Sans dire ce qu'on a vu, rien n'est accepté.
    assert_eq!(demander_a(&env.socket, SITE, "").await.0, 400);
    assert!(fait().is_empty());
    assert_eq!(demander_a(&env.socket, SITE, VUES).await.0, 200);
    let etat = "/v1/sauvegarde/accepter/ruche/machine";
    let (s, b) = demander_a(&env.socket, etat, VUES).await;
    assert!(s == 409 && b.contains("R1724"), "{b}");
    let sans_projet = "/v1/sauvegarde/accepter/site";
    assert_eq!(demander_a(&env.socket, sans_projet, "").await.0, 404);
    assert_eq!(
        fait(),
        [
            r#"accepter service/maison/site ["petite"]"#,
            r#"accepter service/ruche/machine ["petite"]"#
        ]
    );
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    let ligne = audit.lines().find(|l| l.contains("sauvegarde-accepter"));
    assert!(ligne.unwrap().contains("refus"), "{ligne:?}");
}

/// Recharger une base à part prend de la mémoire et lit ses données : administrateur, avec
/// trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trying_a_restore_needs_an_admin_and_a_written_trace() {
    const BASE: &str = "/v1/sauvegarde/essayer/maison/base";
    let env = start(admin(), false).await;
    let fait = || std::mem::take(&mut *env.copies.0.lock().unwrap());
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    assert_eq!(demander_a(&membre, BASE, "").await.0, 403);
    assert_eq!(demander_a(&casse, BASE, "").await.0, 503);
    assert_eq!(demander_a(&env.socket, BASE, r#"{"autre":1}"#).await.0, 400);
    assert!(fait().is_empty());
    let (s, b) = demander_a(&env.socket, BASE, "").await;
    assert!(s == 200 && b.contains("identique"), "{b}");
    let usb = r#"{"depuis":"usb"}"#;
    assert_eq!(demander_a(&env.socket, BASE, usb).await.0, 200);
    let site = "/v1/sauvegarde/essayer/maison/site";
    let (s, b) = demander_a(&env.socket, site, "").await;
    assert!(s == 409 && b.contains("R1724"), "{b}");
    assert_eq!(
        fait(),
        [
            "essayer service/maison/base None",
            r#"essayer service/maison/base Some("usb")"#,
            "essayer service/maison/site None",
        ]
    );
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    let lignes: Vec<_> = audit
        .lines()
        .filter(|l| l.contains("sauvegarde-essayer"))
        .collect();
    assert!(
        lignes[0].contains("refus") && lignes.len() >= 4,
        "{lignes:?}"
    );
}

/// De même pour un projet entier, qui reçoit les vrais secrets. Son résultat ne se montre
/// qu'à qui lit le projet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trying_a_project_needs_an_admin_and_a_written_trace() {
    const SITE: &str = "/v1/sauvegarde/essayer-projet/maison/site";
    let env = start(admin(), false).await;
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    assert_eq!(demander_a(&membre, SITE, "").await.0, 403);
    assert_eq!(demander_a(&casse, SITE, "").await.0, 503);
    assert!(env.copies.0.lock().unwrap().is_empty());
    let (s, b) = demander_a(&env.socket, SITE, "").await;
    assert!(s == 200 && b.contains("pret"), "{b}");
    assert_eq!(
        *env.copies.0.lock().unwrap(),
        ["essayer le projet maison/site"]
    );
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    let lignes = audit.lines();
    let lignes: Vec<_> = lignes
        .filter(|l| l.contains("sauvegarde-essayer-projet"))
        .collect();
    assert!(lignes[0].contains("refus") && lignes[1].contains("projet/maison/site"));

    for (socket, vus) in [(&env.socket, 2), (&membre, 1)] {
        let c = ApiClient::new(socket);
        let r = c.request("GET", "/v1/sauvegarde", None, &[]).await;
        let v: serde_json::Value = serde_json::from_slice(&r.unwrap().1).unwrap();
        assert_eq!(v["projets"].as_array().unwrap().len(), vus, "{v}");
        assert_eq!(v["projets"][0]["projet"], "maison");
    }
}

/// Une panne du ménage et les problèmes de copies sont dans `ruche status`, pour qui peut
/// lire les disques.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_tells_that_cleanup_fails() {
    let env = start(admin(), false).await;
    let membre = env.as_identity(member("maison")).await;
    for (socket, dit) in [(&env.socket, 1), (&membre, 0)] {
        let c = ApiClient::new(socket);
        let (s, b) = c.request("GET", "/v1/status", None, &[]).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!((s, v["menage"].as_array().unwrap().len()), (200, dit));
        assert_eq!(v["copies"].as_array().unwrap().len(), dit);
        assert_eq!(v["occupation"], "copie", "une mise à jour l'attend");
        let (_, b) = c.request("GET", "/v1/sauvegarde", None, &[]).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["problemes"].as_array().unwrap().len(), dit);
    }
}

/// Lire les disques suit les droits ; mesurer : administrateur, avec trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measuring_a_disk_needs_an_admin_and_a_written_trace() {
    const MESURER: &str = "/v1/disques/coffre/mesurer";
    let env = start(admin(), false).await;
    let lire = async |socket: &Path| {
        let c = ApiClient::new(socket);
        c.request("GET", "/v1/disques", None, &[]).await.unwrap().0
    };
    let membre = env.as_identity(member("maison")).await;
    let casse = env.listen("casse", Arc::new(Broken(env.trail.clone())), admin(), false);
    assert_eq!(lire(&env.socket).await, 200);
    assert_eq!(lire(&membre).await, 403);
    assert_eq!(demander_a(&membre, MESURER, "").await.0, 403);
    assert_eq!(demander_a(&casse, MESURER, "").await.0, 503);
    // `SansDisques` ne connaît aucun disque, mais la demande est inscrite.
    assert_eq!(demander_a(&env.socket, MESURER, "").await.0, 404);
    let audit = std::fs::read_to_string(&env.audit).unwrap();
    assert!(audit.contains("disque-mesurer"), "{audit}");
}
