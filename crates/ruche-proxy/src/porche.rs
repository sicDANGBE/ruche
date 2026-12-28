//! Le porche : où arrivent toutes les connexions de visiteurs, qu'elles
//! viennent d'Internet, d'une autre machine du cluster ou d'un conteneur.
//!
//! Le nom demandé se lit dans l'annonce TLS, en clair. Si le site est ailleurs,
//! la connexion y part telle quelle : rien n'est déchiffré ici, qui n'a ni le
//! certificat ni la clé.

use std::fmt;
use std::future::Future;
use std::io::{Error, Result};
use std::net::SocketAddr;
use std::os::fd::RawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use pingora_core::apps::HttpServerApp;
use pingora_core::server::ShutdownWatch;
use pingora_proxy::HttpProxy;
use ruche_config::TlsVersion;
use rustls::ServerConfig;
use rustls::server::Acceptor;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::server::StartHandshake;

use crate::accueil::{Attentes, REPONSES, arret};
use crate::certs::{ACME_TLS_ALPN, CertSource, https_config};
use crate::https::{Gateway, gateway, serve_stream};
use crate::instances::Instances;
use crate::io::Accepted;
use crate::ratelimit::RateLimiter;
use crate::table::RouteTable;
use crate::visiteur::Entree;

/// Délai maximal d'une poignée de main TLS.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Connexion dans les deux sens.
pub trait Octets: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + fmt::Debug> Octets for T {}

/// Ce qu'une machine dit à une autre en lui passant une connexion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Tete {
    /// Adresse du visiteur.
    pub visiteur: SocketAddr,
    /// Port où il s'est présenté.
    pub port: u16,
}

/// Flux en cours d'ouverture vers une autre machine.
pub type Ouverture<'a> = Pin<Box<dyn Future<Output = Result<Box<dyn Octets>>> + Send + 'a>>;

/// Passe des connexions aux autres machines du cluster.
pub trait Relais: Send + Sync + fmt::Debug {
    /// Ouvre un flux vers `machine`.
    fn ouvrir(&self, machine: u64, tete: Tete) -> Ouverture<'_>;
    /// Ce que cette machine accepte de l'extérieur.
    fn entree(&self) -> Entree {
        Entree::default()
    }
}

/// D'où vient une connexion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origine {
    /// Du visiteur lui-même.
    Directe,
    /// D'une autre machine. `sure` : on croit l'adresse qu'elle donne.
    Relayee {
        /// Faux pour un témoin.
        sure: bool,
    },
}

/// Une connexion et son visiteur.
#[derive(Debug, Clone, Copy)]
pub struct Visite {
    /// Adresse du visiteur.
    pub visiteur: SocketAddr,
    /// Descripteur de la connexion, ouvert tant qu'elle vit.
    pub fd: RawFd,
    /// D'où elle vient.
    pub origine: Origine,
}

/// Ports des visiteurs ordinaires.
pub(crate) const HTTPS: u16 = 443;
pub(crate) const HTTP: u16 = 80;

type Moteur = Arc<HttpProxy<Gateway>>;

/// Entrée commune à toutes les connexions.
pub struct Porche {
    pub(crate) table: watch::Receiver<Arc<RouteTable>>,
    pub(crate) certs: Arc<dyn CertSource>,
    relais: Option<Arc<dyn Relais>>,
    pub(crate) attentes: Arc<Attentes>,
    sites: Mutex<(TlsVersion, Arc<ServerConfig>)>,
    /// Moteurs HTTP, par `[chiffré][relayé]`.
    moteurs: [[Moteur; 2]; 2],
    pub(crate) tour: AtomicUsize,
    /// Une seule mémoire, par où que passe le visiteur.
    pub(crate) instances: Arc<Instances>,
    pub(crate) shutdown: ShutdownWatch,
}

impl fmt::Debug for Porche {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Porche")
    }
}

