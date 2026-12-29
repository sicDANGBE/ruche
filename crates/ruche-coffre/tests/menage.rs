//! Retirer les vieilles copies sans jamais perdre celles qui restent. Le vrai
//! programme `restic` relit tout. Un test demande root : petit disque.

mod commun;
mod volume;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::{
    Bilan, Bornes, Calendrier, CoffreError, Depot, Dossier, Empreinte, Regle, Sorte, Support, Tri,
};
use volume::{Monte, choix, copier, hasard, volume};

const JOUR: Duration = Duration::from_secs(24 * 3600);
const BORNES: Bornes = Bornes {
    temps: Duration::from_secs(3600),
    recrits: u64::MAX,
};

fn verifier(essai: &Essai) {
    let sortie = essai.restic_ok(&["check", "--read-data"]);
    let sortie = String::from_utf8_lossy(&sortie);
    assert!(sortie.contains("no errors were found"), "{sortie}");
}

/// Copie faite à la main : pas de volume à écrire, et sa date au choix.
struct Faite<'a> {
    service: &'a str,
    date: SystemTime,
    fichiers: &'a [(&'a str, &'a [u8])],
    complet: bool,
    octets: u64,
}

impl<'a> Faite<'a> {
    fn new(service: &'a str, jours: u32, fichiers: &'a [(&'a str, &'a [u8])]) -> Self {
        Faite {
            service,
            date: il_y_a(jours),
            fichiers,
            complet: true,
            octets: 1000,
        }
    }

    fn json(&self, arbre: Empreinte) -> String {
        let date = jiff::Timestamp::try_from(self.date).unwrap();
        let incomplet = if self.complet { "" } else { r#","incomplet""# };
        let (service, octets) = (self.service, self.octets);
        format!(
            r#"{{"time":"{date}","tree":"{arbre}","paths":["/data"],"hostname":"dsm01","tags":["service={service}"{incomplet}],"summary":{{"total_bytes_processed":{octets}}},"ruche":{{}}}}"#
        )
    }

    fn poser(&self, depot: &mut Depot) -> Empreinte {
        let arbre = arbre(depot, self.fichiers);
        depot.poser_instantane(self.json(arbre).as_bytes()).unwrap()
    }
}

fn il_y_a(jours: u32) -> SystemTime {
    SystemTime::now() - JOUR * jours
}

fn arbre(depot: &mut Depot, fichiers: &[(&str, &[u8])]) -> Empreinte {
    const DATE: &str = "2026-01-01T00:00:00Z";
    let mut noeuds = Vec::new();
    for (nom, contenu) in fichiers {
        let id = depot.deposer(Sorte::Donnees, contenu).unwrap();
        noeuds.push(format!(
            r#"{{"name":"{nom}","type":"file","mode":420,"mtime":"{DATE}","atime":"{DATE}","ctime":"{DATE}","uid":0,"gid":0,"size":{},"content":["{id}"]}}"#,
            contenu.len()
        ));
    }
    let json = format!("{{\"nodes\":[{}]}}\n", noeuds.join(","));
    depot.deposer(Sorte::Arbre, json.as_bytes()).unwrap()
}

/// Ne garde que la dernière copie complète de chaque service, et la dernière.
fn regle() -> Regle {
    Regle {
        jours: 0,
        semaines: 0,
        mois: 0,
        ..Regle::new("dsm01")
    }
}

fn trier(depot: &Depot) -> Tri {
    depot.a_garder(regle(), SystemTime::now()).unwrap()
}

thread_local! {
    /// Jours comptés, par dépôt : le démon les garde hors du disque.
    static JOURS: RefCell<BTreeMap<String, Calendrier>> = const { RefCell::new(BTreeMap::new()) };
}

/// Un ménage, comme le démon le demande.
fn passer(
    depot: &mut Depot,
    tri: &Tri,
    bornes: Bornes,
    suivi: &mut dyn FnMut() -> ControlFlow<()>,
) -> Result<Bilan, CoffreError> {
    let id = depot.id().to_owned();
    let mut jours = JOURS.with_borrow(|j| j.get(&id).cloned().unwrap_or_default());
    let garder = &mut |c: &Calendrier| {
        JOURS.with_borrow_mut(|j| j.insert(id.clone(), c.clone()));
    };
    depot.menage(tri, bornes, (&mut jours, garder), suivi)
}

fn menage(depot: &mut Depot) -> Result<Bilan, CoffreError> {
    let tri = depot.a_garder(regle(), SystemTime::now())?;
    passer(depot, &tri, BORNES, &mut || ControlFlow::Continue(()))
}

/// Chaque fichier du dépôt et son contenu, sauf le dossier d'attente et les verrous.
fn photo(depot: &Path) -> BTreeMap<String, Vec<u8>> {
    let support = Dossier::ouvrir(depot).unwrap();
    let mut photo = BTreeMap::new();
    for dossier in ["data", "index", "snapshots", "corbeille"] {
        for (nom, _) in support.lister(dossier).unwrap() {
            let nom = format!("{dossier}/{nom}");
            photo.insert(nom.clone(), fs::read(depot.join(&nom)).unwrap());
        }
    }
    photo
}

/// Vérifie qu'une copie se restaure avec restic, fichier par fichier.
fn restaurer(essai: &Essai, id: &Empreinte, fichiers: &[(&str, &[u8])]) {
    let rendu = essai.0.join(format!("rendu-{id}"));
    let _ = fs::remove_dir_all(&rendu);
    essai.restic_ok(&[
        "restore",
        &id.to_string(),
        "--target",
        rendu.to_str().unwrap(),
    ]);
    for (nom, contenu) in fichiers {
        assert!(fs::read(rendu.join(nom)).unwrap() == *contenu, "{nom}");
    }
    assert_eq!(fs::read_dir(&rendu).unwrap().count(), fichiers.len());
}

/// Recopie toute la corbeille à sa place, comme le guide le dit.
fn remettre(essai: &Essai) {
    let s = Command::new("sh")
        .args(["-c", "cp -a corbeille/*/. ."])
        .current_dir(essai.depot())
        .status();
    assert!(s.unwrap().success());
}

#[test]
fn blocks_still_used_stay() {
    let essai = Essai::new();
    let (commun, vieux, neuf) = (hasard(300_000, 1), hasard(900_000, 2), hasard(5_000, 3));
    let ancienne = [("commun", &commun[..]), ("vieux", &vieux[..])];
    let nouvelle = [("commun", &commun[..]), ("neuf", &neuf[..])];
    let mut depot = essai.creer();
    let a = Faite::new("essai/web", 9, &ancienne).poser(&mut depot);
    depot.cloturer().unwrap();
    let b = Faite::new("essai/web", 1, &nouvelle).poser(&mut depot);
    depot.cloturer().unwrap();
    let bilan = menage(&mut depot).unwrap();
    assert_eq!(bilan.retires.len(), 1);
    assert_eq!(bilan.retires[0].id, a);
    // Le paquet aux trois quarts inutile a été récrit, et l'arbre retiré.
    assert!(bilan.recrits >= 300_000 && bilan.recrits < 310_000);
    assert_eq!(bilan.paquets, 2, "{bilan:?}");
    assert!(bilan.corbeille > 1_200_000 && !bilan.plein && !bilan.reste);
    verifier(&essai);
    restaurer(&essai, &b, &nouvelle);
    // Le dépôt ouvert sert encore : rien de connu n'est envoyé deux fois, et ce qui
    // est parti revient.
    assert_eq!(depot.prendre(&Empreinte::de(&commun)).unwrap(), commun);
    let avant = photo(&essai.depot()).len();
    let c = Faite::new("essai/web", 0, &nouvelle).poser(&mut depot);
    depot.cloturer().unwrap();
    assert_eq!(photo(&essai.depot()).len(), avant + 1);
    let d = Faite::new("essai/autre", 0, &ancienne).poser(&mut depot);
    depot.cloturer().unwrap();
    verifier(&essai);
    restaurer(&essai, &c, &nouvelle);
    restaurer(&essai, &d, &ancienne);
}

#[test]
fn half_useful_pack_is_not_rewritten() {
    let essai = Essai::new();
    let (commun, vieux) = (hasard(500_000, 1), hasard(400_000, 2));
    let mut depot = essai.creer();
    Faite::new("a/b", 9, &[("commun", &commun), ("vieux", &vieux)]).poser(&mut depot);
    depot.cloturer().unwrap();
    Faite::new("a/b", 1, &[("commun", &commun)]).poser(&mut depot);
    depot.cloturer().unwrap();
    let bilan = menage(&mut depot).unwrap();
    // Seul le vieil arbre part.
    assert_eq!((bilan.recrits, bilan.paquets), (0, 1));
    verifier(&essai);
}

/// De vraies copies d'un volume, un an de dates, et le vrai restic après chaque
/// ménage.
#[test]
fn restic_agrees_after_cleanup() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let mut attendus = BTreeMap::new();
    for (n, jours) in (0..60).rev().map(|n| n * 6).enumerate() {
        // Chaque fichier change à son rythme : un paquet se vide peu à peu.
        let contenus: Vec<(String, Vec<u8>)> = (0..12)
            .map(|f| {
                let version = (n + f) / (2 + 3 * f);
                let graine = (f * 1000 + version + 1) as u64;
                (format!("f{f}"), hasard(40_000, graine))
            })
            .collect();
        let fichiers: Vec<(&str, &[u8])> =
            contenus.iter().map(|(n, c)| (n.as_str(), &c[..])).collect();
        let id = Faite::new("essai/web", jours, &fichiers).poser(&mut depot);
        attendus.insert(id, contenus);
        if n % 7 == 0 {
            depot.cloturer().unwrap();
        }
    }
    depot.cloturer().unwrap();
    // Une copie faite par le vrai restic, et une que restic a étiquetée.
    let v = volume(&essai);
    fs::write(v.join("ailleurs"), hasard(100_000, 99)).unwrap();
    essai.restic_ok(&[
        "backup",
        "--host",
        "dsm01",
        "--time",
        "2020-01-01 00:00:00",
        v.to_str().unwrap(),
    ]);
    let epingle = *attendus.keys().next().unwrap();
    essai.restic_ok(&["tag", "--add", "garder", &epingle.to_string()]);
    drop(depot);

