//! Une image ne prend jamais la place promise aux volumes.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ruche_image::{ImageError, ImageStore, Keep, Puller, RootfsLayers, ensure, garder_archives};
use support::{E, TestRegistry, layer};

const MIO: usize = 1 << 20;

fn taille(p: &Path) -> u64 {
    let m = std::fs::symlink_metadata(p).unwrap();
    match m.is_dir() {
        true => std::fs::read_dir(p)
            .unwrap()
            .map(|e| taille(&e.unwrap().path()))
            .sum(),
        false => m.len(),
    }
}

fn couches(dir: &Path) -> usize {
    let d = std::fs::read_dir(dir.join("layers/sha256")).unwrap();
    d.filter(|e| e.as_ref().unwrap().path().is_dir()).count()
}

/// Magasin à qui il reste `libre` octets, tout compris.
fn magasin(dir: &Path, libre: usize) -> ImageStore {
    let ici = dir.to_owned();
    let store = ImageStore::open(dir).unwrap();
    store.with_place(Arc::new(move || {
        Some((libre as u64).saturating_sub(taille(&ici)))
    }))
}

async fn tirer(
    reg: &TestRegistry,
    store: &ImageStore,
    m: &str,
) -> Result<RootfsLayers, ImageError> {
    let p = Puller::new().unwrap();
    let p = p
        .with_endpoint(&reg.registry(), &format!("http://{}", reg.addr))
        .unwrap();
    ensure(&reg.image("app", m), &[reg.registry()], store, &p).await
}

/// Contenu que gzip ne réduit pas.
fn bruit(n: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let suite = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    });
    suite.take(n).collect()
}

#[tokio::test]
async fn image_leaves_room_for_promised_volumes() {
    let reg = TestRegistry::start().await;
    let grosse = reg.put_layer(layer(&[E::File("gros", &bruit(2 * MIO))]));
    let m = reg.put_manifest(reg.config(&["a"]), std::slice::from_ref(&grosse));
    let dir = tempfile::tempdir().unwrap();
    let e = tirer(&reg, &magasin(dir.path(), MIO), &m)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "R0838", "{e}");
    let dit = e.to_string();
    assert!(
        dit.contains("app@sha256:") && dit.contains(&ruche_core::human(grosse.1 as u64)),
        "{dit}"
    );
    assert!(e.help().unwrap().contains("ruche volume"));
    // Refusée sur le manifeste : aucune couche demandée au registre.
    assert_eq!(reg.hits(), 2, "manifeste et configuration seulement");
    // La place revenue, elle passe.
    tirer(&reg, &magasin(dir.path(), 6 * MIO), &m)
        .await
        .unwrap();
}

/// Les archives gardées pour les sauvegardes ne la prennent pas non plus.
#[tokio::test]
async fn kept_archives_leave_room_for_promised_volumes() {
    let reg = TestRegistry::start().await;
    let grosse = reg.put_layer(layer(&[E::File("gros", &bruit(2 * MIO))]));
    let m = reg.put_manifest(reg.config(&["a"]), &[grosse]);
    let dir = tempfile::tempdir().unwrap();
    tirer(&reg, &magasin(dir.path(), 6 * MIO), &m)
        .await
        .unwrap();
    let garder = async |libre| {
        let url = format!("http://{}", reg.addr);
        let p = Puller::new().unwrap().with_endpoint(&reg.registry(), &url);
        let store = magasin(dir.path(), libre);
        garder_archives(
            &reg.image("app", &m),
            &[reg.registry()],
            &store,
            &p.unwrap(),
        )
        .await
    };
    let avant = taille(dir.path());
    let e = garder(3 * MIO).await.unwrap_err();
    assert_eq!(e.code(), "R0838", "{e}");
    assert!(e.to_string().contains("app@sha256:"), "{e}");
    assert_eq!(taille(dir.path()), avant);
    garder(6 * MIO).await.unwrap();
}

