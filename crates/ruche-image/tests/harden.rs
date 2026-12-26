//! `ruche harden` : la couche de correction et l'image obtenue.
mod pulled;
mod support;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use pulled::{Pulled, pull_with};
use ruche_config::ImageRef;
use ruche_image::{
    Change, HardenOptions, ImageError, LABEL_SOURCE, LABEL_TMPFS, LABEL_VOLUMES, RootfsLayers,
    Status, Verdict, check, declared, ensure, ensure_facts, harden, plan,
};
use serde_json::json;
use support::E;

const PASSWD: &[u8] = b"root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000::/srv:/bin/sh\n";

/// Image `local/…` faite de `p`, pour le namespace `maison`.
async fn hardened(p: &Pulled, o: &HardenOptions) -> ImageRef {
    let changes = plan(&p.layers, &p.facts().await, o);
    let d = harden(&p.store, &p.image, &changes).unwrap();
    p.store.grant(&d, "maison").unwrap();
    format!("local/web@{d}").parse().unwrap()
}

async fn open(p: &Pulled, i: &ImageRef) -> (RootfsLayers, Vec<Verdict>) {
    let allowed = ["local/maison".to_owned()];
    let l = ensure(i, &allowed, &p.store, &p.puller).await.unwrap();
    let f = ensure_facts(i, &allowed, &p.store, &p.puller)
        .await
        .unwrap();
    let v = check(&l, &f, true);
    (l, v)
}

fn missed(v: &[Verdict]) -> Vec<String> {
    let v = v.iter().filter(|v| v.status == Status::Manque);
    v.map(|v| format!("{} {:?}", v.rule, v.details)).collect()
}

/// Image avec root, setuid, capacités et chemins ouverts à tous.
async fn dirty() -> Pulled {
    pull_with(
        json!({ "Cmd": ["srv"], "Volumes": {"/data": {}} }),
        &[
            &[
                E::File("etc/passwd", PASSWD),
                E::Mode("usr/bin/su", 0o4755, b"SU"),
                E::Caps("usr/bin/ping", b"PING"),
                E::DirMode("data", 0o777),
                E::DirMode("opt", 0o750),
                E::Mode("opt/open", 0o666, b"OPEN"),
            ],
            &[E::File("srv", b"x")],
        ],
    )
    .await
}

#[tokio::test]
async fn hardened_image_passes_profile() {
    let p = dirty().await;
    let before = check(&p.layers, &p.facts().await, true);
    assert_eq!(missed(&before).len(), 4, "{before:?}");
    let (l, v) = open(&p, &hardened(&p, &HardenOptions::default()).await).await;
    assert_eq!(missed(&v), Vec::<String>::new());

    // Même contenu, droits corrigés ; les dossiers traversés gardent les leurs.
    let mode = |p: &str| {
        let m = std::fs::symlink_metadata(l.lookup(p).unwrap()).unwrap();
        m.permissions().mode() & 0o7777
    };
    assert_eq!(l.read("usr/bin/su").unwrap(), b"SU");
    assert_eq!(l.read("usr/bin/ping").unwrap(), b"PING");
    assert_eq!(l.read("opt/open").unwrap(), b"OPEN");
    assert_eq!(mode("usr/bin/su"), 0o755);
    assert_eq!(mode("opt/open"), 0o664);
    assert_eq!(mode("opt"), 0o750);
    assert_eq!(l.config.cmd, ["srv"]);
    assert_eq!(
        l.config.labels.get(LABEL_SOURCE),
        Some(&p.image.reference),
        "l'image dit d'où elle vient"
    );
}

#[tokio::test]
async fn same_input_same_digest() {
    let (a, b) = (dirty().await, dirty().await);
    let o = HardenOptions {
        tmpfs: vec!["/var/cache/b".into(), "/var/cache/a".into()],
        user: None,
    };
    // Autre machine : même référence d'origine, magasin neuf.
    let mut b = b;
    let old = b.image.digest.clone();
    b.image.reference = a.image.reference.clone();
    let x = hardened(&a, &o).await;
    assert_eq!(old, a.image.digest);
    assert_eq!(x, hardened(&b, &o).await);
    // Ni l'ordre des options ni une deuxième fois n'y changent rien.
    let turned = HardenOptions {
        tmpfs: vec!["/var/cache/a".into(), "/var/cache/b".into()],
        user: None,
    };
    assert_eq!(x, hardened(&a, &turned).await);
    assert_ne!(x, hardened(&a, &HardenOptions::default()).await);
}