    let mut depot = essai.ouvrir().unwrap();
    let suivi = &mut || ControlFlow::Continue(());
    let maintenant = SystemTime::now();
    let tri = depot.a_garder(Regle::new("dsm01"), maintenant).unwrap();
    assert!(tri.retires.len() > 30, "{}", tri.retires.len());
    let bilan = passer(&mut depot, &tri, BORNES, suivi).unwrap();
    assert_eq!(bilan.retires, tri.retires);
    assert!(bilan.paquets > 0 && bilan.recrits > 0);
    verifier(&essai);
    let copies = depot.instantanes().unwrap();
    assert_eq!(copies.instantanes.len(), 61 - bilan.retires.len());
    assert!(copies.instantanes.iter().any(|i| i.service.is_empty()));
    for i in &copies.instantanes {
        if let Some(fichiers) = attendus.get(&i.id) {
            let fichiers: Vec<_> = fichiers.iter().map(|(n, c)| (n.as_str(), &c[..])).collect();
            restaurer(&essai, &i.id, &fichiers);
        }
    }
    // Rien de plus à faire la seconde fois, et rien n'est récrit pour rien.
    let avant = photo(&essai.depot());
    let encore = depot.a_garder(Regle::new("dsm01"), maintenant).unwrap();
    assert_eq!(encore.retires, []);
    let bilan = passer(&mut depot, &encore, BORNES, suivi).unwrap();
    assert_eq!((bilan.paquets, bilan.recrits), (0, 0));
    assert!(photo(&essai.depot()) == avant);
    // Toutes les copies retirées reviennent, sans réparation.
    remettre(&essai);
    verifier(&essai);
    for r in tri.retires.iter().step_by(9) {
        let fichiers: Vec<_> = attendus[&r.id]
            .iter()
            .map(|(n, c)| (n.as_str(), &c[..]))
            .collect();
        restaurer(&essai, &r.id, &fichiers);
    }
    // `restic prune` après nous, et nous après lui.
    essai.restic_ok(&["prune"]);
    let mut depot = essai.ouvrir().unwrap();
    menage(&mut depot).unwrap();
    verifier(&essai);
}

#[test]
fn real_copies_survive_cleanup() {
    let essai = Essai::new();
    let v = volume(&essai);
    let mut depot = essai.creer();
    for n in 0..4 {
        fs::write(v.join("change"), hasard(2_000_000, 50 + n)).unwrap();
        fs::write(v.join("fixe"), "toujours là").unwrap();
        copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    }
    // Leur date a quelques secondes d'avance.
    let maintenant = SystemTime::now() + Duration::from_secs(60);
    let tri = depot.a_garder(regle(), maintenant).unwrap();
    assert_eq!(tri.retires.len(), 3);
    let bilan = passer(&mut depot, &tri, BORNES, &mut || ControlFlow::Continue(()));
    assert_eq!(bilan.unwrap().retires.len(), 3);
    verifier(&essai);
    let rendu = essai.0.join("rendu");
    essai.restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    assert_eq!(
        fs::read(rendu.join("data/change")).unwrap(),
        hasard(2_000_000, 53)
    );
    assert_eq!(
        fs::read(rendu.join("data/fixe")).unwrap(),
        "toujours là".as_bytes()
    );
    // Et la copie suivante repart de là.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.complet && i.nouveaux < 10_000, "{i:?}");
    verifier(&essai);
}

