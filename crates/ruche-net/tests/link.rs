//! Réseau réel : root requis. Lancé dans la VM (`scripts/it-vm.sh test -p ruche-net`).

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ruche_core::NamespacePath;
use ruche_net::link::{
    add_extra, attach, create_netns, del_extra, delete_link, delete_netns, ensure_bridge, host_veth,
};
use ruche_net::nft::{self, FirewallSpec};
use ruche_net::{Ipam, ProjectNet};

struct Inst {
    id: String,
    netns: PathBuf,
    addr: Ipv4Addr,
}

impl Drop for Inst {
    fn drop(&mut self) {
        let _ = delete_link(&host_veth(&self.id));
        let _ = delete_netns(&self.netns);
    }
}

/// Pont de test, supprimé à la fin : deux tests reçoivent le même /24.
struct Bridge(ProjectNet);

impl std::ops::Deref for Bridge {
    type Target = ProjectNet;
    fn deref(&self) -> &ProjectNet {
        &self.0
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = delete_link(&self.0.bridge);
    }
}

fn project(ipam: &mut Ipam, ns: &str) -> Bridge {
    let net = ipam.project(&ns.parse::<NamespacePath>().unwrap()).unwrap();
    let _ = delete_link(&net.bridge);
    ensure_bridge(&net).unwrap();
    ensure_bridge(&net).unwrap(); // idempotent
    Bridge(net)
}

fn instance(ipam: &mut Ipam, ns: &str, net: &ProjectNet, id: &str) -> Inst {
    let netns = Path::new("/run/ruche-it/netns").join(id);
    create_netns(&netns).unwrap();
    let addr = ipam.instance(&ns.parse().unwrap(), id).unwrap();
    attach(id, &netns, net, addr).unwrap();
    Inst {
        id: id.into(),
        netns,
        addr,
    }
}

fn firewall() {
    firewall_with(&[]);
}

fn firewall_with(nets: &[&ProjectNet]) {
    nft::apply(&FirewallSpec {
        bridge_prefix: "rb-".into(),
        bridges: nets.iter().map(|n| n.bridge.clone()).collect(),
        bridge_tcp_ports: vec![3128],
        uids: vec![0],
        range: (30000, 30299),
        open_ports: vec![],
    })
    .unwrap();
}

/// Exécute `f` dans le netns de l'instance.
fn inside<T: Send + 'static>(i: &Inst, f: impl FnOnce() -> T + Send + 'static) -> T {
    let file = std::fs::File::open(&i.netns).unwrap();
    std::thread::spawn(move || {
        nix::sched::setns(file.as_fd(), nix::sched::CloneFlags::CLONE_NEWNET).unwrap();
        f()
    })
    .join()
    .unwrap()
}

fn listen_inside(i: &Inst, port: u16) -> TcpListener {
    let addr = SocketAddr::from((i.addr, port));
    inside(i, move || TcpListener::bind(addr).unwrap())
}

