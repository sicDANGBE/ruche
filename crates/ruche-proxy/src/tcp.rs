//! Portes TLS sur port dédié : TLS terminé par le proxy (mTLS en option),
//! sources filtrées, puis relais TCP vers le service.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ruche_reprise::Reserve;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::accueil::accepter;
use crate::certs::{CertSource, tls_port_config};
use crate::table::RouteTable;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Écoutes des portes TLS dédiées, alignées sur la table.
#[derive(Debug)]
pub struct TlsPorts {
    bind: IpAddr,
    table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    tasks: BTreeMap<u16, JoinHandle<()>>,
    reserve: Arc<Reserve>,
}

impl TlsPorts {
    /// Gestionnaire vide ; `bind` : adresse d'écoute (celle de la VM).
    pub fn new(
        bind: IpAddr,
        table: watch::Receiver<Arc<RouteTable>>,
        certs: Arc<dyn CertSource>,
        reserve: Arc<Reserve>,
    ) -> Self {
        TlsPorts {
            bind,
            table,
            certs,
            tasks: BTreeMap::new(),
            reserve,
        }
    }

    /// Ouvre les ports nouveaux et ferme les ports retirés. Les connexions
    /// déjà relayées continuent. Renvoie les ports qui n'ont pas pu s'ouvrir.
    pub async fn sync(&mut self) -> Vec<(u16, std::io::Error)> {
        let wanted: Vec<u16> = self.table.borrow().tls.iter().map(|r| r.port).collect();
        self.tasks.retain(|port, task| {
            let keep = wanted.contains(port) && !task.is_finished();
            if !keep {
                task.abort();
                self.reserve.fermer_tcp((self.bind, *port).into());
            }
            keep
        });
        let mut errors = Vec::new();
        for port in wanted {
            if self.tasks.contains_key(&port) {
                continue;
            }
            let l = self.reserve.tcp((self.bind, port).into());
            match l.and_then(TcpListener::from_std) {
                Ok(l) => {
                    let task =
                        tokio::spawn(serve_port(l, port, self.table.clone(), self.certs.clone()));
                    self.tasks.insert(port, task);
                }
                Err(e) => errors.push((port, e)),
            }
        }
        errors
    }

    /// Ports ouverts.
    pub fn open_ports(&self) -> Vec<u16> {
        self.tasks.keys().copied().collect()
    }
}

impl Drop for TlsPorts {
    fn drop(&mut self) {
        for t in self.tasks.values() {
            t.abort();
        }
    }
}

async fn serve_port(
    l: TcpListener,
    port: u16,
    table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
) {
    let next = Arc::new(AtomicUsize::new(0));
    loop {
        let (tcp, peer) = accepter(&l).await;
        let (table, certs, next) = (table.borrow().clone(), certs.clone(), next.clone());
        tokio::spawn(async move {
            let _ = relay(tcp, peer, port, &table, certs, &next).await;
        });
    }
}

async fn relay(
    tcp: TcpStream,
    peer: SocketAddr,
    port: u16,
    table: &RouteTable,
    certs: Arc<dyn CertSource>,
    next: &AtomicUsize,
) -> Result<(), String> {
    let route = table.tls_route(port).ok_or("porte retirée")?;
    if !route.sources.iter().any(|c| c.contains(peer.ip())) {
        return Err(format!("source {} refusée", peer.ip()));
    }
    let roots = match route.client_cert {
        // Sans autorité cliente connue, on refuse plutôt que d'ouvrir.
        true => Some(
            certs
                .client_roots(&route.namespace)
                .ok_or("aucune autorité cliente pour ce namespace")?,
        ),
        false => None,
    };
    let cfg =
        tls_port_config(certs, table.tls_min, &route.host, roots).map_err(|e| e.to_string())?;
    let mut tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, TlsAcceptor::from(cfg).accept(tcp))
        .await
        .map_err(|_| "poignée de main trop longue")?
        .map_err(|e| e.to_string())?;
    let n = route.upstreams.len();
    let start = next.fetch_add(1, Ordering::Relaxed);
    for i in 0..n {
        let addr = route.upstreams[(start + i) % n];
        if let Ok(Ok(mut up)) =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await
        {
            let _ = tokio::io::copy_bidirectional(&mut tls, &mut up).await;
            return Ok(());
        }
    }
    Err("aucune instance joignable".into())
}
