//! Copier des dossiers et des flux. Le vrai programme `restic` relit tout.
//! Ces tests demandent root : propriétaires, périphériques, petit disque.

mod commun;
mod incidents;

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, chown, lchown, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::{
    Choix, CoffreError, Copie, Depot, Dossier, Empreinte, Instantane, Origine, Sorte, Support,
};
use rustix::fs::XattrFlags;

const BASE: u32 = 300_000;

/// Octets sans motif, toujours les mêmes pour une graine.
struct Hasard(u64);

impl Read for Hasard {
    fn read(&mut self, tampon: &mut [u8]) -> io::Result<usize> {
        for morceau in tampon.chunks_mut(8) {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            morceau.copy_from_slice(&self.0.to_le_bytes()[..morceau.len()]);
        }
        Ok(tampon.len())
    }
}

fn hasard(taille: usize, graine: u64) -> Vec<u8> {
    let mut octets = vec![0; taille];
    Hasard(graine).read_exact(&mut octets).unwrap();
    octets
}

fn volume(essai: &Essai) -> PathBuf {
    let v = essai.0.join("volume");
    fs::create_dir(&v).unwrap();
    v
}

fn ouvrir(dossier: &Path) -> OwnedFd {
    File::open(dossier).unwrap().into()
}

fn origine() -> Origine {
    Origine {
        machine: "dsm01".into(),
        service: "essai/web".into(),
        // Les fichiers d'essai viennent d'être écrits : sans cette avance,
        // la copie suivante les relirait par prudence.
        date: SystemTime::now() + Duration::from_secs(5),
    }
}

fn choix(dossiers: &[&str], exclure: &[&str]) -> Choix {
    let liste = |l: &[&str]| l.iter().map(|d| (*d).to_owned()).collect();
    Choix {
        dossiers: liste(dossiers),
        exclure: liste(exclure),
        base_uid: 0,
    }
}

/// Copie `volume` sous le nom `data`.
fn copier(depot: &mut Depot, volume: &Path, choix: &Choix) -> Result<Instantane, CoffreError> {
    let mut copie = Copie::commencer(depot, origine())?;
    copie.dossier(ouvrir(volume), "data", choix)?;
    copie.finir()
}

fn verifier(essai: &Essai) {
    let sortie = essai.restic_ok(&["check", "--read-data"]);
    let sortie = String::from_utf8_lossy(&sortie);
    assert!(sortie.contains("no errors were found"), "{sortie}");
}

/// Chemins du dernier instantané, selon restic.
fn liste(essai: &Essai) -> Vec<String> {
    let sortie = String::from_utf8(essai.restic_ok(&["ls", "-q", "latest"])).unwrap();
    let lignes = sortie.lines().filter(|l| l.starts_with('/'));
    lignes.map(str::to_owned).collect()
}

fn attribut(chemin: &Path, nom: &str, valeur: &[u8]) {
    rustix::fs::lsetxattr(chemin, nom, valeur, XattrFlags::empty()).unwrap();
}

fn attribut_lu(chemin: &Path, nom: &str) -> Option<Vec<u8>> {
    let mut valeur = vec![0; 65536];
    let n = rustix::fs::lgetxattr(chemin, nom, &mut valeur).ok()?;
    valeur.truncate(n);
    Some(valeur)
}

/// Tout ce qu'une restauration doit rendre, une ligne par fichier.
fn etat(dossier: &Path, base: u32) -> Vec<String> {
    fn suivre(d: &Path, racine: &Path, base: u32, lignes: &mut Vec<String>) {
        let m = fs::symlink_metadata(d).unwrap();
        let contenu = if m.is_file() {
            Empreinte::de(&fs::read(d).unwrap()).to_string()
        } else if m.is_symlink() {
            format!("{:?}", fs::read_link(d).unwrap())
        } else {
            String::new()
        };
        lignes.push(format!(
            "{:?} {:o} {}:{} {}.{} {:x} {:?} {contenu}",
            d.strip_prefix(racine).unwrap(),
            m.mode(),
            m.uid() - base,
            m.gid() - base,
            m.mtime(),
            m.mtime_nsec(),
            m.rdev(),
            attribut_lu(d, "user.essai"),
        ));
        if m.is_dir() {
            for e in fs::read_dir(d).unwrap() {
                suivre(&e.unwrap().path(), racine, base, lignes);
            }
        }
    }
    let mut lignes = Vec::new();
    suivre(dossier, dossier, base, &mut lignes);
    lignes.sort();
    lignes
}

