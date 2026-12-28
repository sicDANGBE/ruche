//! Une requête arrive par une machine, le service est sur une autre.

mod support;

use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::net::{SocketAddr, SocketAddrV4};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ruche_config::HttpMode;
use ruche_proxy::certs::StaticCerts;
use ruche_proxy::egress::Egress;
use ruche_proxy::table::{EgressNamespace, EgressRule, HttpsRoute, TlsRoute};
use ruche_proxy::{
    Entree, IngressConfig, Octets, Origine, Ouverture, Porche, Relais, RouteTable, Tete, Visite,
    aucune_machine,
};
use support::visites::{HOST, adresse_vue, gros_envoi, service, websocket};
use support::{Client, Pki, backend, echo, free_port, request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Le lien entre machines, réduit à une connexion locale.
#[derive(Debug, Default)]
struct Lien {
    machines: Mutex<BTreeMap<u64, Arc<Porche>>>,
    /// Ce qui passe est cru, ou vient d'un témoin.
    temoin: bool,
    passees: Mutex<Vec<(u64, Tete)>>,
    entree: Mutex<Entree>,
}

impl Relais for Lien {
    fn ouvrir(&self, machine: u64, tete: Tete) -> Ouverture<'_> {
        Box::pin(async move {
            self.passees.lock().unwrap().push((machine, tete));
            let vers = self.machines.lock().unwrap().get(&machine).cloned();
            let vers = vers.ok_or_else(|| Error::other("éteinte"))?;
            let l = TcpListener::bind("127.0.0.1:0").await?;
            let ici = TcpStream::connect(l.local_addr()?).await?;
            let (la, _) = l.accept().await?;
            let visite = Visite {
                visiteur: tete.visiteur,
                fd: la.as_raw_fd(),
                origine: Origine::Relayee { sure: !self.temoin },
            };
            tokio::spawn(async move { vers.recevoir(tete.port, la, visite).await });
            Ok(Box::new(ici) as Box<dyn Octets>)
        })
    }
    fn entree(&self) -> Entree {
        self.entree.lock().unwrap().clone()
    }
}

struct Machine {
    porche: Arc<Porche>,
    https: SocketAddr,
    http: SocketAddr,
    _tenus: (watch::Sender<Arc<RouteTable>>, watch::Sender<bool>),
}

