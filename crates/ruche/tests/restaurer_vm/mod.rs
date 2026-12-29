//! Restaurations d'un service réel : instance, volume chiffré, quotas, vraie base,
//! démon tué en route. Lancé dans la VM avec `coffre_vm`.

mod essai;
mod nfs;
mod recette;
mod s3;
mod serveur;

use std::io::{BufRead, BufReader, Write};

use super::*;

/// Une réponse, donnée à `ruche restaurer` dès qu'il la demande.
fn restaurer_nomme(e: &Essai, nom: &str, args: &[&str], reponse: &str) -> (bool, String) {
    let mut c = lancer(e, nom, args);
    let mut entree = c.stdin.take().unwrap();
    writeln!(entree, "{reponse}").unwrap();
    drop(entree);
    let o = c.wait_with_output().unwrap();
    let dit = [&o.stdout[..], &o.stderr[..]].concat();
    (
        o.status.success(),
        String::from_utf8_lossy(&dit).into_owned(),
    )
}

fn restaurer(e: &Essai, args: &[&str], reponse: &str) -> (bool, String) {
    restaurer_nomme(e, "web", args, reponse)
}

fn lancer(e: &Essai, nom: &str, args: &[&str]) -> Child {
    let mut c = Command::new(bin());
    c.arg("--socket").arg(&e.demon.as_ref().unwrap().socket);
    c.args(["restaurer", nom, "-n", "maison/site"]).args(args);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

impl Essai {
    fn lu(&self, nom: &str) -> Option<String> {
        std::fs::read_to_string(self.volume().join(nom)).ok()
    }

    /// Écrit dans le volume, au nom de l'application.
    fn ecrire(&self, nom: &str, texte: &str) {
        let f = self.volume().join(nom);
        std::fs::write(&f, texte).unwrap();
        self.donner(&f);
    }

    fn donner(&self, f: &Path) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(self.volume()).unwrap();
        std::os::unix::fs::chown(f, Some(m.uid()), Some(m.gid())).unwrap();
    }

    fn copier(&self) {
        let (bien, dit) = self.lancer();
        assert!(bien, "{dit}\n{}", log_of(&self.data()));
    }

    /// Rien ne reste en préparation, ni aucune instance à part.
    fn propre(&self) {
        let neufs = self.data().join("volumes/_neufs/maison_site_web");
        attendre("préparation effacée", || {
            std::fs::read_dir(&neufs).map_or(0, |d| d.count()) == 0
        });
        let a_part = PathBuf::from(format!("{CGROUP}-reprise"));
        let restees = std::fs::read_dir(a_part).into_iter().flatten().flatten();
        // Le groupe des essais, vide, peut rester : lui seul a un point dans son nom.
        let groupe = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().contains('.');
        let dedans = |e: std::fs::DirEntry| match groupe(&e) {
            true => std::fs::read_dir(e.path()).unwrap().flatten().collect(),
            false => vec![e],
        };
        let restees = restees.flat_map(dedans);
        let restees: Vec<_> = restees.filter(|e| e.path().is_dir()).collect();
        assert!(restees.is_empty(), "{restees:?}");
    }
}

