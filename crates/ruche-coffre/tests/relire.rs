//! Relire ce qui dort, et réparer d'une copie à l'autre. Le vrai programme `restic` relit
//! tout à la fin.

mod commun;
mod volume;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::{
    Bilan, Bornes, Calendrier, CoffreError, Depot, Dossier, Empreinte, Manque, NUITS, Regle, Relu,
    Soin, Sorte, Support, lire_relus, noter_relus, paquets, relire,
};
use rustix::io::Errno;
use volume::{choix, copier, hasard, volume};

const VITE: u64 = u64::MAX;
const GIO: u64 = 1 << 30;

fn encore() -> ControlFlow<()> {
    ControlFlow::Continue(())
}

/// Une nuit, sans rien pour l'arrêter.
fn nuit(support: &dyn Support, relu: &mut Relu, jour: i64) {
    relire(support, relu, jour, VITE, &mut |_| encore()).unwrap();
    assert!(relu.fini);
}

/// Un vrai dossier, qui note ce qui est relu, et tombe en panne sur demande.
struct Faux {
    vrai: Dossier,
    racine: PathBuf,
    relus: Mutex<Vec<String>>,
    /// Écriture, renommage ou effacement qui échoue, et tous les suivants avec lui.
    coupe: usize,
    /// Coupé juste après l'avoir fait, au lieu de juste avant.
    apres: bool,
    faits: AtomicUsize,
    mort: AtomicBool,
    /// Plus rien ne se lit.
    secteurs: AtomicBool,
    /// Fichiers que le disque refuse, avec quelle erreur, et encore combien de fois.
    refus: Mutex<BTreeMap<String, (Errno, usize)>>,
    /// Lectures dans `data/`, et leurs octets.
    lectures: (AtomicU64, AtomicU64),
    /// Il écrit de travers, sans le dire.
    ment: AtomicBool,
}

impl Faux {
    fn new(d: &Path) -> Self {
        Faux::coupe(d, usize::MAX, false)
    }

    fn coupe(d: &Path, coupe: usize, apres: bool) -> Self {
        Faux {
            vrai: Dossier::ouvrir(d).unwrap(),
            racine: d.to_owned(),
            relus: Mutex::default(),
            coupe,
            apres,
            faits: AtomicUsize::new(0),
            mort: AtomicBool::new(false),
            secteurs: AtomicBool::new(false),
            refus: Mutex::default(),
            lectures: Default::default(),
            ment: AtomicBool::new(false),
        }
    }

    fn refuser(&self, f: &Path, e: Errno, fois: usize) {
        let nom = f.strip_prefix(&self.racine).unwrap();
        let nom = nom.to_str().unwrap().to_owned();
        self.refus.lock().unwrap().insert(nom, (e, fois));
    }

    /// Ce que le disque répond avant de lire.
    fn avant(&self, nom: &str, octets: usize) -> io::Result<()> {
        if nom.starts_with("data/") {
            self.lectures.0.fetch_add(1, Ordering::SeqCst);
            self.lectures.1.fetch_add(octets as u64, Ordering::SeqCst);
        }
        if self.secteurs.load(Ordering::SeqCst) {
            return Err(Errno::IO.into());
        }
        match self.refus.lock().unwrap().get_mut(nom) {
            Some((e, n)) if *n > 0 => {
                *n -= 1;
                Err((*e).into())
            }
            _ => Ok(()),
        }
    }

    /// Lectures et octets depuis la dernière fois.
    fn lus(&self) -> (u64, u64) {
        let pris = |n: &AtomicU64| n.swap(0, Ordering::SeqCst);
        (pris(&self.lectures.0), pris(&self.lectures.1))
    }

    fn relus(&self) -> Vec<String> {
        std::mem::take(&mut self.relus.lock().unwrap())
    }

    fn changer(&self, faire: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let panne = || Err(io::ErrorKind::BrokenPipe.into());
        if self.mort.load(Ordering::SeqCst) {
            return panne();
        }
        if self.faits.fetch_add(1, Ordering::SeqCst) != self.coupe {
            return faire();
        }
        self.mort.store(true, Ordering::SeqCst);
        if self.apres {
            faire()?;
        }
        panne()
    }
}

impl Support for Faux {
    fn ecrire(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        let mut octets = octets.to_vec();
        if self.ment.load(Ordering::SeqCst) && nom.starts_with("data/") {
            octets[10] ^= 1;
        }
        self.changer(|| self.vrai.ecrire(nom, &octets))
    }
    fn ecrire_neuf(&self, nom: &str, octets: &[u8]) -> io::Result<()> {
        self.changer(|| self.vrai.ecrire_neuf(nom, octets))
    }
    fn lire(&self, nom: &str, debut: u64, taille: usize) -> io::Result<Vec<u8>> {
        self.avant(nom, taille)?;
        self.vrai.lire(nom, debut, taille)
    }
    fn lire_tout(&self, nom: &str, max: usize) -> io::Result<Vec<u8>> {
        self.vrai.lire_tout(nom, max)
    }
    fn derouler(&self, nom: &str, vu: &mut dyn FnMut(&[u8]) -> ControlFlow<()>) -> io::Result<()> {
        self.avant(nom, 0)?;
        self.relus.lock().unwrap().push(nom.to_owned());
        self.vrai.derouler(nom, vu)
    }
    fn lister(&self, dossier: &str) -> io::Result<Vec<(String, u64)>> {
        self.vrai.lister(dossier)
    }
    fn date(&self, nom: &str) -> io::Result<SystemTime> {
        self.vrai.date(nom)
    }
    fn effacer(&self, nom: &str) -> io::Result<()> {
        self.changer(|| self.vrai.effacer(nom))
    }
    fn deplacer(&self, de: &str, vers: &str) -> io::Result<()> {
        self.changer(|| self.vrai.deplacer(de, vers))
    }
    fn effacer_vides(&self, dossier: &str) -> io::Result<()> {
        self.changer(|| self.vrai.effacer_vides(dossier))
    }
}