async fn machine(lien: &Arc<Lien>, id: u64, certs: StaticCerts, table: RouteTable) -> Machine {
    let (tx, rx) = watch::channel(Arc::new(table));
    let (stx, srx) = watch::channel(false);
    let porche = Porche::new(rx, Arc::new(certs), Some(lien.clone()), srx.clone()).unwrap();
    lien.machines.lock().unwrap().insert(id, porche.clone());
    let ip = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let cfg = IngressConfig {
        https: ip(free_port().await),
        http: ip(free_port().await),
        // Une adresse par machine : mêmes ports dédiés partout.
        tls_bind: [127, 0, 0, u8::try_from(id).unwrap() + 1].into(),
    };
    tokio::spawn(ruche_proxy::ouvrir(
        cfg,
        porche.clone(),
        aucune_machine(),
        srx,
        Arc::default(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    Machine {
        porche,
        https: cfg.https,
        http: cfg.http,
        _tenus: (tx, stx),
    }
}

fn route(host: &str, http: HttpMode, ici: Option<SocketAddr>, machines: &[u64]) -> HttpsRoute {
    HttpsRoute {
        namespace: "a/b".into(),
        host: host.into(),
        path: "/".into(),
        http,
        upstreams: ici.into_iter().collect(),
        machines: machines.to_vec(),
    }
}

fn table(https: Vec<HttpsRoute>) -> RouteTable {
    RouteTable {
        https,
        ..RouteTable::default()
    }
}

/// `site.test` est sur la machine 2 ; la 1 n'a aucun certificat.
async fn duo(pki: &Pki, service: SocketAddr, http: HttpMode) -> (Arc<Lien>, Machine, Machine) {
    let lien = Arc::new(Lien::default());
    let certs = StaticCerts::default();
    certs.insert(HOST, pki.leaf(HOST));
    let ici = table(vec![route(HOST, http, Some(service), &[])]);
    let b = machine(&lien, 2, certs, ici).await;
    let la = table(vec![route(HOST, http, None, &[2])]);
    let a = machine(&lien, 1, StaticCerts::default(), la).await;
    (lien, a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_large_upload_and_tls12_cross() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Refuse).await;
    websocket(&pki, a.https).await;
    gros_envoi(&pki, a.https).await;
    let mut vieux = Client::new(&pki);
    vieux.tls12_only = true;
    assert_eq!(vieux.get(a.https, HOST, "/").await.unwrap().status, 200);
    let passees = lien.passees.lock().unwrap();
    assert_eq!(passees.len(), 3);
    assert!(passees.iter().all(|(m, t)| *m == 2 && t.port == 443));
}

#[tokio::test(flavor = "multi_thread")]
async fn visitor_address_crosses_and_cannot_be_forged() {
    let pki = Pki::new();
    let (lien, a, b) = duo(&pki, service().await, HttpMode::Refuse).await;
    assert_eq!(
        adresse_vue(&pki, a.https).await,
        "x-forwarded-for: 127.0.0.1"
    );
    // L'adresse dite par l'autre machine, pas celle de la liaison.
    let tete = Tete {
        visiteur: "203.0.113.9:4000".parse().unwrap(),
        port: 443,
    };
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let relaye = lien.clone();
    tokio::spawn(async move {
        let (mut v, _) = l.accept().await.unwrap();
        let mut f = relaye.ouvrir(2, tete).await.unwrap();
        tokio::io::copy_bidirectional(&mut v, &mut f).await
    });
    let vue = adresse_vue(&pki, addr).await;
    assert_eq!(vue, "x-forwarded-for: 203.0.113.9");
    drop(b);
}

/// L'entrée s'arrête pendant qu'une autre machine prépare la réponse : elle
/// passe quand même.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_entrance_lets_the_answer_through() {
    let pki = Pki::new();
    let lent = backend("ok", Duration::from_millis(600)).await;
    let (_lien, a, _b) = duo(&pki, lent, HttpMode::Refuse).await;
    let c = Client::new(&pki);
    let arret = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        a._tenus.1.send_replace(true);
    };
    let (r, ()) = tokio::join!(c.get(a.https, HOST, "/"), arret);
    assert_eq!(r.unwrap().status, 200);
}

/// La limite de débit compte le visiteur, pas la machine qui relaie.
#[tokio::test(flavor = "multi_thread")]
async fn rate_limit_counts_the_visitor_not_the_relay() {
    let pki = Pki::new();
    let (_lien, a, b) = duo(&pki, backend("ok", Duration::ZERO).await, HttpMode::Refuse).await;
    let limite = |m: &Machine| {
        m._tenus.0.send_modify(|t| {
            let mut n = (**t).clone();
            n.rate_limit_per_ip = 5;
            *t = Arc::new(n);
        });
    };
    limite(&a);
    limite(&b);
    // Visiteur, demandes qu'il fait, et refus.
    let essai = async |ip: &str, n: usize| {
        let mut refus = 0;
        for _ in 0..n {
            let (moi, lui) = tokio::io::duplex(1 << 16);
            let tenu = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let visite = Visite {
                visiteur: SocketAddr::new(ip.parse().unwrap(), 1),
                fd: tenu.as_raw_fd(),
                origine: Origine::Relayee { sure: true },
            };
            let porche = b.porche.clone();
            tokio::spawn(async move { porche.recevoir(443, lui, visite).await });
            let mut s = Client::new(&pki).sur(moi, HOST).await.unwrap();
            let r = request(&mut s, HOST, "/").await.unwrap();
            refus += usize::from(r.status == 429);
        }
        refus
    };
    assert!(essai("203.0.113.1", 30).await > 0);
    assert_eq!(essai("203.0.113.2", 3).await, 0);
}

/// Deux machines qui se croient chacune loin du service ne se renvoient pas la
/// connexion sans fin.
#[tokio::test(flavor = "multi_thread")]
async fn relayed_once_only() {
    let pki = Pki::new();
    let lien = Arc::new(Lien::default());
    let vers = |m| table(vec![route(HOST, HttpMode::Clear, None, &[m])]);
    let a = machine(&lien, 1, StaticCerts::default(), vers(2)).await;
    let _b = machine(&lien, 2, StaticCerts::default(), vers(1)).await;
    let debut = Instant::now();
    assert!(Client::new(&pki).get(a.https, HOST, "/").await.is_err());
    let mut s = TcpStream::connect(a.http).await.unwrap();
    assert_eq!(request(&mut s, HOST, "/").await.unwrap().status, 421);
    assert_eq!(lien.passees.lock().unwrap().len(), 2);
    assert!(debut.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn dead_machine_closes_quickly_and_spares_other_sites() {
    let pki = Pki::new();
    let lien = Arc::new(Lien::default());
    let certs = StaticCerts::default();
    certs.insert("ici.test", pki.leaf("ici.test"));
    let ici = backend("ici", Duration::ZERO).await;
    let t = table(vec![
        route(HOST, HttpMode::Clear, None, &[9]),
        route("ici.test", HttpMode::Refuse, Some(ici), &[]),
    ]);
    let a = machine(&lien, 1, certs, t).await;
    let c = Client::new(&pki);
    let debut = Instant::now();
    assert!(c.get(a.https, HOST, "/").await.is_err());
    let mut s = TcpStream::connect(a.http).await.unwrap();
    assert_eq!(request(&mut s, HOST, "/").await.unwrap().status, 502);
    assert!(debut.elapsed() < Duration::from_secs(2));
    assert_eq!(c.get(a.https, "ici.test", "/").await.unwrap().body, "ici");
}

/// Un site copié sur deux machines répond tant qu'il en reste une.
#[tokio::test(flavor = "multi_thread")]
async fn another_copy_answers_for_a_dead_machine() {
    let pki = Pki::new();
    let service = backend("ok", Duration::ZERO).await;
    let (_lien, a, _b) = duo(&pki, service, HttpMode::Refuse).await;
    let deux = table(vec![route(HOST, HttpMode::Refuse, None, &[9, 2])]);
    a._tenus.0.send_replace(Arc::new(deux));
    for _ in 0..4 {
        let r = Client::new(&pki).get(a.https, HOST, "/").await.unwrap();
        assert_eq!(r.body, "ok");
    }
}

/// La redirection est répondue à l'entrée ; un site en clair est relayé.
#[tokio::test(flavor = "multi_thread")]
async fn redirect_is_answered_at_the_entrance() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Redirect).await;
    let mut s = TcpStream::connect(a.http).await.unwrap();
    let r = request(&mut s, HOST, "/x").await.unwrap();
    assert_eq!(
        (r.status, r.header("location")),
        (301, Some("https://site.test/x"))
    );
    assert!(lien.passees.lock().unwrap().is_empty());

    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Clear).await;
    for _ in 0..2 {
        let mut s = TcpStream::connect(a.http).await.unwrap();
        let r = request(&mut s, HOST, "/").await.unwrap();
        assert_eq!(r.body, "x-forwarded-for: 127.0.0.1");
    }
    let ports: Vec<u16> = lien
        .passees
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.1.port)
        .collect();
    assert_eq!(ports, [80, 80], "une connexion par visiteur");
}

