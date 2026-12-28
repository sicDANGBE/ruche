//! Dépôt rangé dans un stockage S3 : un faux serveur sévère, et le vrai `restic` pour
//! relire ce qui y est arrivé.

#[allow(dead_code)]
mod commun;
mod faux_s3;
mod suite;
mod volume;

use std::fs;
use std::io::ErrorKind;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use commun::{Essai, MOT_DE_PASSE};
use faux_s3::{CLE, Condition, Faux, Panne, SECRET};
use ruche_coffre::s3::{Acces, Reseau, S3, Seau, Versions};
use ruche_coffre::{Avance, Bornes, Calendrier, CoffreError, Copie, Depot, Regle, Sorte, Support};
use volume::{choix, copier, hasard, origine, ouvrir, volume};

/// Où le faux serveur range un nom du dépôt.
fn cle(nom: &str) -> String {
    format!("ruche/dsm 01+é/{nom}")
}

fn verifier(essai: &Essai) {
    let sortie = essai.restic_ok(&["check", "--read-data"]);
    let sortie = String::from_utf8_lossy(&sortie);
    assert!(sortie.contains("no errors were found"), "{sortie}");
}

#[test]
fn every_storage_behaves_the_same() {
    let essai = Essai::new();
    suite::passer(&*essai.support());
    suite::passer(&Faux::lancer().support());
    suite::passer(&Faux::avec(false).support());
}

