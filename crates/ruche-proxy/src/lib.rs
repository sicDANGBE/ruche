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
mod io;
mod patience;
mod ratelimit;
pub mod table;
pub mod tcp;
pub mod validate;

pub use error::ProxyError;
pub use table::RouteTable;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use pingora_core::server::ShutdownWatch;
use ruche_reprise::Reserve;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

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

/// Lance l'entrée : 443 en permanence ; 80 et les ports dédiés suivent la
/// table. Les ports viennent de `reserve`. Rend la main quand `shutdown` est
/// passé à vrai et que les réponses en cours sont finies, ou trop longues.
pub async fn run_ingress(
    cfg: IngressConfig,
    mut table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    mut shutdown: ShutdownWatch,
    reserve: Arc<Reserve>,
) -> std::io::Result<()> {
    let listener = TcpListener::from_std(reserve.tcp(cfg.https)?)?;
    let mut https = tokio::spawn(https::serve_https(
        listener,
        table.clone(),
        certs.clone(),
        noeuds,
        shutdown.clone(),
    ));
    let mut port80: Option<tokio::task::JoinHandle<std::io::Result<()>>> = None;
    let mut ports = tcp::TlsPorts::new(cfg.tls_bind, table.clone(), certs, reserve.clone());
    loop {
        let want80 = table.borrow().needs_port_80();
        match (want80, port80.as_ref()) {
            (true, None) => match reserve.tcp(cfg.http).and_then(TcpListener::from_std) {
                Ok(l) => {
                    port80 = Some(tokio::spawn(https::serve_http(
                        l,
                        table.clone(),
                        shutdown.clone(),
                    )))
                }
                Err(e) => {
                    ruche_journal::error!("error[R0706]: port {} indisponible : {e}", cfg.http)
                }
            },
            (false, Some(t)) => {
                t.abort();
                reserve.fermer_tcp(cfg.http);
                port80 = None;
            }
            _ => {}
        }
        for (port, e) in ports.sync().await {
            ruche_journal::error!("error[R0706]: port {port} indisponible : {e}");
        }
        tokio::select! {
            r = table.changed() => if r.is_err() { break },
            () = accueil::arret(&mut shutdown) => {
                let clair = async { if let Some(t) = &mut port80 { let _ = t.await; } };
                let _ = tokio::join!(&mut https, clair);
                return Ok(());
            },
            r = &mut https => return r.unwrap_or_else(|e| Err(std::io::Error::other(e))),
        }
    }
    https.abort();
    if let Some(t) = port80 {
        t.abort();
    }
    Ok(())
}
