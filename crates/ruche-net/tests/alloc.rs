use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use ruche_config::{Kind, ObjectKey};
use ruche_core::NamespacePath;
use ruche_net::{Ipam, NetError, PortRange, reserved_ports_sysctl};

fn ns(s: &str) -> NamespacePath {
    s.parse().unwrap()
}

fn porte(n: &str) -> ObjectKey {
    ObjectKey {
        kind: Kind::Porte,
        namespace: ns("equipe/web"),
        name: n.parse().unwrap(),
    }
}

#[test]
fn ipam_unique_subnets() {
    let mut ipam = Ipam::default();
    let a = ipam.project(&ns("equipe/web")).unwrap();
    let b = ipam.project(&ns("equipe/data")).unwrap();
    assert_ne!(a.subnet, b.subnet);
    assert_eq!(a.prefix, 24);
    assert!(a.subnet.octets()[0..2] == [10, 88]);
    assert_eq!(a.gateway, Ipv4Addr::from(u32::from(a.subnet) + 1));
    assert!(
        a.bridge.starts_with("rb-") && a.bridge.len() <= 15,
        "{}",
        a.bridge
    );
    assert_eq!(ipam.project(&ns("equipe/web")).unwrap(), a, "idempotent");
    let back: Ipam = serde_json::from_str(&serde_json::to_string(&ipam).unwrap()).unwrap();
    assert_eq!(back, ipam, "persistable dans l'état");
}

#[test]
fn ipam_instance_addresses() {
    let mut ipam = Ipam::default();
    let p = ipam.project(&ns("equipe/web")).unwrap();
    let a = ipam.instance(&ns("equipe/web"), "web-1").unwrap();
    let b = ipam.instance(&ns("equipe/web"), "web-2").unwrap();
    assert_ne!(a, b);
    assert_ne!(a, p.gateway);
    assert_eq!(
        ipam.instance(&ns("equipe/web"), "web-1").unwrap(),
        a,
        "idempotent"
    );
    ipam.release_instance(&ns("equipe/web"), "web-1");
    for i in 0..253 {
        if let Err(e) = ipam.instance(&ns("equipe/web"), &format!("x-{i}")) {
            assert!(matches!(e, NetError::Exhausted(_)));
            assert_eq!(i, 252, "253 adresses d'instance par /24");
            return;
        }
    }
    panic!("pas d'épuisement");
}

#[test]
fn ipam_exhaustion_error() {
    let mut ipam = Ipam::default();
    let mut n = 0;
    let err = loop {
        match ipam.project(&ns(&format!("e/p{n}"))) {
            Ok(_) => n += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(n, 255, "10.88.1.0 à 10.88.255.0");
    assert_eq!(err.code(), "R0501");
    ipam.release_project(&ns("e/p3"));
    assert!(
        ipam.project(&ns("e/nouveau")).is_ok(),
        "un sous-réseau libéré se réutilise"
    );
}

#[test]
fn port_allocator_bounds() {
    let mut r = PortRange::default();
    assert_eq!((r.start, r.len), (30000, 300));
    let p = r.allocate(&porte("broker"), &[]).unwrap();
    assert!((30010..=30299).contains(&p), "{p}");
    assert_eq!(r.allocate(&porte("broker"), &[]).unwrap(), p, "idempotent");
    let un = [(porte("autre").namespace, 1)];
    let err = r.allocate(&porte("autre"), &un).unwrap_err();
    assert_eq!(err.code(), "R0502", "quota du namespace atteint");
    r.release(&porte("broker"));
    assert!(r.allocate(&porte("autre"), &un).is_ok());
}

#[test]
fn reserved_ports_never_allocated() {
    let mut r = PortRange::default();
    let mut seen = vec![];
    for i in 0..290 {
        let p = r.allocate(&porte(&format!("p{i}")), &[]).unwrap();
        assert!(p >= 30010, "30000–30009 réservés au cluster : {p}");
        seen.push(p);
    }
    assert_eq!(r.allocate(&porte("trop"), &[]).unwrap_err().code(), "R0501");
}

#[test]
fn reserved_ports_sysctl_value() {
    let r = PortRange::default();
    assert_eq!(reserved_ports_sysctl("", &r), "30000-30299");
    assert_eq!(
        reserved_ports_sysctl("8080,9000-9010\n", &r),
        "8080,9000-9010,30000-30299"
    );
    assert_eq!(
        reserved_ports_sysctl("30000-30299", &r),
        "30000-30299",
        "déjà présent"
    );
}

#[test]
fn a_door_never_takes_a_reserved_or_avoided_port() {
    let cle = |nom: &str| ObjectKey {
        kind: ruche_config::Kind::Porte,
        namespace: "maison".parse().unwrap(),
        name: nom.parse().unwrap(),
    };
    let mut p = PortRange::default();
    for port in [22, 443, 30001, 30009, 30300] {
        assert!(!p.fixer(&cle("a"), port), "{port}");
    }
    assert!(p.fixer(&cle("a"), 30299));
    assert!(!p.fixer(&cle("b"), 30299));
    assert_eq!(
        p.allocate_sauf(&cle("b"), &[], &[30010, 30011]).unwrap(),
        30012
    );
}

#[test]
fn passages_are_taken_from_the_top() {
    let web = ns("equipe/web");
    let mut ipam = Ipam::default();
    let i = ipam.instance(&web, "web-1").unwrap();
    let a = ipam.passage(&web, "base").unwrap();
    let b = ipam.passage(&web, "cache").unwrap();
    assert_eq!(
        [i, a, b].map(|a| a.octets()[3]),
        [2, 254, 253],
        "loin des instances"
    );
    assert_eq!(ipam.passage(&web, "base").unwrap(), a, "stable");
    let lus = [("base".to_owned(), a), ("cache".to_owned(), b)];
    assert_eq!(ipam.passages(&web), BTreeMap::from(lus));
    ipam.release_passage(&web, "base");
    assert_eq!(ipam.passages(&web).len(), 1);
    // Une instance du même nom est autre chose.
    assert_ne!(ipam.instance(&web, "cache").unwrap(), b);
}
