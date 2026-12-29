//! Rendre des fichiers, relire un flux, vérifier une copie. Le dépôt a pu être
//! fabriqué. Ces tests demandent root : propriétaires, périphériques, montages.

mod commun;
mod volume;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, chown, lchown, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::{CoffreError, Copie, Depot, Dossier, Empreinte, Rendu, Sorte, Support};
use volume::*;

/// Une autre plage que celle de la copie.
const NEUVE: u32 = 900_000;

/// Suivi qui ne demande jamais l'arrêt.
fn suivre(_: u64, _: u64) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

/// Rend `chemin` dans un dossier neuf `nom`, avec les propriétaires décalés de
/// `base`.
fn rendre_dans(
    essai: &Essai,
    depot: &Depot,
    (id, chemin): (&str, &str),
    nom: &str,
    base: u32,
) -> (PathBuf, Result<Rendu, CoffreError>) {
    let vers = essai.0.join(nom);
    fs::create_dir_all(&vers).unwrap();
    let r = depot.rendre(id, chemin, ouvrir(&vers), &|id| base + id, &mut suivre);
    (vers, r)
}

/// Rend `chemin` en entier : rien ne doit manquer.
fn rendre(essai: &Essai, depot: &Depot, quoi: (&str, &str), nom: &str) -> PathBuf {
    let (vers, r) = rendre_dans(essai, depot, quoi, nom, 0);
    let r = r.unwrap();
    assert!(r.manquants.is_empty() && r.manquants_total == 0, "{r:?}");
    assert!(!r.sans_verrou);
    vers
}

fn manquants(r: &Rendu) -> Vec<&str> {
    assert_eq!(r.manquants.len() as u64, r.manquants_total);
    r.manquants.iter().map(|m| m.chemin.as_str()).collect()
}

fn acl(qui: u32, groupe: u32) -> Vec<u8> {
    let mut a = 2u32.to_le_bytes().to_vec();
    for (sorte, droit, id) in [
        (1u16, 6u16, u32::MAX),
        (2, 4, qui),
        (4, 4, u32::MAX),
        (8, 4, groupe),
        (16, 4, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        a.extend(sorte.to_le_bytes());
        a.extend(droit.to_le_bytes());
        a.extend(id.to_le_bytes());
    }
    a
}

/// `cap_net_raw`, pour le root `root`, ou sous la forme simple.
fn capacite(root: Option<u32>) -> Vec<u8> {
    let version = if root.is_some() { 3u32 } else { 2 };
    let mut c = (version << 24 | 1).to_le_bytes().to_vec();
    for n in [1u32 << 13, 0, 0, 0].into_iter().chain(root) {
        c.extend(n.to_le_bytes());
    }
    c
}

/// Un trou, et un second nom du même fichier, ne prennent pas de place ; la copie
/// suivante, qui ne relit rien, le sait aussi.
#[test]
fn real_size_ignores_holes_and_second_names() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("grand"), hasard(1 << 20, 1)).unwrap();
    fs::hard_link(v.join("grand"), v.join("meme")).unwrap();
    let creux = File::create(v.join("creux")).unwrap();
    creux.write_all_at(b"fin", 50 << 20).unwrap();
    let mut depot = essai.creer();
    // Écrit à l'instant, un fichier se relit toujours.
    std::thread::sleep(Duration::from_secs(2));
    for _ in 0..2 {
        let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
        assert!(i.octets > 52 << 20, "{i:?}");
        let occupe = i.occupe.unwrap();
        assert!((1 << 20..2 << 20).contains(&occupe), "{occupe}");
        let lues = depot.instantanes().unwrap().instantanes;
        assert_eq!(lues.last().unwrap().occupe, Some(occupe));
    }
}

