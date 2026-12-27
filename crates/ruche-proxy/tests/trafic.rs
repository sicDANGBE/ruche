//! Ce qu'un visiteur fait vraiment passer par une porte : WebSocket, gros
//! envois, adresse d'origine.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ruche_config::HttpMode;
use ruche_proxy::certs::StaticCerts;
use ruche_proxy::table::HttpsRoute;
use ruche_proxy::{RouteTable, https};
use support::{Client, Pki};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const HOST: &str = "site.test";
/// Plus que tous les tampons du chemin réunis.
const GROS: usize = 200 << 20;

struct Porte {
    addr: SocketAddr,
    _table: watch::Sender<Arc<RouteTable>>,
    _shutdown: watch::Sender<bool>,
}

async fn porte(pki: &Pki, service: SocketAddr) -> Porte {
    let certs = StaticCerts::default();
    certs.insert(HOST, pki.leaf(HOST));
    let (table, rx) = watch::channel(Arc::new(RouteTable {
        https: vec![HttpsRoute {
            namespace: "a/b".into(),
            host: HOST.into(),
            path: "/".into(),
            http: HttpMode::Refuse,
            upstreams: vec![service],
        }],
        ..RouteTable::default()
    }));
    let (shutdown, srx) = watch::channel(false);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(https::serve_https(
        l,
        rx,
        Arc::new(certs),
        ruche_proxy::aucune_machine(),
        srx,
    ));
    Porte {
        addr,
        _table: table,
        _shutdown: shutdown,
    }
}

async fn entete(s: &mut BufReader<TcpStream>) -> String {
    let mut h = String::new();
    while !h.ends_with("\r\n\r\n") {
        assert_ne!(s.read_line(&mut h).await.unwrap(), 0);
    }
    h.to_ascii_lowercase()
}

/// Service qui accepte un WebSocket (puis fait écho), compte un envoi, ou
/// renvoie l'adresse de visiteur reçue.
async fn service() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let mut s = BufReader::new(s);
                let h = entete(&mut s).await;
                if h.contains("upgrade: websocket") {
                    s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                        .await
                        .unwrap();
                    let mut b = [0u8; 4096];
                    while let Ok(n @ 1..) = s.read(&mut b).await {
                        s.write_all(&b[..n]).await.unwrap();
                    }
                    return;
                }
                let corps = if h.starts_with("post") {
                    let mut somme = 0u64;
                    let mut reste = GROS;
                    let mut b = vec![0u8; 65536];
                    while reste > 0 {
                        let n = s.read(&mut b).await.unwrap();
                        assert_ne!(n, 0, "envoi coupé");
                        somme += b[..n].iter().map(|&x| u64::from(x)).sum::<u64>();
                        reste -= n;
                    }
                    somme.to_string()
                } else {
                    h.lines()
                        .filter(|l| l.starts_with("x-forwarded-for:"))
                        .collect::<Vec<_>>()
                        .join("|")
                };
                let r = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{corps}",
                    corps.len()
                );
                s.write_all(r.as_bytes()).await.unwrap();
            });
        }
    });
    addr
}

async fn websocket(pki: &Pki, addr: SocketAddr) {
    websocket_ouvert(pki, addr, 3).await;
}

async fn websocket_ouvert(pki: &Pki, addr: SocketAddr, tours: u8) {
    let mut s = Client::new(pki).connect(addr, HOST).await.unwrap();
    s.write_all(format!("GET /ws HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut s = BufReader::new(s);
    let mut h = String::new();
    while !h.ends_with("\r\n\r\n") {
        assert_ne!(s.read_line(&mut h).await.unwrap(), 0);
    }
    assert!(h.starts_with("HTTP/1.1 101"), "{h}");
    for i in 0..tours {
        s.write_all(&[i; 100]).await.unwrap();
        s.flush().await.unwrap();
        let mut b = [0u8; 100];
        s.read_exact(&mut b).await.unwrap();
        assert_eq!(b, [i; 100]);
        if i + 1 < tours {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn gros_envoi(pki: &Pki, addr: SocketAddr) {
    let s = Client::new(pki).connect(addr, HOST).await.unwrap();
    let (mut r, mut w) = tokio::io::split(s);
    let envoi = tokio::spawn(async move {
        w.write_all(format!("POST /f HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: {GROS}\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let bloc = vec![3u8; 65536];
        for _ in 0..GROS / bloc.len() {
            w.write_all(&bloc).await.unwrap();
        }
        w.flush().await.unwrap();
        w
    });
    let mut rep = String::new();
    let _ = r.read_to_string(&mut rep).await;
    envoi.await.unwrap();
    assert!(rep.ends_with(&(GROS as u64 * 3).to_string()), "{rep}");
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_stays_open_both_ways() {
    let pki = Pki::new();
    let p = porte(&pki, service().await).await;
    websocket(&pki, p.addr).await;
}

/// Un service qui accepte plus vite que Pingora ne traite le corps vide de la
/// demande ne perd pas sa liaison.
#[tokio::test(flavor = "multi_thread")]
async fn websocket_survives_an_instant_answer() {
    let pki = Pki::new();
    let p = porte(&pki, service().await).await;
    for _ in 0..100 {
        websocket_ouvert(&pki, p.addr, 1).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn large_upload_arrives_whole() {
    let pki = Pki::new();
    let p = porte(&pki, service().await).await;
    gros_envoi(&pki, p.addr).await;
}

/// Un visiteur ne peut pas se faire passer pour une autre adresse.
#[tokio::test]
async fn visitor_address_cannot_be_forged() {
    let pki = Pki::new();
    let p = porte(&pki, service().await).await;
    let mut s = Client::new(&pki).connect(p.addr, HOST).await.unwrap();
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\nX-Forwarded-For: 8.8.8.8\r\nX-Forwarded-For: 9.9.9.9\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut rep = String::new();
    let _ = s.read_to_string(&mut rep).await;
    assert!(rep.ends_with("\r\n\r\nx-forwarded-for: 127.0.0.1"), "{rep}");
}