fn donner(d: &Path) {
    let m = fs::symlink_metadata(d).unwrap();
    lchown(d, Some(BASE + m.uid()), Some(BASE + m.gid())).unwrap();
    if m.is_dir() {
        for e in fs::read_dir(d).unwrap() {
            donner(&e.unwrap().path());
        }
    }
    if !m.is_symlink() {
        fs::set_permissions(d, m.permissions()).unwrap();
    }
}

#[test]
fn files_come_back_identical_through_restic() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("été à Noël.txt"), "accents").unwrap();
    fs::write(v.join("vide"), "").unwrap();
    fs::write(v.join("grand"), hasard(20_000_000, 1)).unwrap();
    let creux = File::create(v.join("creux")).unwrap();
    creux.write_all_at(b"au bout", 50 << 20).unwrap();
    // Noms que restic écrit avec des échappements, ou qui le tromperaient.
    for nom in [
        &b"pas\xffutf8"[..],
        b"guillemet\"",
        b"barre\\x41",
        b"ligne\nsuite\ttab\x07\x01\x7f",
        "espace\u{a0}insécable\u{200b}\u{fffd}".as_bytes(),
        b"<html>&",
        b"-rf",
    ] {
        fs::write(v.join(OsStr::from_bytes(nom)), nom).unwrap();
    }
    fs::create_dir_all(v.join("a/b/c")).unwrap();
    fs::create_dir(v.join("a/dossier vide")).unwrap();
    fs::write(v.join("a/b/c/fond"), "au fond").unwrap();
    // Trié avant « a/ » par un tri de chemins, après « a » par restic.
    fs::write(v.join("a.txt"), "ordre").unwrap();
    symlink("a/b", v.join("lien")).unwrap();
    symlink(OsStr::from_bytes(b"vers\xfe"), v.join("lien brut")).unwrap();
    attribut(&v.join("vide"), "user.essai", b"\x00\xffbrut");
    attribut(&v.join("a"), "user.essai", b"");
    chown(v.join("vide"), Some(33), Some(44)).unwrap();
    for (nom, mode) in [("vide", 0o6751), ("a/b", 0o1777), ("grand", 0o400)] {
        fs::set_permissions(v.join(nom), fs::Permissions::from_mode(mode)).unwrap();
    }
    donner(&v);
    let ancien = SystemTime::UNIX_EPOCH + Duration::new(86_400, 123_456_789);
    let f = File::open(v.join("a.txt")).unwrap();
    f.set_modified(ancien).unwrap();
    let f = File::open(v.join("a/b/c")).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH - Duration::from_secs(1000))
        .unwrap();

    let mut depot = essai.creer();
    let mut c = choix(&[], &[]);
    c.base_uid = BASE;
    let i = copier(&mut depot, &v, &c).unwrap();
    assert_eq!(i.changes_pendant, [""; 0]);
    assert_eq!(i.sautes, 0);
    assert!(i.octets > 70_000_000 && i.nouveaux < 21_000_000, "{i:?}");
    drop(depot);
    verifier(&essai);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    assert_eq!(etat(&rendu.join("data"), 0), etat(&v, BASE));
}

/// Un fichier de 3 Go, puis un octet changé. Lancé à la main :
/// `cargo test --release -p ruche-coffre --test ecrire -- --ignored --nocapture`.
#[test]
#[ignore = "3 Go, lancé à la main"]
fn three_gigabytes_come_back_identical_through_restic() {
    const TAILLE: u64 = 3_000_000_000;
    let essai = Essai::new();
    let v = volume(&essai);
    let grand = v.join("grand");
    let mut f = File::create(&grand).unwrap();
    io::copy(&mut Hasard(7).take(TAILLE), &mut f).unwrap();
    let mut depot = essai.creer();
    for nom in ["première", "seconde"] {
        let debut = Instant::now();
        let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
        println!(
            "{nom} copie : {} Mo/s, {} octets envoyés",
            TAILLE / 1000 / debut.elapsed().as_millis() as u64,
            i.nouveaux
        );
        assert_eq!(i.octets, TAILLE);
        assert_eq!(i.nouveaux < 10 << 20, nom == "seconde");
        let mut restic = Command::new("restic")
            .args(["--no-cache", "-r"])
            .arg(essai.depot())
            .args(["dump", "latest", "/data/grand"])
            .env("RESTIC_PASSWORD", MOT_DE_PASSE)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        pareils(restic.stdout.take().unwrap(), File::open(&grand).unwrap());
        assert!(restic.wait().unwrap().success());
        f.write_all_at(b"x", TAILLE / 2).unwrap();
    }
    verifier(&essai);
}

fn pareils(mut a: impl Read, mut b: impl Read) {
    let (mut ta, mut tb) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    loop {
        let n = a.read(&mut ta).unwrap();
        if n == 0 {
            assert_eq!(b.read(&mut tb).unwrap(), 0, "trop court");
            return;
        }
        b.read_exact(&mut tb[..n]).unwrap();
        assert!(ta[..n] == tb[..n], "contenu différent");
    }
}

