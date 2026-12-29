//! Processeur et débit partagés par équipe, avec de vrais conteneurs. Root
//! requis : lancé dans la VM par `scripts/it-vm.sh test -p ruche --test partage`.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

struct Banc {
    reg: TestRegistry,
    data: PathBuf,
    objs: PathBuf,
    miroir: String,
    parts: Vec<String>,
    // Dans l'ordre : les conteneurs meurent avant que leur disque ne parte.
    d: Option<Daemon>,
    _purge: Purge,
    _fs: Ext4,
}

impl Banc {
    async fn neuf(fs: Ext4) -> Self {
        let reg = TestRegistry::start().await;
        let miroir = format!("{0}=http://{0}", reg.registry());
        Purge::now();
        let data = fs.mnt.path().join("data");
        let mut b = Banc {
            reg,
            objs: fs.mnt.path().join("objs"),
            parts: init(&data),
            data,
            miroir,
            d: None,
            _purge: Purge,
            _fs: fs,
        };
        b.demarrer();
        b
    }

    fn demarrer(&mut self) {
        let d = Daemon::start(&self.data, &["--miroir", &self.miroir]);
        unlock(&d.socket, &self.parts);
        self.d = Some(d);
    }

    fn socket(&self) -> &Path {
        &self.d.as_ref().unwrap().socket
    }

