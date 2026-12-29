//! Demandes à distance : clé seule, code du téléphone, Ruche verrouillé.

mod common;

use std::sync::atomic::Ordering::SeqCst;

use common::{
    ALICE, NOW, admin, alice, apply, call, code_of, droit, enrol, member, service_toml, start,
    tache_toml,
};
use ruche_api::ApiClient;
use ruche_authz::Identity;
use serde_json::{Value, json};

fn chef() -> Identity {
    Identity {
        roles: admin().roles,
        ..alice()
    }
}

async fn donner(c: &ApiClient, code: &str) -> (u16, Value) {
    call(c, "POST", "/v1/acces", json!({ "code": code })).await
}

#[tokio::test]
async fn changing_remotely_needs_a_phone_code_reading_does_not() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    let c = env.listen_remote("k1", chef(), false);
    let svc = service_toml("a/x", "web");
    assert_eq!(
        call(&c, "GET", "/v1/objects/service", Value::Null).await.0,
        200
    );
    // Sans téléphone inscrit, rien ne se modifie.
    let (s, v) = apply(&c, "s", &svc).await;
    assert_eq!((s, &v["code"]), (401, &json!("R1800")));
    let (s, v) = donner(&c, "123456").await;
    assert_eq!((s, &v["code"]), (403, &json!("R1112")));

    let secret = enrol(&local, &c).await;
    assert_eq!(donner(&c, "000000").await.0, 403);
    assert_eq!(apply(&c, "s", &svc).await.0, 401);
    let t = NOW + 30;
    env.clock.store(t, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, t)).await.0, 200);
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    assert_eq!(apply(&c, "d", &droit("a/x", "\"debug\"")).await.0, 200);
    // Un code ne sert qu'une fois, et qu'à la clé qui l'a donné.
    assert_eq!(donner(&c, &code_of(&secret, t)).await.0, 403);
    let autre = env.listen_remote("k2", chef(), false);
    assert_eq!(apply(&autre, "s", &svc).await.0, 401);

    // Après 5 minutes : modifier, oui ; personnes, droits, machines, non.
    env.clock.store(t + 300, SeqCst);
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    assert_eq!(apply(&c, "d", &droit("a/x", "\"debug\"")).await.0, 401);
    for (m, p) in [
        ("DELETE", "/v1/objects/droit/a/x/alice-x"),
        ("DELETE", "/v1/objects/personne/plateforme/alice"),
        ("DELETE", "/v1/mfa/alice"),
        ("POST", "/v1/mfa/alice/invitation"),
        ("POST", "/v1/rekey"),
        ("POST", "/v1/rekey/confirmation"),
        ("POST", "/v1/noeuds"),
        ("DELETE", "/v1/noeuds/n1"),
        ("PUT", "/v1/noeuds/n1/port"),
        ("PUT", "/v1/noeuds/n1/role"),
        ("PUT", "/v1/noeuds/n1/entree"),
        ("POST", "/v1/rejoindre"),
        ("DELETE", "/v1//rejoindre"),
    ] {
        let (s, v) = call(&c, m, p, Value::Null).await;
        assert_eq!((s, &v["code"]), (401, &json!("R1800")), "{m} {p}");
    }
    // Montrer la carte, oui ; en changer les adresses, non.
    let carte = |a: Value| call(&c, "POST", "/v1/noeuds/carte", a);
    assert_ne!(carte(json!({ "adresses": [] })).await.0, 401);
    assert_eq!(carte(json!({ "adresses": ["a.test"] })).await.0, 401);
    // Le traçage demande déjà son propre code : pas un second avant.
    let (s, v) = call(&autre, "POST", "/v1/debug/a/x/web/cle", json!({})).await;
    assert_ne!((s, &v["code"]), (401, &json!("R1800")));
    // Après 8 heures : plus rien. Horloge en arrière : non plus.
    for t in [t + 8 * 3600, t - 1] {
        env.clock.store(t, SeqCst);
        assert_eq!(apply(&c, "s", &svc).await.0, 401, "{t}");
    }

    // Un refus laisse une trace, avec la clé et ce qui était demandé.
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    let refus = |cle: &str, quoi: &str| {
        let mut l = journal.lines().filter(|l| l.contains("\"distance\""));
        l.any(|l| l.contains(cle) && l.contains(quoi))
    };
    assert!(refus("\"k2\"", "POST /v1/apply") && refus("\"k1\"", "apply droit"));

    // Téléphone réinitialisé : le code donné ne vaut plus rien.
    env.clock.store(t + 60, SeqCst);
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    assert_eq!(
        call(&local, "DELETE", "/v1/mfa/alice", Value::Null).await.0,
        200
    );
    assert_eq!(apply(&c, "s", &svc).await.0, 401);

    // L'audit dit qui, avec quelle clé, d'où ; jamais le code.
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    let la = journal
        .lines()
        .find(|l| l.contains("service/a/x/web") && l.contains("alice"))
        .unwrap();
    assert!(la.contains("\"k1\"") && la.contains("192.168.1.9"), "{la}");
    assert!(!journal.contains(&code_of(&secret, t)));
    // Sur la machine même, rien ne change.
    assert_eq!(apply(&local, "s", &svc).await.0, 200);
    assert_eq!(donner(&local, "123456").await.0, 400);
}