#[test]
fn round_trip_keeps_everything() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("été à Noël.txt"), "accents").unwrap();
    fs::write(v.join("vide"), "").unwrap();
    fs::write(v.join("grand"), hasard(20_000_000, 1)).unwrap();
    // Du vide au milieu et à la fin.
    let creux = File::create(v.join("creux")).unwrap();
    creux.write_all_at(b"au milieu", 50 << 20).unwrap();
    creux.set_len(200 << 20).unwrap();
    for nom in [
        &b"pas\xffutf8"[..],
        b"guillemet\"",
        b"ligne\nsuite\x01",
        b"-rf",
    ] {
        fs::write(v.join(OsStr::from_bytes(nom)), nom).unwrap();
    }
    fs::create_dir_all(v.join("a/b/c")).unwrap();
    fs::create_dir(v.join("a/dossier vide")).unwrap();
    fs::write(v.join("a/b/c/fond"), "au fond").unwrap();
    fs::write(v.join("programme"), "x").unwrap();
    fs::hard_link(v.join("vide"), v.join("a/meme vide")).unwrap();
    fs::hard_link(v.join("grand"), v.join("a/b/meme grand")).unwrap();
    symlink("/etc/shadow", v.join("lien")).unwrap();
    symlink(OsStr::from_bytes(b"vers\xfe"), v.join("lien brut")).unwrap();
    let s = Command::new("mknod")
        .arg(v.join("nul"))
        .args(["c", "1", "3"])
        .status();
    assert!(s.unwrap().success());
    attribut(&v.join("vide"), "user.essai", b"\x00\xffbrut");
    attribut(&v.join("a"), "user.essai", b"");
    chown(v.join("programme"), Some(33), Some(44)).unwrap();
    lchown(v.join("lien"), Some(5), Some(6)).unwrap();
    for (nom, mode) in [
        ("programme", 0o6751),
        ("a/b", 0o3777),
        ("grand", 0o400),
        ("nul", 0o666),
    ] {
        fs::set_permissions(v.join(nom), fs::Permissions::from_mode(mode)).unwrap();
    }
    attribut(&v.join("a/b"), "system.posix_acl_default", &acl(1005, 1006));
    attribut(&v.join("vide"), "system.posix_acl_access", &acl(1005, 1006));
    let programme = v.join("programme");
    attribut(&programme, "security.capability", &capacite(None));
    let ancien = SystemTime::UNIX_EPOCH - Duration::new(86_400, 123_456_789);
    for nom in ["grand", "a/b/c", "a", "."] {
        File::open(v.join(nom))
            .unwrap()
            .set_modified(ancien)
            .unwrap();
    }

    let mut depot = essai.creer();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let id = i.id.to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir(&vers).unwrap();
    let mut etapes = Vec::new();
    let r = depot
        .rendre(&id, "data", ouvrir(&vers), &|id| id, &mut |fait, total| {
            etapes.push((fait, total));
            suivre(fait, total)
        })
        .unwrap();
    assert_eq!((r.octets, r.fichiers), (i.octets, 12), "{r:?}");
    assert!(r.manquants.is_empty(), "{r:?}");
    assert!(etapes.is_sorted() && etapes.iter().all(|e| e.1 == i.octets));
    assert_eq!(etapes.last().unwrap().0, i.octets);
    assert!(etapes.len() > 20);

    assert_eq!(etat(&vers, 0), etat(&v, 0));
    let inode = |n: &str| fs::metadata(vers.join(n)).unwrap().ino();
    assert_eq!(inode("vide"), inode("a/meme vide"));
    assert_eq!(inode("grand"), inode("a/b/meme grand"));
    let lus = |n: &str, a: &str| {
        let lu = attribut_lu(&vers.join(n), a);
        assert_eq!(lu, attribut_lu(&v.join(n), a), "{n}");
        lu.unwrap()
    };
    assert_eq!(lus("vide", "system.posix_acl_access"), acl(1005, 1006));
    assert_eq!(lus("a/b", "system.posix_acl_default"), acl(1005, 1006));
    // Les listes par défaut n'ont pas atteint ce qui a été créé dessous.
    assert_eq!(
        attribut_lu(&vers.join("a/b/c"), "system.posix_acl_access"),
        None
    );
    assert_eq!(lus("programme", "security.capability"), capacite(None));
    let place = fs::metadata(vers.join("creux")).unwrap().blocks() * 512;
    assert!(place < 1 << 20, "{place} octets pour un fichier creux");

    // Toute la copie, un sous-dossier, un seul fichier.
    let tout = rendre(&essai, &depot, (&id, "/"), "tout");
    assert_eq!(etat(&tout.join("data"), 0), etat(&v, 0));
    let sous = rendre(&essai, &depot, (&id, "/data/a/b"), "sous");
    assert_eq!(etat(&sous, 0), etat(&v.join("a/b"), 0));
    let seul = rendre(&essai, &depot, (&id, "data/a/b/c/fond"), "seul");
    assert_eq!(fs::read(seul.join("fond")).unwrap(), b"au fond");
    assert_eq!(fs::read_dir(&seul).unwrap().count(), 1);
}

#[test]
fn owners_follow_the_new_range() {
    let essai = Essai::new();
    let v = volume(&essai);
    for nom in ["f", "ping", "simple"] {
        fs::write(v.join(nom), nom).unwrap();
    }
    fs::create_dir(v.join("d")).unwrap();
    symlink("f", v.join("lien")).unwrap();
    donner(&v);
    lchown(v.join("f"), Some(BASE + 33), Some(BASE + 44)).unwrap();
    lchown(v.join("lien"), Some(BASE + 7), Some(BASE + 8)).unwrap();
    attribut(
        &v.join("f"),
        "system.posix_acl_access",
        &acl(BASE + 5, BASE + 6),
    );
    attribut(
        &v.join("d"),
        "system.posix_acl_default",
        &acl(BASE + 5, BASE + 6),
    );
    attribut(
        &v.join("ping"),
        "security.capability",
        &capacite(Some(BASE)),
    );
    attribut(&v.join("simple"), "security.capability", &capacite(None));
    let mut c = choix(&[], &[]);
    c.base_uid = BASE;
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &c).unwrap().id.to_string();
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", NEUVE);
    assert!(r.unwrap().manquants.is_empty());
    assert_eq!(etat(&vers, NEUVE), etat(&v, BASE));
    let lu = |nom: &str, a: &str| attribut_lu(&vers.join(nom), a).unwrap();
    let neuves = acl(NEUVE + 5, NEUVE + 6);
    assert_eq!(lu("f", "system.posix_acl_access"), neuves);
    assert_eq!(lu("d", "system.posix_acl_default"), neuves);
    let capacites = capacite(Some(NEUVE));
    assert_eq!(lu("ping", "security.capability"), capacites);
    // Sans root nommé, elle vaudrait pour celui de l'hôte.
    assert_eq!(lu("simple", "security.capability"), capacites);
}

/// Nœud d'un arbre fabriqué, `nom` écrit tel quel entre guillemets.
fn noeud(nom: &str, genre: &str, suite: &str) -> String {
    let date = "2026-12-27T00:00:00Z";
    format!(
        r#"{{"name":"{nom}","type":"{genre}","mode":420,"mtime":"{date}","atime":"{date}","ctime":"{date}","uid":0,"gid":0,"content":null{suite}}}"#
    )
}

