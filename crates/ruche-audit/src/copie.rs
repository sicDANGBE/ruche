//! Copie des traces hors de la machine : un objet par entrée, dans un
//! stockage compatible S3, verrouillé contre l'effacement (Object Lock).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use data_encoding::BASE64;
use http::{HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use ring::{digest, hmac};
use ruche_core::{NamespacePath, utc};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;
use zeroize::Zeroizing;

/// Délai d'un échange complet.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Réponse lue au plus.
const ANSWER_MAX: usize = 16 * 1024;

/// Où envoyer les traces d'un namespace.
#[derive(Clone)]
pub struct Destination {
    /// `https://hôte[:port]/seau[/préfixe]`, déjà validée.
    pub url: String,
    /// Région, comme l'attend la signature.
    pub region: String,
    /// Identifiant de la clé d'accès.
    pub key_id: String,
    /// Clé d'accès.
    pub secret: Zeroizing<String>,
    /// Durée pendant laquelle rien ne peut être effacé.
    pub retention: Duration,
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destination")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Protection obtenue pour une entrée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// Mode conformité : personne ne peut l'effacer avant cette date.
    Conformite {
        /// Fin de la protection.
        jusqua: SystemTime,
    },
    /// Copiée, mais la destination ne la protège pas.
    Aucun,
}

/// L'entrée n'est pas arrivée.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CopyError {
    /// Adresse illisible.
    #[error("adresse `{0}` impossible")]
    Url(String),
    /// Pas de réponse à temps.
    #[error("destination injoignable : {0}")]
    Unreachable(String),
    /// Le nom ne mène qu'à des adresses internes.
    #[error("`{0}` désigne une adresse interne")]
    Private(String),
    /// Réponse autre qu'un succès.
    #[error("destination : réponse {status} {message}")]
    Refused {
        /// Statut HTTP.
        status: u16,
        /// Code donné par le service.
        message: String,
    },
}

fn unreachable(e: impl std::fmt::Display) -> CopyError {
    CopyError::Unreachable(e.to_string())
}

fn sha256(data: &[u8]) -> digest::Digest {
    digest::digest(&digest::SHA256, data)
}

/// `20130524T000000Z`, et `2013-05-24T00:00:00Z` si `long`.
fn stamp(at: SystemTime, long: bool) -> String {
    let ms = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let mut s = utc(u64::try_from(ms).unwrap_or(0)).replace(' ', "T");
    if !long {
        s.retain(|c| c != '-' && c != ':');
    }
    s + "Z"
}

/// En-tête `Authorization` (AWS Signature Version 4) de `req`. Signe tous ses
/// en-têtes, dont `x-amz-content-sha256` et `x-amz-date`, déjà présents ; son
/// chemin ne contient que des caractères qui n'ont pas à être échappés.
pub fn sign_v4<B>(
    req: &Request<B>,
    key_id: &str,
    secret: &str,
    region: &str,
    at: SystemTime,
) -> String {
    let mut headers: Vec<(&str, &str)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), v.to_str().unwrap_or("").trim()))
        .collect();
    headers.sort_unstable();
    let names: Vec<&str> = headers.iter().map(|(k, _)| *k).collect();
    let names = names.join(";");
    let lines: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let payload = req.headers().get("x-amz-content-sha256");
    let canonical = format!(
        "{}\n{}\n{}\n{lines}\n{names}\n{}",
        req.method(),
        req.uri().path(),
        req.uri().query().unwrap_or(""),
        payload.and_then(|v| v.to_str().ok()).unwrap_or(""),
    );
    let now = stamp(at, false);
    let day = &now[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let hash = hex::encode(sha256(canonical.as_bytes()));
    let text = format!("AWS4-HMAC-SHA256\n{now}\n{scope}\n{hash}");
    let mac = |key: &[u8], data: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
    };
    let first = Zeroizing::new(format!("AWS4{secret}"));
    let mut key = mac(first.as_bytes(), day);
    for part in [region, "s3", "aws4_request"] {
        key = mac(key.as_ref(), part);
    }
    let signature = hex::encode(mac(key.as_ref(), &text));
    format!(
        "AWS4-HMAC-SHA256 Credential={key_id}/{scope},SignedHeaders={names},Signature={signature}"
    )
}

/// Stockage compatible S3.
#[derive(Debug, Clone)]
pub struct S3 {
    dest: Destination,
    host: String,
    port: u16,
    tls: Arc<ClientConfig>,
    /// Adresses que Ruche accepte de joindre : pas celles du réseau interne.
    allowed: fn(IpAddr) -> bool,
}

impl S3 {
    /// Prépare l'accès à une destination.
    pub fn new(
        dest: Destination,
        tls: Arc<ClientConfig>,
        allowed: fn(IpAddr) -> bool,
    ) -> Result<Self, CopyError> {
        let bad = || CopyError::Url(dest.url.clone());
        let uri: Uri = dest.url.parse().map_err(|_| bad())?;
        if uri.scheme_str() != Some("https") {
            return Err(bad());
        }
        Ok(S3 {
            host: uri.host().ok_or_else(bad)?.to_owned(),
            port: uri.port_u16().unwrap_or(443),
            dest,
            tls,
            allowed,
        })
    }

    fn object(&self, ns: &NamespacePath, seq: u64) -> String {
        format!(
            "{}/{ns}/{seq:020}.json",
            self.dest.url.trim_end_matches('/')
        )
    }