/// Un dossier entier ne contourne pas ce que `apply` et `delete` demandent.
#[tokio::test]
async fn a_whole_folder_needs_the_same_fresh_code() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    let c = env.listen_remote("k1", chef(), false);
    let envoyer = async |textes: &[&str], option: &str| {
        let fichiers = textes.iter().enumerate();
        let fichiers = fichiers.map(|(i, t)| json!({ "nom": format!("{i}.toml"), "texte": t }));
        let mut v = json!({ "nom": "essai", "fichiers": fichiers.collect::<Vec<_>>() });
        v[option] = json!(true);
        call(&c, "POST", "/v1/ensemble", v).await
    };
    let (svc, dr) = (service_toml("a/x", "web"), droit("a/x", "\"debug\""));
    assert_eq!(envoyer(&[&svc], "essai").await.0, 401);
    let secret = enrol(&local, &c).await;
    let t = NOW + 30;
    env.clock.store(t, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, t)).await.0, 200);
    assert_eq!(envoyer(&[&svc, &dr], "retirer").await.0, 200);

    env.clock.store(t + 300, SeqCst);
    let refuse = |r: (u16, Value)| assert_eq!((r.0, &r.1["code"]), (401, &json!("R1800")));
    let autre = droit("a/x", "\"membre\"");
    refuse(envoyer(&[&svc, &autre], "retirer").await);
    refuse(envoyer(&[&svc], "retirer").await);
    let (s, v) = envoyer(&[&svc, &dr], "retirer").await;
    assert_eq!(s, 200, "rien de grave ne change : {v}");
    let plus = service_toml("a/x", "api");
    let (s, v) = envoyer(&[&svc, &dr, &plus], "retirer").await;
    assert_eq!(s, 200, "{v}");
    let journal = std::fs::read_to_string(&env.audit).unwrap();
    assert!(journal.contains("ensemble droit"), "{journal}");

    // Clé retirée de la personne : le code donné avec elle ne vaut plus rien.
    env.clock.store(t + 200, SeqCst);
    let corps = json!({ "nom": "gens", "prendre": true,
        "fichiers": [{ "nom": "a.toml", "texte": ALICE.replace("1001", "1002") }] });
    let (s, v) = call(&local, "POST", "/v1/ensemble", corps).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(apply(&c, "s", &svc).await.0, 401);
}

#[tokio::test]
async fn locked_node_answers_only_status_and_unlock_remotely() {
    let env = start(admin(), true).await;
    let c = env.listen_remote("k1", chef(), true);
    assert_eq!(call(&c, "GET", "/v1/status", Value::Null).await.0, 200);
    let (s, v) = call(&c, "POST", "/v1/unlock", Value::Null).await;
    assert_eq!(s, 422, "atteint le déverrouillage : {v}");
    for (m, p) in [
        ("GET", "/v1/objects/service"),
        ("GET", "/v1/audit"),
        ("GET", "/v1/journal"),
        ("GET", "/v1/unlock"),
        ("POST", "/v1/apply"),
        ("POST", "/v1/acces"),
        ("POST", "/v1/mfa/enrolement"),
    ] {
        let (s, v) = call(&c, m, p, Value::Null).await;
        assert_eq!((s, &v["code"]), (503, &json!("R1801")), "{m} {p}");
    }
}

/// Un témoin n'aura jamais la clé maître : l'inviter à la donner serait faux.
#[tokio::test]
async fn a_witness_is_read_remotely_and_never_changed() {
    let env = start(admin(), true).await;
    env.temoin.store(true, SeqCst);
    let c = env.listen_remote("k1", chef(), true);
    for p in ["/v1/status", "/v1/objects/service", "/v1/audit"] {
        assert_eq!(call(&c, "GET", p, Value::Null).await.0, 200, "{p}");
    }
    let (s, v) = apply(&c, "s", &service_toml("a/x", "web")).await;
    assert_eq!((s, &v["code"]), (401, &json!("R1800")));
    assert_ne!(donner(&c, "123456").await.0, 200);
}