/// Pose un paquet : aucune clé, seul son nom compte.
fn paquet(depot: &Path, graine: u64) -> String {
    let octets = hasard(500, graine);
    let id = Empreinte::de(&octets).to_string();
    let nom = format!("data/{}/{id}", &id[..2]);
    let f = depot.join(&nom);
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(f, octets).unwrap();
    nom
}

/// Chaque jour des paquets arrivent, une nuit sur sept manque, une autre est coupée.
#[test]
fn nightly_reread_covers_everything_in_30_days() {
    let essai = Essai::new();
    let depot = essai.depot();
    let support = Faux::new(&depot);
    // Jour où chaque paquet est arrivé, puis a été relu.
    let mut vus: BTreeMap<String, i64> = BTreeMap::new();
    let mut graine = 1;
    let mut ajouter = |vus: &mut BTreeMap<String, i64>, combien, jour| {
        for _ in 0..combien {
            vus.insert(paquet(&depot, graine), jour);
            graine += 1;
        }
    };
    let nuits = i64::from(NUITS);
    ajouter(&mut vus, 300, 1000);
    let mut relu = Relu::default();
    let mut total = 0;
    for jour in 1000..1000 + 4 * nuits {
        assert!(relu.ronde.due(jour));
        if jour % 7 == 3 {
            continue;
        }
        if jour % 7 == 5 {
            // Arrêtée après deux fichiers ; le processus suivant repart de ce qui est noté.
            let mut reste = 3;
            relire(&support, &mut relu, jour, VITE, &mut |_| {
                reste -= 1;
                match reste {
                    0 => ControlFlow::Break(()),
                    _ => ControlFlow::Continue(()),
                }
            })
            .unwrap();
            let json = serde_json::to_vec(&relu).unwrap();
            relu = serde_json::from_slice(&json).unwrap();
        }
        nuit(&support, &mut relu, jour);
        assert!(!relu.ronde.due(jour) && relu.abimes.is_empty());
        let lus = support.relus();
        total += lus.len();
        // Une nuit, ou deux si la veille a manqué.
        assert!(lus.len() < vus.len() / 5, "{} sur {}", lus.len(), vus.len());
        for nom in lus {
            let avant = vus.insert(nom.clone(), jour).unwrap();
            assert!(jour - avant <= nuits + 1, "{nom} : {avant}, puis {jour}");
        }
        for (nom, vu) in &vus {
            assert!(jour - vu <= nuits + 1, "{nom} oublié depuis {vu}");
        }
        // Il grandit de 5 % par jour au début : rien n'est retardé.
        ajouter(&mut vus, 15, jour);
    }
    assert!(total > 3000, "{total}");
    // Débranché cent jours : tout une fois, pas trois. L'horloge recule : rien ne casse.
    nuit(&support, &mut relu, 5000);
    assert_eq!(support.relus().len(), vus.len());
    assert!(relu.ronde.due(4000));
    nuit(&support, &mut relu, 4000);
    assert!(!relu.ronde.due(4000) && relu.ronde.due(4001));
}

/// Celui qui tient les copies d'une autre machine n'a que des noms et des octets.
#[test]
fn receiver_rereads_without_the_key() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), hasard(3_000_000, 1)).unwrap();
    copier(&mut essai.creer(), &v, &choix(&[], &[])).unwrap();
    let ici = Dossier::ouvrir(&essai.depot()).unwrap();
    let mut relu = Relu::default();
    nuit(&ici, &mut relu, 1);
    nuit(&ici, &mut relu, 100);
    assert!(relu.abimes.is_empty());
    assert!(relu.fichiers >= 5 && relu.octets > 3_000_000, "{relu:?}");
    // Un octet de travers, un fichier coupé, un index : chacun est nommé.
    let gros = |d: &str| {
        let mut f = essai.fichiers(d);
        f.sort_by_key(|f| fs::metadata(f).unwrap().len());
        f.pop().unwrap()
    };
    let (donnees, index, copie) = (gros("data"), gros("index"), gros("snapshots"));
    let mut octets = fs::read(&donnees).unwrap();
    let bons = octets.clone();
    octets[1234] ^= 1;
    fs::write(&donnees, octets).unwrap();
    fs::write(&index, b"?").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&copie)
        .unwrap()
        .set_len(10)
        .unwrap();
    nuit(&ici, &mut relu, 200);
    let nom = |f: &PathBuf| f.strip_prefix(essai.depot()).unwrap().display().to_string();
    let attendus = BTreeSet::from([nom(&donnees), nom(&index), nom(&copie)]);
    assert_eq!(relu.abimes, attendus);
    let (mauvais, autres) = paquets(&relu.abimes);
    assert_eq!((mauvais.len(), autres), (1, vec![nom(&index)]));
    // Il le laisse à sa machine, qui le lit par le lien, et ne peut pas l'effacer.
    noter_relus(&ici, &relu.abimes).unwrap();
    assert_eq!(lire_relus(&ici).unwrap(), attendus);
    // Remis, ou parti : ce n'est plus dit, dès la nuit suivante.
    fs::write(&donnees, bons).unwrap();
    fs::remove_file(&copie).unwrap();
    nuit(&ici, &mut relu, 201);
    noter_relus(&ici, &relu.abimes).unwrap();
    assert_eq!(lire_relus(&ici).unwrap(), BTreeSet::from([nom(&index)]));
}

/// Un disque qui ne répond plus n'est pas un dépôt abîmé.
#[test]
fn dead_disk_is_an_error_not_a_thousand_damaged_files() {
    let essai = Essai::new();
    (1..200).for_each(|g| drop(paquet(&essai.depot(), g)));
    let support = Faux::new(&essai.depot());
    let mut relu = Relu::default();
    nuit(&support, &mut relu, 1);
    support.secteurs.store(true, Ordering::SeqCst);
    let r = relire(&support, &mut relu, 100, VITE, &mut |_| encore());
    assert!(r.is_err() && !relu.fini);
    assert!(relu.abimes.len() <= 2, "{:?}", relu.abimes);
    // Revenu, il est disculpé.
    support.secteurs.store(false, Ordering::SeqCst);
    nuit(&support, &mut relu, 100);
    assert!(relu.abimes.is_empty());
}