fn fichier(depot: &mut Depot, nom: &str, contenu: &[u8]) -> String {
    let id = depot.deposer(Sorte::Donnees, contenu).unwrap();
    let suite = format!(r#","size":{},"content":["{id}"]"#, contenu.len());
    noeud(nom, "file", &suite).replace(r#","content":null"#, "")
}

fn arbre(depot: &mut Depot, noeuds: &[String]) -> Empreinte {
    let json = format!("{{\"nodes\":[{}]}}\n", noeuds.join(","));
    depot.deposer(Sorte::Arbre, json.as_bytes()).unwrap()
}

fn dossier(depot: &mut Depot, nom: &str, noeuds: &[String]) -> String {
    let id = arbre(depot, noeuds);
    noeud(nom, "dir", &format!(r#","subtree":"{id}""#))
}

/// Pose une copie d'un volume `data` fait de ces nœuds.
fn fabriquer(depot: &mut Depot, noeuds: &[String]) -> String {
    let data = dossier(depot, "data", noeuds);
    let racine = arbre(depot, &[data]);
    let json = format!(
        r#"{{"time":"2026-12-27T00:00:00Z","tree":"{racine}","paths":["/data"],"hostname":"essai"}}"#
    );
    let id = depot.poser_instantane(json.as_bytes()).unwrap();
    depot.cloturer().unwrap();
    id.to_string()
}

#[test]
fn hostile_names_stay_inside() {
    let essai = Essai::new();
    let dehors = essai.0.join("dehors");
    fs::create_dir(&dehors).unwrap();
    fs::write(essai.0.join("cible"), "intact").unwrap();
    let mut depot = essai.creer();
    let d = &mut depot;
    let mut noeuds = Vec::new();
    // La dernière se lit `../x` une fois les échappements de Go retirés.
    let absolu = essai.0.join("absolu").display().to_string();
    let interdits = [
        "",
        ".",
        "..",
        "../x",
        &absolu,
        "a/b",
        "nul\\\\x00",
        r"\\x2e\\x2e/x",
    ];
    for nom in interdits {
        noeuds.push(fichier(d, nom, b"mauvais"));
        let dedans = fichier(d, "x", b"mauvais");
        noeuds.push(dossier(d, nom, &[dedans]));
    }
    // Un lien, puis un dossier et des fichiers « dessous ».
    let vers = |cible: &Path| format!(r#","linktarget":"{}""#, cible.display());
    noeuds.push(noeud("sortie", "symlink", &vers(&dehors)));
    let dedans = fichier(d, "x", b"mauvais");
    noeuds.push(dossier(d, "sortie", &[dedans]));
    noeuds.push(noeud("cible", "symlink", &vers(&essai.0.join("cible"))));
    noeuds.push(fichier(d, "cible", b"mauvais"));
    // Une prise, des attributs que le noyau garde pour lui, un identifiant qui
    // tomberait dans la plage d'une autre instance.
    noeuds.push(noeud("prise", "socket", ""));
    let attributs =
        r#","extended_attributes":[{"name":"trusted.overlay.redirect","value":"eA=="}]"#;
    noeuds
        .push(fichier(d, "overlay", b"o").replace(r#","size""#, &format!(r#"{attributs},"size""#)));
    noeuds.push(fichier(d, "autre", b"a").replace(r#""uid":0"#, r#""uid":70000"#));
    // Même inode, autre contenu : ce ne sont pas deux noms d'un fichier.
    for nom in ["un", "deux"] {
        let f = fichier(d, nom, nom.as_bytes());
        noeuds.push(f.replace(r#","size""#, r#","links":2,"inode":9,"size""#));
    }
    noeuds.push(fichier(d, "menteur", b"court").replace(r#""size":5"#, r#""size":4"#));
    noeuds.push(fichier(d, "bon", b"bon"));
    let id = fabriquer(d, &noeuds);

    let (rendu, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", NEUVE);
    let r = r.unwrap();
    // 8 noms deux fois, le dossier et le fichier sous un lien, la prise,
    // l'attribut et le menteur.
    assert_eq!(r.manquants_total, 16 + 2 + 3, "{r:?}");
    let noms: BTreeSet<_> = fs::read_dir(&rendu)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let attendus = ["autre", "bon", "cible", "deux", "overlay", "sortie", "un"];
    assert!(noms.iter().eq(attendus), "{noms:?}");
    assert_eq!(fs::read_dir(&dehors).unwrap().count(), 0);
    assert_eq!(fs::read(essai.0.join("cible")).unwrap(), b"intact");
    assert!(!essai.0.join("x").exists() && !Path::new(&absolu).exists());
    assert_eq!(
        attribut_lu(&rendu.join("overlay"), "trusted.overlay.redirect"),
        None
    );
    let autre = fs::metadata(rendu.join("autre")).unwrap();
    assert_eq!(autre.uid(), NEUVE + 65_534);
    assert_eq!(fs::read(rendu.join("un")).unwrap(), b"un");
    assert_eq!(fs::read(rendu.join("deux")).unwrap(), b"deux");
    // Et ce qui ne reviendrait pas se sait d'avance.
    assert!(depot.verifier(&id, &mut suivre).is_err());
    // Un chemin demandé ne sort pas non plus.
    for chemin in ["", "..", "data/../data", "data//bon", "data/bon/", "//data"] {
        let r = rendre_dans(&essai, &depot, (&id, chemin), "rendu", 0).1;
        assert!(
            matches!(r, Err(CoffreError::Chemin { .. })),
            "{chemin} : {r:?}"
        );
    }
    let r = rendre_dans(&essai, &depot, (&id, "data/absent"), "rendu", 0).1;
    assert!(matches!(r, Err(CoffreError::Chemin { .. })), "{r:?}");
    for id in ["", "../config", &"0".repeat(64)] {
        let r = rendre_dans(&essai, &depot, (id, "data"), "rendu", 0).1;
        assert!(matches!(r, Err(CoffreError::CopieAbsente(_))), "{r:?}");
    }
}

#[test]
fn existing_file_is_never_overwritten() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    for nom in ["d/ici", "d/neuf", "lien", "dossier", "tube"] {
        fs::write(v.join(nom), "de la copie").unwrap();
    }
    symlink("ailleurs", v.join("pris")).unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir_all(vers.join("d")).unwrap();
    fs::create_dir(vers.join("dossier")).unwrap();
    fs::write(vers.join("d/ici"), "du service").unwrap();
    fs::write(vers.join("pris"), "du service").unwrap();
    symlink(vers.join("d/ici"), vers.join("lien")).unwrap();
    let s = Command::new("mkfifo").arg(vers.join("tube")).status();
    assert!(s.unwrap().success());
    let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    let r = r.unwrap();
    let attendus = [
        "data/dossier",
        "data/lien",
        "data/pris",
        "data/tube",
        "data/d/ici",
    ];
    assert_eq!(manquants(&r), attendus);
    assert!(
        r.manquants.iter().all(|m| m.raison.contains("déjà")),
        "{r:?}"
    );
    assert_eq!((r.fichiers, r.octets), (1, 11));
    for (nom, contenu) in [
        ("d/ici", "du service"),
        ("pris", "du service"),
        ("d/neuf", "de la copie"),
    ] {
        assert_eq!(fs::read_to_string(vers.join(nom)).unwrap(), contenu);
    }
    assert!(
        fs::symlink_metadata(vers.join("lien"))
            .unwrap()
            .is_symlink()
    );
}

/// Change un octet sur `pas` dans un paquet, à taille égale.
fn abimer(paquet: &Path, pas: usize) {
    let mut octets = fs::read(paquet).unwrap();
    for o in octets.iter_mut().step_by(pas) {
        *o ^= 1;
    }
    fs::write(paquet, octets).unwrap();
}

fn par_taille(essai: &Essai) -> Vec<PathBuf> {
    let mut paquets = essai.fichiers("data");
    paquets.sort_by_key(|p| fs::metadata(p).unwrap().len());
    paquets
}

#[test]
fn missing_block_names_the_file() {
    let essai = Essai::new();
    let v = volume(&essai);
    let mut depot = essai.creer();
    // Chaque copie a ses paquets : l'un perd le milieu de `gros`.
    fs::write(v.join("gros"), hasard(40_000_000, 30)).unwrap();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let avant = par_taille(&essai);
    fs::hard_link(v.join("gros"), v.join("gros aussi")).unwrap();
    for nom in ["avant", "zut"] {
        fs::write(v.join(nom), hasard(3_000_000, 31)).unwrap();
    }
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    depot.verifier(&id, &mut suivre).unwrap();
    let r = |depot: &Depot, nom: &str| {
        let (vers, r) = rendre_dans(&essai, depot, (&id, "data"), nom, 0);
        let r = r.unwrap();
        assert_eq!(manquants(&r), ["data/gros", "data/gros aussi"], "{r:?}");
        assert_eq!((r.fichiers, r.octets), (2, 6_000_000));
        let mut noms: Vec<_> = fs::read_dir(&vers)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        noms.sort();
        assert_eq!(noms, ["avant", "zut"]);
        for nom in ["avant", "zut"] {
            assert!(fs::read(vers.join(nom)).unwrap() == hasard(3_000_000, 31));
        }
        let e = depot.verifier(&id, &mut suivre).unwrap_err();
        assert!(e.to_string().starts_with("data/gros"), "{e}");
        let mut lu = Vec::new();
        assert!(depot.flux(&id, "data/gros", &mut lu).is_err());
        depot.flux(&id, "data/avant", &mut lu).unwrap();
    };
    // Le dernier paquet de `gros` : le début du fichier est bon.
    let dernier = avant
        .iter()
        .filter(|p| fs::metadata(p).unwrap().len() > 1_000_000)
        .max_by_key(|p| fs::metadata(p).unwrap().modified().unwrap())
        .unwrap();
    abimer(dernier, 100_000);
    r(&depot, "abîmé");
    fs::remove_file(dernier).unwrap();
    r(&depot, "perdu");
    // Oublié de l'index aussi, par `restic repair index`.
    essai.restic_ok(&["repair", "index"]);
    r(&essai.ouvrir().unwrap(), "oublié");
}

#[test]
fn unreadable_folder_is_named_and_not_created() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let bon = fichier(&mut depot, "bon", b"bon");
    let dedans = fichier(&mut depot, "f", b"f");
    let absent = Empreinte::de(b"absent");
    let faux = noeud("absent", "dir", &format!(r#","subtree":"{absent}""#));
    let sans = noeud("sans", "dir", "");
    // Un arbre qui s'arrête de se lire en route.
    let coupe = dossier(&mut depot, "coupe", &[dedans, r#"{"name":3}"#.into()]);
    let id = fabriquer(&mut depot, &[faux, sans, coupe, bon]);
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    let r = r.unwrap();
    assert_eq!(manquants(&r), ["data/absent", "data/sans", "data/coupe"]);
    assert!(!vers.join("absent").exists() && !vers.join("sans").exists());
    assert_eq!(fs::read(vers.join("coupe/f")).unwrap(), b"f");
    assert_eq!(fs::read(vers.join("bon")).unwrap(), b"bon");
    assert!(depot.verifier(&id, &mut suivre).is_err());
}

#[test]
fn folders_come_back_in_the_given_order() {
    let essai = Essai::new();
    let v = volume(&essai);
    for d in ["a", "b/x", "b/y", "c"] {
        fs::create_dir_all(v.join(d)).unwrap();
        fs::write(v.join(d).join("f"), d).unwrap();
    }
    fs::set_permissions(v.join("b"), fs::Permissions::from_mode(0o750)).unwrap();
    let demandes = ["data/c", "data/b/y", "data/a", "data/b/x"];
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&demandes, &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir(&vers).unwrap();
    let mut vus: Vec<&str> = Vec::new();
    let r = depot.rendre(&id, "data", ouvrir(&vers), &|id| id, &mut |_, _| {
        for d in demandes {
            let la = vers.join(&d["data/".len()..]).join("f").exists();
            if la && !vus.contains(&d) {
                vus.push(d);
            }
        }
        ControlFlow::Continue(())
    });
    let r = r.unwrap();
    assert_eq!((r.fichiers, r.manquants.len()), (4, 0), "{r:?}");
    assert_eq!(vus, demandes);
    assert_eq!(etat(&vers, 0), etat(&v, 0));
}

#[test]
fn streams_come_back_with_their_fingerprint() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("f"), "fichier").unwrap();
    let contenu = hasard(12_000_000, 33);
    let mut depot = essai.creer();
    let mut copie = Copie::commencer(&mut depot, origine()).unwrap();
    let somme = copie.flux("base.sql", &contenu[..]).unwrap();
    copie.dossier(ouvrir(&v), "data", &choix(&[], &[])).unwrap();
    let i = copie.finir().unwrap();
    let id = i.id.to_string();
    let mut lu = Vec::new();
    assert_eq!(depot.flux(&id, "base.sql", &mut lu).unwrap(), somme);
    assert!(lu == contenu && somme == Empreinte::de(&contenu));
    assert_eq!(i.chemins[0], "/base.sql");
    assert_eq!(depot.flux(&id, &i.chemins[0], &mut lu).unwrap(), somme);
    for faux in ["data", "absent", "base.sql/x", "/"] {
        let r = depot.flux(&id, faux, &mut lu);
        assert!(
            matches!(r, Err(CoffreError::Chemin { .. })),
            "{faux} : {r:?}"
        );
    }
    // Celui qui reçoit s'arrête : une erreur, pas un flux court.
    let r = depot.flux(&id, "base.sql", &mut &mut [0u8; 1000][..]);
    assert!(matches!(r, Err(CoffreError::Ecriture { .. })), "{r:?}");
    let tout = rendre(&essai, &depot, (&id, "/"), "tout");
    assert!(fs::read(tout.join("base.sql")).unwrap() == contenu);
}

#[test]
fn reading_holds_a_shared_lock() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("f"), hasard(3_000_000, 34)).unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir(&vers).unwrap();
    let mut verrous = BTreeSet::new();
    depot
        .rendre(&id, "data", ouvrir(&vers), &|id| id, &mut |_, _| {
            verrous.insert(essai.fichiers("locks").len());
            ControlFlow::Continue(())
        })
        .unwrap();
    assert!(verrous.iter().eq(&[1]), "{verrous:?}");
    assert!(essai.fichiers("locks").is_empty() && !depot.lu_sans_verrou());
    // Un verrou déjà tenu par ce dépôt suffit, et lui reste.
    depot.verrouiller().unwrap();
    depot.verifier(&id, &mut suivre).unwrap();
    assert_eq!(essai.fichiers("locks").len(), 1);
}

/// Une copie faite, et un `restic prune` passé, après l'ouverture du dépôt.
#[test]
fn repository_changed_since_it_was_opened_is_read() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("vieux"), hasard(2_000_000, 35)).unwrap();
    let mut autre = essai.creer();
    let premier = copier(&mut autre, &v, &choix(&[], &[])).unwrap();
    let depot = essai.ouvrir().unwrap();
    fs::remove_file(v.join("vieux")).unwrap();
    fs::write(v.join("neuf"), hasard(2_000_000, 36)).unwrap();
    let id = copier(&mut autre, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    essai.restic_ok(&["forget", "--prune", &premier.id.to_string()]);
    let vers = rendre(&essai, &depot, (&id, "data"), "rendu");
    assert_eq!(etat(&vers, 0), etat(&v, 0));
}

#[test]
fn read_only_disk_is_read_without_a_lock() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("f"), "x").unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    drop(depot);
    let _monte = Monte::new(&["--bind", essai.depot().to_str().unwrap()], &essai.depot());
    let s = Command::new("mount")
        .args(["-o", "remount,bind,ro"])
        .arg(essai.depot())
        .status();
    assert!(s.unwrap().success());
    let depot = essai.ouvrir().unwrap();
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    let r = r.unwrap();
    assert!(r.sans_verrou && r.manquants.is_empty(), "{r:?}");
    assert_eq!(fs::read(vers.join("f")).unwrap(), b"x");
    depot.verifier(&id, &mut suivre).unwrap();
    assert!(depot.lu_sans_verrou());
}

#[test]
fn full_disk_stops_and_leaves_no_partial_file() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "petit").unwrap();
    fs::write(v.join("b"), hasard(40_000_000, 37)).unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    let _monte = Monte::new(&["-t", "tmpfs", "-o", "size=20m", "essai"], &vers);
    let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    match r {
        Err(CoffreError::Ecriture { fichier, cause }) => {
            assert_eq!(fichier, "data/b");
            assert_eq!(cause.kind(), io::ErrorKind::StorageFull);
        }
        autre => panic!("{autre:?}"),
    }
    assert!(vers.join("a").exists() && !vers.join("b").exists());
}

/// Autant de dossiers que nos copies en acceptent, dans 1 Mio de pile.
#[test]
fn very_deep_folders_come_back() {
    let fil = std::thread::Builder::new().stack_size(1 << 20);
    let fil = fil.spawn(|| {
        let essai = Essai::new();
        let v = volume(&essai);
        let fond = "d/".repeat(255);
        fs::create_dir_all(v.join(&fond)).unwrap();
        fs::write(v.join(&fond).join("fond"), "au fond").unwrap();
        fs::write(v.join("un"), "un").unwrap();
        fs::hard_link(v.join("un"), v.join(&fond).join("deux")).unwrap();
        let mut depot = essai.creer();
        let id = copier(&mut depot, &v, &choix(&[], &[]))
            .unwrap()
            .id
            .to_string();
        depot.verifier(&id, &mut suivre).unwrap();
        let vers = rendre(&essai, &depot, (&id, "data"), "rendu");
        assert_eq!(fs::read(vers.join(&fond).join("fond")).unwrap(), b"au fond");
        // Fabriqué, sans fin utile : refusé là, sans planter.
        let mut n = fichier(&mut depot, "f", b"f");
        for _ in 0..3000 {
            n = dossier(&mut depot, "d", &[n]);
        }
        let id = fabriquer(&mut depot, &[n]);
        let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), "trop", 0);
        assert_eq!(r.unwrap().manquants_total, 1);
        let e = depot.verifier(&id, &mut suivre).unwrap_err();
        assert!(e.to_string().contains("l'un dans l'autre"), "{e}");
        // Un arbre déjà contrôlé près de la racine, revu trop bas.
        let mut n = fichier(&mut depot, "f", b"f");
        for _ in 0..300 {
            n = dossier(&mut depot, "d", &[n]);
        }
        let haut = n.replace(r#""name":"d""#, r#""name":"a""#);
        for _ in 0..300 {
            n = dossier(&mut depot, "d", &[n]);
        }
        let id = fabriquer(&mut depot, &[haut, n]);
        let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), "revu", 0);
        assert_eq!(r.unwrap().manquants_total, 1);
        let e = depot.verifier(&id, &mut suivre).unwrap_err();
        assert!(e.to_string().contains("l'un dans l'autre"), "{e}");
    });
    fil.unwrap().join().unwrap();
}

#[test]
fn copies_of_restic_come_back_too() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir_all(v.join("a/b")).unwrap();
    fs::write(v.join("a/b/f\u{a0}\"é"), hasard(3_000_000, 38)).unwrap();
    symlink("a", v.join("lien")).unwrap();
    let s = Command::new("mkfifo").arg(v.join("tube")).status();
    assert!(s.unwrap().success());
    drop(essai.creer());
    essai.restic_ok(&["backup", v.to_str().unwrap()]);
    let depot = essai.ouvrir().unwrap();
    let i = depot.instantanes().unwrap().instantanes.remove(0);
    let (vers, r) = rendre_dans(
        &essai,
        &depot,
        (&i.id.to_string(), &i.chemins[0]),
        "rendu",
        0,
    );
    let r = r.unwrap();
    // Le tube, que nos copies laissent de côté.
    assert_eq!(r.manquants_total, 1, "{r:?}");
    fs::remove_file(v.join("tube")).unwrap();
    assert_eq!(etat(&vers, 0)[1..], etat(&v, 0)[1..]);
}

/// Compte les lectures du dépôt, et leurs octets.
struct Compteur(Dossier, AtomicU64, AtomicU64);

impl Support for Compteur {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.0.ecrire(nom, octets)
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.0.ecrire_neuf(nom, octets)
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.2.fetch_add(taille as u64, Ordering::Relaxed);
        self.0.lire(nom, debut, taille)
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        self.0.lire_tout(nom, max)
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.0.lister(dossier)
    }
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.0.date(nom)
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.0.effacer(nom)
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.0.deplacer(de, vers)
    }
}

/// `n` petits fichiers, cent par dossier. Rend leur taille totale.
fn petits(v: &Path, n: u64) -> u64 {
    let mut total = 0;
    for i in 0..n {
        let d = v.join(format!("{}/{}", i / 10_000, i / 100 % 100));
        if i % 100 == 0 {
            fs::create_dir_all(&d).unwrap();
        }
        let taille = 200 + (i * 7919 % 9000) as usize;
        fs::write(d.join(i.to_string()), hasard(taille, i + 1)).unwrap();
        total += taille as u64;
    }
    total
}

#[test]
fn small_files_do_not_open_their_pack_each_time() {
    let essai = Essai::new();
    let v = volume(&essai);
    let total = petits(&v, 6000);
    let id = copier(&mut essai.creer(), &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let support = Arc::new(Compteur(
        Dossier::ouvrir(&essai.depot()).unwrap(),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ));
    let depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
    let vers = rendre(&essai, &depot, (&id, "data"), "rendu");
    assert!(etat(&vers, 0) == etat(&v, 0));
    let lus = || {
        let fois = support.1.swap(0, Ordering::Relaxed);
        (fois, support.2.swap(0, Ordering::Relaxed))
    };
    let (fois, octets) = lus();
    assert!(fois < 60 && octets < total * 2, "{fois} fois, {octets}");
    // Et un seul petit fichier ne fait pas lire tout un bout de paquet.
    rendre(&essai, &depot, (&id, "data/0/7/750"), "seul");
    let (fois, octets) = lus();
    assert!(fois < 10 && octets < 300_000, "{fois} fois, {octets}");
}

/// Pic de mémoire de ce processus, en Mio.
fn pic() -> u64 {
    let s = fs::read_to_string("/proc/self/status").unwrap();
    let ligne = s.lines().find(|l| l.starts_with("VmHWM")).unwrap();
    ligne
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap()
        / 1024
}

/// Vide le cache du noyau, et remet le pic de mémoire à zéro.
fn repartir() {
    fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
    fs::write("/proc/self/clear_refs", "5").unwrap();
}

/// Relance ce test seul dans un autre processus, sous `commande`. Vrai dans
/// ce processus.
fn a_part(nom: &str, commande: &[&str]) -> bool {
    if std::env::var_os("COFFRE_A_PART").is_some() {
        return true;
    }
    let moi = std::env::current_exe().unwrap();
    let mut args: Vec<&OsStr> = commande.iter().map(OsStr::new).collect();
    args.extend([moi.as_os_str(), "--exact".as_ref(), nom.as_ref()]);
    let s = Command::new(args[0])
        .args(&args[1..])
        .env("COFFRE_A_PART", "1")
        .output();
    let s = s.unwrap();
    let dit = [s.stdout, s.stderr].concat();
    assert!(s.status.success(), "{}", String::from_utf8_lossy(&dit));
    false
}

/// Des noms longs, l'un dans l'autre, et beaucoup de dossiers au fond : ce
/// qu'un conteneur ordinaire peut créer.
#[test]
fn verification_memory_is_bounded() {
    if !a_part("verification_memory_is_bounded", &["env"]) {
        return;
    }
    let essai = Essai::new();
    let mut depot = essai.creer();
    let fond: Vec<_> = (10_000..25_000)
        .map(|n| dossier(&mut depot, &n.to_string(), &[]))
        .collect();
    let mut n = dossier(&mut depot, "fond", &fond);
    for _ in 0..200 {
        n = dossier(&mut depot, &"n".repeat(250), &[n]);
    }
    let id = fabriquer(&mut depot, &[n]);
    let avant = pic();
    depot.verifier(&id, &mut suivre).unwrap();
    assert!(pic() < avant + 100, "{} puis {} Mio", avant, pic());
}

/// Sans `CAP_FSETID`, le noyau retire setgid sans rien dire.
#[test]
fn lost_setgid_is_reported() {
    let sans = [
        "setpriv",
        "--bounding-set",
        "-fsetid",
        "--inh-caps",
        "-fsetid",
    ];
    if !a_part("lost_setgid_is_reported", &sans) {
        return;
    }
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("f"), "x").unwrap();
    fs::create_dir(v.join("d")).unwrap();
    let s = Command::new("mknod")
        .arg(v.join("nul"))
        .args(["c", "1", "3"])
        .status();
    assert!(s.unwrap().success());
    for nom in ["f", "d", "nul"] {
        // Le groupe est le nôtre : ici setgid tient encore.
        fs::set_permissions(v.join(nom), fs::Permissions::from_mode(0o2750)).unwrap();
        assert_eq!(fs::metadata(v.join(nom)).unwrap().mode() & 0o7777, 0o2750);
    }
    fs::hard_link(v.join("f"), v.join("g")).unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", NEUVE);
    let r = r.unwrap();
    // Le second nom du fichier aussi.
    assert_eq!(manquants(&r), ["data/f", "data/g", "data/nul", "data/d"]);
    for m in &r.manquants {
        assert!(
            m.raison.starts_with("rendu, mais sans") && m.raison.contains("2750"),
            "{m:?}"
        );
    }
    assert_eq!(fs::metadata(vers.join("f")).unwrap().mode() & 0o7777, 0o750);
}

/// Arrête au `n`-ième appel, et compte.
fn arreter(n: u32) -> (impl FnMut(u64, u64) -> ControlFlow<()>, Arc<AtomicU64>) {
    let appels = Arc::new(AtomicU64::new(0));
    let a = appels.clone();
    let suivi = move |_, _| {
        if a.fetch_add(1, Ordering::Relaxed) + 1 >= u64::from(n) {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    };
    (suivi, appels)
}

#[test]
fn reading_stops_when_asked() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "a").unwrap();
    fs::write(v.join("gros"), hasard(20_000_000, 40)).unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir(&vers).unwrap();
    let (mut suivi, appels) = arreter(6);
    let r = depot.rendre(&id, "data", ouvrir(&vers), &|id| id, &mut suivi);
    assert!(matches!(r, Err(CoffreError::Annule)), "{r:?}");
    assert_eq!(appels.load(Ordering::Relaxed), 6);
    // Rien d'incomplet sous un vrai nom.
    assert!(vers.join("a").exists() && !vers.join("gros").exists());
    let (mut suivi, appels) = arreter(4);
    let r = depot.verifier(&id, &mut suivi);
    assert!(matches!(r, Err(CoffreError::Annule)), "{r:?}");
    assert_eq!(appels.load(Ordering::Relaxed), 4);
    let mut etapes = Vec::new();
    let suivi = &mut |fait, total| {
        etapes.push((fait, total));
        suivre(fait, total)
    };
    depot.verifier(&id, suivi).unwrap();
    assert!(etapes.is_sorted() && etapes.len() > 5);
    assert!(etapes.iter().all(|e| e.1 == 20_000_001));
    assert_eq!(etapes.last().unwrap().0, 20_000_001);
}

