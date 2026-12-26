mod support;

use std::path::Path;

use ruche_image::{ImageError, ImageStore, Puller, ensure};
use support::{E, INDEX, TestRegistry, arch, layer};

fn puller(reg: &TestRegistry) -> Puller {
    Puller::new()
        .unwrap()
        .with_endpoint(&reg.registry(), &format!("http://{}", reg.addr))
        .unwrap()
}

fn base_layer(reg: &TestRegistry) -> (String, usize) {
    reg.put_layer(layer(&[
        E::Dir("etc"),
        E::File("etc/os-release", b"ID=test\n"),
        E::File("bin/sh", b"#!fake\n"),
    ]))
}

fn layer_dirs(store_dir: &Path) -> usize {
    std::fs::read_dir(store_dir.join("layers/sha256"))
        .map(|d| d.filter(|e| e.as_ref().unwrap().path().is_dir()).count())
        .unwrap_or(0)
}

#[tokio::test]
async fn registry_not_allowed_refused() {
    let reg = TestRegistry::start().await;
    let l = base_layer(&reg);
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let err = ensure(
        &reg.image("app", &m),
        &["ghcr.io".into()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, ImageError::RegistryNotAllowed { .. }),
        "{err}"
    );
    assert_eq!(err.code(), "R0300");
    assert!(err.to_string().contains("ghcr.io"), "{err}");
    assert_eq!(reg.hits(), 0, "aucune requête ne doit partir");

    let err = ensure(&reg.image("app", &m), &[], &store, &puller(&reg))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ImageError::RegistryNotAllowed { .. }),
        "liste vide = rien d'autorisé"
    );
}

#[tokio::test]
async fn digest_mismatch_refused() {
    let reg = TestRegistry::start().await;
    let good = layer(&[E::File("a", b"vrai")]);
    // Même taille, un octet changé.
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xff;
    let d = reg.put_raw(support::LAYER_GZIP, &good, bad);
    let m = reg.put_manifest(reg.config(&["sh"]), &[(d, good.len())]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let err = ensure(
        &reg.image("app", &m),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ImageError::DigestMismatch { .. }), "{err}");
    assert_eq!(err.code(), "R0301");
    assert_eq!(
        layer_dirs(dir.path()),
        0,
        "rien d'altéré ne reste dans le magasin"
    );

    // Couche plus longue qu'annoncé : coupée dès le dépassement.
    let mut long = good.clone();
    long.extend_from_slice(&[0u8; 64]);
    let d = reg.put_raw(support::LAYER_GZIP, b"declared", long);
    let m = reg.put_manifest(reg.config(&["sh"]), &[(d, good.len())]);
    let err = ensure(
        &reg.image("app", &m),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), "R0308", "{err}");
    assert_eq!(layer_dirs(dir.path()), 0);

    // Manifeste altéré : l'empreinte demandée ne correspond pas.
    let m2 = reg.put_raw(support::MANIFEST, b"autre chose", b"{}".to_vec());
    let err = ensure(
        &reg.image("app", &m2),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ImageError::DigestMismatch { .. }), "{err}");
}

