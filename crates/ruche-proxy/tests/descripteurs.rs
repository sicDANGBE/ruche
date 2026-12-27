//! Dans son propre processus : ce test épuise les descripteurs.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ruche_config::HttpMode;
use ruche_proxy::certs::StaticCerts;
use ruche_proxy::table::HttpsRoute;
use ruche_proxy::{IngressConfig, RouteTable, aucune_machine, run_ingress};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use support::{Client, Pki, backend, request};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::watch;

async fn entree(pki: &Pki) -> (SocketAddr, SocketAddr, impl Sized) {
    let libre = || {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (https, http) = (libre(), libre());
    let certs = StaticCerts::default();
    certs.insert("a.test", pki.leaf("a.test"));
    let (table, rx) = watch::channel(Arc::new(RouteTable {
        rate_limit_per_ip: 0,
        https: vec![HttpsRoute {
            namespace: "m".into(),
            host: "a.test".into(),
            path: "/".into(),
            http: HttpMode::Clear,
            upstreams: vec![backend("A", Duration::ZERO).await],
            machines: vec![],
        }],
        ..RouteTable::default()
    }));
    let (stop, srx) = watch::channel(false);
    let cfg = IngressConfig {
        https,
        http,
        tls_bind: https.ip(),
    };
    tokio::spawn(run_ingress(
        cfg,
        rx,
        Arc::new(certs),
        aucune_machine(),
        srx,
        Arc::default(),
    ));
    for a in [https, http] {
        while TcpStream::connect(a).await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    (https, http, (table, stop))
}

/// Plus de descripteur libre : l'entrée attend, elle ne se ferme pas.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_survives_a_flood() {
    let pki = Pki::new();
    let (https, http, _garde) = entree(&pki).await;
    let c = Client::new(&pki);
    assert_eq!(c.get(https, "a.test", "/").await.unwrap().status, 200);

    // Une même adresse ne tient qu'un nombre borné de connexions muettes ;
    // les visiteurs venus d'ailleurs sont servis.
    let mut muettes = Vec::new();
    for _ in 0..400 {
        let s = TcpSocket::new_v4().unwrap();
        s.bind("127.0.0.9:0".parse().unwrap()).unwrap();
        muettes.push(s.connect(https).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut fermees = 0;
    for s in &muettes {
        fermees += usize::from(matches!(s.try_read(&mut [0; 1]), Ok(0)) || s.take_error().is_err());
        fermees += usize::from(
            matches!(s.try_read(&mut [0; 1]), Err(e) if e.kind() != std::io::ErrorKind::WouldBlock),
        );
    }
    assert!(fermees >= 100, "{fermees} fermées");
    assert_eq!(c.get(https, "a.test", "/").await.unwrap().status, 200);
    drop(muettes);

    let max = getrlimit(Resource::Nofile).maximum;
    let low = Rlimit {
        current: Some(256),
        maximum: max,
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    setrlimit(Resource::Nofile, low).unwrap();
    // Leur descripteur est pris d'avance : il n'en restera aucun pour l'entrée.
    let visiteurs = [https, http].map(|a| (TcpSocket::new_v4().unwrap(), a));
    let mut all = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") {
        all.push(f);
    }
    let mut presents = Vec::new();
    for (s, a) in visiteurs {
        presents.push(s.connect(a).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop((all, presents));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = tokio::time::timeout(Duration::from_secs(10), c.get(https, "a.test", "/")).await;
    assert_eq!(r.expect("443 sourd").unwrap().status, 200);
    let mut s = TcpStream::connect(http).await.expect("port 80 fermé");
    assert_eq!(request(&mut s, "a.test", "/").await.unwrap().status, 200);
}