/// Dossiers qui se répètent : 10^40 dossiers, dans un dépôt de quelques Kio.
/// Ni fichier ni octet, mais on peut l'arrêter, dès le calcul du total.
#[test]
fn endless_folders_can_be_stopped_and_are_checked_once() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let mut dedans = Vec::new();
    for _ in 0..40 {
        let json = dossier(&mut depot, "0", &dedans);
        dedans = (0..10)
            .map(|n| json.replace(r#""name":"0""#, &format!(r#""name":"{n}""#)))
            .collect();
    }
    let id = fabriquer(&mut depot, &dedans);
    let vers = essai.0.join("rendu");
    fs::create_dir(&vers).unwrap();
    let (mut suivi, _) = arreter(500);
    let r = depot.rendre(&id, "data", ouvrir(&vers), &|id| id, &mut suivi);
    assert!(matches!(r, Err(CoffreError::Annule)), "{r:?}");
    assert_eq!(fs::read_dir(&vers).unwrap().count(), 0, "mesurait encore");
    depot.verifier(&id, &mut suivre).unwrap();
}

#[test]
fn full_backup_disk_is_read_without_a_lock() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("f"), "x").unwrap();
    let petit = ["-t", "tmpfs", "-o", "size=8m", "essai"];
    let _monte = Monte::new(&petit, &essai.depot());
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let mut bourre = File::create(essai.depot().join("bourre")).unwrap();
    let e = io::copy(&mut Hasard(41), &mut bourre).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    let r = r.unwrap();
    assert!(r.sans_verrou && r.manquants.is_empty(), "{r:?}");
    assert_eq!(fs::read(vers.join("f")).unwrap(), b"x");
    depot.verifier(&id, &mut suivre).unwrap();
    assert!(depot.lu_sans_verrou());
}

