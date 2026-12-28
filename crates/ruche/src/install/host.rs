//! Contrôles de la machine avant d'y installer Ruche. Lecture seule.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::time::Duration;

use ruche_runtime::prereq::{self, CheckOptions, Finding, HostProbe, RealHost};

use super::unit::Settings;
use super::{error, run, warning};

/// L'hôte, sauf son disque : Ruche apporte le sien, contrôlé à part.
struct OwnDisk;

impl HostProbe for OwnDisk {
    fn kernel_release(&self) -> String {
        RealHost.kernel_release()
    }
    fn cgroup2_mounted(&self) -> bool {
        RealHost.cgroup2_mounted()
    }
    fn userns_allowed(&self) -> bool {
        RealHost.userns_allowed()
    }
    fn landlock_abi(&self) -> Option<u8> {
        RealHost.landlock_abi()
    }
    fn yama_scope(&self) -> Option<u8> {
        RealHost.yama_scope()
    }
    fn path_encrypted(&self, _: &Path) -> bool {
        true
    }
    fn fscrypt_supported(&self, _: &Path) -> bool {
        let known = || Path::new("/sys/fs/ext4/features/encryption").exists();
        // Module pas encore chargé si aucun disque de l'hôte n'est en ext4.
        known() || (run("modprobe", &["ext4"]).is_ok() && known())
    }
}

/// Tout sauf le disque. `current` : réglages du Ruche en marche.
pub fn check(new: &Settings, current: Option<&Settings>) -> Vec<Finding> {
    let mut out = prereq::check(&OwnDisk, Path::new("/"), &CheckOptions::default());
    if !Path::new("/run/systemd/system").is_dir() {
        out.push(error(
            "R0010",
            "systemd absent",
            "Ruche est lancé, relancé et monté par systemd",
            "installez Ruche sur une machine ou une VM qui démarre avec systemd (pas dans un conteneur)",
        ));
    }
    for (tool, package) in [
        ("mkfs.ext4", "e2fsprogs"),
        ("findmnt", "util-linux"),
        ("losetup", "util-linux"),
        ("useradd", "passwd"),
    ] {
        if !has(tool) {
            out.push(error(
                "R0011",
                format!("commande `{tool}` absente"),
                "`ruche install` s'en sert pour préparer cette machine",
                format!("installez le paquet `{package}`"),
            ));
        }
    }
    for (option, fatal) in [("--https", true), ("--http", false)] {
        let at = |s: &Settings| s.get(option).and_then(|a| a.parse::<SocketAddr>().ok());
        let Some(a) = at(new) else { continue };
        if current.is_some_and(|c| at(c) == Some(a)) || !taken(a) {
            continue;
        }
        let by = holder(a.port()).unwrap_or_else(|| {
            "un programme non visible, ou une redirection comme celles de Kubernetes".into()
        });
        let message = format!("port {} déjà pris par {by}", a.port());
        let help = format!("arrêtez ce qui l'occupe, ou choisissez-en un autre avec `{option}`");
        out.push(if fatal {
            error(
                "R0012",
                message,
                "Ruche y reçoit le HTTPS de tous les sites",
                help,
            )
        } else {
            warning(
                "W0012",
                message,
                "il ne sert que si une porte autorise le HTTP",
                help,
            )
        });
    }
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    if let Some(dev) = overlap(&routes) {
        out.push(error(
            "R0013",
            format!("le réseau 10.88.0.0/16 sert déjà à {dev}"),
            "Ruche l'utilise pour ses conteneurs",
            "retirez cette route ; c'est aussi le réseau par défaut de Podman",
        ));
    }
    out.extend(firewall(new, Path::new("/etc/ufw")));
    if ["/etc/rancher", "/etc/kubernetes", "/var/snap/microk8s"]
        .iter()
        .any(|p| Path::new(p).exists())
    {
        out.push(warning(
            "W0015",
            "Kubernetes présent, ou retiré en partie",
            "ses règles réseau et ses ports 30000 à 30299 peuvent gêner Ruche",
            "voir « Remplacer un Kubernetes » et « À côté d'un Kubernetes » dans deploy/ansible/README.md",
        ));
    }
    out
}

fn has(tool: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(super::SBIN.map(Into::into))
        .any(|d| d.join(tool).exists())
}

/// Adresse par laquelle la machine sort. N'envoie rien.
fn own_address() -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("1.1.1.1:53").ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// Quelqu'un tient ce port, ou y répond : Kubernetes en détourne sans les ouvrir.
fn taken(a: SocketAddr) -> bool {
    if TcpListener::bind(a).is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) {
        return true;
    }
    let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let try_ip = |ip| {
        TcpStream::connect_timeout(&SocketAddr::new(ip, a.port()), Duration::from_secs(1)).is_ok()
    };
    if a.ip().is_unspecified() {
        std::iter::once(local).chain(own_address()).any(try_ip)
    } else {
        try_ip(a.ip())
    }
}

/// Qui tient ce port, d'après `ss`.
fn holder(port: u16) -> Option<String> {
    let of = format!("sport = :{port}");
    holders(&run("ss", &["-Htanp", &of]).ok()?)
}

