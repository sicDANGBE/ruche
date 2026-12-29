use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use rustix::fs::fcntl_getfl;

use super::*;
use crate::keyring::tests::Env;

fn sonde_ici() -> Sonde {
    Box::new(|c, _| {
        Box::pin(async move {
            let f = move || mesurer(&c.dossier, c.depot.as_deref());
            tokio::task::spawn_blocking(f).await.unwrap()
        })
    })
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn une(ecriture: u64, a: SystemTime) -> Mesure {
    Mesure {
        ecriture: ms(ecriture),
        pire: ms(ecriture),
        lecture: ms(1),
        directe: true,
        libre: Some(1 << 30),
        occupe: Some(1 << 20),
        cle: None,
        generation: None,
        garanties: None,
        a,
    }
}

#[test]
fn write_time_includes_fsync() {
    let f = tempfile::tempfile().unwrap();
    let t = chronometrer_ecriture(&f, |f| {
        std::thread::sleep(ms(30));
        f.sync_data()
    });
    assert!(t.unwrap() >= ms(30));
    assert_eq!(f.metadata().unwrap().len(), 4096);
}

fn dossier(p: &Path) -> OwnedFd {
    rustix::fs::open(p, OFlags::DIRECTORY, Mode::empty()).unwrap()
}

/// Sous `target` : un vrai disque, qui accepte `O_DIRECT`.
fn vrai_disque() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap()
}

fn noms(d: &Path) -> Vec<String> {
    let noms = std::fs::read_dir(d).unwrap().flatten();
    let mut noms: Vec<_> = noms.map(|e| e.file_name().into_string().unwrap()).collect();
    noms.sort();
    noms
}

#[test]
fn read_bypasses_the_cache() {
    let d = vrai_disque();
    std::fs::write(d.path().join("f"), [1u8; 3 * BLOC]).unwrap();
    let ici = dossier(d.path());
    let direct = ouvrir_direct(ici.as_fd(), "f").unwrap();
    assert!(fcntl_getfl(&direct).unwrap().contains(OFlags::DIRECT));
    let lus = lire_au_hasard(|| ouvrir_direct(ici.as_fd(), "f").map(Some));
    assert_eq!(lus.unwrap().unwrap().len(), ESSAIS);
    // Trop court, absent, ou refusé comme par `/proc` : rien de mesuré.
    std::fs::write(d.path().join("court"), "x").unwrap();
    let proc = dossier(Path::new("/proc/self"));
    for (ou, nom) in [(&ici, "court"), (&ici, "absent"), (&proc, "status")] {
        let lus = lire_au_hasard(|| ouvrir_direct(ou.as_fd(), nom).map(Some));
        assert_eq!(lus.unwrap(), None, "{nom}");
    }
}

/// Le fichier lu grandit peu à peu, jusqu'à sa taille, et seulement s'il reste
/// de la place.
#[test]
fn read_file_is_kept_bounded_and_needs_room() {
    let d = vrai_disque();
    let ici = dossier(d.path());
    let taille = || std::fs::metadata(d.path().join(LECTURE)).map_or(0, |m| m.len());
    grandir(ici.as_fd(), ASSEZ - 1).unwrap();
    assert!(noms(d.path()).is_empty());
    grandir(ici.as_fd(), ASSEZ).unwrap();
    let un = taille();
    assert!((1..=PAS).contains(&un), "{un}");
    for _ in 0..200 {
        grandir(ici.as_fd(), ASSEZ).unwrap();
    }
    assert_eq!(taille(), 64 << 20);
}

#[test]
fn measure_leaves_nothing_but_the_file_it_reads() {
    let d = vrai_disque();
    // Reste d'une mesure tuée.
    std::fs::write(d.path().join(ESSAI), "reste").unwrap();
    let m = mesurer(d.path(), None).unwrap();
    assert!(m.ecriture > Duration::ZERO && m.libre.unwrap() > 0);
    assert!(m.pire >= m.ecriture);
    let garde: &[&str] = match m.libre.unwrap() > 2 * ASSEZ {
        true => &[LECTURE],
        false => &[],
    };
    assert_eq!(noms(d.path()), garde);
    assert_eq!(m.directe, !garde.is_empty());
}

