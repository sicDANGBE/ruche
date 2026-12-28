//! Ce qui tourne mal pendant une copie, dans le volume ou dans le dépôt. Rien
//! ne doit manquer sans le dire.

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::Mutex;

use super::*;

/// Dossier où monter quelque chose, démonté à la fin.
struct Monte(PathBuf);

impl Monte {
    fn tmpfs(ici: &Path) -> Self {
        fs::create_dir_all(ici).unwrap();
        let s = Command::new("mount")
            .args(["-t", "tmpfs", "essai"])
            .arg(ici)
            .status();
        assert!(s.unwrap().success(), "mount demande root");
        Monte(ici.to_owned())
    }
}

impl Drop for Monte {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.0).status();
    }
}

/// Petit programme Python qui fait ce que Rust ne fait pas sans `unsafe`. Il
/// avance d'une étape à chaque ligne reçue, et répond quand elle est faite.
struct Python(Child, ChildStdin, BufReader<ChildStdout>);

impl Python {
    fn new(programme: &str, fichier: &Path) -> Self {
        let mut p = Command::new("python3")
            .args(["-I", "-u", "-c", programme])
            .arg(fichier)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (entree, sortie) = (p.stdin.take().unwrap(), p.stdout.take().unwrap());
        let mut p = Python(p, entree, BufReader::new(sortie));
        p.attendre();
        p
    }

    fn attendre(&mut self) {
        let mut ligne = String::new();
        self.2.read_line(&mut ligne).unwrap();
        assert_eq!(ligne, "fait\n");
    }

    fn suite(&mut self) {
        self.1.write_all(b"suite\n").unwrap();
        self.attendre();
    }
}

impl Drop for Python {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn maintenant() -> Origine {
    Origine {
        date: SystemTime::now(),
        ..origine()
    }
}

/// Copie datée de l'heure qu'il est, comme le fera Ruche.
fn copier_ici(depot: &mut Depot, volume: &Path) -> Instantane {
    let mut copie = Copie::commencer(depot, maintenant()).unwrap();
    copie
        .dossier(ouvrir(volume), "data", &choix(&[], &[]))
        .unwrap();
    copie.finir().unwrap()
}

/// Une page déjà modifiée se réécrit sans que le noyau change `ctime`.
#[test]
fn change_through_a_mapping_is_never_missed() {
    const PROGRAMME: &str = "
import mmap, sys
f = open(sys.argv[1], 'r+b')
m = mmap.mmap(f.fileno(), 0)
for v in (b'version1', b'version2', b'version3', b'version4'):
    m[0:8] = v
    print('fait')
    sys.stdin.readline()
";
    let essai = Essai::new();
    let v = volume(&essai);
    let _monte = Monte::tmpfs(&essai.0.join("memoire"));
    let mut depot = essai.creer();
    // Un tmpfs n'écrit jamais ses pages : rien n'y signale ces écritures.
    for ici in [v, essai.0.join("memoire")] {
        fs::write(ici.join("f"), vec![b'.'; 8192]).unwrap();
        let mut p = Python::new(PROGRAMME, &ici.join("f"));
        for version in ["version1", "version2", "version3"] {
            std::thread::sleep(Duration::from_secs(4));
            copier_ici(&mut depot, &ici);
            let lu = essai.restic_ok(&["dump", "latest", "/data/f"]);
            assert_eq!(&lu[..8], version.as_bytes(), "{}", ici.display());
            p.suite();
        }
    }
}

/// Fait `action` une fois, pendant la lecture de `data/m/gros`.
fn pendant(essai: &Essai, action: impl FnOnce() + Send + 'static) -> Depot {
    let action = Mutex::new(Some(action));
    let espion = Espion(essai.support(), move |nom: &str| {
        let action = nom
            .starts_with("data/")
            .then(|| action.lock().unwrap().take());
        if let Some(f) = action.flatten() {
            f();
        }
        Ok(())
    });
    Depot::ouvrir(Arc::new(espion), MOT_DE_PASSE).unwrap()
}

#[test]
fn moved_message_is_still_copied() {
    let essai = Essai::new();
    let v = volume(&essai);
    for d in ["cur", "m", "new"] {
        fs::create_dir(v.join(d)).unwrap();
    }
    fs::write(v.join("new/message"), "cher ami").unwrap();
    fs::write(v.join("m/gros"), hasard(30_000_000, 20)).unwrap();
    drop(essai.creer());
    // Lu entre-temps : il quitte `new`, pas encore vu, pour `cur`, déjà fini.
    let (de, vers) = (v.join("new/message"), v.join("cur/message:2,S"));
    let mut depot = pendant(&essai, move || fs::rename(de, vers).unwrap());
    let i = copier_ici(&mut depot, &v);
    let lu = essai.restic_ok(&["dump", "latest", "/data/cur/message:2,S"]);
    assert_eq!(lu, b"cher ami");
    // Compté une fois, malgré les deux passages.
    assert_eq!((i.octets, i.changes, i.complet), (30_000_008, 0, true));
}

#[test]
fn folder_that_never_rests_is_reported() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    fs::write(v.join("d/a"), "x").unwrap();
    fs::write(v.join("gros"), hasard(3_000_000, 21)).unwrap();
    let mut depot = essai.creer();
    let fini = AtomicBool::new(false);
    let i = std::thread::scope(|s| {
        s.spawn(|| {
            while !fini.load(Ordering::Relaxed) {
                fs::rename(v.join("d/a"), v.join("d/b")).unwrap();
                fs::rename(v.join("d/b"), v.join("d/a")).unwrap();
            }
        });
        let i = copier_ici(&mut depot, &v);
        fini.store(true, Ordering::Relaxed);
        i
    });
    assert!(i.changes_pendant.iter().any(|c| c == "data/d"), "{i:?}");
}

