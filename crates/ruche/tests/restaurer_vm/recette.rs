//! La recette des copies à heure fixe et du départ avant la fin, comme les vivrait la
//! personne : l'heure de la VM avance vraiment, le disque se démonte vraiment, les alertes
//! partent en HTTPS. Compter 7 minutes par essai : Ruche en attend 5 après un `unlock`.

#[path = "../common/s3.rs"]
mod https;

use std::os::unix::fs::PermissionsExt;
use std::time::SystemTime;

use https::FakeS3;

use super::s3::faux_s3::{self, CLE, SECRET};
use super::serveur::remonter;
use super::*;

const JOUR: u64 = 24 * 3600;
/// Attente de Ruche après un `unlock`, et de quoi finir la copie.
const RETOUR: Duration = Duration::from_secs(420);

/// L'heure de la VM, à nous le temps d'un essai, puis remise.
struct Heure(SystemTime, Instant);

impl Heure {
    fn prendre() -> Heure {
        ok(Command::new("timedatectl").args(["set-ntp", "false"]));
        Heure(SystemTime::now(), Instant::now())
    }

    fn mettre(&self, t: u64) {
        ok(Command::new("date").arg("-s").arg(format!("@{t}")));
    }
}

impl Drop for Heure {
    fn drop(&mut self) {
        let vraie = self.0 + self.1.elapsed();
        self.mettre(secondes(vraie));
        let _ = Command::new("timedatectl")
            .args(["set-ntp", "true"])
            .status();
    }
}

fn secondes(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs()
}

fn maintenant() -> u64 {
    secondes(SystemTime::now())
}

/// 3 h, `n` nuits après celle-ci. Faux les deux nuits où l'heure change.
fn nuit(premiere: u64, n: u64) -> u64 {
    premiere + n * JOUR
}

