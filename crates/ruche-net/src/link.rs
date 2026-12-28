//! Ponts, veth et namespaces réseau, par rtnetlink (encodage maison).

use std::fs::File;
use std::net::Ipv4Addr;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use nix::sched::CloneFlags;

use crate::netlink::{F_ACK, F_CREATE, F_EXCL, F_REPLACE, F_REQUEST, Msg, NETLINK_ROUTE, Socket};
use crate::{NetError, ProjectNet};

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFF_UP: u32 = 1;
const AF_INET: u8 = 2;

/// Nom de l'interface côté conteneur.
pub const CONTAINER_IF: &str = "eth0";

fn ifinfo(index: i32, flags: u32, change: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[4..8].copy_from_slice(&index.to_ne_bytes());
    b[8..12].copy_from_slice(&flags.to_ne_bytes());
    b[12..16].copy_from_slice(&change.to_ne_bytes());
    b
}

fn run(what: &str, msgs: &[Msg]) -> Result<(), NetError> {
    let sock = Socket::open(NETLINK_ROUTE).map_err(|e| NetError::netlink("socket rtnetlink", e))?;
    let numbered: Vec<(u32, &Msg)> = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| (i as u32 + 1, m))
        .collect();
    sock.transact(&numbered)
        .map_err(|e| NetError::netlink(what, e))
}

/// Index d'une interface du namespace réseau courant du fil.
pub(crate) fn index(name: &str) -> Option<u32> {
    let sock = rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::DGRAM,
        None,
    )
    .ok()?;
    rustix::net::netdevice::name_to_index(&sock, name).ok()
}

fn set_up(name: &str, master: Option<u32>) -> Msg {
    let mut m = Msg::new(RTM_NEWLINK, F_REQUEST | F_ACK);
    m.raw(&ifinfo(0, IFF_UP, IFF_UP));
    m.attr_str(IFLA_IFNAME, name);
    if let Some(master) = master {
        m.attr_u32(IFLA_MASTER, master);
    }
    m
}

fn add_addr(ifindex: u32, addr: Ipv4Addr, prefix: u8) -> Msg {
    let flags = F_REQUEST | F_ACK | F_CREATE | F_REPLACE;
    adresse(RTM_NEWADDR, flags, ifindex, addr, prefix)
}

fn adresse(ty: u16, flags: u16, ifindex: u32, addr: Ipv4Addr, prefix: u8) -> Msg {
    let mut m = Msg::new(ty, flags);
    let mut h = [0u8; 8];
    h[0] = AF_INET;
    h[1] = prefix;
    h[4..8].copy_from_slice(&ifindex.to_ne_bytes());
    m.raw(&h);
    m.attr(IFA_LOCAL, &addr.octets());
    m.attr(IFA_ADDRESS, &addr.octets());
    m
}

/// Pont du projet avec l'adresse de passerelle, actif. Idempotent.
pub fn ensure_bridge(net: &ProjectNet) -> Result<(), NetError> {
    if index(&net.bridge).is_none() {
        let mut m = Msg::new(RTM_NEWLINK, F_REQUEST | F_ACK | F_CREATE | F_EXCL);
        m.raw(&ifinfo(0, 0, 0));
        m.attr_str(IFLA_IFNAME, &net.bridge);
        m.nest(IFLA_LINKINFO);
        m.attr_str(IFLA_INFO_KIND, "bridge");
        m.end();
        run(&format!("création du pont {}", net.bridge), &[m])?;
    }
    let idx = index(&net.bridge).ok_or_else(|| NetError::UnknownProject(net.bridge.clone()))?;
    // Une adresse matérielle à lui : sinon le pont prend la plus petite de ses
    // cartes, qui change quand une instance part, et les autres écrivent
    // plusieurs secondes à l'ancienne. L'annoncer sert aux ponts d'avant.
    let annonce = format!("/proc/sys/net/ipv4/conf/{}/arp_notify", net.bridge);
    std::fs::write(&annonce, "1").map_err(|e| NetError::netlink(annonce, e))?;
    let mut haut = set_up(&net.bridge, None);
    haut.attr(IFLA_ADDRESS, &instance_mac(net.gateway));
    run(
        &format!("pont {}", net.bridge),
        &[add_addr(idx, net.gateway, net.prefix), haut],
    )
}