#[tokio::test]
async fn compressed_small_unpacked_huge_is_stopped_and_cleaned() {
    let reg = TestRegistry::start().await;
    let petite = reg.put_layer(layer(&[E::File("p", b"p")]));
    let zeros = vec![0u8; 200 * MIO];
    let bombe = reg.put_layer(layer(&[E::File("zeros", &zeros)]));
    assert!(bombe.1 < 2 * MIO, "{}", bombe.1);
    let m = reg.put_manifest(reg.config(&["a"]), &[petite, bombe]);
    let dir = tempfile::tempdir().unwrap();
    let plafond = 80 * MIO;
    let (ici, vu) = (dir.path().to_owned(), Arc::new(AtomicUsize::new(0)));
    let max = vu.clone();
    let store = ImageStore::open(dir.path()).unwrap();
    let store = store.with_place(Arc::new(move || {
        let t = taille(&ici) as usize;
        max.fetch_max(t, Ordering::SeqCst);
        Some(plafond.saturating_sub(t) as u64)
    }));
    let e = tirer(&reg, &store, &m).await.unwrap_err();
    assert_eq!(e.code(), "R0838", "{e}");
    assert!(e.to_string().contains("app@sha256:"), "{e}");
    let vu = vu.load(Ordering::SeqCst);
    assert!(vu < plafond + 40 * MIO, "arrêtée en cours de route : {vu}");
    assert_eq!(couches(dir.path()), 0, "les couches de cet envoi repartent");
    assert!(taille(dir.path()) < MIO as u64);
    // On sait maintenant ce qu'elle demande : plus rien n'est téléchargé.
    let avant = reg.hits();
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    assert_eq!(
        reg.hits(),
        avant + 2,
        "manifeste et configuration seulement"
    );
}

/// Des fichiers vides ne pèsent rien, sauf sur le disque.
#[tokio::test]
async fn a_flood_of_empty_files_is_checked_on_the_way() {
    let reg = TestRegistry::start().await;
    let noms: Vec<String> = (0..20_000).map(|i| format!("f{i}")).collect();
    let vides: Vec<E> = noms.iter().map(|n| E::File(n, b"")).collect();
    let m = reg.put_manifest(reg.config(&["a"]), &[reg.put_layer(layer(&vides))]);
    let dir = tempfile::tempdir().unwrap();
    let fois = Arc::new(AtomicUsize::new(0));
    let n = fois.clone();
    let store = ImageStore::open(dir.path()).unwrap();
    let store = store.with_place(Arc::new(move || {
        // Avant la couche, la place est là ; elle manque en route.
        Some(match n.fetch_add(1, Ordering::SeqCst) {
            0..=2 => u64::MAX,
            _ => 0,
        })
    }));
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    assert_eq!(fois.load(Ordering::SeqCst), 4, "sans attendre la fin");
}

#[tokio::test]
async fn cached_image_is_always_accepted() {
    let reg = TestRegistry::start().await;
    let m = reg.put_manifest(
        reg.config(&["a"]),
        &[reg.put_layer(layer(&[E::File("a", b"a")]))],
    );
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    tirer(&reg, &store, &m).await.unwrap();
    tirer(&reg, &store.with_place(Arc::new(|| Some(0))), &m)
        .await
        .unwrap();
}

/// Celles d'une autre image, et celles qu'un autre tirage attend.
#[tokio::test]
async fn shared_layers_are_not_removed() {
    let reg = TestRegistry::start().await;
    let commune = reg.put_layer(layer(&[E::File("c", b"c")]));
    let autre = reg.put_layer(layer(&[E::File("o", b"o")]));
    let zeros = vec![0u8; 100 * MIO];
    let bombe = reg.put_layer(layer(&[E::File("zeros", &zeros)]));
    let bonne = reg.put_manifest(reg.config(&["a"]), std::slice::from_ref(&commune));
    let lourde = reg.put_manifest(reg.config(&["b"]), &[commune, autre, bombe]);
    let dir = tempfile::tempdir().unwrap();
    let store = magasin(dir.path(), 40 * MIO);
    let r = tirer(&reg, &store, &bonne).await.unwrap();
    assert_eq!(
        tirer(&reg, &store, &lourde).await.unwrap_err().code(),
        "R0838"
    );
    assert!(r.lower_dirs[0].join("c").exists());
    assert_eq!(couches(dir.path()), 1);
    let avant = reg.hits();
    tirer(&reg, &store, &bonne).await.unwrap();
    assert_eq!(reg.hits(), avant, "restée entière");

    // Un second tirage est en cours : ses couches peuvent être celles-ci.
    let dir = tempfile::tempdir().unwrap();
    let store = magasin(dir.path(), 40 * MIO);
    let mut second = Box::pin(tirer(&reg, &store, &bonne));
    let pas = tokio::time::timeout(std::time::Duration::ZERO, &mut second);
    assert!(pas.await.is_err());
    assert_eq!(
        tirer(&reg, &store, &lourde).await.unwrap_err().code(),
        "R0838"
    );
    assert_eq!(couches(dir.path()), 2, "laissées au nettoyage");
    second.await.unwrap();
    let garde = Keep {
        services: [("s".to_owned(), bonne)].into(),
        ..Keep::default()
    };
    store.gc(&garde).unwrap();
    store.gc(&garde).unwrap();
    assert_eq!(couches(dir.path()), 1);
}