#[test]
fn erased_file_and_folder_are_not_errors() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir_all(v.join("z/dedans")).unwrap();
    fs::write(v.join("reste"), "x").unwrap();
    fs::create_dir(v.join("m")).unwrap();
    fs::write(v.join("m/gros"), hasard(30_000_000, 22)).unwrap();
    drop(essai.creer());
    let (d, f) = (v.join("z"), v.join("reste"));
    let mut depot = pendant(&essai, move || {
        fs::remove_dir_all(d).unwrap();
        fs::remove_file(f).unwrap();
    });
    let i = copier_ici(&mut depot, &v);
    assert!(i.complet && i.non_copies.is_empty(), "{i:?}");
    assert_eq!(liste(&essai), ["/data", "/data/m", "/data/m/gros"]);
}

/// Des dossiers naissent et meurent sans arrêt : jamais une erreur.
#[test]
fn folders_erased_while_listed_are_not_errors() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("x"), "x").unwrap();
    let mut depot = essai.creer();
    let fini = AtomicBool::new(false);
    let copies = std::thread::scope(|s| {
        s.spawn(|| {
            while !fini.load(Ordering::Relaxed) {
                fs::create_dir_all(v.join("d/e")).unwrap();
                fs::remove_dir_all(v.join("d")).unwrap();
            }
        });
        let copies: Vec<_> = (0..12).map(|_| copier_ici(&mut depot, &v)).collect();
        fini.store(true, Ordering::Relaxed);
        copies
    });
    for i in copies {
        assert!(i.non_copies.is_empty(), "{i:?}");
    }
}

