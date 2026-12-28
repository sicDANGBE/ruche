//! Images faites ici, dans une sauvegarde : elles reviennent sur un magasin neuf.
mod pulled;
mod support;

use std::collections::{BTreeMap, BTreeSet};

use pulled::{Pulled, pull_with};
use ruche_config::ImageRef;
use ruche_image::{
    HardenOptions, ImageError, ImageStore, completer, ensure, ensure_facts, garder_archives,
    harden, plan,
};
use serde_json::json;
use support::{E, layer, sha256};

const COUCHES: [&[E<'static>]; 2] = [
    &[E::Mode("opt/open", 0o666, b"OPEN")],
    &[E::File("srv", b"x")],
];

/// Image tournant en root, avec un fichier ouvert à tous.
async fn sale() -> Pulled {
    pull_with(json!({ "Cmd": ["srv"] }), &COUCHES).await
}

fn blob(d: &std::path::Path, digest: &str) -> std::path::PathBuf {
    let hex = digest.strip_prefix("sha256:").unwrap();
    d.join("blobs/sha256").join(hex)
}

/// Garde les archives des couches d'origine, comme `ruche harden`, et rend leurs
/// empreintes.
async fn garder_les_archives(p: &Pulled) -> Vec<String> {
    let permis = [p.reg.registry()];
    let fait = garder_archives(&p.image, &permis, &p.store, &p.puller).await;
    fait.unwrap();
    COUCHES.iter().map(|c| sha256(&layer(c))).collect()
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

/// L'archive, et ce qui n'allait pas.
fn copie(s: &ImageStore, images: &[&ImageRef]) -> (Vec<u8>, Vec<String>) {
    let images = images.iter().map(|i| i.digest.clone()).collect();
    let mut v = Vec::new();
    let alertes = s.exporter(&images, &mut v).unwrap();
    (v, alertes)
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
    garder_les_archives(&p).await;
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
    let (octets, alertes) = copie(&p.store, &[&a, &b, &encore]);
    assert_eq!(alertes, Vec::<String>::new());
    assert_eq!(octets, copie(&p.store, &[&encore, &b, &a]).0, "stable");

    let (_d, s) = neuf();
    let attendues: BTreeSet<_> = [&a, &b, &encore].map(|i| i.digest.clone()).into();
    let requetes = p.reg.hits();
    let r = s.importer(&octets[..], &attendues).unwrap();
    assert_eq!(r.rendues, attendues);
    assert!(r.incompletes.is_empty() && r.refusees.is_empty(), "{r:?}");
    for i in [&a, &b, &encore] {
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
    assert_eq!(p.reg.hits(), requetes, "aucun registre");
    // Remise en magasin, elle se copie à son tour en entier.
    assert_eq!(copie(&s, &[&a, &b, &encore]), (octets.clone(), vec![]));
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

/// Une couche dont l'archive n'est pas ici : nommée, avec l'image d'origine.
#[tokio::test]
async fn missing_archive_is_named_and_the_image_marked() {
    let p = sale().await;
    let couches = garder_les_archives(&p).await;
    let a = durcie(&p, 1000).await;
    std::fs::remove_file(blob(p.dir.path(), &couches[1])).unwrap();
    let (octets, alertes) = copie(&p.store, &[&a]);
    assert_eq!(alertes.len(), 1, "{alertes:?}");
    for dit in [&a.digest[..19], &couches[1][..19], &p.image.reference] {
        assert!(alertes[0].contains(dit), "{dit} : {alertes:?}");
    }
    assert!(!alertes[0].contains(&couches[0][..19]), "{alertes:?}");

    let (_d, s) = neuf();
    let attendue = BTreeSet::from([a.digest.clone()]);
    let r = s.importer(&octets[..], &attendue).unwrap();
    assert!(r.rendues.is_empty() && r.refusees.is_empty(), "{r:?}");
    let i = &r.incompletes[&a.digest];
    assert_eq!(i.manquantes, couches[1..]);
    assert_eq!(i.origine.as_ref(), Some(&p.image.reference));
    let tout = ["local".to_owned()];
    let r = ensure(&a, &tout, &s, &p.puller).await;
    assert!(matches!(r, Err(ImageError::LocalMissing(_))), "{r:?}");
    // Le registre peut encore la redonner.
    assert_eq!(i.perdues, Vec::<String>::new());
    completer(&a.digest, &s, &p.puller).await.unwrap();
    // Elle se copie alors en entier.
    assert_eq!(copie(&s, &[&a]).1, Vec::<String>::new());
    let l = ensure(&a, &tout, &s, &p.puller).await.unwrap();
    assert_eq!(l.read("srv").unwrap(), b"x");
}

/// Les archives ne se tirent qu'une fois, restent tant que l'image durcie existe, et
/// partent avec l'image d'origine si aucune ne l'emploie.
#[tokio::test]
async fn archives_live_as_long_as_the_hardened_image() {
    let p = sale().await;
    let permis = [p.reg.registry()];
    let (avant, couches) = (p.reg.hits(), garder_les_archives(&p).await);
    assert!(p.reg.hits() > avant);
    let requetes = p.reg.hits();
    garder_archives(&p.image, &permis, &p.store, &p.puller)
        .await
        .unwrap();
    assert_eq!(p.reg.hits(), requetes, "déjà là");
    // Coupée en deux par une panne : tirée de nouveau.
    let une = blob(p.dir.path(), &couches[0]);
    let bon = std::fs::read(&une).unwrap();
    std::fs::write(&une, &bon[..bon.len() / 2]).unwrap();
    garder_les_archives(&p).await;
    assert_eq!(std::fs::read(&une).unwrap(), bon);
    // De la bonne taille, mais abîmée.
    let mut faux = bon.clone();
    faux[bon.len() / 2] ^= 0xff;
    std::fs::write(&une, faux).unwrap();
    garder_les_archives(&p).await;
    assert_eq!(std::fs::read(&une).unwrap(), bon);

    let a = durcie(&p, 1000).await;
    for _ in 0..2 {
        support::sweep(&p.store, &[]);
    }
    let r = ensure(&p.image, &[], &p.store, &p.puller).await;
    assert!(r.is_err(), "l'image d'origine n'est plus là");
    assert_eq!(copie(&p.store, &[&a]).1, Vec::<String>::new());

    let p = sale().await;
    let couches = garder_les_archives(&p).await;
    for _ in 0..2 {
        support::sweep(&p.store, &[]);
    }
    assert!(!blob(p.dir.path(), &couches[0]).exists());
}

/// Une couche faite ici et perdue : aucun registre ne la redonnera.
#[tokio::test]
async fn lost_local_layer_is_not_blamed_on_the_registry() {
    let p = sale().await;
    garder_les_archives(&p).await;
    let a = durcie(&p, 1000).await;
    let m = std::fs::read(blob(p.dir.path(), &a.digest)).unwrap();
    let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
    let ajoutee = m["layers"][2]["digest"].as_str().unwrap().to_owned();
    std::fs::remove_file(blob(p.dir.path(), &ajoutee)).unwrap();
    let (octets, alertes) = copie(&p.store, &[&a]);
    assert_eq!(alertes.len(), 1, "{alertes:?}");
    for dit in ["perdue", "ruche harden", &ajoutee[..19]] {
        assert!(alertes[0].contains(dit), "{dit} : {alertes:?}");
    }
    assert!(!alertes[0].contains("registre de"), "{alertes:?}");
    let (_d, s) = neuf();
    let r = s.importer(&octets[..], &[a.digest.clone()].into()).unwrap();
    assert_eq!(r.incompletes[&a.digest].perdues, [ajoutee]);
    let r = completer(&a.digest, &s, &p.puller).await;
    assert!(matches!(r, Err(ImageError::LocalMissing(_))), "{r:?}");
    // Le même `ruche harden` la refait.
    assert_eq!(durcie(&p, 1000).await, a);
    assert_eq!(copie(&p.store, &[&a]).1, Vec::<String>::new());
}

/// Abîmée dans le magasin : elle seule est écartée.
#[tokio::test]
async fn damaged_image_is_left_out_and_the_others_stay() {
    let p = sale().await;
    garder_les_archives(&p).await;
    let (a, b) = (durcie(&p, 1000).await, durcie(&p, 2000).await);
    let attendues = BTreeSet::from([a.digest.clone(), b.digest.clone()]);
    let m = std::fs::read(blob(p.dir.path(), &a.digest)).unwrap();
    let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
    let couche = m["layers"][2]["digest"].as_str().unwrap();
    let config = m["config"]["digest"].as_str().unwrap();
    for abime in [couche, config, &a.digest] {
        let f = blob(p.dir.path(), abime);
        let bon = std::fs::read(&f).unwrap();
        let mut faux = bon.clone();
        faux[0] ^= 1;
        std::fs::write(&f, faux).unwrap();
        let (octets, alertes) = copie(&p.store, &[&a, &b]);
        std::fs::write(&f, bon).unwrap();
        assert_eq!(alertes.len(), 1, "{alertes:?}");
        assert!(alertes[0].contains(&a.digest[..19]), "{alertes:?}");
        assert!(alertes[0].contains(&abime[..19]), "{alertes:?}");
        let (_d, s) = neuf();
        let r = s.importer(&octets[..], &attendues).unwrap();
        assert_eq!(r.rendues, [b.digest.clone()].into());
        assert!(r.refusees.keys().eq([&a.digest]), "{r:?}");
        ensure(&b, &["local".into()], &s, &p.puller).await.unwrap();
        let r = ensure(&a, &["local".into()], &s, &p.puller).await;
        assert!(matches!(r, Err(ImageError::LocalMissing(_))), "{r:?}");
    }
}

#[tokio::test]
async fn only_local_images_in_use_are_kept() {
    let p = sale().await;
    let (vieille, avant, tourne, declaree) = (
        durcie(&p, 1000).await,
        durcie(&p, 1500).await,
        durcie(&p, 2000).await,
        durcie(&p, 3000).await,
    );
    let absente: ImageRef = format!("local/x@sha256:{}", "0".repeat(64))
        .parse()
        .unwrap();
    // Le premier nettoyage ouvre le registre des versions.
    support::sweep(&p.store, &[&vieille.digest]);
    p.store.started("web", &vieille.digest).unwrap();
    p.store.started("web", &avant.digest).unwrap();
    p.store.started("web", &tourne.digest).unwrap();
    p.store.started("parti", &vieille.digest).unwrap();
    let services = BTreeMap::from([
        ("web".to_owned(), declaree.clone()),
        ("site".to_owned(), p.image.clone()),
        ("perdu".to_owned(), absente.clone()),
    ]);
    let l = p.store.locales(&services).unwrap();
    // `avant` : gardée pour un retour en arrière.
    let gardees = [avant.digest, tourne.digest, declaree.digest];
    assert_eq!(l.presentes, gardees.into());
    assert_eq!(l.absentes, [absente.reference]);
}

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

fn noms(archive: &[u8]) -> Vec<String> {
    let mut t = tar::Archive::new(archive);
    let noms = t.entries().unwrap().map(|e| {
        let e = e.unwrap();
        e.path().unwrap().to_str().unwrap().to_owned()
    });
    noms.collect()
}

/// Une archive qui n'est pas celle qu'on attend : rien n'est écrit.
#[tokio::test]
async fn foreign_archive_is_refused_and_nothing_is_written() {
    let p = sale().await;
    garder_les_archives(&p).await;
    let a = durcie(&p, 1000).await;
    let bon = copie(&p.store, &[&a]).0;
    let attendue = BTreeSet::from([a.digest.clone()]);
    let (d, s) = neuf();
    let vide = fichiers(d.path());
    let cas = [
        (bon[..bon.len() / 2].to_vec(), &attendue),
        (refaire(&bon, |n, c| Some((format!("x{n}"), c))), &attendue),
        (bon.clone(), &BTreeSet::new()),
    ];
    for (i, (c, attendues)) in cas.iter().enumerate() {
        let r = s.importer(&c[..], attendues);
        assert!(matches!(r, Err(ImageError::Sauvegarde(_))), "{i} : {r:?}");
        assert_eq!(fichiers(d.path()), vide, "{i}");
    }
}

/// Une image refusée n'empêche pas les autres, et ne laisse rien.
#[tokio::test]
async fn refused_image_does_not_stop_the_others() {
    let p = sale().await;
    garder_les_archives(&p).await;
    let (a, b) = (durcie(&p, 1000).await, durcie(&p, 2000).await);
    let seule = noms(&copie(&p.store, &[&b]).0);
    let (bon, _) = copie(&p.store, &[&a, &b]);
    let attendues = BTreeSet::from([a.digest.clone(), b.digest.clone()]);
    let temoin = {
        let (d, s) = neuf();
        s.importer(&copie(&p.store, &[&b]).0[..], &[b.digest.clone()].into())
            .unwrap();
        fichiers(d.path())
    };
    let mut cas = Vec::new();
    for nom in noms(&bon).into_iter().filter(|n| !seule.contains(n)) {
        // Absent, puis abîmé.
        cas.push(refaire(&bon, |n, c| (n != nom).then(|| (n.into(), c))));
        cas.push(refaire(&bon, |n, mut c| {
            if n == nom {
                c[0] ^= 1;
            }
            Some((n.into(), c))
        }));
    }
    assert_eq!(cas.len(), 8, "manifeste, configuration, couche, fiche");
    // Une couche de l'image passée sous silence, puis annoncée manquante sans
    // l'être : la fiche doit dire ce que dit le manifeste.
    let fiche = format!("images/{}.json", &a.digest[7..]);
    for champ in ["couches", "inconnu"] {
        cas.push(refaire(&bon, |n, c| {
            if n != fiche {
                return Some((n.into(), c));
            }
            let mut f: serde_json::Value = serde_json::from_slice(&c).unwrap();
            match f[champ].as_array_mut() {
                Some(l) => drop(l.pop()),
                None => f[champ] = json!(1),
            }
            Some((n.into(), serde_json::to_vec(&f).unwrap()))
        }));
    }
    for (i, c) in cas.iter().enumerate() {
        let (d, s) = neuf();
        let r = s.importer(&c[..], &attendues).unwrap();
        assert_eq!(r.rendues, [b.digest.clone()].into(), "{i} : {r:?}");
        assert!(r.refusees.keys().eq([&a.digest]), "{i} : {r:?}");
        assert_eq!(fichiers(d.path()), temoin, "{i}");
        ensure(&b, &["local".into()], &s, &p.puller).await.unwrap();
    }
}
