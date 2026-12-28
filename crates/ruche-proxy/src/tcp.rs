//! Portes TLS sur port dédié : TLS terminé par le proxy (mTLS en option),
//! sources filtrées, puis relais TCP vers le service.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ruche_reprise::Reserve;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::accueil::accepter;
use crate::certs::tls_port_config;
use crate::cidr::Cidr;
use crate::https::directe;
use crate::porche::{HANDSHAKE_TIMEOUT, Octets, Origine, Porche, Visite};
use crate::table::TlsRoute;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Écoutes des portes TLS dédiées, alignées sur la table.
#[derive(Debug)]
pub struct TlsPorts {
    bind: IpAddr,
    porche: Arc<Porche>,
    tasks: BTreeMap<u16, JoinHandle<()>>,
    reserve: Arc<Reserve>,
}

impl TlsPorts {
    /// Gestionnaire vide ; `bind` : adresse d'écoute (celle de la VM).
    pub fn new(bind: IpAddr, porche: Arc<Porche>, reserve: Arc<Reserve>) -> Self {
        TlsPorts {
            bind,
            porche,
            tasks: BTreeMap::new(),
            reserve,
        }
    }

    /// Ouvre les ports nouveaux et ferme les ports retirés. Les connexions
    /// déjà relayées continuent. Renvoie les ports qui n'ont pas pu s'ouvrir.
    pub async fn sync(&mut self) -> Vec<(u16, std::io::Error)> {
        let wanted: Vec<u16> = self
            .porche
            .table
            .borrow()
            .tls
            .iter()
            .map(|r| r.port)
            .collect();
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
                    let task = tokio::spawn(serve_port(l, port, self.porche.clone()));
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

async fn serve_port(l: TcpListener, port: u16, porche: Arc<Porche>) {
    loop {
        let (mut tcp, de) = accepter(&l).await;
        let porche = porche.clone();
        tokio::spawn(async move {
            let _ = tcp.set_nodelay(true);
            if let Some(visite) = directe(&porche, &mut tcp, de).await {
                porche.recevoir(port, tcp, visite).await;
            }
        });
    }
}

/// Vrai si `route` admet ce visiteur. L'adresse donnée par un témoin n'ouvre
/// rien : il faut que toutes soient admises.
fn admis(route: &TlsRoute, v: &Visite) -> bool {
    let crue = v.origine != Origine::Relayee { sure: false };
    let admet = |c: &Cidr| c.contains(v.visiteur.ip()) && (crue || c.tout());
    route.sources.iter().any(admet)
}

impl Porche {
    /// Porte TLS sur port dédié : passée à sa machine, ou déchiffrée ici.
    pub(crate) async fn port_dedie(
        &self,
        port: u16,
        flux: impl Octets + 'static,
        v: Visite,
    ) -> Result<(), String> {
        let table = self.table.borrow().clone();
        let route = table.tls_route(port).ok_or("porte retirée")?;
        if !admis(route, &v) {
            return Err(format!("source {} refusée", v.visiteur.ip()));
        }
        if !route.machines.is_empty() {
            let passe = self.passer(&route.machines, port, flux, &[], v, ());
            return passe.await.map_err(|e| e.to_string());
        }
        let certs = self.certs.clone();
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
        let mut tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, TlsAcceptor::from(cfg).accept(flux))
            .await
            .map_err(|_| "poignée de main trop longue")?
            .map_err(|e| e.to_string())?;
        let n = route.upstreams.len();
        let start = self.tour.fetch_add(1, Ordering::Relaxed);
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
}