#[test]
fn second_copy_sends_only_changes() {
    let essai = Essai::new();
    let v = volume(&essai);
    let mut f = File::create(v.join("grand")).unwrap();
    io::copy(&mut Hasard(3).take(1_000_000_000), &mut f).unwrap();
    let mut depot = essai.creer();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.nouveaux > 1_000_000_000, "{i:?}");
    f.write_all_at(b"x", 500_000_000).unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!((1..10 << 20).contains(&i.nouveaux), "{i:?}");
    // Un octet de plus au début décale tout : les coupures suivent.
    let mut suite = File::open(v.join("grand")).unwrap().take(100_000_000);
    let mut g = File::create(v.join("decale")).unwrap();
    g.write_all(b"y").unwrap();
    io::copy(&mut suite, &mut g).unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!((1..17 << 20).contains(&i.nouveaux), "{i:?}");
}

/// Octets lus par ce fil d'exécution depuis son début.
fn lus() -> u64 {
    let io = fs::read_to_string("/proc/thread-self/io").unwrap();
    let ligne = io.lines().next().unwrap();
    ligne.strip_prefix("rchar: ").unwrap().parse().unwrap()
}

#[test]
fn unchanged_files_are_not_read_again() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    let grand = v.join("d/grand");
    fs::write(&grand, hasard(30_000_000, 4)).unwrap();
    attribut(&grand, "user.essai", b"garde");
    fs::write(v.join("d/petit"), "petit").unwrap();
    let mut depot = essai.creer();
    let mut relu_pour = |service: &str, date: SystemTime| {
        let avant = lus();
        let mut o = origine();
        (o.service, o.date) = (service.into(), date);
        let mut c = Copie::commencer(&mut depot, o).unwrap();
        c.dossier(ouvrir(&v), "data", &choix(&[], &[])).unwrap();
        let i = c.finir().unwrap();
        assert_eq!(i.octets, 30_000_005);
        (lus() - avant > 30_000_000, i.nouveaux)
    };
    // Une copie datée d'avant la dernière écriture a pu en manquer une au même
    // instant : la suivante relit tout, puis plus rien.
    let ecrit = fs::metadata(&grand).unwrap().modified().unwrap();
    assert!(relu_pour("prudent", ecrit).0);
    assert!(relu_pour("prudent", origine().date).0);
    assert!(!relu_pour("prudent", origine().date).0);
    let mut relu = || relu_pour("essai/web", origine().date);
    assert!(relu().0);
    // Rien n'a bougé : rien n'est lu, et les arbres sont les mêmes.
    assert_eq!(relu(), (false, 0));
    // Même taille et même date, mais écrit entre-temps : `ctime` le dit.
    let date = fs::metadata(&grand).unwrap().modified().unwrap();
    let f = File::options().write(true).open(&grand).unwrap();
    f.write_all_at(b"x", 15_000_000).unwrap();
    f.set_modified(date).unwrap();
    assert!(relu().0);
    assert!(!relu().0);
    // Un autre fichier au même nom.
    fs::copy(&grand, v.join("d/autre")).unwrap();
    fs::rename(v.join("d/autre"), &grand).unwrap();
    let f = File::options().write(true).open(&grand).unwrap();
    f.set_modified(date).unwrap();
    assert!(relu().0);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    assert_eq!(etat(&rendu.join("data"), 0), etat(&v, 0));
}

#[test]
fn our_chunks_are_the_same_as_restic() {
    let essai = Essai::new();
    essai.restic_ok(&["init", "--repository-version", "2"]);
    let v = volume(&essai);
    let mut mixte = hasard(12_000_000, 5);
    // Des zéros coupent au plus tôt, une même lettre au plus tard.
    mixte.extend(vec![0; 3_000_000]);
    mixte.extend(vec![b'a'; 20_000_000]);
    mixte.extend(hasard(1_000_000, 6));
    fs::write(v.join("mixte"), &mixte).unwrap();
    for taille in [1, 524_287, 524_288, 524_289, 8 << 20, (8 << 20) + 1] {
        let f = File::create(v.join(format!("zeros {taille}"))).unwrap();
        f.set_len(taille).unwrap();
        fs::write(v.join(format!("a {taille}")), vec![b'a'; taille as usize]).unwrap();
    }
    let texte = b"une ligne de journal, toujours la meme\n".repeat(200_000);
    fs::write(v.join("texte"), texte).unwrap();
    essai.restic_ok(&["backup", v.to_str().unwrap()]);
    let donnees = || {
        let blobs = String::from_utf8(essai.restic_ok(&["list", "blobs"])).unwrap();
        blobs.lines().filter(|l| l.starts_with("data")).count()
    };
    let avant = donnees();
    let mut depot = essai.ouvrir().unwrap();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    drop(depot);
    assert_eq!(donnees(), avant, "aucune donnée neuve");
    verifier(&essai);
    assert!(essai.restic_ok(&["dump", "latest", "/data/mixte"]) == mixte);
}