/// Dans un dépôt, ce sont les paquets anciens qui sont lus : aucun fichier de
/// plus. Un paquet tout juste écrit est peut-être encore en mémoire.
#[test]
fn old_packs_are_read_in_a_repository() {
    let d = vrai_disque();
    let depot = d.path().join("machine-1-1");
    std::fs::create_dir_all(depot.join("data/ab")).unwrap();
    std::fs::create_dir_all(depot.join("data/cd")).unwrap();
    std::fs::write(depot.join("config"), "x").unwrap();
    let mesurer = || mesurer(d.path(), Some("machine-1-1")).unwrap();
    assert!(!mesurer().directe, "aucun paquet");
    let paquet = depot.join("data/ab/abab");
    std::fs::write(&paquet, vec![7u8; 5 * BLOC + 12]).unwrap();
    assert!(!mesurer().directe, "trop récent");
    let f = File::options().write(true).open(&paquet).unwrap();
    f.set_modified(SystemTime::now() - 2 * ANCIEN).unwrap();
    assert!(mesurer().directe);
    assert_eq!(noms(&depot), ["config", "data"]);
}

#[test]
fn never_writes_on_an_absent_disk() {
    let d = tempfile::tempdir().unwrap();
    let e = mesurer(d.path(), Some("machine-1-1")).unwrap_err();
    assert!(e.contains("pas monté"), "{e}");
    std::fs::create_dir(d.path().join("machine-1-1")).unwrap();
    mesurer(d.path(), Some("machine-1-1")).unwrap_err();
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    std::fs::write(d.path().join("machine-1-1/config"), "x").unwrap();
    std::fs::write(d.path().join("machine-1-1/ruche.cle"), "cle").unwrap();
    let m = mesurer(d.path(), Some("machine-1-1")).unwrap();
    assert_eq!(m.cle.as_deref(), Some("cle"));
    let dans = std::fs::read_dir(d.path().join("machine-1-1")).unwrap();
    assert_eq!(dans.count(), 2);
}

#[test]
fn median_and_worst_over_24_hours() {
    let t = SystemTime::now();
    let h = |n: u64| t - Duration::from_secs(n * 3600);
    let mut s = Suivi::new(false, false);
    for (age, v) in [(30, 500), (3, 4), (2, 6), (1, 38)] {
        s.reussie(une(v, h(age)));
    }
    let r = s.resume_a(t);
    assert_eq!((r.mediane, r.pire), (Some(ms(6)), Some(ms(38))));
    assert_eq!((r.depuis, r.etat), (None, EtatDisque::Bon));
    // Une seule écriture lente, dans une mesure par ailleurs rapide.
    s.reussie(Mesure {
        pire: ms(700),
        ..une(5, t)
    });
    let r = s.resume_a(t);
    assert_eq!((r.mediane, r.pire), (Some(ms(6)), Some(ms(700))));
    assert_eq!(r.lecture, Some(ms(1)));
    // Borné, même avec des mesures demandées sans arrêt.
    for _ in 0..1000 {
        s.reussie(une(1, t));
    }
    assert_eq!(s.mesures.len(), ENTREES);
}

#[test]
fn coverage_starts_at_the_first_measure_of_the_disk() {
    let t = SystemTime::now();
    let debut = t - Duration::from_secs(2 * 3600);
    let mut s = Suivi::new(false, false);
    let r = s.resume_a(t);
    assert_eq!((r.mediane, r.depuis), (None, None));
    s.ratee(debut - HISTOIRE, Rate::Autre("pas monté".into()));
    s.reussie(une(3, debut));
    s.reussie(une(3, t));
    assert_eq!(s.resume_a(t).depuis, Some(Duration::from_secs(2 * 3600)));
    assert_eq!(s.resume_a(debut + HISTOIRE).depuis, None);
}