    fn run(&self, args: &[&str]) -> String {
        let o = ruche(self.socket(), args);
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{args:?} : {err}");
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn poser(&self, objets: &[String]) {
        let noms: Vec<_> = (0..objets.len()).map(|i| format!("{i:02}.toml")).collect();
        let f = noms.iter().map(String::as_str).zip(objets.iter().cloned());
        apply(self.socket(), &self.objs, &f.collect::<Vec<_>>());
    }

    fn attendre(&self, quoi: &str, f: impl Fn() -> bool) {
        let debut = Instant::now();
        while !f() {
            let tard = debut.elapsed() > Duration::from_secs(240);
            assert!(
                !tard,
                "{quoi}\n{}\n{}",
                self.run(&["status"]),
                log_of(&self.data)
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// L'instance d'un service, si elle est seule et répond.
    fn instance(&self, service: &str) -> Option<String> {
        let debut = format!("{service}-");
        let mut siennes = instances(&self.data).into_iter();
        let (id, addr) = siennes.find(|(id, _)| id.starts_with(&debut))?;
        let seule = siennes.all(|(id, _)| !id.starts_with(&debut));
        (seule && get(addr, "/").is_some_and(|(s, _)| s == 200)).then_some(id)
    }

    fn prete(&self, service: &str) -> String {
        self.attendre(service, || self.instance(service).is_some());
        self.instance(service).unwrap()
    }

    fn equipe(&self, nom: &str, quota: &str) -> String {
        let r = self.reg.registry();
        format!(
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"plateforme\"\nregistres = [\"{r}\"]\n[images]\nniveau = \"compat\"\n{quota}"
        )
    }
}

fn projet(equipe: &str, nom: &str, quota: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"{nom}\"\nnamespace = \"{equipe}\"\n{quota}"
    )
}

fn service(ns: &str, nom: &str, image: &str, suite: &str) -> String {
    format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"{ns}\"\nports = [8080]\n[image]\nref = \"{image}\"\n[resources]\ncpu = \"4\"\nmemory = \"128Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\ninterval = \"1s\"\ntimeout = \"30s\"\nstart_period = \"60s\"\n{suite}"
    )
}

fn cg(chemin: &str) -> PathBuf {
    Path::new(CGROUP).join(chemin)
}

fn lire(cg: &Path, f: &str) -> String {
    std::fs::read_to_string(cg.join(f)).unwrap_or_default()
}

fn procs(chemin: &str) -> String {
    lire(&cg(chemin), "cgroup.procs")
}

/// Un compteur `clé valeur`, ou `clé=valeur`.
fn compteur(cg: &Path, f: &str, cle: &str) -> u64 {
    let t = lire(cg, f);
    let mut mots = t.split([' ', '\n', '=']).skip_while(|m| *m != cle);
    mots.nth(1).and_then(|n| n.parse().ok()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_quota_groups_the_next_instances_without_touching_the_others() {
    let mut b = Banc::neuf(ext4()).await;
    let image = probe_image(&b.reg, "1000");
    // La sonde lance un programme dans l'instance : `exec` doit la trouver.
    let service = |ns: &str, nom: &str, image: &str, suite: &str| {
        let http = "http = \"/\"\nport = 8080";
        let exec = "exec = [\"/probe\", \"__probe\", \"get\", \"8080\", \"/\"]";
        service(ns, nom, image, suite).replace(http, exec)
    };
    let prets = |b: &Banc| {
        let v: serde_json::Value = serde_json::from_str(&b.run(&["status", "--json"])).unwrap();
        let tous = v["services"].as_array().unwrap();
        tous.iter().all(|s| s["pretes"] == 1)
    };
    let web = service("a", "web", &image, "");
    b.poser(&[b.equipe("a", ""), projet("a", "p", ""), web.clone()]);
    let web1 = b.prete("web");
    let dossier = b.data.join("instances");
    let pid = |id: &str| {
        let pid = std::fs::read_to_string(dossier.join(id).join("pid")).unwrap();
        pid.trim().to_owned()
    };
    let avant = pid(&web1);
    assert!(!procs(&web1).is_empty(), "sans quota, rien ne change");

    // Le quota arrive : celle qui tourne reste où elle est.
    b.poser(&[b.equipe("a", "[quota]\ncpu = \"2\"\n")]);
    b.attendre("groupe", || {
        lire(&cg("eq.a"), "cpu.max") == "200000 100000\n"
    });
    assert_eq!(lire(&cg("eq.a"), "cpu.weight"), "200\n");
    assert_eq!(pid(&web1), avant);
    assert!(!procs(&web1).is_empty());

    // La suivante y entre, avec ses conteneurs ajoutés ; un projet a sa part.
    let annexe = format!(
        "[containers.cache]\nimage = \"{image}\"\ncpu = \"200m\"\nmemory = \"32Mi\"\nprobe_tcp = 9000\nargs = [\"/probe\", \"__probe\", \"http\", \"9000\"]\n"
    );
    let pod = service("a", "pod", &image, &annexe);
    b.poser(&[
        projet("a", "p", "[quota]\ncpu = \"500m\"\n"),
        pod,
        service("a/p", "site", &image, ""),
    ]);
    let (pod1, site1) = (b.prete("pod"), b.prete("site"));
    assert!(!procs(&format!("eq.a/{pod1}")).is_empty());
    let dans = |g: &str| {
        let tous = std::fs::read_dir(cg(g)).unwrap().flatten();
        tous.filter(|e| e.path().is_dir()).count()
    };
    assert_eq!(
        dans("eq.a"),
        3,
        "le pod, son conteneur ajouté, et le projet"
    );
    assert!(!procs(&format!("eq.a/pr.p/{site1}")).is_empty());
    assert_eq!(lire(&cg("eq.a/pr.p"), "cpu.max"), "50000 100000\n");

    // Tout marche des deux côtés, et Ruche les retrouve en repartant.
    let marche = |b: &Banc| {
        b.attendre("sondes", || prets(b));
        for (s, ns) in [("web", "a"), ("pod", "a"), ("site", "a/p")] {
            b.attendre(s, || b.instance(s).is_some());
            assert!(b.run(&["logs", s, "-n", ns]).contains("écoute sur"), "{s}");
        }
    };
    marche(&b);
    let inits = || {
        let ids = [(&web1, ""), (&pod1, "eq.a/"), (&site1, "eq.a/pr.p/")];
        ids.map(|(id, groupe)| {
            let (pid, la) = (pid(id), procs(&format!("{groupe}{id}")));
            assert!(la.lines().any(|p| p == pid), "{id} : {pid} absent de {la}");
            pid
        })
    };
    let vivants = inits();
    b.d.take().unwrap().stop();
    b.demarrer();
    marche(&b);
    assert_eq!(inits(), vivants, "aucun redémarrage");

    // Remplacée, `web` rejoint les autres ; l'ancienne ne laisse rien.
    b.poser(&[web.replace("128Mi", "96Mi").replace("\"4\"", "\"3\"")]);
    b.run(&["restart", "web", "-n", "a"]);
    b.attendre("web groupé", || {
        b.instance("web")
            .is_some_and(|i| i != web1 && !procs(&format!("eq.a/{i}")).is_empty())
    });
    b.attendre("ancien cgroup retiré", || !cg(&web1).exists());

    // Quota changé, puis retiré : tout de suite, sans redémarrage.
    let web2 = b.prete("web");
    let avant = pid(&web2);
    b.poser(&[b.equipe("a", "[quota]\ncpu = \"1500m\"\ndebit_disque = \"5Mi\"\n")]);
    b.attendre("quota changé", || {
        lire(&cg("eq.a"), "cpu.max") == "150000 100000\n"
    });
    b.attendre("débit posé", || {
        lire(&cg("eq.a"), "io.max").contains("wbps=5242880")
    });
    println!("{}", b.run(&["quota"]));
    assert!(b.run(&["quota", "a"]).contains("5 Mio/s"));
    assert!(!b.run(&["status"]).contains("non imposé"));
    b.poser(&[b.equipe("a", ""), projet("a", "p", "")]);
    b.attendre("quota retiré", || {
        lire(&cg("eq.a"), "cpu.max") == "max 100000\n"
    });
    b.attendre("débit levé", || lire(&cg("eq.a"), "io.max").is_empty());
    assert_eq!(pid(&web2), avant);
    assert!(!procs(&format!("eq.a/{web2}")).is_empty());

    // Le groupe part avec sa dernière instance.
    for (s, ns) in [("web", "a"), ("pod", "a"), ("site", "a/p")] {
        b.run(&["stop", s, "-n", ns]);
    }
    b.attendre("groupes retirés", || !cg("eq.a").exists());
}

/// Huit services d'une équipe contre un seul d'une autre, au même quota.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_greedy_team_leaves_the_others_their_share() {
    let b = Banc::neuf(ext4()).await;
    let image = probe_image_cmd(&b.reg, "1000", "calcul", &["http-occuper", "8080", "4"]);
    let quota = "[quota]\ncpu = \"4\"\n";
    let mut objets = vec![b.equipe("glouton", quota), b.equipe("sobre", quota)];
    objets.push(service("sobre", "seul", &image, ""));
    objets.extend((0..8).map(|i| service("glouton", &format!("g{i}"), &image, "")));
    b.poser(&objets);
    b.attendre("neuf services", || instances(&b.data).len() == 9);
    b.prete("seul");
    let usage = |g: &str| compteur(&cg(g), "cpu.stat", "usage_usec");
    let mut parts = vec![];
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(5));
        let avant = [usage("eq.sobre"), usage("eq.glouton")];
        std::thread::sleep(Duration::from_secs(20));
        let [s, g] = [usage("eq.sobre") - avant[0], usage("eq.glouton") - avant[1]];
        parts.push(100 * s / (s + g));
    }
    println!("part du service seul : {parts:?} %");
    assert!(parts.iter().all(|p| *p >= 40), "{parts:?}");
}

/// 99e centile, en microsecondes, de ce que le témoin a mesuré pendant `duree`.
fn p99(b: &Banc, id: &str, duree: Duration) -> (u64, usize) {
    let f = b.data.join("instances").join(id).join("output.log");
    let lignes = || {
        let t = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        let l = t
            .lines()
            .filter_map(|l| l.rsplit_once("fsync ")?.1.parse().ok());
        l.collect::<Vec<u64>>()
    };
    let avant = lignes().len();
    std::thread::sleep(duree);
    let mut v = lignes().split_off(avant);
    v.sort_unstable();
    (v[v.len() * 99 / 100], v.len())
}

async fn debit(fs: Ext4, nom: &str) {
    let b = Banc::neuf(fs).await;
    let ecrit = &["http-ecrire", "8080", "/data/gros", "200"];
    let ecrit = probe_image_cmd(&b.reg, "1000", "ecrit", ecrit);
    let base = &["http-confirmer", "8080", "/data/base"];
    let base = probe_image_cmd(&b.reg, "1000", "base", base);
    let volume = "[volumes.data]\npath = \"/data\"\n";
    b.poser(&[
        b.equipe("bavard", "[quota]\ndebit_disque = \"20Mi\"\n"),
        b.equipe("sobre", ""),
        service("sobre", "base", &base, volume),
    ]);
    let id = b.prete("base");
    let libre = p99(&b, &id, Duration::from_secs(30));
    b.poser(&[service("bavard", "ecrit", &ecrit, volume)]);
    b.prete("ecrit");
    let mesurer = || {
        let ecrits = || compteur(&cg("eq.bavard"), "io.stat", "wbytes");
        let (avant, debut) = (ecrits(), Instant::now());
        let attente = p99(&b, &id, Duration::from_secs(30));
        let fait = (ecrits() - avant) as f64 / debut.elapsed().as_secs_f64();
        ((fait / f64::from(1 << 20) * 10.0).round() / 10.0, attente)
    };
    std::thread::sleep(Duration::from_secs(10));
    let (debits, pleins): (Vec<_>, Vec<_>) = (0..3).map(|_| mesurer()).unzip();
    // Pour comparer : le même voisin, sans plafond.
    b.poser(&[b.equipe("bavard", "")]);
    b.attendre("plafond levé", || {
        lire(&cg("eq.bavard"), "io.max").is_empty()
    });
    std::thread::sleep(Duration::from_secs(5));
    let sans = mesurer();
    println!(
        "{nom} : débit {debits:?} Mio/s ; fsync p99 (µs, nombre) : libre {libre:?}, plafonné {pleins:?}, sans plafond {sans:?}"
    );
    assert!(debits.iter().all(|d| *d <= 22.0 && *d > 5.0), "{debits:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn limit_holds_for_buffered_writes() {
    debit(ext4(), "fichier").await;
}

/// Une image se range sur le disque sans attendre ce qu'une équipe plafonnée y
/// écrit encore.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn a_capped_team_never_delays_the_images_of_others() {
    let b = Banc::neuf(ext4()).await;
    let ecrit = &["http-ecrire", "8080", "/data/gros", "200"];
    let ecrit = probe_image_cmd(&b.reg, "1000", "ecrit", ecrit);
    let volume = "[volumes.data]\npath = \"/data\"\n";
    let outils = ["/usr/bin/python3", "/usr/bin/perl"].map(|p| tools_image(&b.reg, "outils", &[p]));
    b.poser(&[
        b.equipe("bavard", "[quota]\ndebit_disque = \"5Mi\"\n"),
        b.equipe("sobre", ""),
    ]);
    let tirer = |nom: &str, image: &str| {
        let debut = Instant::now();
        b.poser(&[service("sobre", nom, image, "")]);
        b.attendre(nom, || {
            instances(&b.data).iter().any(|(id, _)| id.starts_with(nom))
        });
        debut.elapsed().as_secs_f32()
    };
    let libre = tirer("un", &outils[0]);
    b.poser(&[service("bavard", "ecrit", &ecrit, volume)]);
    b.prete("ecrit");
    std::thread::sleep(Duration::from_secs(15));
    let gene = tirer("deux", &outils[1]);
    println!("image installée : disque libre {libre} s, voisin plafonné {gene} s");
    assert!(gene < 2.0 * libre + 5.0);
}

/// Une image trop grosse est refusée sans rien arrêter, et le volume du voisin
/// se remplit jusqu'à sa taille.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn an_image_never_takes_room_promised_to_volumes() {
    let fs = ext4();
    fs.add_quotas();
    let b = Banc::neuf(fs).await;
    let volume = "[volumes.data]\npath = \"/data\"\nsize = \"260Mi\"\n";
    let base = |action: &[&str]| {
        let i = probe_image_cmd(&b.reg, "1000", "base", action);
        service("sobre", "base", &i, volume)
    };
    let web = |mode: &str, zeros| probe_image_plus(&b.reg, "1000", mode, &["http", "8080"], zeros);
    let libre = || {
        let s = rustix::fs::statvfs(&b.data).unwrap();
        (s.f_bavail * s.f_frsize) >> 20
    };
    b.poser(&[
        b.equipe("sobre", "[quota]\ndisque = \"300Mi\"\n"),
        b.equipe("large", ""),
        base(&["http", "8080"]),
        service("large", "web", &web("web", 0), ""),
    ]);
    b.prete("base");
    let avant = b.prete("web");
    println!("libres : {} Mio, dont 260 promis", libre());

