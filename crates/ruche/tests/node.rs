//! `ruche server` avec conteneurs : image tirée, réseau du projet, DNS,
//! secret injecté, volume chiffré, redémarrage sans toucher aux conteneurs.
//! Root, cgroup v2 et ext4 `encrypt` requis : lancé dans la VM par
//! `scripts/it-vm.sh test -p ruche --test node`.

#[path = "../../ruche-image/tests/support/mod.rs"]
mod support;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use support::{E, TestRegistry, layer};

const CGROUP: &str = "/sys/fs/cgroup/ruche-node-it";
const SECRET: &str = "jeton-tres-secret-42";

fn bin() -> PathBuf {
    std::env::var_os("RUCHE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ruche")))
}

fn ok(c: &mut Command) {
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{c:?} : {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Système de fichiers ext4 avec `encrypt`, monté en boucle.
struct Ext4 {
    mnt: tempfile::TempDir,
    _img: tempfile::TempDir,
}

impl Drop for Ext4 {
    fn drop(&mut self) {
        let _ = Command::new("umount")
            .arg("-l")
            .arg(self.mnt.path())
            .status();
    }
}

fn ext4() -> Ext4 {
    let img = tempfile::tempdir().unwrap();
    let file = img.path().join("fs.img");
    ok(Command::new("truncate").args(["-s", "512M"]).arg(&file));
    ok(Command::new("mkfs.ext4")
        .args(["-q", "-O", "encrypt"])
        .arg(&file));
    let mnt = tempfile::tempdir().unwrap();
    ok(Command::new("mount")
        .args(["-o", "loop"])
        .arg(&file)
        .arg(mnt.path()));
    std::fs::set_permissions(mnt.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    Ext4 { mnt, _img: img }
}

/// Tue les conteneurs et retire les interfaces laissés par ce test (au
/// début, et à la fin même en cas d'échec) : une instance orpheline garderait
/// la même adresse que la suivante.
struct Purge;

impl Purge {
    fn now() {
        if let Ok(dir) = std::fs::read_dir(CGROUP) {
            for e in dir.flatten().filter(|e| e.path().is_dir()) {
                let _ = std::fs::write(e.path().join("cgroup.kill"), "1");
                for _ in 0..50 {
                    if std::fs::remove_dir(e.path()).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if let Ok(o) = Command::new("ip").args(["-o", "link"]).output() {
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                let name = l
                    .split(": ")
                    .nth(1)
                    .unwrap_or("")
                    .split('@')
                    .next()
                    .unwrap_or("");
                if name.starts_with("rv-") || name.starts_with("rb-") {
                    let _ = Command::new("ip").args(["link", "del", name]).status();
                }
            }
        }
    }
}

impl Drop for Purge {
    fn drop(&mut self) {
        Purge::now();
    }
}

fn ruche(socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .arg("--socket")
        .arg(socket)
        .args(args)
        .output()
        .unwrap()
}

fn init(data: &Path) -> Vec<String> {
    let out = Command::new(bin())
        .args(["init", "--data"])
        .arg(data)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("part ")
                .map(|p| p.split_once(" : ").unwrap().1.to_string())
        })
        .collect()
}

fn unlock(socket: &Path, shares: &[String]) {
    let mut c = Command::new(bin())
        .arg("--socket")
        .arg(socket)
        .arg("unlock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(format!("{}\n{}\n", shares[0], shares[1]).as_bytes())
        .unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(data: &Path, mirror: &str) -> Daemon {
        let socket = data.join("api.sock");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.with_extension("log"))
            .unwrap();
        let child = Command::new(bin())
            .arg("--socket")
            .arg(&socket)
            .args(["server", "--cgroup", CGROUP, "--miroir", mirror, "--data"])
            .arg(data)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !socket.exists() || !ruche(&socket, &["status"]).status.success() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "le démon n'a pas démarré : {}",
                log_of(data)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Daemon { child, socket }
    }

    fn stop(mut self) {
        Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(15), "pas d'arrêt");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn log_of(data: &Path) -> String {
    std::fs::read_to_string(data.with_extension("log")).unwrap_or_default()
}

fn get(addr: Ipv4Addr, path: &str) -> Option<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&(addr, 8080).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(s, "GET {path} HTTP/1.0\r\n\r\n").ok()?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).ok()?;
    let status = buf.split_whitespace().nth(1)?.parse().ok()?;
    let body = buf.split_once("\r\n\r\n")?.1.to_string();
    Some((status, body))
}

/// Instances présentes : (id, adresse).
fn instances(data: &Path) -> Vec<(String, Ipv4Addr)> {
    let Ok(dir) = std::fs::read_dir(data.join("instances")) else {
        return vec![];
    };
    let mut v: Vec<(String, Ipv4Addr)> = dir
        .filter_map(|e| {
            let e = e.ok()?;
            let net: serde_json::Value =
                serde_json::from_slice(&std::fs::read(e.path().join("net.json")).ok()?).ok()?;
            Some((
                e.file_name().to_string_lossy().into_owned(),
                net["addr"].as_str()?.parse().ok()?,
            ))
        })
        .collect();
    v.sort();
    v
}

fn wait_ready(data: &Path) -> (String, Ipv4Addr) {
    let start = Instant::now();
    loop {
        if let [(id, addr)] = instances(data).as_slice()
            && get(*addr, "/").is_some_and(|(s, _)| s == 200)
        {
            return (id.clone(), *addr);
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "service jamais prêt : {:?}\n{}",
            instances(data),
            log_of(data)
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "root, cgroup v2, ext4 encrypt : lancé dans la VM (RUCHE_IT=1)"]
async fn server_runs_service_end_to_end() {
    assert!(std::env::var_os("RUCHE_IT").is_some());
    // Image : le binaire ruche (statique) en /probe, servi par un registre local.
    let reg = TestRegistry::start().await;
    let probe = std::fs::read(bin()).unwrap();
    let l = reg.put_layer(layer(&[
        E::Exec("probe", &probe),
        E::Dir("etc"),
        E::File("etc/passwd", b"root:x:0:0:root:/root:/probe\n"),
        E::File("etc/group", b"root:x:0:\n"),
    ]));
    let cfg = serde_json::to_vec(&serde_json::json!({
        "architecture": support::arch(), "os": "linux",
        "config": {"Cmd": ["/probe", "__probe", "http", "8080"], "User": "0"},
        "rootfs": {"type": "layers", "diff_ids": []}
    }))
    .unwrap();
    let len = cfg.len();
    let c = (reg.put(support::CONFIG, cfg), len);
    let manifest = reg.put_manifest(c, &[l]);
    let registry = reg.registry();
    let mirror = format!("{registry}=http://{registry}");

    let fs = ext4();
    Purge::now();
    let _purge = Purge;
    let data = fs.mnt.path().join("data");
    let shares = init(&data);
    let d = Daemon::start(&data, &mirror);
    unlock(&d.socket, &shares);

    let objs = fs.mnt.path().join("objs");
    std::fs::create_dir(&objs).unwrap();
    let files = [
        (
            "a-maison.toml",
            format!(
                "api = \"ruche/v1\"\nkind = \"namespace\"\nname = \"maison\"\nnamespace = \"plateforme\"\nregistres = [\"{registry}\"]\n"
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
                "api = \"ruche/v1\"\nkind = \"service\"\nname = \"web\"\nnamespace = \"maison/site\"\nports = [8080]\n\n[image]\nref = \"{registry}/test/web@{manifest}\"\n\n[resources]\ncpu = \"200m\"\nmemory = \"64Mi\"\n\n[probe]\nhttp = \"/\"\nport = 8080\n\n[env]\nTOKEN = {{ secret = \"jeton\" }}\nMODE = \"test\"\n\n[volumes.data]\npath = \"/data\"\n"
            ),
        ),
    ];
    for (name, body) in &files {
        let p = objs.join(name);
        std::fs::write(&p, body).unwrap();
        let out = ruche(&d.socket, &["apply", "-f", p.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "{name} : {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let (id, addr) = wait_ready(&data);
    assert!(id.starts_with("web-"), "{id}");
    assert_eq!(get(addr, "/env/TOKEN").unwrap(), (200, SECRET.to_string()));
    assert_eq!(get(addr, "/env/MODE").unwrap(), (200, "test".to_string()));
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
            Ipv4Addr::from(u32::from(addr) & 0xffff_ff00 | 1)
        )
    );
    // Volume chiffré, inscriptible par le root du conteneur, époque posée.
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
    let out = ruche(&d.socket, &["get", "service", "web", "-n", "maison/site"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains(SECRET));
    // Pare-feu en place.
    if let Ok(o) = Command::new("nft")
        .args(["list", "table", "inet", "ruche"])
        .output()
    {
        assert!(o.status.success(), "table nft absente");
    }

    // Redémarrage du démon : le conteneur continue, il est repris tel quel.
    d.stop();
    assert_eq!(
        get(addr, "/").unwrap().0,
        200,
        "conteneur vivant sans démon"
    );
    let d = Daemon::start(&data, &mirror);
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