#[test]
fn excluded_folder_is_absent() {
    let essai = Essai::new();
    let v = volume(&essai);
    for f in ["config/a", "storage/b", "storage/tmp/secret", "tmp/garde"] {
        fs::create_dir_all(v.join(f).parent().unwrap()).unwrap();
        fs::write(v.join(f), f).unwrap();
    }
    let mut depot = essai.creer();
    let c = choix(&[], &["data/storage/tmp", "data/absent", "autre/config"]);
    copier(&mut depot, &v, &c).unwrap();
    assert_eq!(
        liste(&essai),
        [
            "/data",
            "/data/config",
            "/data/config/a",
            "/data/storage",
            "/data/storage/b",
            "/data/tmp",
            "/data/tmp/garde"
        ]
    );
    let id = Empreinte::de(b"storage/tmp/secret");
    assert!(matches!(depot.prendre(&id), Err(CoffreError::Inconnu(_))));
}

#[test]
fn asked_folders_keep_their_order() {
    let essai = Essai::new();
    let v = volume(&essai);
    for f in ["z/config/a", "storage/b", "storage/dans/c", "ailleurs/d"] {
        fs::create_dir_all(v.join(f).parent().unwrap()).unwrap();
        fs::write(v.join(f), f).unwrap();
    }
    fs::write(v.join("fichier"), "x").unwrap();
    symlink("z", v.join("lien")).unwrap();
    let mut depot = essai.creer();
    let demandes = ["data/z/config", "data/storage/dans", "data/storage"];
    let i = copier(&mut depot, &v, &choix(&demandes, &[])).unwrap();
    assert_eq!(
        liste(&essai),
        [
            "/data",
            "/data/storage",
            "/data/storage/b",
            "/data/storage/dans",
            "/data/storage/dans/c",
            "/data/z",
            "/data/z/config",
            "/data/z/config/a"
        ]
    );
    let json: serde_json::Value =
        serde_json::from_slice(&essai.restic_ok(&["cat", "snapshot", &i.id.to_string()])).unwrap();
    let chemins = ["/data/z/config", "/data/storage/dans", "/data/storage"];
    assert_eq!(json["paths"], serde_json::json!(chemins));
    assert_eq!(json["hostname"], "dsm01");
    assert_eq!(i.chemins, chemins);
    // Un dossier demandé deux fois, seul et dans un autre, ne compte qu'une.
    assert_eq!(i.octets, 10 + 9 + 14);
    // Les mêmes dossiers, demandés dans un autre ordre : rien à relire.
    let inverse = ["data/storage", "data/z/config", "data/storage/dans"];
    assert_eq!(
        copier(&mut depot, &v, &choix(&inverse, &[]))
            .unwrap()
            .nouveaux,
        0
    );
    // Absent, fichier, lien : jamais une copie vide.
    for d in [
        "data/absent",
        "data/z/absent/x",
        "data/fichier",
        "data/lien",
        "data/lien/config",
        "data/storage/absent",
    ] {
        let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
        let r = copie.dossier(ouvrir(&v), "data", &choix(&["data/storage", d], &[]));
        assert!(
            matches!(&r, Err(CoffreError::DossierAbsent(n)) if n == d),
            "{d} : {r:?}"
        );
        // Et rien ne la rattrape ensuite.
        assert!(matches!(copie.finir(), Err(CoffreError::Interrompu)));
    }
    for (d, x) in [
        ("data/../etc", ""),
        ("data//z", ""),
        ("/etc", ""),
        ("", ""),
        ("data/z", "data/."),
        ("data/z/config", "data/z"),
    ] {
        let x: &[&str] = if x.is_empty() { &[] } else { &[x] };
        let r = copier(&mut depot, &v, &choix(&[d], x));
        assert!(matches!(r, Err(CoffreError::Chemin { .. })), "{d} : {r:?}");
    }
    assert_eq!(depot.instantanes().unwrap().instantanes.len(), 2);
}

