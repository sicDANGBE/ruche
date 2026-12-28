//! Dépôt tenu par une autre machine : ce qu'une source piratée ne peut pas faire, et ce
//! qui revient quand même. Le vrai `restic` relit ce qui en sort.

mod commun;
mod volume;

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use commun::{Essai, MOT_DE_PASSE};
use ruche_coffre::distant::{MORCEAU, Reponse, Requete, comprendre, entete, taille_entete};
use ruche_coffre::{
    Avance, Bornes, Calendrier, Depositaire, Depot, Distant, Droit, Empreinte, Recu, Regle, Regles,
    Support, Vue,
};
use volume::{choix, copier, hasard, volume};

const JOUR: u64 = 24 * 3600;
const A_NOUS: &[&str] = &["ruche.cle", "ruche.generation"];

/// La machine qui reçoit.
struct Chez {
    essai: Essai,
    heure: Arc<AtomicU64>,
    jours: Arc<Mutex<Calendrier>>,
    part: u64,
    autres: u64,
    /// Entre deux signes que le disque avance.
    signe: Duration,
}

/// Une visite de la source, et ce que celui qui reçoit en dit à la fin.
struct Visite {
    support: Arc<Distant<UnixStream>>,
    fin: JoinHandle<std::io::Result<Recu>>,
}

impl Visite {
    fn finir(self) -> Recu {
        drop(self.support);
        self.fin.join().unwrap().unwrap()
    }
}

impl Chez {
    fn new() -> Chez {
        let ici = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        Chez {
            essai: Essai::new(),
            heure: Arc::new(AtomicU64::new(ici.as_secs())),
            jours: Arc::default(),
            part: 95,
            autres: 0,
            signe: Duration::from_secs(5),
        }
    }

    fn passer(&self, jours: u64) {
        self.heure.fetch_add(jours * JOUR, SeqCst);
    }

    fn date(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.heure.load(SeqCst))
    }

    fn regles(&self, droit: Droit) -> Regles {
        let (heure, jours) = (self.heure.clone(), self.jours.clone());
        Regles {
            droit,
            remplacables: A_NOUS,
            part: self.part,
            autres: self.autres,
            jours: self.jours.lock().unwrap().clone(),
            garder: Box::new(move |c| *jours.lock().unwrap() = c.clone()),
            vider: true,
            horloge: Arc::new(move || UNIX_EPOCH + Duration::from_secs(heure.load(SeqCst))),
            signe: self.signe,
        }
    }

    fn servir(&self, droit: Droit) -> (UnixStream, JoinHandle<std::io::Result<Recu>>) {
        let (nous, mut lui) = UnixStream::pair().unwrap();
        let depot = self.essai.depot();
        let mut d = Depositaire::ouvrir(&depot, Avance::default(), self.regles(droit)).unwrap();
        (nous, std::thread::spawn(move || d.servir(&mut lui)))
    }

    fn visite(&self, droit: Droit) -> Visite {
        let (canal, fin) = self.servir(droit);
        let fige = matches!(droit, Droit::Avant(_));
        let support = Distant::new(canal, Avance::default(), Duration::from_secs(5), fige);
        Visite {
            support: Arc::new(support),
            fin,
        }
    }

    /// Copie le volume, comme une source honnête. Rend l'instantané.
    fn copier(&self, volume: &Path) -> Empreinte {
        let v = self.visite(Droit::Copier);
        let mut depot = match Depot::ouvrir(v.support.clone(), MOT_DE_PASSE) {
            Ok(d) => d,
            Err(_) => Depot::creer(v.support.clone(), MOT_DE_PASSE).unwrap(),
        };
        let i = copier(&mut depot, volume, &choix(&[], &[])).unwrap();
        drop(depot);
        v.finir();
        i.id
    }

    /// Tout ce que la source peut nommer.
    fn noms(&self) -> Vec<String> {
        let mut noms = vec!["config".to_owned(), "ruche.cle".into()];
        for d in ["keys", "data", "index", "snapshots"] {
            let f = self.essai.fichiers(d).into_iter();
            noms.extend(f.map(|p| {
                let court = p.strip_prefix(self.essai.depot()).unwrap();
                court.to_str().unwrap().to_owned()
            }));
        }
        noms
    }

    fn la(&self, nom: &str) -> bool {
        self.essai.depot().join(nom).exists()
    }
}

