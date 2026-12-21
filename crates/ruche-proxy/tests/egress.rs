mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ruche_proxy::RouteTable;
use ruche_proxy::egress::{Egress, is_public};
use ruche_proxy::table::{EgressNamespace, EgressRule};
use support::echo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn table(rules: Vec<EgressRule>) -> RouteTable {
    RouteTable {
        egress: vec![EgressNamespace {
            namespace: "maison".into(),
            subnet: "127.0.0.0/8".parse().unwrap(),
            rules,
        }],
        ..RouteTable::default()
    }
}

async fn start(
    t: RouteTable,
    internal: bool,
) -> (SocketAddr, Arc<Egress>, watch::Sender<Arc<RouteTable>>) {
    let (tx, rx) = watch::channel(Arc::new(t));
    let e = if internal {
        Egress::new_allowing_internal(rx)
    } else {
        Egress::new(rx)
    };
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(e.clone().serve(l));
    (addr, e, tx)
}

async fn connect(proxy: SocketAddr, target: &str) -> (String, TcpStream) {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b))
            .await
            .unwrap()
            .unwrap();
        if n == 0 {
            break;
        }
        buf.push(b[0]);
    }
    let status = String::from_utf8_lossy(&buf)
        .split("\r\n")
        .next()
        .unwrap_or("")
        .to_string();
    (status, s)
}

#[tokio::test]
async fn egress_allowed_domain_tunnels() {
    let up = echo().await;
    let rule = EgressRule {
        domains: vec!["localhost".into()],
        ports: vec![up.port()],
    };
    let (proxy, e, _tx) = start(table(vec![rule]), true).await;
    let (status, mut s) = connect(proxy, &format!("localhost:{}", up.port())).await;
    assert_eq!(status, "HTTP/1.1 200 Connection Established");
    s.write_all(b"hello").await.unwrap();
    let mut buf = [0u8; 5];
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello");
    assert_eq!(
        e.counters()
            .get(&("maison".to_string(), "localhost".to_string())),
        Some(&1),
        "connexion comptée"
    );
}

#[tokio::test]
async fn egress_denied_domain_403() {
    let up = echo().await;
    let rule = EgressRule {
        domains: vec!["api.example.org".into()],
        ports: vec![443],
    };
    let (proxy, e, _tx) = start(table(vec![rule]), true).await;
    assert_eq!(
        connect(proxy, &format!("localhost:{}", up.port())).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        connect(proxy, "api.example.org:80").await.0,
        "HTTP/1.1 403 Forbidden",
        "port non listé"
    );
    assert_eq!(
        connect(proxy, "evil.api.example.org:443").await.0,
        "HTTP/1.1 403 Forbidden",
        "sous-domaine non listé"
    );
    assert!(e.counters().is_empty());
}

#[tokio::test]
async fn no_envol_means_no_egress() {
    let up = echo().await;
    let (proxy, _e, tx) = start(table(vec![]), true).await;
    assert_eq!(
        connect(proxy, &format!("localhost:{}", up.port())).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    // Source qui n'appartient à aucun projet.
    tx.send_replace(Arc::new(RouteTable::default()));
    assert_eq!(
        connect(proxy, &format!("localhost:{}", up.port())).await.0,
        "HTTP/1.1 403 Forbidden"
    );
}

#[tokio::test]
async fn egress_refuses_internal_destinations() {
    let up = echo().await;
    let rule = EgressRule {
        domains: vec!["localhost".into(), "127.0.0.1".into()],
        ports: vec![up.port()],
    };
    let (proxy, _e, _tx) = start(table(vec![rule]), false).await;
    assert_eq!(
        connect(proxy, &format!("localhost:{}", up.port())).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    assert_eq!(
        connect(proxy, &format!("127.0.0.1:{}", up.port())).await.0,
        "HTTP/1.1 403 Forbidden"
    );
    for ip in [
        "10.88.1.2",
        "169.254.169.254",
        "100.64.0.1",
        "::1",
        "fd00::1",
        "::ffff:192.168.1.1",
        "0.0.0.0",
    ] {
        assert!(!is_public(ip.parse().unwrap()), "{ip}");
    }
    assert!(is_public("1.1.1.1".parse().unwrap()));
    assert!(is_public("2606:4700::1111".parse().unwrap()));
}

#[tokio::test]
async fn egress_only_connect() {
    let (proxy, _e, _tx) = start(table(vec![]), true).await;
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(b"GET http://example.org/ HTTP/1.1\r\nHost: example.org\r\n\r\n")
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 405"), "{out}");
}