    // Elle tiendrait sur le disque, mais pas à côté de ce qui est promis.
    assert!(libre() > 330, "{} Mio", libre());
    let place = libre();
    b.poser(&[service("large", "web", &web("lourde", 300), "")]);
    b.attendre("refus", || b.run(&["status"]).contains("R0838"));
    println!("{}", b.run(&["status"]));
    assert_eq!(
        b.instance("web"),
        Some(avant.clone()),
        "l'ancienne sert toujours"
    );
    let rendu = libre();
    assert!(rendu + 5 > place, "{rendu} Mio libres, {place} avant");
    let o = ruche(
        b.socket(),
        &["image", "check", &web("lourde", 300), "-n", "large"],
    );
    let dit = String::from_utf8_lossy(&o.stderr).into_owned();
    println!("{dit}");
    assert!(!o.status.success() && dit.contains("R0838"), "{dit}");
    b.poser(&[service("large", "web", &web("web", 0), "")]);
    b.attendre("retour", || !b.run(&["status"]).contains("R0838"));

    // Une base de données non plus ne s'arrête pas pour rien.
    let base_avant = b.prete("base");
    let lourde = web("lourde", 300);
    b.poser(&[service("sobre", "base", &lourde, volume)]);
    b.attendre("refus", || b.run(&["status"]).contains("R0838"));
    std::thread::sleep(Duration::from_secs(15));
    println!("{}", b.run(&["status"]));
    assert_eq!(
        b.instance("base"),
        Some(base_avant.clone()),
        "elle sert toujours"
    );
    b.poser(&[base(&["http", "8080"])]);
    b.attendre("retour", || !b.run(&["status"]).contains("R0838"));
    assert_eq!(b.instance("base"), Some(base_avant));