#[tokio::test]
async fn layers_deduplicated() {
    let reg = TestRegistry::start().await;
    let base = base_layer(&reg);
    let a = reg.put_layer(layer(&[E::File("app/a", b"a")]));
    let b = reg.put_layer(layer(&[E::File("app/b", b"b")]));
    let ma = reg.put_manifest(reg.config(&["a"]), &[base.clone(), a]);
    let mb = reg.put_manifest(reg.config(&["b"]), &[base, b]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let p = puller(&reg);
    let ra = ensure(&reg.image("a", &ma), &[reg.registry()], &store, &p)
        .await
        .unwrap();
    let rb = ensure(&reg.image("b", &mb), &[reg.registry()], &store, &p)
        .await
        .unwrap();
    assert_eq!(layer_dirs(dir.path()), 3);
    // Ordre overlay : couche du haut d'abord.
    assert_eq!(ra.lower_dirs.len(), 2);
    assert_eq!(
        ra.lower_dirs[1], rb.lower_dirs[1],
        "même dossier pour la couche commune"
    );
    assert_eq!(ra.config.cmd, vec!["a".to_string()]);
    assert_eq!(ra.config.working_dir.as_deref(), Some("/srv"));
    assert_eq!(ra.config.user.as_deref(), Some("999"));
    assert_eq!(ra.config.env, vec!["PATH=/usr/bin".to_string()]);
    assert!(ra.lookup("etc/os-release").is_some());
    assert!(ra.lookup("app/a").is_some());
    assert!(ra.lookup("app/b").is_none());
}

#[tokio::test]
async fn whiteouts_applied() {
    let reg = TestRegistry::start().await;
    let l1 = reg.put_layer(layer(&[
        E::File("etc/a", b"1"),
        E::File("etc/b", b"2"),
        E::File("d/x", b"x"),
    ]));
    let l2 = reg.put_layer(layer(&[
        E::File("etc/.wh.a", b""),
        E::File("d/.wh..wh..opq", b""),
        E::File("d/y", b"y"),
    ]));
    let m = reg.put_manifest(reg.config(&["sh"]), &[l1, l2]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let r = ensure(
        &reg.image("w", &m),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap();
    assert!(r.lookup("etc/a").is_none(), ".wh.a supprime etc/a");
    assert!(r.lookup("etc/b").is_some());
    assert!(
        r.lookup("d/x").is_none(),
        "dossier opaque cache la couche du dessous"
    );
    assert!(r.lookup("d/y").is_some());
    // Le marqueur n'apparaît pas comme fichier ordinaire.
    assert!(r.lookup("etc/.wh.a").is_none());
}

#[tokio::test]
async fn path_traversal_in_layer_refused() {
    let reg = TestRegistry::start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let p = puller(&reg);

    let l = reg.put_layer(layer(&[E::RawFile("../../etc/passwd", b"root::0:0")]));
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let err = ensure(&reg.image("t", &m), &[reg.registry()], &store, &p)
        .await
        .unwrap_err();
    assert!(matches!(err, ImageError::PathTraversal { .. }), "{err}");
    assert_eq!(err.code(), "R0302");

    // Écriture à travers un lien symbolique posé dans la même couche.
    let l = reg.put_layer(layer(&[
        E::Symlink("evil", "/etc"),
        E::File("evil/passwd", b"x"),
    ]));
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let err = ensure(&reg.image("t", &m), &[reg.registry()], &store, &p)
        .await
        .unwrap_err();
    assert!(matches!(err, ImageError::PathTraversal { .. }), "{err}");
    assert_eq!(layer_dirs(dir.path()), 0);
}

#[tokio::test]
async fn second_ensure_needs_no_network() {
    let reg = TestRegistry::start().await;
    let l = base_layer(&reg);
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let dir = tempfile::tempdir().unwrap();
    let image = reg.image("app", &m);
    {
        let store = ImageStore::open(dir.path()).unwrap();
        ensure(&image, &[reg.registry()], &store, &puller(&reg))
            .await
            .unwrap();
    }
    let before = reg.hits();
    let store = ImageStore::open(dir.path()).unwrap();
    let r = ensure(&image, &[reg.registry()], &store, &puller(&reg))
        .await
        .unwrap();
    assert_eq!(
        reg.hits(),
        before,
        "image déjà en magasin : aucun accès réseau"
    );
    assert!(r.lookup("bin/sh").is_some());
}

#[tokio::test]
async fn anonymous_bearer_token_is_fetched() {
    let reg = TestRegistry::start().await;
    reg.require_token("t0k3n");
    let l = base_layer(&reg);
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let r = ensure(
        &reg.image("app", &m),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap();
    assert!(r.lookup("etc/os-release").is_some());
}

#[tokio::test]
async fn index_picks_current_platform() {
    let reg = TestRegistry::start().await;
    let l = base_layer(&reg);
    let m = reg.put_manifest(reg.config(&["sh"]), &[l]);
    let other = reg.put_manifest(reg.config(&["autre"]), &[]);
    let other_arch = if arch() == "amd64" { "arm64" } else { "amd64" };
    let index = serde_json::json!({
        "schemaVersion": 2, "mediaType": INDEX,
        "manifests": [
            {"mediaType": support::MANIFEST, "digest": other, "size": 1,
             "platform": {"architecture": other_arch, "os": "linux"}},
            {"mediaType": support::MANIFEST, "digest": m, "size": 1,
             "platform": {"architecture": arch(), "os": "linux"}}
        ]
    });
    let i = reg.put(INDEX, serde_json::to_vec(&index).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let r = ensure(
        &reg.image("app", &i),
        &[reg.registry()],
        &store,
        &puller(&reg),
    )
    .await
    .unwrap();
    assert_eq!(r.config.cmd, vec!["sh".to_string()]);
}

#[tokio::test]
async fn plain_http_only_for_loopback() {
    let err = Puller::new()
        .unwrap()
        .with_endpoint("r.example", "http://10.0.0.1:5000")
        .unwrap_err();
    assert_eq!(err.code(), "R0303");
}

#[tokio::test]
async fn gc_removes_unreferenced_layers() {
    let reg = TestRegistry::start().await;
    let base = base_layer(&reg);
    let a = reg.put_layer(layer(&[E::File("a", b"a")]));
    let ma = reg.put_manifest(reg.config(&["a"]), &[base.clone(), a]);
    let mb = reg.put_manifest(reg.config(&["b"]), &[base]);
    let dir = tempfile::tempdir().unwrap();
    let store = ImageStore::open(dir.path()).unwrap();
    let p = puller(&reg);
    ensure(&reg.image("a", &ma), &[reg.registry()], &store, &p)
        .await
        .unwrap();
    ensure(&reg.image("b", &mb), &[reg.registry()], &store, &p)
        .await
        .unwrap();
    let removed = store.gc(std::slice::from_ref(&mb)).unwrap();
    assert_eq!(removed, 1);
    assert_eq!(layer_dirs(dir.path()), 1);
}
