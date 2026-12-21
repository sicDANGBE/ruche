use ruche_reconcile::fencing::{FenceError, acquire};
use ruche_state::{Options, StateNode, VolumeKey};

fn vol(name: &str) -> VolumeKey {
    VolumeKey {
        namespace: "e/data".parse().unwrap(),
        service: "pg".parse().unwrap(),
        volume: name.parse().unwrap(),
    }
}

#[tokio::test]
async fn acquire_requires_previous_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let state = StateNode::open(dir.path(), 1, Options::default())
        .await
        .unwrap();
    let err = acquire(&state, vol("data"), false).await.unwrap_err();
    assert!(matches!(err, FenceError::PreviousRunning(_)), "{err}");
    assert_eq!(err.code(), "R0601");
    assert_eq!(state.read().fence(&vol("data")), 0, "rien n'est incrémenté");
    state.shutdown().await;
}

#[tokio::test]
async fn epoch_increases() {
    let dir = tempfile::tempdir().unwrap();
    let state = StateNode::open(dir.path(), 1, Options::default())
        .await
        .unwrap();
    let a = acquire(&state, vol("data"), true).await.unwrap();
    let b = acquire(&state, vol("data"), true).await.unwrap();
    let other = acquire(&state, vol("wal"), true).await.unwrap();
    assert!(b > a, "{a} puis {b}");
    assert_eq!(other, 1, "un compteur par volume");
    state.shutdown().await;
}
