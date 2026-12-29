//! Copies d'un service réel : export dans l'instance, arrêt le temps de la
//! copie, volume chiffré, cgroup, et effet sur une page servie. Lancé dans la VM
//! par `scripts/it-vm.sh test -p ruche --test coffre_vm`.

mod common;
#[path = "restaurer_vm/mod.rs"]
mod restaurer;

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

const FICHIERS: &str = "[sauvegarde]\nvers = [\"coffre\"]\n";
const ARRET: &str = "[sauvegarde]\nvers = [\"coffre\"]\narret = true\n";

struct Essai {
    donnees: Ext4,
    disque: Ext4,
    image: String,
    miroir: String,
    parts: Vec<String>,
    /// Le programme du démon : un script peut y ajouter son environnement.
    programme: PathBuf,
    demon: Option<Daemon>,
    _purge: Purge,
}

impl Essai {
    async fn new(reg: &TestRegistry) -> Essai {
        Essai::avec(reg, ext4()).await
    }

    async fn avec(reg: &TestRegistry, donnees: Ext4) -> Essai {
        Essai::sur(reg, donnees, ext4()).await
    }

    async fn sur(reg: &TestRegistry, donnees: Ext4, disque: Ext4) -> Essai {
        assert!(std::env::var_os("RUCHE_IT").is_some());
        let registre = reg.registry();
        Purge::now();
        let data = donnees.mnt.path().join("data");
        let mut e = Essai {
            image: probe_image(reg, "1000"),
            miroir: format!("{registre}=http://{registre}"),
            parts: init(&data),
            programme: bin(),
            donnees,
            disque,
            demon: None,
            _purge: Purge,
        };
        e.demarrer();
        e.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registre}\"]\n[images]\nniveau = \"compat\"\n"
        ));
        e.appliquer(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\n",
        );
        e.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"disque\"\nname = \"coffre\"\nnamespace = \"plateforme\"\ntype = \"vm\"\nmachine = \"ici\"\ndossier = \"{}\"\nusage = \"sauvegarde\"\n",
            e.disque.mnt.path().display()
        ));
        e
    }

    fn data(&self) -> PathBuf {
        self.donnees.mnt.path().join("data")
    }

    fn volume(&self) -> PathBuf {
        self.data().join("volumes/maison_site_web/data")
    }

    fn demarrer(&mut self) {
        self.allumer();
        unlock(&self.demon.as_ref().unwrap().socket, &self.parts);
    }

    /// Démarre, et reste verrouillé.
    fn allumer(&mut self) {
        let miroir = ["--miroir", &self.miroir];
        self.demon = Some(Daemon::start_as(&self.programme, &self.data(), &miroir));
    }

    fn ruche(&self, args: &[&str]) -> (bool, String) {
        let o = ruche(&self.demon.as_ref().unwrap().socket, args);
        let dit = [&o.stdout[..], &o.stderr[..]].concat();
        (
            o.status.success(),
            String::from_utf8_lossy(&dit).into_owned(),
        )
    }

    fn appliquer(&self, toml: &str) {
        let d = self.demon.as_ref().unwrap();
        apply(
            &d.socket,
            &self.donnees.mnt.path().join("objs"),
            &[("o.toml", toml.into())],
        );
    }

    /// Règle la sauvegarde du service, et attend qu'il soit prêt ainsi.
    fn service(&self, sauvegarde: &str) -> (String, Ipv4Addr) {
        self.appliquer(&format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n[image]\nref = \"{}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[volumes.data]\npath = \"/data\"\n{sauvegarde}",
            self.image
        ));
        // Une instance remplacée peut encore être là.
        std::thread::sleep(Duration::from_secs(3));
        self.prete()
    }

    /// Attend que Ruche, et pas seulement la page, dise le service prêt.
    fn prete(&self) -> (String, Ipv4Addr) {
        attendre("service prêt", || {
            let (_, v) = self.ruche(&["status", "--json"]);
            let v: serde_json::Value = serde_json::from_str(&v).unwrap_or_default();
            let services = v["services"].as_array().cloned().unwrap_or_default();
            services.iter().any(|s| s["pretes"].as_u64() == Some(1))
        });
        wait_ready(&self.data())
    }

    fn export(&self, action: &[&str]) -> (String, Ipv4Addr) {
        let c = serde_json::json!([&["/probe", "__probe"], action].concat());
        self.service(&format!("{FICHIERS}export = {c}\n"))
    }

    fn lancer(&self) -> (bool, String) {
        self.ruche(&["sauvegarde", "lancer", "web", "-n", "maison/site"])
    }

    fn lancer_a_part(&self) -> Child {
        let mut c = Command::new(bin());
        c.arg("--socket").arg(&self.demon.as_ref().unwrap().socket);
        c.args(["sauvegarde", "lancer", "web", "-n", "maison/site"]);
        c.stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn restic(&self, args: &[&str]) -> Vec<u8> {
        self.restic_de(&self.disque.mnt.path().join("machine-1-1"), args)
    }

    fn restic_de(&self, depot: &Path, args: &[&str]) -> Vec<u8> {
        let mut cle = Command::new(bin());
        cle.arg("--socket")
            .arg(&self.demon.as_ref().unwrap().socket);
        cle.args(["sauvegarde", "cle"]).stdin(Stdio::piped());
        let mut cle = cle
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let parts = format!("{}\n{}\n", self.parts[0], self.parts[1]);
        std::io::Write::write_all(&mut cle.stdin.take().unwrap(), parts.as_bytes()).unwrap();
        let mot = String::from_utf8(cle.wait_with_output().unwrap().stdout).unwrap();
        let o = Command::new("restic")
            .args(["--no-cache", "-r"])
            .arg(depot)
            .args(args)
            .env("RESTIC_PASSWORD", mot.trim())
            .output()
            .expect("le programme `restic` doit être installé");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        o.stdout
    }

    fn copies(&self) -> usize {
        let v: serde_json::Value =
            serde_json::from_slice(&self.restic(&["snapshots", "--json"])).unwrap();
        v.as_array().unwrap().len()
    }
}