/// Supprime une interface (pont, veth) si elle existe.
pub fn delete_link(name: &str) -> Result<(), NetError> {
    if index(name).is_none() {
        return Ok(());
    }
    let mut m = Msg::new(RTM_DELLINK, F_REQUEST | F_ACK);
    m.raw(&ifinfo(0, 0, 0));
    m.attr_str(IFLA_IFNAME, name);
    run(&format!("suppression de {name}"), &[m])
}

/// Nom du veth côté hôte d'une instance.
pub fn host_veth(instance: &str) -> String {
    let h = blake3::hash(instance.as_bytes());
    format!("rv-{}", &hex::encode(h.as_bytes())[..8])
}

/// Exécute `f` dans un fil placé dans le namespace réseau `netns`.
pub fn in_netns<T: Send + 'static>(
    netns: &Path,
    f: impl FnOnce() -> Result<T, NetError> + Send + 'static,
) -> Result<T, NetError> {
    let file = File::open(netns)
        .map_err(|e| NetError::netlink(format!("netns {}", netns.display()), e))?;
    std::thread::spawn(move || {
        nix::sched::setns(file.as_fd(), CloneFlags::CLONE_NEWNET)
            .map_err(|e| NetError::netlink("setns", e))?;
        f()
    })
    .join()
    .unwrap_or_else(|_| {
        Err(NetError::netlink(
            "fil netns",
            std::io::Error::other("panique"),
        ))
    })
}

/// Crée un namespace réseau vide, tenu par un montage lié sur `path`.
pub fn create_netns(path: &Path) -> Result<(), NetError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| NetError::netlink(format!("{}", dir.display()), e))?;
    }
    File::create(path).map_err(|e| NetError::netlink(format!("{}", path.display()), e))?;
    let target = path.to_path_buf();
    std::thread::spawn(move || -> Result<(), NetError> {
        nix::sched::unshare(CloneFlags::CLONE_NEWNET)
            .map_err(|e| NetError::netlink("unshare netns", e))?;
        rustix::mount::mount_bind("/proc/thread-self/ns/net", &target)
            .map_err(|e| NetError::netlink(format!("montage de {}", target.display()), e))?;
        // Une instance non root écoute sur 80 ou 443 sans aucune capacité : ces
        // ports ne sont que les siens, comme sous Docker.
        let low = "/proc/sys/net/ipv4/ip_unprivileged_port_start";
        std::fs::write(low, "0").map_err(|e| NetError::netlink(low, e))?;
        // lo actif dans le nouveau namespace.
        run("lo", &[set_up("lo", None)])
    })
    .join()
    .unwrap_or_else(|_| {
        Err(NetError::netlink(
            "fil netns",
            std::io::Error::other("panique"),
        ))
    })
}

/// Détache et supprime un namespace réseau.
pub fn delete_netns(path: &Path) -> Result<(), NetError> {
    let _ = rustix::mount::unmount(path, rustix::mount::UnmountFlags::DETACH);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(NetError::netlink(format!("{}", path.display()), e)),
    }
}