/// Fichiers dans un volume chiffré : refus, restauration, retour en arrière.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn undo_brings_the_old_volume_back() {
    use std::os::unix::fs::MetadataExt;
    let reg = TestRegistry::start().await;
    let e = Essai::new(&reg).await;
    let (_, addr) = e.service(FICHIERS);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let droits = std::fs::metadata(e.volume().join("x")).unwrap();
    e.copier();
    e.ecrire("x", "apres");
    e.ecrire("y", "neuf");
    let ancien = std::fs::metadata(e.volume()).unwrap().ino();

    let (id, _) = e.prete();
    let (bien, dit) = restaurer(&e, &[], "non");
    assert!(!bien && dit.contains("Rien n'a changé"), "{dit}");
    assert_eq!(e.prete().0, id, "refusée, elle n'arrête rien");
    assert_eq!(e.lu("x").as_deref(), Some("apres"));
    e.propre();

    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    let (neuve, addr) = e.prete();
    assert_ne!(neuve, id);
    assert_eq!((e.lu("x").as_deref(), e.lu("y")), (Some("x"), None));
    let m = std::fs::metadata(e.volume().join("x")).unwrap();
    assert_eq!(
        (m.uid(), m.gid(), m.mode()),
        (droits.uid(), droits.gid(), droits.mode())
    );
    // Le service écrit dans son volume restauré, chiffré comme l'ancien.
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let o = Command::new("lsattr")
        .arg("-d")
        .arg(e.volume())
        .output()
        .unwrap();
    let attributs = String::from_utf8(o.stdout).unwrap();
    let (attributs, _) = attributs.split_once(' ').unwrap();
    assert!(
        attributs.contains('E'),
        "volume neuf en clair : {attributs}"
    );
    e.propre();

    let (bien, dit) = restaurer(&e, &["--annuler"], "annuler");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("y").as_deref(), Some("neuf"));
    assert_eq!(std::fs::metadata(e.volume()).unwrap().ino(), ancien);
}

/// Avec la copie, le service ne serait jamais prêt : l'ancien volume revient seul.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn failing_probe_rolls_back() {
    let reg = TestRegistry::start().await;
    let e = Essai::new(&reg).await;
    e.service(FICHIERS);
    e.ecrire("page", "copiee");
    e.copier();
    // Désormais, il lui faut un dossier que la copie n'a pas.
    std::fs::create_dir(e.volume().join("ok")).unwrap();
    e.donner(&e.volume().join("ok"));
    e.ecrire("page", "apres");
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n[image]\nref = \"{}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/write/data/ok/x\"\nport = 8080\ninterval = \"1s\"\nstart_period = \"5s\"\n[volumes.data]\npath = \"/data\"\n{FICHIERS}",
        e.image
    ));
    std::thread::sleep(Duration::from_secs(3));
    e.prete();
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(
        !bien && dit.contains("R1732"),
        "{dit}\n{}",
        log_of(&e.data())
    );
    e.prete();
    assert_eq!(e.lu("page").as_deref(), Some("apres"));
    assert!(e.volume().join("ok").is_dir());
    e.propre();
}

/// Démon tué à chaque étape, puis relancé : un volume entier, jamais un mélange.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn cut_at_each_phase_ends_on_one_whole_volume() {
    let reg = TestRegistry::start().await;
    let mut e = Essai::new(&reg).await;
    e.service(FICHIERS);
    for n in ["a", "b"] {
        e.ecrire(n, "copiee");
    }
    e.copier();
    for (phase, permis) in [
        ("lecture du disque", &["apres"][..]),
        ("Pour restaurer", &["apres"]),
        ("arrêt du service", &["apres", "copiee"]),
        ("volumes échangés", &["copiee"]),
    ] {
        for n in ["a", "b"] {
            e.ecrire(n, "apres");
        }
        let mut c = lancer(&e, "web", &[]);
        let mut entree = c.stdin.take().unwrap();
        let mut dit = String::new();
        let mut lignes = BufReader::new(c.stderr.take().unwrap()).lines();
        // La question n'est pas écrite hors d'un terminal : sa dernière ligne.
        let repere = match phase {
            "Pour restaurer" => "--annuler",
            p => p,
        };
        loop {
            let l = lignes
                .next()
                .unwrap_or_else(|| panic!("{phase} : {dit}"))
                .unwrap();
            dit.push_str(&l);
            if l.contains(repere) {
                break;
            }
            if l.contains("--annuler") {
                writeln!(entree, "restaurer").unwrap();
            }
        }
        let pid = e.demon.as_ref().unwrap().pid().to_string();
        ok(Command::new("kill").args(["-KILL", &pid]));
        assert!(!c.wait().unwrap().success(), "{phase}");
        e.demon = None;
        e.demarrer();
        e.prete();
        let (a, b) = (e.lu("a").unwrap(), e.lu("b").unwrap());
        assert_eq!(a, b, "{phase} : un mélange");
        assert!(permis.contains(&a.as_str()), "{phase} : {a}");
        e.propre();
        eprintln!("{phase} : {a}");
    }
    // Rien de bloqué ensuite.
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    assert_eq!(e.lu("a").as_deref(), Some("copiee"));
}