/// Support qui s'arrête à la n-ième opération qui change quelque chose.
struct Coupe {
    vrai: Dossier,
    faites: AtomicUsize,
    /// Opération qui échoue, comptée depuis zéro.
    a: usize,
    /// Elle seule, avec cette erreur ; sinon toutes les suivantes aussi, comme pour
    /// un programme tué.
    seule: Option<io::ErrorKind>,
    /// Coupé juste après l'avoir faite, au lieu de juste avant.
    apres: bool,
    mort: AtomicBool,
    /// Listé, et pourtant introuvable.
    absent: Option<String>,
}

impl Coupe {
    fn new(depot: &Path, a: usize) -> Self {
        Coupe {
            vrai: Dossier::ouvrir(depot).unwrap(),
            faites: AtomicUsize::new(0),
            a,
            seule: None,
            apres: false,
            mort: AtomicBool::new(false),
            absent: None,
        }
    }

    fn passer<T>(&self, ecrit: bool, faire: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let panne = || io::Error::from(self.seule.unwrap_or(io::ErrorKind::BrokenPipe));
        if self.mort.load(Ordering::SeqCst) {
            return Err(panne());
        }
        if self.seule.is_some() && !ecrit {
            return faire();
        }
        if self.faites.fetch_add(1, Ordering::SeqCst) != self.a {
            return faire();
        }
        self.mort.store(self.seule.is_none(), Ordering::SeqCst);
        if self.apres {
            faire()?;
        }
        Err(panne())
    }
}

impl Support for Coupe {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.passer(true, || self.vrai.ecrire(nom, octets))
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.passer(true, || self.vrai.ecrire_neuf(nom, octets))
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.vrai.lire(nom, debut, taille)
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        if self.absent.as_deref() == Some(nom) {
            return Err(io::ErrorKind::NotFound.into());
        }
        self.vrai.lire_tout(nom, max)
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.vrai.lister(dossier)
    }
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.vrai.date(nom)
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.passer(false, || self.vrai.effacer(nom))
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.passer(false, || self.vrai.deplacer(de, vers))
    }
    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        self.passer(false, || self.vrai.effacer_vides(dossier))
    }
}

/// Support où plus rien ne s'écrit.
struct Plein(Dossier);

impl Support for Plein {
    fn ecrire(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::StorageFull.into())
    }
    fn ecrire_neuf(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::StorageFull.into())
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
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.0.date(nom)
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.0.effacer(nom)
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.0.deplacer(de, vers)
    }
    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        self.0.effacer_vides(dossier)
    }
}

/// Contenus des copies de `difficile`.
struct Contenus {
    commun: Vec<u8>,
    vieux: Vec<u8>,
    milieu: Vec<u8>,
    neuf: Vec<u8>,
    seul: Vec<u8>,
    mixte: Vec<u8>,
}

impl Contenus {
    fn new() -> Self {
        Contenus {
            commun: hasard(30_000, 1),
            vieux: hasard(90_000, 2),
            milieu: hasard(50_000, 3),
            neuf: hasard(20_000, 4),
            seul: hasard(40_000, 5),
            mixte: hasard(10_000, 7),
        }
    }
    fn ancienne(&self) -> [(&str, &[u8]); 2] {
        [("commun", &self.commun), ("vieux", &self.vieux)]
    }
    fn milieu(&self) -> [(&str, &[u8]); 2] {
        [("commun", &self.commun), ("milieu", &self.milieu)]
    }
    fn neuve(&self) -> [(&str, &[u8]); 2] {
        [("commun", &self.commun), ("neuf", &self.neuf)]
    }
    fn avant(&self) -> [(&str, &[u8]); 1] {
        [("avant", &self.mixte)]
    }
    fn apres(&self) -> [(&str, &[u8]); 1] {
        [("apres", &self.mixte)]
    }
    fn seule(&self) -> [(&str, &[u8]); 1] {
        [("seul", &self.seul)]
    }
}

/// Met un paquet dans la corbeille d'il y a tant de jours ; `tout` : un index et un
/// instantané aussi.
fn jeter(essai: &Essai, jours: u32, tout: bool) {
    let date = jiff::Timestamp::try_from(il_y_a(jours)).unwrap();
    let date = &date.to_string()[..10];
    let x = Empreinte::de(b"x").to_string();
    let data = format!("data/{}", &x[..2]);
    for d in [&data[..], "index", "snapshots"] {
        if tout || d == data {
            let nom = format!("corbeille/{date}/{d}/{x}");
            essai.support().ecrire(&nom, b"x").unwrap();
        }
    }
}

/// Un ménage à la date d'il y a tant de jours.
fn menage_d_il_y_a(depot: &mut Depot, jours: u32) -> Result<Bilan, CoffreError> {
    let tri = depot.a_garder(regle(), il_y_a(jours))?;
    passer(depot, &tri, BORNES, &mut || ControlFlow::Continue(()))
}

/// Un ménage par semaine depuis 32 jours : ce qui est déjà dans la corbeille vieillit.
fn vieillir(depot: &mut Depot) {
    for jours in [32, 25, 18, 11, 4] {
        menage_d_il_y_a(depot, jours).unwrap();
    }
}

/// Dépôt où le ménage a de tout à faire. Rend les copies à garder, puis celles à
/// retirer.
fn difficile(essai: &Essai, c: &Contenus) -> ([Empreinte; 3], [Empreinte; 3]) {
    let mut depot = essai.creer();
    jeter(essai, 32, true);
    jeter(essai, 31, true);
    vieillir(&mut depot);
    // Un paquet surtout inutile.
    let a = Faite::new("essai/web", 9, &c.ancienne()).poser(&mut depot);
    let seule = Faite::new("essai/seul", 700, &c.seule()).poser(&mut depot);
    depot.cloturer().unwrap();
    // Un paquet tout à fait inutile, un index à ranger tel quel.
    let m = Faite::new("essai/web", 5, &c.milieu()).poser(&mut depot);
    depot.cloturer().unwrap();
    let n = Faite::new("essai/web", 1, &c.neuve()).poser(&mut depot);
    depot.cloturer().unwrap();
    // Un arbre inutile à côté d'un paquet utile, dans le même index : à récrire.
    let x = Faite::new("essai/mixte", 8, &c.avant()).poser(&mut depot);
    depot.cloturer().unwrap();
    let y = Faite::new("essai/mixte", 1, &c.apres()).poser(&mut depot);
    depot.cloturer().unwrap();
    // Un paquet que rien ne cite, laissé par une copie coupée.
    let orphelin = hasard(1000, 6);
    let nom = Empreinte::de(&orphelin).to_string();
    let support = essai.support();
    support
        .ecrire(&format!("data/{}/{nom}", &nom[..2]), &orphelin)
        .unwrap();
    // Une corbeille à garder. Elle sera remise en place, et relue par restic.
    jeter(essai, 3, false);
    ([seule, n, y], [a, m, x])
}

