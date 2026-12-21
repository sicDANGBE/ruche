use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ruche_reconcile::probe;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const T: Duration = Duration::from_millis(500);

/// Serveur qui répond `reply` à chaque connexion (ou ne répond jamais si vide).
async fn server(reply: &'static str) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                if reply.is_empty() {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                } else {
                    let _ = s.write_all(reply.as_bytes()).await;
                }
            });
        }
    });
    addr
}

async fn closed_port() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

#[tokio::test]
async fn probe_tcp() {
    assert!(probe::tcp(server("x").await, T).await);
    assert!(!probe::tcp(closed_port().await, T).await);
}

#[tokio::test]
async fn probe_http_status_codes() {
    assert!(probe::http(server("HTTP/1.1 200 OK\r\n\r\n").await, "/health", T).await);
    assert!(
        probe::http(
            server("HTTP/1.0 302 Found\r\nLocation: /\r\n\r\n").await,
            "/",
            T
        )
        .await
    );
    assert!(!probe::http(server("HTTP/1.1 500 Oops\r\n\r\n").await, "/", T).await);
    assert!(!probe::http(server("HTTP/1.1 404 Not Found\r\n\r\n").await, "/", T).await);
    assert!(!probe::http(server("garbage\r\n").await, "/", T).await);
    assert!(!probe::http(closed_port().await, "/", T).await);
}

#[tokio::test]
async fn probe_http_refuses_header_injection() {
    let a = server("HTTP/1.1 200 OK\r\n\r\n").await;
    assert!(!probe::http(a, "/\r\nX-Evil: 1", T).await);
    assert!(!probe::http(a, "health", T).await);
}

#[tokio::test]
async fn probe_http_times_out() {
    let a = server("").await;
    let start = Instant::now();
    assert!(!probe::http(a, "/", T).await);
    assert!(start.elapsed() < Duration::from_secs(2));
}
