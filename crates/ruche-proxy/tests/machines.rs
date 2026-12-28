//! Le 443 reçoit aussi les autres machines du cluster, triées par ALPN.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ruche_config::HttpMode;
use ruche_lien::{Annuaire, ClePublique, Fil, Identite, Machine, Role, tls};
use ruche_proxy::certs::StaticCerts;
use ruche_proxy::table::HttpsRoute;
use ruche_proxy::{Arrivee, EntreeNoeuds, RouteTable, https};
use support::{Client, Pki, backend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_rustls::server::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[derive(Debug)]
struct Liste(Vec<Machine>);

impl Annuaire for Liste {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.0.iter().find(|m| m.cle == *cle).cloned()
    }
    fn toutes(&self) -> Vec<Machine> {
        self.0.clone()
    }
}

struct Banc {
    addr: SocketAddr,
    pki: Pki,
    ici: Identite,
    autre: Identite,
    noeuds: watch::Sender<Option<EntreeNoeuds>>,
    recues: mpsc::Receiver<(TlsStream<Fil>, SocketAddr)>,
    entree: EntreeNoeuds,
    _garde: (watch::Sender<Arc<RouteTable>>, watch::Sender<bool>),
}

/// 443 d'une machine en cluster, limité à une requête par seconde et par IP.
async fn banc() -> Banc {
    banc_limite(1).await
}

async fn banc_limite(rate_limit_per_ip: u32) -> Banc {
    let pki = Pki::new();
    let id = || Identite::ouvrir(tempfile::tempdir().unwrap().path()).unwrap();
    let (ici, autre) = (id(), id());
    let liste = Liste(vec![Machine {
        id: 2,
        nom: "pc".parse().unwrap(),
        cle: autre.cle(),
        role: Role::Confiance,
        adresses: vec![],
    }]);
    let (tx, mut arrivees) = mpsc::channel::<Arrivee>(32);
    let entree = EntreeNoeuds {
        alpn: vec![tls::ALPN.to_vec()],
        tx,
    };
    // Ce que fait `ruche` de ce que l'entrée lui passe.
    let acc = TlsAcceptor::from(tls::serveur(&ici, Arc::new(liste)).unwrap());
    let (tx, recues) = mpsc::channel(32);
    tokio::spawn(async move {
        while let Some((tcp, lu, a)) = arrivees.recv().await {
            let (acc, tx) = (acc.clone(), tx.clone());
            tokio::spawn(async move {
                if let Ok(s) = acc.accept(Fil::nouveau(tcp, lu).unwrap()).await {
                    let _ = tx.send((s, a)).await;
                }
            });
        }
    });
    let certs = StaticCerts::default();
    certs.insert("a.test", pki.leaf("a.test"));
    let (table, rx) = watch::channel(Arc::new(RouteTable {
        rate_limit_per_ip,
        https: vec![HttpsRoute {
            namespace: "m".into(),
            host: "a.test".into(),
            path: "/".into(),
            http: HttpMode::Refuse,
            upstreams: vec![backend("A", Duration::ZERO).await],
            machines: vec![],
        }],
        ..RouteTable::default()
    }));
    let (stop, srx) = watch::channel(false);
    let (noeuds, nrx) = watch::channel(Some(entree.clone()));
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(https::serve_https(l, rx, Arc::new(certs), nrx, srx));
    Banc {
        addr,
        pki,
        ici,
        autre,
        noeuds,
        recues,
        entree,
        _garde: (table, stop),
    }
}

impl Banc {
    async fn machine(&self) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let cfg = tls::client(&self.autre, self.ici.cle()).unwrap();
        let tcp = TcpStream::connect(self.addr).await?;
        TlsConnector::from(cfg).connect(tls::nom(), tcp).await
    }
}

#[tokio::test]
async fn node_alpn_goes_to_the_link() {
    let mut b = banc().await;
    let mut m = b.machine().await.unwrap();
    m.write_all(b"salut").await.unwrap();
    let (mut s, visiteur) = b.recues.recv().await.unwrap();
    let mut recu = [0u8; 5];
    s.read_exact(&mut recu).await.unwrap();
    assert_eq!(&recu, b"salut");
    assert_eq!(visiteur, m.get_ref().0.local_addr().unwrap());
    let cle = tls::cle_du_pair(s.get_ref().1.peer_certificates());
    assert_eq!(cle, Some(b.autre.cle()));
}

/// Le client de test n'a pas de certificat et refuserait d'en donner un.
#[tokio::test]
async fn browser_is_never_asked_for_a_certificate() {
    let b = banc().await;
    let r = Client::new(&b.pki).get(b.addr, "a.test", "/").await;
    assert_eq!(r.unwrap().body, "A");
}

#[tokio::test]
async fn node_alpn_refused_when_alone() {
    let mut b = banc().await;
    b.noeuds.send_replace(None);
    assert!(b.machine().await.is_err());
    assert!(b.recues.try_recv().is_err());
    b.noeuds.send_replace(Some(b.entree.clone()));
    assert!(b.machine().await.is_ok(), "pris en compte sans redémarrage");
}

#[tokio::test]
async fn node_stream_skips_rate_limit() {
    let mut b = banc().await;
    for _ in 0..20 {
        b.machine().await.unwrap();
        b.recues.recv().await.unwrap();
    }
    let c = Client::new(&b.pki);
    assert_eq!(c.get(b.addr, "a.test", "/").await.unwrap().status, 200);
}

/// Un visiteur muet n'empêche pas les autres d'entrer.
#[tokio::test]
async fn silent_client_blocks_nobody() {
    let b = banc().await;
    let _muet = TcpStream::connect(b.addr).await.unwrap();
    assert!(b.machine().await.is_ok());
}

/// Mesure (spec §3.2), à lancer en `--release` : temps pour rouvrir le lien
/// pendant que 800 nouveaux visiteurs par seconde ouvrent le même 443.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "mesure de 20 s"]
async fn reconnecting_under_800_visitors_per_second() {
    let mut b = banc_limite(0).await;
    let (addr, pki) = (b.addr, Arc::new(Client::new(&b.pki)));
    let servis = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let compte = servis.clone();
    let charge = tokio::spawn(async move {
        let mut tic = tokio::time::interval(Duration::from_micros(12_500));
        loop {
            tic.tick().await;
            for _ in 0..10 {
                let (c, n) = (pki.clone(), compte.clone());
                tokio::spawn(async move {
                    if c.get(addr, "a.test", "/").await.is_ok() {
                        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (debut, avant) = (
        std::time::Instant::now(),
        servis.load(std::sync::atomic::Ordering::Relaxed),
    );
    let mut temps = Vec::new();
    while debut.elapsed() < Duration::from_secs(18) {
        let t = std::time::Instant::now();
        let mut m = b.machine().await.unwrap();
        m.write_all(b"x").await.unwrap();
        let (mut s, _) = b.recues.recv().await.unwrap();
        s.read_exact(&mut [0u8; 1]).await.unwrap();
        temps.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let servis = servis.load(std::sync::atomic::Ordering::Relaxed) - avant;
    charge.abort();
    temps.sort();
    let (milieu, pire) = (temps[temps.len() / 2], temps[temps.len() - 1]);
    println!(
        "visiteurs/s : {:.0} ; rouvrir le lien : {milieu:?}, pire {pire:?} sur {}",
        servis as f64 / debut.elapsed().as_secs_f64(),
        temps.len()
    );
    assert!(
        pire < Duration::from_secs(5),
        "le 443 ne suffit plus : {pire:?}"
    );
}
