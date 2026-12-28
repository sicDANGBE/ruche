//! Images faites ici, dans une sauvegarde : elles reviennent sur un magasin neuf.
mod pulled;
mod support;

use std::collections::{BTreeMap, BTreeSet};

use pulled::{Pulled, pull_with};
use ruche_config::ImageRef;
use ruche_image::{
    HardenOptions, ImageError, ImageStore, completer, ensure, ensure_facts, harden, plan,
};
use serde_json::json;
use support::E;

/// Image tournant en root, avec un fichier ouvert à tous.
async fn sale() -> Pulled {
    pull_with(
        json!({ "Cmd": ["srv"] }),
        &[
            &[E::Mode("opt/open", 0o666, b"OPEN")],
            &[E::File("srv", b"x")],
        ],
    )
    .await
}

async fn durcie(p: &Pulled, user: u32) -> ImageRef {
    let o = HardenOptions {
        user: Some(user),
        ..HardenOptions::default()
    };
    let d = harden(&p.store, &p.image, &plan(&p.layers, &p.facts().await, &o)).unwrap();
    p.store.grant(&d, "maison").unwrap();
    format!("local/web@{d}").parse().unwrap()
}

fn copie(s: &ImageStore, images: &[&ImageRef]) -> Vec<u8> {
    let images = images.iter().map(|i| i.digest.clone()).collect();
    let mut v = Vec::new();
    s.exporter(&images, &mut v).unwrap();
    v
}

fn neuf() -> (tempfile::TempDir, ImageStore) {
    let d = tempfile::tempdir().unwrap();
    let s = ImageStore::open(d.path()).unwrap();
    (d, s)
}

fn fichiers(d: &std::path::Path) -> usize {
    let liste = std::fs::read_dir(d).unwrap().flatten();
    liste
        .map(|e| match e.path().is_dir() {
            true => fichiers(&e.path()),
            false => 1,
        })
        .sum()
}

#[tokio::test]
async fn hardened_image_comes_back() {
    let p = sale().await;
    let (a, b) = (durcie(&p, 1000).await, durcie(&p, 2000).await);
    p.store.grant(&b.digest, "bureau").unwrap();
    // Durcie deux fois : deux couches d'ici.
    let encore = {
        let tout = ["local".to_owned()];
        let l = ensure(&a, &tout, &p.store, &p.puller);
        let l = l.await.unwrap();
        let f = ensure_facts(&a, &tout, &p.store, &p.puller);
        let o = HardenOptions {
            tmpfs: vec!["/cache".into()],
            ..HardenOptions::default()
        };
        let d = harden(&p.store, &a, &plan(&l, &f.await.unwrap(), &o)).unwrap();
        p.store.grant(&d, "maison").unwrap();
        format!("local/web@{d}").parse::<ImageRef>().unwrap()
    };
    let octets = copie(&p.store, &[&a, &b, &encore]);
    assert_eq!(octets, copie(&p.store, &[&encore, &b, &a]), "stable");

    let (_d, s) = neuf();
    let attendues: BTreeSet<_> = [&a, &b, &encore].map(|i| i.digest.clone()).into();
    s.importer(&octets[..], &attendues).unwrap();
    // Les couches d'origine viennent encore du registre.
    let maison = ["local/maison".to_owned()];
    let r = ensure(&a, &maison, &s, &p.puller).await;
    assert!(matches!(r, Err(ImageError::LocalMissing(_))), "{r:?}");
    for i in [&a, &b, &encore] {
        completer(&i.digest, &s, &p.puller).await.unwrap();
        let tout = ["local".to_owned()];
        let avant = ensure(i, &tout, &p.store, &p.puller).await.unwrap();
        let apres = ensure(i, &tout, &s, &p.puller).await.unwrap();
        assert_eq!(apres.config, avant.config);
        assert_eq!(apres.lower_dirs.len(), avant.lower_dirs.len());
        assert_eq!(apres.read("opt/open").unwrap(), b"OPEN");
        assert_eq!(apres.read("srv").unwrap(), b"x");
        assert_eq!(apres.read("etc/passwd"), avant.read("etc/passwd"));
        let faits = |s: &ImageStore| {
            let (i, s, p) = (i.clone(), s.clone(), p.puller.clone());
            async move { ensure_facts(&i, &["local".into()], &s, &p).await.unwrap() }
        };
        assert_eq!(faits(&s).await, faits(&p.store).await);
    }
    // Chacune reste à son projet.
    ensure(&b, &["local/bureau".into()], &s, &p.puller)
        .await
        .unwrap();
    let r = ensure(&a, &["local/bureau".into()], &s, &p.puller).await;
    assert!(matches!(r, Err(ImageError::LocalForbidden(_))));
    // Une seconde fois : rien ne change, les droits donnés ici restent.
    s.grant(&a.digest, "bureau").unwrap();
    s.importer(&octets[..], &attendues).unwrap();
    ensure(&a, &["local/bureau".into()], &s, &p.puller)
        .await
        .unwrap();
}

