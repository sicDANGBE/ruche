//! Portes TLS sur port dédié : TLS terminé par le proxy (mTLS en option),
//! sources filtrées, puis relais TCP vers le service.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ruche_reprise::Reserve;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::accueil::accepter;
use crate::certs::{CertSource, tls_port_config};
use crate::instances::{Instances, delai};
use crate::table::RouteTable;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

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
    let instances = Arc::new(Instances::default());
    loop {
        let (tcp, peer) = accepter(&l).await;
        let (table, certs, instances) = (table.borrow().clone(), certs.clone(), instances.clone());
        tokio::spawn(async move {
            let _ = relay(tcp, peer, port, &table, certs, &instances).await;
        });
    }
}

async fn relay(
    tcp: TcpStream,
    peer: SocketAddr,
    port: u16,
    table: &RouteTable,
    certs: Arc<dyn CertSource>,
    instances: &Instances,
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
    let essais = instances.ordre(&route.upstreams);
    for (i, &addr) in essais.iter().enumerate() {
        let attente = delai(essais.len() - i);
        if let Ok(Ok(mut up)) = tokio::time::timeout(attente, TcpStream::connect(addr)).await {
            let _ = tokio::io::copy_bidirectional(&mut tls, &mut up).await;
            return Ok(());
        }
        instances.muette(addr);
    }
    Err("aucune instance joignable".into())
}