/// Un nom à la poignée de main, un autre dans la demande : pas de détour.
#[tokio::test(flavor = "multi_thread")]
async fn another_name_inside_an_open_connection_is_refused() {
    let pki = Pki::new();
    let lien = Arc::new(Lien::default());
    let certs = StaticCerts::default();
    certs.insert("ici.test", pki.leaf("ici.test"));
    let ici = backend("ici", Duration::ZERO).await;
    let t = table(vec![
        route(HOST, HttpMode::Clear, None, &[2]),
        route("ici.test", HttpMode::Refuse, Some(ici), &[]),
    ]);
    let a = machine(&lien, 1, certs, t).await;
    let mut s = Client::new(&pki)
        .connect(a.https, "ici.test")
        .await
        .unwrap();
    assert_eq!(request(&mut s, HOST, "/").await.unwrap().status, 421);
    assert!(lien.passees.lock().unwrap().is_empty());
}

/// Porte `tls` : le même port partout. L'adresse que donne un témoin n'ouvre
/// rien.
#[tokio::test(flavor = "multi_thread")]
async fn restricted_sources_refused_through_witness() {
    let pki = Pki::new();
    for (temoin, source, passe) in [
        (false, "127.0.0.0/8", true),
        (false, "10.0.0.0/8", false),
        (true, "127.0.0.0/8", false),
        (true, "0.0.0.0/0", true),
    ] {
        let lien = Arc::new(Lien {
            temoin,
            ..Lien::default()
        });
        let port = free_port().await;
        let porte = |ici: Option<SocketAddr>, machines: Vec<u64>| RouteTable {
            tls: vec![TlsRoute {
                namespace: "a/b".into(),
                port,
                host: HOST.into(),
                sources: vec![source.parse().unwrap()],
                client_cert: false,
                upstreams: ici.into_iter().collect(),
                machines,
            }],
            ..RouteTable::default()
        };
        let certs = StaticCerts::default();
        certs.insert(HOST, pki.leaf(HOST));
        let _b = machine(&lien, 2, certs, porte(Some(echo().await), vec![])).await;
        let _a = machine(&lien, 1, StaticCerts::default(), porte(None, vec![2])).await;
        let entree = SocketAddr::from(([127, 0, 0, 2], port));
        let vu = async {
            let mut s = Client::new(&pki).connect(entree, HOST).await?;
            s.write_all(b"bonjour").await?;
            let mut b = [0; 7];
            s.read_exact(&mut b).await?;
            Result::Ok(b)
        };
        assert_eq!(vu.await.is_ok(), passe, "témoin {temoin}, {source}");
    }
}

