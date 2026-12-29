//! Un disque NFS, avec le vrai montage et le serveur du noyau. Rien n'est joué : sans
//! NFS dans ce noyau, ces essais échouent.

use super::serveur::remonter;
use super::*;

/// Réglage du serveur, le temps d'un essai.
const REGLAGE: &str = "/etc/nfs.conf.d/ruche-essai.conf";
const NAS: &str = "[sauvegarde]\nvers = [\"nas\"]\n";
const LISIBLE: &str = "une-phrase-tout-a-fait-lisible";

/// Un serveur NFS sur cette machine, avec un seul export.
struct Nas {
    disque: Ext4,
}

fn sh(quoi: &str) {
    ok(Command::new("sh").args(["-c", quoi]));
}

impl Nas {
    /// `root` y est ramené à `nobody`, comme par défaut partout.
    fn new() -> Nas {
        let disque = ext4_de("2G");
        let n = Nas { disque };
        sh("systemctl start nfs-server");
        let d = n.export();
        sh(&format!(
            "chown nobody {d} && chmod 700 {d} && exportfs -o rw,sync,no_subtree_check 127.0.0.1:{d}"
        ));
        n
    }

    /// De même, sans ces versions du protocole.
    fn sans(versions: &[&str]) -> Nas {
        let non: String = versions.iter().map(|v| format!("vers{v}=n\n")).collect();
        std::fs::create_dir_all("/etc/nfs.conf.d").unwrap();
        std::fs::write(REGLAGE, format!("[nfsd]\n{non}")).unwrap();
        let n = Nas::new();
        let la = std::fs::read_to_string("/proc/fs/nfsd/versions").unwrap();
        for v in versions {
            assert!(la.contains(&format!("-{v}")), "{la}");
        }
        n
    }

    fn export(&self) -> String {
        self.disque.mnt.path().display().to_string()
    }

    fn declarer(&self, e: &Essai) {
        e.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"nas\"\nnamespace = \"plateforme\"\ntype = \"nfs\"\nserveur = \"127.0.0.1\"\nexport = \"{}\"\nusage = \"sauvegarde\"\n",
            self.export()
        ));
    }

    /// Il ne répond plus à rien, sans fermer aucune connexion.
    fn couper(&self) {
        sh(
            "nft 'add table inet muet; add chain inet muet entree { type filter hook input priority -300; }; add rule inet muet entree tcp dport 2049 drop'",
        );
    }

    fn rendre(&self) {
        let _ = Command::new("nft")
            .args(["delete", "table", "inet", "muet"])
            .stderr(Stdio::null())
            .status();
    }
}

impl Drop for Nas {
    fn drop(&mut self) {
        self.rendre();
        let ou = format!("127.0.0.1:{}", self.export());
        let _ = Command::new("exportfs").args(["-u", &ou]).status();
        // Il garderait le disque ouvert.
        let _ = Command::new("systemctl")
            .args(["stop", "nfs-server"])
            .status();
        let _ = std::fs::remove_file(REGLAGE);
    }
}

fn montages(pid: &str) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/mountinfo")).unwrap_or_default()
}

/// Un volume qui n'en finit pas : il n'a que des trous.
fn sans_fin(e: &Essai) {
    let gros = std::fs::File::create(e.volume().join("gros")).unwrap();
    gros.set_len(1 << 40).unwrap();
}

/// Attend que des données arrivent sur le serveur.
fn en_route(nas: &Nas) {
    let place = || rustix::fs::statvfs(nas.disque.mnt.path()).unwrap().f_bfree;
    let avant = place();
    // En blocs de 4 Kio : 32 Mio.
    attendre("données", || place() + (8 << 10) < avant);
}

/// De quoi écrire longtemps sur le disque de copie : jamais les mêmes octets.
fn remplir(e: &Essai) {
    let f = e.volume().join("gros").display().to_string();
    sh(&format!("head -c 900M /dev/urandom > {f}"));
}

/// Le serveur n'a rien reçu qui se lise.
fn jamais_en_clair(d: &Path) {
    for f in std::fs::read_dir(d).unwrap().flatten() {
        if f.path().is_dir() {
            jamais_en_clair(&f.path());
            continue;
        }
        let b = std::fs::read(f.path()).unwrap();
        let vu = b.windows(LISIBLE.len()).any(|w| w == LISIBLE.as_bytes());
        assert!(!vu, "{}", f.path().display());
    }
}