/// Le volume neuf a la taille que le service déclare.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, quota_v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn quota_applies_to_the_new_volume() {
    const MIB: u64 = 1 << 20;
    let reg = TestRegistry::start().await;
    let donnees = ext4();
    donnees.add_quotas();
    let e = Essai::avec(&reg, donnees).await;
    e.service("size = \"16Mi\"\n[sauvegarde]\nvers = [\"coffre\"]\n");
    e.ecrire("x", &"x".repeat(3 << 20));
    e.copier();
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    let u = ruche_runtime::quota::usage(&e.volume()).unwrap().unwrap();
    assert_eq!(u.limit, Some(16 * MIB));
    assert!((3 * MIB..5 * MIB).contains(&u.used), "{u:?}");
    // La copie ne tient plus : dit avant de commencer, rien n'a bougé.
    e.service("size = \"16Mi\"\n[sauvegarde]\nvers = [\"coffre\"]\n");
    e.ecrire("x", &"x".repeat(12 << 20));
    e.copier();
    e.service("size = \"8Mi\"\n[sauvegarde]\nvers = [\"coffre\"]\n");
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(!bien && dit.contains("R1727"), "{dit}");
    e.prete();
    assert_eq!(e.lu("x").unwrap().len(), 12 << 20);
    e.propre();
}