fn un_volume(essai: &Essai) -> PathBuf {
    let v = volume(essai);
    fs::write(v.join("gros"), hasard(20_000_000, 7)).unwrap();
    fs::write(v.join("page"), "bonjour").unwrap();
    v
}

/// `restic`, et nous, relisons tout ce dépôt, et y trouvons cette copie.
fn relu(essai: &Essai, copie: &Empreinte) {
    let dit = |args: &[&str]| String::from_utf8(essai.restic_ok(args)).unwrap();
    assert!(dit(&["check", "--read-data"]).contains("no errors were found"));
    assert!(dit(&["snapshots", "--json"]).contains(&copie.to_string()));
    let copies = essai.ouvrir().unwrap().instantanes().unwrap();
    assert!(copies.instantanes.iter().any(|i| i.id == *copie));
}

/// Le dépôt d'avant cette date, rendu dans un dossier neuf.
fn rendre(chez: &Chez, avant: Option<SystemTime>, vers: &str) -> Essai {
    let vers = Essai(chez.essai.0.join(vers));
    fs::create_dir_all(vers.depot()).unwrap();
    let d = chez.essai.support();
    let vue = Vue::new(&d, avant, A_NOUS, &mut || Ok(())).unwrap();
    assert!(!vue.vide());
    vue.rendre(&d, &vers.depot(), &mut |_| ()).unwrap();
    vers
}

#[test]
fn restic_reads_what_arrived() {
    let chez = Chez::new();
    let v = un_volume(&chez.essai);
    let premier = chez.copier(&v);
    fs::write(v.join("page"), "rebonjour").unwrap();
    chez.passer(1);
    let second = chez.copier(&v);
    assert_ne!(premier, second);
    relu(&chez.essai, &second);
    assert!(chez.essai.fichiers("locks").is_empty());
}

