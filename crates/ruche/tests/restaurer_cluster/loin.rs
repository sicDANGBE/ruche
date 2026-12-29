//! De vraies machines copient sur le disque d'une autre, par le vrai lien.

use ruche_coffre::distant::{Requete, entete};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::deux::{DONNEES, declarer, disque_sur, garnir};
use super::*;

const VERS: &str = "[sauvegarde]\nvers = [\"loin\"]\n";

fn depots(d: &Path) -> Vec<String> {
    let noms = std::fs::read_dir(d).unwrap();
    let noms = noms.map(|e| e.unwrap().file_name().into_string().unwrap());
    let mut noms: Vec<_> = noms.filter(|n| n.starts_with("machine-")).collect();
    noms.sort();
    noms
}

/// Quelqu'un ouvre ce disque aux autres, sur la machine qui l'a.
fn confirmer(m: &Machine, dossier: &Path) {
    jusqua("elle connaît le disque", || {
        let o = m.ruche(&["disque", "accepter", "loin"]);
        let dit = String::from_utf8_lossy(&o.stdout).into_owned();
        o.status.success() && dit.contains(dossier.to_str().unwrap()) && dit.contains("50 %")
    });
}

/// `ruche restaurer`, avec l'accord en entrée.
fn restaurer(m: &Machine, args: &[&str]) -> Output {
    let mut c = m.commande();
    let c = c.arg("restaurer").args(args).stdin(Stdio::piped());
    let c = c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut c = c.spawn().unwrap();
    let _ = c.stdin.take().unwrap().write_all(b"restaurer\n");
    c.wait_with_output().unwrap()
}

/// Deux machines copient chez une troisième : chacune voit et remplit son dossier, et lui
/// seul. La troisième s'éteint puis revient.
#[test]
fn machine_sees_only_its_own_folder() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (a, b) = duo(&d.path());
    let c = Machine::neuve(&d.path(), "c");
    relier(&[&a, &b, &c], &["b", "c"]);
    toutes_votent(&a, [&b, &c]);
    a.appliquer(MAISON);
    disque_sur(&a, "loin", "c", dd.path());
    a.appliquer(&service("web", None, &format!("{DONNEES}{VERS}")));
    a.appliquer(&service("base", Some("b"), &format!("{DONNEES}{VERS}")));
    jusqua("b l'apprend", || est_sur(&b, "base", "b"));
    garnir(&a, "web", "de a, en clair");
    garnir(&b, "base", "de b, en clair");
    for m in [&a, &b, &c] {
        bon(&avec_parts(m, &["unlock"], &a));
    }

    // L'état du cluster ne suffit pas à ouvrir le disque de c.
    let o = a.ruche(&["sauvegarde", "lancer"]);
    let dit = String::from_utf8_lossy(&o.stdout).into_owned() + &err(&o);
    assert!(!o.status.success() && dit.contains("R1745"), "{dit}");
    assert!(depots(dd.path()).is_empty());
    confirmer(&c, dd.path());
    let dit = a.ok(&["sauvegarde", "lancer"]);
    assert!(dit.contains("✓ maison/web → loin"), "{dit}");
    assert_eq!(depots(dd.path()), ["machine-1-1"]);
    // Le sien ne se voit pas chez l'autre, qui n'a encore rien.
    let o = b.ruche(&["sauvegarde", "lister", "base", "-n", "maison"]);
    assert!(!String::from_utf8_lossy(&o.stdout).contains("web"));
    let dit = b.ok(&["sauvegarde", "lancer", "-n", "maison"]);
    assert!(dit.contains("✓ maison/base → loin"), "{dit}");
    assert_eq!(depots(dd.path()), ["machine-1-1", "machine-2-1"]);
    let combien = |n: u32| {
        let s = dd.path().join(format!("machine-{n}-1/snapshots"));
        std::fs::read_dir(s).unwrap().count()
    };
    let vus = (combien(1), combien(2));
    for m in [&a, &b] {
        let service = if m.port == a.port { "web" } else { "base" };
        let dit = m.ok(&["sauvegarde", "lister", service, "-n", "maison"]);
        assert!(dit.contains("loin"), "{dit}");
    }
    let grep = Command::new("grep")
        .args(["-rq", "en clair"])
        .arg(dd.path())
        .status();
    assert_eq!(grep.unwrap().code(), Some(1), "lisible chez l'autre");

    // Elle s'éteint : dit, sans attendre longtemps. Elle revient : tout reprend.
    let c = {
        let mut c = c;
        tuer(&mut c);
        jusqua("a le voit", || a.presentes() == 2);
        let o = a.ruche(&["sauvegarde", "lancer", "web", "-n", "maison"]);
        let dit = String::from_utf8_lossy(&o.stdout).into_owned() + &err(&o);
        assert!(
            !o.status.success() && dit.contains("« c » ne répond pas"),
            "{dit}"
        );
        Machine::demarrer(c.data.clone(), c.port)
    };
    jusqua("c revient", || a.presentes() == 3);
    jusqua("la copie repart", || {
        let o = a.ruche(&["sauvegarde", "lancer", "web", "-n", "maison"]);
        o.status.success()
    });
    assert!(combien(1) > vus.0 && combien(2) == vus.1);
    drop(c);
}