impl Porche {
    /// `relais` : `None` pour une machine seule.
    pub fn new(
        table: watch::Receiver<Arc<RouteTable>>,
        certs: Arc<dyn CertSource>,
        relais: Option<Arc<dyn Relais>>,
        shutdown: ShutdownWatch,
    ) -> Result<Arc<Self>> {
        let min = table.borrow().tls_min;
        let sites = https_config(certs.clone(), min).map_err(Error::other)?;
        // Une seule limite de débit, par où que passe le visiteur.
        let limite = Arc::new(RateLimiter::default());
        let instances = Arc::new(Instances::default());
        let moteur = |tls, relayee: bool| {
            let relais = relais.clone().filter(|_| !relayee);
            gateway(
                table.clone(),
                tls,
                relais,
                limite.clone(),
                instances.clone(),
            )
        };
        let moteurs = [false, true].map(|tls| [false, true].map(|r| moteur(tls, r)));
        Ok(Arc::new(Porche {
            moteurs,
            table,
            certs,
            relais,
            attentes: Arc::default(),
            sites: Mutex::new((min, sites)),
            tour: AtomicUsize::new(0),
            instances,
            shutdown,
        }))
    }

    /// Ferme les connexions qui n'attendent aucune réponse.
    pub(crate) async fn au_repos(&self) {
        for m in self.moteurs.iter().flatten() {
            m.http_cleanup().await;
        }
    }

    /// Ce que cette machine accepte de l'extérieur ; seule, tout.
    pub(crate) fn entree(&self) -> Entree {
        self.relais.as_ref().map(|r| r.entree()).unwrap_or_default()
    }

    /// Faux pour un visiteur d'Internet arrivé droit sur une machine cachée.
    fn admet(&self, v: &Visite) -> bool {
        v.origine != Origine::Directe || self.entree().admet(v.visiteur.ip())
    }

    /// Configuration TLS des sites, refaite quand le socle change.
    fn sites(&self) -> Arc<ServerConfig> {
        let min = self.table.borrow().tls_min;
        let mut s = self.sites.lock().unwrap_or_else(PoisonError::into_inner);
        if s.0 != min {
            match https_config(self.certs.clone(), min) {
                Ok(c) => *s = (min, c),
                Err(e) => ruche_journal::error!("error[R0706]: version de TLS inchangée : {e}"),
            }
        }
        s.1.clone()
    }

    /// Sert une connexion arrivée sur `port`, et rend la main quand elle finit.
    pub async fn recevoir(&self, port: u16, flux: impl Octets + 'static, v: Visite) {
        match port {
            HTTPS => {
                let temoin = v.origine == Origine::Relayee { sure: false };
                let Some(place) = self.attentes.entrer(v.visiteur.ip(), temoin) else {
                    return;
                };
                let Ok(Ok(a)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, Annonce::lire(flux)).await
                else {
                    return;
                };
                self.visiter(a, v, place).await;
            }
            _ if !self.admet(&v) => {}
            HTTP => self.servir(false, flux, v).await,
            _ => {
                if let Err(e) = self.port_dedie(port, flux, v).await {
                    ruche_journal::detail!("port {port} : {e}");
                }
            }
        }
    }

