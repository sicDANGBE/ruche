//! Un service bavard et ses visiteurs : WebSocket, gros envois, adresse
//! d'origine.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::{Client, Pki};

pub const HOST: &str = "site.test";
/// Plus que tous les tampons du chemin réunis.
const GROS: usize = 200 << 20;

async fn entete(s: &mut BufReader<TcpStream>) -> String {
    let mut h = String::new();
    while !h.ends_with("\r\n\r\n") {
        assert_ne!(s.read_line(&mut h).await.unwrap(), 0);
    }
    h.to_ascii_lowercase()
}

/// Service qui accepte un WebSocket (puis fait écho), compte un envoi, ou
/// renvoie l'adresse de visiteur reçue.
pub async fn service() -> SocketAddr {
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

pub async fn websocket(pki: &Pki, addr: SocketAddr) {
    websocket_ouvert(pki, addr, 3).await;
}

pub async fn websocket_ouvert(pki: &Pki, addr: SocketAddr, tours: u8) {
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

pub async fn gros_envoi(pki: &Pki, addr: SocketAddr) {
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

/// Adresse de visiteur que le service a reçue, d'un visiteur qui ment.
pub async fn adresse_vue(pki: &Pki, addr: SocketAddr) -> String {
    let mut s = Client::new(pki).connect(addr, HOST).await.unwrap();
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\nX-Forwarded-For: 8.8.8.8\r\nX-Forwarded-For: 9.9.9.9\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut rep = String::new();
    let _ = s.read_to_string(&mut rep).await;
    rep.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned()
}
