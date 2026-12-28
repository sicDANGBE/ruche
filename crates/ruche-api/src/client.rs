use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::Request;
use hyper::http::response::Parts;
use hyper_util::rt::TokioIo;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, Lines,
};
use tokio::net::UnixStream;

/// Erreur d'échange avec l'API.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// Socket injoignable.
    #[error(
        "impossible de joindre Ruche sur {path} : {source}. Le service `ruche server` tourne-t-il ?"
    )]
    Connect {
        /// Socket.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// Erreur HTTP.
    #[error("échange avec Ruche interrompu : {0}")]
    Http(#[from] hyper::Error),
    /// Machine distante injoignable, ou qui n'est pas la bonne.
    #[error("{0}")]
    Distant(String),
    /// Requête mal formée.
    #[error("requête invalide : {0}")]
    Request(#[from] hyper::http::Error),
}

/// Flux de trames d'une session de débogage.
pub type SessionStream = TokioIo<hyper::upgrade::Upgraded>;

/// Lignes JSON reçues au fil de l'eau.
pub type EventLines = Lines<BufReader<DuplexStream>>;

/// Connexion vers une machine distante, déjà chiffrée et authentifiée.
pub trait Tuyau: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Tuyau for T {}

/// Machine administrée à distance.
pub trait Distant: Send + Sync + std::fmt::Debug {
    /// Ouvre une connexion.
    fn joindre(&self) -> BoxFuture<'_, Result<Box<dyn Tuyau>, ClientError>>;
    /// Demande un code du téléphone à la personne, après avoir montré
    /// pourquoi le précédent est refusé ; `None` si elle renonce.
    fn code(&self, refus: Option<&str>) -> BoxFuture<'_, Option<String>>;
}

#[derive(Debug, Clone)]
enum Vers {
    Ici(PathBuf),
    Distant(Arc<dyn Distant>),
}

/// Client de l'API, sur cette machine ou à distance.
#[derive(Debug, Clone)]
pub struct ApiClient {
    vers: Vers,
}

type Reponse = hyper::Response<BoxBody<Bytes, hyper::Error>>;

impl ApiClient {
    /// Client pour le socket `socket`.
    pub fn new(socket: &Path) -> Self {
        ApiClient {
            vers: Vers::Ici(socket.to_owned()),
        }
    }

    /// Client pour une machine distante.
    pub fn distant(d: Arc<dyn Distant>) -> Self {
        ApiClient {
            vers: Vers::Distant(d),
        }
    }

    async fn ouvrir(&self) -> Result<Box<dyn Tuyau>, ClientError> {
        match &self.vers {
            Vers::Ici(path) => match UnixStream::connect(path).await {
                Ok(s) => Ok(Box::new(s)),
                Err(source) => Err(ClientError::Connect {
                    path: path.clone(),
                    source,
                }),
            },
            Vers::Distant(d) => d.joindre().await,
        }
    }

    /// Envoie une demande. À distance, donne d'abord un code du téléphone si
    /// la machine en réclame un, puis la renvoie.
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<Reponse, ClientError> {
        let r = self.une_fois(method, path, body.clone(), headers).await?;
        let Vers::Distant(d) = &self.vers else {
            return Ok(r);
        };
        if r.status() != hyper::StatusCode::UNAUTHORIZED {
            return Ok(r);
        }
        let (parts, demande) = lire(r).await?;
        let mut refus = None;
        loop {
            let Some(code) = d.code(refus.as_deref()).await else {
                return Ok(rendre(parts, demande));
            };
            let (parts, b) = self.donner(&code).await?;
            if parts.status.is_success() {
                return self.une_fois(method, path, body, headers).await;
            }
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
            // Un code faux se retape ; tout le reste arrête.
            if v["code"] != "R1113" {
                return Ok(rendre(parts, b));
            }
            refus = Some(v["erreur"].as_str().unwrap_or("code refusé").to_owned());
        }
    }

    async fn donner(&self, code: &str) -> Result<(Parts, Bytes), ClientError> {
        let body = serde_json::json!({ "code": code }).to_string();
        let r = self.une_fois("POST", "/v1/acces", Some(body.into_bytes()), &[]);
        lire(r.await?).await
    }

    async fn une_fois(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<Reponse, ClientError> {
        let stream = self.ouvrir().await?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(conn.with_upgrades());
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "ruche");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let body: BoxBody<Bytes, std::convert::Infallible> = match body {
            Some(b) => Full::new(Bytes::from(b)).boxed(),
            None => Empty::new().boxed(),
        };
        let r = sender.send_request(req.body(body)?).await?;
        Ok(r.map(BodyExt::boxed))
    }

    /// Requête complète : renvoie le code HTTP et le corps.
    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, Vec<u8>), ClientError> {
        let resp = self.send(method, path, body, headers).await?;
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await?.to_bytes();
        Ok((status, bytes.to_vec()))
    }

    /// Ouvre une session de débogage ; un refus rend le code HTTP et le corps.
    pub async fn session(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<Result<SessionStream, (u16, serde_json::Value)>, ClientError> {
        let headers = [
            ("connection", "upgrade"),
            ("upgrade", crate::session::PROTOCOL),
        ];
        let body = body.to_string().into_bytes();
        let resp = self.send("POST", path, Some(body), &headers).await?;
        let status = resp.status();
        if status == hyper::StatusCode::SWITCHING_PROTOCOLS {
            return Ok(Ok(TokioIo::new(hyper::upgrade::on(resp).await?)));
        }
        let bytes = resp.into_body().collect().await?.to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(Err((status.as_u16(), v)))
    }

    /// Flux des changements, une ligne JSON par événement.
    pub async fn watch(&self) -> Result<EventLines, ClientError> {
        let resp = self.send("GET", "/v1/watch", None, &[]).await?;
        Ok(event_lines(resp))
    }

    /// Flux de lignes JSON ; un refus rend le code HTTP et le corps.
    pub async fn stream(
        &self,
        path: &str,
    ) -> Result<Result<EventLines, (u16, serde_json::Value)>, ClientError> {
        let resp = self.send("GET", path, None, &[]).await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(Ok(event_lines(resp)));
        }
        let bytes = resp.into_body().collect().await?.to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(Err((status.as_u16(), v)))
    }
}

async fn lire(r: Reponse) -> Result<(Parts, Bytes), ClientError> {
    let (parts, body) = r.into_parts();
    Ok((parts, body.collect().await?.to_bytes()))
}

fn rendre(parts: Parts, body: Bytes) -> Reponse {
    let body = Full::new(body).map_err(|e| match e {}).boxed();
    hyper::Response::from_parts(parts, body)
}

fn event_lines(resp: Reponse) -> EventLines {
    let (reader, mut writer) = tokio::io::duplex(64 * 1024);
    let mut body = resp.into_body();
    tokio::spawn(async move {
        while let Some(Ok(frame)) = body.frame().await {
            if let Some(data) = frame.data_ref()
                && writer.write_all(data).await.is_err()
            {
                break;
            }
        }
    });
    BufReader::new(reader).lines()
}