fn patienter(e: &Essai, quoi: &str, max: Duration, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        if debut.elapsed() > max {
            let (_, dit) = e.ruche(&["sauvegarde"]);
            panic!("{quoi} : rien\n{dit}\n{}", log_of(&e.data()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    eprintln!("{quoi} : {} s", debut.elapsed().as_secs());
}

impl Essai {
    /// Le disque du guide, avec son horaire.
    fn chaque_nuit(&self) {
        self.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\ndefaut = true\nheure = \"03:00\"\nfuseau = \"Europe/Paris\"\n",
            self.disque.mnt.path().display()
        ));
    }

    /// Des contrôles 20 fois plus rapprochés, et ce certificat en plus.
    fn surveiller(&mut self, alertes: &FakeS3) {
        let d = self.donnees.mnt.path();
        let (pem, script) = (d.join("autorite.pem"), d.join("ruche-surveille"));
        std::fs::write(&pem, alertes.pem()).unwrap();
        let texte = format!(
            "#!/bin/sh\nexport SSL_CERT_FILE={} RUCHE_TEST_RONDE=15\nexec {} \"$@\"\n",
            pem.display(),
            bin().display()
        );
        std::fs::write(&script, texte).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.programme = script;
        self.demon.take().unwrap().stop();
        self.demarrer();
        let mut c = Command::new(bin());
        c.arg("--socket").arg(&self.demon.as_ref().unwrap().socket);
        c.args(["alerte", "set"]).stdin(Stdio::piped());
        let mut c = c.stdout(Stdio::null()).spawn().unwrap();
        writeln!(c.stdin.take().unwrap(), "{}", alertes.url("alerte")).unwrap();
        assert!(c.wait().unwrap().success());
        let (bien, dit) = self.ruche(&["alerte", "essai"]);
        assert!(bien, "{dit}");
        assert_eq!(alertes.seen().len(), 1, "le message d'essai");
    }

    /// Les copies d'un service, de la plus ancienne à la plus récente.
    fn copies_de(&self, service: &str) -> Vec<String> {
        let tag = format!("service={service}");
        let v = self.restic(&["snapshots", "--no-lock", "--json", "--tag", &tag]);
        let v: serde_json::Value = serde_json::from_slice(&v).unwrap();
        let v = v.as_array().unwrap().iter();
        v.map(|s| s["short_id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn pretes(&self, combien: usize) -> bool {
        let (_, v) = self.ruche(&["status", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&v).unwrap_or_default();
        let s = v["services"].as_array().cloned().unwrap_or_default();
        s.iter().filter(|s| s["pretes"] == 1).count() == combien
    }

    /// Coupure de courant : rien n'est prévenu, les clés des volumes quittent le noyau.
    fn couper_le_courant(&mut self) {
        let pid = self.demon.as_ref().unwrap().pid().to_string();
        ok(Command::new("kill").args(["-KILL", &pid]));
        self.demon = None;
        Purge::now();
        self.donnees.remount();
        self.disque.remount();
    }
}

/// Ce que le téléphone a reçu : code, titre, réglé ou non.
fn recues(alertes: &FakeS3) -> Vec<(String, String, bool)> {
    let mut v = vec![];
    for m in alertes.seen() {
        let m: serde_json::Value = serde_json::from_slice(&m.body).unwrap();
        for a in m["annonces"].as_array().into_iter().flatten() {
            let texte = |c: &str| a[c].as_str().unwrap().to_owned();
            v.push((texte("code"), texte("titre"), a["regle"] == true));
        }
    }
    v
}

fn dite(alertes: &FakeS3, code: &str, regle: bool) -> bool {
    let v = recues(alertes);
    v.iter().any(|(c, _, r)| c == code && *r == regle)
}

/// Première heure de copie à venir, que donne `ruche sauvegarde`.
fn prochaine(e: &Essai) -> u64 {
    let (_, v) = e.ruche(&["sauvegarde", "--json"]);
    fn trouver(v: &serde_json::Value, l: &mut Vec<u64>) {
        match v {
            serde_json::Value::Object(o) => {
                l.extend(o.get("prochaine").and_then(serde_json::Value::as_u64));
                o.values().for_each(|v| trouver(v, l));
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| trouver(v, l)),
            _ => {}
        }
    }
    let mut l = vec![];
    trouver(
        &serde_json::from_str(&v).unwrap_or_else(|e| panic!("{e} : {v}")),
        &mut l,
    );
    l.into_iter().min().unwrap_or_else(|| panic!("{v}"))
}

/// dsm01 : une base exportée, des fichiers, une copie à 3 h. Éteint deux nuits, il n'en
/// rattrape qu'une, et dit entre-temps qu'il attend ses parts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image, change l'heure : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn two_nights_off_are_caught_up_once() {
    let reg = TestRegistry::start().await;
    let alertes = FakeS3::start().await;
    let mut e = Essai::avec(&reg, ext4_de("3G")).await;
    e.surveiller(&alertes);
    e.chaque_nuit();
    let (_, addr) = e.service("");
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    e.appliquer(&postgres(&reg));
    patienter(&e, "base prête", Duration::from_secs(600), || e.pretes(2));
    let f = e.donnees.mnt.path().join("x.sql");
    std::fs::write(
        &f,
        "\\c app\nCREATE TABLE t AS SELECT g FROM generate_series(1, 5000) g;\n",
    )
    .unwrap();
    let charge = [
        "load",
        "base",
        "-n",
        "maison/site",
        "-f",
        f.to_str().unwrap(),
    ];
    let (bien, dit) = e.ruche(&charge);
    assert!(bien, "{dit}");
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien && !dit.contains('⚠'), "{dit}");
    let services = ["maison/site/web", "maison/site/base"];
    for s in services {
        assert_eq!(e.copies_de(s).len(), 1, "{s}");
    }

    // Éteint avant 3 h, rallumé après la deuxième nuit, à midi.
    let heure = Heure::prendre();
    let trois_heures = prochaine(&e);
    assert!(trois_heures - maintenant() <= JOUR + 3600);
    e.couper_le_courant();
    heure.mettre(nuit(trois_heures, 1) + 9 * 3600);
    e.allumer();
    let deja = recues(&alertes).len();
    patienter(&e, "alerte : verrouillé", Duration::from_secs(180), || {
        dite(&alertes, "R1611", false)
    });
    let (_, dit) = e.ruche(&["sauvegarde"]);
    assert!(dit.contains("elle partira après `ruche unlock`"), "{dit}");
    unlock(&e.demon.as_ref().unwrap().socket, &e.parts);
    patienter(&e, "alerte réglée", Duration::from_secs(180), || {
        dite(&alertes, "R1611", true)
    });
    for s in services {
        assert_eq!(e.copies_de(s).len(), 1, "{s} : trop tôt");
    }
    patienter(&e, "copies rattrapées", RETOUR, || {
        services.iter().all(|s| e.copies_de(s).len() > 1)
    });
    patienter(&e, "passage fini", Duration::from_secs(120), || {
        prochaine(&e) >= nuit(trois_heures, 2)
    });
    assert_eq!(
        prochaine(&e),
        nuit(trois_heures, 2),
        "à 3 h, la nuit suivante"
    );
    // Rien d'autre ne part.
    std::thread::sleep(Duration::from_secs(60));
    for s in services {
        assert_eq!(e.copies_de(s).len(), 2, "{s} : une seule copie rattrapée");
    }
    let export = e.restic(&[
        "dump",
        "--no-lock",
        "--tag",
        "service=maison/site/base",
        "latest",
        "/export",
    ]);
    assert!(String::from_utf8(export).unwrap().contains("\n5000\n"));
    let (_, dit) = e.ruche(&["sauvegarde"]);
    eprintln!("{dit}");
    assert!(!dit.contains("R1680") && !dit.contains("échec"), "{dit}");
    let depuis = recues(&alertes).split_off(deja);
    eprintln!("alertes : {depuis:#?}");
    assert!(!depuis.iter().any(|a| a.0 == "R1680"), "{depuis:?}");

    // La nuit suivante, allumé : à l'heure.
    heure.mettre(nuit(trois_heures, 2));
    patienter(&e, "copie de 3 h", Duration::from_secs(120), || {
        services.iter().all(|s| e.copies_de(s).len() == 3)
    });
}

/// Le disque USB est débranché deux nuits, puis remis. Le service à `arret` ne s'arrête que
/// pour une copie qui peut se faire.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, change l'heure : lancé dans la VM (RUCHE_IT=1)"]
async fn unplugged_disk_is_tried_again_without_stopping_anything() {
    let reg = TestRegistry::start().await;
    let alertes = FakeS3::start().await;
    let mut e = Essai::new(&reg).await;
    e.surveiller(&alertes);
    let ouvert = Instant::now();
    e.chaque_nuit();
    let (_, addr) = e.service("[sauvegarde]\nvers = [\"coffre\"]\narret = true\n");
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien, "{dit}");
    let web = "maison/site/web";
    assert_eq!(e.copies_de(web).len(), 1);
    let (id, _) = e.prete();
    let dossier = e.disque.mnt.path().to_owned();
    std::thread::sleep(Duration::from_secs(305).saturating_sub(ouvert.elapsed()));

    ok(Command::new("umount").arg(&dossier));
    let heure = Heure::prendre();
    let trois_heures = prochaine(&e);
    heure.mettre(trois_heures);
    let dit_echec = |e: &Essai| {
        let (_, dit) = e.ruche(&["sauvegarde"]);
        (dit.contains("nouvel essai") || dit.contains("Nouvel essai")).then_some(dit)
    };
    patienter(&e, "échec de 3 h", Duration::from_secs(120), || {
        dit_echec(&e).is_some()
    });
    let dit = dit_echec(&e).unwrap();
    eprintln!("{dit}");
    assert!(dit.contains("R1703"), "{dit}");
    let essai = prochaine(&e);
    assert!(
        (15 * 60 - 60..=16 * 60).contains(&(essai - maintenant())),
        "{dit}"
    );
    assert_eq!(e.prete().0, id, "arrêté pour rien");
    // 15 minutes plus tard, puis 30.
    heure.mettre(essai);
    patienter(&e, "nouvel essai", Duration::from_secs(120), || {
        prochaine(&e) > essai
    });
    assert!((29 * 60..=31 * 60).contains(&(prochaine(&e) - maintenant())));
    assert_eq!(e.prete().0, id, "arrêté pour rien");
    assert!(!dite(&alertes, "R1680", false), "une seule nuit");

    heure.mettre(nuit(trois_heures, 1));
    patienter(&e, "alerte : deux nuits", Duration::from_secs(180), || {
        dite(&alertes, "R1680", false)
    });
    assert_eq!(e.prete().0, id, "arrêté pour rien");
    let reste = std::fs::read_dir(&dossier).unwrap().count();
    assert_eq!(reste, 0, "écrit sur le disque du système");

    // Rebranché : tout de suite, sans attendre l'essai prévu.
    ok(Command::new("mount")
        .args(["-o", "loop"])
        .arg(e.disque.image())
        .arg(&dossier));
    patienter(
        &e,
        "copie au retour du disque",
        Duration::from_secs(60),
        || e.copies_de(web).len() == 2,
    );
    patienter(&e, "alerte réglée", Duration::from_secs(180), || {
        dite(&alertes, "R1680", true)
    });
    assert_ne!(e.prete().0, id, "arrêté une fois, pour la bonne copie");
    let (_, dit) = e.ruche(&["sauvegarde"]);
    assert!(!dit.contains("échec") && !dit.contains("R1680"), "{dit}");
    eprintln!("alertes : {:#?}", recues(&alertes));
}

/// Le serveur a brûlé, ses copies sont dans un S3 lent. Sur le neuf, le service répond avant
/// d'avoir ses vidéos ; le courant saute au milieu ; tout finit par arriver.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn lost_server_starts_early_from_s3() {
    const VIDEOS: usize = 200;
    let reg = TestRegistry::start().await;
    let mut e = Essai::avec(&reg, ext4_de("4G")).await;
    let faux = faux_s3::Faux::avec(false);
    let adresse = faux.seau().adresse;
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"cle-s3\"\nnamespace = \"plateforme\"\nvaleur = \"{CLE}:{SECRET}\"\n"
    ));
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"loin\"\nnamespace = \"plateforme\"\ntype = \"s3\"\nadresse = \"{adresse}\"\nregion = \"eu-west-3\"\nseau = \"seau\"\nprefixe = \"ruche\"\nsecret = \"cle-s3\"\nreseau_local = true\nusage = \"sauvegarde\"\n"
    ));
    e.service("[sauvegarde]\nvers = [\"loin\"]\ndemarrer_apres = [\"data/config\"]\n");
    for d in ["config", "videos"] {
        std::fs::create_dir(e.volume().join(d)).unwrap();
        e.donner(&e.volume().join(d));
    }
    e.ecrire("config/production", "bonne");
    let videos = e.volume().join("videos");
    ok(Command::new("sh")
        .current_dir(&videos)
        .args(["-ec"])
        .arg(format!(
            "for i in $(seq {VIDEOS}); do head -c 300000 /dev/urandom > $i; done"
        )));
    for i in 1..=VIDEOS {
        e.donner(&videos.join(i.to_string()));
    }
    let sommes = |e: &Essai| {
        let mut c = Command::new("sh");
        c.current_dir(e.volume().join("videos"));
        let o = c.args(["-c", "sha256sum * | sort"]).output().unwrap();
        String::from_utf8(o.stdout).unwrap()
    };
    let avant = sommes(&e);
    assert_eq!(avant.lines().count(), VIDEOS);
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien, "{dit}\n{}", log_of(&e.data()));

    e.demon.take().unwrap().stop();
    Purge::now();
    e.donnees = ext4_de("4G");
    init(&e.data());
    let cle = e.donnees.mnt.path().join("cle");
    std::fs::write(&cle, format!("{CLE}:{SECRET}\n")).unwrap();
    std::fs::set_permissions(&cle, std::fs::Permissions::from_mode(0o600)).unwrap();
    let nom = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let (a, b) = (e.parts[0].clone(), e.parts[2].clone());
    let ou = format!("{adresse}/seau/ruche");
    let cle = cle.to_str().unwrap().to_owned();
    let depuis = [
        "--depuis",
        &*ou,
        "--region",
        "eu-west-3",
        "--reseau-local",
        "--cle-s3",
        &*cle,
    ];
    let (bien, dit) = remonter(&e, &depuis, &[&a, &b, nom.trim()]);
    assert!(bien && dit.contains("maison/site/web"), "{dit}");
    e.demarrer();
    faux.etat().debit = Some(1 << 20);
    let (bien, dit) = remonter(&e, &[], &[]);
    eprintln!("{dit}");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    let la = |e: &Essai| std::fs::read_dir(e.volume().join("videos")).map_or(0, |d| d.count());
    let (_, addr) = e.prete();
    assert_eq!(get(addr, "/").unwrap().0, 200);
    let arrivees = la(&e);
    assert!(arrivees < VIDEOS, "il répond avant la fin : {arrivees}");
    assert_eq!(e.lu("config/production").as_deref(), Some("bonne"));
    let (_, dit) = e.ruche(&["status"]);
    assert!(dit.contains("il manque encore"), "{dit}");

    patienter(&e, "premières vidéos", Duration::from_secs(120), || {
        la(&e) > 5
    });
    let coupe = la(&e);
    assert!(coupe < VIDEOS, "{coupe}");
    eprintln!("courant coupé avec {coupe} vidéos sur {VIDEOS}");
    e.couper_le_courant();
    e.demarrer();
    let (_, addr) = e.prete();
    assert_eq!(get(addr, "/").unwrap().0, 200);
    faux.etat().debit = None;
    let suite = e.data().join("volumes/maison_site_web/.suite");
    patienter(&e, "toutes les vidéos", Duration::from_secs(900), || {
        la(&e) == VIDEOS && !suite.exists()
    });
    assert_eq!(sommes(&e), avant);
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien && !dit.contains('⚠'), "{dit}");
}