#[test]
fn reread_stays_under_its_rate() {
    let essai = Essai::new();
    let octets = hasard(6 << 20, 1);
    let id = Empreinte::de(&octets).to_string();
    fs::create_dir_all(essai.depot().join("index")).unwrap();
    fs::write(essai.depot().join("index").join(id), octets).unwrap();
    let support = Dossier::ouvrir(&essai.depot()).unwrap();
    let debut = Instant::now();
    let mut relu = Relu::default();
    // Tout le tour d'un coup : ce fichier passe une fois.
    relire(&support, &mut relu, 1, VITE, &mut |_| encore()).unwrap();
    relire(&support, &mut relu, 50, 6 << 20, &mut |_| encore()).unwrap();
    assert!(relu.octets >= 6 << 20);
    let pris = debut.elapsed();
    assert!(pris >= Duration::from_millis(950), "{pris:?}");
}

const BORNES: Bornes = Bornes {
    temps: Duration::from_secs(3600),
    recrits: u64::MAX,
};

fn menage(depot: &mut Depot) -> Bilan {
    let regle = Regle::new("dsm01");
    let demain = SystemTime::now() + Duration::from_secs(24 * 3600);
    let tri = depot.a_garder(regle, demain).unwrap();
    let mut jours = Calendrier::default();
    let bilan = depot.menage(&tri, BORNES, (&mut jours, &mut |_| ()), &mut encore);
    bilan.unwrap()
}

fn verifier(essai: &Essai) {
    essai.restic_ok(&["unlock", "--remove-all"]);
    let sortie = essai.restic_ok(&["check", "--read-data"]);
    let sortie = String::from_utf8_lossy(&sortie);
    assert!(sortie.contains("no errors were found"), "{sortie}");
}

/// Ce qu'une relecture trouve, tout de suite.
fn suspects(essai: &Essai) -> BTreeSet<Empreinte> {
    let mut relu = Relu::default();
    let ici = Dossier::ouvrir(&essai.depot()).unwrap();
    relire(&ici, &mut relu, 0, VITE, &mut |_| encore()).unwrap();
    nuit(&ici, &mut relu, 100);
    paquets(&relu.abimes).0
}

/// Soigne `depot` d'après `autre`, comme le démon le fait.
fn soigner(
    depot: &mut Depot,
    suspects: &BTreeSet<Empreinte>,
    autre: Option<&Depot>,
) -> Result<Soin, CoffreError> {
    let mut chercheur = autre.map(|a| a.chercheur().unwrap());
    let mut chercher = |m: &Manque| match &mut chercheur {
        Some(c) => c.trouver(m),
        None => Ok(None),
    };
    depot.soigner(suspects, (GIO, None), &mut chercher, &mut encore)
}

/// Le même volume sur deux disques, chacun avec sa clé et sa découpe.
struct Deux {
    essai: Essai,
    autre: Essai,
    volume: PathBuf,
}

impl Deux {
    fn new() -> Self {
        let (essai, autre) = (Essai::new(), Essai::new());
        let volume = volume(&essai);
        fs::create_dir_all(volume.join("films/été")).unwrap();
        fs::write(volume.join("films/été/gros"), hasard(9_000_000, 1)).unwrap();
        fs::write(volume.join("petit"), hasard(20_000, 2)).unwrap();
        fs::write(volume.join("change"), hasard(1_500_000, 3)).unwrap();
        let d = Deux {
            essai,
            autre,
            volume,
        };
        let (a, b) = (d.essai.creer(), d.autre.creer());
        assert_ne!(a.polynome(), b.polynome());
        d.copier(&d.essai);
        d.copier(&d.autre);
        // Une autre copie, un peu différente.
        fs::write(d.volume.join("change"), hasard(1_400_000, 4)).unwrap();
        d.copier(&d.autre);
        d.copier(&d.essai);
        d
    }

    fn copier(&self, vers: &Essai) -> Empreinte {
        let mut depot = vers.ouvrir().unwrap();
        copier(&mut depot, &self.volume, &choix(&[], &[]))
            .unwrap()
            .id
    }
}

/// Le plus gros paquet, dont un octet sur mille change.
fn gater(essai: &Essai) -> PathBuf {
    let mut data = essai.fichiers("data");
    data.sort_by_key(|f| fs::metadata(f).unwrap().len());
    let f = data.pop().unwrap();
    let mut octets = fs::read(&f).unwrap();
    octets.iter_mut().step_by(1000).for_each(|o| *o ^= 1);
    fs::write(&f, octets).unwrap();
    f
}

#[test]
fn damaged_pack_is_repaired_from_the_other_copy() {
    let d = Deux::new();
    let abime = gater(&d.essai);
    let suspects = suspects(&d.essai);
    assert_eq!(suspects.len(), 1);
    let mut depot = d.essai.ouvrir().unwrap();
    let soin = soigner(&mut depot, &suspects, Some(&d.autre.ouvrir().unwrap())).unwrap();
    assert!(soin.repris >= 3 && soin.octets > 9_000_000, "{soin:?}");
    assert_eq!(
        (soin.paquets, &soin.restent[..], soin.reste),
        (1, &[][..], false)
    );
    // Rien n'est parti : l'ancien paquet est toujours là, tel quel.
    assert!(abime.exists());
    for c in depot.instantanes().unwrap().instantanes {
        depot
            .verifier(&c.id.to_string(), &mut |_, _| encore())
            .unwrap();
    }
    // Une seconde fois : plus rien à faire, et rien d'écrit.
    let avant = d.essai.fichiers("data").len();
    let soin = soigner(&mut depot, &suspects, None).unwrap();
    assert_eq!((soin.repris, soin.restent.len()), (0, 0));
    assert_eq!(d.essai.fichiers("data").len(), avant);
    // Le ménage le range, et restic ne trouve plus rien à redire.
    menage(&mut depot);
    assert!(!abime.exists());
    verifier(&d.essai);
    let rendu = d.essai.0.join("rendu");
    d.essai
        .restic_ok(&["restore", "latest", "--target", rendu.to_str().unwrap()]);
    let lu = fs::read(rendu.join("data/films/été/gros")).unwrap();
    assert!(lu == hasard(9_000_000, 1));
}

