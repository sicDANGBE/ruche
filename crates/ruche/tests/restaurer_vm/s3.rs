//! Un disque dans un stockage S3, avec le vrai processus enfermé : sans réseau à lui,
//! il ne parle que par les connexions que Ruche lui donne.

#[path = "../../../ruche-coffre/tests/faux_s3/mod.rs"]
pub mod faux_s3;

use faux_s3::{CLE, SECRET};

use super::serveur::remonter;
use super::*;

const LOIN: &str = "[sauvegarde]\nvers = [\"loin\"]\n";

/// Relit le dépôt avec restic, et rend le contenu de ce fichier.
fn relire(e: &Essai, faux: &faux_s3::Faux, fichier: &str) -> Vec<u8> {
    let d = tempfile::tempdir().unwrap();
    faux.verser_de("ruche/machine-1-1", d.path());
    e.restic_de(d.path(), &["check", "--read-data", "--no-lock"]);
    e.restic_de(d.path(), &["dump", "--no-lock", "latest", fichier])
}

/// Copie, mesure, restauration, puis serveur neuf sans aucun disque déclaré.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn s3_backup_round_trip() {
    let reg = TestRegistry::start().await;
    // Le cache veut 2 Gio libres.
    let mut e = Essai::avec(&reg, ext4_de("4G")).await;
    let faux = faux_s3::Faux::avec(false);
    let adresse = faux.seau().adresse;
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle-s3\"\nnamespace = \"plateforme\"\nvaleur = \"{CLE}:{SECRET}\"\n"
    ));
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"{adresse}\"\nregion = \"eu-west-3\"\nseau = \"seau\"\nprefixe = \"ruche\"\nsecret = \"cle-s3\"\nreseau_local = true\nusage = \"sauvegarde\"\n"
    ));
    let (_, addr) = e.service(LOIN);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    e.copier();
    assert_eq!(relire(&e, &faux, "/data/x"), b"x");
    // Sans changement, le cache évite de relire le dépôt.
    e.copier();
    faux.recues();
    e.copier();
    let vues: Vec<_> = faux.recues().iter().map(ToString::to_string).collect();
    assert!(vues.len() <= 20, "{} requêtes : {vues:#?}", vues.len());

    let (bien, dit) = e.ruche(&["disque"]);
    assert!(bien && dit.contains("sans limite"), "{dit}");
    let ligne = dit.lines().find(|l| l.starts_with("loin")).unwrap();
    assert!(ligne.contains(" s3 ") && ligne.contains('✓'), "{dit}");

    // La clé n'est écrite nulle part.
    for f in ["ruche.log", "audit.log"] {
        let f = e.data().join(f);
        if let Ok(b) = std::fs::read(&f) {
            let trouve = b.windows(SECRET.len()).any(|w| w == SECRET.as_bytes());
            assert!(!trouve, "clé dans {}", f.display());
        }
    }
    assert!(!log_of(&e.data()).contains(SECRET));

    e.ecrire("x", "perdu");
    let (bien, dit) = restaurer(&e, &["--depuis", "loin"], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("x").as_deref(), Some("x"));

    // L'ancien serveur disparaît, avec ses données et sa clé d'accès.
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien, "{dit}");
    e.demon.take().unwrap().stop();
    Purge::now();
    e.donnees = ext4();
    init(&e.data());
    let cle = e.donnees.mnt.path().join("cle");
    std::fs::write(&cle, format!("{CLE}:{SECRET}\n")).unwrap();
    let f = cle.to_str().unwrap().to_owned();
    let nom = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let (a, b) = (e.parts[1].clone(), e.parts[2].clone());
    let ou = format!("{adresse}/seau/ruche");
    let depuis = [
        "--depuis",
        &*ou,
        "--region",
        "eu-west-3",
        "--reseau-local",
        "--cle-s3",
        &*f,
    ];
    std::fs::set_permissions(&cle, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let (bien, dit) = remonter(&e, &depuis, &[&a, &b, nom.trim()]);
    assert!(!bien && dit.contains("chmod 600"), "{dit}");
    std::fs::set_permissions(&cle, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let (bien, dit) = remonter(&e, &depuis, &[&a, &b, nom.trim()]);
    assert!(bien && dit.contains("maison/site/web"), "{dit}");
    e.demarrer();
    let (bien, dit) = remonter(&e, &[], &[]);
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("x").as_deref(), Some("x"));
    e.copier();
}