fn cp(de: &Path, vers: &Path) {
    let _ = fs::remove_dir_all(vers);
    let s = Command::new("cp").arg("-a").args([de, vers]).status();
    assert!(s.unwrap().success());
}

/// Tout ce qui est à garder se lit, et restic ne trouve rien à redire.
fn rien_de_perdu(essai: &Essai, c: &Contenus, gardees: &[Empreinte; 3]) {
    essai.restic_ok(&["unlock", "--remove-all"]);
    let sortie = essai.restic_ok(&["check", "--read-data"]);
    assert!(String::from_utf8_lossy(&sortie).contains("no errors"));
    restaurer(essai, &gardees[0], &c.seule());
    restaurer(essai, &gardees[1], &c.neuve());
    restaurer(essai, &gardees[2], &c.apres());
}

/// Lance `essayer` pour 0, 1, 2… sur quatre fils, jusqu'à ce qu'il rende faux.
fn epuiser(essayer: impl Fn(usize, &Essai) -> bool + Sync) -> usize {
    let (suivant, fini) = (AtomicUsize::new(0), AtomicUsize::new(usize::MAX));
    let jours = JOURS.with_borrow(Clone::clone);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let essai = Essai::new();
                loop {
                    let n = suivant.fetch_add(1, Ordering::SeqCst);
                    if n >= fini.load(Ordering::SeqCst) {
                        return;
                    }
                    // Chaque essai part du même dépôt, et des mêmes jours.
                    JOURS.set(jours.clone());
                    if !essayer(n, &essai) {
                        fini.fetch_min(n, Ordering::SeqCst);
                        return;
                    }
                }
            });
        }
    });
    fini.into_inner()
}

/// Coupe à chaque écriture, renommage et effacement, juste avant puis juste après.
#[test]
fn cut_at_every_step_loses_nothing() {
    let modele = Essai::new();
    let c = Contenus::new();
    let (gardees, retirees) = difficile(&modele, &c);
    for apres in [false, true] {
        let etapes = epuiser(|n, essai| {
            cp(&modele.depot(), &essai.depot());
            let mut support = Coupe::new(&essai.depot(), n);
            support.apres = apres;
            let support = Arc::new(support);
            let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
            let r = menage(&mut depot);
            drop(depot);
            let coupe = support.mort.load(Ordering::SeqCst);
            // Le tout dernier pas enlève le verrou : le ménage est déjà fini.
            assert!(coupe || r.is_ok(), "{n} : {r:?}");
            rien_de_perdu(essai, &c, &gardees);
            // La reprise finit le travail.
            let mut depot = essai.ouvrir().unwrap();
            menage(&mut depot).unwrap();
            rien_de_perdu(essai, &c, &gardees);
            assert_eq!(essai.fichiers("snapshots").len(), 3, "{n}");
            assert_eq!(essai.fichiers("data").len(), 7, "{n}");
            if apres {
                return coupe;
            }
            // Et ce qui est parti revient, de la même façon.
            remettre(essai);
            essai.restic_ok(&["check", "--read-data"]);
            restaurer(essai, &retirees[0], &c.ancienne());
            restaurer(essai, &retirees[1], &c.milieu());
            restaurer(essai, &retirees[2], &c.avant());
            coupe
        });
        println!("{etapes} étapes");
        assert!(etapes > 20, "{etapes}");
    }
}

/// Le même dépôt, avec un bloc abîmé : où que l'on coupe, les copies de son service
/// restent toutes, et le reste avance.
#[test]
fn cut_with_a_damaged_block_keeps_its_service() {
    let modele = Essai::new();
    let c = Contenus::new();
    let (gardees, retirees) = difficile(&modele, &c);
    // `commun` ouvre son paquet, où sont aussi `vieux` et `seul`.
    let mut data = modele.fichiers("data");
    data.sort_by_key(|f| fs::metadata(f).unwrap().len());
    let paquet = data.pop().unwrap();
    let mut octets = fs::read(&paquet).unwrap();
    octets[100] ^= 1;
    fs::write(&paquet, octets).unwrap();
    let verifier = |essai: &Essai, ou: usize| {
        essai.restic_ok(&["unlock", "--remove-all"]);
        let depot = essai.ouvrir().unwrap();
        assert!(depot.prendre(&Empreinte::de(&c.commun)).is_err());
        assert_eq!(depot.prendre(&Empreinte::de(&c.vieux)).unwrap(), c.vieux);
        for id in [retirees[0], retirees[1], gardees[1]] {
            let la = essai.depot().join(format!("snapshots/{id}"));
            assert!(la.exists(), "{ou}");
        }
        restaurer(essai, &gardees[0], &c.seule());
        restaurer(essai, &gardees[2], &c.apres());
    };
    let etapes = epuiser(|n, essai| {
        cp(&modele.depot(), &essai.depot());
        let support = Arc::new(Coupe::new(&essai.depot(), n));
        let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
        let _ = menage(&mut depot);
        drop(depot);
        verifier(essai, n);
        let bilan = menage(&mut essai.ouvrir().unwrap()).unwrap();
        assert_eq!(bilan.abimes.len(), 1, "{n} : {bilan:?}");
        verifier(essai, n);
        assert!(jete(essai, &retirees[2]), "{n}");
        support.mort.load(Ordering::SeqCst)
    });
    assert!(etapes > 7, "{etapes}");
}

/// Le disque se remplit à chaque écriture possible : ce qui ne demande pas de place
/// se fait quand même.
#[test]
fn full_disk_at_every_write_still_cleans() {
    let modele = Essai::new();
    let c = Contenus::new();
    let (gardees, _) = difficile(&modele, &c);
    let etapes = epuiser(|n, essai| {
        cp(&modele.depot(), &essai.depot());
        let mut support = Coupe::new(&essai.depot(), n);
        support.seule = Some(io::ErrorKind::StorageFull);
        let support = Arc::new(support);
        let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
        let bilan = menage(&mut depot).unwrap();
        let atteint = support.faites.load(Ordering::SeqCst) > n;
        drop(depot);
        assert_eq!(bilan.retires.len(), 3, "{n}");
        // Le premier refus vise le verrou : vider la corbeille a fait la place.
        assert_eq!(bilan.plein, atteint && n > 0, "{n}");
        assert!(bilan.paquets >= 2, "{n} : {bilan:?}");
        rien_de_perdu(essai, &c, &gardees);
        // Rien d'inutile n'est laissé au dépôt.
        menage(&mut essai.ouvrir().unwrap()).unwrap();
        assert_eq!(essai.fichiers("data").len(), 7, "{n}");
        rien_de_perdu(essai, &c, &gardees);
        atteint
    });
    assert!(etapes >= 5, "{etapes}");
}

