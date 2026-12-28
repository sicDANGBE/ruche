mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ruche_config::{HttpMode, TlsVersion};
use ruche_proxy::certs::{CertSource, StaticCerts};
use ruche_proxy::table::{HttpsRoute, TlsRoute};
use ruche_proxy::{IngressConfig, RouteTable, https, run_ingress};
use support::{Client, Pki, backend, echo, free_port, request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

fn route(host: &str, path: &str, http: HttpMode, up: SocketAddr) -> HttpsRoute {
    HttpsRoute {
        namespace: "maison".into(),
        host: host.into(),
        path: path.into(),
        http,
        upstreams: vec![up],
        machines: vec![],
    }
}

struct Https {
    addr: SocketAddr,
    table: watch::Sender<Arc<RouteTable>>,
    _shutdown: watch::Sender<bool>,
}

async fn start(pki: &Pki, hosts: &[&str], table: RouteTable) -> Https {
    let certs = StaticCerts::default();
    for h in hosts {
        certs.insert(h, pki.leaf(h));
    }
    let certs: Arc<dyn CertSource> = Arc::new(certs);
    let (tx, rx) = watch::channel(Arc::new(table));
    let (stx, srx) = watch::channel(false);
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(https::serve_https(
        l,
        rx,
        certs,
        ruche_proxy::aucune_machine(),
        srx,
    ));
    Https {
        addr,
        table: tx,
        _shutdown: stx,
    }
}

#[tokio::test]
async fn https_routes_by_host() {
    let pki = Pki::new();
    let (a, b, api) = (
        backend("A", Duration::ZERO).await,
        backend("B", Duration::ZERO).await,
        backend("API", Duration::ZERO).await,
    );
    let table = RouteTable {
        https: vec![
            route("a.test", "/", HttpMode::Refuse, a),
            route("a.test", "/api", HttpMode::Refuse, api),
            route("b.test", "/", HttpMode::Refuse, b),
        ],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test", "b.test"], table).await;
    let c = Client::new(&pki);
    assert_eq!(c.get(p.addr, "a.test", "/").await.unwrap().body, "A");
    assert_eq!(c.get(p.addr, "b.test", "/x").await.unwrap().body, "B");
    assert_eq!(
        c.get(p.addr, "a.test", "/api/v1").await.unwrap().body,
        "API"
    );
    assert_eq!(
        c.get(p.addr, "a.test", "/apix").await.unwrap().body,
        "A",
        "préfixe au segment près"
    );
    let r = c.get(p.addr, "a.test", "/").await.unwrap();
    assert_eq!(r.header("x-seen-proto"), Some("https"));
    assert!(
        c.get(p.addr, "c.test", "/").await.is_err(),
        "pas de certificat : poignée de main refusée"
    );
}

/// Une copie vient de tomber, et la table l'annonce encore : personne ne le voit.
#[tokio::test]
async fn a_dead_copy_is_skipped() {
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let dead = SocketAddr::from(([127, 0, 0, 1], free_port().await));
    let mut r = route("a.test", "/", HttpMode::Refuse, a);
    r.upstreams = vec![dead, a, dead];
    let mut lost = route("b.test", "/", HttpMode::Refuse, dead);
    lost.upstreams = vec![dead, dead];
    let table = RouteTable {
        https: vec![r, lost],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test", "b.test"], table).await;
    let c = Client::new(&pki);
    for i in 0..9 {
        let r = c.get(p.addr, "a.test", "/").await.unwrap();
        assert_eq!((r.status, r.body.as_str()), (200, "A"), "visite {i}");
    }
    assert_eq!(c.get(p.addr, "b.test", "/").await.unwrap().status, 502);
}

/// Tuée après avoir pris la demande : une lecture va à une autre copie, une
/// seule fois ; un envoi, qui a pu agir, n'est jamais refait.
#[tokio::test]
async fn a_read_cut_by_a_dying_copy_goes_to_another() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mourante = l.local_addr().unwrap();
    let prises = Arc::new(AtomicUsize::new(0));
    let compte = prises.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let _ = s.read(&mut [0; 2048]).await;
            compte.fetch_add(1, Ordering::Relaxed);
        }
    });
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let vers = |host, upstreams| {
        let mut r = route(host, "/", HttpMode::Refuse, a);
        r.upstreams = upstreams;
        r
    };
    let table = RouteTable {
        https: vec![
            vers("a.test", vec![mourante, a]),
            vers("b.test", vec![mourante; 3]),
            vers("c.test", vec![mourante]),
        ],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test", "b.test", "c.test"], table).await;
    let c = Client::new(&pki);
    let r = c.get(p.addr, "a.test", "/").await.unwrap();
    assert_eq!((r.status, r.body.as_str()), (200, "A"));
    assert_eq!(
        prises.swap(0, Ordering::Relaxed),
        1,
        "prise par la mourante"
    );

    // Une demande qui tue l'application n'est pas donnée à toutes les copies.
    assert_eq!(c.get(p.addr, "b.test", "/").await.unwrap().status, 502);
    assert_eq!(prises.swap(0, Ordering::Relaxed), 2);
    assert_eq!(c.get(p.addr, "c.test", "/").await.unwrap().status, 502);
    assert_eq!(prises.swap(0, Ordering::Relaxed), 1);

    let mut s = c.connect(p.addr, "b.test").await.unwrap();
    let envoi =
        "POST / HTTP/1.1\r\nHost: b.test\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    s.write_all(envoi.as_bytes()).await.unwrap();
    let mut rendu = Vec::new();
    let _ = s.read_to_end(&mut rendu).await;
    assert!(rendu.starts_with(b"HTTP/1.1 502"), "{rendu:?}");
    assert_eq!(prises.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn tls_below_minimum_refused() {
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let table = RouteTable {
        tls_min: TlsVersion::V1_3,
        https: vec![route("a.test", "/", HttpMode::Refuse, a)],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test"], table).await;
    let mut c = Client::new(&pki);
    assert_eq!(c.get(p.addr, "a.test", "/").await.unwrap().status, 200);
    c.tls12_only = true;
    assert!(
        c.get(p.addr, "a.test", "/").await.is_err(),
        "TLS 1.2 refusé quand le socle exige 1.3"
    );
    p.table
        .send_modify(|t| Arc::make_mut(t).tls_min = TlsVersion::V1_2);
    assert_eq!(
        c.get(p.addr, "a.test", "/").await.unwrap().status,
        200,
        "socle assoupli sans redémarrage"
    );
}

#[tokio::test]
async fn security_headers_added() {
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let p = start(
        &pki,
        &["a.test"],
        RouteTable {
            https: vec![route("a.test", "/", HttpMode::Refuse, a)],
            ..RouteTable::default()
        },
    )
    .await;
    let r = Client::new(&pki).get(p.addr, "a.test", "/").await.unwrap();
    assert_eq!(
        r.header("strict-transport-security"),
        Some("max-age=31536000")
    );
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(r.header("x-frame-options"), Some("SAMEORIGIN"));
    assert!(r.header("referrer-policy").is_some());
}

#[tokio::test]
async fn unknown_host_or_no_instance() {
    let pki = Pki::new();
    let table = RouteTable {
        https: vec![HttpsRoute {
            namespace: "m".into(),
            host: "a.test".into(),
            path: "/".into(),
            http: HttpMode::Refuse,
            upstreams: vec![],
            machines: vec![],
        }],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test", "*.other.test"], table).await;
    let c = Client::new(&pki);
    assert_eq!(
        c.get(p.addr, "a.test", "/").await.unwrap().status,
        503,
        "aucune instance prête"
    );
    assert_eq!(
        c.get(p.addr, "x.other.test", "/").await.unwrap().status,
        404,
        "certificat joker mais pas de route"
    );
}

/// Une instance tombée, encore dans la table : la suivante répond, même à un
/// envoi, et la connexion gardée ouverte ne ramène pas à la mauvaise.
#[tokio::test]
async fn next_instance_answers_for_a_dead_one() {
    let pki = Pki::new();
    let morte: SocketAddr = format!("127.0.0.1:{}", free_port().await).parse().unwrap();
    let mut r = route("a.test", "/", HttpMode::Refuse, morte);
    r.upstreams.push(backend("vivante", Duration::ZERO).await);
    let mut seule = route("b.test", "/", HttpMode::Refuse, morte);
    seule.upstreams.push(morte);
    let table = RouteTable {
        https: vec![r, seule],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test", "b.test"], table).await;
    let c = Client::new(&pki);
    for _ in 0..6 {
        let r = c.get(p.addr, "a.test", "/").await.unwrap();
        assert_eq!((r.status, r.body.as_str()), (200, "vivante"));
    }
    assert_eq!(c.get(p.addr, "b.test", "/").await.unwrap().status, 502);
}

#[tokio::test]
async fn rate_limit_returns_429() {
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let table = RouteTable {
        rate_limit_per_ip: 2,
        https: vec![route("a.test", "/", HttpMode::Refuse, a)],
        ..RouteTable::default()
    };
    let p = start(&pki, &["a.test"], table).await;
    let c = Client::new(&pki);
    let mut codes = Vec::new();
    for _ in 0..4 {
        codes.push(c.get(p.addr, "a.test", "/").await.unwrap().status);
    }
    assert_eq!(&codes[..2], &[200, 200]);
    assert!(codes[2..].contains(&429), "{codes:?}");
}

#[tokio::test]
async fn porte_change_without_restart() {
    let pki = Pki::new();
    let (slow, b) = (
        backend("A", Duration::from_millis(600)).await,
        backend("B", Duration::ZERO).await,
    );
    let p = start(
        &pki,
        &["a.test"],
        RouteTable {
            https: vec![route("a.test", "/", HttpMode::Refuse, slow)],
            ..RouteTable::default()
        },
    )
    .await;
    let c = Arc::new(Client::new(&pki));
    let (c2, addr) = (c.clone(), p.addr);
    let inflight = tokio::spawn(async move { c2.get(addr, "a.test", "/").await.unwrap().body });
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.table.send_replace(Arc::new(RouteTable {
        https: vec![route("a.test", "/", HttpMode::Refuse, b)],
        ..RouteTable::default()
    }));
    assert_eq!(
        c.get(p.addr, "a.test", "/").await.unwrap().body,
        "B",
        "nouvelle table prise en compte"
    );
    assert_eq!(
        inflight.await.unwrap(),
        "A",
        "la requête en cours n'est pas coupée"
    );
}

async fn http_get(addr: SocketAddr, host: &str, path: &str) -> std::io::Result<support::Response> {
    let mut s = tokio::net::TcpStream::connect(addr).await?;
    request(&mut s, host, path).await
}

async fn wait_port(addr: SocketAddr, open: bool) {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() == open {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("le port {addr} n'est pas passé à open={open}");
}

#[tokio::test]
async fn port_80_closed_without_explicit_porte_and_redirects_when_asked() {
    let pki = Pki::new();
    let a = backend("A", Duration::ZERO).await;
    let certs: Arc<dyn CertSource> = Arc::new(StaticCerts::default());
    let cfg = IngressConfig {
        https: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        http: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        tls_bind: "127.0.0.1".parse().unwrap(),
    };
    let (tx, rx) = watch::channel(Arc::new(RouteTable {
        https: vec![route("a.test", "/", HttpMode::Refuse, a)],
        ..RouteTable::default()
    }));
    let (_stx, srx) = watch::channel(false);
    tokio::spawn(run_ingress(
        cfg,
        rx,
        certs,
        ruche_proxy::aucune_machine(),
        srx,
        Arc::default(),
    ));
    wait_port(cfg.https, true).await;
    assert!(
        tokio::net::TcpStream::connect(cfg.http).await.is_err(),
        "80 fermé par défaut"
    );

    tx.send_replace(Arc::new(RouteTable {
        https: vec![route("a.test", "/", HttpMode::Redirect, a)],
        ..RouteTable::default()
    }));
    wait_port(cfg.http, true).await;
    let r = http_get(cfg.http, "a.test", "/x?y=1").await.unwrap();
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("https://a.test/x?y=1"));
    assert_eq!(http_get(cfg.http, "b.test", "/").await.unwrap().status, 404);

    tx.send_replace(Arc::new(RouteTable {
        https: vec![route("a.test", "/", HttpMode::Clear, a)],
        hsts: false,
        ..RouteTable::default()
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let r = http_get(cfg.http, "a.test", "/").await.unwrap();
    assert_eq!(
        (r.status, r.body.as_str(), r.header("x-seen-proto")),
        (200, "A", Some("http"))
    );
    assert!(r.header("strict-transport-security").is_none());

    tx.send_replace(Arc::new(RouteTable {
        https: vec![route("a.test", "/", HttpMode::Refuse, a)],
        ..RouteTable::default()
    }));
    wait_port(cfg.http, false).await;
    drop(pki);
}

async fn tls_port(
    pki: &Pki,
    sources: &[&str],
    client_cert: bool,
) -> (
    u16,
    watch::Sender<Arc<RouteTable>>,
    watch::Sender<bool>,
    Arc<StaticCerts>,
) {
    let up = echo().await;
    let port = free_port().await;
    let certs = Arc::new(StaticCerts::default());
    certs.insert("pg.test", pki.leaf("pg.test"));
    let table = RouteTable {
        tls: vec![TlsRoute {
            namespace: "maison".into(),
            port,
            host: "pg.test".into(),
            sources: sources.iter().map(|s| s.parse().unwrap()).collect(),
            client_cert,
            upstreams: vec![up],
            machines: vec![],
        }],
        ..RouteTable::default()
    };
    let cfg = IngressConfig {
        https: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        http: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        tls_bind: "127.0.0.1".parse().unwrap(),
    };
    let (tx, rx) = watch::channel(Arc::new(table));
    let (stx, srx) = watch::channel(false);
    tokio::spawn(run_ingress(
        cfg,
        rx,
        certs.clone(),
        ruche_proxy::aucune_machine(),
        srx,
        Arc::default(),
    ));
    wait_port(format!("127.0.0.1:{port}").parse().unwrap(), true).await;
    (port, tx, stx, certs)
}

async fn ping(c: &Client, port: u16) -> std::io::Result<String> {
    let mut s = c
        .connect(format!("127.0.0.1:{port}").parse().unwrap(), "pg.test")
        .await?;
    s.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(2), s.read_exact(&mut buf))
        .await
        .map_err(std::io::Error::other)??;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[tokio::test]
async fn tls_entree_relays_and_filters_sources() {
    let pki = Pki::new();
    let (port, tx, _s, _c) = tls_port(&pki, &["127.0.0.1/32"], false).await;
    let c = Client::new(&pki);
    assert_eq!(ping(&c, port).await.unwrap(), "ping");
    tx.send_modify(|t| Arc::make_mut(t).tls[0].sources = vec!["10.0.0.0/8".parse().unwrap()]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(ping(&c, port).await.is_err(), "source hors liste refusée");
    let morte = format!("127.0.0.1:{}", free_port().await).parse().unwrap();
    tx.send_modify(|t| {
        let r = &mut Arc::make_mut(t).tls[0];
        r.sources = vec!["127.0.0.1/32".parse().unwrap()];
        r.upstreams.insert(0, morte);
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..3 {
        assert_eq!(ping(&c, port).await.unwrap(), "ping", "instance suivante");
    }
    tx.send_modify(|t| Arc::make_mut(t).tls.clear());
    wait_port(format!("127.0.0.1:{port}").parse().unwrap(), false).await;
}

#[tokio::test]
async fn tls_entree_requires_client_cert_when_asked() {
    let pki = Pki::new();
    let (port, _tx, _s, certs) = tls_port(&pki, &["127.0.0.1/32"], true).await;
    let mut c = Client::new(&pki);
    assert!(
        ping(&c, port).await.is_err(),
        "aucune autorité cliente : refus"
    );
    let client_ca = Pki::new();
    certs.set_client_roots("maison", client_ca.roots.clone());
    assert!(
        ping(&c, port).await.is_err(),
        "sans certificat client : refus"
    );
    c.client_cert = Some(Pki::new().issue("intrus"));
    assert!(
        ping(&c, port).await.is_err(),
        "certificat d'une autre autorité : refus"
    );
    c.client_cert = Some(client_ca.issue("client.maison"));
    assert_eq!(ping(&c, port).await.unwrap(), "ping");
}

/// Mise à jour de Ruche sous des visites continues : aucune n'est refusée.
#[tokio::test(flavor = "multi_thread")]
async fn no_visit_is_refused_when_ruche_is_replaced() {
    let pki = Pki::new();
    let vif = backend("A", Duration::ZERO).await;
    let lent = backend("B", Duration::from_millis(600)).await;
    let certs = Arc::new(StaticCerts::default());
    certs.insert("a.test", pki.leaf("a.test"));
    let cfg = IngressConfig {
        https: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        http: format!("127.0.0.1:{}", free_port().await).parse().unwrap(),
        tls_bind: "127.0.0.1".parse().unwrap(),
    };
    let table = |http| {
        Arc::new(RouteTable {
            https: vec![
                route("a.test", "/", http, vif),
                route("a.test", "/lent", http, lent),
            ],
            ..RouteTable::default()
        })
    };
    let systemd = ruche_reprise::essai::Systemd::new();
    let lancer = |http| {
        let (tx, rx) = watch::channel(table(http));
        let (stx, srx) = watch::channel(false);
        let (certs, reserve) = (certs.clone(), Arc::new(systemd.reserve()));
        let noeuds = ruche_proxy::aucune_machine();
        let t = tokio::spawn(run_ingress(cfg, rx, certs, noeuds, srx, reserve));
        (tx, stx, t)
    };
    let mut ruche = lancer(HttpMode::Clear);
    wait_port(cfg.https, true).await;
    wait_port(cfg.http, true).await;

    let fin = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let c = Arc::new(Client::new(&pki));
    let visiteurs: Vec<_> = ["/", "/", "/lent"]
        .into_iter()
        .map(|chemin| {
            let (c, fin) = (c.clone(), fin.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !fin.load(std::sync::atomic::Ordering::Relaxed) {
                    let r = c.get(cfg.https, "a.test", chemin).await;
                    assert_eq!(r.expect("visite refusée").status, 200);
                    n += 1;
                }
                n
            })
        })
        .collect();
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Un visiteur qui garde sa connexion sans rien demander ne retient rien.
        let _muet = c.connect(cfg.https, "a.test").await.unwrap();
        let debut = std::time::Instant::now();
        ruche.1.send_replace(true);
        ruche.2.await.unwrap().unwrap();
        assert!(debut.elapsed() < Duration::from_millis(1500));
        tokio::time::sleep(Duration::from_millis(100)).await;
        ruche = lancer(HttpMode::Clear);
    }
    fin.store(true, std::sync::atomic::Ordering::Relaxed);
    for v in visiteurs {
        assert!(v.await.unwrap() > 2);
    }

    // Le 80 ne sert plus : systemd ne le garde pas ouvert dans le vide.
    ruche.0.send_replace(table(HttpMode::Refuse));
    wait_port(cfg.http, false).await;
    assert_eq!(systemd.noms().len(), 1, "{:?}", systemd.noms());
}