/// La source efface tout, dépose des parasites, bloque le dépôt et change `ruche.cle` :
/// la vue d'avant se restaure, 30 jours durant.
#[test]
fn hacked_source_cannot_erase() {
    let chez = Chez::new();
    let v = un_volume(&chez.essai);
    let bonne = chez.copier(&v);
    let visite = chez.visite(Droit::Copier);
    visite.support.ecrire("ruche.cle", b"la bonne").unwrap();
    visite.finir();
    chez.passer(1);
    let avant = chez.date();
    chez.heure.fetch_add(60, SeqCst);

    let visite = chez.visite(Droit::Copier);
    let s = &visite.support;
    let noms = chez.noms();
    for nom in &noms {
        let _ = s.effacer(nom);
    }
    for nom in noms.iter().filter(|n| n.contains('/')) {
        assert_eq!(chez.la(nom), nom.starts_with("keys/"), "{nom}");
    }
    assert!(chez.la("config") && chez.la("ruche.cle"));
    for faux in ["", "encore "] {
        s.ecrire("ruche.cle", format!("{faux}fausse").as_bytes())
            .unwrap();
    }
    for dossier in ["index", "snapshots", "locks"] {
        for n in 0..3u8 {
            let octets = [n; 100];
            let nom = format!("{dossier}/{}", Empreinte::de(&octets));
            s.ecrire(&nom, &octets).unwrap();
        }
    }
    // La corbeille ne se vide pas d'ici, ne se voit pas, et ne se lit pas.
    let jour = &fs::read_dir(chez.essai.depot().join("corbeille"))
        .unwrap()
        .next();
    let jour = jour.as_ref().unwrap().as_ref().unwrap().file_name();
    let jetee = format!("corbeille/{}/snapshots/{bonne}", jour.to_str().unwrap());
    assert!(chez.la(&jetee));
    assert!(s.effacer(&jetee).is_err() && s.lire_tout(&jetee, 1000).is_err());
    for q in [Requete::Jeter(jetee.clone()), Requete::Date(jetee.clone())] {
        assert_eq!(brut(&chez, &q), Some("Interdit".into()), "{q:?}");
    }
    s.effacer_vides("corbeille").unwrap();
    assert_eq!(s.lister("corbeille").unwrap(), []);
    visite.finir();

    // Aujourd'hui, le dépôt ne sert plus à rien.
    let visite = chez.visite(Droit::Lire);
    assert!(Depot::ouvrir(visite.support.clone(), MOT_DE_PASSE).is_err());
    visite.finir();
    // Celui d'avant se lit, d'ici comme de là-bas, 30 jours plus tard encore.
    for tour in 0..30 {
        chez.passer(1);
        chez.visite(Droit::Copier).finir();
        assert!(chez.la(&jetee), "{tour}");
    }
    let visite = chez.visite(Droit::Avant(avant));
    let mut depot = Depot::ouvrir(visite.support.clone(), MOT_DE_PASSE).unwrap();
    depot.verrouiller().unwrap();
    let copies = depot.instantanes().unwrap();
    assert_eq!((copies.instantanes.len(), copies.abimes.len()), (1, 0));
    depot
        .verifier(&bonne.to_string(), &mut |_, _| {
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    assert_eq!(
        visite.support.lire_tout("ruche.cle", 100).unwrap(),
        b"la bonne"
    );
    let e = visite.support.ecrire("ruche.cle", b"x").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::PermissionDenied);
    drop(depot);
    visite.finir();
    let rendu = rendre(&chez, Some(avant), "rendu");
    relu(&rendu, &bonne);
    assert_eq!(
        fs::read(rendu.depot().join("ruche.cle")).unwrap(),
        b"la bonne"
    );

    // Puis la corbeille se vide, à son horloge à elle.
    chez.passer(2);
    let fin = chez.visite(Droit::Copier).finir();
    assert!(!chez.la(&jetee) && fin.rendus > 20_000_000, "{fin:?}");
}

/// Envoie une demande telle quelle, et rend le motif du refus.
fn brut(chez: &Chez, q: &Requete) -> Option<String> {
    let (mut canal, fin) = chez.servir(Droit::Copier);
    canal.write_all(&entete(q).unwrap()).unwrap();
    canal.write_all(&vec![7; q.suite() as usize]).unwrap();
    let r: Reponse = recevoir(&mut canal);
    drop(canal);
    fin.join().unwrap().unwrap();
    match r {
        Reponse::Refus(motif, _) => Some(format!("{motif:?}")),
        _ => None,
    }
}

fn recevoir<T: serde::de::DeserializeOwned>(canal: &mut impl Read) -> T {
    let mut t = [0; 4];
    canal.read_exact(&mut t).unwrap();
    let mut json = vec![0; taille_entete(t).unwrap()];
    canal.read_exact(&mut json).unwrap();
    comprendre(&json).unwrap()
}

fn morceau(canal: &mut impl Read) -> Vec<u8> {
    let mut t = [0; 4];
    canal.read_exact(&mut t).unwrap();
    let mut m = vec![0; u32::from_be_bytes(t) as usize];
    canal.read_exact(&mut m).unwrap();
    m
}

#[test]
fn overwrite_is_refused() {
    let chez = Chez::new();
    let v = un_volume(&chez.essai);
    chez.copier(&v);
    let avant: Vec<_> = chez
        .noms()
        .into_iter()
        .filter(|n| n != "ruche.cle")
        .collect();
    let lire = |n: &String| fs::read(chez.essai.depot().join(n)).unwrap();
    let contenus: Vec<_> = avant.iter().map(lire).collect();
    let visite = chez.visite(Droit::Copier);
    for nom in &avant {
        let _ = visite.support.ecrire(nom, b"ecrase");
        let _ = visite.support.ecrire_neuf(nom, b"ecrase");
        let _ = visite.support.deplacer("ruche.cle", nom);
    }
    let e = visite.support.ecrire("config", b"ecrase").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    // Même celui d'un vrai dépôt.
    let autre = Essai::new();
    autre.creer();
    let config = fs::read(autre.depot().join("config")).unwrap();
    assert!(visite.support.ecrire("config", &config).is_err());
    // Le même contenu : notre écriture, dont la réponse s'était perdue.
    visite.support.ecrire_neuf("config", &contenus[0]).unwrap();
    visite.finir();
    assert!(avant.iter().map(lire).collect::<Vec<_>>() == contenus);
}

#[test]
fn receiver_checks_each_name_against_its_hash() {
    let chez = Chez::new();
    let visite = chez.visite(Droit::Copier);
    let bon = Empreinte::de(b"contenu").to_string();
    for dossier in [
        format!("data/{}", &bon[..2]),
        "index".into(),
        "snapshots".into(),
    ] {
        let nom = format!("{dossier}/{bon}");
        let e = visite.support.ecrire(&nom, b"autre").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidData, "{nom}");
        assert!(!chez.la(&nom));
        visite.support.ecrire(&nom, b"contenu").unwrap();
        assert!(chez.la(&nom));
    }
    let ailleurs = format!("data/zz/{bon}");
    for nom in [
        "../dehors",
        "/etc/passwd",
        "data/../../dehors",
        "tmp/x",
        "corbeille/2020-01-01/config",
        "corbeille/.recu",
        "autre",
        "index/court",
        "ruche.cle/x",
        &ailleurs,
    ] {
        let e = visite.support.ecrire(nom, b"contenu").unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{nom}");
    }
    visite.finir();
    // Rien ne reste d'un envoi refusé, ni d'un envoi coupé.
    let (mut canal, fin) = chez.servir(Droit::Copier);
    let q = Requete::Deposer {
        nom: format!("snapshots/{}", Empreinte::de(&[1; 100_000])),
        octets: 100_000,
    };
    canal.write_all(&entete(&q).unwrap()).unwrap();
    canal.write_all(&[1; 50_000]).unwrap();
    drop(canal);
    assert!(fin.join().unwrap().is_err());
    assert_eq!(chez.essai.fichiers("snapshots").len(), 1);
    assert!(chez.essai.fichiers("tmp").is_empty());
}