fn connect_from(i: &Inst, to: SocketAddr) -> std::io::Result<()> {
    inside(i, move || {
        TcpStream::connect_timeout(&to, Duration::from_secs(1)).map(|_| ())
    })
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn same_project_can_connect() {
    let mut ipam = Ipam::default();
    let net = project(&mut ipam, "e/web");
    firewall_with(&[&net]);
    let a = instance(&mut ipam, "e/web", &net, "same-a");
    let b = instance(&mut ipam, "e/web", &net, "same-b");
    let _l = listen_inside(&b, 8080);
    connect_from(&a, SocketAddr::from((b.addr, 8080))).expect("même projet : joignable");
}

/// Comme sur un nœud Kubernetes : `br_netfilter` fait passer le trafic interne
/// d'un pont par la chaîne `forward`.
#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn same_project_can_connect_with_br_netfilter() {
    let load = std::process::Command::new("modprobe")
        .arg("br_netfilter")
        .status();
    assert!(load.unwrap().success());
    std::fs::write("/proc/sys/net/bridge/bridge-nf-call-iptables", "1").unwrap();
    let mut ipam = Ipam::default();
    let net = project(&mut ipam, "e/brnf");
    let other = project(&mut ipam, "e/brnf2");
    firewall_with(&[&net, &other]);
    let a = instance(&mut ipam, "e/brnf", &net, "brnf-a");
    let b = instance(&mut ipam, "e/brnf", &net, "brnf-b");
    let c = instance(&mut ipam, "e/brnf2", &other, "brnf-c");
    let _b = listen_inside(&b, 8080);
    let _c = listen_inside(&c, 8080);
    connect_from(&a, SocketAddr::from((b.addr, 8080))).expect("même projet : joignable");
    connect_from(&a, SocketAddr::from((c.addr, 8080))).expect_err("autre projet : fermé");
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn other_project_cannot_connect() {
    let mut ipam = Ipam::default();
    firewall();
    let web = project(&mut ipam, "e/web2");
    let data = project(&mut ipam, "e/data2");
    let a = instance(&mut ipam, "e/web2", &web, "other-a");
    let b = instance(&mut ipam, "e/data2", &data, "other-b");
    let _l = listen_inside(&b, 5432);
    let err = connect_from(&a, SocketAddr::from((b.addr, 5432))).unwrap_err();
    assert!(
        matches!(
            err.kind(),
            ErrorKind::TimedOut | ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable
        ),
        "{err:?}"
    );
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn container_cannot_reach_host_ssh() {
    let mut ipam = Ipam::default();
    firewall();
    let net = project(&mut ipam, "e/ssh");
    let a = instance(&mut ipam, "e/ssh", &net, "ssh-a");
    let ssh = TcpListener::bind((net.gateway, 2222)).unwrap();
    let dns = TcpListener::bind((net.gateway, 53)).unwrap();
    let proxy = TcpListener::bind((net.gateway, 3128)).unwrap();
    connect_from(&a, SocketAddr::from((net.gateway, 3128))).expect("proxy de sortie permis");
    connect_from(&a, SocketAddr::from((net.gateway, 53))).expect("DNS permis");
    let err = connect_from(&a, SocketAddr::from((net.gateway, 2222))).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut, "{err:?}");
    drop((ssh, dns, proxy));
}

/// Exécute `f` sur l'hôte sous un compte ordinaire (ce fil seulement).
fn as_user<T: Send + 'static>(uid: u32, f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(move || {
        let uid = rustix::fs::Uid::from_raw(uid);
        rustix::thread::set_thread_res_uid(uid, uid, uid).unwrap();
        f()
    })
    .join()
    .unwrap()
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn only_the_daemon_account_reaches_containers_from_the_host() {
    let mut ipam = Ipam::default();
    firewall();
    let net = project(&mut ipam, "e/local");
    let a = instance(&mut ipam, "e/local", &net, "local-a");
    let redis = listen_inside(&a, 6379);
    let to = SocketAddr::from((a.addr, 6379));
    let connect = move || TcpStream::connect_timeout(&to, Duration::from_secs(1)).map(|_| ());

    connect().expect("démon (root) : proxy et sondes");
    let err = as_user(1000, connect).expect_err("compte ordinaire : TCP fermé");
    assert_eq!(err.kind(), ErrorKind::TimedOut, "{err:?}");
    drop(redis);

    let addr = a.addr;
    let udp = inside(&a, move || std::net::UdpSocket::bind((addr, 5353)).unwrap());
    udp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let send = move || {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        s.send_to(b"x", (addr, 5353)).map(|_| ())
    };
    send().unwrap();
    let mut buf = [0u8; 8];
    udp.recv_from(&mut buf).expect("démon (root) : UDP");
    let _ = as_user(1000, send);
    udp.recv_from(&mut buf)
        .expect_err("compte ordinaire : UDP fermé");
}