#[test]
fn s3_backup_round_trip() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("sous")).unwrap();
    fs::write(v.join("gros"), hasard(20 << 20, 3)).unwrap();
    fs::write(v.join("sous/petit"), b"bonjour").unwrap();
    let faux = Faux::lancer();
    let mut depot = Depot::creer(Arc::new(faux.support()), MOT_DE_PASSE).unwrap();
    let premiere = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    fs::write(v.join("sous/petit"), b"bonsoir").unwrap();
    let mut depot = Depot::ouvrir(Arc::new(faux.support()), MOT_DE_PASSE).unwrap();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let r = Depot::creer(Arc::new(faux.support()), MOT_DE_PASSE);
    assert!(matches!(r, Err(CoffreError::DejaLa)));

    // Un ménage : la première copie part à la corbeille.
    let regle = Regle {
        jours: 0,
        semaines: 0,
        mois: 0,
        ..Regle::new("dsm01")
    };
    let tri = depot
        .a_garder(regle, SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let bornes = Bornes {
        temps: Duration::from_secs(60),
        recrits: u64::MAX,
    };
    let mut jours = Calendrier::default();
    let bilan = depot
        .menage(&tri, bornes, (&mut jours, &mut |_| {}), &mut || {
            ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(bilan.retires.len(), 1);
    assert!(!faux.support().lister("corbeille").unwrap().is_empty());

    faux.verser(&essai.depot());
    verifier(&essai);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    assert_eq!(fs::read(rendu.join("data/sous/petit")).unwrap(), b"bonsoir");
    assert!(fs::read(rendu.join("data/gros")).unwrap() == hasard(20 << 20, 3));
    assert_ne!(depot.instantanes().unwrap().instantanes[0].id, premiere.id);
    assert_eq!(faux.support().lister("locks").unwrap(), []);
}

/// Bien plus long que le silence permis, et pourtant jamais muet.
#[test]
fn large_pack_and_slow_link() {
    let faux = Faux::lancer();
    let mut acces = faux.acces();
    acces.delais.silence = Duration::from_millis(1500);
    let avance = Avance::default();
    let s = S3::ouvrir(faux.seau(), acces, avance.clone()).unwrap();
    let gros = hasard(24 << 20, 1);
    faux.etat().debit = Some(6 << 20);
    let debut = Instant::now();
    s.ecrire("data/aa/gros", &gros).unwrap();
    assert!(debut.elapsed() > Duration::from_secs(3));
    assert!(avance.lire() > 20, "{}", avance.lire());
    let (debut, avant) = (Instant::now(), avance.lire());
    assert!(s.lire("data/aa/gros", 0, gros.len()).unwrap() == gros);
    assert!(debut.elapsed() > Duration::from_secs(3));
    assert!(avance.lire() > avant + 20);
    assert_eq!(faux.recues().len(), 2, "aucun réessai");
}

#[test]
fn silent_server_is_given_up() {
    let faux = Faux::lancer();
    let mut acces = faux.acces();
    acces.delais.silence = Duration::from_millis(100);
    let s = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
    faux.panne("GET", "config", Panne::Muet, 100);
    let debut = Instant::now();
    let e = s.lire_tout("config", 10).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
    assert!(debut.elapsed() < Duration::from_secs(5));
}

#[test]
fn retry_after_503() {
    let faux = Faux::lancer();
    let s = faux.support();
    let gros = hasard(3 << 20, 2);
    let pannes = [
        Panne::Statut(429),
        Panne::Statut(500),
        Panne::Statut(503),
        Panne::Coupe,
        Panne::FaitPuisCoupe,
    ];
    for p in pannes {
        for m in ["PUT", "GET", "DELETE", "HEAD"] {
            faux.panne(m, "data/aa/gros", p, 2);
        }
        s.ecrire("data/aa/gros", &gros)
            .unwrap_or_else(|e| panic!("{p:?} : {e}"));
        s.ecrire("data/aa/autre", &gros).unwrap();
        assert!(s.lire_tout("data/aa/gros", gros.len()).unwrap() == gros);
        s.date("data/aa/gros").unwrap();
        s.deplacer("data/aa/gros", "data/bb/gros").unwrap();
        assert_eq!(s.lister("data/aa").unwrap().len(), 1, "{p:?}");
    }
    // Un corps coupé n'est jamais rendu.
    faux.panne("GET", "data/bb/gros", Panne::MiCorps, 1);
    assert!(s.lire("data/bb/gros", 5, 1 << 20).unwrap() == gros[5..][..1 << 20]);
    faux.panne("GET", "data/bb/gros", Panne::MiCorps, 1);
    assert!(s.lire_tout("data/bb/gros", gros.len()).unwrap() == gros);
    faux.panne("GET", " data", Panne::MiCorps, 1);
    assert_eq!(s.lister("data/bb").unwrap().len(), 1);

    // Borné, et de plus en plus espacé.
    faux.recues();
    faux.panne("GET", "config", Panne::Statut(503), 100);
    let mut acces = faux.acces();
    acces.delais.pause = Duration::from_millis(40);
    let lent = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
    let debut = Instant::now();
    let e = lent.lire_tout("config", 10).unwrap_err();
    assert!(e.to_string().contains("503"), "{e}");
    assert_eq!(faux.recues().len(), 6);
    // 40 + 80 + 160 + 320 + 640, moins de la moitié au hasard.
    assert!(debut.elapsed() >= Duration::from_millis(620));
}

#[test]
fn refusal_is_never_retried() {
    let faux = Faux::lancer();
    let s = faux.support();
    for (statut, genre) in [
        (403, ErrorKind::PermissionDenied),
        (507, ErrorKind::StorageFull),
    ] {
        for m in ["PUT", "GET"] {
            faux.panne(m, "config", Panne::Statut(statut), 1);
        }
        let e = s.ecrire("config", b"x").unwrap_err();
        assert_eq!(e.kind(), genre, "{e}");
        assert_eq!(s.lire_tout("config", 1).unwrap_err().kind(), genre);
        assert_eq!(faux.recues().len(), 2);
    }
}

#[test]
fn a_missing_bucket_is_not_an_empty_repository() {
    let faux = Faux::lancer();
    faux.panne("GET", "", Panne::Statut(404), 100);
    let r = Depot::ouvrir(Arc::new(faux.support()), MOT_DE_PASSE);
    let Err(CoffreError::Support { cause, .. }) = r else {
        panic!("{r:?}");
    };
    assert_ne!(cause.kind(), ErrorKind::NotFound);
    assert!(cause.to_string().contains("NoSuchBucket"), "{cause}");
}

#[test]
fn exclusive_write_is_checked_not_assumed() {
    // Le serveur ne connaît pas la condition, et le tait ou le dit.
    for c in [Condition::Ignoree, Condition::Refusee] {
        let faux = Faux::lancer();
        faux.etat().condition = c;
        let s = faux.support();
        let e = s.ecrire_neuf("config", b"x").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
        assert!(faux.etat().actuel(&cle("config")).is_none());
        s.ecrire("config", b"premier").unwrap();
        s.ecrire_neuf("config", b"second").unwrap_err();
        assert_eq!(s.lire_tout("config", 10).unwrap(), b"premier");
    }
    // Réponse perdue : l'objet est là, et c'est le nôtre.
    for p in [Panne::FaitPuisCoupe, Panne::FaitPuis(500)] {
        let faux = Faux::lancer();
        faux.panne("PUT", "config", p, 1);
        faux.support().ecrire_neuf("config", b"x").unwrap();
    }
    // Réponse perdue, et l'objet est celui d'un autre, même s'il a le même contenu.
    let faux = Faux::lancer();
    let s = faux.support();
    s.ecrire_neuf("autre", b"x").unwrap();
    faux.panne("PUT", "config", Panne::Coupe, 1);
    faux.etat().devance = true;
    let e = s.ecrire_neuf("config", b"autre").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists, "{e}");
}

/// Coupé entre la copie et l'effacement, le fichier a deux noms, pas zéro.
#[test]
fn move_cut_in_the_middle_loses_nothing() {
    let faux = Faux::lancer();
    let s = faux.support();
    let (de, vers) = ("snapshots/a", "corbeille/2026-12-28/snapshots/a");
    s.ecrire(de, b"x").unwrap();
    // La copie échoue, et le serveur le dit dans une réponse 200.
    faux.panne("PUT", "corbeille", Panne::ErreurDansLeCorps, 100);
    s.deplacer(de, vers).unwrap_err();
    faux.etat().pannes.clear();
    assert_eq!(s.lire_tout(de, 1).unwrap(), b"x");
    assert_eq!(s.lister("corbeille").unwrap(), []);
    faux.panne("DELETE", "snapshots/a", Panne::Statut(403), 1);
    s.deplacer(de, vers).unwrap_err();
    assert_eq!(s.lire_tout(de, 1).unwrap(), b"x");
    assert_eq!(s.lire_tout(vers, 1).unwrap(), b"x");
    s.deplacer(de, vers).unwrap();
    assert_eq!(s.lister("snapshots").unwrap(), []);
    assert_eq!(s.lire_tout(vers, 1).unwrap(), b"x");
}

#[test]
fn bucket_without_versioning_is_flagged() {
    let faux = Faux::lancer();
    let s = faux.support();
    assert_eq!(s.versions().unwrap(), Versions::Gardees);
    for sans in [None, Some("Suspended")] {
        faux.etat().versions = sans;
        assert_eq!(s.versions().unwrap(), Versions::Absentes);
    }
    // La clé n'a pas le droit de le demander, ou le serveur ne connaît pas la question.
    for statut in [403, 501] {
        faux.etat().versions_refusees = Some(statut);
        assert_eq!(s.versions().unwrap(), Versions::Inconnues);
    }
    // Signalé, jamais refusé.
    Depot::creer(Arc::new(s), MOT_DE_PASSE).unwrap();
}

#[test]
fn key_is_never_logged() {
    let faux = Faux::lancer();
    let mut dits = vec![format!("{:?} {:?}", faux.seau(), faux.acces())];
    let mut essayer = |seau: Seau, acces: Acces| match S3::ouvrir(seau, acces, Avance::default()) {
        Err(e) => dits.push(format!("{e} {e:?}")),
        Ok(s) => {
            dits.push(format!("{s:?}"));
            for e in [
                s.ecrire("config", b"x").err(),
                s.ecrire_neuf("config", b"x").err(),
                s.lire("config", 0, 1).err(),
                s.lire_tout("config", 1).err(),
                s.lister("data").err(),
                s.date("config").err(),
                s.deplacer("config", "data/x").err(),
                s.effacer("config").err(),
                s.versions().err(),
            ] {
                dits.push(format!(
                    "{e} {e:?}",
                    e = e.map_or("".into(), |e| format!("{e} {e:?}"))
                ));
            }
        }
    };
    for p in [Panne::Statut(403), Panne::Statut(400), Panne::Statut(503)] {
        for m in ["PUT", "GET", "DELETE", "HEAD"] {
            faux.panne(m, "", p, 40);
        }
        essayer(faux.seau(), faux.acces());
        faux.etat().pannes.clear();
    }
    // Une clé dans l'adresse, par erreur.
    let mut seau = faux.seau();
    seau.adresse = format!("https://{CLE}:{SECRET}@localhost:1");
    essayer(seau, faux.acces());
    // Une clé avec un retour à la ligne : elle ne peut pas partir.
    let mut seau = faux.seau();
    seau.cle = format!("{CLE}\n");
    essayer(seau, faux.acces());
    let tout = dits.join("\n");
    assert!(tout.contains("AccessDenied"), "{tout}");
    assert!(!tout.contains(CLE) && !tout.contains(SECRET), "{tout}");
    assert!(!tout.contains("Signature="), "{tout}");
}

#[test]
fn private_address_needs_an_explicit_yes() {
    let faux = Faux::lancer();
    let mut acces = faux.acces();
    acces.reseau = Reseau::Ici(|ip| !ip.is_loopback());
    let s = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
    let e = s.lister("data").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{e}");
    assert_eq!(faux.etat().connexions, 0);
}

#[test]
fn unknown_certificate_is_refused_at_once() {
    let faux = Faux::lancer();
    let mut acces = faux.acces();
    acces.tls = faux_s3::client(None);
    let s = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
    let e = s.lister("data").unwrap_err();
    assert!(e.to_string().contains("TLS"), "{e}");
    assert_eq!(faux.etat().connexions, 1);
    assert_eq!(faux.recues().len(), 0);
}

#[test]
fn clear_text_needs_an_explicit_yes_and_a_local_address() {
    let faux = Faux::avec(false);
    let ouvrir = |adresse: &str, en_clair| {
        let mut acces = faux.acces();
        acces.en_clair = en_clair;
        let mut seau = faux.seau();
        seau.adresse = adresse.into();
        S3::ouvrir(seau, acces, Avance::default())
    };
    let ici = faux.seau().adresse;
    assert_eq!(
        ouvrir(&ici, false).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(ouvrir(&ici, true).unwrap().lister("data").unwrap(), []);
    // Une adresse publique, elle, n'est même pas jointe.
    let e = ouvrir("http://192.0.2.1", true).unwrap().lister("data");
    assert_eq!(e.unwrap_err().kind(), ErrorKind::PermissionDenied);
    for faux in [
        "",
        "ftp://x",
        "https://",
        "https://x/chemin",
        "https://x?a=b",
        "x",
    ] {
        let e = ouvrir(faux, true).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{faux}");
    }
}

/// Le processus qui copie n'a pas de réseau : ses connexions lui sont données.
#[test]
fn connections_can_be_given() {
    let faux = Faux::lancer();
    let port = faux.seau().adresse.rsplit_once(':').unwrap().1.to_owned();
    let donnees = Arc::new(AtomicUsize::new(0));
    let compte = donnees.clone();
    let mut acces = faux.acces();
    acces.reseau = Reseau::Donne(Arc::new(move || {
        compte.fetch_add(1, Ordering::SeqCst);
        std::net::TcpStream::connect(format!("127.0.0.1:{port}"))
    }));
    let s = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
    s.ecrire("config", b"x").unwrap();
    assert_eq!(s.lire_tout("config", 1).unwrap(), b"x");
    assert_eq!(donnees.load(Ordering::SeqCst), 1);
    // Un refus n'est pas redemandé ; une coupure, si.
    for (genre, fois) in [(ErrorKind::PermissionDenied, 1), (ErrorKind::TimedOut, 2)] {
        let essais = Arc::new(AtomicUsize::new(0));
        let compte = essais.clone();
        let mut acces = faux.acces();
        acces.reseau = Reseau::Donne(Arc::new(move || {
            compte.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(genre, "non"))
        }));
        let s = S3::ouvrir(faux.seau(), acces, Avance::default()).unwrap();
        assert_eq!(s.lister("data").unwrap_err().kind(), genre);
        assert!(essais.load(Ordering::SeqCst) >= fois);
        assert!(fois > 1 || essais.load(Ordering::SeqCst) == 1);
    }
}

#[test]
fn folders_are_listed_and_entered() {
    let faux = Faux::lancer();
    faux.etat().page = 2;
    let racine = faux.support();
    for d in ["machine-a", "machine-b", "machine-c", "autre"] {
        let s = racine.sous(d).unwrap();
        s.ecrire("config", d.as_bytes()).unwrap();
        s.ecrire("data/x", b"x").unwrap();
        assert_eq!(s.lire_tout("config", 99).unwrap(), d.as_bytes());
    }
    let vus = racine.dossiers("machine-").unwrap();
    assert_eq!(vus, ["machine-a", "machine-b", "machine-c"]);
    assert_eq!(racine.dossiers("rien").unwrap(), Vec::<String>::new());
    assert!(racine.sous("../ailleurs").is_err());
}

#[test]
fn too_wide_a_key_is_seen() {
    let faux = Faux::lancer();
    let s = faux.support();
    s.ecrire("config", b"x").unwrap();
    assert!(!s.efface_les_versions().unwrap());
    faux.etat().efface_versions = true;
    assert!(s.efface_les_versions().unwrap());
    // L'essai n'efface rien.
    assert_eq!(s.lire_tout("config", 1).unwrap(), b"x");
}

/// Un serveur piraté n'envoie pas un nom qui sort du dépôt.
#[test]
fn hostile_listing_is_filtered() {
    let faux = Faux::lancer();
    let s = faux.support();
    s.ecrire("data/a&b<é", b"x").unwrap();
    let intrus = ["data/../../x", "data//x", "data/", "data/./x"];
    faux.etat().intrus = intrus.iter().map(|n| cle(n)).collect();
    assert_eq!(s.lister("data").unwrap(), [("a&b<é".to_owned(), 1)]);
}

#[test]
fn connections_are_kept() {
    let faux = Faux::lancer();
    let s = faux.support();
    for _ in 0..20 {
        s.ecrire("config", b"x").unwrap();
        s.lire_tout("config", 1).unwrap();
    }
    assert_eq!(faux.etat().connexions, 1);
}

/// Copie sans changement d'un service. Rend les requêtes qu'elle a coûté.
fn copie_de_plus(faux: &Faux, cache: Option<&Path>, v: &Path, service: &str) -> Vec<String> {
    faux.recues();
    let mut s = faux.support();
    if let Some(c) = cache {
        s = s.avec_cache(c).unwrap();
    }
    let mut depot = Depot::ouvrir(Arc::new(s), MOT_DE_PASSE).unwrap();
    let mut o = origine();
    o.service = service.into();
    let mut copie = Copie::commencer(&mut depot, o).unwrap();
    copie.dossier(ouvrir(v), "data", &choix(&[], &[])).unwrap();
    copie.finir().unwrap();
    drop(depot);
    faux.recues().iter().map(ToString::to_string).collect()
}

#[test]
fn cost_is_bounded() {
    let essai = Essai::new();
    let v = volume(&essai);
    for n in 0..30 {
        let d = v.join(format!("d{}/e{}", n % 3, n % 5));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(n.to_string()), hasard(200_000, n + 1)).unwrap();
    }
    let faux = Faux::lancer();
    // Une vraie page de S3.
    faux.etat().page = 1000;
    let cache = essai.0.join("cache");
    fs::create_dir(&cache).unwrap();
    drop(Depot::creer(Arc::new(faux.support()), MOT_DE_PASSE).unwrap());
    for n in 0..20u64 {
        // Chaque copie a ses changements : les arbres s'éparpillent dans les paquets.
        fs::write(v.join(format!("d0/e{}/neuf", n % 5)), hasard(5000, n + 99)).unwrap();
        copie_de_plus(&faux, Some(&cache), &v, &format!("essai/{}", n % 4));
    }
    // La première sans changement relit les arbres de la dernière.
    let mut r = Vec::new();
    for service in ["essai/0", "essai/0", "essai/1"] {
        r = copie_de_plus(&faux, Some(&cache), &v, service);
        println!("{service} : {}", r.len());
        assert!(r.len() <= 20, "{} requêtes :\n{}", r.len(), r.join("\n"));
    }
    println!("{}", r.join("\n"));
    let sans = copie_de_plus(&faux, None, &v, "essai/0");
    println!("sans cache : {}", sans.len());
    faux.verser(&essai.depot());
    verifier(&essai);
}