/// Le service repart avec `demarrer_apres` ; ses vidéos arrivent pendant qu'il tourne,
/// malgré un disque absent et un démon tué, dans un volume chiffré et borné.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, quota_v2 : lancé dans la VM (RUCHE_IT=1)"]
async fn service_starts_before_its_videos_are_back() {
    use std::os::unix::fs::MetadataExt;
    const MIB: u64 = 1 << 20;
    const VIDEOS: usize = 300;
    let reg = TestRegistry::start().await;
    let donnees = ext4();
    donnees.add_quotas();
    let mut e = Essai::avec(&reg, donnees).await;
    let tot =
        "size = \"64Mi\"\n[sauvegarde]\nvers = [\"coffre\"]\ndemarrer_apres = \"data/config\"\n";
    e.service(tot);
    for d in ["config", "videos"] {
        std::fs::create_dir(e.volume().join(d)).unwrap();
        e.donner(&e.volume().join(d));
    }
    e.ecrire("config/production", "bonne");
    // Rien ne s'y compresse, et chacune est différente.
    let video = |i: usize| -> String {
        let mut n = i as u64 + 1;
        let suite = std::iter::repeat_with(|| {
            n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            char::from(b' ' + (n >> 57) as u8 % 90)
        });
        suite.take(100 << 10).collect()
    };
    for i in 0..VIDEOS {
        e.ecrire(&format!("videos/{i}"), &video(i));
    }
    let droits = std::fs::metadata(e.volume().join("videos/7")).unwrap();
    e.copier();
    e.ecrire("config/production", "abimee");
    std::fs::remove_dir_all(e.volume().join("videos")).unwrap();

    // Son début est lu ; le disque s'en va avant l'accord.
    let depot = e.disque.mnt.path().join("machine-1-1");
    let ailleurs = e.disque.mnt.path().join("ailleurs");
    let mut c = lancer(&e, "web", &[]);
    let mut lignes = BufReader::new(c.stderr.take().unwrap()).lines();
    let mut dit = String::new();
    while !dit.contains("l'arrivée de celui de la copie") {
        dit += &lignes.next().unwrap_or_else(|| panic!("{dit}")).unwrap();
    }
    assert!(dit.contains("Arrivera pendant qu'il tourne"), "{dit}");
    std::fs::rename(&depot, &ailleurs).unwrap();
    writeln!(c.stdin.take().unwrap(), "restaurer").unwrap();
    let o = c.wait_with_output().unwrap();
    let dit = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{dit}\n{}", log_of(&e.data()));
    let (_, addr) = e.prete();
    assert_eq!(e.lu("config/production").as_deref(), Some("bonne"));
    let la = |e: &Essai| {
        let d = std::fs::read_dir(e.volume().join("videos")).unwrap();
        d.count()
    };
    assert_eq!(la(&e), 0);
    // Il écrit dans le dossier restauré : sa vidéo l'emporte.
    assert_eq!(get(addr, "/write/data/videos/3").unwrap().0, 200);
    let (bien, dit) = e.lancer();
    assert!(!bien && dit.contains("R1750"), "{dit}");
    let (_, dit) = e.ruche(&["status"]);
    assert!(dit.contains("il manque encore"), "{dit}");

    // Le disque revient, et le démon est tué, puis tué encore au milieu.
    std::fs::rename(&ailleurs, &depot).unwrap();
    let tuer = |e: &mut Essai| {
        let pid = e.demon.as_ref().unwrap().pid().to_string();
        ok(Command::new("kill").args(["-KILL", &pid]));
        e.demon = None;
        e.demarrer();
    };
    tuer(&mut e);
    attendre("premières vidéos", || la(&e) > 1);
    eprintln!("démon tué avec {} vidéos sur {VIDEOS}", la(&e));
    tuer(&mut e);
    let suite = e.data().join("volumes/maison_site_web/.suite");
    attendre("toutes les vidéos", || la(&e) == VIDEOS && !suite.exists());

    assert_eq!(e.lu("videos/3").as_deref(), Some("x"), "celle du service");
    for i in (0..VIDEOS).filter(|i| *i != 3) {
        let bonne = e.lu(&format!("videos/{i}")) == Some(video(i));
        assert!(bonne, "videos/{i}");
    }
    let m = std::fs::metadata(e.volume().join("videos/7")).unwrap();
    assert_eq!(
        (m.uid(), m.gid(), m.mode(), m.mtime(), m.nlink()),
        (droits.uid(), droits.gid(), droits.mode(), droits.mtime(), 1)
    );
    // Comptées dans la taille du volume.
    let u = ruche_runtime::quota::usage(&e.volume()).unwrap().unwrap();
    assert_eq!(u.limit, Some(64 * MIB));
    assert!((28 * MIB..34 * MIB).contains(&u.used), "{u:?}");
    e.prete();
    e.propre();
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
    let (bien, dit) = restaurer(&e, &["--annuler"], "annuler");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    assert_eq!(e.lu("config/production").as_deref(), Some("abimee"));
}

/// Image PostgreSQL officielle, sous l'utilisateur que `ruche harden` lui donne.
fn image_postgres(reg: &TestRegistry) -> String {
    use common::image::{CONFIG, MANIFEST};
    let d = std::env::var_os("RUCHE_POSTGRES").expect("RUCHE_POSTGRES : dossier de l'image");
    let lire = |digest: &serde_json::Value| {
        let nom = digest.as_str().unwrap().strip_prefix("sha256:").unwrap();
        std::fs::read(Path::new(&d).join(nom)).unwrap()
    };
    let m = std::fs::read(Path::new(&d).join("manifest.json")).unwrap();
    let mut m: serde_json::Value = serde_json::from_slice(&m).unwrap();
    for l in m["layers"].as_array().unwrap() {
        reg.put(l["mediaType"].as_str().unwrap(), lire(&l["digest"]));
    }
    let mut c: serde_json::Value = serde_json::from_slice(&lire(&m["config"]["digest"])).unwrap();
    c["config"]["User"] = "70:70".into();
    let c = serde_json::to_vec(&c).unwrap();
    m["config"]["size"] = c.len().into();
    m["config"]["digest"] = reg.put(CONFIG, c).into();
    let m = reg.put(MANIFEST, serde_json::to_vec(&m).unwrap());
    format!("{}/test/postgres@{m}", reg.registry())
}