/// Relire ce qui vient d'être remis peut durer : l'arrêt y est entendu aussi, et rien n'est à
/// refaire.
#[test]
fn stop_is_heard_while_the_repair_is_reread() {
    let d = Deux::new();
    gater(&d.essai);
    let suspects = suspects(&d.essai);
    let autre = d.autre.ouvrir().unwrap();
    let mut depot = d.essai.ouvrir().unwrap();
    let [avant, index] = ["data", "index"].map(|n| d.essai.fichiers(n).len());
    let r = {
        let mut chercheur = autre.chercheur().unwrap();
        let mut chercher = |m: &Manque| chercheur.trouver(m);
        // Le paquet neuf a son nom : il ne reste qu'à le relire.
        let mut suivi = || match d.essai.fichiers("index").len() > index {
            true => ControlFlow::Break(()),
            false => encore(),
        };
        depot.soigner(&suspects, (GIO, None), &mut chercher, &mut suivi)
    };
    assert!(matches!(r, Err(CoffreError::Annule)), "{r:?}");
    assert!(d.essai.fichiers("data").len() > avant);
    let soin = soigner(&mut d.essai.ouvrir().unwrap(), &suspects, None).unwrap();
    assert_eq!((soin.repris, soin.restent.len()), (0, 0));
}

/// Un paquet absent, un coupé : ce qui s'y lit encore est remis, le reste vient d'à côté.
#[test]
fn missing_and_cut_packs_are_repaired_without_being_reported() {
    for absent in [true, false] {
        let d = Deux::new();
        let f = gater(&d.essai);
        // `gater` a changé ce début ; la fin manque aussi.
        match absent {
            true => fs::remove_file(&f).unwrap(),
            false => {
                let f = fs::OpenOptions::new().write(true).open(&f).unwrap();
                f.set_len(5_000_000).unwrap();
            }
        }
        let mut depot = d.essai.ouvrir().unwrap();
        let autre = d.autre.ouvrir().unwrap();
        let soin = soigner(&mut depot, &BTreeSet::new(), Some(&autre)).unwrap();
        assert!(soin.paquets == 1 && soin.restent.is_empty(), "{soin:?}");
        menage(&mut depot);
        verifier(&d.essai);
    }
}

/// Tous ses morceaux se lisent, mais pas la liste au bout du paquet : `restic check`
/// refuse. Le ménage le récrit, sans l'aide de personne.
#[test]
fn pack_with_a_bad_tail_is_rewritten_by_the_cleanup() {
    let d = Deux::new();
    let mut data = d.essai.fichiers("data");
    data.sort_by_key(|f| fs::metadata(f).unwrap().len());
    let f = data.pop().unwrap();
    let mut octets = fs::read(&f).unwrap();
    let fin = octets.len() - 10;
    octets[fin] ^= 1;
    fs::write(&f, octets).unwrap();
    let suspects = suspects(&d.essai);
    let mut depot = d.essai.ouvrir().unwrap();
    let soin = soigner(&mut depot, &suspects, None).unwrap();
    assert_eq!((soin.paquets, soin.repris, soin.restent.len()), (1, 0, 0));
    assert!(f.exists());
    drop(depot);
    let bilan = menage(&mut d.essai.ouvrir().unwrap());
    assert!(!f.exists() && bilan.recrits > 9_000_000, "{bilan:?}");
    verifier(&d.essai);
}

/// Sans autre copie : ce qui est perdu est nommé, et la prochaine copie le renvoie.
#[test]
fn what_cannot_be_repaired_names_its_copies_and_is_sent_again() {
    let d = Deux::new();
    gater(&d.essai);
    let suspects = suspects(&d.essai);
    let mut depot = d.essai.ouvrir().unwrap();
    let soin = soigner(&mut depot, &suspects, None).unwrap();
    assert_eq!((soin.repris, soin.restent.len()), (0, 1), "{soin:?}");
    assert_eq!(soin.restent[0].service, "essai/web");
    assert_eq!(soin.restent[0].copies.len(), 2);
    drop(depot);
    let i = copier(&mut d.essai.ouvrir().unwrap(), &d.volume, &choix(&[], &[])).unwrap();
    assert!(i.nouveaux > 8_000_000, "{i:?}");
    let mut depot = d.essai.ouvrir().unwrap();
    // `change` d'avant n'est plus dans le volume : il ne reste que lui à dire.
    let soin = soigner(&mut depot, &BTreeSet::new(), None).unwrap();
    assert!(soin.restent.iter().all(|a| a.copies.len() == 1), "{soin:?}");
    let soin = soigner(
        &mut depot,
        &BTreeSet::new(),
        Some(&d.autre.ouvrir().unwrap()),
    );
    assert!(soin.unwrap().restent.is_empty());
    menage(&mut depot);
    verifier(&d.essai);
}

/// L'autre copie ment, ou n'est pas la bonne : rien n'est pris.
#[test]
fn a_lying_source_changes_nothing() {
    let d = Deux::new();
    let abime = gater(&d.essai);
    let suspects = suspects(&d.essai);
    let avant: BTreeSet<_> = d.essai.fichiers("data").into_iter().collect();
    let gate = fs::read(&abime).unwrap();
    let mut depot = d.essai.ouvrir().unwrap();
    let mut chercher = |m: &Manque| Ok(Some(hasard(m.taille as usize, 9)));
    let soin = depot
        .soigner(&suspects, (GIO, None), &mut chercher, &mut encore)
        .unwrap();
    assert_eq!((soin.repris, soin.restent.len()), (0, 1));
    let apres: BTreeSet<_> = d.essai.fichiers("data").into_iter().collect();
    assert!(avant == apres && fs::read(&abime).unwrap() == gate);
    // De bons paquets donnés pour mauvais : ils restent, et rien n'est écrit.
    let autre = Essai::new();
    let v = volume(&autre);
    fs::write(v.join("a"), hasard(100_000, 1)).unwrap();
    let mut depot = autre.creer();
    copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let noms = autre.fichiers("data").into_iter();
    let tous = noms.map(|f| Empreinte::lire(f.file_name().unwrap().to_str().unwrap()).unwrap());
    let soin = depot
        .soigner(&tous.collect(), (GIO, None), &mut |_| panic!(), &mut encore)
        .unwrap();
    assert_eq!(soin, Soin::default());
    assert!(!autre.depot().join("corbeille").exists());
}