/// Un vrai disque plein, à quelques blocs près.
#[test]
fn cleanup_works_on_a_full_disk() {
    let essai = Essai::new();
    let _disque = Monte::new(&["-t", "tmpfs", "-o", "size=6m", "essai"], &essai.depot());
    let mut depot = essai.creer();
    let vieille = il_y_a(40);
    let date = jiff::Timestamp::try_from(vieille).unwrap().to_string();
    let nom = Empreinte::de(b"y").to_string();
    let nom = format!("corbeille/{}/data/{}/{nom}", &date[..10], &nom[..2]);
    essai.support().ecrire(&nom, &hasard(500_000, 3)).unwrap();
    vieillir(&mut depot);
    let (gros, petit) = (hasard(3_000_000, 1), hasard(10_000, 2));
    Faite::new("a/b", 9, &[("gros", &gros), ("petit", &petit)]).poser(&mut depot);
    Faite::new("a/c", 9, &[("x", b"x")]).poser(&mut depot);
    depot.cloturer().unwrap();
    let garde = Faite::new("a/b", 1, &[("petit", &petit)]).poser(&mut depot);
    depot.cloturer().unwrap();
    // Le reste du disque, jusqu'au dernier octet.
    let mut f = fs::File::create(essai.depot().join("bouchon")).unwrap();
    assert!(io::copy(&mut volume::Hasard(9), &mut f).is_err());
    let bilan = menage(&mut depot).unwrap();
    assert_eq!((bilan.retires.len(), bilan.vides), (1, 500_000));
    drop(depot);
    fs::remove_file(essai.depot().join("bouchon")).unwrap();
    verifier(&essai);
    restaurer(&essai, &garde, &[("petit", &petit)]);
}

/// Quoi que ce soit d'utile qui ne se lit pas arrête tout, avant le premier geste.
#[test]
fn anything_unreadable_stops_everything() {
    let modele = Essai::new();
    let c = Contenus::new();
    difficile(&modele, &c);
    let d = Depot::ouvrir(modele.support(), MOT_DE_PASSE).unwrap();
    let commun = Empreinte::de(&c.commun);
    assert!(d.prendre(&commun).is_ok());
    drop(d);
    let essai = Essai::new();
    let mut cas = Vec::new();
    for dossier in ["index", "snapshots", "data"] {
        for f in modele.fichiers(dossier) {
            let nom = f.strip_prefix(modele.depot()).unwrap().to_owned();
            cas.extend([
                (nom.clone(), "coupé"),
                (nom.clone(), "abîmé"),
                (nom, "absent"),
            ]);
        }
    }
    let mut refus = 0;
    for (nom, mal) in cas {
        cp(&modele.depot(), &essai.depot());
        // Ouvert avant les dégâts : l'index se relit sous le verrou.
        let mut depot = essai.ouvrir().unwrap();
        let f = essai.depot().join(&nom);
        let mut octets = fs::read(&f).unwrap();
        match mal {
            "coupé" => octets.truncate(octets.len() / 2),
            _ => octets.iter_mut().for_each(|o| *o ^= 1),
        }
        fs::remove_file(&f).unwrap();
        if mal != "absent" {
            fs::write(&f, octets).unwrap();
        }
        let avant = photo(&essai.depot());
        let r = menage(&mut depot);
        let ou = nom.to_str().unwrap();
        match &r {
            Err(CoffreError::MenageImpossible(_)) => {
                refus += 1;
                let apres = photo(&essai.depot());
                assert!(apres == avant, "{ou} {mal}");
            }
            Err(e) => panic!("{ou} {mal} : {e}"),
            // Un paquet de données abîmé sans changer de taille ne se voit qu'en le
            // lisant ; un paquet inutile, ou une copie effacée, ne manque à personne.
            Ok(_) => assert!(!ou.starts_with("index") || mal == "absent", "{ou} {mal}"),
        }
        if ou.starts_with("snapshots") && mal != "absent" {
            assert!(r.is_err(), "{ou} {mal}");
        }
        assert_eq!(essai.fichiers("locks").len(), 0);
    }
    // Trois index et quatre instantanés, chacun de deux ou trois façons, puis les
    // paquets dont une copie gardée a besoin.
    assert!(refus >= 9 + 8 + 6, "{refus}");
}

/// Un morceau rangé deux fois : celui qui reste a été relu.
/// Ce dont une copie a besoin ne se sait pas si elle est listée mais introuvable.
#[test]
fn listed_but_missing_snapshot_stops_cleanup() {
    let essai = Essai::new();
    let c = Contenus::new();
    let mut depot = Depot::creer(essai.support(), MOT_DE_PASSE).unwrap();
    let ids = [
        Faite::new("m/a", 20, &c.ancienne()).poser(&mut depot),
        Faite::new("m/b", 1, &c.neuve()).poser(&mut depot),
    ];
    depot.cloturer().unwrap();
    for (n, id) in ids.iter().enumerate() {
        let avant = photo(&essai.depot());
        let mut support = Coupe::new(&essai.depot(), usize::MAX);
        support.absent = Some(format!("snapshots/{id}"));
        let mut depot = Depot::ouvrir(Arc::new(support), MOT_DE_PASSE).unwrap();
        let r = menage(&mut depot);
        assert!(
            matches!(r, Err(CoffreError::MenageImpossible(_))),
            "{n} : {r:?}"
        );
        drop(depot);
        assert_eq!(photo(&essai.depot()), avant, "{n}");
    }
}

#[test]
fn surviving_duplicate_is_read_first() {
    for abimer in [false, true] {
        let essai = Essai::new();
        let (double, vieux) = (hasard(50_000, 1), hasard(400_000, 2));
        let mut depot = essai.creer();
        Faite::new("a/b", 9, &[("double", &double), ("vieux", &vieux)]).poser(&mut depot);
        depot.cloturer().unwrap();
        // Une autre machine ne voyait pas encore le premier.
        let index = essai.fichiers("index").remove(0);
        let cache = essai.0.join("cache");
        fs::rename(&index, &cache).unwrap();
        let mut autre = essai.ouvrir().unwrap();
        let garde = Faite::new("a/b", 1, &[("double", &double)]).poser(&mut autre);
        autre.cloturer().unwrap();
        drop(autre);
        let premier = fs::read_dir(essai.depot().join("data")).unwrap().count();
        assert!(premier >= 3);
        fs::rename(&cache, &index).unwrap();
        if abimer {
            // Le bon paquet serait le petit : sa donnée ne se lit plus.
            let mut data = essai.fichiers("data");
            data.sort_by_key(|f| fs::metadata(f).unwrap().len());
            let petit = data
                .iter()
                .find(|f| fs::metadata(f).unwrap().len() > 40_000)
                .unwrap();
            let mut octets = fs::read(petit).unwrap();
            octets[100] ^= 1;
            fs::remove_file(petit).unwrap();
            fs::write(petit, octets).unwrap();
        }
        let mut depot = essai.ouvrir().unwrap();
        menage(&mut depot).unwrap();
        assert_eq!(depot.prendre(&Empreinte::de(&double)).unwrap(), double);
        restaurer(&essai, &garde, &[("double", &double)]);
        verifier(&essai);
    }
}