/// Un disque de 64 Mio : la source n'en prend que sa part, en gros fichiers comme en
/// petits, et en laisse toujours un peu.
#[test]
fn receiver_keeps_5_percent_free() {
    let essai = Essai::new();
    let mut chez = Chez::new();
    let ici = essai.0.join("petit");
    let _monte = volume::Monte::new(&["-t", "tmpfs", "-o", "size=64m", "essai"], &ici);
    chez.essai = Essai(ici.join("chez"));
    fs::create_dir_all(chez.essai.depot()).unwrap();
    let libre = || {
        let s = rustix::fs::statvfs(&ici).unwrap();
        s.f_bavail * 100 / s.f_blocks
    };
    let remplir = |chez: &Chez, taille: usize| {
        let v = chez.visite(Droit::Copier);
        let mut n = 0u64;
        let e = loop {
            let octets = hasard(taille, n + 1);
            let nom = format!("snapshots/{}", Empreinte::de(&octets));
            match v.support.ecrire(&nom, &octets) {
                Ok(()) => n += 1,
                Err(e) => break e,
            }
        };
        assert_eq!(e.kind(), ErrorKind::StorageFull);
        let place = v.support.place().unwrap();
        v.finir();
        (n, place, e.to_string())
    };
    chez.part = 25;
    let (n, (reste, total), dit) = remplir(&chez, 1 << 20);
    assert!(
        n == 15 && reste < 1 << 20 && total == 64 << 20,
        "{n} {reste}"
    );
    assert!(dit.contains("25 %"), "{dit}");
    // Ses autres dépôts comptent aussi.
    chez.part = 50;
    chez.autres = 10 << 20;
    assert_eq!(remplir(&chez, 1 << 20).0, 21, "15 déjà là, 10 ailleurs");
    // De tout petits fichiers ne passent pas à travers.
    chez.autres = 0;
    let (n, ..) = remplir(&chez, 10);
    assert!((700..=704).contains(&n), "{n}");
    // Seule, elle n'a pas tout non plus.
    fs::remove_dir_all(chez.essai.depot().join("snapshots")).unwrap();
    chez.part = 100;
    remplir(&chez, 1 << 20);
    assert!((5..8).contains(&libre()), "{}", libre());
    // Plein, le ménage passe encore : verrou, puis corbeille.
    let v = chez.visite(Droit::Copier);
    let verrou = format!("locks/{}", Empreinte::de(b"verrou"));
    v.support.ecrire(&verrou, b"verrou").unwrap();
    for (nom, _) in v.support.lister("snapshots").unwrap() {
        v.support.effacer(&format!("snapshots/{nom}")).unwrap();
    }
    v.finir();
}

