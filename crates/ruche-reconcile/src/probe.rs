//! Sondes réseau : TCP (connexion acceptée) et HTTP (GET, 2xx ou 3xx).
//! La sonde « exec » passe par le runtime (voir [`crate::Driver::probe`]).

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Taille maximale lue pour la ligne de statut.
const MAX_STATUS_LINE: usize = 1024;

/// Vrai si une connexion TCP s'établit dans le délai.
pub async fn tcp(addr: SocketAddr, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Vrai si `GET path` répond 2xx ou 3xx dans le délai.
pub async fn http(addr: SocketAddr, path: &str, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, http_status(addr, path))
        .await
        .ok()
        .flatten()
        .is_some_and(|code| (200..400).contains(&code))
}

async fn http_status(addr: SocketAddr, path: &str) -> Option<u16> {
    if !path.starts_with('/') || path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return None;
    }
    let mut s = TcpStream::connect(addr).await.ok()?;
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nUser-Agent: ruche-probe\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0u8; 128];
    while !buf.contains(&b'\n') && buf.len() < MAX_STATUS_LINE {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let line = std::str::from_utf8(&buf[..buf.iter().position(|&b| b == b'\n')?]).ok()?;
    let mut parts = line.split_ascii_whitespace();
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}