    // Une image oubliée part avant de refuser la suivante.
    let vieille = web("vieille", 90);
    b.run(&["image", "check", &vieille, "-n", "large"]);
    let hex = vieille.rsplit(':').next().unwrap();
    let note = b.data.join(format!("images/images/sha256/{hex}.json"));
    let hier = std::time::SystemTime::now() - Duration::from_secs(86400);
    let f = std::fs::File::open(&note).unwrap();
    f.set_modified(hier).unwrap();
    b.poser(&[service("large", "web", &web("neuve", 110), "")]);
    b.attendre("neuve", || b.instance("web").is_some_and(|i| i != avant));
    assert!(!note.exists(), "l'ancienne image est partie");

    // Le voisin remplit son volume : rien ne lui manque.
    b.poser(&[base(&["http-ecrire", "8080", "/data/gros", "250"])]);
    let gros = || {
        let d = std::fs::read_dir(b.data.join("volumes/sobre_base/data")).unwrap();
        let d = d.flatten().map(|e| e.metadata().map_or(0, |m| m.len()));
        d.max().unwrap_or(0) >> 20
    };
    b.attendre("volume plein", || gros() == 250);
    std::thread::sleep(Duration::from_secs(5));
    let journal = b.run(&["logs", "base", "-n", "sobre"]);
    println!("libres : {} Mio, volume {} Mio\n{journal}", libre(), gros());
    assert!(!journal.contains("écriture :"), "{journal}");
}