#[tokio::test]
async fn a_withdrawn_key_gets_nothing_not_even_status() {
    let env = start(admin(), false).await;
    let nul = Identity {
        name: "clé:x".into(),
        ..Identity::default()
    };
    let c = env.listen_remote("k1", nul, false);
    let (s, v) = call(&c, "GET", "/v1/status", Value::Null).await;
    assert_eq!((s, &v["code"]), (403, &json!("R1802")));
}

#[tokio::test]
async fn a_key_withdrawn_then_restored_needs_a_new_code() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    let cle = ruche_core::CleAdmin::depuis([7; 32]);
    let c = env.listen_remote(&cle.empreinte(), chef(), false);
    let secret = enrol(&local, &c).await;
    env.clock.store(NOW + 30, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, NOW + 30)).await.0, 200);
    let svc = service_toml("a/x", "web");
    let avec = format!("{ALICE}cles = [\"{cle}\"]\n");
    assert_eq!(apply(&local, "a", &avec).await.0, 200);
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    assert_eq!(apply(&local, "a", &avec).await.0, 200);
    assert_eq!(apply(&c, "s", &svc).await.0, 401);

    // Clé retirée, puis téléphone réinitialisé, depuis une autre machine :
    // rien ne passe par cette API, seul l'état change.
    env.clock.store(NOW + 60, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, NOW + 60)).await.0, 200);
    env.acces.garder(&[cle].into());
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    env.acces.garder(&[].into());
    assert_eq!(apply(&c, "s", &svc).await.0, 401);
    env.clock.store(NOW + 90, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, NOW + 90)).await.0, 200);
    assert_eq!(apply(&c, "s", &svc).await.0, 200);
    let vide = ruche_state::Command::PutBlob {
        key: "mfa/alice".into(),
        value: serde_json::to_vec(&ruche_debug::mfa::MfaState::default()).unwrap(),
    };
    env.state.write(vide).await.unwrap();
    assert_eq!(apply(&c, "s", &svc).await.0, 401);
}

#[tokio::test]
async fn backup_routes_follow_the_same_rule_remotely() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    let c = env.listen_remote("k1", chef(), false);
    let demander = async |m: &str, p: &str| {
        let (s, v) = call(&c, m, p, json!({})).await;
        (s, v["code"].as_str().unwrap_or("").to_owned())
    };
    // Lire : la clé suffit.
    for p in [
        "sauvegarde",
        "sauvegarde/copies/a/x/web",
        "disques",
        "mesures",
        "alerte",
        "acces/exterieur",
        "historique/a/x/web",
    ] {
        let (s, code) = demander("GET", &format!("/v1/{p}")).await;
        assert!(!code.starts_with("R180"), "{p} : {s} {code}");
    }
    // Modifier : un code, valable 8 heures.
    let modifier = [
        "sauvegarde/lancer",
        "sauvegarde/accepter/a/x/web",
        "sauvegarde/essayer/a/x/web",
        "sauvegarde/essayer-projet/a/x",
        "restaurer/a/x/web",
        "disques/usb/mesurer",
        "revenir/a/x/web",
        "alerte/essai",
    ];
    for p in modifier {
        let r = demander("POST", &format!("/v1/{p}")).await;
        assert_eq!(r, (401, "R1800".into()), "{p}");
    }
    for m in ["PUT", "DELETE"] {
        let r = demander(m, "/v1/alerte").await;
        assert_eq!(r, (401, "R1800".into()), "{m}");
    }
    let secret = enrol(&local, &c).await;
    let t = NOW + 30;
    env.clock.store(t, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, t)).await.0, 200);
    env.clock.store(t + 300, SeqCst);
    for p in modifier {
        let (_, code) = demander("POST", &format!("/v1/{p}")).await;
        assert!(!code.starts_with("R180"), "{p} : {code}");
    }
    // Même avec un code tout frais : sur la machine seulement, ou inconnu.
    env.clock.store(t, SeqCst);
    for (m, p) in [
        ("POST", "sauvegarde/cle"),
        ("POST", "sauvegarde/cle?machine=pc"),
        ("POST", "sauvegarde/cle/renouveler"),
        ("GET", "restaurer-machine"),
        ("POST", "restaurer-machine"),
        ("GET", "inconnue"),
        ("POST", "inconnue"),
        ("POST", "sauvegarde/inconnue"),
        ("DELETE", "disques/usb"),
        ("POST", "disques/usb/accepter"),
        ("GET", "debug/a/x/web/inconnue"),
    ] {
        let r = demander(m, &format!("/v1/{p}")).await;
        assert_eq!(r, (403, "R1814".into()), "{m} {p}");
    }
    let (_, v) = call(&c, "POST", "/v1/sauvegarde/cle", json!({})).await;
    assert!(v.to_string().contains("ne se fait pas à distance"), "{v}");
    // Sur la machine même, elles répondent.
    let (s, v) = call(&local, "POST", "/v1/sauvegarde/cle", json!({})).await;
    assert_ne!((s, &v["code"]), (403, &json!("R1814")));
}