/// Les verrous : effacés pour de bon, en petit nombre, et un jour au plus.
#[test]
fn locks_are_few_and_short_lived() {
    let chez = Chez::new();
    let verrou = |n: u32| {
        let o = n.to_be_bytes();
        (format!("locks/{}", Empreinte::de(&o)), o)
    };
    // Qui ne vient que lire en pose aussi, et rien d'autre.
    let v = chez.visite(Droit::Lire);
    for n in 0..64 {
        let (nom, o) = verrou(n);
        v.support.ecrire(&nom, &o).unwrap();
    }
    assert!(v.support.ecrire(&verrou(64).0, &verrou(64).1).is_err());
    v.support.effacer(&verrou(0).0).unwrap();
    let nom = format!("index/{}", Empreinte::de(b"x"));
    assert!(v.support.ecrire(&nom, b"x").is_err());
    v.finir();
    assert!(chez.essai.fichiers("corbeille").is_empty());
    chez.passer(2);
    chez.visite(Droit::Copier).finir();
    assert!(chez.essai.fichiers("locks").is_empty());
}

/// Listes d'abîmés et verrous comptent dans la part, et les vieux restes s'en vont.
#[test]
fn small_notes_count_in_the_share() {
    let mut chez = Chez::new();
    let liste = |n: u8| {
        let o = vec![n; 8 << 20];
        (format!("corbeille/.abimes/{}", Empreinte::de(&o)), o)
    };
    chez.part = 0;
    let v = chez.visite(Droit::Copier);
    for n in 0..3 {
        let e = v.support.ecrire(&liste(n).0, &liste(n).1).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::StorageFull);
    }
    // Sans verrou, le ménage d'un dépôt plein ne rendrait rien. Mais pas sans fin.
    let mut n = 0u8;
    let e = loop {
        let o = vec![n; 60 << 10];
        let nom = format!("locks/{}", Empreinte::de(&o));
        match v.support.ecrire(&nom, &o) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
    };
    assert!(e.kind() == ErrorKind::StorageFull && n == 17, "{n} : {e}");
    v.finir();

    chez.part = 95;
    for n in 0..3 {
        let v = chez.visite(Droit::Copier);
        v.support.ecrire(&liste(n).0, &liste(n).1).unwrap();
        v.finir();
        chez.heure.fetch_add(60, SeqCst);
    }
    chez.passer(2);
    chez.visite(Droit::Copier).finir();
    assert!(chez.la(&liste(2).0), "le ménage relit la dernière");
    assert!(!chez.la(&liste(0).0) && !chez.la(&liste(1).0));
    assert!(chez.essai.fichiers("locks").is_empty());
}

