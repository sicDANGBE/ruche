//! Ce qu'un visiteur fait vraiment passer par une porte : WebSocket, gros
//! envois, adresse d'origine.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;

use ruche_config::HttpMode;
use ruche_proxy::certs::StaticCerts;
use ruche_proxy::table::HttpsRoute;
use ruche_proxy::{RouteTable, https};
use support::Pki;
use support::visites::{HOST, adresse_vue, gros_envoi, service, websocket, websocket_ouvert};
use tokio::net::TcpListener;
use tokio::sync::watch;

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
            machines: vec![],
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
    let vue = adresse_vue(&pki, p.addr).await;
    assert_eq!(vue, "x-forwarded-for: 127.0.0.1");
}