#[tokio::test]
async fn base_layers_shared() {
    let p = dirty().await;
    let (l, _) = open(&p, &hardened(&p, &HardenOptions::default()).await).await;
    assert_eq!(l.lower_dirs.len(), 3);
    assert_eq!(l.lower_dirs[1..], p.layers.lower_dirs);
    let n = p.reg.hits();
    hardened(&p, &HardenOptions::default()).await;
    assert_eq!(p.reg.hits(), n, "rien n'est tiré de nouveau");
}

#[tokio::test]
async fn adds_user_65532_when_root() {
    let p = dirty().await;
    let (l, _) = open(&p, &hardened(&p, &HardenOptions::default()).await).await;
    assert_eq!(l.config.user.as_deref(), Some("65532:65532"));
    let passwd = String::from_utf8(l.read("etc/passwd").unwrap()).unwrap();
    assert!(passwd.starts_with("root:x:0:0:"), "{passwd}");
    assert!(passwd.contains("\nruche:x:65532:65532:"), "{passwd}");
    let group = String::from_utf8(l.read("etc/group").unwrap()).unwrap();
    assert!(group.contains("ruche:x:65532:"), "{group}");

    // Utilisateur choisi, déjà connu de l'image : son groupe est repris.
    let o = HardenOptions {
        user: Some(1000),
        tmpfs: vec![],
    };
    let (l, v) = open(&p, &hardened(&p, &o).await).await;
    assert_eq!(l.config.user.as_deref(), Some("1000:1000"));
    assert_eq!(l.read("etc/passwd").unwrap(), PASSWD);
    assert_eq!(missed(&v), Vec::<String>::new());

    // Image vide de tout, sans /etc.
    let p = pull_with(json!({}), &[&[E::File("srv", b"x")]]).await;
    let (l, v) = open(&p, &hardened(&p, &HardenOptions::default()).await).await;
    assert!(l.read("etc/passwd").is_some());
    assert_eq!(missed(&v), Vec::<String>::new());
}

#[tokio::test]
async fn keeps_existing_nonroot_user() {
    let p = pull_with(
        json!({ "User": "app", "Volumes": {"/data": {}} }),
        &[&[E::File("etc/passwd", PASSWD), E::DirMode("data", 0o1777)]],
    )
    .await;
    let c = plan(&p.layers, &p.facts().await, &HardenOptions::default());
    assert!(!c.iter().any(|c| matches!(c, Change::User { .. })), "{c:?}");
    let (l, v) = open(&p, &hardened(&p, &HardenOptions::default()).await).await;
    assert_eq!(l.config.user.as_deref(), Some("app"));
    assert_eq!(missed(&v), Vec::<String>::new());
    // Ouvert à tous avant, donc inscriptible par `app` : il doit le rester.
    let m = std::fs::metadata(l.lookup("data").unwrap()).unwrap();
    assert_eq!((m.uid(), m.gid()), (1000, 1000));
}

#[tokio::test]
async fn volumes_become_labels_and_owned_dirs() {
    let p = pull_with(
        json!({ "Volumes": {"/data": {}, "/var/lib/neuf": {}, "/cache": {}, "/tmp/x": {}, "/lien": {}} }),
        &[&[
            E::DirMode("data", 0o755),
            E::DirMode("vrai", 0o700),
            E::Symlink("lien", "/vrai"),
            E::File("data/dedans", b"x"),
        ]],
    )
    .await;
    let o = HardenOptions {
        user: None,
        tmpfs: vec!["/cache".into()],
    };
    let (l, v) = open(&p, &hardened(&p, &o).await).await;
    assert_eq!(
        declared(&l.config, LABEL_VOLUMES),
        ["/data", "/lien", "/var/lib/neuf"]
    );
    assert_eq!(declared(&l.config, LABEL_TMPFS), ["/cache"]);
    for d in ["data", "vrai", "var/lib/neuf"] {
        let m = std::fs::symlink_metadata(l.lookup(d).unwrap()).unwrap();
        assert!(m.is_dir(), "{d}");
        assert_eq!(m.uid(), 65532, "{d}");
    }
    assert_eq!(l.read("data/dedans").unwrap(), b"x", "le contenu reste");
    let m = std::fs::metadata(l.lookup("var/lib").unwrap()).unwrap();
    assert_eq!(m.uid(), 0, "seul le dossier du volume change de main");
    assert_eq!(missed(&v), Vec::<String>::new());
}

