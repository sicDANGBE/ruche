//! Entrée HTTP(S) : TLS terminé par Ruche, routage par hôte et chemin dans
//! Pingora, socle appliqué (limite de débit, en-têtes de sécurité, HSTS).

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora_core::apps::{HttpServerApp, ServerApp};
use pingora_core::protocols::Stream;
use pingora_core::server::ShutdownWatch;
use pingora_core::server::configuration::ServerConf;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_core::{Error, ErrorType, Result};
use pingora_proxy::{HttpProxy, ProxyHttp, Session, http_proxy};
use ruche_config::HttpMode;
use rustls::ServerConfig;
use rustls::server::Acceptor;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::server::TlsStream;

use crate::EntreeNoeuds;
use crate::accueil::{Attentes, EnCours, accepter, arret};
use crate::certs::{ACME_TLS_ALPN, CertSource, https_config};
use crate::instances::{Instances, delai};
use crate::io::{Accepted, Ecoutee};
use crate::patience;
use crate::ratelimit::RateLimiter;
use crate::table::RouteTable;

/// Délai maximal d'une poignée de main TLS.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// En-têtes de sécurité ajoutés s'ils manquent.
const SECURITY_HEADERS: [(&str, &str); 3] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("x-frame-options", "SAMEORIGIN"),
];

/// Logique de routage confiée à Pingora.
#[derive(Debug)]
pub struct Gateway {
    table: watch::Receiver<Arc<RouteTable>>,
    tls: bool,
    limiter: RateLimiter,
    instances: Instances,
}

/// État d'une requête.
#[derive(Debug, Default)]
pub struct Ctx {
    /// Instance essayée, puis celles qui restent.
    essais: VecDeque<SocketAddr>,
    hsts: bool,
}

fn host_of(session: &Session) -> Option<String> {
    let req = session.req_header();
    let raw = req.uri.host().map(str::to_string).or_else(|| {
        let h = req.headers.get("host")?.to_str().ok()?;
        Some(
            h.rsplit_once(':')
                .filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit()))
                .map_or(h, |(h, _)| h)
                .to_string(),
        )
    })?;
    Some(raw.to_ascii_lowercase())
}

fn client_ip(session: &Session) -> Option<IpAddr> {
    session
        .client_addr()
        .and_then(|a| a.as_inet())
        .map(|a| a.ip())
}

async fn respond(session: &mut Session, code: u16, location: Option<&str>) -> Result<bool> {
    let mut resp = pingora_http::ResponseHeader::build(code, Some(3))?;
    resp.insert_header("content-length", "0")?;
    if let Some(l) = location {
        resp.insert_header("location", l)?;
    }
    session.write_response_header(Box::new(resp), true).await?;
    Ok(true)
}

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = Ctx;

    fn new_ctx(&self) -> Ctx {
        Ctx::default()
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Ctx) -> Result<bool> {
        let table = self.table.borrow().clone();
        if let Some(ip) = client_ip(session)
            && !self.limiter.allow(ip, table.rate_limit_per_ip)
        {
            return respond(session, 429, None).await;
        }
        let Some(host) = host_of(session) else {
            return respond(session, 400, None).await;
        };
        let path = session.req_header().uri.path().to_string();
        let Some(route) = table.https_route(&host, &path) else {
            return respond(session, 404, None).await;
        };
        if !self.tls {
            match route.http {
                HttpMode::Refuse => return respond(session, 404, None).await,
                HttpMode::Redirect => {
                    let pq = session
                        .req_header()
                        .uri
                        .path_and_query()
                        .map_or("/", |p| p.as_str());
                    return respond(session, 301, Some(&format!("https://{host}{pq}"))).await;
                }
                HttpMode::Clear => {}
            }
        }
        if route.upstreams.is_empty() {
            return respond(session, 503, None).await;
        }
        ctx.essais = self.instances.ordre(&route.upstreams).into();
        ctx.hsts = self.tls && table.hsts;
        Ok(false)
    }

    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Ctx) -> Result<Box<HttpPeer>> {
        let addr = ctx
            .essais
            .front()
            .ok_or_else(|| Error::new(ErrorType::InternalError))?;
        let mut peer = HttpPeer::new(*addr, false, String::new());
        peer.options.connection_timeout = Some(delai(ctx.essais.len()));
        if session.req_header().headers.contains_key("upgrade") {
            patience::pour(&mut peer);
        }
        Ok(Box::new(peer))
    }

    /// Rien n'est encore envoyé : l'instance suivante peut servir la demande.
    fn fail_to_connect(
        &self,
        _session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut Ctx,
        mut e: Box<Error>,
    ) -> Box<Error> {
        if let Some(a) = ctx.essais.pop_front() {
            self.instances.muette(a);
        }
        e.set_retry(!ctx.essais.is_empty());
        e
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        req: &mut pingora_http::RequestHeader,
        _ctx: &mut Ctx,
    ) -> Result<()> {
        if let Some(ip) = client_ip(session) {
            req.insert_header("x-forwarded-for", ip.to_string())?;
        }
        req.insert_header("x-forwarded-proto", if self.tls { "https" } else { "http" })?;
        Ok(())
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        resp: &mut pingora_http::ResponseHeader,
        ctx: &mut Ctx,
    ) -> Result<()> {
        for (k, v) in SECURITY_HEADERS {
            if resp.headers.get(k).is_none() {
                resp.insert_header(k, v)?;
            }
        }
        if ctx.hsts {
            resp.insert_header("strict-transport-security", "max-age=31536000")?;
        }
        Ok(())
    }
}

