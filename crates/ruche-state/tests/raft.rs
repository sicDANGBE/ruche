use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ruche_config::{Kind, Object, load};
use ruche_state::{Applied, Command, Options, StateError, StateNode};

fn web(name: &str) -> Command {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"a/x\"\n[image]\nref = \"docker.io/x/y@sha256:{}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n",
        "0".repeat(64)
    );
    let o: Object = load(Path::new("t.toml"), &src).unwrap().object;
    Command::Put(Box::new(o))
}

fn opts(snapshot_every: u64) -> Options {
    Options {
        snapshot_every,
        ..Options::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_member_commits() {
    let dir = tempfile::tempdir().unwrap();
    let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
    let mut last = Applied::NotFound;
    for i in 0..100 {
        last = node.write(web(&format!("s{i}"))).await.unwrap();
    }
    assert_eq!(last, Applied::Put { revision: 100 });
    assert_eq!(node.read().revision(), 100);
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_replays_log() {
    let dir = tempfile::tempdir().unwrap();
    {
        let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
        for i in 0..20 {
            node.write(web(&format!("s{i}"))).await.unwrap();
        }
        node.shutdown().await;
    }
    let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    assert_eq!(node.read().revision(), 20);
    assert_eq!(node.read().list(Kind::Service, None).len(), 20);
    assert_eq!(
        node.write(web("encore")).await.unwrap(),
        Applied::Put { revision: 21 }
    );
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_then_compact() {
    let dir = tempfile::tempdir().unwrap();
    {
        let node = StateNode::open(dir.path(), 1, opts(50)).await.unwrap();
        for i in 0..120 {
            node.write(web(&format!("s{i}"))).await.unwrap();
        }
        let mut purged = false;
        for _ in 0..50 {
            let stats = node.disk_stats().unwrap();
            if stats.snapshot_present && stats.log_entries < 120 {
                purged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            purged,
            "aucun instantané ou journal non compacté : {:?}",
            node.disk_stats()
        );
        node.shutdown().await;
    }
    let node = StateNode::open(dir.path(), 1, opts(50)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    assert_eq!(node.read().revision(), 120);
    node.shutdown().await;
}

/// Aide lancée dans un processus séparé : écrit puis s'arrête brutalement.
#[test]
#[ignore = "aide de abrupt_stop_recovers_committed_writes"]
fn crash_helper() {
    let Ok(dir) = std::env::var("RUCHE_CRASH_DIR") else {
        return;
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let node = StateNode::open(Path::new(&dir), 1, opts(10_000))
            .await
            .unwrap();
        for i in 0..10 {
            node.write(web(&format!("s{i}"))).await.unwrap();
        }
    });
    std::process::abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abrupt_stop_recovers_committed_writes() {
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["crash_helper", "--exact", "--ignored", "--nocapture"])
        .env("RUCHE_CRASH_DIR", dir.path())
        .status()
        .unwrap();
    assert!(!status.success(), "l'aide devait s'arrêter brutalement");
    let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    assert_eq!(node.read().revision(), 10);
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupted_file_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    {
        let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
        node.write(web("a")).await.unwrap();
        node.shutdown().await;
    }
    let f = dir.path().join("raft.redb");
    let len = std::fs::metadata(&f).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&f)
        .unwrap()
        .set_len(len / 3)
        .unwrap();
    let err = StateNode::open(dir.path(), 1, opts(10_000))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("raft.redb"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batched_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let node = Arc::new(StateNode::open(dir.path(), 1, opts(100_000)).await.unwrap());
    let before = node.disk_stats().unwrap().commits;
    let mut tasks = Vec::new();
    for i in 0..500 {
        let n = node.clone();
        tasks.push(tokio::spawn(async move {
            n.write(web(&format!("s{i}"))).await.unwrap()
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let commits = node.disk_stats().unwrap().commits - before;
    assert!(commits < 500, "{commits} commits pour 500 écritures");
    assert_eq!(node.read().revision(), 500);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blobs_survive_restart_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    {
        let node = StateNode::open(dir.path(), 1, opts(5)).await.unwrap();
        let r = node
            .write(Command::PutBlob {
                key: "nskey/plateforme".into(),
                value: vec![1, 2, 3],
            })
            .await
            .unwrap();
        assert_eq!(r, Applied::Blob);
        node.write(Command::PutBlob {
            key: "acme/compte".into(),
            value: vec![9],
        })
        .await
        .unwrap();
        for i in 0..10 {
            node.write(web(&format!("s{i}"))).await.unwrap();
        }
        assert_eq!(
            node.read().revision(),
            10,
            "les blobs ne changent pas la révision des objets"
        );
        node.shutdown().await;
    }
    let node = StateNode::open(dir.path(), 1, opts(5)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    assert_eq!(node.read().blob("nskey/plateforme"), Some(&[1u8, 2, 3][..]));
    assert_eq!(node.read().blob("absent"), None);
    let keys: Vec<String> = node.read().blob_keys("acme/").map(str::to_string).collect();
    assert_eq!(keys, vec!["acme/compte".to_string()]);
    node.shutdown().await;
}

/// État écrit par le jalon 1 (instantané puis journal) : il s'ouvre tel quel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opens_milestone1_state() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jalon1-raft.redb");
    std::fs::copy(fixture, dir.path().join("raft.redb")).unwrap();
    let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    {
        let s = node.read();
        assert_eq!(s.revision(), 9);
        for (kind, n) in [
            (Kind::Namespace, 1),
            (Kind::Service, 3),
            (Kind::Porte, 2),
            (Kind::Envol, 1),
            (Kind::Secret, 1),
            (Kind::Policy, 1),
        ] {
            assert_eq!(s.list(kind, None).len(), n, "{kind}");
        }
        for v in s.list(Kind::Service, None) {
            let Object::Service(svc) = &v.value else {
                unreachable!()
            };
            assert!(!svc.trace, "{} : traçage refusé par défaut", svc.name);
            assert!(svc.secret_files.is_empty());
        }
        let Object::Secret(sec) = &s.list(Kind::Secret, None)[0].value else {
            unreachable!()
        };
        assert_eq!(sec.usage, ruche_config::Usage::Service);
        assert_eq!((sec.generated, sec.modified), (None, None));
        assert_eq!(s.blob("nskey/plateforme").map(<[u8]>::len), Some(40));
    }
    assert_eq!(
        node.write(web("suite")).await.unwrap(),
        Applied::Put { revision: 10 }
    );
    node.shutdown().await;
}

/// Une valeur remplacée ne doit plus se trouver nulle part dans le fichier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forgotten_values_leave_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("raft.redb");
    let holds = |needle: &[u8]| {
        let b = std::fs::read(&file).unwrap();
        b.windows(needle.len()).any(|w| w == needle)
    };
    let (old, new) = (
        b"ancienne-valeur-0123".to_vec(),
        b"nouvelle-valeur-4567".to_vec(),
    );
    let node = StateNode::open(dir.path(), 1, opts(10)).await.unwrap();
    for i in 0..30 {
        node.write(web(&format!("s{i}"))).await.unwrap();
        let (key, value) = (format!("k{}", i % 3), old.clone());
        node.write(Command::PutBlob { key, value }).await.unwrap();
    }
    let all = (0..3).map(|i| (format!("k{i}"), new.clone())).collect();
    assert_eq!(
        node.write(Command::PutBlobs(all)).await.unwrap(),
        Applied::Blob
    );
    assert!(holds(&old), "le test ne prouve rien sans reste");
    // Une sauvegarde par lien dur ne doit pas être effacée.
    let backup = dir.path().join("copie");
    std::fs::hard_link(&file, &backup).unwrap();

    node.forget_past().await.unwrap();
    assert!(!holds(&old), "ancienne valeur encore dans le fichier");
    assert!(holds(&new));
    // La valeur en service, toujours là si rien n'a été effacé : l'ancienne, elle,
    // a pu être recouverte par la purge du journal, avant la réécriture.
    let kept = std::fs::read(&backup).unwrap();
    assert!(kept.windows(new.len()).any(|w| w == new));
    std::fs::remove_file(&backup).unwrap();

    // Une deuxième fois sans rien de neuf, puis on écrit et on relit.
    node.forget_past().await.unwrap();
    node.write(web("apres")).await.unwrap();
    node.shutdown().await;
    // Reste d'une réécriture coupée.
    std::fs::write(dir.path().join("raft.neuf"), "moitié").unwrap();
    let node = StateNode::open(dir.path(), 1, opts(10_000)).await.unwrap();
    node.wait_applied(Duration::from_secs(5)).await.unwrap();
    assert_eq!(node.read().revision(), 31);
    assert_eq!(node.read().blob("k2"), Some(&new[..]));
    assert!(!dir.path().join("raft.neuf").exists());
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_state_takes_no_change() {
    let d = tempfile::tempdir().unwrap();
    let n = StateNode::open(d.path(), 1, Options::default())
        .await
        .unwrap();
    let c = || Command::PutBlob {
        key: "a".into(),
        value: vec![1],
    };
    n.geler(true).await;
    assert!(matches!(n.write(c()).await, Err(StateError::Gelee)));
    let audit = Command::AuditHead {
        seq: 1,
        hash: [0; 32],
    };
    n.write(audit).await.unwrap();
    n.geler(false).await;
    n.write(c()).await.unwrap();
}