#[test]
fn someone_else_in_the_repository_stops_cleanup() {
    let essai = Essai::new();
    let c = Contenus::new();
    difficile(&essai, &c);
    let avant = photo(&essai.depot());
    // Une copie en cours.
    let mut copie = essai.ouvrir().unwrap();
    copie.verrouiller().unwrap();
    let mut depot = essai.ouvrir().unwrap();
    let r = menage(&mut depot);
    assert!(matches!(r, Err(CoffreError::Occupe { .. })), "{r:?}");
    assert!(photo(&essai.depot()) == avant);
    copie.cloturer().unwrap();
    // Un verrou que personne ne sait lire.
    let nom = Empreinte::de(b"z");
    let verrou = essai.depot().join(format!("locks/{nom}"));
    fs::write(&verrou, b"z").unwrap();
    let r = menage(&mut depot);
    assert!(matches!(r, Err(CoffreError::VerrouAbime(_))), "{r:?}");
    fs::remove_file(&verrou).unwrap();
    assert!(photo(&essai.depot()) == avant);
    // Pendant le ménage, restic et une copie attendent ; une lecture passe.
    let tri = trier(&depot);
    let mut vus = 0;
    let commun = Empreinte::de(&c.commun);
    let lecteur = essai.ouvrir().unwrap();
    passer(&mut depot, &tri, BORNES, &mut || {
        vus += 1;
        if vus == 1 {
            let s = essai.restic(&["snapshots", "--no-lock"]);
            assert!(s.status.success());
            let s = essai.restic(&["prune"]);
            let dit = String::from_utf8_lossy(&s.stderr);
            assert!(!s.status.success() && dit.contains("lock"), "{dit}");
            let r = essai.ouvrir().unwrap().verrouiller();
            assert!(matches!(r, Err(CoffreError::Verrouille { .. })), "{r:?}");
        }
        assert_eq!(lecteur.prendre(&commun).unwrap(), c.commun);
        ControlFlow::Continue(())
    })
    .unwrap();
    assert!(vus > 5, "{vus}");
    // Ouvert avant : même ce qui vient de partir se lit encore.
    assert_eq!(lecteur.prendre(&commun).unwrap(), c.commun);
    assert_eq!(lecteur.prendre(&Empreinte::de(&c.vieux)).unwrap(), c.vieux);
}

#[test]
fn copy_made_since_the_sorting_is_not_removed() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    let a = Faite::new("a/b", 9, &[("x", b"1")]).poser(&mut depot);
    let b = Faite::new("a/b", 5, &[("x", b"2")]).poser(&mut depot);
    Faite::new("a/b", 1, &[("x", b"3")]).poser(&mut depot);
    depot.cloturer().unwrap();
    let tri = trier(&depot);
    assert_eq!(tri.retires.iter().map(|r| r.id).collect::<Vec<_>>(), [a, b]);
    // La dernière bonne copie disparaît entre-temps : l'avant-dernière le devient.
    let derniere = depot.instantanes().unwrap().instantanes[2].id;
    essai
        .support()
        .effacer(&format!("snapshots/{derniere}"))
        .unwrap();
    let bilan = passer(&mut depot, &tri, BORNES, &mut || ControlFlow::Continue(()));
    assert_eq!(bilan.unwrap().retires.len(), 1);
    assert_eq!(depot.instantanes().unwrap().instantanes[0].id, b);
    verifier(&essai);
}