#[test]
fn access_lists_of_the_target_do_not_leak() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir_all(v.join("d/e")).unwrap();
    fs::write(v.join("d/f"), "x").unwrap();
    let mut mknod = Command::new("mknod");
    let s = mknod.arg(v.join("d/nul")).args(["c", "1", "3"]).status();
    assert!(s.unwrap().success());
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = essai.0.join("rendu");
    fs::create_dir_all(vers.join("d")).unwrap();
    for d in [&vers, &vers.join("d")] {
        attribut(d, "system.posix_acl_default", &acl(7, 8));
        attribut(d, "system.posix_acl_access", &acl(7, 8));
    }
    rendre(&essai, &depot, (&id, "data"), "rendu");
    assert_eq!(etat(&vers, 0), etat(&v, 0));
    for nom in [".", "d", "d/e", "d/f", "d/nul"] {
        for a in ["system.posix_acl_default", "system.posix_acl_access"] {
            assert_eq!(attribut_lu(&vers.join(nom), a), None, "{nom} {a}");
        }
    }
    // Un fichier seul : le dossier qui le reçoit garde les siennes, pas lui.
    attribut(&vers, "system.posix_acl_default", &acl(7, 8));
    fs::remove_file(vers.join("d/f")).unwrap();
    rendre(&essai, &depot, (&id, "data/d/f"), "rendu");
    assert_eq!(
        attribut_lu(&vers.join("f"), "system.posix_acl_access"),
        None
    );
    assert!(attribut_lu(&vers, "system.posix_acl_default").is_some());
}