#[test]
fn empty_copy_is_an_error() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    let mut depot = essai.creer();
    // Dossiers vides, puis des dossiers qui sont tous dans un autre volume.
    for c in [choix(&[], &[]), choix(&["autre/d"], &[])] {
        let r = copier(&mut depot, &v, &c);
        assert!(matches!(r, Err(CoffreError::Vide)), "{r:?}");
    }
    let copie = Copie::commencer(&mut depot, origine()).unwrap();
    assert!(matches!(copie.finir(), Err(CoffreError::Vide)));
    assert!(depot.instantanes().unwrap().instantanes.is_empty());
    // Rien n'est resté verrouillé.
    assert!(essai.fichiers("locks").is_empty());
}

#[test]
fn symlink_out_of_the_volume_is_stored_not_followed() {
    let essai = Essai::new();
    let v = volume(&essai);
    let dehors = essai.0.join("dehors");
    fs::create_dir(&dehors).unwrap();
    fs::write(dehors.join("secret"), "secret du serveur").unwrap();
    symlink(dehors.join("secret"), v.join("lien")).unwrap();
    symlink(&dehors, v.join("dossier")).unwrap();
    fs::write(v.join("x"), "x").unwrap();
    let mut depot = essai.creer();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!(
        liste(&essai),
        ["/data", "/data/dossier", "/data/lien", "/data/x"]
    );
    let id = Empreinte::de(b"secret du serveur");
    assert!(matches!(depot.prendre(&id), Err(CoffreError::Inconnu(_))));
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    let lien = fs::read_link(rendu.join("data/lien")).unwrap();
    assert_eq!(lien, dehors.join("secret"));
}

/// Échange sans fin un dossier et un fichier avec des liens vers l'extérieur.
#[test]
fn folder_swapped_for_a_link_while_reading() {
    let essai = Essai::new();
    let v = volume(&essai);
    let dehors = essai.0.join("dehors");
    for d in [&dehors, &v.join("d")] {
        fs::create_dir(d).unwrap();
    }
    fs::write(dehors.join("f"), "secret du serveur").unwrap();
    fs::write(v.join("d/f"), "sage").unwrap();
    fs::write(v.join("g"), "sage aussi").unwrap();
    fs::write(v.join("reste"), "reste").unwrap();
    symlink(&dehors, v.join("d.lien")).unwrap();
    symlink(dehors.join("f"), v.join("g.lien")).unwrap();
    let mut depot = essai.creer();
    let fini = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let ici = File::open(&v).unwrap();
            while !fini.load(Ordering::Relaxed) {
                for (a, b) in [("d", "d.lien"), ("g", "g.lien")] {
                    let echange = rustix::fs::RenameFlags::EXCHANGE;
                    rustix::fs::renameat_with(&ici, a, &ici, b, echange).unwrap();
                }
            }
        });
        let debut = Instant::now();
        while debut.elapsed() < Duration::from_secs(3) {
            // Service neuf à chaque tour : tout est rouvert.
            let mut o = origine();
            o.service = format!("{:?}", debut.elapsed());
            let r = Copie::commencer(&mut depot, o).and_then(|mut c| {
                c.dossier(ouvrir(&v), "data", &choix(&[], &[]))?;
                c.finir()
            });
            if let Err(e) = r {
                fini.store(true, Ordering::Relaxed);
                panic!("{e}");
            }
        }
        fini.store(true, Ordering::Relaxed);
    });
    let id = Empreinte::de(b"secret du serveur");
    assert!(matches!(depot.prendre(&id), Err(CoffreError::Inconnu(_))));
    assert!(depot.prendre(&Empreinte::de(b"sage")).is_ok());
    assert!(depot.prendre(&Empreinte::de(b"sage aussi")).is_ok());
}

/// Support qui agit à chaque écriture, avant de la faire. Une erreur la
/// remplace.
struct Espion<F>(Arc<Dossier>, F);

impl<F: Fn(&str) -> io::Result<()> + Send + Sync> Support for Espion<F> {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        (self.1)(nom)?;
        self.0.ecrire(nom, octets)
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        (self.1)(nom)?;
        self.0.ecrire_neuf(nom, octets)
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.0.lire(nom, debut, taille)
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        self.0.lire_tout(nom, max)
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.0.lister(dossier)
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.0.effacer(nom)
    }
}

#[test]
fn file_growing_while_read_is_reported() {
    let essai = Essai::new();
    let v = volume(&essai);
    let journal = v.join("journal");
    fs::write(&journal, hasard(40_000_000, 8)).unwrap();
    fs::write(v.join("calme"), "calme").unwrap();
    drop(essai.creer());
    // Le premier paquet part quand `journal` est à moitié lu.
    let j = journal.clone();
    let espion = Espion(essai.support(), move |nom: &str| {
        if nom.starts_with("data/") {
            let mut f = File::options().append(true).open(&j)?;
            f.write_all(b"une ligne de plus")?;
        }
        Ok(())
    });
    let mut depot = Depot::ouvrir(Arc::new(espion), MOT_DE_PASSE).unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!(i.changes_pendant, ["data/journal"]);
    assert_eq!(i.changes, 1);
    assert_eq!(i.octets, 40_000_005);
    let relus = depot.instantanes().unwrap().instantanes;
    assert_eq!(relus, [i]);
    verifier(&essai);
    // La copie suivante relit le fichier et voit tout.
    let mut depot = essai.ouvrir().unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!((i.changes, i.changes_pendant.len()), (0, 0));
    assert!(i.octets > 40_000_005);
    let attendu = fs::read(&journal).unwrap();
    assert!(essai.restic_ok(&["dump", "latest", "/data/journal"]) == attendu);
}