/// Un conteneur qui a le droit de sortir vers un site du cluster y va tout
/// droit, où qu'il soit ; sans `envol`, il n'y va pas.
#[tokio::test(flavor = "multi_thread")]
async fn container_reaches_a_site_of_another_machine() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Refuse).await;
    let sortie = Egress::par(a.porche.clone());
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mandataire = l.local_addr().unwrap();
    tokio::spawn(sortie.clone().serve(l));
    let connecter = async || {
        let mut s = TcpStream::connect(mandataire).await.unwrap();
        s.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut h = Vec::new();
        while !h.ends_with(b"\r\n\r\n") {
            h.push(s.read_u8().await.unwrap());
        }
        (String::from_utf8(h).unwrap(), s)
    };
    assert!(connecter().await.0.contains("403"));
    assert!(lien.passees.lock().unwrap().is_empty());
    a._tenus.0.send_modify(|t| {
        let mut n = (**t).clone();
        n.egress = vec![EgressNamespace {
            namespace: "a/b".into(),
            subnet: "127.0.0.0/8".parse().unwrap(),
            rules: vec![EgressRule {
                domains: vec![HOST.into()],
                ports: vec![443],
            }],
        }];
        *t = Arc::new(n);
    });
    let (h, s) = connecter().await;
    assert!(h.contains("200"), "{h}");
    let mut s = Client::new(&pki).sur(s, HOST).await.unwrap();
    assert_eq!(request(&mut s, HOST, "/").await.unwrap().status, 200);
    assert_eq!(sortie.counters().values().sum::<u64>(), 1);
}

/// Se présente à `vers` comme un répartiteur qui amène `visiteur`.
async fn annonce(vers: SocketAddr, visiteur: &str) -> TcpStream {
    let v: SocketAddrV4 = format!("{visiteur}:40000").parse().unwrap();
    let mut s = TcpStream::connect(vers).await.unwrap();
    let mut e = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c".to_vec();
    e.extend(v.ip().octets());
    e.extend([127, 0, 0, 1]);
    e.extend(v.port().to_be_bytes());
    e.extend(vers.port().to_be_bytes());
    s.write_all(&e).await.unwrap();
    s
}

