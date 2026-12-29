//! Outils communs des tests VM du démon : système de fichiers chiffrable,
//! démon lancé et arrêté, image de test servie par un registre local.
#![allow(dead_code)]

pub mod deux;
#[path = "../../../ruche-image/tests/support/mod.rs"]
pub mod image;
#[path = "../../../ruche-proxy/tests/support/mod.rs"]
pub mod proxy;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use image::{E, TestRegistry, layer};

/// Publie l'image de test : le binaire ruche (statique) en `/probe`, qui
/// sert HTTP sur 8080 sous l'utilisateur `user`. Renvoie la référence épinglée.
pub fn probe_image(reg: &TestRegistry, user: &str) -> String {
    probe_image_cmd(reg, user, "web", &["http", "8080"])
}

/// Même image, sous un autre nom, avec une autre action de `__probe`.
pub fn probe_image_cmd(reg: &TestRegistry, user: &str, name: &str, action: &[&str]) -> String {
    probe_image_plus(reg, user, name, action, 0)
}

/// Même image, avec par-dessus un fichier de `zeros` Mio qui se compresse bien.
pub fn probe_image_plus(
    reg: &TestRegistry,
    user: &str,
    name: &str,
    action: &[&str],
    zeros: usize,
) -> String {
    let cmd = [&["/probe", "__probe"], action].concat();
    let probe = std::fs::read(bin()).unwrap();
    let l = reg.put_layer(layer(&[
        E::Exec("probe", &probe),
        E::Dir("etc"),
        E::File("etc/passwd", b"root:x:0:0:root:/root:/probe\n"),
        E::File("etc/group", b"root:x:0:\n"),
    ]));
    let cfg = serde_json::to_vec(&serde_json::json!({
        "architecture": image::arch(), "os": "linux",
        "config": {"Cmd": cmd, "User": user},
        "rootfs": {"type": "layers", "diff_ids": []}
    }))
    .unwrap();
    let len = cfg.len();
    let c = (reg.put(image::CONFIG, cfg), len);
    let mut couches = vec![l];
    if zeros > 0 {
        let gros = vec![0u8; zeros << 20];
        couches.push(reg.put_layer(layer(&[E::File("gros", &gros)])));
    }
    let manifest = reg.put_manifest(c, &couches);
    format!("{}/test/{name}@{manifest}", reg.registry())
}

/// Image d'outils : la sonde en interpréteur, et des programmes de la VM avec
/// leurs bibliothèques, aux mêmes chemins.
pub fn tools_image(reg: &TestRegistry, name: &str, programs: &[&str]) -> String {
    let mut paths = std::collections::BTreeSet::new();
    // gdb ne démarre pas sans la bibliothèque standard de Python.
    if programs
        .iter()
        .any(|p| p.ends_with("/gdb") || p.ends_with("/python3"))
    {
        let mut dirs = vec![PathBuf::from("/usr/lib/python3.12")];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let (p, name) = (e.path(), e.file_name());
                if p.is_dir() && name != "__pycache__" && name != "test" {
                    dirs.push(p);
                } else if p.is_file() {
                    paths.insert(p.display().to_string());
                }
            }
        }
    }
    for p in programs {
        paths.insert((*p).to_owned());
        let out = Command::new("ldd").arg(p).output().unwrap();
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            paths.extend(
                l.split_whitespace()
                    .find(|w| w.starts_with('/'))
                    .map(str::to_owned),
            );
        }
    }
    let files: Vec<(String, Vec<u8>)> = paths
        .into_iter()
        .chain(["/probe".to_owned()])
        .map(|p| {
            let from = if p == "/probe" {
                bin()
            } else {
                p.clone().into()
            };
            (p[1..].to_owned(), std::fs::read(from).unwrap())
        })
        .collect();
    let entries: Vec<E> = files.iter().map(|(p, b)| E::Exec(p, b)).collect();
    let l = reg.put_layer(layer(&entries));
    let cfg = serde_json::to_vec(&serde_json::json!({
        "architecture": image::arch(), "os": "linux",
        "config": {"Cmd": ["/probe", "__probe", "shell"]},
        "rootfs": {"type": "layers", "diff_ids": []}
    }))
    .unwrap();
    let len = cfg.len();
    let c = (reg.put(image::CONFIG, cfg), len);
    let manifest = reg.put_manifest(c, &[l]);
    format!("{}/test/{name}@{manifest}", reg.registry())
}

