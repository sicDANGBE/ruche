use ruche_reconcile::fencing::{FenceError, acquire};
use ruche_state::{Bus, Local, Store, VolumeKey};

fn vol(name: &str) -> VolumeKey {
    VolumeKey {
        namespace: "e/data".parse().unwrap(),
        service: "pg".parse().unwrap(),
        volume: name.parse().unwrap(),
    }
}

#[test]
fn acquire_requires_previous_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::ouvrir(dir.path(), &Store::new(Bus::new(1))).unwrap();
    let err = acquire(&local, &vol("data"), false).unwrap_err();
    assert!(matches!(err, FenceError::PreviousRunning(_)), "{err}");
    assert_eq!(err.code(), "R0601");
    assert_eq!(
        local.epoque(&vol("data")).unwrap(),
        0,
        "rien n'est incrémenté"
    );
}

#[test]
fn epoch_increases() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::ouvrir(dir.path(), &Store::new(Bus::new(1))).unwrap();
    let a = acquire(&local, &vol("data"), true).unwrap();
    let b = acquire(&local, &vol("data"), true).unwrap();
    let other = acquire(&local, &vol("wal"), true).unwrap();
    assert!(b > a, "{a} puis {b}");
    assert_eq!(other, 1, "un compteur par volume");
}