#[tokio::test]
async fn nothing_to_do_on_a_clean_image() {
    let p = pull_with(json!({ "User": "1000" }), &[&[E::File("srv", b"x")]]).await;
    let c = plan(&p.layers, &p.facts().await, &HardenOptions::default());
    assert_eq!(c, []);
}

#[tokio::test]
async fn hidden_files_are_not_brought_back() {
    let p = pull_with(
        json!({ "User": "1000" }),
        &[
            &[E::Mode("bin/su", 0o4755, b"x"), E::DirMode("open", 0o777)],
            &[E::File("bin/.wh.su", b""), E::File(".wh.open", b"")],
        ],
    )
    .await;
    let c = plan(&p.layers, &p.facts().await, &HardenOptions::default());
    assert_eq!(c, []);
}

#[tokio::test]
async fn missing_local_image_says_rerun_harden() {
    let p = dirty().await;
    let i: ImageRef = format!("local/web@sha256:{}", "0".repeat(64))
        .parse()
        .unwrap();
    let e = ensure(&i, &["local/maison".into()], &p.store, &p.puller)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "R0831", "{e}");
    assert!(e.help().unwrap().contains("ruche harden"), "{e}");
}

#[tokio::test]
async fn local_ref_from_other_namespace_refused() {
    let p = dirty().await;
    let i = hardened(&p, &HardenOptions::default()).await;
    // « local » dans les registres d'un namespace ne donne pas accès aux autres.
    for ns in ["local/site", "local/maison/site", "docker.io"] {
        let e = ensure(&i, &[ns.to_owned()], &p.store, &p.puller)
            .await
            .unwrap_err();
        assert_eq!(e.code(), "R0830", "{ns} : {e}");
    }
    // Une image tirée n'est pas une image locale.
    let i: ImageRef = format!("local/web@{}", p.image.digest).parse().unwrap();
    let e = ensure(&i, &["local".into()], &p.store, &p.puller).await;
    assert!(matches!(e, Err(ImageError::LocalMissing(_))), "{e:?}");
    // Et l'empreinte d'une image locale ne se cache pas derrière un registre.
    let mut i = hardened(&p, &HardenOptions::default()).await;
    i.registry = p.reg.registry();
    assert!(
        ensure(&i, &[p.reg.registry()], &p.store, &p.puller)
            .await
            .is_err()
    );
    // Un deuxième namespace qui fait le même durcissement y a droit aussi.
    let i = hardened(&p, &HardenOptions::default()).await;
    p.store.grant(&i.digest, "site").unwrap();
    for ns in ["local/site", "local/maison"] {
        ensure(&i, &[ns.to_owned()], &p.store, &p.puller)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn gc_keeps_layers_used_by_hardened_image() {
    let p = dirty().await;
    let i = hardened(&p, &HardenOptions::default()).await;
    p.store.gc(std::slice::from_ref(&i.digest)).unwrap();
    // Faits d'une version précédente : l'origine sert à les refaire.
    for e in std::fs::read_dir(p.dir.path().join("layers/sha256")).unwrap() {
        let f = e.unwrap().path();
        if f.to_string_lossy().ends_with(".faits.json") {
            std::fs::remove_file(f).unwrap();
        }
    }
    let (_, v) = open(&p, &i).await;
    assert_eq!(missed(&v), Vec::<String>::new());
    p.store.gc(&[]).unwrap();
    for d in ["layers", "blobs", "images"] {
        let d = p.dir.path().join(d).join("sha256");
        assert_eq!(std::fs::read_dir(Path::new(&d)).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn root_written_as_user_is_replaced() {
    // Un utilisateur du groupe root perd aussi ce groupe.
    let passwd = b"root:x:0:0:::\nn:x:65532:0:::\n";
    for user in ["0", "root", "0:0", "inconnu"] {
        let p = pull_with(json!({ "User": user }), &[&[E::File("etc/passwd", passwd)]]).await;
        let c = plan(&p.layers, &p.facts().await, &HardenOptions::default());
        let want = Change::User {
            uid: 65532,
            gid: 65532,
        };
        assert_eq!(c, [want], "{user}");
    }
}

#[tokio::test]
async fn hardening_twice_keeps_the_first_source() {
    let p = pull_with(
        json!({ "User": "1000", "Labels": {"io.ruche.tmpfs": "/z"} }),
        &[&[E::DirMode("open", 0o777)]],
    )
    .await;
    let o = |t: &str| HardenOptions {
        user: None,
        tmpfs: vec![t.into()],
    };
    let first = hardened(&p, &o("/b")).await;
    let (layers, _) = open(&p, &first).await;
    let made = std::fs::metadata(layers.lookup("open").unwrap()).unwrap();
    assert_eq!(made.mode() & 0o777, 0o775);
    let changes = plan(&layers, &[], &o("/a"));
    assert_eq!(changes, [Change::Tmpfs("/a".into())]);
    let d = harden(&p.store, &first, &changes).unwrap();
    p.store.grant(&d, "maison").unwrap();
    let (l, _) = open(&p, &format!("local/web@{d}").parse().unwrap()).await;
    assert_eq!(l.config.labels[LABEL_SOURCE], p.image.reference);
    assert_eq!(l.config.labels[LABEL_TMPFS], "/a,/b,/z");
}

#[tokio::test]
async fn correction_archive_has_fixed_dates_and_usable_volumes() {
    let p = pull_with(
        json!({ "Volumes": {"/data": {}} }),
        &[&[E::DirMode("data", 0o000)]],
    )
    .await;
    let i = hardened(&p, &HardenOptions::default()).await;
    let (l, _) = open(&p, &i).await;
    let m = std::fs::metadata(l.lookup("data").unwrap()).unwrap();
    assert_eq!(m.mode() & 0o777, 0o700);
    let layer = l.lower_dirs[0].file_name().unwrap();
    let kept = p.dir.path().join("blobs/sha256").join(layer);
    let mut tar = tar::Archive::new(std::fs::File::open(kept).unwrap());
    let dates = tar.entries().unwrap().map(|e| e.unwrap().header().mtime());
    let dates: Vec<u64> = dates.map(Result::unwrap).collect();
    assert!(
        !dates.is_empty() && dates.iter().all(|d| *d == 0),
        "{dates:?}"
    );
}

/// PostgreSQL, Redis, MariaDB… : l'image dit déjà à qui sont ses données. Un
/// volume rempli avant le durcissement reste ainsi lisible.
#[tokio::test]
async fn owner_of_the_volumes_becomes_the_user() {
    let passwd = b"root:x:0:0:::\npostgres:x:70:71:::\n";
    let owned = async |second: u32| {
        let c = json!({ "Volumes": {"/data": {}, "/wal": {}} });
        let l = [
            E::File("etc/passwd", passwd),
            E::OwnedDir("data", 70),
            E::OwnedDir("wal", second),
        ];
        pull_with(c, &[&l]).await
    };
    let user = |c: &[Change]| match c[0] {
        Change::User { uid, gid } => (uid, gid),
        _ => panic!("{c:?}"),
    };
    let p = owned(70).await;
    let none = HardenOptions::default();
    let c = plan(&p.layers, &p.facts().await, &none);
    assert_eq!(user(&c), (70, 71));
    assert!(!c.iter().any(|c| matches!(c, Change::Own { .. })), "{c:?}");
    // Le choix écrit l'emporte ; des propriétaires différents ne disent rien.
    let asked = HardenOptions {
        user: Some(5),
        tmpfs: vec![],
    };
    assert_eq!(user(&plan(&p.layers, &p.facts().await, &asked)), (5, 5));
    let p = owned(80).await;
    let c = plan(&p.layers, &p.facts().await, &none);
    assert_eq!(user(&c), (65532, 65532));
}