/// Ce que la machine garde n'est cru que si son contenu a son empreinte, et que si le
/// stockage l'a encore.
#[test]
fn local_cache_is_never_trusted_blindly() {
    let essai = Essai::new();
    let cache = essai.0.join("cache");
    fs::create_dir(&cache).unwrap();
    let faux = Faux::lancer();
    let ouvrir = || Arc::new(faux.support().avec_cache(&cache).unwrap());
    let mut depot = Depot::creer(ouvrir(), MOT_DE_PASSE).unwrap();
    let id = depot.deposer(Sorte::Donnees, b"contenu").unwrap();
    depot.cloturer().unwrap();
    let gardes = || -> Vec<_> {
        let l = fs::read_dir(cache.join("index")).unwrap();
        l.map(|e| e.unwrap().path()).collect()
    };
    drop(Depot::ouvrir(ouvrir(), MOT_DE_PASSE).unwrap());
    let garde = gardes().remove(0);
    let bon = fs::read(&garde).unwrap();
    for mauvais in [&b"abime"[..], b""] {
        fs::write(&garde, mauvais).unwrap();
        let depot = Depot::ouvrir(ouvrir(), MOT_DE_PASSE).unwrap();
        assert_eq!(depot.prendre(&id).unwrap(), b"contenu");
        assert_eq!(fs::read(&garde).unwrap(), bon, "remis");
    }
    // Un lien posé là n'est ni suivi, ni écrit à travers.
    let dehors = essai.0.join("dehors");
    fs::write(&dehors, b"a un autre").unwrap();
    fs::remove_file(&garde).unwrap();
    std::os::unix::fs::symlink(&dehors, &garde).unwrap();
    Depot::ouvrir(ouvrir(), MOT_DE_PASSE).unwrap();
    assert_eq!(fs::read(&dehors).unwrap(), b"a un autre");
    // Demandé sans avoir été listé, il est demandé au stockage.
    let nom = format!("index/{}", garde.file_name().unwrap().to_str().unwrap());
    faux.support().effacer(&nom).unwrap();
    let e = ouvrir().lire_tout(&nom, 1 << 20).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    // Parti du stockage, il part d'ici.
    ouvrir().lister("index").unwrap();
    assert_eq!(gardes().len(), 0);
}

