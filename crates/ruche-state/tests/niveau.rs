//! Ce qu'une version écrit, les suivantes le relisent à l'identique.

use std::path::Path;

use ruche_state::{Bus, Command, Local, NIVEAU, Options, StateError, StateNode, Store};

fn hexa(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn octets(h: &str) -> Vec<u8> {
    (0..h.len() / 2)
        .map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

/// Journal de référence de chaque niveau : une commande par ligne, telle qu'elle a
/// été écrite, puis l'empreinte de l'état obtenu.
///
/// S'il ne passe plus, un cluster où deux versions se côtoient aurait deux
/// états différents. Ne pas le refaire : créer un niveau
/// (`ruche_state::NIVEAU`) qui garde l'ancien effet pour l'ancien niveau.
#[test]
fn each_level_journal_gives_the_same_state() {
    let journaux = [
        include_str!("niveaux/1.journal"),
        include_str!("niveaux/2.journal"),
        include_str!("niveaux/3.journal"),
    ];
    assert_eq!(journaux.len(), NIVEAU as usize);
    journaux.into_iter().for_each(same_state);
}

fn same_state(texte: &str) {
    let (journal, attendue) = texte.trim_end().rsplit_once('\n').unwrap();
    let mut s = Store::new(Bus::new(16));
    for l in journal.lines() {
        let c: Command = postcard::from_bytes(&octets(l)).unwrap();
        assert_eq!(
            hexa(&postcard::to_stdvec(&c).unwrap()),
            l,
            "réécrite autrement"
        );
        s.apply(c);
    }
    assert_eq!(hexa(&s.empreinte()), attendue);
}

/// Une version trop ancienne refuse de démarrer, sans rien changer.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_state_is_not_opened() {
    let d = tempfile::tempdir().unwrap();
    let dossier = d.path().join("state");
    let ouvrir = || StateNode::open(&dossier, 1, Options::default());
    let n = ouvrir().await.unwrap();
    let niveau = postcard::to_stdvec(&(NIVEAU + 1)).unwrap();
    let c = Command::PutBlob {
        key: "cluster/niveau".into(),
        value: niveau,
    };
    n.write(c).await.unwrap();
    n.shutdown().await;
    let e = ouvrir().await.unwrap_err();
    assert!(
        matches!(e, StateError::TropRecent(n) if n == NIVEAU + 1),
        "{e}"
    );
    assert!(Local::ouvrir(d.path(), &Store::new(Bus::new(1))).is_ok());
}

/// Un champ inconnu est refusé, où qu'il soit, au lieu d'être oublié.
#[test]
fn an_unknown_field_is_refused_everywhere() {
    fn salir(v: &mut serde_json::Value, reste: &mut usize) -> bool {
        match v {
            serde_json::Value::Object(m) => {
                if *reste == 0 {
                    m.insert("inconnu".into(), 1.into());
                    return true;
                }
                *reste -= 1;
                m.values_mut().any(|v| salir(v, reste))
            }
            serde_json::Value::Array(a) => a.iter_mut().any(|v| salir(v, reste)),
            _ => false,
        }
    }
    let toml = "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"p\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"un.test\"\n[vers]\nservice = \"web\"\nport = 80\n";
    let o = ruche_config::load(Path::new("t.toml"), toml)
        .unwrap()
        .object;
    let bon = serde_json::to_value(&o).unwrap();
    let lire = |v: &serde_json::Value| serde_json::from_value::<ruche_config::Object>(v.clone());
    assert_eq!(lire(&bon).unwrap(), o);
    let mut essais = 0;
    loop {
        let (mut v, mut reste) = (bon.clone(), essais);
        if !salir(&mut v, &mut reste) {
            break;
        }
        assert!(lire(&v).is_err(), "accepté : {v}");
        essais += 1;
    }
    assert!(essais >= 4, "{essais}");
}