/// Moteur HTTP pour une écoute (`tls` : 443 ; sinon : 80).
pub fn gateway(table: watch::Receiver<Arc<RouteTable>>, tls: bool) -> Arc<HttpProxy<Gateway>> {
    let conf = Arc::new(ServerConf::default());
    Arc::new(http_proxy(
        &conf,
        Gateway {
            table,
            tls,
            limiter: RateLimiter::default(),
            instances: Instances::default(),
        },
    ))
}

async fn serve_stream(app: Arc<HttpProxy<Gateway>>, stream: Stream, shutdown: ShutdownWatch) {
    let mut next = Some(stream);
    while let Some(s) = next.take() {
        next = app.process_new(s, &shutdown).await;
    }
}

/// Écoute HTTPS. La configuration TLS est reconstruite quand le socle change ;
/// les connexions en cours ne sont jamais coupées par un changement de table.
/// À l'arrêt, n'accepte plus personne et laisse finir les réponses en cours.
pub async fn serve_https(
    listener: TcpListener,
    table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    shutdown: ShutdownWatch,
) -> std::io::Result<()> {
    let app = gateway(table.clone(), true);
    let mut min = table.borrow().tls_min;
    let mut sites = https_config(certs.clone(), min).map_err(std::io::Error::other)?;
    let attentes = Arc::new(Attentes::default());
    let en_cours = EnCours::new();
    let mut fin = shutdown.clone();
    loop {
        let (tcp, visiteur) = tokio::select! {
            c = accepter(&listener) => c,
            () = arret(&mut fin) => break,
        };
        let now_min = table.borrow().tls_min;
        if now_min != min {
            match https_config(certs.clone(), now_min) {
                Ok(c) => (sites, min) = (c, now_min),
                Err(e) => ruche_journal::error!("error[R0706]: version de TLS inchangée : {e}"),
            }
        }
        let Some(place) = attentes.entrer(visiteur.ip()) else {
            continue;
        };
        let (sites, app, shutdown) = (sites.clone(), app.clone(), shutdown.clone());
        let noeuds = noeuds.borrow().clone();
        let vivante = en_cours.une();
        tokio::spawn(async move {
            let _vivante = vivante;
            let _ = tcp.set_nodelay(true);
            let raw = Accepted::<()>::fd_of(&tcp);
            let accueil = accueillir(tcp, sites, noeuds, visiteur);
            let Ok(Ok(Some(tls))) = tokio::time::timeout(HANDSHAKE_TIMEOUT, accueil).await else {
                return;
            };
            drop(place);
            // Le défi ACME s'arrête à la poignée de main.
            if tls.get_ref().1.alpn_protocol() == Some(ACME_TLS_ALPN) {
                return;
            }
            serve_stream(app, Box::new(Accepted::with_fd(tls, raw)), shutdown).await;
        });
    }
    drop(listener);
    en_cours.finir(app.http_cleanup()).await;
    Ok(())
}

/// Poignée de main d'un visiteur. L'annonce du client dit si c'est une machine du
/// cluster : `ruche`, qui a la clé de cette machine, la reçoit telle quelle.
async fn accueillir(
    tcp: TcpStream,
    sites: Arc<ServerConfig>,
    noeuds: Option<EntreeNoeuds>,
    visiteur: SocketAddr,
) -> std::io::Result<Option<TlsStream<Ecoutee>>> {
    let ecoutee = Ecoutee {
        tcp,
        lu: noeuds.is_some().then(Vec::new),
    };
    let mut annonce = LazyConfigAcceptor::new(Acceptor::default(), ecoutee).await?;
    let lu = annonce.io.lu.take().unwrap_or_default();
    let machine = noeuds.filter(|n| {
        let connu = |p: &[u8]| n.alpn.iter().any(|a| a == p);
        annonce
            .client_hello()
            .alpn()
            .is_some_and(|mut protos| protos.any(connu))
    });
    if let Some(m) = machine {
        let _ = m.tx.try_send((annonce.io.tcp.into_std()?, lu, visiteur));
        return Ok(None);
    }
    Ok(Some(annonce.into_stream(sites).await?))
}

/// Écoute HTTP en clair (port 80) : redirection ou clair selon la porte.
pub async fn serve_http(
    listener: TcpListener,
    table: watch::Receiver<Arc<RouteTable>>,
    shutdown: ShutdownWatch,
) -> std::io::Result<()> {
    let app = gateway(table, false);
    let en_cours = EnCours::new();
    let mut fin = shutdown.clone();
    loop {
        let (tcp, _) = tokio::select! {
            c = accepter(&listener) => c,
            () = arret(&mut fin) => break,
        };
        let (app, shutdown, vivante) = (app.clone(), shutdown.clone(), en_cours.une());
        tokio::spawn(async move {
            let _vivante = vivante;
            let raw = Accepted::<()>::fd_of(&tcp);
            serve_stream(app, Box::new(Accepted::with_fd(tcp, raw)), shutdown).await;
        });
    }
    drop(listener);
    en_cours.finir(app.http_cleanup()).await;
    Ok(())
}
