//! Entrée HTTP(S) : TLS terminé par Ruche, routage par hôte et chemin dans
//! Pingora, socle appliqué (limite de débit, en-têtes de sécurité, HSTS).

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::Arc;

use async_trait::async_trait;
use pingora_core::apps::ServerApp;
use pingora_core::protocols::Stream;
use pingora_core::server::ShutdownWatch;
use pingora_core::server::configuration::ServerConf;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_core::{Error, ErrorSource, ErrorType, Result};
use pingora_proxy::{HttpProxy, ProxyHttp, Session, http_proxy};
use ruche_config::HttpMode;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::EntreeNoeuds;
use crate::accueil::{EnCours, accepter, arret};
use crate::certs::CertSource;
use crate::instances::{Instances, delai};
use crate::patience;
use crate::porche::{Annonce, HANDSHAKE_TIMEOUT, HTTP, Origine, Porche, Relais, Tete, Visite};
use crate::ratelimit::RateLimiter;
use crate::table::RouteTable;

/// En-têtes de sécurité ajoutés s'ils manquent.
const SECURITY_HEADERS: [(&str, &str); 3] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("x-frame-options", "SAMEORIGIN"),
];

/// Logique de routage confiée à Pingora.
#[derive(Debug)]
pub(crate) struct Gateway {
    table: watch::Receiver<Arc<RouteTable>>,
    tls: bool,
    relais: Option<Arc<dyn Relais>>,
    limiter: Arc<RateLimiter>,
    instances: Arc<Instances>,
}

