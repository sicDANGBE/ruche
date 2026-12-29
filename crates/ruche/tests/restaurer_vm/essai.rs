//! Essais de restauration d'une vraie base : même chemin que `ruche restaurer`, sans
//! l'échange. La base part lentement si on le demande, pour la regarder ou la tuer.

use std::os::unix::fs::MetadataExt;

use super::*;

const PSQL: &str = "exec psql -U postgres -d postgres -v ON_ERROR_STOP=1";
const LIGNES: &str = "\\c app\nCREATE TABLE t (id serial PRIMARY KEY, mot text NOT NULL);\nINSERT INTO t (mot) SELECT 'mot-prive ' || g FROM generate_series(1, 2000) g;\n";

struct Base {
    e: Essai,
    toml: String,
}

impl Base {
    /// Une base avec ses lignes, pas encore copiée.
    async fn new(reg: &TestRegistry) -> Base {
        let e = Essai::avec(reg, ext4_de("3G")).await;
        let b = Base {
            toml: postgres(reg),
            e,
        };
        b.e.appliquer(&b.toml);
        b.prete();
        let f = b.e.donnees.mnt.path().join("x.sql");
        std::fs::write(&f, LIGNES).unwrap();
        let (bien, dit) = b.ruche(&["load"], &["-f", &f.display().to_string()]);
        assert!(bien, "{dit}\n{}", log_of(&b.e.data()));
        b
    }

    fn ruche(&self, ordre: &[&str], args: &[&str]) -> (bool, String) {
        let tout = [ordre, &["base", "-n", "maison/site"], args].concat();
        self.e.ruche(&tout)
    }

