//! ruche-proxy : entrée (portes HTTPS et TLS dédiées), sortie (envols) et socle.
//!
//! TLS est terminé par Ruche (tokio-rustls, fournisseur `ring`) ; le flux HTTP
//! déchiffré est confié à Pingora via sa boucle d'acceptation personnalisée.
#![forbid(unsafe_code)]

mod accueil;
pub mod acme;
pub mod certs;
pub mod cidr;
pub mod egress;
pub mod error;
pub mod https;
mod instances;
mod io;
mod patience;
mod ratelimit;
pub mod table;
pub mod tcp;
pub mod validate;

pub use error::ProxyError;
pub use table::RouteTable;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use pingora_core::server::ShutdownWatch;
use ruche_reprise::Reserve;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::certs::CertSource;

/// Adresses d'écoute de l'entrée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngressConfig {
    /// HTTPS (443).
    pub https: SocketAddr,
    /// HTTP (80), ouvert seulement si une porte le demande.
    pub http: SocketAddr,
    /// Adresse des ports dédiés.
    pub tls_bind: IpAddr,
}

/// Connexion d'une autre machine, non déchiffrée : la socket, ce qui en a déjà été
/// lu, et d'où elle vient.
pub type Arrivee = (std::net::TcpStream, Vec<u8>, SocketAddr);

/// Où vont les connexions des autres machines du cluster arrivées sur le 443.
#[derive(Debug, Clone)]
pub struct EntreeNoeuds {
    /// Protocoles (ALPN) qui les distinguent des visiteurs.
    pub alpn: Vec<Vec<u8>>,
    /// File pleine : refusées.
    pub tx: mpsc::Sender<Arrivee>,
}

/// Pour une machine seule : aucune autre n'est attendue.
pub fn aucune_machine() -> watch::Receiver<Option<EntreeNoeuds>> {
    watch::channel(None).1
}

/// Rythme des nouveaux essais d'un port occupé.
const ESSAI: Duration = Duration::from_millis(500);

/// Lance l'entrée : 443 en permanence ; 80 et les ports dédiés suivent la
/// table. Les ports viennent de `reserve` ; un port occupé est réessayé. Rend la
/// main quand `shutdown` est passé à vrai et que les réponses en cours sont
/// finies, ou trop longues.
pub async fn run_ingress(
    cfg: IngressConfig,
    mut table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    mut shutdown: ShutdownWatch,
    reserve: Arc<Reserve>,
) {
    let mut port443: Option<JoinHandle<std::io::Result<()>>> = None;
    let mut port80: Option<JoinHandle<std::io::Result<()>>> = None;
    let mut ports = tcp::TlsPorts::new(cfg.tls_bind, table.clone(), certs.clone(), reserve.clone());
    let mut occupes: BTreeMap<u16, String> = BTreeMap::new();
    let ouvrir = |a| reserve.tcp(a).and_then(TcpListener::from_std);
    loop {
        let mut manquent = BTreeMap::new();
        port443 = port443.filter(|t| !t.is_finished());
        if port443.is_none() {
            match ouvrir(cfg.https) {
                Ok(l) => {
                    port443 = Some(tokio::spawn(https::serve_https(
                        l,
                        table.clone(),
                        certs.clone(),
                        noeuds.clone(),
                        shutdown.clone(),
                    )))
                }
                Err(e) => drop(manquent.insert(cfg.https.port(), e.to_string())),
            }
        }
        let want80 = table.borrow().needs_port_80();
        match (want80, port80.as_ref()) {
            (true, None) => match ouvrir(cfg.http) {
                Ok(l) => {
                    port80 = Some(tokio::spawn(https::serve_http(
                        l,
                        table.clone(),
                        shutdown.clone(),
                    )))
                }
                Err(e) => drop(manquent.insert(cfg.http.port(), e.to_string())),
            },
            (false, Some(t)) => {
                t.abort();
                reserve.fermer_tcp(cfg.http);
                port80 = None;
            }
            _ => {}
        }
        let dedies = ports.sync().await;
        manquent.extend(dedies.into_iter().map(|(p, e)| (p, e.to_string())));
        for (port, e) in &manquent {
            if occupes.get(port) != Some(e) {
                ruche_journal::error!("error[R0706]: port {port} indisponible : {e}");
            }
        }
        for port in occupes.keys().filter(|p| !manquent.contains_key(p)) {
            ruche_journal::info!("port {port} ouvert");
        }
        occupes = manquent;
        tokio::select! {
            r = table.changed() => if r.is_err() { break },
            () = accueil::arret(&mut shutdown) => {
                let finir = |t: Option<JoinHandle<_>>| async { if let Some(t) = t { let _ = t.await; } };
                tokio::join!(finir(port443), finir(port80));
                return;
            },
            () = tokio::time::sleep(ESSAI), if !occupes.is_empty() => {},
        }
    }
    for t in [port443, port80].into_iter().flatten() {
        t.abort();
    }
}