/// Un service PostgreSQL, réglé comme dans le guide.
fn postgres(reg: &TestRegistry) -> String {
    let export = r#"["bash", "-o", "pipefail", "-c", "pg_dumpall -U postgres --clean --if-exists --restrict-key=ruche | grep -vE '^(CREATE|ALTER|DROP) ROLE (IF EXISTS )?postgres( |;)'"]"#;
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"base\"\nnamespace = \"maison/site\"\nports = [5432]\n[image]\nref = \"{}\"\n[resources]\ncpu = \"2\"\nmemory = \"512Mi\"\n[probe]\ntcp = true\nport = 5432\nstart_period = \"5m\"\n[env]\nPOSTGRES_HOST_AUTH_METHOD = \"trust\"\nPOSTGRES_DB = \"app\"\nPGDATA = \"/var/lib/postgresql/data/pgdata\"\n[volumes.data]\npath = \"/var/lib/postgresql/data\"\n[load]\ncommand = [\"psql\", \"-U\", \"postgres\", \"-d\", \"postgres\", \"-v\", \"ON_ERROR_STOP=1\"]\n[sauvegarde]\nvers = [\"coffre\"]\nexport = {export}\n",
        image_postgres(reg)
    )
}

/// Une vraie base, créée par `POSTGRES_DB` : rechargée à part, comparée, échangée.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn postgres_comes_back_identical() {
    let reg = TestRegistry::start().await;
    let e = Essai::avec(&reg, ext4_de("3G")).await;
    e.appliquer(&postgres(&reg));
    let prete = || {
        let debut = Instant::now();
        loop {
            let (_, v) = e.ruche(&["status", "--json"]);
            let v: serde_json::Value = serde_json::from_str(&v).unwrap_or_default();
            if v["services"][0]["pretes"] == 1 {
                return;
            }
            let trop = debut.elapsed() > Duration::from_secs(600);
            assert!(!trop, "{v}\n{}", log_of(&e.data()));
            std::thread::sleep(Duration::from_secs(1));
        }
    };
    let sql = |texte: &str| {
        let f = e.donnees.mnt.path().join("x.sql");
        std::fs::write(&f, texte).unwrap();
        let f = f.display().to_string();
        let (bien, dit) = e.ruche(&["load", "base", "-n", "maison/site", "-f", &f]);
        assert!(bien, "{dit}\n{}", log_of(&e.data()));
        dit
    };
    let copier = || {
        let (bien, dit) = e.ruche(&["sauvegarde", "lancer", "base", "-n", "maison/site"]);
        assert!(bien, "{dit}\n{}", log_of(&e.data()));
        e.restic(&["dump", "latest", "/export"])
    };
    prete();
    sql(
        "CREATE ROLE lecteur LOGIN PASSWORD 'x';\n\\c app\nCREATE TABLE t (id serial PRIMARY KEY, mot text NOT NULL);\nINSERT INTO t (mot) SELECT 'mot ' || g || E'\\n\\tété' FROM generate_series(1, 5000) g;\nCREATE INDEX ON t (mot);\nGRANT SELECT ON t TO lecteur;\nCREATE DATABASE autre;\n",
    );
    let avant = copier();
    assert!(avant.len() > 50_000, "{}", avant.len());
    sql("DROP DATABASE autre;\n\\c app\nDROP TABLE t;\nCREATE TABLE apres (x int);\n");

    let (bien, dit) = restaurer_nomme(&e, "base", &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    assert!(
        dit.contains("contenu identique à la copie") && !dit.contains('⚠'),
        "{dit}"
    );
    eprintln!("{dit}");
    prete();
    assert!(sql("\\c app\nSELECT count(*) FROM t;\n").contains("5000"));
    let apres = copier();
    let (avant, apres) = (
        String::from_utf8(avant).unwrap(),
        String::from_utf8(apres).unwrap(),
    );
    for (a, b) in avant.lines().zip(apres.lines()) {
        assert_eq!(a, b);
    }
    assert_eq!(
        avant.len(),
        apres.len(),
        "nouvel export identique à l'octet"
    );
    e.propre();
}