/// Un lien coupé juste après l'annonce, ou au milieu : rien n'est visible, quel que soit
/// le fichier, et le même envoi passe ensuite.
#[test]
fn a_cut_file_is_never_visible() {
    let octets = hasard(50_000, 3);
    let e = Empreinte::de(&octets).to_string();
    let noms = [
        "config".to_owned(),
        "ruche.cle".into(),
        "ruche.generation".into(),
        format!("keys/{e}"),
        format!("data/{}/{e}", &e[..2]),
        format!("index/{e}"),
        format!("snapshots/{e}"),
        format!("locks/{e}"),
        format!("corbeille/.abimes/{e}"),
    ];
    let chez = Chez::new();
    for nom in &noms {
        for arrive in [0, 20_000, 49_999] {
            let (mut canal, fin) = chez.servir(Droit::Copier);
            let q = Requete::Deposer {
                nom: nom.clone(),
                octets: octets.len() as u64,
            };
            canal.write_all(&entete(&q).unwrap()).unwrap();
            canal.write_all(&octets[..arrive]).unwrap();
            drop(canal);
            assert!(fin.join().unwrap().is_err());
            assert!(!chez.la(nom), "{nom}, {arrive}");
        }
        let v = chez.visite(Droit::Copier);
        v.support.ecrire(nom, &octets).unwrap();
        v.finir();
        assert_eq!(fs::read(chez.essai.depot().join(nom)).unwrap(), octets);
    }
    // Celui qui change garde sa version entière.
    let (mut canal, fin) = chez.servir(Droit::Copier);
    let q = Requete::Deposer {
        nom: "ruche.generation".into(),
        octets: 2,
    };
    canal.write_all(&entete(&q).unwrap()).unwrap();
    drop(canal);
    assert!(fin.join().unwrap().is_err());
    let reste = fs::read(chez.essai.depot().join("ruche.generation")).unwrap();
    assert_eq!(reste, octets);
}

/// Tout relire pour la vue d'avant, ou pour compter, est parfois long : la source le sait.
#[test]
fn long_work_gives_signs_of_life() {
    let mut chez = Chez::new();
    chez.signe = Duration::ZERO;
    let v = un_volume(&chez.essai);
    let copie = chez.copier(&v);
    chez.heure.fetch_add(60, SeqCst);
    let (mut canal, fin) = chez.servir(Droit::Avant(chez.date()));
    let q = Requete::Lister("snapshots".into());
    canal.write_all(&entete(&q).unwrap()).unwrap();
    let premiere: Reponse = recevoir(&mut canal);
    assert_eq!(premiere, Reponse::Attends);
    drop(canal);
    let _ = fin.join();
    let v = chez.visite(Droit::Avant(chez.date()));
    let depot = Depot::ouvrir(v.support.clone(), MOT_DE_PASSE).unwrap();
    assert_eq!(depot.instantanes().unwrap().instantanes[0].id, copie);
    drop(depot);
    v.finir();
}

/// Jeter puis renvoyer ne rajeunit pas un fichier : la vue d'avant l'a toujours.
#[test]
fn sending_again_does_not_change_the_arrival() {
    let chez = Chez::new();
    let nom = format!("snapshots/{}", Empreinte::de(b"copie"));
    let v = chez.visite(Droit::Copier);
    v.support.ecrire(&nom, b"copie").unwrap();
    let arrive = v.support.date(&nom).unwrap();
    v.finir();
    chez.passer(3);
    let v = chez.visite(Droit::Copier);
    v.support.effacer(&nom).unwrap();
    assert!(!chez.la(&nom));
    v.support.ecrire(&nom, b"copie").unwrap();
    assert_eq!(v.support.date(&nom).unwrap(), arrive);
    // Le ménage de la source peut aussi revenir sur ce qu'il a jeté.
    v.support
        .deplacer(&nom, &format!("corbeille/2026-01-01/{nom}"))
        .unwrap();
    assert!(!chez.la(&nom));
    v.support
        .deplacer(&format!("corbeille/2026-01-01/{nom}"), &nom)
        .unwrap();
    assert!(chez.la(&nom));
    v.finir();
}

/// L'horloge de celui qui reçoit saute de quatre ans : rien n'est vidé.
#[test]
fn a_clock_jump_empties_nothing() {
    let chez = Chez::new();
    let nom = format!("snapshots/{}", Empreinte::de(b"copie"));
    let v = chez.visite(Droit::Copier);
    v.support.ecrire(&nom, b"copie").unwrap();
    v.support.effacer(&nom).unwrap();
    v.finir();
    let bon = chez.heure.load(SeqCst);
    chez.passer(4 * 365);
    for _ in 0..3 {
        let v = chez.visite(Droit::Copier);
        let autre = format!("index/{}", Empreinte::de(b"index"));
        v.support.ecrire(&autre, b"index").unwrap();
        v.support.effacer(&autre).unwrap();
        v.finir();
    }
    chez.heure.store(bon + JOUR, SeqCst);
    chez.visite(Droit::Copier).finir();
    assert_eq!(chez.essai.fichiers("corbeille").len(), 2);
}