#[tokio::test]
async fn only_local_images_in_use_are_kept() {
    let p = sale().await;
    let (vieille, tourne, declaree) = (
        durcie(&p, 1000).await,
        durcie(&p, 2000).await,
        durcie(&p, 3000).await,
    );
    let absente: ImageRef = format!("local/x@sha256:{}", "0".repeat(64))
        .parse()
        .unwrap();
    // Le premier nettoyage ouvre le registre des versions.
    support::sweep(&p.store, &[&vieille.digest]);
    p.store.started("web", &vieille.digest).unwrap();
    p.store.started("web", &tourne.digest).unwrap();
    p.store.started("parti", &vieille.digest).unwrap();
    let services = BTreeMap::from([
        ("web".to_owned(), declaree.clone()),
        ("site".to_owned(), p.image.clone()),
        ("perdu".to_owned(), absente.clone()),
    ]);
    let l = p.store.locales(&services).unwrap();
    assert_eq!(l.presentes, [tourne.digest, declaree.digest].into());
    assert_eq!(l.absentes, [absente.reference]);
}

#[tokio::test]
async fn damaged_images_are_refused_and_nothing_is_written() {
    let p = sale().await;
    let a = durcie(&p, 1000).await;
    let bon = copie(&p.store, &[&a]);
    let attendue = BTreeSet::from([a.digest.clone()]);
    let (d, s) = neuf();
    let vide = fichiers(d.path());

    /// Une archive refaite, chaque entrée passée à `f`.
    fn refaire(bon: &[u8], f: impl Fn(&str, Vec<u8>) -> Option<(String, Vec<u8>)>) -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        for e in tar::Archive::new(bon).entries().unwrap() {
            let mut e = e.unwrap();
            let nom = e.path().unwrap().to_str().unwrap().to_owned();
            let mut corps = Vec::new();
            std::io::Read::read_to_end(&mut e, &mut corps).unwrap();
            if let Some((nom, corps)) = f(&nom, corps) {
                let mut h = tar::Header::new_gnu();
                h.set_size(corps.len() as u64);
                h.set_mode(0o600);
                t.append_data(&mut h, nom, &corps[..]).unwrap();
            }
        }
        t.into_inner().unwrap()
    }
    let blob = |n: &str| n.starts_with("blobs/");
    let mut cas = vec![
        bon[..bon.len() / 2].to_vec(),
        refaire(&bon, |n, mut c| {
            if blob(n) {
                c[0] ^= 1;
            }
            Some((n.into(), c))
        }),
        refaire(&bon, |n, c| (!blob(n)).then(|| (n.into(), c))),
        refaire(&bon, |n, c| Some((format!("x{n}"), c))),
        refaire(&bon, |n, c| match blob(n) {
            true => Some((n.into(), c)),
            false => Some((
                n.into(),
                b"{\"namespaces\":[],\"couches\":[],\"x\":1}".to_vec(),
            )),
        }),
    ];
    // Sans l'un de ses fichiers.
    for e in tar::Archive::new(&bon[..]).entries().unwrap() {
        let nom = e.unwrap().path().unwrap().to_str().unwrap().to_owned();
        if blob(&nom) {
            cas.push(refaire(&bon, |n, c| (n != nom).then(|| (n.into(), c))));
        }
    }
    assert_eq!(cas.len(), 8, "manifeste, configuration, couche");
    for (i, c) in cas.iter().enumerate() {
        let r = s.importer(&c[..], &attendue);
        assert!(matches!(r, Err(ImageError::Sauvegarde(_))), "{i} : {r:?}");
        assert_eq!(fichiers(d.path()), vide, "{i}");
    }
    let deux = [a.digest.clone(), p.image.digest.clone()].into();
    let r = s.importer(&bon[..], &deux);
    assert!(matches!(r, Err(ImageError::Sauvegarde(_))));
    assert_eq!(fichiers(d.path()), vide);
    s.importer(&bon[..], &attendue).unwrap();
}
