//! Disque hostile, et plusieurs programmes sur le même dépôt.

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use crate::commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::{CoffreError, Depot, Dossier, Empreinte, Sorte, Support};

/// Rend le résultat de `f`, ou échoue s'il se bloque : lire un tube sans
/// écrivain n'en finit pas.
fn sans_bloquer<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(20))
        .expect("bloqué ou en panique")
}

/// Contenu que le fichier `n` d'un écrivain doit avoir.
fn contenu(ecrivain: &str, n: usize) -> Vec<u8> {
    format!("{ecrivain} {n} ").repeat(2000).into_bytes()
}

const FICHIERS: usize = 400;

/// Deux processus, chacun dans son espace de PID : ils ont le même numéro.
#[test]
fn writers_with_the_same_pid_never_mix_their_files() {
    if let Ok(dossier) = std::env::var("COFFRE_DOSSIER") {
        let nom = std::env::var("COFFRE_ECRIVAIN").unwrap();
        let depart = Path::new(&dossier).join("depart");
        while !depart.exists() {
            std::hint::spin_loop();
        }
        let d = Dossier::ouvrir(&Path::new(&dossier).join("depot")).unwrap();
        for n in 0..FICHIERS {
            d.ecrire(&format!("data/{nom}/{n}"), &contenu(&nom, n))
                .unwrap();
        }
        return;
    }
    let essai = Essai::new();
    let lancer = |nom: &str| {
        Command::new("unshare")
            .args(["--pid", "--fork"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hostile::writers_with_the_same_pid_never_mix_their_files",
            ])
            .env("COFFRE_DOSSIER", &essai.0)
            .env("COFFRE_ECRIVAIN", nom)
            .spawn()
            .expect("unshare demande root")
    };
    let ecrivains = ["aa", "bb"].map(|n| (n, lancer(n)));
    std::thread::sleep(Duration::from_millis(500));
    fs::write(essai.0.join("depart"), "").unwrap();
    let mut faux = 0;
    for (nom, mut processus) in ecrivains {
        assert!(processus.wait().unwrap().success(), "{nom}");
        for n in 0..FICHIERS {
            let lu = fs::read(essai.depot().join(format!("data/{nom}/{n}")));
            faux += usize::from(lu.ok() != Some(contenu(nom, n)));
        }
    }
    assert_eq!(faux, 0, "fichiers faux ou absents");
}

#[test]
fn simultaneous_creations_leave_one_good_repository() {
    for tour in 0..8 {
        let essai = Essai::new();
        let mots = ["un", "deux", "trois"];
        let resultats = std::thread::scope(|s| {
            mots.map(|mot| {
                let support = essai.support();
                s.spawn(move || Depot::creer(support, mot).map(|d| d.id().to_owned()))
            })
            .map(|f| f.join().unwrap())
        });
        let mut gagnants = 0;
        for (mot, r) in mots.iter().zip(&resultats) {
            let relu = Depot::ouvrir(essai.support(), mot);
            match r {
                Ok(id) => {
                    gagnants += 1;
                    assert_eq!(relu.unwrap().id(), id, "tour {tour}");
                }
                Err(CoffreError::DejaLa) => assert!(relu.is_err(), "tour {tour}"),
                Err(e) => panic!("tour {tour} : {e}"),
            }
        }
        assert_eq!(gagnants, 1, "tour {tour}");
    }
}