#[test]
fn stopped_cleanup_loses_nothing() {
    let modele = Essai::new();
    let c = Contenus::new();
    let (gardees, _) = difficile(&modele, &c);
    // Un arrêt sur trois suffit : les coupures sont essayées une à une ailleurs.
    let arrets = epuiser(|a, essai| {
        cp(&modele.depot(), &essai.depot());
        let mut depot = essai.ouvrir().unwrap();
        let tri = trier(&depot);
        let mut n = 0;
        let r = passer(&mut depot, &tri, BORNES, &mut || {
            n += 1;
            if n > 3 * a {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert_eq!(essai.fichiers("locks").len(), 0);
        rien_de_perdu(essai, &c, &gardees);
        let Err(e) = r else {
            return false;
        };
        assert!(matches!(e, CoffreError::Annule), "{e}");
        // Le dépôt sert encore après un arrêt.
        Faite::new("a/b", 0, &c.ancienne()).poser(&mut depot);
        depot.cloturer().unwrap();
        essai.restic_ok(&["check", "--read-data"]);
        true
    });
    assert!(arrets > 5, "{arrets}");
}

/// Vrai si ce fichier est encore dans la corbeille.
fn jete(essai: &Essai, id: &Empreinte) -> bool {
    let nom = id.to_string();
    let la = essai.fichiers("corbeille");
    la.iter()
        .any(|f| f.file_name().unwrap().to_str() == Some(&nom))
}

fn menage_dans(depot: &mut Depot, jours: u32) -> Result<Bilan, CoffreError> {
    let tri = depot.a_garder(regle(), SystemTime::now() + JOUR * jours)?;
    passer(depot, &tri, BORNES, &mut || ControlFlow::Continue(()))
}

#[test]
fn trash_is_emptied_after_30_days() {
    let essai = Essai::new();
    let c = Contenus::new();
    let (_, retirees) = difficile(&essai, &c);
    let mut depot = essai.ouvrir().unwrap();
    assert_eq!(menage(&mut depot).unwrap().vides, 6);
    // Un fichier qui n'est pas à nous reste là où il est.
    let jour = jiff::Timestamp::now().to_string()[..10].to_owned();
    let intrus = essai.depot().join(format!("corbeille/{jour}/note.txt"));
    fs::write(&intrus, "à moi").unwrap();
    for jours in 1..=31 {
        assert!(jete(&essai, &retirees[0]), "{jours}");
        menage_dans(&mut depot, jours).unwrap();
        assert_eq!(depot.instantanes().unwrap().instantanes.len(), 3);
    }
    assert!(!jete(&essai, &retirees[0]));
    assert!(intrus.exists());
    verifier(&essai);
}

/// L'horloge part en 2030, un jour ou pour de bon : la corbeille ne se vide pas
/// d'un coup, et rien n'est retiré tant que la date n'est pas confirmée.
#[test]
fn a_clock_jump_empties_nothing() {
    let essai = Essai::new();
    let c = Contenus::new();
    let (_, retirees) = difficile(&essai, &c);
    let mut depot = essai.ouvrir().unwrap();
    menage(&mut depot).unwrap();
    let vieille = Faite::new("essai/web", 2, &c.milieu()).poser(&mut depot);
    depot.cloturer().unwrap();
    let restent = || essai.fichiers("snapshots").len();
    // Une date, puis d'autres qui ne sont pas après : aucune ne la confirme.
    for n in 0..8 {
        for _ in 0..2 {
            let r = menage_dans(&mut depot, 1400 - 40 * n);
            assert!(r.is_err(), "{n} : {r:?}");
            assert_eq!(restent(), 4, "{n}");
            assert!(jete(&essai, &retirees[0]), "{n}");
        }
    }
    // Confirmée plus tard : le ménage reprend, la corbeille attend encore.
    let bilan = menage_dans(&mut depot, 1400).unwrap();
    assert_eq!(bilan.retires.len(), 1);
    assert!(jete(&essai, &retirees[0]) && jete(&essai, &vieille));
    for n in 2..20 {
        menage_dans(&mut depot, 1400 + n).unwrap();
        assert!(jete(&essai, &retirees[0]), "{n}");
    }
    // L'heure revenue, tout continue.
    menage(&mut depot).unwrap();
    assert!(jete(&essai, &retirees[0]));
    verifier(&essai);
}

/// Un disque branché de temps en temps est nettoyé aussi, et sa corbeille finit par se
/// vider.
#[test]
fn rarely_plugged_disk_is_cleaned() {
    for ecart in [30, 32, 60, 90] {
        let essai = Essai::new();
        let mut depot = essai.creer();
        let mut faits = 0;
        let mut vides = 0;
        for n in 0..20 {
            let maintenant = SystemTime::now() + JOUR * (n * ecart);
            let mut f = Faite::new("a/b", 0, &[]);
            let contenu = hasard(1000, u64::from(n) + 1);
            let fichiers = [("x", &contenu[..])];
            (f.date, f.fichiers) = (maintenant, &fichiers);
            f.poser(&mut depot);
            depot.cloturer().unwrap();
            if let Ok(b) = menage_dans(&mut depot, n * ecart) {
                faits += 1;
                vides += b.vides;
            }
        }
        // Un passage sur deux au moins : le suivant confirme la date.
        assert!(faits >= 10, "{ecart} : {faits}");
        assert!(essai.fichiers("snapshots").len() <= 2, "{ecart}");
        assert!(vides > 0, "{ecart}");
        verifier(&essai);
    }
}

/// Plus un octet de libre, et tout ce qui s'écrit est refusé : la corbeille se vide
/// quand même au bout de 30 jours, pas avant.
#[test]
fn trash_ages_on_a_disk_that_takes_no_write() {
    let essai = Essai::new();
    let c = Contenus::new();
    let (gardees, retirees) = difficile(&essai, &c);
    menage(&mut essai.ouvrir().unwrap()).unwrap();
    let mut parti = None;
    for jour in 1..60 {
        let support = Arc::new(Plein(Dossier::ouvrir(&essai.depot()).unwrap()));
        let mut depot = Depot::ouvrir(support, MOT_DE_PASSE).unwrap();
        let _ = menage_dans(&mut depot, jour);
        if parti.is_none() && !jete(&essai, &retirees[0]) {
            parti = Some(jour);
        }
    }
    assert_eq!(parti, Some(31));
    rien_de_perdu(&essai, &c, &gardees);
}

/// Un bloc abîmé sans changer de taille : son service garde tout, les autres
/// avancent, et une copie le renvoie.
#[test]
fn damaged_block_stops_its_service_only_and_can_be_sent_again() {
    let essai = Essai::new();
    let v = volume(&essai);
    let commun = hasard(300_000, 1);
    let mut depot = essai.creer();
    fs::write(v.join("commun"), &commun).unwrap();
    fs::write(v.join("encore"), hasard(200_000, 5)).unwrap();
    fs::write(v.join("change"), hasard(900_000, 2)).unwrap();
    let a = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let mut data = essai.fichiers("data");
    data.sort_by_key(|f| fs::metadata(f).unwrap().len());
    let abime = data.pop().unwrap();
    fs::write(v.join("change"), hasard(400_000, 3)).unwrap();
    let b = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    // Un autre service, dont tout un paquet ne sert plus.
    let x = Faite::new("a/x", 9, &[("x", &hasard(50_000, 4))]).poser(&mut depot);
    depot.cloturer().unwrap();
    Faite::new("a/x", 1, &[("x", b"neuf")]).poser(&mut depot);
    depot.cloturer().unwrap();
    let mut octets = fs::read(&abime).unwrap();
    octets.iter_mut().step_by(1000).for_each(|o| *o ^= 1);
    fs::write(&abime, octets).unwrap();

    let dans_une_heure = SystemTime::now() + Duration::from_secs(3600);
    let ranger = |depot: &mut Depot, jours: u32| {
        let tri = depot
            .a_garder(regle(), dans_une_heure + JOUR * jours)
            .unwrap();
        let bilan = passer(depot, &tri, BORNES, &mut || ControlFlow::Continue(()));
        bilan.unwrap()
    };
    let la = |id: &Empreinte| essai.depot().join(format!("snapshots/{id}")).exists();
    let mut blocs = Vec::new();
    // Chaque jour, longtemps : rien du service touché ne part.
    for jours in 0..40 {
        let bilan = ranger(&mut depot, jours);
        assert!(la(&a.id) && la(&b.id) && !la(&x), "{jours}");
        assert!(abime.exists());
        assert_eq!(bilan.paquets > 0, jours == 0, "{jours} : {bilan:?}");
        assert_eq!(bilan.abimes.len(), 1, "{jours} : {bilan:?}");
        assert_eq!(bilan.abimes[0].service, "essai/web");
        // Les deux copies, la plus récente d'abord.
        let copies: Vec<_> = bilan.abimes[0].copies.iter().map(|c| c.0).collect();
        assert_eq!(copies, [b.id, a.id]);
        blocs = bilan.abimes[0].blocs.clone();
        assert!(jete(&essai, &x), "{jours}");
    }
    // Y renoncer : le ménage de ce service reprend, sur une copie du dépôt.
    let autre = Essai::new();
    cp(&essai.depot(), &autre.depot());
    let mut sans = regle();
    // À tous sauf un : celui-là compte toujours.
    let dernier = blocs.pop().unwrap();
    assert!(!blocs.is_empty());
    let renoncer = |b: Empreinte| ("essai/web".to_owned(), b);
    sans.renonces.extend(blocs.into_iter().map(renoncer));
    let mut second = autre.ouvrir().unwrap();
    let tri = second
        .a_garder(sans.clone(), dans_une_heure + JOUR * 40)
        .unwrap();
    let bilan = passer(&mut second, &tri, BORNES, &mut || ControlFlow::Continue(())).unwrap();
    assert_eq!((bilan.retires.len(), bilan.abimes.len()), (0, 1));
    assert_eq!(bilan.abimes[0].blocs, [dernier]);
    sans.renonces.insert(renoncer(dernier));
    let tri = second.a_garder(sans, dans_une_heure + JOUR * 40).unwrap();
    let bilan = passer(&mut second, &tri, BORNES, &mut || ControlFlow::Continue(()));
    let bilan = bilan.unwrap();
    assert_eq!((bilan.retires.len(), bilan.abimes.len()), (1, 0));
    assert_eq!(bilan.retires[0].id, a.id);
    // Le remède du guide : une copie de plus.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.nouveaux > 500_000, "{i:?}");
    // Une seule fois.
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    assert!(i.nouveaux < 10_000, "{i:?}");
    let bilan = ranger(&mut depot, 41);
    assert!(bilan.retires.len() == 3 && !abime.exists(), "{bilan:?}");
    verifier(&essai);
    assert!(essai.restic_ok(&["dump", "latest", "/data/commun"]) == commun);
}

/// Disque trop plein même pour le verrou : la vieille corbeille n'est vidée que si
/// tout le reste se lit.
#[test]
fn full_disk_does_not_skip_the_checks() {
    let modele = Essai::new();
    let c = Contenus::new();
    difficile(&modele, &c);
    let essai = Essai::new();
    for dossier in ["index", "snapshots"] {
        cp(&modele.depot(), &essai.depot());
        let mut support = Coupe::new(&essai.depot(), 0);
        support.seule = Some(io::ErrorKind::StorageFull);
        let mut depot = Depot::ouvrir(Arc::new(support), MOT_DE_PASSE).unwrap();
        fs::write(&essai.fichiers(dossier)[0], "?").unwrap();
        let avant = photo(&essai.depot());
        assert!(menage(&mut depot).is_err());
        assert!(photo(&essai.depot()) == avant, "{dossier}");
    }
}

#[test]
fn rewriting_stays_within_its_bounds() {
    let essai = Essai::new();
    let c = Contenus::new();
    let (gardees, _) = difficile(&essai, &c);
    for (bornes, reste) in [
        (
            Bornes {
                recrits: 1000,
                ..BORNES
            },
            true,
        ),
        (
            Bornes {
                temps: Duration::ZERO,
                ..BORNES
            },
            true,
        ),
        (BORNES, false),
    ] {
        let mut depot = essai.ouvrir().unwrap();
        let tri = trier(&depot);
        let bilan = passer(&mut depot, &tri, bornes, &mut || ControlFlow::Continue(()));
        let bilan = bilan.unwrap();
        assert_eq!((bilan.reste, bilan.recrits == 0), (reste, reste));
        rien_de_perdu(&essai, &c, &gardees);
    }
}

/// 2 To de copies tiennent en 1,5 million de morceaux. À la main :
/// `cargo test --release -p ruche-coffre --test menage -- --ignored --nocapture`.
#[test]
#[ignore = "1,5 million de morceaux, lancé à la main"]
fn a_million_and_a_half_blobs_fit_in_memory() {
    const DOSSIERS: u32 = 1500;
    const PAR_DOSSIER: u32 = 1000;
    let essai = Essai::new();
    let mut depot = essai.creer();
    // Trois copies : un quart, puis la moitié, puis tout.
    for (jours, part) in [(3, 4), (2, 2), (1, 1)] {
        let mut noeuds = Vec::new();
        for d in 0..DOSSIERS {
            let contenus: Vec<String> = (0..PAR_DOSSIER)
                .map(|f| {
                    // Les vieilles copies ont d'autres contenus, un dossier sur trois.
                    let sel = if d % 3 == 0 { part } else { 1 };
                    if part > 1 && d % part != 0 {
                        return String::new();
                    }
                    let clair = [d.to_le_bytes(), f.to_le_bytes(), sel.to_le_bytes()].concat();
                    let id = depot.deposer(Sorte::Donnees, &clair).unwrap();
                    format!(
                        r#"{{"name":"f{f:04}","type":"file","mode":420,"mtime":"2026-01-01T00:00:00Z","atime":"2026-01-01T00:00:00Z","ctime":"2026-01-01T00:00:00Z","uid":0,"gid":0,"size":12,"content":["{id}"]}}"#
                    )
                })
                .filter(|n| !n.is_empty())
                .collect();
            if contenus.is_empty() {
                continue;
            }
            let json = format!("{{\"nodes\":[{}]}}\n", contenus.join(","));
            let id = depot.deposer(Sorte::Arbre, json.as_bytes()).unwrap();
            noeuds.push(format!(
                r#"{{"name":"d{d:04}","type":"dir","mode":2147484141,"mtime":"2026-01-01T00:00:00Z","atime":"2026-01-01T00:00:00Z","ctime":"2026-01-01T00:00:00Z","uid":0,"gid":0,"content":null,"subtree":"{id}"}}"#
            ));
        }
        let json = format!("{{\"nodes\":[{}]}}\n", noeuds.join(","));
        let racine = depot.deposer(Sorte::Arbre, json.as_bytes()).unwrap();
        let faite = Faite::new("a/b", jours, &[]);
        depot
            .poser_instantane(faite.json(racine).as_bytes())
            .unwrap();
        depot.cloturer().unwrap();
    }
    drop(depot);
    let _ = fs::write("/proc/sys/vm/drop_caches", "3");
    fs::write("/proc/self/clear_refs", "5").unwrap();
    let debut = Instant::now();
    let mut depot = essai.ouvrir().unwrap();
    let ouvert = debut.elapsed();
    let bilan = menage(&mut depot).unwrap();
    let etat = fs::read_to_string("/proc/self/status").unwrap();
    let pic = etat.lines().find(|l| l.starts_with("VmHWM")).unwrap();
    println!("ouvert en {ouvert:?}, fini en {:?}, {pic}", debut.elapsed());
    println!(
        "{} paquets rangés, {} octets récrits",
        bilan.paquets, bilan.recrits
    );
    let pic: u64 = pic.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert!(pic < 384 << 10, "{pic} Kio");
    drop(depot);
    verifier(&essai);
}