/// Un bail (`F_SETLEASE`) fait refuser l'ouverture pendant 45 s.
#[test]
fn leased_file_is_listed_as_not_copied() {
    const PROGRAMME: &str = "
import fcntl, os, signal, sys
signal.signal(signal.SIGIO, signal.SIG_IGN)
f = os.open(sys.argv[1], os.O_RDWR)
fcntl.fcntl(f, fcntl.F_SETLEASE, fcntl.F_WRLCK)
print('fait')
sys.stdin.readline()
os.close(f)
print('fait')
sys.stdin.readline()
";
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("bail"), "sous bail").unwrap();
    fs::write(v.join("libre"), "libre").unwrap();
    let mut p = Python::new(PROGRAMME, &v.join("bail"));
    let mut depot = essai.creer();
    let i = copier_ici(&mut depot, &v);
    assert_eq!((i.complet, i.non_copies_total, i.changes), (false, 1, 0));
    assert_eq!(i.non_copies[0].chemin, "data/bail");
    assert!(
        i.non_copies[0].raison.contains("lecture impossible"),
        "{i:?}"
    );
    assert_eq!(liste(&essai), ["/data", "/data/libre"]);
    // On le sait encore plus tard, et avec restic.
    assert_eq!(depot.instantanes().unwrap().instantanes, [i]);
    let cherche = ["snapshots", "--json", "--tag", "incomplet"];
    let json = |args: &[&str]| -> Vec<serde_json::Value> {
        serde_json::from_slice(&essai.restic_ok(args)).unwrap()
    };
    assert_eq!(json(&cherche).len(), 1);
    p.suite();
    let i = copier_ici(&mut depot, &v);
    assert!(i.complet && i.non_copies.is_empty(), "{i:?}");
    assert_eq!(json(&cherche).len(), 1);
}

#[test]
fn mount_inside_the_volume_is_not_crossed() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("x"), "x").unwrap();
    let _monte = Monte::tmpfs(&v.join("ailleurs"));
    fs::write(v.join("ailleurs/secret"), "autre disque").unwrap();
    let mut depot = essai.creer();
    let i = copier_ici(&mut depot, &v);
    assert!(!i.complet && i.non_copies[0].chemin == "data/ailleurs");
    assert_eq!(liste(&essai), ["/data", "/data/x"]);
    // Demandé par son nom : une erreur.
    let r = copier(&mut depot, &v, &choix(&["data/ailleurs"], &[]));
    assert!(matches!(r, Err(CoffreError::Lecture { .. })), "{r:?}");
}

#[test]
fn owners_out_of_the_range_are_nobody_and_counted() {
    let essai = Essai::new();
    let v = volume(&essai);
    for (nom, uid, gid) in [
        ("dernier", BASE + 65_535, BASE),
        ("au dela", BASE + 65_536, BASE + 70_000),
        ("avant", BASE - 1, BASE),
    ] {
        fs::write(v.join(nom), nom).unwrap();
        lchown(v.join(nom), Some(uid), Some(gid)).unwrap();
    }
    lchown(&v, Some(BASE), Some(BASE)).unwrap();
    let mut c = choix(&[], &[]);
    c.base_uid = BASE;
    let mut depot = essai.creer();
    // La seconde copie ne relit rien, et compte pareil.
    for _ in 0..2 {
        let i = copier(&mut depot, &v, &c).unwrap();
        assert_eq!(i.remplaces, 3);
    }
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    let uid = |nom: &str| fs::metadata(rendu.join("data").join(nom)).unwrap().uid();
    assert_eq!(uid("dernier"), 65_535);
    assert_eq!(uid("au dela"), 65_534);
    assert_eq!(uid("avant"), 65_534);
}

