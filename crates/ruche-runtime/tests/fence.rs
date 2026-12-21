use ruche_runtime::volume::{Stale, check_fence, write_fence};

#[test]
fn stale_epoch_refused() {
    let d = tempfile::tempdir().unwrap();
    let vol = d.path().join("data");
    std::fs::create_dir(&vol).unwrap();
    assert!(check_fence(&vol, 0).is_ok(), "aucune époque : libre");
    write_fence(&vol, 3).unwrap();
    assert!(check_fence(&vol, 3).is_ok());
    assert!(check_fence(&vol, 4).is_ok());
    assert_eq!(
        check_fence(&vol, 2),
        Err(Stale {
            mine: 2,
            current: 3
        })
    );
    assert!(
        d.path().join("data.fence").exists(),
        "à côté du volume, hors du montage"
    );
    assert_eq!(
        std::fs::read_dir(&vol).unwrap().count(),
        0,
        "rien dans le volume"
    );
}