fn attendre(quoi: &str, mut f: impl FnMut() -> bool) {
    let debut = Instant::now();
    while !f() {
        assert!(debut.elapsed() < Duration::from_secs(90), "{quoi} : rien");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn procs(cgroup: &Path) -> String {
    std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn real_service_is_copied_stopped_and_restarted() {
    let reg = TestRegistry::start().await;
    let mut e = Essai::new(&reg).await;
    let cg = PathBuf::from(CGROUP);
    let coffre = cg.join("_coffre-coffre");

    // Fichiers d'un volume chiffré, service arrêté le temps de la copie.
    let (_, addr) = e.service(ARRET);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let contenu = std::fs::read(e.volume().join("x")).unwrap();
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}\n{}", log_of(&e.data()));
    assert_eq!(e.restic(&["dump", "latest", "/data/x"]), contenu);
    e.prete();
    attendre("cgroup rendu", || !coffre.exists());

    // Export dans l'instance ; sa sortie d'erreur reste à part.
    e.export(&["cat", "/data/x"]);
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
    assert_eq!(e.restic(&["dump", "latest", "/export"]), contenu);
    e.export(&["n-existe-pas"]);
    let (bien, dit) = e.lancer();
    assert!(
        !bien && dit.contains("R1722") && dit.contains("code 2 : usage"),
        "{dit}"
    );

    // Ruche s'arrête pendant un export : la commande aussi, pas l'instance.
    let (id, _) = e.export(&["sleep", "600"]);
    let processus = || procs(&cg.join(&id)).lines().count();
    let avant = processus();
    let mut client = e.lancer_a_part();
    attendre("export", || processus() > avant);
    e.demon.take().unwrap().stop();
    attendre("fin de l'export", || processus() == avant);
    assert!(!client.wait().unwrap().success());
    e.demarrer();
    assert_eq!(e.prete().0, id);

    // L'instance meurt pendant l'export.
    let client = e.lancer_a_part();
    attendre("export", || processus() > avant);
    std::fs::write(cg.join(&id).join("cgroup.kill"), "1").unwrap();
    let dit = client.wait_with_output().unwrap().stdout;
    let dit = String::from_utf8_lossy(&dit);
    assert!(dit.contains("R1722") && dit.contains("code 137"), "{dit}");
    assert_eq!(e.copies(), 2, "ni l'export raté, ni l'export coupé");

    // Ruche plante pendant une copie service arrêté.
    e.service(ARRET);
    let gros = std::fs::File::create(e.volume().join("gros")).unwrap();
    gros.set_len(1 << 40).unwrap();
    drop(gros);
    let mut client = e.lancer_a_part();
    // L'arrêt est demandé une fois le dépôt ouvert.
    attendre("arrêt", || instances(&e.data()).is_empty());
    let limite = std::fs::read_to_string(coffre.join("memory.max")).unwrap();
    assert_eq!(limite.trim(), (384 << 20).to_string());
    assert_eq!(procs(&coffre).lines().count(), 2);
    let (_, dit) = e.ruche(&["status"]);
    assert!(dit.contains("arrêté le temps de sa copie"), "{dit}");
    let pid = e.demon.as_ref().unwrap().pid().to_string();
    ok(Command::new("kill").args(["-KILL", &pid]));
    attendre("mort de la copie", || procs(&coffre).is_empty());
    assert!(!client.wait().unwrap().success());
    e.demon = None;
    e.demarrer();
    e.prete();
    assert!(!coffre.exists(), "reste effacé au démarrage");
    std::fs::remove_file(e.volume().join("gros")).unwrap();

    // Service arrêté, clé du volume pas encore chargée : copié quand même.
    let (bien, dit) = e.ruche(&["stop", "web", "-n", "maison/site"]);
    assert!(bien, "{dit}");
    attendre("arrêt", || instances(&e.data()).is_empty());
    e.demon.take().unwrap().stop();
    e.donnees.remount();
    e.demarrer();
    assert!(!e.volume().join("x").exists(), "encore chiffré");
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
    assert_eq!(e.restic(&["dump", "latest", "/data/x"]), contenu);
    assert_eq!(e.copies(), 3);
    // La copie coupée a laissé son verrou, que restic respecte 30 min.
    e.restic(&["check", "--read-data", "--no-lock"]);
}

/// Un conteneur ajouté s'arrête après le principal, et écrit dans le même volume :
/// `arret` les attend tous, puis tous reviennent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn added_containers_stop_for_the_copy_and_come_back() {
    let reg = TestRegistry::start().await;
    let e = Essai::new(&reg).await;
    let ajoute = format!(
        "{ARRET}[containers.cache]\nimage = \"{}\"\ncpu = \"100m\"\nmemory = \"32Mi\"\nargs = [\"/probe\", \"__probe\", \"sleep\", \"600\"]\n[containers.cache.volumes]\ndata = \"/partage\"\n",
        e.image
    );
    let (_, addr) = e.service(&ajoute);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let annexes = || {
        let la = std::fs::read_dir(e.data().join("annexes")).into_iter();
        let ids = la.flatten().flatten().map(|d| d.file_name());
        let tournent = ids.filter(|id| !procs(&PathBuf::from(CGROUP).join(id)).is_empty());
        tournent.collect::<Vec<_>>()
    };
    let avant = annexes();
    assert_eq!(avant.len(), 1);
    // Une copie assez longue pour regarder.
    let gros = std::fs::File::create(e.volume().join("gros")).unwrap();
    gros.set_len(1 << 40).unwrap();
    let mut client = e.lancer_a_part();
    attendre("arrêt", || instances(&e.data()).is_empty());
    assert!(annexes().is_empty(), "le conteneur ajouté tourne encore");
    gros.set_len(0).unwrap();
    let _ = client.wait().unwrap();
    e.prete();
    let apres = annexes();
    assert!(apres.len() == 1 && apres != avant, "{avant:?} {apres:?}");
    std::fs::remove_file(e.volume().join("gros")).unwrap();
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
}

/// Une commande sortie n'a pas toujours fini d'écrire : `cmd > >(gzip -c)`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn export_waits_for_what_the_command_left_behind() {
    let reg = TestRegistry::start().await;
    let e = Essai::new(&reg).await;
    // Il finit d'écrire après elle : tout y est.
    e.export(&["trainer", "groupe", "5"]);
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
    let lu = String::from_utf8(e.restic(&["dump", "latest", "/export"])).unwrap();
    assert!(lu.starts_with("debut\n"), "{lu}");
    assert!(lu.ends_with("goutte\nfin\n"), "copie coupée : {lu}");

    // Un enfant détaché, bavard sur la sortie d'erreur, ne retient rien.
    e.export(&["trainer", "detache", "120"]);
    let debut = Instant::now();
    let (bien, dit) = e.lancer();
    assert!(bien, "{dit}");
    assert!(debut.elapsed() < Duration::from_secs(60), "{debut:?}");
    let lu = e.restic(&["dump", "latest", "/export"]);
    assert_eq!(String::from_utf8_lossy(&lu), "debut\n");

    // Il ne finit pas : rien n'est gardé.
    e.export(&["trainer", "groupe", "600"]);
    let debut = Instant::now();
    let (bien, dit) = e.lancer();
    assert!(!bien && dit.contains("R1722"), "{dit}");
    assert!(dit.contains("30 s après"), "{dit}");
    assert!(debut.elapsed() < Duration::from_secs(90), "{debut:?}");
    assert_eq!(e.copies(), 2);
}