#[test]
fn full_disk_keeps_the_previous_copy() {
    struct Monte(PathBuf);
    impl Drop for Monte {
        fn drop(&mut self) {
            let _ = Command::new("umount").arg(&self.0).status();
        }
    }
    let essai = Essai::new();
    let v = volume(&essai);
    let s = Command::new("mount")
        .args(["-t", "tmpfs", "-o", "size=24m", "essai"])
        .arg(essai.depot())
        .status();
    assert!(s.unwrap().success(), "mount demande root");
    let _monte = Monte(essai.depot());
    fs::write(v.join("a"), hasard(5_000_000, 9)).unwrap();
    let mut depot = essai.creer();
    let premier = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    fs::write(v.join("b"), hasard(40_000_000, 10)).unwrap();
    match copier(&mut depot, &v, &choix(&[], &[])) {
        Err(CoffreError::Support { cause, .. }) => {
            assert_eq!(cause.kind(), io::ErrorKind::StorageFull);
        }
        autre => panic!("{autre:?}"),
    }
    drop(depot);
    assert!(essai.fichiers("tmp").is_empty());
    let depot = essai.ouvrir().unwrap();
    assert_eq!(depot.instantanes().unwrap().instantanes, [premier]);
    verifier(&essai);
    let attendu = fs::read(v.join("a")).unwrap();
    assert!(essai.restic_ok(&["dump", "latest", "/data/a"]) == attendu);
}

#[test]
fn cut_at_every_write_leaves_a_valid_repository() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    fs::write(v.join("d/a"), hasard(3_000_000, 11)).unwrap();
    let mut depot = essai.creer();
    let premier = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    drop(depot);
    let mut n = 0;
    loop {
        // Du neuf à chaque tour : deux paquets de données et un d'arbres. 30 Mo, car
        // la découpe change à chaque dépôt et un paquet va de 16 à 24 Mio.
        fs::write(v.join("d/b"), hasard(30_000_000, 100 + n as u64)).unwrap();
        let faites = AtomicUsize::new(0);
        let espion = Espion(essai.support(), move |_: &str| {
            if faites.fetch_add(1, Ordering::Relaxed) >= n {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            Ok(())
        });
        let mut depot = Depot::ouvrir(Arc::new(espion), MOT_DE_PASSE).unwrap();
        let r = copier(&mut depot, &v, &choix(&[], &[]));
        drop(depot);
        let relus = essai.ouvrir().unwrap().instantanes().unwrap().instantanes;
        verifier(&essai);
        if let Ok(second) = r {
            assert_eq!(relus, [premier, second]);
            break;
        }
        assert_eq!(
            relus,
            std::slice::from_ref(&premier),
            "coupure à l'écriture {n}"
        );
        n += 1;
    }
    // Verrou, trois paquets, index, instantané.
    assert_eq!(n, 6);
}

#[test]
fn abandoned_copy_is_never_listed() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), hasard(3_000_000, 12)).unwrap();
    let mut depot = essai.creer();
    let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
    copie.dossier(ouvrir(&v), "data", &choix(&[], &[])).unwrap();
    copie.abandonner();
    assert!(depot.instantanes().unwrap().instantanes.is_empty());
    assert!(essai.fichiers("snapshots").is_empty());
    assert!(essai.fichiers("locks").is_empty());
    verifier(&essai);
    // Ce qui était envoyé sert à la suivante.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.nouveaux < 10_000, "{i:?}");
}

