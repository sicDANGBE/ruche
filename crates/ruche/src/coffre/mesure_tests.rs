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
        lecture: ms(1),
        directe: true,
        libre: Some(1 << 30),
        occupe: Some(1 << 20),
        cle: None,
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

#[test]
fn read_bypasses_the_cache() {
    // Sous `target` : un vrai disque, qui accepte `O_DIRECT`.
    let d = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    std::fs::write(d.path().join("f"), [1u8; 4096]).unwrap();
    let ouvrir = |p: &Path| rustix::fs::open(p, OFlags::DIRECTORY, Mode::empty()).unwrap();
    let dossier = ouvrir(d.path());
    let direct = ouvrir_direct(dossier.as_fd(), "f").unwrap();
    assert!(fcntl_getfl(&direct).unwrap().contains(OFlags::DIRECT));
    assert!(chronometrer_lecture(dossier.as_fd(), "f").unwrap().1);
    // `/proc` refuse `O_DIRECT` : la valeur n'est qu'approchée.
    let proc = ouvrir(Path::new("/proc/self"));
    assert!(!chronometrer_lecture(proc.as_fd(), "status").unwrap().1);
}

#[test]
fn measure_leaves_nothing_behind() {
    let d = tempfile::tempdir().unwrap();
    let m = mesurer(d.path(), None).unwrap();
    assert!(m.ecriture > Duration::ZERO && m.libre.unwrap() > 0);
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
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
    let mut s = Suivi::new(h(48), false, false);
    for (age, v) in [(30, 500), (3, 4), (2, 6), (1, 38)] {
        s.reussie(une(v, h(age)));
    }
    let r = s.resume_a(t);
    assert_eq!((r.mediane, r.pire), (Some(ms(6)), Some(ms(38))));
    assert_eq!((r.depuis, r.etat), (None, EtatDisque::Bon));
    assert_eq!(r.lecture, Some(ms(1)));
    // Borné, même avec des mesures demandées sans arrêt.
    for _ in 0..1000 {
        s.reussie(une(1, t));
    }
    assert_eq!(s.mesures.len(), ENTREES);
}

#[test]
fn since_restart_is_said() {
    let t = SystemTime::now();
    let debut = t - Duration::from_secs(2 * 3600);
    let mut s = Suivi::new(debut, false, false);
    assert_eq!(s.resume_a(t).mediane, None);
    s.reussie(une(3, t));
    assert_eq!(s.resume_a(t).depuis, Some(Duration::from_secs(2 * 3600)));
    assert_eq!(s.resume_a(debut + HISTOIRE).depuis, None);
}

#[test]
fn slow_work_disk_is_flagged_above_10_ms() {
    let t = SystemTime::now();
    let etat = |travail, ici, v: u64| {
        let mut s = Suivi::new(t, travail, ici);
        s.reussie(une(v, t));
        s.resume_a(t).etat
    };
    assert_eq!(etat(true, true, 10), EtatDisque::Bon);
    assert_eq!(etat(true, true, 11), EtatDisque::Lent);
    assert_eq!(etat(false, false, 500), EtatDisque::Bon);
    assert_eq!(etat(false, true, 500), EtatDisque::MemeMachine);
}

#[test]
fn failure_keeps_the_time_it_started() {
    let t = SystemTime::now();
    let mut s = Suivi::new(t, false, true);
    s.ratee(t, Rate::Muet);
    s.ratee(t + ms(9), Rate::Muet);
    assert_eq!(s.resume_a(t).etat, EtatDisque::Muet { depuis: t });
    s.ratee(t, Rate::Autre("parti".into()));
    assert_eq!(s.resume_a(t).etat, EtatDisque::Autre("parti".into()));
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
}