/// Relie l'instance au pont de son projet : veth, `eth0` dans le netns
/// avec `addr`/24. Pas de route par défaut : seul le réseau du projet (et
/// la passerelle : DNS, proxy) est joignable.
pub fn attach(
    instance: &str,
    netns: &Path,
    net: &ProjectNet,
    addr: Ipv4Addr,
) -> Result<(), NetError> {
    let host = host_veth(instance);
    delete_link(&host)?;
    let ns = File::open(netns)
        .map_err(|e| NetError::netlink(format!("netns {}", netns.display()), e))?;
    let mut m = Msg::new(RTM_NEWLINK, F_REQUEST | F_ACK | F_CREATE | F_EXCL);
    m.raw(&ifinfo(0, 0, 0));
    m.attr_str(IFLA_IFNAME, &host);
    m.nest(IFLA_LINKINFO);
    m.attr_str(IFLA_INFO_KIND, "veth");
    m.nest(IFLA_INFO_DATA);
    m.nest(VETH_INFO_PEER);
    m.raw(&ifinfo(0, 0, 0));
    m.attr_str(IFLA_IFNAME, CONTAINER_IF);
    m.attr(IFLA_ADDRESS, &instance_mac(addr));
    m.attr_u32(IFLA_NET_NS_FD, ns.as_raw_fd() as u32);
    m.end();
    m.end();
    m.end();
    run(&format!("veth {host}"), &[m])?;
    let master = index(&net.bridge).ok_or_else(|| NetError::UnknownProject(net.bridge.clone()))?;
    run(&format!("veth {host}"), &[set_up(&host, Some(master))])?;
    let prefix = net.prefix;
    in_netns(netns, move || {
        let idx =
            index(CONTAINER_IF).ok_or_else(|| NetError::UnknownProject(CONTAINER_IF.into()))?;
        run(
            "eth0",
            &[
                add_addr(idx, addr, prefix),
                set_up(CONTAINER_IF, None),
                set_up("lo", None),
            ],
        )
    })
}

/// Donne une adresse de plus à l'`eth0` de `netns`. Idempotent.
pub fn add_extra(netns: &Path, addr: Ipv4Addr) -> Result<(), NetError> {
    in_netns(netns, move || {
        let idx =
            index(CONTAINER_IF).ok_or_else(|| NetError::UnknownProject(CONTAINER_IF.into()))?;
        run(&format!("adresse {addr}"), &[add_addr(idx, addr, 32)])
    })
}

/// Retire une adresse donnée par [`add_extra`]. Idempotent.
pub fn del_extra(netns: &Path, addr: Ipv4Addr) -> Result<(), NetError> {
    in_netns(netns, move || {
        let Some(idx) = index(CONTAINER_IF) else {
            return Ok(());
        };
        let m = adresse(RTM_DELADDR, F_REQUEST | F_ACK, idx, addr, 32);
        match run(&format!("retrait de {addr}"), &[m]) {
            Err(NetError::Netlink { source, .. })
                if source.kind() == std::io::ErrorKind::AddrNotAvailable =>
            {
                Ok(())
            }
            r => r,
        }
    })
}

/// Adresse MAC de l'`eth0` d'une instance, tirée de son IP (préfixe local
/// 02:52). Une instance qui reprend l'IP de la précédente garde ainsi la même
/// MAC : les caches ARP de l'hôte et des autres conteneurs restent justes,
/// au lieu de viser l'ancienne MAC pendant 5 à 30 s.
pub fn instance_mac(addr: Ipv4Addr) -> [u8; 6] {
    let o = addr.octets();
    [0x02, 0x52, o[0], o[1], o[2], o[3]]
}

/// Chemin conventionnel du netns d'une instance.
pub fn netns_path(root: &Path, instance: &str) -> PathBuf {
    root.join(instance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_mac_is_local_unicast_and_follows_the_ip() {
        let a = instance_mac(Ipv4Addr::new(10, 88, 1, 3));
        assert_eq!(a, [0x02, 0x52, 10, 88, 1, 3]);
        assert_eq!(a[0] & 0x01, 0, "unicast");
        assert_eq!(a[0] & 0x02, 0x02, "administrée localement");
        assert_eq!(a, instance_mac(Ipv4Addr::new(10, 88, 1, 3)), "stable");
        assert_ne!(a, instance_mac(Ipv4Addr::new(10, 88, 1, 4)));
    }
}
