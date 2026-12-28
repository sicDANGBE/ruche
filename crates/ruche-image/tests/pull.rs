mod support;

use std::path::Path;

use ruche_image::{ImageError, ImageStore, Keep, Puller, Swept, ensure};
use support::{E, INDEX, TestRegistry, arch, layer, sweep};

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

/// Avant de remonter un serveur : ce que le registre n'a plus se sait sans rien tirer.
#[tokio::test]
async fn registry_says_what_it_still_has() {
    let reg = TestRegistry::start().await;
    let m = reg.put_manifest(reg.config(&["sh"]), &[]);
    let index = |arch: &str| {
        let v = serde_json::json!({
            "schemaVersion": 2, "mediaType": INDEX,
            "manifests": [{"mediaType": support::MANIFEST, "digest": m, "size": 1,
                "platform": {"architecture": arch, "os": "linux"}}]
        });
        reg.put(INDEX, serde_json::to_vec(&v).unwrap())
    };
    let voir =
        async |digest: &str| ruche_image::presente(&reg.image("app", digest), &puller(&reg)).await;
    voir(&m).await.unwrap();
    voir(&index(arch())).await.unwrap();
    let r = voir(&index("autre")).await;
    assert!(matches!(r, Err(ImageError::NoPlatform { .. })), "{r:?}");
    let absente = format!("sha256:{}", "0".repeat(64));
    assert!(voir(&absente).await.is_err());
}

#[tokio::test]
async fn a_tag_gives_the_digest_it_names_now() {
    let reg = TestRegistry::start().await;
    let p = puller(&reg);
    let (un, deux) = (
        reg.put_manifest(reg.config(&["un"]), &[]),
        reg.put_manifest(reg.config(&["deux"]), &[]),
    );
    let nom = format!("{}/equipe/app", reg.registry());
    let permis = [reg.registry()];
    let voir = async |image: &str, permis: &[String]| {
        ruche_image::empreinte(&image.parse()?, permis, &p).await
    };
    let v1 = format!("{nom}:v1");
    for m in [un, deux] {
        reg.tag("v1", &m);
        let vu = voir(&v1, &permis).await.unwrap();
        assert_eq!(vu, format!("{nom}@{m}"));
        assert!(vu.parse::<ruche_config::ImageRef>().is_ok());
    }
    let avant = reg.hits();
    assert_eq!(voir(&v1, &[]).await.unwrap_err().code(), "R0300");
    for faux in [
        &nom,
        &format!("{nom}:"),
        &format!("{nom}:a/b"),
        &format!("{nom}:a?b"),
        &format!("{nom}@sha256:00"),
        "local/x:1",
    ] {
        let e = voir(faux, &permis).await.unwrap_err();
        assert!(matches!(e, ImageError::InvalidReference(_)), "{faux} : {e}");
    }
    assert_eq!(reg.hits(), avant, "rien n'est demandé au registre");
    assert!(voir(&format!("{nom}:v2"), &permis).await.is_err());
}

#[tokio::test]
async fn plain_http_only_for_loopback() {
    let err = Puller::new()
        .unwrap()
        .with_endpoint("r.example", "http://10.0.0.1:5000")
        .unwrap_err();
    assert_eq!(err.code(), "R0303");
}

/// Deux images qui partagent une couche, déjà notées par un premier passage.
struct Shared {
    dir: tempfile::TempDir,
    store: ImageStore,
    reg: TestRegistry,
    a: String,
    b: String,
}

const WEEK: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

impl Shared {
    async fn new() -> Self {
        let reg = TestRegistry::start().await;
        let base = base_layer(&reg);
        let own = reg.put_layer(layer(&[E::File("a", b"a")]));
        let a = reg.put_manifest(reg.config(&["a"]), &[base.clone(), own]);
        let b = reg.put_manifest(reg.config(&["b"]), &[base]);
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::open(dir.path()).unwrap();
        let s = Shared {
            dir,
            store,
            reg,
            a,
            b,
        };
        s.pull(&s.a).await;
        s.pull(&s.b).await;
        s
    }

    async fn pull(&self, digest: &str) {
        let allowed = [self.reg.registry()];
        let image = self.reg.image("x", digest);
        ensure(&image, &allowed, &self.store, &puller(&self.reg))
            .await
            .unwrap();
    }

    fn gc(&self, services: &[(&str, &str)], recent: std::time::Duration) -> Swept {
        let services = services.iter().map(|(s, d)| ((*s).into(), (*d).into()));
        let keep = Keep {
            services: services.collect(),
            recent,
            ..Keep::default()
        };
        self.store.gc(&keep).unwrap().expect("aucun tirage")
    }

    fn record(&self, digest: &str) -> std::path::PathBuf {
        let hex = digest.trim_start_matches("sha256:");
        self.dir.path().join(format!("images/sha256/{hex}.json"))
    }