/// Ménage demandé par la source, dont l'horloge avance de `jours`.
fn menage(chez: &Chez, jours: u32) -> ruche_coffre::Bilan {
    let visite = chez.visite(Droit::Copier);
    let mut depot = Depot::ouvrir(visite.support.clone(), MOT_DE_PASSE).unwrap();
    let mut regle = Regle::new("dsm01");
    (regle.jours, regle.semaines, regle.mois) = (1, 1, 1);
    let maintenant = SystemTime::now() + jours * Duration::from_secs(JOUR);
    let tri = depot.a_garder(regle, maintenant).unwrap();
    let bornes = Bornes {
        temps: Duration::from_secs(600),
        recrits: 0,
    };
    let compte = &mut Calendrier::default();
    let continuer = &mut || std::ops::ControlFlow::Continue(());
    let bilan = depot.menage(&tri, bornes, (compte, &mut |_| ()), continuer);
    drop(depot);
    visite.finir();
    bilan.unwrap()
}

/// Le ménage de la source range chez l'autre et ne vide rien, même si son horloge a des
/// années d'avance.
#[test]
fn source_clock_does_not_matter() {
    let chez = Chez::new();
    let v = un_volume(&chez.essai);
    let ancienne = chez.copier(&v);
    fs::write(v.join("gros"), hasard(20_000_000, 8)).unwrap();
    let derniere = chez.copier(&v);
    assert_eq!(menage(&chez, 400).retires.len(), 1);
    assert_eq!(menage(&chez, 4000).vides, 0);
    assert!(!chez.la(&format!("snapshots/{ancienne}")));
    chez.passer(1);
    relu(&chez.essai, &derniere);
    relu(&rendre(&chez, Some(chez.date()), "tout"), &ancienne);
    relu(&rendre(&chez, None, "aujourdhui"), &derniere);
}

/// Rien de lisible chez celui qui reçoit : ni nom, ni contenu, ni service.
#[test]
fn receiver_learns_only_sizes_and_dates() {
    let chez = Chez::new();
    let v = un_volume(&chez.essai);
    fs::write(
        v.join("tres-secret.txt"),
        "mot de passe : 1234 ".repeat(1000),
    )
    .unwrap();
    chez.copier(&v);
    let mut vus = 0;
    for f in chez.essai.fichiers("") {
        let octets = fs::read(&f).unwrap();
        for mot in ["tres-secret", "passe : 1234", "essai/web", "dsm01"] {
            assert!(
                !octets.windows(mot.len()).any(|w| w == mot.as_bytes()),
                "{mot}"
            );
            assert!(!f.to_str().unwrap().contains(mot));
        }
        vus += 1;
    }
    assert!(vus > 4);
}