    fn request(
        &self,
        method: Method,
        url: &str,
        body: &[u8],
        until: Option<SystemTime>,
    ) -> Result<Request<Full<Bytes>>, CopyError> {
        let now = SystemTime::now();
        let hash = sha256(body);
        let uri: Uri = url.parse().map_err(|_| CopyError::Url(url.into()))?;
        let host = uri.authority().map(|a| a.as_str().to_owned());
        let mut b = Request::builder()
            .method(&method)
            .uri(uri)
            .header("host", host.unwrap_or_default())
            .header("x-amz-content-sha256", hex::encode(hash))
            .header("x-amz-date", stamp(now, false));
        if method == Method::PUT {
            b = b
                .header("content-type", "application/json")
                .header("x-amz-checksum-sha256", BASE64.encode(hash.as_ref()));
        }
        if let Some(t) = until {
            b = b
                .header("x-amz-object-lock-mode", "COMPLIANCE")
                .header("x-amz-object-lock-retain-until-date", stamp(t, true));
        }
        let bad = |_| CopyError::Url(url.into());
        let mut r = b
            .body(Full::new(Bytes::copy_from_slice(body)))
            .map_err(bad)?;
        let d = &self.dest;
        let auth = sign_v4(&r, &d.key_id, &d.secret, &d.region, now);
        let auth = HeaderValue::from_str(&auth).map_err(|_| CopyError::Url(url.into()))?;
        r.headers_mut().insert("authorization", auth);
        // En HTTP/1.1, seul le chemin est envoyé.
        if let Some(p) = r.uri().path_and_query().cloned() {
            *r.uri_mut() = Uri::from(p);
        }
        Ok(r)
    }

    async fn connect(&self) -> Result<TcpStream, CopyError> {
        let host = self.host.trim_matches(['[', ']']);
        let all: Vec<SocketAddr> = tokio::net::lookup_host((host, self.port))
            .await
            .map_err(unreachable)?
            .filter(|a| (self.allowed)(a.ip()))
            .collect();
        if all.is_empty() {
            return Err(CopyError::Private(host.to_owned()));
        }
        // Adresses déjà résolues : pas de second passage par le DNS.
        TcpStream::connect(&all[..]).await.map_err(unreachable)
    }

    async fn send(&self, r: Request<Full<Bytes>>) -> Result<Response<Bytes>, CopyError> {
        let exchange = async {
            let tcp = self.connect().await?;
            let name = self.host.trim_matches(['[', ']']).to_owned();
            let name = ServerName::try_from(name).map_err(unreachable)?;
            let tls = TlsConnector::from(self.tls.clone()).connect(name, tcp);
            let io = TokioIo::new(tls.await.map_err(unreachable)?);
            let (mut tx, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(unreachable)?;
            let answer = async {
                let (p, body) = tx.send_request(r).await.map_err(unreachable)?.into_parts();
                let body = Limited::new(body, ANSWER_MAX).collect().await;
                let body = body.map(|b| b.to_bytes()).unwrap_or_default();
                Ok(Response::from_parts(p, body))
            };
            tokio::pin!(answer);
            tokio::select! {
                r = &mut answer => r,
                _ = conn => answer.await,
            }
        };
        tokio::time::timeout(TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| Err(unreachable("pas de réponse en 5 s")))
    }

    /// Envoie une entrée, verrouillée si la destination le permet.
    pub async fn put_locked(
        &self,
        ns: &NamespacePath,
        seq: u64,
        line: &[u8],
    ) -> Result<Lock, CopyError> {
        let url = self.object(ns, seq);
        let jusqua = SystemTime::now() + self.dest.retention;
        let r = self.request(Method::PUT, &url, line, Some(jusqua))?;
        let r = self.send(r).await?;
        if r.status().is_success() {
            return Ok(Lock::Conformite { jusqua });
        }
        // Chaque service a sa façon de refuser le verrou : seul un envoi sans
        // verrou dit si c'était la raison.
        if r.status().is_client_error() {
            let plain = self.request(Method::PUT, &url, line, None)?;
            if self.send(plain).await?.status().is_success() {
                return Ok(Lock::Aucun);
            }
        }
        Err(CopyError::Refused {
            status: r.status().as_u16(),
            message: code(r.body()),
        })
    }

    /// Faux si l'objet, relu, n'est pas verrouillé : certains services
    /// ignorent la demande sans le dire. Une relecture interdite ne prouve
    /// rien : l'identifiant conseillé ne peut qu'écrire.
    pub async fn confirmed(&self, ns: &NamespacePath, seq: u64) -> bool {
        let Ok(r) = self.request(Method::HEAD, &self.object(ns, seq), b"", None) else {
            return false;
        };
        match self.send(r).await {
            Ok(r) if r.status() == StatusCode::OK => r
                .headers()
                .get("x-amz-object-lock-mode")
                .is_some_and(|m| m == "COMPLIANCE"),
            _ => true,
        }
    }
}

/// Contenu de `<Code>` dans une réponse d'erreur, s'il est présentable.
fn code(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let code = text
        .split_once("<Code>")
        .and_then(|(_, t)| t.split_once("</Code>"));
    code.map(|(c, _)| c)
        .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or_default()
        .to_owned()
}