/// Pose une copie dont les dossiers demandés sont `chemins`.
fn fabriquer_avec(depot: &mut Depot, racine: Empreinte, chemins: &str) -> String {
    let json = format!(
        r#"{{"time":"2026-12-27T00:00:00Z","tree":"{racine}","paths":[{chemins}],"hostname":"e"}}"#
    );
    let id = depot.poser_instantane(json.as_bytes()).unwrap();
    depot.cloturer().unwrap();
    id.to_string()
}

#[test]
fn repeated_name_in_an_asked_folder_is_missing() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let d = &mut depot;
    let (f, g) = (fichier(d, "f", b"un"), fichier(d, "g", b"g"));
    let a = dossier(d, "a", &[f]);
    let autre = fichier(d, "a", b"deux");
    let b = dossier(d, "b", &[g]);
    let data = dossier(d, "data", &[a, autre, b]);
    let racine = arbre(d, &[data]);
    // Demandé deux fois : ce n'est pas un doublon.
    let id = fabriquer_avec(d, racine, r#""/data/b","/data/a","/data/a""#);
    let (vers, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    assert_eq!(manquants(&r.unwrap()), ["data/a"]);
    assert_eq!(fs::read(vers.join("a/f")).unwrap(), b"un");
    let e = depot.verifier(&id, &mut suivre).unwrap_err();
    assert!(e.to_string().starts_with("data/a : "), "{e}");
}

/// Un million de dossiers demandés ferait lire la racine un million de fois.
#[test]
fn asked_folders_and_attributes_are_bounded() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let un = r#"{"name":"user.a","value":""}"#;
    let liste = vec![un; 200_000].join(",");
    let f = fichier(&mut depot, "f", b"f");
    let f = f.replace(
        r#","size""#,
        &format!(r#","extended_attributes":[{liste}],"size""#),
    );
    let data = dossier(&mut depot, "data", &[f]);
    let racine = arbre(&mut depot, &[data]);
    let chemins = vec![r#""/data/x""#; 300_000].join(",");
    let id = fabriquer_avec(&mut depot, racine, &chemins);
    let lus = depot.instantanes().unwrap();
    assert!(lus.abimes.is_empty() && lus.instantanes[0].chemins.len() == 4096);
    let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), "rendu", 0);
    let r = r.unwrap();
    assert_eq!((manquants(&r), r.fichiers), (vec!["data/f"], 1));
    assert!(r.manquants[0].raison.contains("10000 attributs"), "{r:?}");
    assert!(depot.verifier(&id, &mut suivre).is_err());
}

