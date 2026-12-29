//! État exporté pour une sauvegarde : il revient identique, ou pas du tout.

use ruche_state::{
    Applied, Bus, Command, Forme, Local, NIVEAU, Options, Snapshot, StateError, StateNode, Store,
    VolumeKey,
};
use serde_json::{Value, json};

fn octets(h: &str) -> Vec<u8> {
    (0..h.len() / 2)
        .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// État que donne un journal de référence, et son empreinte.
fn rejouer(journal: &str) -> (Store, String) {
    let (journal, attendue) = journal.trim_end().rsplit_once('\n').unwrap();
    let mut s = Store::new(Bus::new(16));
    for l in journal.lines() {
        s.apply(postcard::from_bytes(&octets(l)).unwrap());
    }
    (s, attendue.to_owned())
}

fn empreinte(s: Snapshot) -> String {
    let mut neuf = Store::new(Bus::new(16));
    neuf.restore(s);
    neuf.empreinte()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

const JOURNAUX: [&str; 3] = [
    include_str!("niveaux/1.journal"),
    include_str!("niveaux/2.journal"),
    include_str!("niveaux/3.journal"),
];

#[test]
fn state_round_trip_is_identical() {
    assert_eq!(JOURNAUX.len(), NIVEAU as usize);
    for j in JOURNAUX {
        let (s, attendue) = rejouer(j);
        let lu = Snapshot::importer(&s.snapshot().exporter()).unwrap();
        assert_eq!(lu, s.snapshot());
        assert_eq!(empreinte(lu), attendue);
    }
    let vide = Snapshot::default();
    assert_eq!(Snapshot::importer(&vide.exporter()).unwrap(), vide);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_node_exports_its_state() {
    let d = tempfile::tempdir().unwrap();
    let dossier = d.path().join("state");
    let n = StateNode::open(&dossier, 1, Options::default());
    let n = n.await.unwrap();
    let c = Command::PutBlob {
        key: "a".into(),
        value: vec![0, 255],
    };
    n.write(c).await.unwrap();
    let lu = Snapshot::importer(&n.exporter()).unwrap();
    assert_eq!(lu.blob("a"), Some(&[0, 255][..]));
}

/// Fichiers écrits une fois pour toutes : ne pas les refaire. S'ils ne se lisent
/// plus, des sauvegardes déjà faites sont perdues.
#[test]
fn state_from_level_1_is_still_read() {
    let etats = [
        include_str!("niveaux/1.etat.json"),
        include_str!("niveaux/2.etat.json"),
        include_str!("niveaux/3.etat.json"),
    ];
    for (etat, journal) in etats.into_iter().zip(JOURNAUX) {
        let lu = Snapshot::importer(etat.as_bytes()).unwrap();
        assert_eq!(empreinte(lu), rejouer(journal).1);
    }
}

/// À lancer une fois, quand un niveau est créé.
#[test]
#[ignore = "écrit tests/niveaux/<n>.etat.json"]
fn write_the_reference_export() {
    for (i, j) in JOURNAUX.iter().enumerate() {
        let f = format!("tests/niveaux/{}.etat.json", i + 1);
        if !std::path::Path::new(&f).exists() {
            std::fs::write(f, rejouer(j).0.snapshot().exporter()).unwrap();
        }
    }
}

fn exemple() -> Value {
    serde_json::from_slice(&rejouer(JOURNAUX[1]).0.snapshot().exporter()).unwrap()
}

fn lire(v: &Value) -> Result<Snapshot, StateError> {
    Snapshot::importer(&serde_json::to_vec(v).unwrap())
}

#[test]
fn newer_format_or_level_is_refused_plainly() {
    // Le reste d'un format futur peut être n'importe quoi.
    let e = lire(&json!({ "format": 2, "autre": [] })).unwrap_err();
    assert!(
        e.to_string().contains("format 2") && e.to_string().contains("plus récent"),
        "{e}"
    );
    let futur = json!({ "format": 1, "niveau": NIVEAU + 1, "nouveau": 1 });
    let e = lire(&futur).unwrap_err();
    assert!(matches!(e, StateError::TropRecent(n) if n == NIVEAU + 1));
}

#[test]
fn incoherent_export_is_refused() {
    let bon = exemple();
    lire(&bon).unwrap();
    let refuse = |quoi: &str, changer: &dyn Fn(&mut Value)| {
        let mut v = bon.clone();
        changer(&mut v);
        assert_ne!(v, bon, "{quoi}");
        let r = lire(&v);
        assert!(matches!(r, Err(StateError::Export(_))), "{quoi} : {r:?}");
    };
    let doubler = |v: &mut Value| {
        let l = v.as_array_mut().unwrap();
        l.push(l[0].clone());
    };
    refuse("format", &|v| v["format"] = json!(0));
    refuse("champ inconnu", &|v| v["x"] = json!(1));
    refuse("champ d'objet inconnu", &|v| {
        v["objets"][0]["objet"]["x"] = json!(1);
    });
    refuse("champ absent", &|v| {
        v.as_object_mut().unwrap().remove("jetons");
    });
    refuse("objet en double", &|v| doubler(&mut v["objets"]));
    refuse("jeton en double", &|v| doubler(&mut v["jetons"]));
    refuse("donnée en double", &|v| doubler(&mut v["donnees"]));
    refuse("objet plus récent que l'état", &|v| {
        v["objets"][0]["revision"] = json!(10_000);
    });
    refuse("niveau contredit", &|v| v["niveau"] = json!(1));
    refuse("hexadécimal", &|v| v["donnees"][0]["valeur"] = json!("0"));
    refuse("hexadécimal signé", &|v| {
        v["donnees"][0]["valeur"] = json!("+1");
    });
    refuse("donnée changée", &|v| {
        v["donnees"][0]["valeur"] = json!("00")
    });
    refuse("donnée retirée", &|v| {
        v["donnees"].as_array_mut().unwrap().pop();
    });
    let coupe = serde_json::to_vec(&bon).unwrap();
    let r = Snapshot::importer(&coupe[..coupe.len() - 1]);
    assert!(matches!(r, Err(StateError::Export(_))));
}

/// Un service neuf repart d'un journal d'audit neuf.
#[test]
fn audit_heads_of_one_machine_can_be_forgotten() {
    let mut s = Store::new(Bus::new(16));
    s.apply(Command::AuditHead {
        seq: 4,
        hash: [7; 32],
    });
    for id in [1, 2] {
        s.apply(Command::PutBlob {
            key: format!("cluster/audit/{id}"),
            value: vec![1],
        });
    }
    let mut e = s.snapshot();
    e.oublier_audit(1);
    s.restore(e);
    assert_eq!(s.audit_head(), None);
    assert!(s.blob("cluster/audit/1").is_none() && s.blob("cluster/audit/2").is_some());
}

/// L'état de référence, qui accepte encore des ordres non signés.
fn sans_signature() -> Store {
    let mut s = rejouer(JOURNAUX[1]).0;
    let mut e = s.snapshot();
    e.poser("cluster/signe", None);
    s.restore(e);
    s
}

async fn ouvrir(d: &std::path::Path) -> StateNode {
    let dossier = d.join("state");
    let n = StateNode::open(&dossier, 1, Options::default());
    n.await.unwrap()
}

/// Un état lu dans une copie remplace celui d'un serveur neuf : révisions, jetons
/// et données tels quels, avant et après un redémarrage.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_node_takes_over_an_exported_state() {
    let v = VolumeKey {
        namespace: "m".parse().unwrap(),
        service: "base".parse().unwrap(),
        volume: "v".parse().unwrap(),
    };
    let mut s = sans_signature();
    for _ in 0..3 {
        s.apply(Command::BumpFence { volume: v.clone() });
    }
    let copie = s.snapshot().exporter();
    for (id, forme) in [
        (1, Forme::Seule),
        (3, Forme::Seule),
        (3, Forme::Cluster { temoin: false }),
    ] {
        let d = tempfile::tempdir().unwrap();
        let n = ouvrir(d.path()).await;
        let reste = Command::PutBlob {
            key: "du-serveur-neuf".into(),
            value: vec![1],
        };
        n.write(reste).await.unwrap();
        let etat = Snapshot::importer(&copie).unwrap();
        n.installer(id, forme, etat).await.unwrap();
        assert_eq!(n.exporter(), copie, "{id} {forme:?}");
        let vue = n.vue().unwrap();
        assert_eq!((vue.id, vue.forme), (id, forme));
        n.shutdown().await;

        let n = ouvrir(d.path()).await;
        n.wait_applied(std::time::Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(n.exporter(), copie, "{id} {forme:?} : relancé");
        let vue = n.vue().unwrap();
        assert_eq!((vue.id, vue.forme), (id, forme));
        // La suite continue celle de l'ancien serveur.
        let r = n.write(Command::BumpFence { volume: v.clone() }).await;
        assert_eq!(r.unwrap(), Applied::Fence { epoch: 4 });
        let avant = s.snapshot();
        let objet = avant.objets().next().unwrap().clone();
        let r = n.write(Command::Put(Box::new(objet))).await.unwrap();
        let revision = s.revision() + 1;
        assert_eq!(r, Applied::Put { revision });
        // Une machine déjà dans un cluster garde son état.
        if forme != Forme::Seule {
            let avant = n.exporter();
            let r = n.installer(1, Forme::Seule, Snapshot::default()).await;
            assert!(r.is_err());
            assert_eq!(n.exporter(), avant);
        }
        n.shutdown().await;
    }
}

/// Les jetons propres à la machine suivent aussi, sans jamais reculer.
#[test]
fn volume_epochs_are_raised_never_lowered() {
    let d = tempfile::tempdir().unwrap();
    let v = |nom: &str| VolumeKey {
        namespace: "m".parse().unwrap(),
        service: nom.parse().unwrap(),
        volume: "v".parse().unwrap(),
    };
    let l = Local::ouvrir(d.path(), &Store::new(Bus::new(1))).unwrap();
    for _ in 0..5 {
        l.epoque_suivante(&v("ici")).unwrap();
    }
    let copie = [("m/ici/v".to_owned(), 2), ("m/base/v".to_owned(), 7)];
    l.relever_epoques(&copie.into()).unwrap();
    assert_eq!(l.epoque(&v("ici")).unwrap(), 5);
    assert_eq!(l.epoque_suivante(&v("base")).unwrap(), 8);
}

/// Change avec tout ce qu'une copie de l'état devrait reprendre, et seulement
/// avec cela.
#[test]
fn the_mark_ignores_what_moves_by_itself() {
    let blob = |k: &str| Command::PutBlob {
        key: k.into(),
        value: vec![1],
    };
    let mut s = sans_signature();
    let marque = |s: &Store| s.marque(|k| k.starts_with("a-part/"));
    let avant = marque(&s);
    for k in [
        "cluster/audit/1",
        "cluster/barriere/1",
        "cluster/suite/1",
        "a-part/x",
    ] {
        s.apply(blob(k));
    }
    s.apply(Command::AuditHead {
        seq: 9,
        hash: [9; 32],
    });
    assert_eq!(marque(&s), avant);
    s.apply(blob("proxy/acme/exemple.org"));
    assert_ne!(marque(&s), avant);
}