/// Un robot n'a jamais de code à donner, et un membre en a un tout frais : ni l'un
/// ni l'autre ne touche aux copies, par aucune route.
#[tokio::test]
async fn robots_and_members_never_reach_the_backups() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    let sans = service_toml("a/x", "web");
    let avec = |disque: &str| {
        format!("{sans}\n[sauvegarde]\nvers = [\"{disque}\"]\nexport = [\"/bin/export\"]\n")
    };
    let membre = Identity {
        roles: member("a/x").roles,
        ..alice()
    };
    let robot = Identity {
        robot: true,
        ..membre.clone()
    };
    let robot = env.listen_remote("robot", robot, false);
    let membre = env.listen_remote("membre", membre, false);
    let secret = enrol(&local, &membre).await;
    let t = NOW + 30;
    env.clock.store(t, SeqCst);
    assert_eq!(donner(&membre, &code_of(&secret, t)).await.0, 200);

    for (qui, c) in [("robot", &robot), ("membre", &membre)] {
        // Son projet lui reste ouvert : les refus ne viennent pas d'une clé inconnue.
        assert_eq!(apply(c, "web", &sans).await.0, 200, "{qui}");
        for (m, p) in [
            ("POST", "sauvegarde/lancer"),
            ("GET", "sauvegarde/copies/a/x/web"),
            ("POST", "restaurer/a/x/web"),
            ("POST", "sauvegarde/essayer/a/x/web"),
            ("POST", "sauvegarde/essayer-projet/a/x"),
            ("POST", "disques/coffre/accepter"),
            ("POST", "disques/coffre/mesurer"),
            ("GET", "disques"),
            ("POST", "sauvegarde/cle"),
            ("POST", "sauvegarde/cle?machine=pc"),
            ("POST", "sauvegarde/cle/renouveler"),
            ("GET", "restaurer-machine"),
            ("POST", "restaurer-machine"),
            ("PUT", "acces/exterieur"),
        ] {
            let corps = json!({ "namespace": "a/x", "service": "web", "parts": ["a", "b"] });
            let (s, v) = call(c, m, &format!("/v1/{p}"), corps).await;
            assert_eq!(s, 403, "{qui} {m} {p} : {v}");
        }
        // Ni par la section du service, seul ou dans un ensemble.
        let refuse = async |toml: &str, cas: &str| {
            let (s, v) = apply(c, "web", toml).await;
            assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{qui} {cas}");
            let lot = json!({ "nom": "depot", "fichiers": [{ "nom": "web.toml", "texte": toml }] });
            let (s, v) = call(c, "POST", "/v1/ensemble", lot).await;
            assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{qui} {cas} : {v}");
        };
        refuse(&avec("coffre"), "ajout").await;
        assert_eq!(apply(&local, "web", &avec("coffre")).await.0, 200);
        refuse(&avec("autre"), "changement").await;
        refuse(&sans, "retrait").await;
        // Ni en revenant à la version d'avant : elle retirerait la section, puis
        // la remettrait.
        let revenir = async |cas: &str| {
            let (s, v) = call(c, "POST", "/v1/revenir/a/x/web", json!({})).await;
            assert_eq!((s, &v["code"]), (403, &json!("R1709")), "{qui} {cas} : {v}");
        };
        revenir("retour sans").await;
        assert_eq!(apply(&local, "web", &sans).await.0, 200);
        revenir("retour avec").await;
    }
    let demandes = env.copies.0.lock().unwrap().clone();
    assert!(demandes.is_empty(), "{demandes:?}");
}

/// Une route oubliée dans `exige` est refusée à distance, même avec un code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_is_launched_from_afar_with_a_code() {
    let env = start(admin(), false).await;
    let local = ApiClient::new(&env.socket);
    assert_eq!(apply(&local, "a", ALICE).await.0, 200);
    assert_eq!(apply(&local, "nuit", &tache_toml("nuit")).await.0, 200);
    let c = env.listen_remote("k1", chef(), false);
    let secret = enrol(&local, &c).await;
    let (s, v) = call(&c, "POST", "/v1/lancer/a/x/nuit", json!({})).await;
    assert_eq!((s, &v["code"]), (401, &json!("R1800")), "{v}");
    let t = NOW + 30;
    env.clock.store(t, SeqCst);
    assert_eq!(donner(&c, &code_of(&secret, t)).await.0, 200);
    let (s, v) = call(&c, "POST", "/v1/lancer/a/x/nuit", json!({})).await;
    assert_eq!(s, 200, "{v}");
}