/// État d'une requête.
#[derive(Debug, Default)]
pub(crate) struct Ctx {
    /// Instance essayée, puis celles qui restent.
    essais: VecDeque<SocketAddr>,
    /// Déjà donnée à une seconde instance, la première étant tombée dessus.
    refaite: bool,
    machines: Vec<u64>,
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
        if !route.machines.is_empty() {
            // Chiffré, le visiteur a demandé un autre nom à la poignée de main ;
            // en clair, un relais ne relaie pas.
            if self.tls || self.relais.is_none() {
                return respond(session, 421, None).await;
            }
            ctx.machines.clone_from(&route.machines);
            return Ok(false);
        }
        if route.upstreams.is_empty() {
            return respond(session, 503, None).await;
        }
        ctx.essais = self.instances.ordre(&route.upstreams).into();
        ctx.hsts = self.tls && table.hsts;
        Ok(false)
    }

    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Ctx) -> Result<Box<HttpPeer>> {
        let visiteur = session.client_addr().and_then(|a| a.as_inet()).copied();
        if let (Some(relais), Some(visiteur), false) =
            (&self.relais, visiteur, ctx.machines.is_empty())
        {
            let mut peer = HttpPeer::new("127.0.0.1:80", false, String::new());
            let tete = Tete {
                visiteur,
                port: HTTP,
            };
            patience::passer(&mut peer, relais.clone(), ctx.machines.clone(), tete);
            return Ok(Box::new(peer));
        }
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

    /// L'instance a pris la demande et s'est tue avant de répondre. Une lecture
    /// n'a rien changé : une autre peut la servir. Une seule, car la demande
    /// elle-même a pu faire tomber la première.
    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: Box<Error>,
        ctx: &mut Ctx,
        client_reused: bool,
    ) -> Box<Error> {
        let mut e = e.more_context(format!("Peer: {peer}"));
        let entiere = !session.as_ref().retry_buffer_truncated();
        if session.req_header().method.is_idempotent() && entiere {
            e.retry.decide_reuse(client_reused);
        } else {
            e.set_retry(false);
        }
        let coupee = matches!(
            e.etype(),
            ErrorType::ConnectionClosed | ErrorType::ReadError | ErrorType::WriteError
        );
        let req = session.req_header();
        let lecture = req.method.is_safe() && !req.headers.contains_key("upgrade");
        let muette = *e.esource() == ErrorSource::Upstream && session.response_written().is_none();
        if !e.retry()
            && coupee
            && lecture
            && entiere
            && muette
            && ctx.essais.len() > 1
            && !std::mem::replace(&mut ctx.refaite, true)
        {
            if let Some(a) = ctx.essais.pop_front() {
                self.instances.muette(a);
            }
            e.set_retry(true);
        }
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
pub(crate) fn gateway(
    table: watch::Receiver<Arc<RouteTable>>,
    tls: bool,
    relais: Option<Arc<dyn Relais>>,
    limiter: Arc<RateLimiter>,
    instances: Arc<Instances>,
) -> Arc<HttpProxy<Gateway>> {
    let conf = Arc::new(ServerConf::default());
    Arc::new(http_proxy(
        &conf,
        Gateway {
            table,
            tls,
            relais,
            limiter,
            instances,
        },
    ))
}

pub(crate) async fn serve_stream(
    app: Arc<HttpProxy<Gateway>>,
    stream: Stream,
    shutdown: ShutdownWatch,
) {
    let mut next = Some(stream);
    while let Some(s) = next.take() {
        next = app.process_new(s, &shutdown).await;
    }
}

/// Écoute HTTPS d'une machine seule. La configuration TLS est reconstruite
/// quand le socle change ; les connexions en cours ne sont jamais coupées par
/// un changement de table. À l'arrêt, n'accepte plus personne et laisse finir
/// les réponses en cours.
pub async fn serve_https(
    listener: TcpListener,
    table: watch::Receiver<Arc<RouteTable>>,
    certs: Arc<dyn CertSource>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    shutdown: ShutdownWatch,
) -> std::io::Result<()> {
    let porche = Porche::new(table, certs, None, shutdown)?;
    ecouter_https(listener, porche, noeuds).await;
    Ok(())
}

pub(crate) async fn ecouter_https(
    listener: TcpListener,
    porche: Arc<Porche>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
) {
    let en_cours = EnCours::new();
    let mut fin = porche.shutdown.clone();
    loop {
        let (mut tcp, de) = tokio::select! {
            c = accepter(&listener) => c,
            () = arret(&mut fin) => break,
        };
        let porche = porche.clone();
        let noeuds = noeuds.borrow().clone();
        let vivante = en_cours.une();
        tokio::spawn(async move {
            let _vivante = vivante;
            let _ = tcp.set_nodelay(true);
            let Some(visite) = directe(&porche, &mut tcp, de).await else {
                return;
            };
            let visiteur = visite.visiteur;
            let Some(place) = porche.attentes.entrer(visiteur.ip(), false) else {
                return;
            };
            let accueil = async {
                let annonce = Annonce::lire(tcp).await?;
                accueillir(annonce, noeuds, visiteur).await
            };
            if let Ok(Ok(Some(a))) = tokio::time::timeout(HANDSHAKE_TIMEOUT, accueil).await {
                porche.visiter(a, visite, place).await;
            }
        });
    }
    drop(listener);
    en_cours.finir(porche.au_repos()).await;
}

/// La visite d'une connexion venue de `de` ; `None` : un répartiteur n'a pas
/// dit qui elle amène.
pub(crate) async fn directe(
    porche: &Porche,
    tcp: &mut TcpStream,
    de: SocketAddr,
) -> Option<Visite> {
    let fd = tcp.as_raw_fd();
    match porche.entree().visiteur(tcp, de).await {
        Ok(visiteur) => Some(Visite {
            visiteur,
            fd,
            origine: Origine::Directe,
        }),
        Err(e) => {
            ruche_journal::detail!("connexion de {de} refusée : {e}");
            None
        }
    }
}

/// L'annonce du client dit si c'est une machine du cluster : `ruche`, qui a la
/// clé de cette machine, la reçoit telle quelle. Un visiteur est rendu à
/// l'appelant.
async fn accueillir(
    a: Annonce<TcpStream>,
    noeuds: Option<EntreeNoeuds>,
    de: SocketAddr,
) -> std::io::Result<Option<Annonce<TcpStream>>> {
    let machine = noeuds.filter(|n| {
        let connu = |p: &[u8]| n.alpn.iter().any(|a| a == p);
        a.debut
            .client_hello()
            .alpn()
            .is_some_and(|mut protos| protos.any(connu))
    });
    let Some(m) = machine else {
        return Ok(Some(a));
    };
    let Annonce { debut, lus } = a;
    let _ = m.tx.try_send((debut.io.into_std()?, lus, de));
    Ok(None)
}

/// Écoute HTTP en clair (port 80) : redirection ou clair selon la porte.
pub(crate) async fn ecouter_http(listener: TcpListener, porche: Arc<Porche>) {
    let en_cours = EnCours::new();
    let mut fin = porche.shutdown.clone();
    loop {
        let (mut tcp, de) = tokio::select! {
            c = accepter(&listener) => c,
            () = arret(&mut fin) => break,
        };
        let (porche, vivante) = (porche.clone(), en_cours.une());
        tokio::spawn(async move {
            let _vivante = vivante;
            if let Some(visite) = directe(&porche, &mut tcp, de).await {
                porche.recevoir(HTTP, tcp, visite).await;
            }
        });
    }
    drop(listener);
    en_cours.finir(porche.au_repos()).await;
}