/// Copie faite avec une plage, puis une autre, sans toucher aux fichiers.
#[test]
fn owners_in_attributes_follow_a_new_range() {
    let essai = Essai::new();
    let v = volume(&essai);
    let f = v.join("f");
    fs::write(&f, "x").unwrap();
    let mut acl = vec![2, 0, 0, 0];
    for (sorte, id) in [
        (1u16, u32::MAX),
        (2, 1005),
        (4, u32::MAX),
        (16, u32::MAX),
        (32, u32::MAX),
    ] {
        acl.extend(sorte.to_le_bytes());
        acl.extend(4u16.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    attribut(&f, "system.posix_acl_access", &acl);
    let mut depot = essai.creer();
    for (n, base) in [0, 1000].into_iter().enumerate() {
        let mut c = choix(&[], &[]);
        c.base_uid = base;
        copier(&mut depot, &v, &c).unwrap();
        let rendu = essai.0.join(format!("rendu {n}"));
        essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
        let lu = attribut_lu(&rendu.join("data/f"), "system.posix_acl_access").unwrap();
        assert_eq!(lu[16..20], (1005 - base).to_le_bytes(), "plage {base}");
    }
}

#[test]
fn too_many_attributes_are_cut_and_reported() {
    let essai = Essai::new();
    let v = essai.0.join("volume");
    let _monte = Monte::tmpfs(&v);
    fs::write(v.join("f"), "x").unwrap();
    for n in 10..30 {
        attribut(&v.join("f"), &format!("trusted.a{n}"), &vec![7; 60_000]);
    }
    let mut depot = essai.creer();
    let i = copier_ici(&mut depot, &v);
    assert!(!i.complet && i.non_copies[0].chemin == "data/f", "{i:?}");
    assert!(i.non_copies[0].raison.contains("attributs"), "{i:?}");
    // Le contenu et le début des attributs y sont.
    assert_eq!(essai.restic_ok(&["dump", "latest", "/data/f"]), b"x");
    assert!(i.nouveaux < 1 << 21);
}

#[test]
fn hard_links_come_back_linked() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    fs::write(v.join("un"), "partagé").unwrap();
    fs::hard_link(v.join("un"), v.join("d/deux")).unwrap();
    fs::write(v.join("seul"), "partagé").unwrap();
    let mut depot = essai.creer();
    copier_ici(&mut depot, &v);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    let infos = |n: &str| fs::metadata(rendu.join("data").join(n)).unwrap();
    assert_eq!(infos("un").ino(), infos("d/deux").ino());
    assert_eq!((infos("un").nlink(), infos("seul").nlink()), (2, 1));
    assert_eq!(
        fs::read(rendu.join("data/d/deux")).unwrap(),
        "partagé".as_bytes()
    );
}

/// Copie 40 Mo sans motif, puis perd un paquet de données et en coupe un autre
/// à `reste` octets.
fn abimer(essai: &Essai, v: &Path, reste: u64) -> Instantane {
    fs::write(v.join("a"), hasard(40_000_000, 23)).unwrap();
    let mut depot = essai.creer();
    let i = copier(&mut depot, v, &choix(&[], &[])).unwrap();
    drop(depot);
    // Restent un paquet de données et celui des arbres.
    let mut paquets = essai.fichiers("data");
    paquets.sort_by_key(|p| fs::metadata(p).unwrap().len());
    assert_eq!(paquets.len(), 4);
    fs::remove_file(&paquets[3]).unwrap();
    let f = File::options().write(true).open(&paquets[2]).unwrap();
    f.set_len(reste).unwrap();
    assert!(!essai.restic(&["check"]).status.success());
    i
}

#[test]
fn lost_or_cut_packs_are_sent_again() {
    let essai = Essai::new();
    let v = volume(&essai);
    let premier = abimer(&essai, &v, 1000);
    let mut depot = essai.ouvrir().unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.complet && i.nouveaux > 30_000_000, "{i:?}");
    assert!(i.alertes[0].contains("2 paquets"), "{i:?}");
    // La suivante n'a rien à renvoyer, mais le dit encore : rien n'est réparé.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.alertes[0].contains("2 paquets"), "{i:?}");
    assert_eq!(i.nouveaux, 0);
    drop(depot);
    assert!(!essai.restic(&["check"]).status.success());
    essai.restic_ok(&["repair", "index"]);
    // L'ancienne copie est réparée aussi : ses fichiers sont encore là.
    verifier(&essai);
    let a = fs::read(v.join("a")).unwrap();
    for id in [premier.id, i.id] {
        assert!(essai.restic_ok(&["dump", &id.to_string(), "/data/a"]) == a);
    }
    let i = copier(&mut essai.ouvrir().unwrap(), &v, &choix(&[], &[])).unwrap();
    assert_eq!((i.alertes.len(), i.nouveaux), (0, 0));
}

