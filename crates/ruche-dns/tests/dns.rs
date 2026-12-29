use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hickory_proto::op::Query;
use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};
use ruche_config::{Object, ServiceSpec, load};
use ruche_core::NamespacePath;
use ruche_dns::{DnsServer, Zone, zone_for};
use ruche_reprise::Reserve;
use ruche_state::{Bus, Command, Store};
use tokio::net::UdpSocket;

const PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn service(ns: &str, name: &str, export: bool) -> Object {
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"service\"\nname = \"{name}\"\nnamespace = \"{ns}\"\nexport = {export}\n[image]\nref = \"docker.io/x/y@sha256:{PIN}\"\n[resources]\ncpu = \"1\"\nmemory = \"64Mi\"\n[probe]\ntcp = true\nport = 80\n"
    );
    load(Path::new("s.toml"), &src).unwrap().object
}

fn envol(ns: &str, domains: &[&str]) -> Object {
    let list: Vec<String> = domains.iter().map(|d| format!("\"{d}\"")).collect();
    let src = format!(
        "api = \"ruche/v1\"\nkind = \"envol\"\nname = \"sortie\"\nnamespace = \"{ns}\"\n[vers]\ndomaines = [{}]\n",
        list.join(", ")
    );
    load(Path::new("e.toml"), &src).unwrap().object
}

fn store() -> Store {
    let mut s = Store::new(Bus::new(64));
    for o in [
        service("equipe/web", "app", false),
        service("equipe/data", "pg", false),
        service("equipe", "broker", true),
        service("equipe", "interne", false),
        envol("equipe/web", &["api.example.com", "*.cdn.example.net"]),
    ] {
        s.apply(Command::Put(Box::new(o)));
    }
    s
}

/// Adresse factice dérivée du nom du service.
fn addr(svc: &ServiceSpec) -> Vec<Ipv4Addr> {
    vec![Ipv4Addr::new(
        10,
        88,
        1,
        (svc.name.as_str().len() as u8) + 1,
    )]
}

fn ns(s: &str) -> NamespacePath {
    s.parse().unwrap()
}

#[test]
fn zone_contains_own_services() {
    let z = zone_for(&ns("equipe/web"), &store(), &addr);
    assert_eq!(
        z.lookup("app.web.equipe.ruche.internal."),
        Some(&vec![Ipv4Addr::new(10, 88, 1, 4)])
    );
    assert_eq!(z.search_domain(), "web.equipe.ruche.internal");
}

#[test]
fn zone_contains_exported_parent_service() {
    let z = zone_for(&ns("equipe/web"), &store(), &addr);
    assert!(z.lookup("broker.equipe.ruche.internal.").is_some());
    assert!(
        z.lookup("interne.equipe.ruche.internal.").is_none(),
        "non exporté"
    );
}

#[test]
fn zone_excludes_sibling_project() {
    let z = zone_for(&ns("equipe/web"), &store(), &addr);
    assert!(z.lookup("pg.data.equipe.ruche.internal.").is_none());
}

struct Upstream {
    addr: SocketAddr,
}

/// Résolveur amont factice : répond 203.0.113.7 à toute question A.
async fn upstream() -> Upstream {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                return;
            };
            let q = Message::from_vec(&buf[..n]).unwrap();
            let mut r = Message::response(q.metadata.id, q.metadata.op_code);
            r.add_query(q.queries[0].clone());
            r.add_answer(hickory_proto::rr::Record::from_rdata(
                q.queries[0].name().clone(),
                60,
                RData::A(Ipv4Addr::new(203, 0, 113, 7).into()),
            ));
            let _ = sock.send_to(&r.to_vec().unwrap(), from).await;
        }
    });
    Upstream { addr }
}

async fn ask(server: SocketAddr, name: &str) -> Message {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut q = Message::query();
    q.metadata.recursion_desired = true;
    q.add_query(Query::query(Name::from_ascii(name).unwrap(), RecordType::A));
    sock.send_to(&q.to_vec().unwrap(), server).await.unwrap();
    let mut buf = [0u8; 1500];
    let n = tokio::time::timeout(Duration::from_secs(3), sock.recv(&mut buf))
        .await
        .expect("réponse")
        .unwrap();
    let r = Message::from_vec(&buf[..n]).unwrap();
    assert_eq!(r.metadata.id, q.metadata.id);
    r
}

fn a_records(m: &Message) -> Vec<Ipv4Addr> {
    m.answers
        .iter()
        .filter_map(|r| match &r.data {
            RData::A(a) => Some(a.0),
            _ => None,
        })
        .collect()
}

async fn serve(zone: Zone, up: &Upstream) -> (SocketAddr, tokio::sync::watch::Sender<Arc<Zone>>) {
    let (tx, rx) = tokio::sync::watch::channel(Arc::new(zone));
    // Le système choisit un port libre en UDP, parfois déjà pris en TCP.
    let mut essais = 0;
    let server = loop {
        let addr = "127.0.0.1:0".parse().unwrap();
        match DnsServer::bind(addr, rx.clone(), up.addr, &Reserve::aucune()).await {
            Ok(s) => break s,
            Err(e) if e.source.kind() == std::io::ErrorKind::AddrInUse && essais < 20 => {
                essais += 1;
            }
            Err(e) => panic!("{e}"),
        }
    };
    let addr = server.local_addr();
    tokio::spawn(server.run());
    (addr, tx)
}