/// Un vrai serveur, à la main. `S3_ADRESSE`, `S3_SEAU`, `S3_CLE`, `S3_SECRET`, et
/// `S3_AUTORITE` (certificat en DER) si l'adresse est en https.
#[test]
#[ignore = "demande un vrai serveur S3"]
fn real_server() {
    let lire = |n: &str| std::env::var(n).expect(n);
    let cert = std::env::var("S3_AUTORITE").ok();
    let cert = cert.map(|c| fs::read(c).unwrap().into());
    let ouvrir = |prefixe: &str| {
        let seau = Seau {
            adresse: lire("S3_ADRESSE"),
            region: "us-east-1".into(),
            nom: lire("S3_SEAU"),
            prefixe: prefixe.into(),
            cle: lire("S3_CLE"),
            secret: lire("S3_SECRET").into(),
        };
        let acces = Acces {
            tls: faux_s3::client(cert.as_ref()),
            reseau: Reseau::Ici(|_| true),
            en_clair: cert.is_none(),
            delais: Default::default(),
        };
        S3::ouvrir(seau, acces, Avance::default()).unwrap()
    };
    let hasard = format!("{}", std::process::id());
    let s = ouvrir(&format!("suite {hasard}+é"));
    suite::passer(&s);
    println!("versions : {:?}", s.versions());
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("gros"), volume::hasard(40 << 20, 3)).unwrap();
    let depot = format!("depot-{hasard}");
    println!("dépôt : {depot}");
    let mut depot = Depot::creer(Arc::new(ouvrir(&depot)), MOT_DE_PASSE).unwrap();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
}