/// Tout ce que `rendre` dirait manquant, `verifier` le sait d'avance.
#[test]
fn verification_refuses_what_would_not_come_back() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let lien = |suite: &str| noeud("n", "symlink", suite);
    let d = &mut depot;
    let bon = fichier(d, "n", b"n");
    let attribut = |nom: &str, valeur: &str| {
        let a = format!(r#","extended_attributes":[{{"name":"{nom}","value":"{valeur}"}}],"size""#);
        bon.replace(r#","size""#, &a)
    };
    let cas = [
        fichier(d, &"n".repeat(256), b"n"),
        lien(""),
        lien(r#","linktarget":"a\u0000b""#),
        lien(r#","linktarget":"a","linktarget_raw":"*""#),
        lien(&format!(r#","linktarget":"{}""#, "n".repeat(4096))),
        noeud("n", "socket", ""),
        attribut("user.a", "*"),
        attribut("security.selinux", "eA=="),
        bon.replace("2026-12-27T00:00:00Z", "hier"),
        format!("{bon},{bon}"),
    ];
    for (i, n) in cas.into_iter().enumerate() {
        let id = fabriquer(&mut depot, std::slice::from_ref(&n));
        let e = depot.verifier(&id, &mut suivre).map_err(|e| e.to_string());
        assert!(
            e.as_ref().is_err_and(|e| e.starts_with("data/n")),
            "{e:?} {n}"
        );
        let (_, r) = rendre_dans(&essai, &depot, (&id, "data"), &format!("r{i}"), 0);
        assert_eq!(r.unwrap().manquants_total, 1, "{n}");
    }
    let id = fabriquer(
        &mut depot,
        &[
            bon,
            lien(r#","linktarget":"a""#).replace(r#""n""#, r#""o""#),
        ],
    );
    depot.verifier(&id, &mut suivre).unwrap();
}

#[test]
fn links_and_devices_with_several_names_come_back_linked() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("d")).unwrap();
    symlink("nulle part", v.join("lien")).unwrap();
    symlink("nulle part", v.join("seul")).unwrap();
    let s = Command::new("mknod")
        .arg(v.join("nul"))
        .args(["c", "1", "3"])
        .status();
    assert!(s.unwrap().success());
    for nom in ["lien", "nul"] {
        fs::hard_link(v.join(nom), v.join("d").join(nom)).unwrap();
    }
    fs::write(v.join("f"), "f").unwrap();
    let mut depot = essai.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    let vers = rendre(&essai, &depot, (&id, "data"), "rendu");
    assert_eq!(etat(&vers, 0), etat(&v, 0));
    let infos = |n: &str| fs::symlink_metadata(vers.join(n)).unwrap();
    for nom in ["lien", "nul"] {
        assert_eq!(infos(nom).ino(), infos(&format!("d/{nom}")).ino());
        assert_eq!(infos(nom).nlink(), 2);
    }
    assert_eq!(infos("seul").nlink(), 1);
}

/// Débit et mémoire. Lancé à la main :
/// `cargo test --release -p ruche-coffre --test lire -- --ignored --nocapture`.
#[test]
#[ignore = "3 Go et 100 000 fichiers, lancé à la main"]
fn big_and_many_files_come_back_fast() {
    const GROS: u64 = 3_000_000_000;
    let essai = Essai::new();
    let v = volume(&essai);
    fs::create_dir(v.join("gros")).unwrap();
    let mut f = File::create(v.join("gros/f")).unwrap();
    io::copy(&mut Hasard(7).take(GROS), &mut f).unwrap();
    f.flush().unwrap();
    let total = petits(&v.join("petits"), 100_000);
    let mut depot = essai.creer();
    // Autant de morceaux qu'un dépôt de 2 To : leur index compte aussi.
    for n in 0..1_500_000u32 {
        depot.deposer(Sorte::Donnees, &n.to_le_bytes()).unwrap();
    }
    let id = copier(&mut depot, &v, &choix(&[], &[]))
        .unwrap()
        .id
        .to_string();
    drop(depot);
    let depot = essai.ouvrir().unwrap();
    for (quoi, octets) in [("gros", GROS), ("petits", total)] {
        repartir();
        let debut = Instant::now();
        let chemin = format!("data/{quoi}");
        let vers = rendre(&essai, &depot, (&id, &chemin), quoi);
        let duree = debut.elapsed().as_secs_f64();
        println!(
            "{quoi} : {:.0} Mo/s, {duree:.1} s, pic {} Mio",
            octets as f64 / duree / 1e6,
            pic()
        );
        assert!(etat(&vers, 0) == etat(&v.join(quoi), 0));
        fs::remove_dir_all(vers).unwrap();
    }
    repartir();
    let debut = Instant::now();
    depot.verifier(&id, &mut suivre).unwrap();
    let duree = debut.elapsed().as_secs_f64();
    let debit = (GROS + total) as f64 / duree / 1e6;
    println!("vérifier : {debit:.0} Mo/s, pic {} Mio", pic());
}