/// Applique des objets TOML (nom de fichier, contenu) dans l'ordre.
pub fn apply(socket: &Path, dir: &Path, files: &[(&str, String)]) {
    std::fs::create_dir_all(dir).unwrap();
    for (name, body) in files {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        let out = ruche(socket, &["apply", "-f", p.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "{name} : {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

pub const CGROUP: &str = "/sys/fs/cgroup/ruche-node-it";

pub fn bin() -> PathBuf {
    std::env::var_os("RUCHE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ruche")))
}

pub fn ok(c: &mut Command) {
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{c:?} : {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Système de fichiers ext4 avec `encrypt`, monté en boucle.
pub struct Ext4 {
    pub mnt: tempfile::TempDir,
    img: tempfile::TempDir,
}

impl Ext4 {
    fn mount(&self) {
        ok(Command::new("mount")
            .args(["-o", "loop"])
            .arg(self.img.path().join("fs.img"))
            .arg(self.mnt.path()));
    }

    /// Son fichier, pour le monter à la main.
    pub fn image(&self) -> PathBuf {
        self.img.path().join("fs.img")
    }

    /// Démonte et remonte, comme un redémarrage : les clés des volumes chiffrés
    /// ne sont plus dans le noyau.
    pub fn remount(&self) {
        ok(Command::new("umount").arg("-R").arg(self.mnt.path()));
        self.mount();
    }

    /// Ajoute les quotas de projet comme le fait l'installateur : démonté,
    /// contenu gardé.
    pub fn add_quotas(&self) {
        ok(Command::new("umount").arg("-R").arg(self.mnt.path()));
        let file = self.img.path().join("fs.img");
        ok(Command::new("modprobe").arg("quota_v2"));
        ok(Command::new("e2fsck").arg("-fp").arg(&file));
        ok(Command::new("tune2fs")
            .args(["-O", "quota,project", "-Q"])
            .arg("^usrquota,^grpquota,prjquota")
            .arg(&file));
        self.mount();
    }
}

impl Drop for Ext4 {
    fn drop(&mut self) {
        let _ = Command::new("umount")
            .arg("-l")
            .arg(self.mnt.path())
            .status();
    }
}

pub fn ext4() -> Ext4 {
    ext4_de("512M")
}

pub fn ext4_de(taille: &str) -> Ext4 {
    let img = tempfile::tempdir().unwrap();
    let file = img.path().join("fs.img");
    ok(Command::new("truncate").args(["-s", taille]).arg(&file));
    ok(Command::new("mkfs.ext4")
        .args(["-q", "-O", "encrypt"])
        .arg(&file));
    let mnt = tempfile::tempdir().unwrap();
    let fs = Ext4 { mnt, img };
    fs.mount();
    std::fs::set_permissions(fs.mnt.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    fs
}

/// Le même, sur un disque, une partition ou un volume LVM.
pub fn ext4_sur(dev: &str) -> Ext4 {
    ok(Command::new("mkfs.ext4").args(["-qF", "-O", "encrypt", dev]));
    let (mnt, img) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    ok(Command::new("mount").arg(dev).arg(mnt.path()));
    std::fs::set_permissions(mnt.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    Ext4 { mnt, img }
}

/// Tue les conteneurs et retire les interfaces laissés par ce test (au
/// début, et à la fin même en cas d'échec) : une instance orpheline garderait
/// la même adresse que la suivante.
pub struct Purge;

fn remove_cgroup(dir: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        if e.path().is_dir() {
            remove_cgroup(&e.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

impl Purge {
    pub fn now() {
        for root in ["", "-debug", "-reprise", "-b", "-b-debug"].map(|s| format!("{CGROUP}{s}")) {
            let Ok(dir) = std::fs::read_dir(root) else {
                continue;
            };
            for e in dir.flatten().filter(|e| e.path().is_dir()) {
                let _ = std::fs::write(e.path().join("cgroup.kill"), "1");
                for _ in 0..50 {
                    if remove_cgroup(&e.path()).is_ok() {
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

pub fn ruche(socket: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .arg("--socket")
        .arg(socket)
        .args(args)
        .output()
        .unwrap()
}

pub fn init(data: &Path) -> Vec<String> {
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

pub fn unlock(socket: &Path, shares: &[String]) {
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

pub struct Daemon {
    child: Child,
    pub socket: PathBuf,
}

impl Daemon {
    pub fn start(data: &Path, server_args: &[&str]) -> Daemon {
        Daemon::start_as(&bin(), data, server_args)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Avec un autre binaire : une version précédente.
    pub fn start_as(bin: &Path, data: &Path, server_args: &[&str]) -> Daemon {
        let socket = data.join("api.sock");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.with_extension("log"))
            .unwrap();
        let child = Command::new(bin)
            .arg("--socket")
            .arg(&socket)
            .args(["server", "--cgroup", CGROUP])
            .args(server_args)
            .arg("--data")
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

    pub fn stop(mut self) {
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

pub fn log_of(data: &Path) -> String {
    std::fs::read_to_string(data.with_extension("log")).unwrap_or_default()
}

pub fn get(addr: Ipv4Addr, path: &str) -> Option<(u16, String)> {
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
pub fn instances(data: &Path) -> Vec<(String, Ipv4Addr)> {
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

/// Réseau d'une deuxième machine, reliée à la première : `10.99.0.1` et
/// `10.99.0.2`.
pub struct Voisine {
    pub dossier: tempfile::TempDir,
}

pub const VOISINE: &str = "/run/netns/ruche-it-b";

impl Voisine {
    pub fn neuve() -> Voisine {
        Voisine::oublier();
        let sh = |c: &str| ok(Command::new("sh").args(["-ec", c]));
        sh("ip netns add ruche-it-b
            ip link add it-a type veth peer name it-b netns ruche-it-b
            ip addr add 10.99.0.1/24 dev it-a && ip link set it-a up
            ip -n ruche-it-b addr add 10.99.0.2/24 dev it-b
            ip -n ruche-it-b link set it-b up && ip -n ruche-it-b link set lo up");
        let dossier = tempfile::tempdir().unwrap();
        let script = format!(
            "#!/bin/sh\nn=$#\nwhile [ $n -gt 0 ]; do a=$1; shift; [ \"$a\" = {CGROUP} ] && a={CGROUP}-b; \
             set -- \"$@\" \"$a\"; n=$((n-1)); done\nexec nsenter --net={VOISINE} {} \"$@\"\n",
            bin().display()
        );
        let p = dossier.path().join("ruche-b");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        Voisine { dossier }
    }

    /// Démon de cette machine : à donner à [`Daemon::start_as`].
    pub fn bin(&self) -> PathBuf {
        self.dossier.path().join("ruche-b")
    }

    fn oublier() {
        let _ = Command::new("ip").args(["link", "del", "it-a"]).output();
        let del = ["netns", "del", "ruche-it-b"];
        let _ = Command::new("ip").args(del).output();
    }
}

impl Drop for Voisine {
    fn drop(&mut self) {
        Voisine::oublier();
    }
}

pub fn wait_ready(data: &Path) -> (String, Ipv4Addr) {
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