fn cp(de: &Path, vers: &Path) {
    let _ = fs::remove_dir_all(vers);
    let s = Command::new("cp").arg("-a").args([de, vers]).status();
    assert!(s.unwrap().success());
}

/// Tout ce qui se lisait se lit encore.
fn se_lisent(essai: &Essai, morceaux: &BTreeMap<Empreinte, Vec<u8>>, ou: usize) {
    let depot = essai.ouvrir().unwrap();
    for (id, clair) in morceaux {
        assert!(depot.prendre(id).unwrap() == *clair, "{ou} : {id}");
    }
}

/// Coupé à chaque écriture et à chaque effacement, juste avant puis juste après, soin et
/// ménage compris.
#[test]
fn repair_cut_at_every_step_loses_nothing() {
    let modele = Essai::new();
    let autre = Essai::new();
    let v = volume(&modele);
    let ici: Vec<Vec<u8>> = (1..6).map(|g| hasard(9_000, g)).collect();
    drop((modele.creer(), autre.creer()));
    for (n, octets) in ici.iter().enumerate() {
        fs::write(v.join(format!("f{n}")), octets).unwrap();
        if n == 2 || n == 4 {
            for e in [&modele, &autre] {
                copier(&mut e.ouvrir().unwrap(), &v, &choix(&[], &[])).unwrap();
            }
        }
    }
    let f = gater(&modele);
    let perdus = suspects(&modele);
    let sains: BTreeMap<_, _> = {
        let depot = modele.ouvrir().unwrap();
        let lus = ici.iter().map(|c| (Empreinte::de(c), c.clone()));
        lus.filter(|(id, _)| depot.prendre(id).is_ok()).collect()
    };
    let tous: BTreeMap<_, _> = ici.iter().map(|c| (Empreinte::de(c), c.clone())).collect();
    assert!(!sains.is_empty() && sains.len() < tous.len());
    let source = autre.ouvrir().unwrap();
    for apres in [false, true] {
        let mut n = 0;
        loop {
            let essai = Essai::new();
            cp(&modele.depot(), &essai.depot());
            let support = Arc::new(Faux::coupe(&essai.depot(), n, apres));
            let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
            let r = soigner(&mut depot, &perdus, Some(&source));
            if r.is_ok() {
                let demain = SystemTime::now() + Duration::from_secs(24 * 3600);
                let mut jours = Calendrier::default();
                if let Ok(tri) = depot.a_garder(Regle::new("dsm01"), demain) {
                    let jours = (&mut jours, &mut |_: &Calendrier| ());
                    let _ = depot.menage(&tri, BORNES, (jours.0, jours.1), &mut encore);
                }
            }
            drop(depot);
            let coupe = support.mort.load(Ordering::SeqCst);
            essai.restic_ok(&["unlock", "--remove-all"]);
            se_lisent(&essai, &sains, n);
            // La nuit suivante finit.
            let mut depot = essai.ouvrir().unwrap();
            let soin = soigner(&mut depot, &perdus, Some(&source)).unwrap();
            assert!(soin.restent.is_empty(), "{n} : {soin:?}");
            se_lisent(&essai, &tous, n);
            menage(&mut depot);
            drop(depot);
            se_lisent(&essai, &tous, n);
            let nom = f.strip_prefix(modele.depot()).unwrap();
            assert!(!essai.depot().join(nom).exists(), "{n}");
            verifier(&essai);
            if !coupe {
                break;
            }
            n += 1;
        }
        println!("{n} étapes");
        assert!(n >= 10, "{n}");
    }
}

/// Coupée au milieu d'une part, une nuit ne relit pas deux fois ce qui l'était.
#[test]
fn cut_night_resumes_inside_its_part() {
    let essai = Essai::new();
    let d = essai.0.join("nu");
    fs::create_dir(&d).unwrap();
    let mut noms = BTreeSet::new();
    // La première part : les noms qui commencent par moins de 8.
    for n in 0u32.. {
        let id = Empreinte::de(&n.to_be_bytes());
        if id.octets()[0] < 8 {
            let nom = format!("data/{}/{id}", &id.to_string()[..2]);
            fs::create_dir_all(d.join(&nom).parent().unwrap()).unwrap();
            fs::write(d.join(&nom), n.to_be_bytes()).unwrap();
            noms.insert(nom);
        }
        if noms.len() == 20 {
            break;
        }
    }
    let faux = Dossier::ouvrir(&d).unwrap();
    let mut relu = Relu::default();
    let mut tours = 0;
    while !relu.fini {
        let mut pas = 0;
        relire(&faux, &mut relu, 100, VITE, &mut |_| {
            pas += 1;
            match pas > 5 {
                true => ControlFlow::Break(()),
                false => encore(),
            }
        })
        .unwrap();
        // Ce qui est gardé d'une nuit à l'autre passe par là.
        relu = serde_json::from_slice(&serde_json::to_vec(&relu).unwrap()).unwrap();
        tours += 1;
        assert!(tours < 20);
    }
    assert!(tours >= 4);
    assert_eq!((relu.fichiers, relu.abimes.len()), (20, 0));
}

