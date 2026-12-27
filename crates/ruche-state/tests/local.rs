use std::path::Path;

use ruche_state::{Bus, Command, Local, Store, VolumeKey};

fn vol(name: &str) -> VolumeKey {
    VolumeKey {
        namespace: "e/data".parse().unwrap(),
        service: "pg".parse().unwrap(),
        volume: name.parse().unwrap(),
    }
}

/// État d'une version d'avant : attributions et jetons dans l'état répliqué.
fn ancien() -> Store {
    let mut s = Store::new(Bus::new(4));
    s.apply(Command::PutBlob {
        key: "node/1/alloc".into(),
        value: b"attributions".to_vec(),
    });
    for _ in 0..3 {
        s.apply(Command::BumpFence {
            volume: vol("data"),
        });
    }
    s
}

fn ouvrir(d: &Path, s: &Store) -> Local {
    Local::ouvrir(d, s).unwrap()
}

#[test]
fn first_open_copies_alloc_and_fences() {
    let d = tempfile::tempdir().unwrap();
    let l = ouvrir(d.path(), &ancien());
    assert_eq!(l.lire("alloc").unwrap().unwrap(), b"attributions");
    assert_eq!(l.epoque(&vol("data")).unwrap(), 3);
    assert_eq!(l.epoque_suivante(&vol("data")).unwrap(), 4);
    assert_eq!(l.epoque_suivante(&vol("wal")).unwrap(), 1, "un par volume");
}

#[test]
fn second_open_does_not_copy_again() {
    let d = tempfile::tempdir().unwrap();
    let l = ouvrir(d.path(), &ancien());
    l.ecrire("alloc", b"neuves").unwrap();
    for _ in 0..5 {
        l.epoque_suivante(&vol("data")).unwrap();
    }
    drop(l);
    let l = ouvrir(d.path(), &ancien());
    assert_eq!(l.lire("alloc").unwrap().unwrap(), b"neuves");
    assert_eq!(l.epoque(&vol("data")).unwrap(), 8, "ne recule pas");
    drop(l);
    // Une machine neuve non plus ne reprend rien d'un état copié plus tard.
    let d = tempfile::tempdir().unwrap();
    drop(ouvrir(d.path(), &Store::new(Bus::new(4))));
    let l = ouvrir(d.path(), &ancien());
    assert_eq!(l.lire("alloc").unwrap(), None);
    assert_eq!(l.epoque(&vol("data")).unwrap(), 0);
}

/// Copie du fichier pendant qu'il est ouvert, comme après une coupure.
#[test]
fn write_survives_power_cut() {
    let (d, copie) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let l = ouvrir(d.path(), &Store::new(Bus::new(4)));
    l.ecrire("alloc", b"x").unwrap();
    assert_eq!(l.epoque_suivante(&vol("data")).unwrap(), 1);
    std::fs::copy(d.path().join("local.redb"), copie.path().join("local.redb")).unwrap();
    let l = ouvrir(copie.path(), &Store::new(Bus::new(4)));
    assert_eq!(l.lire("alloc").unwrap().unwrap(), b"x");
    assert_eq!(l.epoque(&vol("data")).unwrap(), 1);
}