#[test]
fn stray_keys_do_not_hide_the_good_one() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let id = depot.deposer(Sorte::Donnees, b"x").unwrap();
    depot.cloturer().unwrap();
    let keys = essai.depot().join("keys");
    let poser = |contenu: &[u8]| {
        fs::write(keys.join(Empreinte::de(contenu).to_string()), contenu).unwrap();
    };
    // Illisible, d'un autre genre, et avec un réglage qui viderait la mémoire.
    poser(b"pas du json");
    poser(br#"{"kdf":"autre","N":32768,"r":8,"p":1,"salt":"","data":""}"#);
    poser(br#"{"kdf":"scrypt","N":1099511627776,"r":8,"p":1,"salt":"","data":""}"#);
    fs::write(keys.join("0".repeat(64)), "nom faux").unwrap();
    // Trop gros pour une clé.
    let creux = File::create(keys.join("1".repeat(64))).unwrap();
    creux.set_len(40 << 30).unwrap();
    assert_eq!(essai.ouvrir().unwrap().prendre(&id).unwrap(), b"x");
    let e = Depot::ouvrir(essai.support(), "un autre").unwrap_err();
    assert!(matches!(e, CoffreError::MotDePasse), "{e}");
}

/// Remplace `chemin` par ce qu'un disque hostile peut y mettre, et vérifie
/// que `lire` rend chaque fois une erreur, sans se bloquer.
fn remplacer(chemin: &Path, lire: impl Fn() -> Result<(), CoffreError> + Clone + Send + 'static) {
    let sain = fs::read(chemin).unwrap();
    let copie = chemin.with_extension("copie");
    fs::write(&copie, &sain).unwrap();
    for quoi in ["tube", "lien", "creux"] {
        fs::remove_file(chemin).unwrap();
        match quoi {
            "tube" => assert!(
                Command::new("mkfifo")
                    .arg(chemin)
                    .status()
                    .unwrap()
                    .success()
            ),
            // Même vers un contenu juste : le disque n'a pas à nous promener.
            "lien" => std::os::unix::fs::symlink(&copie, chemin).unwrap(),
            _ => {
                fs::write(chemin, &sain).unwrap();
                let f = File::options().write(true).open(chemin).unwrap();
                f.set_len(40 << 30).unwrap();
            }
        }
        let r = sans_bloquer(lire.clone());
        assert!(matches!(r, Err(CoffreError::Altere(_))), "{quoi} : {r:?}");
    }
    fs::remove_file(chemin).unwrap();
    fs::rename(&copie, chemin).unwrap();
    lire().unwrap();
}

#[test]
fn pipe_link_and_huge_file_are_refused() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let id = depot.deposer(Sorte::Donnees, b"x").unwrap();
    depot.cloturer().unwrap();
    let support = essai.support();
    remplacer(&essai.depot().join("config"), {
        let support = support.clone();
        move || Depot::ouvrir(support.clone(), MOT_DE_PASSE).map(drop)
    });
    // Un paquet n'est lu qu'à la place voulue : sa taille ne coûte rien.
    let paquet = essai.fichiers("data").pop().unwrap();
    let sain = fs::read(&paquet).unwrap();
    let copie = essai.0.join("copie");
    fs::write(&copie, &sain).unwrap();
    for quoi in ["tube", "lien"] {
        fs::remove_file(&paquet).unwrap();
        if quoi == "tube" {
            let s = Command::new("mkfifo").arg(&paquet).status().unwrap();
            assert!(s.success());
        } else {
            std::os::unix::fs::symlink(&copie, &paquet).unwrap();
        }
        let support = support.clone();
        let r = sans_bloquer(move || Depot::ouvrir(support, MOT_DE_PASSE).unwrap().prendre(&id));
        assert!(matches!(r, Err(CoffreError::Altere(_))), "{quoi} : {r:?}");
    }
    // Paquet coupé.
    fs::remove_file(&paquet).unwrap();
    fs::write(&paquet, &sain[..20]).unwrap();
    let r = essai.ouvrir().unwrap().prendre(&id);
    assert!(matches!(r, Err(CoffreError::Altere(_))), "{r:?}");
}

#[test]
fn huge_index_is_refused_before_reading() {
    let essai = Essai::new();
    essai.creer();
    fs::create_dir_all(essai.depot().join("index")).unwrap();
    let f = File::create(essai.depot().join("index").join("a".repeat(64))).unwrap();
    f.set_len(40 << 30).unwrap();
    let r = essai.ouvrir();
    assert!(matches!(r, Err(CoffreError::IndexAbime(_))), "{r:?}");
}

#[test]
fn writes_never_follow_a_linked_folder() {
    let essai = Essai::new();
    let dehors = essai.0.join("dehors");
    fs::create_dir(&dehors).unwrap();
    let vieux = dehors.join("a".repeat(32));
    fs::write(&vieux, "à garder").unwrap();
    vieillir(&vieux);
    std::os::unix::fs::symlink(&dehors, essai.depot().join("tmp")).unwrap();
    assert!(Depot::creer(essai.support(), MOT_DE_PASSE).is_err());
    let _ = essai.support().nettoyer();
    assert_eq!(fs::read_dir(&dehors).unwrap().count(), 1);
}

fn vieillir(fichier: &Path) {
    let hier = SystemTime::now() - Duration::from_secs(25 * 3600);
    let f = File::options().write(true).open(fichier).unwrap();
    f.set_modified(hier).unwrap();
}

#[test]
fn old_leftovers_go_at_the_first_write() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let tmp = essai.depot().join("tmp");
    let (vieux, recent, autre) = (
        tmp.join("a".repeat(32)),
        tmp.join("b".repeat(32)),
        tmp.join("x"),
    );
    for f in [&vieux, &recent, &autre] {
        fs::write(f, "reste").unwrap();
    }
    vieillir(&vieux);
    vieillir(&autre);
    drop(essai.ouvrir().unwrap());
    assert!(vieux.exists(), "ouvrir ne fait que lire");
    depot.deposer(Sorte::Donnees, b"x").unwrap();
    assert!(!vieux.exists() && recent.exists() && autre.exists());
}

/// Dépôt de restic dont on a tous les morceaux : plusieurs fichiers d'index,
/// sur un vrai dossier.
#[test]
fn several_index_files_pass_the_restic_check() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let ids: HashSet<_> = (0..50_010u32)
        .map(|n| depot.deposer(Sorte::Donnees, &n.to_le_bytes()).unwrap())
        .collect();
    depot.cloturer().unwrap();
    assert_eq!(essai.fichiers("index").len(), 2);
    essai.restic_ok(&["check", "--read-data"]);
    let liste = String::from_utf8(essai.restic_ok(&["list", "blobs"])).unwrap();
    assert_eq!(liste.lines().count(), ids.len());
}