/// Le lien se coupe : ce qui est arrivé n'est pas renvoyé, et rien n'est dit fait à tort.
#[test]
fn cut_link_resumes_without_resending() {
    let chez = Chez::new();
    let (nous, source) = UnixStream::pair().unwrap();
    let envoyes = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let (vus, regles) = (envoyes.clone(), chez.regles(Droit::Copier));
    let depot = chez.essai.depot();
    // Porte les octets comme un démon : une demande sur trois n'arrive pas, une réponse sur
    // trois se perd, et des contenus lus s'arrêtent au milieu.
    std::thread::spawn(move || {
        let mut nous = nous;
        let mut d = Depositaire::ouvrir(&depot, Avance::default(), regles).unwrap();
        let (mut lien, mut la_bas) = UnixStream::pair().unwrap();
        std::thread::spawn(move || d.servir(&mut la_bas));
        let (mut deposes, mut lus) = (0, 0);
        loop {
            let mut t = [0; 4];
            if nous.read_exact(&mut t).is_err() {
                return;
            }
            let mut json = vec![0; taille_entete(t).unwrap()];
            nous.read_exact(&mut json).unwrap();
            let q: Requete = comprendre(&json).unwrap();
            let mut contenu = vec![0; q.suite() as usize];
            nous.read_exact(&mut contenu).unwrap();
            let depose = matches!(q, Requete::Deposer { .. } | Requete::Jeter(_));
            let (perdue, jamais) = (depose && deposes % 3 == 0, depose && deposes % 3 == 1);
            deposes += usize::from(depose);
            if let Requete::Deposer { nom, .. } = &q {
                vus.lock().unwrap().push((nom.clone(), !jamais));
            }
            let coupe = entete(&Reponse::Coupe("coupé".into())).unwrap();
            if jamais {
                nous.write_all(&coupe).unwrap();
                continue;
            }
            lien.write_all(&entete(&q).unwrap()).unwrap();
            lien.write_all(&contenu).unwrap();
            let r: Reponse = recevoir(&mut lien);
            let mut contenu = vec![];
            while (contenu.len() as u64) < r.suite() {
                contenu.extend(morceau(&mut lien));
            }
            if perdue {
                nous.write_all(&coupe).unwrap();
                continue;
            }
            nous.write_all(&entete(&r).unwrap()).unwrap();
            for m in contenu.chunks(MORCEAU) {
                lus += 1;
                if lus % 301 == 0 {
                    nous.write_all(&[0; 4]).unwrap();
                    break;
                }
                nous.write_all(&(m.len() as u32).to_be_bytes()).unwrap();
                nous.write_all(m).unwrap();
            }
        }
    });
    let patience = Duration::from_secs(20);
    let support = Arc::new(Distant::new(source, Avance::default(), patience, false));
    let v = un_volume(&chez.essai);
    let mut depot = Depot::creer(support.clone(), MOT_DE_PASSE).unwrap();
    let i = copier(&mut depot, &v, &choix(&[], &[])).unwrap();
    depot
        .verifier(&i.id.to_string(), &mut |_, _| {
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
    // Jeter deux fois, faute de réponse, n'est pas une erreur.
    for n in 0..3u8 {
        let nom = format!("index/{}", Empreinte::de(&[n]));
        support.ecrire(&nom, &[n]).unwrap();
        support.effacer(&nom).unwrap();
        assert!(!chez.la(&nom));
    }
    drop((depot, support));
    relu(&chez.essai, &i.id);
    let envoyes = envoyes.lock().unwrap();
    for (n, (nom, arrive)) in envoyes.iter().enumerate() {
        let encore = envoyes[n + 1..].iter().any(|(e, _)| e == nom);
        assert!(!(*arrive && encore) || nom == "config", "{nom} renvoyé");
    }
    assert!(envoyes.iter().any(|(_, arrive)| !arrive));
}

/// Un lien qui ne revient pas finit par une erreur, et la copie n'existe pas.
#[test]
fn a_link_that_never_comes_back_fails() {
    let (mut nous, source) = UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        loop {
            let mut t = [0; 4];
            if nous.read_exact(&mut t).is_err() {
                return;
            }
            let mut json = vec![0; taille_entete(t).unwrap()];
            nous.read_exact(&mut json).unwrap();
            let r = Reponse::Coupe("pc ne répond plus".into());
            nous.write_all(&entete(&r).unwrap()).unwrap();
        }
    });
    let patience = Duration::from_secs(2);
    let d = Distant::new(source, Avance::default(), patience, false);
    let e = d.lister("index").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotConnected);
    assert!(e.to_string().contains("pc ne répond plus"));
}

/// Celui qui reçoit ment sur les tailles : la source ne le croit pas.
#[test]
fn a_hacked_receiver_does_not_fill_the_source() {
    for annonce in [Reponse::Octets(u64::MAX), Reponse::Octets(3), Reponse::Fait] {
        let (mut nous, source) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _: Requete = recevoir(&mut nous);
            let _ = nous.write_all(&entete(&annonce).unwrap());
            let _ = nous.write_all(&[0xff; 4]);
            std::thread::sleep(Duration::from_secs(1));
        });
        let patience = Duration::from_secs(1);
        let d = Distant::new(source, Avance::default(), patience, false);
        let e = d.lire("config", 0, 10).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidData);
    }
}