/// Un disque neuf de 3 Gio, dans un fichier.
struct Disque {
    dev: String,
    _dir: tempfile::TempDir,
}

fn sh(c: &str) -> String {
    let o = std::process::Command::new("sh").args(["-ec", c]).output();
    let o = o.unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{c} : {err}");
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
}

impl Disque {
    fn neuf() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("disque.img");
        let dev = sh(&format!(
            "truncate -s 3G {0}; losetup -Pf --show {0}",
            f.display()
        ));
        Disque { dev, _dir: dir }
    }
}

impl Drop for Disque {
    fn drop(&mut self) {
        let c = format!("vgremove -qfy essai; losetup -d {}", self.dev);
        let _ = std::process::Command::new("sh").args(["-c", &c]).output();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn limit_holds_on_a_partition() {
    let d = Disque::neuf();
    sh(&format!(
        "echo 'start=2048, size=2G' | sfdisk -q {0}; udevadm settle",
        d.dev
    ));
    debit(ext4_sur(&format!("{}p1", d.dev)), "partition").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt, LVM : lancé dans la VM (RUCHE_IT=1)"]
async fn limit_holds_on_lvm() {
    let d = Disque::neuf();
    sh(&format!(
        "pvcreate -qffy {0}; vgcreate -q essai {0}; lvcreate -qy -L 2G -n d essai; udevadm settle",
        d.dev
    ));
    debit(ext4_sur("/dev/essai/d"), "LVM").await;
}