/// Le fichier a disparu du service : le début du paquet coupé est tout ce qui
/// en reste, une copie ne doit pas le faire oublier.
#[test]
fn whole_blobs_of_a_cut_pack_are_never_dropped() {
    let essai = Essai::new();
    let v = volume(&essai);
    abimer(&essai, &v, 10_000_000);
    fs::remove_file(v.join("a")).unwrap();
    fs::write(v.join("b"), "autre").unwrap();
    let liste = String::from_utf8(essai.restic_ok(&["list", "blobs"])).unwrap();
    let ids: Vec<Empreinte> = liste
        .lines()
        .filter_map(|l| Empreinte::lire(l.strip_prefix("data ")?))
        .collect();
    let lisibles = |depot: &Depot| -> Vec<Empreinte> {
        let bons = ids.iter().filter(|id| depot.prendre(id).is_ok());
        bons.copied().collect()
    };
    let mut depot = essai.ouvrir().unwrap();
    let avant = lisibles(&depot);
    assert!(avant.len() > 3 && avant.len() < ids.len());
    let index = essai.fichiers("index");
    Copie::commencer(&mut depot, origine())
        .unwrap()
        .abandonner();
    assert_eq!(lisibles(&depot), avant);
    drop(depot);
    let mut depot = essai.ouvrir().unwrap();
    assert_eq!(lisibles(&depot), avant);
    assert_eq!(essai.fichiers("index"), index);
    // La copie abandonnée n'a prévenu personne : la suivante le fait.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.alertes[0].contains("2 paquets"), "{i:?}");
    drop(depot);
    assert_eq!(lisibles(&essai.ouvrir().unwrap()), avant);
}

#[test]
fn damaged_trees_are_written_again() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir_all(v.join("d/e")).unwrap();
    fs::write(v.join("d/e/f"), hasard(2_000_000, 24)).unwrap();
    let mut depot = essai.creer();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    drop(depot);
    // Tous les arbres abîmés d'un coup, à taille égale.
    let mut paquets = essai.fichiers("data");
    paquets.sort_by_key(|p| fs::metadata(p).unwrap().len());
    let mut octets = fs::read(&paquets[0]).unwrap();
    for o in octets.iter_mut().step_by(50) {
        *o ^= 1;
    }
    fs::write(&paquets[0], &octets).unwrap();
    let mut depot = essai.ouvrir().unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.complet && i.alertes[0].contains("arbre"), "{i:?}");
    // Quatre arbres réécrits, aucune donnée.
    assert!((1..10_000).contains(&i.nouveaux), "{i:?}");
    // Le paquet abîmé parti, tout se lit sans lui.
    drop(depot);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    assert_eq!(etat(&rendu.join("data"), 0), etat(&v, 0));
    let mut depot = essai.ouvrir().unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!((i.alertes.len(), i.nouveaux), (0, 0));
}

#[test]
fn damaged_snapshot_blocks_nothing() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "a").unwrap();
    let mut depot = essai.creer();
    let premier = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let second = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let fichier = essai.depot().join(format!("snapshots/{}", second.id));
    fs::write(&fichier, "abîmé").unwrap();
    let lus = depot.instantanes().unwrap();
    assert_eq!(lus.instantanes, std::slice::from_ref(&premier));
    assert_eq!(lus.abimes, [second.id]);
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.alertes[0].contains(&second.id.to_string()), "{i:?}");
    assert_eq!(depot.instantanes().unwrap().instantanes, [premier, i]);
}