#[tokio::test]
async fn internal_names_answered() {
    let up = upstream().await;
    let (srv, _tx) = serve(zone_for(&ns("equipe/web"), &store(), &addr), &up).await;
    let r = ask(srv, "app.web.equipe.ruche.internal.").await;
    assert_eq!(a_records(&r), vec![Ipv4Addr::new(10, 88, 1, 4)]);
    assert!(r.metadata.authoritative);
    let r = ask(srv, "pg.data.equipe.ruche.internal.").await;
    assert_eq!(
        r.metadata.response_code,
        ResponseCode::NXDomain,
        "projet voisin invisible"
    );
}

#[tokio::test]
async fn nxdomain_for_external_without_envol() {
    let up = upstream().await;
    let (srv, _tx) = serve(zone_for(&ns("equipe/web"), &store(), &addr), &up).await;
    let r = ask(srv, "evil.example.org.").await;
    assert_eq!(r.metadata.response_code, ResponseCode::NXDomain);
    assert!(a_records(&r).is_empty());
    let r = ask(srv, "x.api.example.com.").await;
    assert_eq!(
        r.metadata.response_code,
        ResponseCode::NXDomain,
        "domaine exact : pas les sous-domaines"
    );
}

/// Un projet à l'essai ne pose aucune question dehors, même pour un domaine de son `envol`.
#[tokio::test]
async fn closed_zone_forwards_nothing() {
    let up = upstream().await;
    let ici = Ipv4Addr::new(10, 88, 1, 9);
    let services = [
        ("app".parse().unwrap(), vec![ici]),
        ("pg".parse().unwrap(), vec![]),
    ];
    let zone = Zone::fermee(&ns("equipe/web"), &services.into_iter().collect());
    assert_eq!(zone.search_domain(), "web.equipe.ruche.internal");
    let (srv, _tx) = serve(zone, &up).await;
    let r = ask(srv, "app.web.equipe.ruche.internal.").await;
    assert_eq!(a_records(&r), vec![ici]);
    let r = ask(srv, "pg.web.equipe.ruche.internal.").await;
    assert_eq!(
        (r.metadata.response_code, a_records(&r).len()),
        (ResponseCode::NoError, 0),
        "connu, pas encore prêt"
    );
    for dehors in ["api.example.com.", "x.cdn.example.net."] {
        let r = ask(srv, dehors).await;
        assert_eq!(r.metadata.response_code, ResponseCode::NXDomain, "{dehors}");
    }
}

#[tokio::test]
async fn external_resolved_when_listed_in_envol() {
    let up = upstream().await;
    let (srv, _tx) = serve(zone_for(&ns("equipe/web"), &store(), &addr), &up).await;
    assert_eq!(
        a_records(&ask(srv, "api.example.com.").await),
        vec![Ipv4Addr::new(203, 0, 113, 7)]
    );
    assert_eq!(
        a_records(&ask(srv, "img.cdn.example.net.").await),
        vec![Ipv4Addr::new(203, 0, 113, 7)],
        "joker *."
    );
    // Un autre projet sans envol : refusé.
    let (srv2, _tx2) = serve(zone_for(&ns("equipe/data"), &store(), &addr), &up).await;
    assert_eq!(
        ask(srv2, "api.example.com.").await.metadata.response_code,
        ResponseCode::NXDomain
    );
}

#[tokio::test]
async fn zone_updates_on_event() {
    let up = upstream().await;
    let mut st = store();
    let (srv, tx) = serve(zone_for(&ns("equipe/web"), &st, &addr), &up).await;
    assert_eq!(
        ask(srv, "worker.web.equipe.ruche.internal.")
            .await
            .metadata
            .response_code,
        ResponseCode::NXDomain
    );
    st.apply(Command::Put(Box::new(service(
        "equipe/web",
        "worker",
        false,
    ))));
    tx.send(Arc::new(zone_for(&ns("equipe/web"), &st, &addr)))
        .unwrap();
    assert_eq!(
        a_records(&ask(srv, "worker.web.equipe.ruche.internal.").await),
        vec![Ipv4Addr::new(10, 88, 1, 7)]
    );
}

/// Sur une adresse à part : aucun autre essai n'y prend un port.
fn sonde() -> std::net::UdpSocket {
    std::net::UdpSocket::bind("127.0.0.77:0").unwrap()
}

#[tokio::test]
async fn waiting_ends_when_the_server_opens() {
    // Un port libre, où personne n'écoute encore.
    let addr = sonde().local_addr().unwrap();
    let attente = tokio::spawn(ruche_dns::attendre(sonde(), addr, Duration::from_secs(20)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!attente.is_finished(), "personne ne répond encore");
    let (_tx, rx) = tokio::sync::watch::channel(Arc::new(Zone::default()));
    let s = DnsServer::bind(addr, rx, addr, &Reserve::aucune())
        .await
        .unwrap();
    tokio::spawn(s.run());
    assert!(attente.await.unwrap());
}

#[tokio::test]
async fn waiting_for_a_silent_server_gives_up() {
    let muet = sonde();
    let addr = muet.local_addr().unwrap();
    let delai = Duration::from_millis(600);
    assert!(!ruche_dns::attendre(sonde(), addr, delai).await);
}