/// Un abandon compte pour 5 s, et se voit encore quand le disque est revenu.
#[test]
fn silence_is_remembered_for_24_hours() {
    let t = SystemTime::now();
    let mut s = Suivi::new(false, true);
    s.ratee(t, Rate::Muet);
    s.reussie(une(2, t + ms(1)));
    let r = s.resume_a(t + ms(2));
    assert_eq!(r.etat, EtatDisque::MemeMachine);
    assert_eq!((r.mediane, r.pire), (Some(ms(2)), Some(ABANDON)));
    assert_eq!(r.silences, Some((1, t)));
    let (_, signe, dit) = dire(&r, true);
    assert_eq!(signe, "⚠");
    assert!(
        dit[0].starts_with("n'a pas répondu à une mesure"),
        "{dit:?}"
    );
    let apres = t + HISTOIRE;
    s.reussie(une(2, apres));
    let r = s.resume_a(apres);
    assert_eq!((r.pire, r.silences), (Some(ms(2)), None));
    for n in 0..1000 {
        s.ratee(apres + ms(n), Rate::Muet);
    }
    assert_eq!(s.silences.len(), ENTREES);
}

/// Une seule lecture passée peut-être par la mémoire suffit à le dire.
#[test]
fn one_indirect_read_makes_the_value_approximate() {
    let t = SystemTime::now();
    let mut s = Suivi::new(false, false);
    s.reussie(Mesure {
        directe: false,
        ..une(1, t)
    });
    s.reussie(une(1, t + ms(1)));
    assert!(!s.resume_a(t + ms(1)).directe);
    assert!(s.resume_a(t + HISTOIRE).directe, "elle n'est plus retenue");
}

#[test]
fn slow_work_disk_is_flagged_above_10_ms() {
    let t = SystemTime::now();
    let etat = |travail, ici, v: u64| {
        let mut s = Suivi::new(travail, ici);
        s.reussie(une(v, t));
        s.resume_a(t).etat
    };
    assert_eq!(etat(true, true, 10), EtatDisque::Bon);
    assert_eq!(etat(true, true, 11), EtatDisque::Lent);
    // Une seule longue écriture se montre, sans changer l'état.
    let mut s = Suivi::new(true, true);
    s.reussie(Mesure {
        pire: ms(700),
        ..une(2, t)
    });
    let r = s.resume_a(t);
    assert_eq!((r.etat, r.pire), (EtatDisque::Bon, Some(ms(700))));
    assert_eq!(etat(false, false, 500), EtatDisque::Bon);
    assert_eq!(etat(false, true, 500), EtatDisque::MemeMachine);
}

#[test]
fn failure_keeps_the_time_it_started() {
    let t = SystemTime::now();
    let mut s = Suivi::new(false, true);
    s.ratee(t, Rate::Muet);
    s.ratee(t + ms(9), Rate::Muet);
    assert_eq!(s.resume_a(t).etat, EtatDisque::Muet { depuis: t });
    let parti = |a| {
        s.ratee(a, Rate::Autre("parti".into()));
        s.resume_a(t).etat
    };
    let [un, deux] = [t - ms(180_000), t].map(parti);
    let voulu = EtatDisque::Autre {
        depuis: t - ms(180_000),
        quoi: "parti".into(),
    };
    assert_eq!((&un, &deux), (&voulu, &voulu));
    // Le texte suit la dernière panne, pas la date.
    s.ratee(t, Rate::Autre("autre".into()));
    let EtatDisque::Autre { depuis, quoi } = s.resume_a(t).etat else {
        panic!("en erreur");
    };
    assert_eq!((depuis, &quoi[..]), (t - ms(180_000), "autre"));
    s.ratee(t, Rate::Autre("parti".into()));
    let (_, signe, dit) = dire(&s.resume_a(t), false);
    assert_eq!((signe, &dit[0][..]), ("✗", "parti, depuis 3 min"));
    s.reussie(une(1, t));
    assert_eq!(s.resume_a(t).etat, EtatDisque::MemeMachine);
}