/// Et la copie revient par le même chemin, à la date voulue.
#[test]
fn a_service_comes_back_from_another_machine() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (a, b) = duo(&d.path());
    relier(&[&a, &b], &["b"]);
    a.appliquer(MAISON);
    disque_sur(&a, "loin", "b", dd.path());
    confirmer(&b, dd.path());
    a.appliquer(&service("web", None, &format!("{DONNEES}{VERS}")));
    garnir(&a, "web", "bonjour");
    for m in [&a, &b] {
        bon(&avec_parts(m, &["unlock"], &a));
    }
    a.ok(&["sauvegarde", "lancer"]);
    let page = a.data.join("volumes/maison_web/donnees/page");
    let web = ["web", "-n", "maison"];
    for avant in [
        &["--avant", "2020-01-01"][..],
        &["--avant", "2099-01-01"],
        &[],
    ] {
        std::fs::write(&page, "gribouillis").unwrap();
        let o = restaurer(&a, &[&web[..], avant].concat());
        if avant.first().is_some_and(|_| avant[1].starts_with("2020")) {
            refuse(&o, "R1726");
            continue;
        }
        bon(&o);
        assert_eq!(std::fs::read_to_string(&page).unwrap(), "bonjour");
    }
    // Sans aucun démon, la machine qui a le disque rend le dépôt.
    let vers = d.path().join("rendu");
    let rendre = |avant: &[&str]| {
        let mut c = bin();
        c.args(["disque", "rendre"])
            .arg(dd.path().join("machine-1-1"));
        c.arg("--vers").arg(&vers).args(avant).output().unwrap()
    };
    let o = rendre(&["--avant", "2020-01-01"]);
    assert!(
        !o.status.success() && err(&o).contains("à cette date"),
        "{}",
        err(&o)
    );
    assert!(bon(&rendre(&[])).contains("✓"));
    let la = vers.join("machine-1-1");
    assert!(la.join("config").exists() && la.join("ruche.cle").exists());
    assert!(!rendre(&[]).status.success(), "par-dessus un autre");
}

/// Un témoin porte le disque : il range, il rend, et n'a toujours aucune clé.
#[test]
fn a_witness_holds_copies_it_cannot_read() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (a, b) = duo(&d.path());
    a.ok(&["node", "add", "ionos", &b.carte(&[]), "--temoin"]);
    b.ok(&["join", &a.carte(&[])]);
    jusqua("cluster relié", || {
        a.presentes() == 2 && b.presentes() == 2
    });
    a.appliquer(MAISON);
    disque_sur(&a, "loin", "ionos", dd.path());
    confirmer(&b, dd.path());
    let dit = declarer(&a, &service("web", None, &format!("{DONNEES}{VERS}")));
    assert!(!dit.contains("W024"), "{dit}");
    garnir(&a, "web", "bonjour");
    bon(&avec_parts(&a, &["unlock"], &a));
    let dit = a.ok(&["sauvegarde", "lancer"]);
    assert!(dit.contains("✓ maison/web → loin"), "{dit}");
    assert_eq!(depots(dd.path()), ["machine-1-1"]);
    let page = a.data.join("volumes/maison_web/donnees/page");
    std::fs::write(&page, "gribouillis").unwrap();
    bon(&restaurer(&a, &["web", "-n", "maison"]));
    assert_eq!(std::fs::read_to_string(&page).unwrap(), "bonjour");
    refuse(&avec_parts(&b, &["sauvegarde", "cle"], &a), "R1717");
}

/// Tout le cluster est perdu, il reste le disque d'une machine : ce que `disque rendre` en
/// tire remonte le serveur, services compris.
#[test]
fn given_back_repository_rebuilds_the_lost_server() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (mut a, mut b) = duo(&d.path());
    relier(&[&a, &b], &["b"]);
    a.appliquer(MAISON);
    disque_sur(&a, "loin", "b", dd.path());
    confirmer(&b, dd.path());
    a.appliquer(&service("web", None, &format!("{DONNEES}{VERS}")));
    garnir(&a, "web", "bonjour");
    bon(&avec_parts(&a, &["unlock"], &a));
    a.ok(&["sauvegarde", "lancer"]);
    let (nom, vraies) = (mon_nom(&a), parts(&a));
    tuer(&mut a);
    tuer(&mut b);

    let vers = d.path().join("rendu");
    let mut c = bin();
    c.args(["disque", "rendre"])
        .arg(dd.path().join("machine-1-1"));
    let dit = bon(&c.arg("--vers").arg(&vers).output().unwrap());
    let vers = vers.to_str().unwrap();
    assert!(dit.contains(&format!("--depuis {vers}`")), "{dit}");

    let mut neuf = Machine::neuve(&d.path(), "neuf");
    tuer(&mut neuf);
    let lignes = [&*vraies[0], &vraies[2], &nom];
    let depuis = ["--depuis", vers, "--cluster-perdu"];
    let o = remonter(&neuf, &depuis, &lignes);
    assert!(bon(&o).contains("Démarrez maintenant"));
    let neuf = Machine::demarrer(neuf.data.clone(), neuf.port);
    let dit = bon(&remonter(&neuf, &[], &lignes[..2]));
    assert!(dit.contains("est remonté"), "{dit}");
    assert_eq!(mon_nom(&neuf), nom);
    let page = neuf.data.join("volumes/maison_web/donnees/page");
    assert_eq!(std::fs::read_to_string(page).unwrap(), "bonjour");
}