/// Bien des NAS s'arrêtent à 4.1 : il suffit. Pas 4.0, et c'est dit.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, serveur NFS : lancé dans la VM (RUCHE_IT=1)"]
async fn nfs_4_1_is_enough_and_4_0_is_not() {
    let reg = TestRegistry::start().await;
    let mut nas = Nas::sans(&["4.2"]);
    let mut e = Essai::new(&reg).await;
    nas.declarer(&e);
    e.service(NAS);
    e.ecrire("x", LISIBLE);
    e.copier();
    let depot = nas.disque.mnt.path().join("machine-1-1");
    e.restic_de(&depot, &["check", "--read-data"]);
    e.ecrire("x", "perdu");
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("x").as_deref(), Some(LISIBLE));

    drop(nas);
    nas = Nas::sans(&["4.1", "4.2"]);
    nas.declarer(&e);
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer", "web", "-n", "maison/site"]);
    assert!(!bien && dit.contains("R1720"), "{dit}");
    assert!(dit.contains("ni NFS 4.2 ni NFS 4.1"), "{dit}");
    assert_eq!(
        std::fs::read_dir(nas.disque.mnt.path())
            .unwrap()
            .flatten()
            .filter(|f| f.file_name() != "lost+found")
            .count(),
        0
    );
    e.demon.take().unwrap().stop();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, serveur NFS : lancé dans la VM (RUCHE_IT=1)"]
async fn nfs_backup_round_trip() {
    let reg = TestRegistry::start().await;
    let nas = Nas::new();
    let mut e = Essai::new(&reg).await;
    nas.declarer(&e);
    e.service(NAS);
    e.ecrire("x", LISIBLE);
    e.copier();
    e.copier();
    let depot = nas.disque.mnt.path().join("machine-1-1");
    e.restic_de(&depot, &["check", "--read-data"]);
    let lu = e.restic_de(&depot, &["dump", "latest", "/data/x"]);
    assert_eq!(lu, LISIBLE.as_bytes());
    jamais_en_clair(nas.disque.mnt.path());

    let (bien, dit) = e.ruche(&["disque"]);
    let dit = dit.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(bien && dit.contains("nas nfs - "), "{dit}");
    assert!(dit.contains("pas d'effacement différé"), "{dit}");

    e.ecrire("x", "perdu");
    let (bien, dit) = restaurer(&e, &[], "restaurer");
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("x").as_deref(), Some(LISIBLE));

    // L'ancien serveur disparaît ; le neuf ne connaît que l'adresse.
    let (bien, dit) = e.ruche(&["sauvegarde", "lancer"]);
    assert!(bien, "{dit}");
    e.demon.take().unwrap().stop();
    Purge::now();
    e.donnees = ext4();
    init(&e.data());
    let nom = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let (a, b) = (e.parts[1].clone(), e.parts[2].clone());
    let ou = format!("nfs://127.0.0.1{}", nas.export());
    let (bien, dit) = remonter(&e, &["--depuis", &*ou], &[&a, &b, nom.trim()]);
    assert!(bien && dit.contains("maison/site/web"), "{dit}");
    e.demarrer();
    let (bien, dit) = remonter(&e, &[], &[]);
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    e.prete();
    assert_eq!(e.lu("x").as_deref(), Some(LISIBLE));
    e.copier();
    let g = std::fs::read_to_string(depot.join("ruche.generation")).unwrap();
    assert_eq!(g, "1\n");
}

/// Ni l'hôte, ni le démon, ni un conteneur ne le voient ; et rien n'en reste.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, serveur NFS : lancé dans la VM (RUCHE_IT=1)"]
async fn mount_is_visible_only_to_coffre() {
    let reg = TestRegistry::start().await;
    let nas = Nas::new();
    let e = Essai::new(&reg).await;
    nas.declarer(&e);
    let (id, _) = e.service(NAS);
    sans_fin(&e);
    let mut client = e.lancer_a_part();
    let coffre = PathBuf::from(CGROUP).join("_coffre-nas");
    let vus = || {
        let pids = procs(&coffre);
        let tous = pids.lines().map(montages);
        tous.filter(|m| m.contains(" /depot ") && m.contains(" nfs4 "))
            .count()
    };
    attendre("montage", || vus() > 0);
    let dedans = procs(&PathBuf::from(CGROUP).join(&id));
    let demon = e.demon.as_ref().unwrap().pid().to_string();
    for pid in ["self", "1", &*demon].into_iter().chain(dedans.lines()) {
        let m = montages(pid);
        assert!(!m.is_empty() && !m.contains(" nfs4 "), "{pid} :\n{m}");
    }
    // Le réseau de l'hôte ne lui est pas laissé avec le montage.
    let reseau = |pid: &str| std::fs::read_link(format!("/proc/{pid}/ns/net")).unwrap();
    let enferme = procs(&coffre);
    let enferme = enferme.lines().last().unwrap();
    assert_ne!(reseau(enferme), reseau("self"));
    std::fs::remove_file(e.volume().join("gros")).unwrap();
    let pid = e.demon.as_ref().unwrap().pid().to_string();
    ok(Command::new("kill").args(["-KILL", &pid]));
    let _ = client.wait().unwrap();
    attendre("démontage", || procs(&coffre).is_empty());
}