    /// Suite d'une connexion chiffrée dont l'annonce est lue.
    pub(crate) async fn visiter<S: Octets + 'static>(
        &self,
        a: Annonce<S>,
        v: Visite,
        place: impl Send,
    ) {
        if !self.admet(&v) {
            return;
        }
        let table = self.table.borrow().clone();
        let hello = a.debut.client_hello();
        let ailleurs = hello.server_name().map(|n| table.ailleurs(n));
        if let Some(machines) = ailleurs.filter(|m| !m.is_empty()) {
            let Annonce { debut, lus } = a;
            let passe = self.passer(machines, HTTPS, debut.io, &lus, v, place);
            if let Err(e) = passe.await {
                ruche_journal::detail!("visiteur relayé vers {machines:?} : {e}");
            }
            return;
        }
        let tls = a.debut.into_stream(self.sites());
        let Ok(Ok(tls)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls).await else {
            return;
        };
        drop(place);
        // Le défi ACME s'arrête à la poignée de main.
        if tls.get_ref().1.alpn_protocol() != Some(ACME_TLS_ALPN) {
            self.servir(true, tls, v).await;
        }
    }

    async fn servir(&self, tls: bool, flux: impl Octets + 'static, v: Visite) {
        let relayee = v.origine != Origine::Directe;
        let app = self.moteurs[usize::from(tls)][usize::from(relayee)].clone();
        let flux = Accepted::new(flux, v.fd, v.visiteur);
        serve_stream(app, Box::new(flux), self.shutdown.clone()).await;
    }

    /// Passe la connexion, octet pour octet, à la première des `machines` qui
    /// répond. `lus` : ce qui en a déjà été lu.
    pub(crate) async fn passer(
        &self,
        machines: &[u64],
        port: u16,
        mut flux: impl Octets,
        lus: &[u8],
        v: Visite,
        place: impl Send,
    ) -> Result<()> {
        // Une seule fois : deux machines en désaccord ne se la renvoient pas.
        let relais = match v.origine {
            Origine::Directe => self.relais.as_ref(),
            Origine::Relayee { .. } => None,
        };
        let relais = relais.ok_or_else(|| Error::other("service sur une autre machine"))?;
        let tete = Tete {
            visiteur: v.visiteur,
            port,
        };
        let tour = self.tour.fetch_add(1, Ordering::Relaxed);
        let mut vers = ouvrir(&**relais, machines, tour, tete).await?;
        drop(place);
        vers.write_all(lus).await?;
        vers.flush().await?;
        let mut fin = self.shutdown.clone();
        tokio::select! {
            r = tokio::io::copy_bidirectional(&mut flux, &mut vers) => r.map(drop),
            // La réponse en cours a le même temps pour finir qu'ailleurs.
            () = async { arret(&mut fin).await; tokio::time::sleep(REPONSES).await } => Ok(()),
        }
    }
}

/// Ouvre un flux vers la première machine qui répond.
pub(crate) async fn ouvrir(
    relais: &dyn Relais,
    machines: &[u64],
    tour: usize,
    tete: Tete,
) -> Result<Box<dyn Octets>> {
    let mut erreur = Error::other("aucune machine");
    let n = machines.len();
    for i in 0..n {
        match relais.ouvrir(machines[(tour + i) % n], tete).await {
            Ok(f) => return Ok(f),
            Err(e) => erreur = e,
        }
    }
    ruche_journal::detail!("visiteur non transmis : {erreur}");
    Err(erreur)
}

/// Une connexion chiffrée dont l'annonce du client est lue, et rien de plus.
pub(crate) struct Annonce<S> {
    pub(crate) debut: StartHandshake<S>,
    pub(crate) lus: Vec<u8>,
}

impl<S: Octets> Annonce<S> {
    /// Lit l'annonce, en gardant les octets pour pouvoir les transmettre.
    pub(crate) async fn lire(io: S) -> Result<Self> {
        let io = Notee { io, lus: vec![] };
        let d = LazyConfigAcceptor::new(Acceptor::default(), io).await?;
        Ok(Annonce {
            debut: StartHandshake::from_parts(d.accepted, d.io.io),
            lus: d.io.lus,
        })
    }
}

/// Garde une copie de tout ce qui est lu.
struct Notee<S> {
    io: S,
    lus: Vec<u8>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Notee<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<()>> {
        let avant = buf.filled().len();
        ready!(Pin::new(&mut self.io).poll_read(cx, buf))?;
        self.lus.extend_from_slice(&buf.filled()[avant..]);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Notee<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Rend d'abord des octets déjà lus, puis la suite de la connexion.
#[derive(Debug)]
pub(crate) struct Reprise<S> {
    pub(crate) lus: Vec<u8>,
    pub(crate) io: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Reprise<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<()>> {
        if self.lus.is_empty() {
            return Pin::new(&mut self.io).poll_read(cx, buf);
        }
        let n = self.lus.len().min(buf.remaining());
        buf.put_slice(&self.lus[..n]);
        self.lus.drain(..n);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Reprise<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
