//! `ruche server` avec conteneurs : image tirée, réseau du projet, DNS,
//! secret injecté, volume chiffré, redémarrage sans toucher aux conteneurs.
//! Root, cgroup v2 et ext4 `encrypt` requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test node`.

mod common;

use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::image::TestRegistry;
use common::*;

const SECRET: &str = "jeton-tres-secret-42";

/// La valeur résolue d'un secret n'est écrite nulle part dans le dossier de
/// données, conteneur en marche (racines montées et volumes compris).
fn secret_value_absent_from_data_dir(data: &Path) {
    let grep = |motif: &str| {
        Command::new("grep")
            .args(["-rlaF", "-D", "skip", "-e", motif])
            .arg(data)
            .output()
            .unwrap()
    };
    // Témoin : une valeur présente est bien trouvée.
    assert!(!grep("search site.maison").stdout.is_empty());
    let out = grep(SECRET);
    assert!(
        out.stdout.is_empty(),
        "secret en clair dans {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Un autre compte de la VM ne lit pas la spécification d'une instance.
fn spec_unreadable_by_other_user(data: &Path, id: &str) {
    let spec = data.join("instances").join(id).join("spec.json");
    assert!(spec.exists());
    let out = Command::new("cat")
        .arg(&spec)
        .uid(1500)
        .gid(1500)
        .output()
        .unwrap();
    assert!(!out.status.success(), "uid 1500 lit {}", spec.display());
}

/// Le pare-feu du démon ferme l'instance aux comptes ordinaires de la VM.
fn instance_unreachable_by_other_user(addr: Ipv4Addr) {
    let open = |uid: u32| {
        Command::new("timeout")
            .args(["3", "bash", "-c"])
            .arg(format!("exec 3<>/dev/tcp/{addr}/8080"))
            .uid(uid)
            .gid(uid)
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(open(0), Some(0), "root joint {addr}");
    assert_eq!(open(1500), Some(124), "uid 1500 : attente sans réponse");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn server_runs_service_end_to_end() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    // Image : le binaire ruche (statique) en /probe, servi par un registre local.
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");

    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let files: [(&str, String); 4] = [
        (
            "a-maison.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            ),
        ),
        (
            "b-site.toml",
            "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"site\"\nnamespace = \"maison\"\n"
                .to_string(),
        ),
        (
            "c-secret.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"maison/site\"\nvaleur = \"{SECRET}\"\n"
            ),
        ),
        (
            "d-web.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n\n[image]\nref = \"{image_ref}\"\n\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\n[probe]\nhttp = \"/\"\nport = 8080\n\n[env]\nTOKEN = {{ secret = \"jeton\" }}\nMODE = \"test\"\n\n[volumes.data]\npath = \"/data\"\n"
            ),
        ),
    ];
    apply(&d.socket, &fs.mnt.path().join("objs"), &files);

    let (id, addr) = wait_ready(&data);
    assert!(id.starts_with("web-"), "{id}");
    assert_eq!(get(addr, "/env/TOKEN").unwrap(), (200, SECRET.to_string()));
    assert_eq!(get(addr, "/env/MODE").unwrap(), (200, "test".to_string()));
    // Seul chemin vers l'extérieur : le proxy, annoncé à l'application.
    let gateway = Ipv4Addr::from(u32::from(addr) & 0xffff_ff00 | 1);
    let proxy = format!("http://{gateway}:3128");
    assert_eq!(get(addr, "/env/HTTPS_PROXY").unwrap(), (200, proxy));
    let direct = get(addr, "/env/NO_PROXY").unwrap().1;
    assert!(direct.split(',').any(|n| n == "web"), "{direct}");
    // DNS du projet (le nom complet n'est pas dans /etc/hosts).
    // Le nom n'apparaît qu'une fois l'instance déclarée prête par la sonde.
    let start = Instant::now();
    loop {
        let r = get(addr, "/resolve/web.site.maison.ruche.internal").unwrap();
        if r == (200, addr.to_string()) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "résolution par le DNS de la passerelle : {r:?}\n{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(
        std::fs::read_to_string(data.join("instances").join(&id).join("resolv.conf")).unwrap(),
        format!(
            "nameserver {}\nsearch site.maison.ruche.internal\noptions ndots:1\n",
            gateway
        )
    );
    // Volume chiffré, donné à l'utilisateur de l'image (uid 1000), époque posée.
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let vol = data.join("volumes/maison_site_web/data");
    assert!(vol.join("x").exists(), "{}", vol.display());
    assert_eq!(
        std::fs::read_to_string(data.join("volumes/maison_site_web/data.fence")).unwrap(),
        "1"
    );
    // Sans `envol`, les noms extérieurs ne se résolvent pas.
    assert_eq!(get(addr, "/resolve/exemple.org").unwrap().0, 502);
    // Secret absent du journal d'audit et de l'état lisible.
    let audit = std::fs::read(data.join("audit.log")).unwrap();
    assert!(!audit.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()));
    spec_unreadable_by_other_user(&data, &id);
    secret_value_absent_from_data_dir(&data);
    let out = ruche(&d.socket, &["get", "service", "web", "-n", "maison/site"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains(SECRET));
    // Pare-feu en place.
    if let Ok(o) = Command::new("nft")
        .args(["list", "table", "inet", "ruche"])
        .output()
    {
        assert!(o.status.success(), "table nft absente");
    }
    instance_unreachable_by_other_user(addr);

    // Redémarrage du démon : le conteneur continue, il est repris tel quel.
    d.stop();
    assert_eq!(
        get(addr, "/").unwrap().0,
        200,
        "conteneur vivant sans démon"
    );
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        instances(&data),
        vec![(id.clone(), addr)],
        "verrouillé : repris, pas recréé"
    );
    unlock(&d.socket, &shares[1..]);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(
        instances(&data),
        vec![(id.clone(), addr)],
        "déverrouillé : toujours la même instance"
    );
    assert_eq!(get(addr, "/env/TOKEN").unwrap().1, SECRET);

    // Suppression : instance arrêtée et nettoyée.
    let out = ruche(
        &d.socket,
        &["delete", "service", "web", "-n", "maison/site"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let start = Instant::now();
    while !instances(&data).is_empty() || data.join("instances").join(&id).exists() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "instance non supprimée\n{}",
            log_of(&data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(get(addr, "/").is_none(), "plus rien n'écoute");
    assert!(
        !Path::new(CGROUP).join(&id).exists(),
        "cgroup de l'instance retiré"
    );
    d.stop();
}

/// Commande de démarrage, sonde `exec` et chargement de données.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn load_exec_probe_and_start_command() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let reg = TestRegistry::start().await;
    // Par défaut l'image attend sans écouter : seul `args` la fait répondre.
    let image_ref = probe_image_cmd(&reg, "1000", "db", &["sleep", "600"]);
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&d.socket, &shares);

    let service = |probe: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"db\"\nnamespace = \"maison\"\nports = [8080]\ncommand = [\"/probe\", \"__probe\"]\nargs = [\"http\", \"8080\"]\n[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"500m\"\nmemory = \"64Mi\"\n[probe]\nexec = [\"/probe\", \"__probe\", {probe}]\ninterval = \"2s\"\n[env]\nMODE = \"test\"\n[volumes.data]\npath = \"/data\"\n[load]\ncommand = [\"/probe\", \"__probe\", \"recevoir\", \"/data/recu\"]\n"
        )
    };
    let files = [
        (
            "a.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            ),
        ),
        ("b.toml", service("\"env\", \"MODE\"")),
    ];
    let objs = fs.mnt.path().join("objs");
    apply(&d.socket, &objs, &files);
    let (_, addr) = wait_ready(&data);

    // Prête : la sonde a vu l'environnement du service.
    let ready = |want: bool| {
        let start = Instant::now();
        loop {
            let o = ruche(&d.socket, &["status", "-n", "maison", "--json"]);
            let v = String::from_utf8_lossy(&o.stdout).to_string();
            if o.status.success() && v.contains("\"pretes\": 1") == want {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{v}\n{}",
                log_of(&data)
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    ready(true);

    // Un envoi entier arrive octet pour octet, et n'est recopié nulle part.
    let line = b"INSERT INTO t VALUES ('contenu-prive-77');\n";
    let dump: Vec<u8> = line.iter().copied().cycle().take(5 << 20).collect();
    let file = fs.mnt.path().join("dump.sql");
    std::fs::write(&file, &dump).unwrap();
    let load = |file: &Path| {
        ruche(
            &d.socket,
            &["load", "db", "-n", "maison", "-f", file.to_str().unwrap()],
        )
    };
    let o = load(&file);
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(o.status.success(), "{err}\n{}", log_of(&data));
    assert!(err.contains("5,0 Mio"), "{err}");
    let got = data.join("volumes/maison_db/data/recu");
    assert!(std::fs::read(&got).unwrap() == dump);
    let audit = std::fs::read_to_string(data.join("audit.log")).unwrap();
    assert!(audit.contains("load-fin") && audit.contains("5242880"));
    std::fs::remove_file(&got).unwrap();
    let grep = Command::new("grep")
        .args(["-rlaF", "-D", "skip", "contenu-prive-77"])
        .arg(&data)
        .arg(data.with_extension("log"))
        .output()
        .unwrap();
    assert!(grep.stdout.is_empty(), "{:?}", grep.stdout);

    // Un envoi coupé ne laisse rien : la commande est tuée avant sa fin.
    let mut c = Command::new(bin())
        .arg("--socket")
        .arg(&d.socket)
        .args(["load", "db", "-n", "maison"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(c.stdin.as_mut().unwrap(), line).unwrap();
    std::thread::sleep(Duration::from_secs(3));
    // Une seule à la fois.
    let o = load(&file);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("reçoit déjà"));
    c.kill().unwrap();
    c.wait().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    assert!(!got.exists());
    assert!(load(&file).status.success(), "place rendue");

    // `[load]` change sans relance ; la commande a aussi le proxy de sortie.
    let before = instances(&data);
    let env = service("\"env\", \"MODE\"")
        .replace("\"recevoir\", \"/data/recu\"", "\"env\", \"HTTPS_PROXY\"");
    apply(&d.socket, &objs, &[("b.toml", env)]);
    let o = load(&file);
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.starts_with("http://10.88."), "{out}{o:?}");
    assert_eq!(instances(&data), before);

    // Une sonde qui échoue est vue, et la raison est au journal.
    let ko = [("b.toml", service("\"exit\", \"7\""))];
    apply(&d.socket, &objs, &ko);
    ready(false);
    assert!(get(addr, "/").is_some() || !instances(&data).is_empty());
    d.stop();
}

/// Démarrage du premier processus de l'instance, en battements d'horloge.
fn started_at(id: &str) -> (String, String) {
    let procs = Path::new(CGROUP).join(id).join("cgroup.procs");
    let procs = std::fs::read_to_string(&procs).unwrap_or_default();
    let pid = procs.lines().next().unwrap_or_default().to_owned();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let after_name = stat.rsplit_once(')').unwrap().1;
    let start = after_name.split_whitespace().nth(19).unwrap();
    (pid, start.to_owned())
}

fn until(what: &str, data: &Path, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        let late = start.elapsed() > Duration::from_secs(90);
        assert!(!late, "jamais : {what}\n{}", log_of(data));
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Une machine entre dans un cluster avec ses services : ses conteneurs ne sont
/// pas relancés, et ses volumes se lisent encore après un redémarrage, sans ses
/// parts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn containers_and_data_survive_joining_a_cluster() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    let reg = TestRegistry::start().await;
    let image_ref = probe_image(&reg, "1000");
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");
    let fs = ext4();
    Purge::now();
    let _purge = Purge;

    // Le maître, sans conteneurs.
    let la = tempfile::tempdir().unwrap();
    let maitre = la.path().join("data");
    let parts = init(&maitre);
    let a = Daemon::start(&maitre, &["--sans-conteneurs", "--https", "127.0.0.1:8443"]);
    unlock(&a.socket, &parts);

    let data = fs.mnt.path().join("data");
    let siennes = init(&data);
    let b = Daemon::start(&data, &["--miroir", &mirror]);
    unlock(&b.socket, &siennes);
    let service = |nom: &str, plus: &str| {
        format!(
            "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{nom}\"\nnamespace = \"maison\"\nports = [8080]\n{plus}[image]\nref = \"{image_ref}\"\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n[probe]\nhttp = \"/\"\nport = 8080\n[env]\nTOKEN = {{ secret = \"jeton\" }}\n[volumes.data]\npath = \"/data\"\n"
        )
    };
    let objs = fs.mnt.path().join("objs");
    let files = [
        (
            "a.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n[images]\nniveau = \"compat\"\n"
            ),
        ),
        (
            "b.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"jeton\"\nnamespace = \"maison\"\nvaleur = \"{SECRET}\"\n"
            ),
        ),
        ("c.toml", service("web", "")),
    ];
    apply(&b.socket, &objs, &files);
    let (id, addr) = wait_ready(&data);
    assert_eq!(get(addr, "/write/data/x").unwrap().0, 200);
    let ecrit = data.join("volumes/maison_web/data/x");
    let contenu: Vec<u8> = b"ligne\n".repeat(200_000);
    std::fs::write(&ecrit, &contenu).unwrap();
    let avant = started_at(&id);

    let dit = |d: &Daemon, args: &[&str]| {
        let o = ruche(&d.socket, args);
        let erreur = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(o.status.success(), "{args:?} : {erreur}\n{}", log_of(&data));
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    };
    let carte = dit(&b, &["node", "carte", "--adresse", "127.0.0.1:443"]);
    dit(&a, &["node", "add", "pc", &carte]);
    let carte = dit(&a, &["node", "carte", "--adresse", "127.0.0.1:8443"]);
    let r = dit(&b, &["join", &carte]);
    assert!(r.contains("maison/web"), "{r}");
    // Assez pour plusieurs tours de réconciliation, secrets remis compris.
    std::thread::sleep(Duration::from_secs(20));
    assert_eq!(
        instances(&data),
        vec![(id.clone(), addr)],
        "{}",
        log_of(&data)
    );
    assert_eq!(started_at(&id), avant, "conteneur relancé");
    assert_eq!(get(addr, "/env/TOKEN").unwrap().1, SECRET);

    // Un volume neuf, dans un namespace d'avant.
    apply(
        &a.socket,
        &la.path().join("objs"),
        &[("d.toml", service("neuf", "node = \"pc\"\n"))],
    );
    let adresse = |nom: &str| {
        let i = instances(&data).into_iter();
        i.filter(|(id, _)| id.starts_with(nom))
            .map(|(_, a)| a)
            .next()
    };
    let repond = |nom: &str| adresse(nom).is_some_and(|a| get(a, "/").is_some_and(|r| r.0 == 200));
    until("neuf en marche", &data, || repond("neuf-"));
    assert_eq!(
        get(adresse("neuf-").unwrap(), "/write/data/y").unwrap().0,
        200
    );
    let neuf = data.join("volumes/maison_neuf/data/y");
    let contenu_neuf = std::fs::read(&neuf).unwrap();

    // Redémarrage de la machine : plus de conteneurs, plus de clés de volume.
    b.stop();
    Purge::now();
    fs.remount();
    assert!(std::fs::read(&ecrit).is_err(), "volume lisible sans sa clé");
    let b = Daemon::start(&data, &["--miroir", &mirror]);
    until("les deux en marche", &data, || {
        repond("web-") && repond("neuf-")
    });
    assert_eq!(std::fs::read(&ecrit).unwrap(), contenu);
    assert_eq!(std::fs::read(&neuf).unwrap(), contenu_neuf);
    let web = adresse("web-").unwrap();
    assert_eq!(get(web, "/env/TOKEN").unwrap().1, SECRET, "sans ses parts");
    b.stop();
    a.stop();
}