/// Programmes nommés par `ss -Htanp`, ou l'état de la connexion sans programme.
fn holders(ss: &str) -> Option<String> {
    let mut all: Vec<String> = ss
        .lines()
        .filter_map(|l| {
            let name = l
                .split_once("users:((\"")
                .and_then(|(_, r)| r.split_once('"'));
            match name {
                Some((n, _)) => Some(n.to_owned()),
                None => Some(format!("une connexion ({})", l.split_whitespace().next()?)),
            }
        })
        .collect();
    all.sort();
    all.dedup();
    (!all.is_empty()).then(|| all.join(", "))
}

/// Interface étrangère à Ruche dont la route tombe dans 10.88.0.0/16.
pub fn overlap(routes: &str) -> Option<String> {
    routes.lines().skip(1).find_map(|l| {
        let mut f = l.split_whitespace();
        let (dev, dst) = (f.next()?, f.next()?);
        // Octets dans l'ordre du réseau, lus comme un entier petit-boutiste.
        let dst = u32::from_str_radix(dst, 16).ok()?.to_le_bytes();
        (dst[..2] == [10, 88] && !dev.starts_with("rb-") && dev != "rt-essai")
            .then(|| dev.to_owned())
    })
}

/// systemd planté ne répondrait jamais.
fn firewalld() -> bool {
    let mut c = std::process::Command::new("systemctl");
    c.args(["is-active", "firewalld"]);
    crate::sante::machine::borne(c, crate::sante::machine::DELAI).is_ok_and(|s| s.code == 0)
}

/// Règles qui manquent à un pare-feu actif.
pub fn firewall(s: &Settings, ufw_dir: &Path) -> Option<Finding> {
    let port = s
        .get("--https")
        .and_then(|a| a.rsplit(':').next())
        .unwrap_or("443");
    let ufw = std::fs::read_to_string(ufw_dir.join("ufw.conf")).unwrap_or_default();
    let (name, help) = if ufw.lines().any(|l| l.trim() == "ENABLED=yes") {
        let set = ["user.rules", "before.rules"]
            .iter()
            .filter_map(|f| std::fs::read_to_string(ufw_dir.join(f)).ok())
            .collect::<String>();
        let missing = missing_rules(&set, port);
        if missing.is_empty() {
            return None;
        }
        ("ufw", missing.join(" ; "))
    } else if firewalld() {
        (
            "firewalld",
            format!(
                "firewall-cmd --permanent --add-port={port}/tcp ; firewall-cmd --permanent --zone=trusted --add-source=10.88.0.0/16 ; firewall-cmd --reload (à passer si c'est déjà fait)"
            ),
        )
    } else {
        return None;
    };
    Some(warning(
        "W0014",
        format!("pare-feu {name} actif"),
        "il peut bloquer les sites, et les services entre eux ; Ruche ne le modifie pas",
        help,
    ))
}

fn missing_rules(rules: &str, port: &str) -> Vec<String> {
    let net = "10.88.0.0/16";
    let accept = |chain: &str, what: &str| {
        rules
            .lines()
            .any(|l| l.contains(chain) && l.contains(what) && l.contains("-j ACCEPT"))
    };
    let inside = format!("-s {net} -d {net}");
    let both = |chain| accept(chain, &inside) || accept(chain, &format!("-d {net} -s {net}"));
    let mut out = Vec::new();
    if !both("ufw-user-input") {
        out.push(format!("ufw allow from {net} to {net}"));
    }
    if !both("ufw-user-forward") {
        out.push(format!("ufw route allow from {net} to {net}"));
    }
    if !accept("ufw-user-input", &format!("--dport {port} ")) {
        out.push(format!("ufw allow {port}/tcp"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_conflicts() {
        let head = "Iface\tDestination\tGateway\n";
        let r = |l: &str| overlap(&format!("{head}{l}"));
        assert_eq!(r("cni0\t0000580A\t0\n"), Some("cni0".into()));
        assert_eq!(r("rb-01234567\t0000580A\t0\n"), None);
        // Un VPN sur 10.0.0.0/8 et la route par défaut ne gênent pas.
        assert_eq!(r("wg0\t0000000A\t0\neth0\t00000000\t0\n"), None);
    }

    #[test]
    fn busy_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(taken(l.local_addr().unwrap()));
        let a = l.local_addr().unwrap();
        drop(l);
        assert!(!taken(a));
    }

    #[test]
    fn names_who_holds_a_port() {
        let ss = r#"LISTEN 0 511 0.0.0.0:443 0.0.0.0:* users:(("nginx",pid=12,fd=6),("nginx",pid=11,fd=6))
LISTEN 0 511 [::]:443 [::]:* users:(("nginx",pid=12,fd=7))
TIME-WAIT 0 0 10.0.0.4:443 10.0.0.9:51000
"#;
        assert_eq!(holders(ss).unwrap(), "nginx, une connexion (TIME-WAIT)");
        assert_eq!(holders(""), None);
    }

    #[test]
    fn ufw_rules() {
        assert_eq!(missing_rules("", "443").len(), 3);
        let set = "-A ufw-user-input -s 10.88.0.0/16 -d 10.88.0.0/16 -j ACCEPT
-A ufw-user-forward -s 10.88.0.0/16 -d 10.88.0.0/16 -j ACCEPT
-A ufw-user-input -p tcp --dport 443 -j ACCEPT\n";
        assert!(missing_rules(set, "443").is_empty());
        assert_eq!(missing_rules(set, "8443"), ["ufw allow 8443/tcp"]);
    }
}