fn repartiteurs(exposee: bool) -> Entree {
    Entree {
        exposee,
        repartiteurs: vec!["127.0.0.1".parse().unwrap()],
    }
}

/// Cachée, une machine sert le réseau privé et ce que les entrées lui passent,
/// pas un visiteur venu droit d'Internet.
#[tokio::test(flavor = "multi_thread")]
async fn hidden_machine_ignores_internet_visitors() {
    let pki = Pki::new();
    let (lien, _a, b) = duo(&pki, service().await, HttpMode::Clear).await;
    *lien.entree.lock().unwrap() = repartiteurs(false);
    let c = Client::new(&pki);
    for (ip, servi) in [("192.168.1.7", true), ("203.0.113.9", false)] {
        let https = async {
            let mut s = c.sur(annonce(b.https, ip).await, HOST).await?;
            request(&mut s, HOST, "/").await
        };
        assert_eq!(https.await.is_ok(), servi, "443 depuis {ip}");
        let mut s = annonce(b.http, ip).await;
        let r = request(&mut s, HOST, "/").await;
        assert_eq!(r.is_ok_and(|r| r.status == 200), servi, "80 depuis {ip}");
    }
    let tete = Tete {
        visiteur: "203.0.113.9:4000".parse().unwrap(),
        port: 443,
    };
    let mut s = c.sur(lien.ouvrir(2, tete).await.unwrap(), HOST).await;
    let r = request(s.as_mut().unwrap(), HOST, "/").await.unwrap();
    assert_eq!(r.body, "x-forwarded-for: 203.0.113.9");
}

/// Deux entrées derrière un répartiteur mènent au même service, qui voit le
/// vrai visiteur.
#[tokio::test(flavor = "multi_thread")]
async fn two_entrances_reach_the_same_hidden_service() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Refuse).await;
    let la = table(vec![route(HOST, HttpMode::Refuse, None, &[2])]);
    let c = machine(&lien, 3, StaticCerts::default(), la).await;
    *lien.entree.lock().unwrap() = repartiteurs(true);
    for entree in [a.https, c.https] {
        let s = annonce(entree, "203.0.113.9").await;
        let mut s = Client::new(&pki).sur(s, HOST).await.unwrap();
        let r = request(&mut s, HOST, "/").await.unwrap();
        assert_eq!(r.body, "x-forwarded-for: 203.0.113.9");
    }
}

/// Un en-tête ne vaut que du répartiteur déclaré, et lui doit en donner un.
#[tokio::test(flavor = "multi_thread")]
async fn proxy_header_read_from_declared_balancer_only() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Clear).await;
    let c = Client::new(&pki);
    let forge = annonce(a.https, "203.0.113.9").await;
    assert!(c.sur(forge, HOST).await.is_err(), "répartiteur non déclaré");
    assert_eq!(c.get(a.https, HOST, "/").await.unwrap().status, 200);
    *lien.entree.lock().unwrap() = repartiteurs(true);
    assert!(c.get(a.https, HOST, "/").await.is_err(), "en-tête absent");
}

/// Un en-tête coupé, ou jamais envoyé, ne tient pas la connexion ouverte.
#[tokio::test(flavor = "multi_thread")]
async fn truncated_proxy_header_does_not_block() {
    let pki = Pki::new();
    let (lien, a, _b) = duo(&pki, service().await, HttpMode::Clear).await;
    *lien.entree.lock().unwrap() = repartiteurs(true);
    let debut = Instant::now();
    let mut s = TcpStream::connect(a.https).await.unwrap();
    s.write_all(b"\r\n\r\n\0\r\nQUIT\n\x21").await.unwrap();
    // Les autres visiteurs n'attendent pas.
    let autre = annonce(a.https, "203.0.113.9").await;
    Client::new(&pki).sur(autre, HOST).await.unwrap();
    assert!(debut.elapsed() < Duration::from_millis(900));
    assert_eq!(s.read(&mut [0; 8]).await.unwrap_or(0), 0);
    assert!(debut.elapsed() < Duration::from_secs(3));
}