/// Une mesure qui ne meurt pas quand on la tue, comme un NFS muet.
fn figee(lancees: Arc<AtomicUsize>, liberer: Arc<tokio::sync::Notify>) -> Sonde {
    Box::new(move |_, _tuer| {
        lancees.fetch_add(1, SeqCst);
        let liberer = liberer.clone();
        Box::pin(async move {
            liberer.notified().await;
            Err("enfin morte".into())
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stuck_disk_is_abandoned_after_5_s_and_not_probed_twice() {
    assert_eq!(ABANDON, Duration::from_secs(5));
    let e = Env::new().await;
    let lancees = Arc::new(AtomicUsize::new(0));
    let liberer = Arc::new(tokio::sync::Notify::new());
    let mut m = Mesureur::new(
        e.state.clone(),
        e.dir.path().into(),
        figee(lancees.clone(), liberer.clone()),
    );
    m.abandon = ms(100);
    let debut = Instant::now();
    let v = m.mesurer_un(INTERNE).await.unwrap();
    assert!(debut.elapsed() >= ms(100));
    let d = &v["disques"][0];
    assert_eq!(d["etat"], "muet", "{v}");
    assert!(
        d["remarques"][0]
            .as_str()
            .unwrap()
            .starts_with("ne répond plus depuis 0 min"),
        "{v}"
    );
    assert_eq!(d["ecriture_ms"], Value::Null);
    assert_eq!(d["depuis_s"], 0, "{v}");
    m.mesurer_un(INTERNE).await.unwrap();
    assert_eq!(lancees.load(SeqCst), 1, "le processus vit encore");
    liberer.notify_one();
    tokio::time::sleep(ms(50)).await;
    liberer.notify_one();
    m.mesurer_un(INTERNE).await.unwrap();
    assert_eq!(lancees.load(SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn internal_disk_is_listed_without_being_declared() {
    let e = Env::new().await;
    let donnees = tempfile::tempdir().unwrap();
    let m = Mesureur::new(e.state.clone(), donnees.path().into(), sonde_ici());
    assert!(!m.periodique());
    let v = m.liste().await;
    let d = v["disques"].as_array().unwrap();
    assert_eq!(d.len(), 1, "{v}");
    assert_eq!(
        (&d[0]["nom"], &d[0]["usage"]),
        (&json!("interne"), &json!("travail"))
    );
    assert!(d[0]["ecriture_ms"].is_number(), "{v}");
    assert_eq!(v["periodique"], false);
    assert!(m.mesurer_un("absent").await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_disks_are_listed_and_only_measured_where_they_are() {
    let e = Env::new().await;
    let dossier = tempfile::tempdir().unwrap();
    let poser = |nom: &str, machine: &str| {
        let toml = format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"{machine}\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\n",
            dossier.path().display()
        );
        let o = ruche_config::load(Path::new("x.toml"), &toml).unwrap();
        e.state.write(ruche_state::Command::Put(Box::new(o.object)))
    };
    poser("coffre", "ici").await.unwrap();
    let donnees = tempfile::tempdir().unwrap();
    let m = Mesureur::new(e.state.clone(), donnees.path().into(), sonde_ici());
    assert!(m.periodique());
    let v = m.liste().await;
    let d = &v["disques"][1];
    assert_eq!(
        (&d["nom"], &d["machine"]),
        (&json!("coffre"), &json!("ici"))
    );
    assert!(
        d["remarques"][0]
            .as_str()
            .unwrap()
            .starts_with("pas encore de copie"),
        "{v}"
    );
    assert_eq!(std::fs::read_dir(dossier.path()).unwrap().count(), 0);
    // Accepté de nouveau après des copies, il n'est pas « sans copie » pour autant.
    assert!(
        d["remarques"][0].as_str().unwrap().contains("accepté"),
        "{v}"
    );
}

/// Remonté ailleurs, l'ancien serveur l'apprend à sa première mesure, sans rien copier.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_server_learns_it_from_a_measure() {
    let e = Env::new().await;
    let disque = tempfile::tempdir().unwrap();
    let depot = disque.path().join("machine-1-1");
    std::fs::create_dir(&depot).unwrap();
    std::fs::write(depot.join("config"), "x").unwrap();
    let numero = |n: &str| std::fs::write(depot.join("ruche.generation"), n).unwrap();
    let m = Mesureur::new(e.state.clone(), disque.path().into(), sonde_ici());
    let l = Ligne {
        nom: "coffre".into(),
        sorte: "vm",
        machine: "ici".into(),
        travail: false,
        ici: true,
        cible: Some(Cible {
            dossier: disque.path().into(),
            depot: Some("machine-1-1".into()),
            distant: None,
        }),
    };
    // Le nôtre, un numéro abîmé, impossible, puis le suivant.
    for (n, voulu) in [
        ("0", false),
        ("x", false),
        ("9999999999999", false),
        ("1", true),
        ("0", false),
    ] {
        numero(n);
        m.sonder(&l, true).await;
        assert_eq!(m.remplacee(), voulu, "{n}");
    }
}

/// Un disque supprimé est oublié, sauf si sa mesure figée vit encore : déclaré de
/// nouveau, il en recevrait une seconde.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_disk_is_forgotten() {
    let e = Env::new().await;
    let liberer = Arc::new(tokio::sync::Notify::new());
    let mut m = Mesureur::new(
        e.state.clone(),
        e.dir.path().into(),
        figee(Arc::default(), liberer.clone()),
    );
    m.abandon = ms(50);
    let l = |nom: &str| Ligne {
        nom: nom.into(),
        sorte: "vm",
        machine: "ici".into(),
        travail: false,
        ici: true,
        cible: Some(Cible {
            dossier: "/nulle-part".into(),
            depot: None,
            distant: None,
        }),
    };
    m.sonder(&l("parti"), true).await;
    let suivis = || m.suivis.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    m.liste().await;
    assert_eq!(suivis(), [INTERNE, "parti"]);
    liberer.notify_waiters();
    tokio::time::sleep(ms(50)).await;
    m.liste().await;
    assert_eq!(suivis(), [INTERNE]);
}

/// `ruche doctor` et `ruche disque` parlent parfois du même disque.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_90_percent_warning_is_the_one_of_doctor() {
    let e = Env::new().await;
    for (libre, prevenu) in [(99, true), (100, false)] {
        let sonde: Sonde = Box::new(move |_, _| {
            Box::pin(async move {
                Ok(Mesure {
                    libre: Some(libre),
                    occupe: Some(1000 - libre),
                    ..une(1, SystemTime::now())
                })
            })
        });
        let m = Mesureur::new(e.state.clone(), e.dir.path().into(), sonde);
        let v = m.mesurer_un(INTERNE).await.unwrap();
        let dit = v["disques"][0]["remarques"].to_string();
        assert_eq!(dit.contains("plein à plus de 90 %"), prevenu, "{v}");
    }
}

/// Un NAS doit être joint puis monté : il a plus de temps, et le silence dit ce temps.
#[test]
fn a_network_disk_gets_more_time() {
    let pire = |sorte| {
        let l = Ligne {
            nom: "nas".into(),
            sorte,
            machine: String::new(),
            travail: false,
            ici: true,
            cible: None,
        };
        let mut s = l.suivi();
        s.ratee(SystemTime::now(), Rate::Muet);
        s.resume().pire
    };
    assert_eq!(pire("vm"), Some(ABANDON));
    assert_eq!(
        (pire("nfs"), pire("s3")),
        (Some(ABANDON_LOIN), Some(ABANDON_LOIN))
    );
}