    fn prete(&self) {
        let debut = Instant::now();
        loop {
            let (_, v) = self.e.ruche(&["status", "--json"]);
            let v: serde_json::Value = serde_json::from_str(&v).unwrap_or_default();
            if v["services"][0]["pretes"] == 1 {
                return;
            }
            let trop = debut.elapsed() > Duration::from_secs(600);
            assert!(!trop, "{v}\n{}", log_of(&self.e.data()));
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn copier(&self) {
        let (bien, dit) = self.ruche(&["sauvegarde", "lancer"], &[]);
        assert!(bien, "{dit}\n{}", log_of(&self.e.data()));
    }

    /// Lance un essai et attend son verdict. Aucune donnée n'y est montrée.
    fn essayer(&self) -> (bool, String) {
        let r = self.ruche(&["sauvegarde", "essayer"], &[]);
        eprintln!("{}", r.1);
        assert!(!r.1.contains("mot-prive"), "{}", r.1);
        r
    }

    /// Le `[load]` attend avant de lire : le temps de regarder.
    fn ralentir(&self) {
        let debut = self.toml.find("[load]\n").unwrap();
        let fin = self.toml.find("[sauvegarde]\n").unwrap();
        let lent = format!("[load]\ncommand = [\"bash\", \"-c\", \"sleep 40; {PSQL}\"]\n");
        let toml = [&self.toml[..debut], &lent, &self.toml[fin..]].concat();
        self.e.appliquer(&toml);
        // `[load]` ne relance pas toujours l'instance.
        std::thread::sleep(Duration::from_secs(5));
        self.prete();
    }

    /// Un essai à part, une fois sa base prête : elle attend dans `[load]`.
    fn en_route(&self) -> (Child, String) {
        let mut c = Command::new(bin());
        c.arg("--socket")
            .arg(&self.e.demon.as_ref().unwrap().socket);
        c.args(["sauvegarde", "essayer", "base", "-n", "maison/site"]);
        let c = c.stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        let debut = Instant::now();
        let pid = loop {
            let pids = pids(&PathBuf::from(format!("{CGROUP}-reprise")));
            let nom = |p: &String| std::fs::read_to_string(format!("/proc/{p}/comm"));
            if let Some(p) = pids.iter().find(|p| nom(p).is_ok_and(|n| n == "sleep\n")) {
                break p.clone();
            }
            let trop = debut.elapsed() > Duration::from_secs(600);
            assert!(!trop, "{}", log_of(&self.e.data()));
            std::thread::sleep(Duration::from_millis(200));
        };
        (c.unwrap(), pid)
    }

    /// Volumes neufs, instance et réseau à part : rien ne reste.
    fn propre(&self) {
        self.e.propre();
        let volumes = self.e.data().join("volumes");
        attendre("préparation effacée", || {
            !volumes.join("_neufs/maison_site_base").exists()
        });
        assert!(!volumes.join("_gardes/maison_site_base").exists());
        let reprises = std::fs::read_dir(self.e.data().join("reprises"));
        let reprises = reprises.into_iter().flatten().flatten();
        let reste: Vec<_> = reprises.map(|r| r.path()).collect();
        assert!(reste.is_empty(), "{reste:?}");
        let reseaux = std::fs::read_dir(self.e.data().join("netns"));
        let reseaux = reseaux.into_iter().flatten().flatten();
        let reste: Vec<_> = reseaux
            .map(|r| r.file_name().into_string().unwrap())
            .collect();
        assert!(
            !reste.iter().any(|r| r.starts_with("reprise-")),
            "{reste:?}"
        );
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
        let reste: Vec<_> = mounts.lines().filter(|l| l.contains("reprise-")).collect();
        assert!(reste.is_empty(), "{reste:?}");
    }

    /// Chaque fichier du vrai volume : numéro, taille et date.
    fn volume(&self) -> Vec<(PathBuf, u64, u64, i64)> {
        let mut vus = vec![];
        let mut reste = vec![self.e.data().join("volumes/maison_site_base/data")];
        while let Some(d) = reste.pop() {
            for f in std::fs::read_dir(d).unwrap().flatten() {
                let m = f.metadata().unwrap();
                if m.is_dir() {
                    reste.push(f.path());
                }
                vus.push((f.path(), m.ino(), m.size(), m.mtime_nsec()));
            }
        }
        vus.sort();
        assert!(vus.len() > 100);
        vus
    }
}

/// Processus d'un cgroup et de ceux d'en dessous.
fn pids(cgroup: &Path) -> Vec<String> {
    let mut vus: Vec<String> = procs(cgroup).lines().map(str::to_owned).collect();
    for d in std::fs::read_dir(cgroup).into_iter().flatten().flatten() {
        if d.path().is_dir() {
            vus.extend(pids(&d.path()));
        }
    }
    vus
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn good_copy_is_identical() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    let (bien, dit) = b.essayer();
    assert!(
        bien && dit.contains("contenu identique"),
        "{dit}\n{}",
        log_of(&b.e.data())
    );
    let (_, dit) = b.e.ruche(&["sauvegarde"]);
    eprintln!("{dit}");
    assert!(
        dit.contains("ESSAI") && dit.contains("contenu identique"),
        "{dit}"
    );
    let audit = b.e.ruche(&["audit", "list"]).1;
    assert!(audit.contains("sauvegarde-essayer"), "{audit}");
    b.propre();
}

/// La sortie de l'export a été coupée, et sa commande a dit que tout allait bien.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn truncated_export_is_caught() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    let coupe = b.toml.replace(
        "postgres( |;)'\"]",
        "postgres( |;)' | awk '/mot-prive 1500$/{fini=1} !fini'\"]",
    );
    assert_ne!(coupe, b.toml);
    b.e.appliquer(&coupe);
    std::thread::sleep(Duration::from_secs(5));
    b.prete();
    b.copier();
    b.e.appliquer(&b.toml);
    std::thread::sleep(Duration::from_secs(5));
    b.prete();
    let (bien, dit) = b.essayer();
    assert!(!bien && (dit.contains('⚠') || dit.contains('✗')), "{dit}");
    let (_, dit) = b.e.ruche(&["status"]);
    assert!(dit.contains("W1688") || dit.contains("R1687"), "{dit}");
    b.propre();
}

/// Un bloc de la copie a changé sur le disque.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn altered_block_is_caught() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    let mut n = 0;
    let data = b.e.disque.mnt.path().join("machine-1-1/data");
    for d in std::fs::read_dir(data).unwrap().flatten() {
        for f in std::fs::read_dir(d.path()).unwrap().flatten() {
            let mut o = std::fs::read(f.path()).unwrap();
            o[10] ^= 0xff;
            std::fs::remove_file(f.path()).unwrap();
            std::fs::write(f.path(), o).unwrap();
            n += 1;
        }
    }
    assert!(n > 0);
    let (bien, dit) = b.essayer();
    assert!(!bien && dit.contains('✗'), "{dit}");
    let (_, dit) = b.e.ruche(&["sauvegarde"]);
    eprintln!("{dit}");
    assert!(dit.contains("R1687"), "{dit}");
    b.propre();
}