/// 1 Gio ou 3 % au plus, un autre tirage chaque semaine, et jamais le volume vivant.
#[test]
fn sampled_files_match() {
    let essai = Essai::new();
    let v = volume(&essai);
    for n in 0..300 {
        fs::create_dir_all(v.join(format!("d{}", n % 7))).unwrap();
        let f = v.join(format!("d{}/f{n}", n % 7));
        fs::write(f, hasard(20_000 + n, n as u64 + 1)).unwrap();
    }
    fs::write(v.join("énorme"), hasard(30_000_000, 999)).unwrap();
    let mut depot = essai.creer();
    let copie = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let id = copie.id.to_string();
    // Tout change après la copie : ce n'est pas une erreur.
    fs::remove_dir_all(&v).unwrap();
    let max = copie.octets * 3 / 100;
    let tirer = |graine, max| depot.prelever(&id, graine, max, &[], &mut |_, _, _| encore());
    let (mut differents, mut nombreux) = (BTreeSet::new(), 0);
    for semaine in 0..5 {
        let p = tirer(semaine, GIO).unwrap();
        assert!(p.differents.is_empty(), "{p:?}");
        assert_eq!(p.sur, (301, copie.octets));
        // Un morceau du gros fichier peut prendre presque toute la place.
        assert!(p.octets <= max && p.octets > 0, "{p:?} sur {max}");
        nombreux += u32::from(p.fichiers > 5);
        assert_eq!(p, tirer(semaine, GIO).unwrap());
        differents.insert(p.octets);
    }
    assert!(differents.len() > 2, "{differents:?}");
    assert!(nombreux >= 2, "{nombreux}");
    let p = tirer(1, 100_000).unwrap();
    assert!(p.octets <= 100_000 && p.fichiers >= 1);
    // Un paquet gâté qui sert à ce qui est tiré se voit, et il est nommé.
    let nommes: BTreeSet<Empreinte> = essai.fichiers("data").iter().map(|f| nom(f)).collect();
    for f in essai.fichiers("data") {
        // Les dossiers, eux, tiennent dans un petit paquet : ils restent bons.
        let mut octets = fs::read(&f).unwrap();
        if octets.len() < 200_000 {
            continue;
        }
        octets.iter_mut().step_by(1000).for_each(|o| *o ^= 1);
        fs::write(&f, octets).unwrap();
    }
    let vu = tirer(0, GIO).unwrap();
    assert!(!vu.differents.is_empty(), "{vu:?}");
    assert!(
        vu.differents.iter().all(|d| d.chemin.starts_with("data/")),
        "{vu:?}"
    );
    assert!(!vu.paquets.is_empty() && vu.paquets.iter().all(|p| nommes.contains(p)));
}

fn nom(f: &Path) -> Empreinte {
    Empreinte::lire(f.file_name().unwrap().to_str().unwrap()).unwrap()
}

/// Une copie minuscule : 3 % n'en font pas un morceau, un fichier est lu quand même.
#[test]
fn tiny_copy_still_gets_one_file_read() {
    let essai = Essai::new();
    let v = volume(&essai);
    fs::write(v.join("a"), "bonjour").unwrap();
    fs::write(v.join("b"), "bonsoir").unwrap();
    let mut depot = essai.creer();
    let copie = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    let id = copie.id.to_string();
    let p = depot
        .prelever(&id, 1, GIO, &[], &mut |_, _, _| encore())
        .unwrap();
    assert_eq!((p.fichiers, p.octets, p.sur), (1, 7, (2, 14)));
    let vide = Essai::new();
    let v = volume(&vide);
    fs::write(v.join("vide"), "").unwrap();
    let mut depot = vide.creer();
    let id = copier(&mut depot, &v, &choix(&[], &[])).unwrap().id;
    let r = depot.prelever(&id.to_string(), 1, GIO, &[], &mut |_, _, _| encore());
    assert_eq!(r.unwrap().fichiers, 0);
}

/// Des morceaux rangés à la main servent aussi : `Sorte` et taille viennent de l'index.
#[test]
fn unused_damage_is_not_reported() {
    let essai = Essai::new();
    let mut depot = essai.creer();
    depot.deposer(Sorte::Donnees, &hasard(5_000, 1)).unwrap();
    depot.cloturer().unwrap();
    gater(&essai);
    let soin = soigner(&mut depot, &suspects(&essai), None).unwrap();
    assert_eq!((soin.paquets, soin.restent.len()), (1, 0));
}

/// Six copies, chacune avec un fichier de plus : un paquet de données par fichier.
fn six() -> (Essai, Vec<Vec<u8>>, Vec<PathBuf>) {
    let essai = Essai::new();
    let v = volume(&essai);
    drop(essai.creer());
    let contenus: Vec<Vec<u8>> = (1..7).map(|g| hasard(9_000, g)).collect();
    for (n, c) in contenus.iter().enumerate() {
        fs::write(v.join(format!("f{n}")), c).unwrap();
        copier(&mut essai.ouvrir().unwrap(), &v, &choix(&[], &[])).unwrap();
    }
    let gros = |f: &PathBuf| fs::metadata(f).unwrap().len() > 9_000;
    let paquets: Vec<_> = essai.fichiers("data").into_iter().filter(gros).collect();
    assert_eq!(paquets.len(), 6);
    (essai, contenus, paquets)
}

fn casser(f: &Path) {
    let mut octets = fs::read(f).unwrap();
    octets.iter_mut().step_by(1000).for_each(|o| *o ^= 1);
    fs::write(f, octets).unwrap();
}

/// Trois paquets par nuit.
const TROIS: u64 = 28_000;

