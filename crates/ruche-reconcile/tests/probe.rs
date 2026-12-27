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
    assert!(probe::tcp(server("x").await, T).await.is_ok());
    assert!(probe::tcp(closed_port().await, T).await.is_err());
}

#[tokio::test]
async fn probe_http_status_codes() {
    assert!(
        probe::http(server("HTTP/1.1 200 OK\r\n\r\n").await, "/health", T)
            .await
            .is_ok()
    );
    assert!(
        probe::http(
            server("HTTP/1.0 302 Found\r\nLocation: /\r\n\r\n").await,
            "/",
            T
        )
        .await
        .is_ok()
    );
    assert!(
        probe::http(server("HTTP/1.1 500 Oops\r\n\r\n").await, "/", T)
            .await
            .is_err()
    );
    assert!(
        probe::http(server("HTTP/1.1 404 Not Found\r\n\r\n").await, "/", T)
            .await
            .is_err()
    );
    assert!(
        probe::http(server("garbage\r\n").await, "/", T)
            .await
            .is_err()
    );
    assert!(probe::http(closed_port().await, "/", T).await.is_err());
}

#[tokio::test]
async fn probe_http_refuses_header_injection() {
    let a = server("HTTP/1.1 200 OK\r\n\r\n").await;
    assert!(probe::http(a, "/\r\nX-Evil: 1", T).await.is_err());
    assert!(probe::http(a, "health", T).await.is_err());
}

#[tokio::test]
async fn probe_http_times_out() {
    let a = server("").await;
    let start = Instant::now();
    assert!(probe::http(a, "/", T).await.is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn probe_failures_say_why() {
    let why = async |a, path| probe::http(a, path, T).await.unwrap_err();
    let refused = probe::tcp(closed_port().await, T).await.unwrap_err();
    assert_eq!(refused, "connexion refusée");
    assert_eq!(why(closed_port().await, "/").await, "connexion refusée");
    assert_eq!(
        why(server("HTTP/1.1 503 Nope\r\n\r\n").await, "/").await,
        "réponse HTTP 503"
    );
    assert_eq!(
        why(server("garbage\r\n").await, "/").await,
        "réponse qui n'est pas du HTTP/1"
    );
    assert_eq!(why(server("").await, "/").await, "pas de réponse en 0.5 s");
    let a = server("HTTP/1.1 200 OK\r\n\r\n").await;
    assert_eq!(why(a, "health").await, "chemin de sonde invalide");
}