    /// Image servie pour la dernière fois il y a huit jours.
    fn old(&self, digest: &str) {
        let f = std::fs::File::open(self.record(digest)).unwrap();
        let then = std::time::SystemTime::now() - WEEK - WEEK / 7;
        f.set_modified(then).unwrap();
    }
}

#[tokio::test]
async fn gc_removes_unreferenced_layers() {
    let s = Shared::new().await;
    let removed = sweep(&s.store, &[&s.b]);
    assert_eq!((removed.images, removed.layers), (1, 1));
    assert!(removed.bytes > 0);
    assert_eq!(layer_dirs(s.dir.path()), 1);
    assert!(!s.record(&s.a).exists());
    let hits = s.reg.hits();
    s.pull(&s.b).await;
    assert_eq!(s.reg.hits(), hits, "celle qui sert est restée entière");
    s.pull(&s.a).await;
    assert_eq!(layer_dirs(s.dir.path()), 2, "l'autre revient du registre");
}

/// Après une mise à jour de Ruche, les images d'avant ont toutes l'air vieilles.
#[tokio::test]
async fn first_gc_removes_nothing_and_starts_the_clock() {
    let s = Shared::new().await;
    s.old(&s.a);
    s.old(&s.b);
    assert_eq!(s.gc(&[], WEEK), Swept::default());
    assert_eq!(s.gc(&[], WEEK), Swept::default(), "le délai part de là");
    s.old(&s.a);
    assert_eq!(s.gc(&[], WEEK).images, 1);
}

#[tokio::test]
async fn gc_keeps_the_previous_version_and_recent_images() {
    let s = Shared::new().await;
    s.gc(&[("web", &s.a)], WEEK);
    s.store.started("web", &s.b).unwrap();
    s.old(&s.a);
    assert_eq!(s.gc(&[("web", &s.b)], WEEK).images, 0, "version précédente");
    // Le service parti, sa dernière image reste encore une semaine.
    assert_eq!(s.gc(&[], WEEK).images, 0);
    // Une image relue vient de servir.
    s.old(&s.a);
    s.pull(&s.a).await;
    assert_eq!(s.gc(&[], WEEK).images, 0);
    s.old(&s.a);
    s.old(&s.b);
    assert_eq!(s.gc(&[], WEEK).images, 2);
}

/// Une session de débogage, ou une instance dont on ignore le service.
#[tokio::test]
async fn gc_keeps_mounted_layers() {
    let s = Shared::new().await;
    s.gc(&[], WEEK);
    let dir = s.dir.path().join("layers/sha256");
    let names = std::fs::read_dir(&dir).unwrap().flatten();
    let hex = |e: std::fs::DirEntry| e.file_name().into_string().unwrap();
    let layers = names.filter(|e| e.path().is_dir()).map(hex).collect();
    let keep = Keep {
        layers,
        ..Keep::default()
    };
    let done = s.store.gc(&keep).unwrap().unwrap();
    assert_eq!((done.images, done.layers), (2, 0));
    assert_eq!(layer_dirs(s.dir.path()), 2);
    let done = s.store.gc(&Keep::default()).unwrap().unwrap();
    assert_eq!(done.layers, 2, "démontées, elles partent");
}

#[tokio::test]
async fn gc_removes_nothing_when_a_record_is_unreadable() {
    let s = Shared::new().await;
    s.gc(&[], WEEK);
    std::fs::write(s.record(&s.a), b"{").unwrap();
    assert!(s.store.gc(&Keep::default()).is_err());
    assert_eq!(layer_dirs(s.dir.path()), 2);
    assert!(s.record(&s.b).exists());
}

/// Une couche posée, dont l'image n'est pas encore enregistrée.
#[tokio::test]
async fn gc_waits_for_pulls_and_spares_their_leftovers() {
    let s = Shared::new().await;
    s.gc(&[], WEEK);
    let extra = s.reg.put_layer(layer(&[E::File("c", b"c")]));
    let lost = ("sha256:".to_owned() + &"1".repeat(64), 10);
    let c = s.reg.put_manifest(s.reg.config(&["c"]), &[extra, lost]);
    let image = s.reg.image("x", &c);
    let allowed = [s.reg.registry()];
    let p = puller(&s.reg);
    let mut pull = Box::pin(ensure(&image, &allowed, &s.store, &p));
    // Un premier pas suffit : le tirage est en cours.
    let step = tokio::time::timeout(std::time::Duration::ZERO, &mut pull);
    assert!(step.await.is_err());
    assert_eq!(s.store.gc(&Keep::default()).unwrap(), None);
    assert!(pull.await.is_err(), "une couche manque au registre");
    assert_eq!(layer_dirs(s.dir.path()), 3);
    s.gc(&[], WEEK);
    assert_eq!(layer_dirs(s.dir.path()), 3, "reprise au prochain essai");
    s.gc(&[], std::time::Duration::ZERO);
    assert_eq!(layer_dirs(s.dir.path()), 0);
}