/// Un arrêt propre de Ruche pendant une copie `arret = true` ne laisse pas le
/// service arrêté.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn clean_stop_restarts_the_paused_service() {
    let reg = TestRegistry::start().await;
    let mut e = Essai::new(&reg).await;
    e.service(ARRET);
    let gros = std::fs::File::create(e.volume().join("gros")).unwrap();
    gros.set_len(1 << 40).unwrap();
    drop(gros);
    let mut client = e.lancer_a_part();
    attendre("arrêt", || instances(&e.data()).is_empty());
    e.demon.take().unwrap().stop();
    assert!(!client.wait().unwrap().success());
    let restees = instances(&e.data());
    assert_eq!(restees.len(), 1, "{}", log_of(&e.data()));
    // Ruche la retrouve, sans la remplacer.
    e.demarrer();
    assert_eq!(e.prete().0, restees[0].0);
}

/// Une page servie pendant une copie ne ralentit pas de plus de 10 %.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn served_page_is_not_slowed_down() {
    let reg = TestRegistry::start().await;
    // Chaque copie doit durer plus que les 300 pages.
    let e = Essai::sur(&reg, ext4_de("1G"), ext4_de("4G")).await;
    let (_, addr) = e.service(FICHIERS);
    // Médiane et centile 95 de 300 pages.
    let mesurer = || {
        let mut t: Vec<Duration> = (0..300)
            .map(|_| {
                let debut = Instant::now();
                assert_eq!(get(addr, "/").unwrap().0, 200);
                debut.elapsed()
            })
            .collect();
        t.sort();
        (t[150], t[285])
    };
    mesurer();
    let mut ratios = Vec::new();
    for tour in 0..7 {
        // Un nouveau contenu : la copie a tout à refaire.
        let avant = mesurer();
        let f = format!("{}/gros", e.volume().display());
        ok(Command::new("sh")
            .arg("-c")
            .arg(format!("head -c 300M /dev/urandom > {f}; sync")));
        let mut client = e.lancer_a_part();
        let coffre = PathBuf::from(CGROUP).join("_coffre-coffre");
        attendre("copie", || !procs(&coffre).is_empty());
        std::thread::sleep(Duration::from_millis(500));
        let pendant = mesurer();
        let encore = client.try_wait().unwrap().is_none();
        eprintln!(
            "tour {tour} : seule {avant:?}, pendant {pendant:?}, copie en cours à la fin : {encore}"
        );
        assert!(client.wait().unwrap().success());
        let apres = mesurer();
        eprintln!("  après : {apres:?}");
        if encore {
            let seule = (avant.0 + apres.0).as_secs_f64() / 2.0;
            ratios.push(pendant.0.as_secs_f64() / seule);
        }
    }
    ratios.sort_by(f64::total_cmp);
    eprintln!(
        "ralentissements : {ratios:?} ; médiane {:?}",
        ratios.get(ratios.len() / 2)
    );
    assert!(ratios.len() >= 3, "copie trop courte pour mesurer");
    assert!(ratios[ratios.len() / 2] < 1.10, "{ratios:?}");
}