/// Cinq paquets perdus pour toujours, un que l'autre disque rend : il a son tour, quelle que
/// soit sa place, et les perdus sont tous dits chaque nuit une fois vus.
#[test]
fn lost_packs_never_hide_a_repairable_one() {
    let (modele, contenus, paquets) = six();
    paquets.iter().for_each(|f| casser(f));
    let suspects: BTreeSet<_> = paquets.iter().map(|f| nom(f)).collect();
    for c in &contenus {
        let essai = Essai::new();
        cp(&modele.depot(), &essai.depot());
        let mut chercher = |m: &Manque| Ok((m.id == Empreinte::de(c)).then(|| c.clone()));
        let (mut apres, mut repris) = (None, 0);
        for n in 0..3 {
            let mut depot = essai.ouvrir().unwrap();
            let soin = depot.soigner(&suspects, (TROIS, apres), &mut chercher, &mut encore);
            let soin = soin.unwrap();
            (apres, repris) = (soin.vu, repris + soin.repris);
            assert!(soin.reste && soin.vu.is_some(), "{soin:?}");
            let blocs = soin.restent.iter().map(|a| a.blocs.len()).sum::<usize>();
            assert!(blocs >= 2 && (n == 0 || blocs == 5), "{n} : {soin:?}");
        }
        assert_eq!(repris, 1);
        let mut depot = essai.ouvrir().unwrap();
        assert!(depot.prendre(&Empreinte::de(c)).unwrap() == *c);
        // Tout regardé d'un coup : plus rien à reprendre, et les mêmes perdus.
        let soin = depot.soigner(
            &BTreeSet::new(),
            (GIO, apres),
            &mut |_| Ok(None),
            &mut encore,
        );
        let soin = soin.unwrap();
        assert_eq!(
            (soin.reste, soin.vu, soin.restent[0].blocs.len()),
            (false, None, 5)
        );
    }
}

/// Une nuit écourtée lit ce qu'elle a annoncé, et n'oublie pas ceux qu'elle n'a pas vus.
#[test]
fn short_night_reads_its_share_and_forgets_nothing() {
    let (essai, _, paquets) = six();
    paquets.iter().for_each(|f| casser(f));
    let tous = paquets.iter().map(|f| nom(f)).collect();
    let support = Arc::new(Faux::new(&essai.depot()));
    let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
    let soin = |depot: &mut Depot, suspects: &BTreeSet<_>, max| {
        let r = depot.soigner(suspects, (max, None), &mut |_| Ok(None), &mut encore);
        r.unwrap()
    };
    let tout = soin(&mut depot, &tous, GIO);
    assert_eq!((tout.paquets, tout.reste), (6, false));
    support.lus();
    let peu = soin(&mut depot, &BTreeSet::new(), 10_000);
    assert_eq!((peu.paquets, peu.reste), (1, true));
    // Un paquet, lu deux fois : la première a pu être une panne passagère.
    let (_, octets) = support.lus();
    assert!(octets < 40_000, "{octets}");
    drop(depot);
    let mut depot = essai.ouvrir().unwrap();
    assert_eq!(soin(&mut depot, &BTreeSet::new(), GIO).paquets, 6);
}

/// Ce qui est remis en une nuit a sa limite, même si le paquet abîmé était tout petit.
#[test]
fn what_is_put_back_has_its_limit() {
    let essai = Essai::new();
    let v = volume(&essai);
    let texte = |n: usize| format!("ligne {n}\n").repeat(10_000).into_bytes();
    let contenus: BTreeMap<_, _> = (0..10)
        .map(|n| (Empreinte::de(&texte(n)), texte(n)))
        .collect();
    for n in 0..10 {
        fs::write(v.join(format!("f{n}")), texte(n)).unwrap();
    }
    copier(&mut essai.creer(), &v, &choix(&[], &[])).unwrap();
    let mut chercher = |m: &Manque| Ok(contenus.get(&m.id).cloned());
    let mut data = essai.fichiers("data");
    data.sort_by_key(|f| fs::metadata(f).unwrap().len());
    let abime = data.pop().unwrap();
    // Et de même si le paquet est coupé juste au bout : tout s'y lit encore.
    for coupe in [false, true] {
        let ici = Essai::new();
        cp(&essai.depot(), &ici.depot());
        let f = ici.depot().join(abime.strip_prefix(essai.depot()).unwrap());
        let mut o = fs::read(&f).unwrap();
        match coupe {
            true => drop(o.pop()),
            false => o.iter_mut().step_by(20).for_each(|o| *o ^= 1),
        }
        fs::write(&f, o).unwrap();
        let suspects = BTreeSet::from([nom(&abime)]);
        let mut depot = ici.ouvrir().unwrap();
        let mut repris = 0;
        for nuit in 0.. {
            let soin = depot.soigner(&suspects, (250_000, None), &mut chercher, &mut encore);
            let soin = soin.unwrap();
            assert!(
                soin.octets <= 250_000 && soin.repris > 0,
                "{coupe} : {soin:?}"
            );
            repris += soin.repris;
            if !soin.reste {
                break;
            }
            assert!(nuit < 9);
        }
        assert_eq!(repris, 10);
    }
}

/// Le disque écrit de travers ce qui répare : ce n'est pas dit réparé.
#[test]
fn a_repair_written_wrong_is_not_a_repair() {
    let (essai, contenus, paquets) = six();
    casser(&paquets[0]);
    let support = Arc::new(Faux::new(&essai.depot()));
    let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
    let mut chercher = |m: &Manque| {
        let bon = contenus.iter().find(|c| Empreinte::de(c) == m.id);
        Ok(bon.cloned())
    };
    support.ment.store(true, Ordering::SeqCst);
    let suspects = BTreeSet::from([nom(&paquets[0])]);
    let r = depot.soigner(&suspects, (GIO, None), &mut chercher, &mut encore);
    assert!(matches!(r, Err(CoffreError::Altere(_))), "{r:?}");
}

/// Un ménage a déplacé des paquets depuis que ce dépôt est ouvert : rien ne manque.
#[test]
fn packs_moved_by_a_cleanup_are_not_missing() {
    let (essai, _, paquets) = six();
    casser(&paquets[0]);
    let mut ancien = essai.ouvrir().unwrap();
    let autre = contenu_de_six(&essai);
    let mut depot = essai.ouvrir().unwrap();
    let suspects = BTreeSet::from([nom(&paquets[0])]);
    let mut chercher = |m: &Manque| Ok(autre.get(&m.id).cloned());
    depot
        .soigner(&suspects, (GIO, None), &mut chercher, &mut encore)
        .unwrap();
    menage(&mut depot);
    assert!(!paquets[0].exists());
    drop(depot);
    let soin = ancien.soigner(
        &BTreeSet::new(),
        (GIO, None),
        &mut |_| panic!(),
        &mut encore,
    );
    assert_eq!(soin.unwrap(), Soin::default());
}