#[tokio::test]
async fn without_disk_quota_nothing_changes() {
    let reg = TestRegistry::start().await;
    let c = reg.put_layer(layer(&[E::File("a", &bruit(MIO))]));
    let m = reg.put_manifest(reg.config(&["a"]), &[c]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    tirer(&reg, &store.with_place(Arc::new(|| None)), &m)
        .await
        .unwrap();
}

/// Ce qu'on a appris d'une couche ne compte plus une fois les autres posées.
#[tokio::test]
async fn a_refused_image_passes_once_there_is_room() {
    let reg = TestRegistry::start().await;
    let base = reg.put_layer(layer(&[E::File("b", &bruit(30 * MIO))]));
    let zeros = vec![0u8; 70 * MIO];
    let bombe = reg.put_layer(layer(&[E::File("zeros", &zeros)]));
    let m = reg.put_manifest(reg.config(&["a"]), &[base, bombe]);
    let dir = tempfile::tempdir().unwrap();
    let libre = Arc::new(AtomicUsize::new(80 * MIO));
    let (ici, n) = (dir.path().to_owned(), libre.clone());
    let store = ImageStore::open(dir.path()).unwrap();
    let store = store.with_place(Arc::new(move || {
        let n = n.load(Ordering::SeqCst) as u64;
        Some(n.saturating_sub(taille(&ici)))
    }));
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    libre.store(105 * MIO, Ordering::SeqCst);
    tirer(&reg, &store, &m).await.unwrap();
}

/// Chaque couche tient seule, pas les deux : au second essai, rien n'est
/// téléchargé, et la place demandée ne compte pas l'archive.
#[tokio::test]
async fn a_refused_image_is_not_downloaded_again() {
    let reg = TestRegistry::start().await;
    let zeros = vec![0u8; 60 * MIO];
    let a = reg.put_layer(layer(&[E::File("a", &zeros)]));
    let b = reg.put_layer(layer(&[E::File("b", &zeros)]));
    let m = reg.put_manifest(reg.config(&["a"]), &[a, b]);
    let dir = tempfile::tempdir().unwrap();
    let store = magasin(dir.path(), 90 * MIO);
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    let avant = reg.hits();
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    assert_eq!(
        reg.hits(),
        avant + 2,
        "manifeste et configuration seulement"
    );
}

/// Deux tirages peuvent passer ensemble le premier contrôle.
#[tokio::test]
async fn a_download_stops_when_room_runs_out() {
    let reg = TestRegistry::start().await;
    let grosse = reg.put_layer(layer(&[E::File("gros", &bruit(90 * MIO))]));
    let m = reg.put_manifest(reg.config(&["a"]), &[grosse]);
    let dir = tempfile::tempdir().unwrap();
    let (ici, fois) = (dir.path().to_owned(), Arc::new(AtomicUsize::new(0)));
    let max = Arc::new(AtomicUsize::new(0));
    let vu = max.clone();
    let store = ImageStore::open(dir.path()).unwrap();
    let store = store.with_place(Arc::new(move || {
        vu.fetch_max(taille(&ici) as usize, Ordering::SeqCst);
        // La place est prise par un autre, une fois le tirage commencé.
        Some(match fois.fetch_add(1, Ordering::SeqCst) {
            0 | 1 => u64::MAX,
            _ => 0,
        })
    }));
    assert_eq!(tirer(&reg, &store, &m).await.unwrap_err().code(), "R0838");
    assert!(max.load(Ordering::SeqCst) < 40 * MIO, "arrêté en route");
}
