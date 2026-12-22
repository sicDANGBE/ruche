//! Sondes réseau : TCP (connexion acceptée) et HTTP (GET, 2xx ou 3xx).
//! La sonde « exec » passe par le runtime (voir [`crate::Driver::probe`]).

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Taille maximale lue pour la ligne de statut.
const MAX_STATUS_LINE: usize = 1024;

/// Établit une connexion TCP dans le délai, ou dit pourquoi c'est impossible.
pub async fn tcp(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    match tokio::time::timeout(timeout, TcpStream::connect(addr)).await {
        Ok(r) => r.map(|_| ()).map_err(|e| io_reason(&e)),
        Err(_) => Err(timed_out(timeout)),
    }
}

/// Réussit si `GET path` répond 2xx ou 3xx dans le délai, sinon dit pourquoi.
/// Le contenu de la réponse n'est jamais repris dans la raison.
pub async fn http(addr: SocketAddr, path: &str, timeout: Duration) -> Result<(), String> {
    match tokio::time::timeout(timeout, http_status(addr, path)).await {
        Ok(Ok(200..400)) => Ok(()),
        Ok(Ok(code)) => Err(format!("réponse HTTP {code}")),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(timed_out(timeout)),
    }
}

/// Raison d'une sonde sans réponse dans le délai.
pub(crate) fn timed_out(timeout: Duration) -> String {
    format!("pas de réponse en {} s", timeout.as_secs_f64())
}

fn io_reason(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => "connexion refusée".into(),
        io::ErrorKind::ConnectionReset => "connexion coupée par le service".into(),
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
            "instance injoignable".into()
        }
        _ => e.to_string(),
    }
}

async fn http_status(addr: SocketAddr, path: &str) -> Result<u16, String> {
    if !path.starts_with('/') || path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("chemin de sonde invalide".into());
    }
    let mut s = TcpStream::connect(addr).await.map_err(|e| io_reason(&e))?;
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nUser-Agent: ruche-probe\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes())
        .await
        .map_err(|e| io_reason(&e))?;
    let mut buf = Vec::with_capacity(128);
    let mut chunk = [0u8; 128];
    while !buf.contains(&b'\n') && buf.len() < MAX_STATUS_LINE {
        let n = s.read(&mut chunk).await.map_err(|e| io_reason(&e))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    parse_status(&buf).ok_or_else(|| "réponse qui n'est pas du HTTP/1".into())
}

fn parse_status(buf: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(&buf[..buf.iter().position(|&b| b == b'\n')?]).ok()?;
    let mut parts = line.split_ascii_whitespace();
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse().ok()
}