/// L'image du service ne sait plus recharger cette copie.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn wrong_image_is_caught() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    let l = b.toml.lines().find(|l| l.starts_with("ref = ")).unwrap();
    let autre = b.toml.replace(l, &format!("ref = \"{}\"", b.e.image));
    let autre = autre.replace("port = 5432", "port = 8080");
    b.e.appliquer(&autre.replace("ports = [5432]", "ports = [8080]"));
    let (bien, dit) = b.essayer();
    assert!(!bien && dit.contains('✗') && dit.contains("R1729"), "{dit}");
    b.propre();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn trial_has_no_network() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    b.ralentir();
    let (c, pid) = b.en_route();
    let lu = |f: &str| std::fs::read_to_string(format!("/proc/{pid}/net/{f}")).unwrap();
    let cartes = lu("dev");
    let cartes: Vec<_> = cartes.lines().skip(2).collect();
    assert!(
        cartes.len() == 1 && cartes[0].trim().starts_with("lo:"),
        "{cartes:?}"
    );
    assert_eq!(lu("route").lines().count(), 1, "aucune route");
    let ns = |p: &str| std::fs::read_link(format!("/proc/{p}/ns/net")).unwrap();
    assert_ne!(ns(&pid), ns("self"));
    let o = c.wait_with_output().unwrap();
    let dit = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{dit}\n{}", log_of(&b.e.data()));
    b.propre();
}

/// Arrêté, le service n'écrit plus : son volume ne bouge pas d'un octet.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn trial_never_touches_the_real_volume() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    let (bien, dit) = b.ruche(&["stop"], &[]);
    assert!(bien, "{dit}");
    let apps = PathBuf::from(CGROUP);
    attendre("service arrêté", || pids(&apps).is_empty());
    let avant = b.volume();
    let (bien, dit) = b.essayer();
    assert!(bien, "{dit}\n{}", log_of(&b.e.data()));
    assert_eq!(b.volume(), avant);
    assert!(pids(&apps).is_empty(), "un essai ne le relance pas");
    b.propre();
}

/// Il doit rester 10 % de la mémoire de la machine.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn not_enough_memory_postpones() {
    let reg = TestRegistry::start().await;
    let b = Base::new(&reg).await;
    b.copier();
    let d = tempfile::tempdir().unwrap();
    ok(Command::new("mount")
        .args(["-t", "tmpfs", "-o", "size=95%", "tmpfs"])
        .arg(d.path()));
    let lu = std::fs::read_to_string("/proc/meminfo").unwrap();
    let kib = |n: &str| {
        let l = lu.lines().find(|l| l.starts_with(n)).unwrap();
        l.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap()
    };
    let prendre = kib("MemAvailable:") - kib("MemTotal:") * 13 / 100;
    ok(Command::new("dd")
        .args(["if=/dev/zero", "bs=1M", "status=none"])
        .arg(format!("count={}", prendre / 1024))
        .arg(format!("of={}", d.path().join("plein").display())));
    let (bien, dit) = b.essayer();
    ok(Command::new("umount").arg(d.path()));
    assert!(!bien && dit.contains("10 % de la mémoire"), "{dit}");
    b.propre();
    let (bien, dit) = b.essayer();
    assert!(bien, "{dit}");
}

/// Ruche est tué au milieu : au retour, rien ne traîne, et l'essai suivant réussit.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, image : lancé dans la VM (RUCHE_IT=1, RUCHE_POSTGRES)"]
async fn trial_leaves_nothing_behind() {
    let reg = TestRegistry::start().await;
    let mut b = Base::new(&reg).await;
    b.copier();
    b.ralentir();
    let (mut c, _) = b.en_route();
    let neufs = b.e.data().join("volumes/_neufs/maison_site_base");
    assert!(neufs.is_dir());
    let pid = b.e.demon.as_ref().unwrap().pid().to_string();
    ok(Command::new("kill").args(["-KILL", &pid]));
    assert!(!c.wait().unwrap().success());
    b.e.demon = None;
    b.e.demarrer();
    b.prete();
    b.propre();

    // Une copie qui commence le coupe, et n'attend pas.
    let (c, _) = b.en_route();
    b.copier();
    let o = c.wait_with_output().unwrap();
    let dit = String::from_utf8_lossy(&o.stdout);
    assert!(!o.status.success() && dit.contains("passe avant"), "{dit}");
    b.propre();
    let (bien, dit) = b.essayer();
    assert!(bien, "{dit}\n{}", log_of(&b.e.data()));
}