async fn repondu(flux: &mut Flux) -> String {
    let n = flux.read_u32().await.unwrap();
    let mut t = vec![0; n as usize];
    flux.read_exact(&mut t).await.unwrap();
    String::from_utf8(t).unwrap()
}

fn fichiers(d: &Path) -> Vec<PathBuf> {
    let o = Command::new("find").arg(d).args(["-type", "f"]).output();
    let dit = String::from_utf8(o.unwrap().stdout).unwrap();
    dit.lines().map(PathBuf::from).collect()
}

/// Un pirate a la machine des services : ses données, sa clé, et son propre programme au
/// bout du vrai lien. Il efface tout, ici et chez l'autre. `--avant` rend les données.
#[tokio::test(flavor = "multi_thread")]
async fn a_pirate_who_erases_everything_loses_to_a_date() {
    if sans_root() {
        return;
    }
    let d = Ext4::new();
    let dd = tempfile::tempdir_in("/dev/shm").unwrap();
    let (a, b) = duo(&d.path());
    relier(&[&a, &b], &["b"]);
    a.appliquer(MAISON);
    disque_sur(&a, "loin", "b", dd.path());
    confirmer(&b, dd.path());
    a.appliquer(&service("web", None, &format!("{DONNEES}{VERS}")));
    garnir(&a, "web", "bonjour");
    for m in [&a, &b] {
        bon(&avec_parts(m, &["unlock"], &a));
    }
    a.ok(&["sauvegarde", "lancer"]);
    std::thread::sleep(Duration::from_millis(1100));
    let date = Command::new("date").arg("+%F %T").output().unwrap();
    let date = String::from_utf8(date.stdout).unwrap().trim().to_owned();
    std::thread::sleep(Duration::from_millis(1100));

    let depot = dd.path().join("machine-1-1");
    let noms = fichiers(&depot);
    assert!(noms.len() > 5, "{noms:?}");
    let (data, port) = (a.data.clone(), a.port);
    std::fs::remove_dir_all(data.join("volumes/maison_web")).unwrap();
    let (lien, _, tenu) = pirater(a, Arc::new(Muet)).await;
    let q = br#"{"disque":"loin","numero":1,"but":"Copier"}"#;
    // 21 : une machine vient dans son dépôt.
    let ouverture = [&[21][..], q].concat();
    let debut = Instant::now();
    let mut flux = loop {
        match lien.flux(2, ouverture.clone()).await {
            Ok(f) => break f,
            Err(e) => assert!(debut.elapsed() < Duration::from_secs(20), "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(repondu(&mut flux).await, "\"Ouvert\"");
    for f in &noms {
        let nom = f.strip_prefix(&depot).unwrap().to_str().unwrap();
        let q = entete(&Requete::Jeter(nom.into())).unwrap();
        flux.write_all(&q).await.unwrap();
        eprintln!("jeter {nom} : {}", repondu(&mut flux).await);
    }
    for quoi in ["data", "index", "snapshots"] {
        assert!(fichiers(&depot.join(quoi)).is_empty(), "{quoi}");
    }
    // La corbeille n'est pas à lui.
    let jetes = fichiers(&depot.join("corbeille"));
    assert!(jetes.len() > 5, "{jetes:?}");
    for f in &jetes {
        let nom = f.strip_prefix(&depot).unwrap().to_str().unwrap();
        let q = entete(&Requete::Jeter(nom.into())).unwrap();
        flux.write_all(&q).await.unwrap();
        let dit = repondu(&mut flux).await;
        assert!(dit.contains("Refus"), "{nom} : {dit}");
    }
    assert_eq!(fichiers(&depot.join("corbeille")), jetes);
    let _ = flux.shutdown().await;
    lien.arreter();
    drop((flux, tenu));

    // Assainie, elle ne voit plus rien ; avec une date, tout revient.
    let a = Machine::demarrer(data, port);
    jusqua("reliée", || a.presentes() == 2);
    bon(&avec_parts(&a, &["unlock"], &a));
    let web = ["web", "-n", "maison", "--depuis", "loin"];
    let o = restaurer(&a, &web);
    assert!(!o.status.success(), "{}", err(&o));
    bon(&restaurer(&a, &[&web[..], &["--avant", &date]].concat()));
    let page = a.data.join("volumes/maison_web/donnees/page");
    assert_eq!(std::fs::read_to_string(page).unwrap(), "bonjour");
}