#[test]
fn streams_and_several_volumes_share_a_copy() {
    /// Un export qui tombe en route.
    struct Casse(io::Take<Hasard>);
    impl Read for Casse {
        fn read(&mut self, t: &mut [u8]) -> io::Result<usize> {
            match self.0.read(t)? {
                0 => Err(io::Error::other("export tombé")),
                n => Ok(n),
            }
        }
    }
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "a").unwrap();
    let export = hasard(5_000_000, 13);
    let mut depot = essai.creer();
    let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
    // Un tube rend de petits bouts : les coupures n'en dépendent pas.
    let e = copie.flux("postgres.sql", Goutte(&export)).unwrap();
    assert_eq!(e, Empreinte::de(&export));
    copie.dossier(ouvrir(&v), "zeta", &choix(&[], &[])).unwrap();
    copie.dossier(ouvrir(&v), "data", &choix(&[], &[])).unwrap();
    let i = copie.finir().unwrap();
    assert_eq!(i.chemins, ["/postgres.sql", "/zeta", "/data"]);
    assert_eq!(i.octets, 5_000_002);
    verifier(&essai);
    assert!(essai.restic_ok(&["dump", "latest", "/postgres.sql"]) == export);
    assert_eq!(
        liste(&essai),
        ["/data", "/data/a", "/postgres.sql", "/zeta", "/zeta/a"]
    );

    let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
    let r = copie.flux("export", Casse(Hasard(14).take(2_000_000)));
    assert!(matches!(&r, Err(CoffreError::Lecture { fichier, .. }) if fichier == "export"));
    let r = copie.flux("autre", &b"ok"[..]);
    assert!(matches!(r, Err(CoffreError::Interrompu)));
    assert!(matches!(copie.finir(), Err(CoffreError::Interrompu)));
    // Deux fois le même nom, ou un nom qui n'en est pas un.
    for (un, deux) in [("x", "x"), ("x", ".."), ("x", "a/b"), ("x", "")] {
        let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
        copie.flux(un, &b"ok"[..]).unwrap();
        let r = copie.flux(deux, &b"ok"[..]);
        assert!(matches!(r, Err(CoffreError::Chemin { .. })), "{deux}");
    }
    assert_eq!(depot.instantanes().unwrap().instantanes, [i]);
}

struct Goutte<'a>(&'a [u8]);

impl Read for Goutte<'_> {
    fn read(&mut self, t: &mut [u8]) -> io::Result<usize> {
        let n = t.len().min(4097);
        self.0.read(&mut t[..n])
    }
}

#[test]
fn pipes_are_skipped_and_devices_kept() {
    let essai = Essai::new();
    let v = volume(&essai);
    let _prise = std::os::unix::net::UnixListener::bind(v.join("prise")).unwrap();
    for args in [
        &["tube", "p"][..],
        &["nul", "c", "1", "3"],
        &["bloc", "b", "7", "9"],
    ] {
        let s = Command::new("mknod").current_dir(&v).args(args).status();
        assert!(s.unwrap().success(), "mknod demande root");
    }
    fs::write(v.join("x"), "x").unwrap();
    let mut depot = essai.creer();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!(i.sautes, 2);
    assert_eq!(depot.instantanes().unwrap().instantanes, [i]);
    assert_eq!(
        liste(&essai),
        ["/data", "/data/bloc", "/data/nul", "/data/x"]
    );
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    for nom in ["prise", "tube"] {
        fs::remove_file(v.join(nom)).unwrap();
    }
    let ici = |d: &Path| {
        let mut e = etat(d, 0);
        // Le dossier lui-même vient de changer de date.
        e.remove(0);
        e
    };
    assert_eq!(ici(&rendu.join("data")), ici(&v));
}

#[test]
fn owners_inside_attributes_are_relative_too() {
    let essai = Essai::new();
    let v = volume(&essai);
    let f = v.join("f");
    fs::write(&f, "x").unwrap();
    // Appartient à l'hôte : l'instance le voit comme à personne.
    fs::write(v.join("hote"), "x").unwrap();
    let acl = |uid: u32, gid: u32| {
        let entree = |sorte: u16, droit: u16, id: u32| {
            let mut e = sorte.to_le_bytes().to_vec();
            e.extend(droit.to_le_bytes());
            e.extend(id.to_le_bytes());
            e
        };
        let mut a = 2u32.to_le_bytes().to_vec();
        for (s, d, id) in [
            (1, 6, u32::MAX),
            (2, 4, uid),
            (4, 4, u32::MAX),
            (8, 4, gid),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            a.extend(entree(s, d, id));
        }
        a
    };
    attribut(&f, "system.posix_acl_access", &acl(BASE + 33, BASE + 44));
    // `ping` d'une instance : cap_net_raw, pour son root à elle.
    let capacite = |root: u32| {
        let mut c = 0x0300_0001u32.to_le_bytes().to_vec();
        for n in [1u32 << 13, 0, 0, 0, root] {
            c.extend(n.to_le_bytes());
        }
        c
    };
    attribut(&f, "security.capability", &capacite(BASE));
    attribut(&f, "trusted.overlay.opaque", b"y");
    attribut(&f, "trusted.garde", b"oui");
    lchown(&f, Some(BASE), Some(BASE)).unwrap();
    attribut(&f, "security.capability", &capacite(BASE));
    let mut c = choix(&[], &[]);
    c.base_uid = BASE;
    let mut depot = essai.creer();
    copier(&mut depot, &v, &c).unwrap();
    let ls = String::from_utf8(essai.restic_ok(&["ls", "--json", "latest"])).unwrap();
    let json: Vec<serde_json::Value> = ls
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let trouve = |p: &str| json.iter().find(|n| n["path"] == p).unwrap();
    assert_eq!(trouve("/data/f")["uid"], 0);
    assert_eq!(trouve("/data/hote")["uid"], 65_534);
    assert_eq!(trouve("/data/hote")["gid"], 65_534);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    let r = rendu.join("data/f");
    assert_eq!(
        attribut_lu(&r, "system.posix_acl_access").unwrap(),
        acl(33, 44)
    );
    assert_eq!(attribut_lu(&r, "trusted.garde").unwrap(), b"oui");
    assert_eq!(attribut_lu(&r, "trusted.overlay.opaque"), None);
    // Root 0 : le noyau la rend sous sa forme simple, sans propriétaire.
    let simple = attribut_lu(&r, "security.capability").unwrap();
    assert_eq!(simple[..8], [1, 0, 0, 2, 0, 0x20, 0, 0]);
}