fn contenu_de_six(essai: &Essai) -> BTreeMap<Empreinte, Vec<u8>> {
    let lire = |n| fs::read(essai.0.join(format!("volume/f{n}"))).unwrap();
    (0..6).map(|n| (Empreinte::de(&lire(n)), lire(n))).collect()
}

/// Un fichier que le disque refuse pour toujours n'arrête ni la relecture, ni la réparation
/// des autres.
#[test]
fn one_refused_file_does_not_stop_the_others() {
    let (essai, _, paquets) = six();
    let autre = contenu_de_six(&essai);
    for e in [Errno::UCLEAN, Errno::BADMSG, Errno::IO, Errno::ACCESS] {
        let ici = Essai::new();
        cp(&essai.depot(), &ici.depot());
        let la = |f: &Path| ici.depot().join(f.strip_prefix(essai.depot()).unwrap());
        casser(&la(&paquets[5]));
        let support = Arc::new(Faux::new(&ici.depot()));
        let mut relu = Relu::default();
        nuit(&*support, &mut relu, 1);
        support.relus();
        support.refuser(&la(&paquets[0]), e, usize::MAX);
        nuit(&*support, &mut relu, 100);
        let total = ["data", "index", "snapshots", "keys"].map(|d| ici.fichiers(d).len());
        let lus: BTreeSet<_> = support.relus().into_iter().collect();
        assert_eq!(lus.len(), total.iter().sum::<usize>() - 1, "{e}");
        assert_eq!(relu.abimes.len(), 2, "{e} : {:?}", relu.abimes);
        let mut depot = Depot::ouvrir(support, MOT_DE_PASSE).unwrap();
        let mut chercher = |m: &Manque| Ok(autre.get(&m.id).cloned());
        let suspects = paquets.iter().map(|f| nom(f)).collect();
        let soin = depot.soigner(&suspects, (GIO, None), &mut chercher, &mut encore);
        let soin = soin.unwrap();
        // Une erreur qui n'est pas du disque ne dit pas que le contenu est perdu.
        let droits = e == Errno::ACCESS;
        assert_eq!(
            (soin.repris, soin.reste),
            (2 - u64::from(droits), droits),
            "{e}"
        );
        let lus = autre.keys().filter(|id| depot.prendre(id).is_ok()).count();
        assert_eq!(lus, 6 - usize::from(droits), "{e}");
    }
}

/// Une panne qui passe n'est pas un fichier abîmé, et un disque muet non plus.
#[test]
fn passing_errors_are_not_damage() {
    let (essai, _, paquets) = six();
    let support = Arc::new(Faux::new(&essai.depot()));
    let mut relu = Relu::default();
    nuit(&*support, &mut relu, 1);
    for f in &paquets {
        support.refuser(f, Errno::IO, 1);
    }
    nuit(&*support, &mut relu, 100);
    assert!(relu.abimes.is_empty(), "{:?}", relu.abimes);
    let suspects: BTreeSet<_> = paquets.iter().map(|f| nom(f)).collect();
    let mut depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
    for f in &paquets {
        support.refuser(f, Errno::IO, 1);
    }
    let r = depot.soigner(&suspects, (GIO, None), &mut |_| panic!(), &mut encore);
    assert_eq!(r.unwrap(), Soin::default());
    // Muet pendant tout le soin : une erreur, et rien n'est noté perdu.
    for f in essai.fichiers("data") {
        support.refuser(&f, Errno::IO, usize::MAX);
    }
    let r = depot.soigner(&suspects, (GIO, None), &mut |_| panic!(), &mut encore);
    assert!(r.is_err(), "{r:?}");
    assert!(!essai.depot().join("corbeille").exists());
}

/// Souvent dérangée, la relecture avance quand même : les abîmés connus passent à la fin.
#[test]
fn known_damage_does_not_eat_the_night() {
    let (essai, _, paquets) = six();
    paquets.iter().for_each(|f| casser(f));
    let support = Faux::new(&essai.depot());
    let mut relu = Relu::default();
    nuit(&support, &mut relu, 1);
    nuit(&support, &mut relu, 100);
    assert_eq!(relu.abimes.len(), 6);
    let neuf = paquet(&essai.depot(), 77);
    support.relus();
    for _ in 0..40 {
        let mut pas = 0;
        relire(&support, &mut relu, 200, VITE, &mut |_| {
            pas += 1;
            match pas > 4 {
                true => ControlFlow::Break(()),
                false => encore(),
            }
        })
        .unwrap();
    }
    assert!(support.relus().contains(&neuf));
    assert!(!relu.ronde.due(200));
}

/// Mille petits fichiers épars ne font pas relire tous les paquets.
#[test]
fn sampling_reads_no_more_than_its_share() {
    let essai = Essai::new();
    let v = volume(&essai);
    let texte = hasard(20_000 * 600, 5);
    for (n, c) in texte.chunks(600).enumerate() {
        let d = v.join(format!("d{}", n % 100));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("f{n}")), c).unwrap();
    }
    let id = copier(&mut essai.creer(), &v, &choix(&[], &[])).unwrap().id;
    let support = Arc::new(Faux::new(&essai.depot()));
    let depot = Depot::ouvrir(support.clone(), MOT_DE_PASSE).unwrap();
    for max in [GIO, 3 << 20, 200_000] {
        support.lus();
        let p = depot
            .prelever(&id.to_string(), 3, max, &[], &mut |_, _, _| encore())
            .unwrap();
        let (requetes, octets) = support.lus();
        println!(
            "{max} : {} fichiers, {octets} octets, {requetes} requêtes",
            p.fichiers
        );
        assert!(p.fichiers > 10 && p.differents.is_empty(), "{p:?}");
        // Les listes de dossiers comptent aussi.
        assert!(octets <= max.min(6_000_000), "{max} : {octets}");
        assert!(requetes < 700, "{max} : {requetes}");
    }
}