/// Serveur coupé en pleine copie : le reste de Ruche ne le sent pas, et il s'arrête quand
/// on le lui demande.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, serveur NFS : lancé dans la VM (RUCHE_IT=1)"]
async fn silent_server_never_blocks_ruche() {
    let reg = TestRegistry::start().await;
    let nas = Nas::new();
    let mut e = Essai::avec(&reg, ext4_de("4G")).await;
    nas.declarer(&e);
    e.service(NAS);
    e.ecrire("x", "x");
    e.copier();
    e.appliquer(&format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"autre\"\nnamespace = \"maison/site\"\nports = [8080]\n[image]\nref = \"{}\"\n[resources]\ncpu = \"100m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[volumes.data]\npath = \"/data\"\n[sauvegarde]\nvers = [\"coffre\"]\n",
        e.image
    ));
    let autre = ["sauvegarde", "lancer", "autre", "-n", "maison/site"];
    let volume = e.data().join("volumes/maison_site_autre/data");
    attendre("autre service", || {
        std::fs::write(volume.join("x"), "x").is_ok() && e.ruche(&autre).0
    });

    remplir(&e);
    let client = e.lancer_a_part();
    en_route(&nas);
    nas.couper();
    let coupe = Instant::now();
    let vite = |quoi: &[&str], max: u64| {
        let debut = Instant::now();
        let r = e.ruche(quoi);
        let duree = debut.elapsed();
        eprintln!("{quoi:?} : {duree:?}");
        assert!(duree < Duration::from_secs(max), "{quoi:?} : {duree:?}");
        r
    };
    assert!(vite(&["status"], 3).0);
    let (bien, dit) = vite(&autre, 20);
    assert!(bien, "{dit}");
    let (_, dit) = vite(&["disque", "mesurer", "nas"], 25);
    assert!(dit.contains('✗') && dit.contains("ne répond plus"), "{dit}");
    let (bien, dit) = vite(&["disque", "mesurer", "coffre"], 5);
    assert!(bien && dit.contains('✓'), "{dit}");

    // La copie est abandonnée, et c'est dit.
    let o = client.wait_with_output().unwrap();
    eprintln!("copie abandonnée {:?} après la coupure", coupe.elapsed());
    let dit = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(!o.status.success() && dit.contains("R1720"), "{dit}");
    let (bien, dit) = vite(&["sauvegarde", "lancer", "web", "-n", "maison/site"], 90);
    assert!(!bien && dit.contains("R1720"), "{dit}");

    // Il revient : rien à réparer.
    nas.rendre();
    std::fs::remove_file(e.volume().join("gros")).unwrap();
    attendre("copie après le retour", || e.lancer().0);
    let depot = nas.disque.mnt.path().join("machine-1-1");
    e.restic_de(&depot, &["check", "--read-data", "--no-lock"]);

    // Coupé de nouveau, et Ruche s'arrête.
    remplir(&e);
    let mut client = e.lancer_a_part();
    en_route(&nas);
    nas.couper();
    std::thread::sleep(Duration::from_secs(2));
    let debut = Instant::now();
    e.demon.take().unwrap().stop();
    eprintln!("arrêt : {:?}", debut.elapsed());
    assert!(
        debut.elapsed() < Duration::from_secs(20),
        "{:?}",
        debut.elapsed()
    );
    let _ = client.wait();
    nas.rendre();
    std::fs::remove_file(e.volume().join("gros")).unwrap();
    e.demarrer();
    attendre("copie après le redémarrage", || e.lancer().0);
}
