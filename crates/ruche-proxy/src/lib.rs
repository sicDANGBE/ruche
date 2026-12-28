//! ruche-proxy : entrée (portes HTTPS et TLS dédiées), sortie (envols) et socle.
//!
//! TLS est terminé par Ruche (tokio-rustls, fournisseur `ring`) ; le flux HTTP
//! déchiffré est confié à Pingora via sa boucle d'acceptation personnalisée.
#![forbid(unsafe_code)]

pub mod accueil;
pub mod acme;
pub mod certs;
pub mod cidr;
pub mod egress;
pub mod error;
pub mod https;
mod io;
mod patience;
mod porche;
mod ratelimit;
pub mod table;
pub mod tcp;
pub mod validate;
mod visiteur;

pub use error::ProxyError;
pub use porche::{Octets, Origine, Ouverture, Porche, Relais, Tete, Visite};
pub use table::RouteTable;
pub use visiteur::Entree;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use pingora_core::server::ShutdownWatch;
use ruche_reprise::Reserve;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_rustls::server::TlsStream;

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

/// Où vont les connexions des autres machines du cluster arrivées sur le 443.
#[derive(Debug, Clone)]
pub struct EntreeNoeuds {
    /// Configuration TLS des machines ; son ALPN les distingue des visiteurs.
    pub tls: Arc<rustls::ServerConfig>,
    /// Connexions admises, avec leur adresse. File pleine : refusées.
    pub tx: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>,
}

/// Protocoles de Ruche admis sur le 443, à côté des sites. Une entrée absente
/// est refusée comme n'importe quel protocole inconnu.
#[derive(Debug, Clone)]
pub struct Entrees {
    /// Machines du cluster.
    pub noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    /// Personnes qui administrent de l'extérieur.
    pub admin: watch::Receiver<Option<EntreeNoeuds>>,
}

impl From<watch::Receiver<Option<EntreeNoeuds>>> for Entrees {
    fn from(noeuds: watch::Receiver<Option<EntreeNoeuds>>) -> Self {
        let admin = aucune_machine();
        Entrees { noeuds, admin }
    }
}

impl Entrees {
    /// Entrées ouvertes ; vrai pour celle des personnes.
    fn ouvertes(&self) -> Vec<(EntreeNoeuds, bool)> {
        let (n, a) = (self.noeuds.borrow().clone(), self.admin.borrow().clone());
        let n = n.into_iter().map(|n| (n, false));
        n.chain(a.map(|a| (a, true))).collect()
    }
}

/// Pour une machine seule : aucune autre n'est attendue.
pub fn aucune_machine() -> watch::Receiver<Option<EntreeNoeuds>> {
    watch::channel(None).1
}

/// Lance l'entrée d'une machine seule. Rend la main quand `shutdown` est passé
/// à vrai et que les réponses en cours sont finies, ou trop longues.
pub async fn run_ingress(
    cfg: IngressConfig,
    table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    entrees: impl Into<Entrees>,
    shutdown: ShutdownWatch,
    reserve: Arc<Reserve>,
) -> std::io::Result<()> {
    let porche = Porche::new(table, certs, None, shutdown.clone())?;
    ouvrir(cfg, porche, entrees, shutdown, reserve).await
}

/// Ouvre les ports d'un porche : 443 en permanence ; 80 et les ports dédiés
/// suivent la table. Les ports viennent de `reserve`. Rend la main quand
/// `shutdown` est passé à vrai et que les réponses en cours sont finies, ou
/// trop longues.
pub async fn ouvrir(
    cfg: IngressConfig,
    porche: Arc<Porche>,
    entrees: impl Into<Entrees>,
    mut shutdown: ShutdownWatch,
    reserve: Arc<Reserve>,
) -> std::io::Result<()> {
    let listener = TcpListener::from_std(reserve.tcp(cfg.https)?)?;
    let mut table = porche.table.clone();
    let mut https = tokio::spawn(https::ecouter_https(
        listener,
        porche.clone(),
        entrees.into(),
    ));
    let mut port80: Option<tokio::task::JoinHandle<()>> = None;
    let mut ports = tcp::TlsPorts::new(cfg.tls_bind, porche.clone(), reserve.clone());
    loop {
        let want80 = table.borrow().needs_port_80();
        match (want80, port80.as_ref()) {
            (true, None) => match reserve.tcp(cfg.http).and_then(TcpListener::from_std) {
                Ok(l) => port80 = Some(tokio::spawn(https::ecouter_http(l, porche.clone()))),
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
            r = &mut https => return r.map_err(std::io::Error::other),
        }
    }
    https.abort();
    if let Some(t) = port80 {
        t.abort();
    }
    Ok(())
}