/// Un service de l'hôte qui répond à un conteneur n'a pas à être root : la
/// connexion est venue du conteneur, par un port que `input` a permis.
#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn replies_to_containers_do_not_depend_on_the_account() {
    let mut ipam = Ipam::default();
    firewall();
    let net = project(&mut ipam, "e/reply");
    let a = instance(&mut ipam, "e/reply", &net, "reply-a");
    let to = SocketAddr::from((net.gateway, 3128));
    let l = as_user(1000, move || TcpListener::bind(to).unwrap());
    let server = std::thread::spawn(move || {
        as_user(1000, move || {
            use std::io::Write;
            l.accept().unwrap().0.write_all(b"ok").unwrap();
        })
    });
    let got = inside(&a, move || {
        use std::io::Read;
        let mut s = TcpStream::connect_timeout(&to, Duration::from_secs(1)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    });
    assert_eq!(got, "ok");
    server.join().unwrap();
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn container_has_no_default_route_to_internet() {
    let mut ipam = Ipam::default();
    firewall();
    let net = project(&mut ipam, "e/out");
    let a = instance(&mut ipam, "e/out", &net, "out-a");
    let err = connect_from(&a, "1.1.1.1:443".parse().unwrap()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NetworkUnreachable, "{err:?}");
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn cluster_range_closed_unless_assigned() {
    let open = TcpListener::bind(("0.0.0.0", 30010)).unwrap();
    let closed = TcpListener::bind(("0.0.0.0", 30011)).unwrap();
    // Depuis un autre netns relié par un pont, pour passer par la chaîne input.
    let mut ipam = Ipam::default();
    nft::apply(&FirewallSpec {
        bridge_prefix: "rz-".into(),
        bridges: vec![],
        bridge_tcp_ports: vec![],
        uids: vec![0],
        range: (30000, 30299),
        open_ports: vec![30010],
    })
    .unwrap();
    let net = project(&mut ipam, "e/range");
    let a = instance(&mut ipam, "e/range", &net, "range-a");
    connect_from(&a, SocketAddr::from((net.gateway, 30010))).expect("port attribué ouvert");
    let err = connect_from(&a, SocketAddr::from((net.gateway, 30011))).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::TimedOut, "{err:?}");
    drop((open, closed));
    firewall();
}

#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn replaced_instance_is_reachable_at_once_by_peers_that_knew_the_old_one() {
    let mut ipam = Ipam::default();
    let net = project(&mut ipam, "e/swap");
    firewall_with(&[&net]);
    let a = instance(&mut ipam, "e/swap", &net, "swap-a");
    let addr;
    {
        let b = instance(&mut ipam, "e/swap", &net, "swap-b1");
        addr = b.addr;
        let _l = listen_inside(&b, 5432);
        connect_from(&a, SocketAddr::from((addr, 5432))).expect("première instance joignable");
    }
    // Même adresse, nouvelle instance (cas d'une reprise après arrêt) :
    // le cache ARP de `a` ne doit pas la rendre injoignable.
    let netns = Path::new("/run/ruche-it/netns").join("swap-b2");
    create_netns(&netns).unwrap();
    attach("swap-b2", &netns, &net, addr).unwrap();
    let b2 = Inst {
        id: "swap-b2".into(),
        netns,
        addr,
    };
    let _l = listen_inside(&b2, 5432);
    connect_from(&a, SocketAddr::from((addr, 5432)))
        .expect("nouvelle instance joignable tout de suite à la même adresse");
}

/// Une adresse de plus se joint comme la première, et disparaît quand on la
/// retire.
#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn an_extra_address_is_reached_by_its_project_only() {
    let mut ipam = Ipam::default();
    let net = project(&mut ipam, "e/pas");
    let other = project(&mut ipam, "e/pas2");
    firewall_with(&[&net, &other]);
    let a = instance(&mut ipam, "e/pas", &net, "pas-a");
    let p = instance(&mut ipam, "e/pas", &net, "pas-p");
    let c = instance(&mut ipam, "e/pas2", &other, "pas-c");
    let addr = ipam.passage(&"e/pas".parse().unwrap(), "base").unwrap();
    add_extra(&p.netns, addr).unwrap();
    add_extra(&p.netns, addr).unwrap(); // idempotent
    let to = SocketAddr::from((addr, 5432));
    let _l = inside(&p, move || TcpListener::bind(to).unwrap());
    connect_from(&a, to).expect("son projet");
    connect_from(&c, to).expect_err("autre projet");
    del_extra(&p.netns, addr).unwrap();
    del_extra(&p.netns, addr).unwrap(); // idempotent
    connect_from(&a, to).expect_err("retirée");
}

/// Sans adresse matérielle fixe, le pont prend la plus petite de ses cartes :
/// elle change quand une instance part, et les autres écrivent à l'ancienne.
#[test]
#[ignore = "root + réseau : lancé dans la VM (RUCHE_IT=1)"]
fn a_bridge_keeps_its_hardware_address() {
    let mut ipam = Ipam::default();
    let net = project(&mut ipam, "e/mac");
    let lue = || std::fs::read_to_string(format!("/sys/class/net/{}/address", net.bridge));
    let avant = lue().unwrap();
    assert_eq!(avant.trim(), "02:52:0a:58:01:01");
    for i in 0..6 {
        let _i = instance(&mut ipam, "e/mac", &net, &format!("mac-{i}"));
        assert_eq!(lue().unwrap(), avant);
    }
    assert_eq!(lue().unwrap(), avant);
}