/// La limite tient dans 1 Mio de pile, la moitié de celle d'un fil ordinaire.
#[test]
fn very_deep_folders_give_an_error_not_a_crash() {
    let fil = std::thread::Builder::new().stack_size(1 << 20);
    let fil = fil.spawn(|| {
        let essai = Essai::new();
        let v = volume(&essai);
        let profond = |n: usize| v.join("d/".repeat(n));
        fs::create_dir_all(profond(255)).unwrap();
        fs::write(profond(255).join("fond"), "au fond").unwrap();
        let mut depot = essai.creer();
        copier(&mut depot, &v, &choix(&[], &[])).unwrap();
        let chemin = format!("/data/{}fond", "d/".repeat(255));
        assert_eq!(essai.restic_ok(&["dump", "latest", &chemin]), b"au fond");
        fs::create_dir(profond(256)).unwrap();
        // Un de trop : lui seul manque.
        let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
        assert!(!i.complet && i.octets == 7, "{i:?}");
        assert!(i.non_copies[0].raison.contains("l'un dans l'autre"));
        assert_eq!(i.non_copies[0].chemin.len(), "data".len() + 2 * 256);
    });
    fil.unwrap().join().unwrap();
}

/// L'ancien arbre d'un gros dossier n'est pas gardé pendant la descente : il
/// doit quand même servir au retour.
#[test]
fn big_folder_is_compared_after_its_subfolders() {
    let essai = Essai::new();
    let v = volume(&essai);
    for n in 0..5000 {
        fs::write(v.join(format!("fichier {n}")), format!("contenu {n}")).unwrap();
    }
    fs::write(v.join("gros"), hasard(10_000_000, 15)).unwrap();
    for d in ["a", "fichier 2", "z"] {
        let d = v.join(d);
        let _ = fs::remove_file(&d);
        fs::create_dir(&d).unwrap();
        fs::write(d.join("dedans"), "dedans").unwrap();
    }
    let mut depot = essai.creer();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    fs::write(v.join("z/dedans"), "autre").unwrap();
    let avant = lus();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    // Un fichier et trois arbres : `z`, `data` et la racine.
    assert!(i.nouveaux > 0 && lus() - avant < 5_000_000);
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert_eq!(i.nouveaux, 0);
    verifier(&essai);
    assert_eq!(liste(&essai).len(), 1 + 4999 + 1 + 6);
}

#[test]
fn snapshots_of_others_are_listed_but_never_compared() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "a").unwrap();
    let mut depot = essai.creer();
    let premier = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    essai.restic_ok(&["backup", "--tag", "perso", v.to_str().unwrap()]);
    let mut o = origine();
    o.service = "autre".into();
    let mut c = Copie::commencer(&mut depot, o).unwrap();
    c.dossier(ouvrir(&v), "data", &choix(&[], &[])).unwrap();
    let autre = c.finir().unwrap();
    let relus = depot.instantanes().unwrap().instantanes;
    assert_eq!(relus.len(), 3);
    assert!(relus.contains(&premier) && relus.contains(&autre));
    // Celui de restic, sans service ni taille.
    let sien = relus.iter().find(|i| i.service.is_empty()).unwrap();
    assert_eq!(
        (sien.octets, &sien.chemins[0][..]),
        (0, v.to_str().unwrap())
    );
    let id = depot.deposer(Sorte::Donnees, b"a").unwrap();
    assert_eq!(id, Empreinte::de(b"a"));
}
