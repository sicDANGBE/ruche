use std::path::{Path, PathBuf};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::net::UnixStream;

/// Erreur de connexion à l'API locale.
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
    /// Requête mal formée.
    #[error("requête invalide : {0}")]
    Request(#[from] hyper::http::Error),
}

/// Flux de trames d'une session de débogage.
pub type SessionStream = TokioIo<hyper::upgrade::Upgraded>;

/// Lignes JSON reçues au fil de l'eau.
pub type EventLines = Lines<BufReader<DuplexStream>>;

/// Client de l'API locale.
#[derive(Debug, Clone)]
pub struct ApiClient {
    socket: PathBuf,
}

impl ApiClient {
    /// Client pour le socket `socket`.
    pub fn new(socket: &Path) -> Self {
        ApiClient {
            socket: socket.to_owned(),
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&str, &str)],
    ) -> Result<hyper::Response<hyper::body::Incoming>, ClientError> {
        let stream =
            UnixStream::connect(&self.socket)
                .await
                .map_err(|source| ClientError::Connect {
                    path: self.socket.clone(),
                    source,
                })?;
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
        Ok(sender.send_request(req.body(body)?).await?)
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

fn event_lines(resp: hyper::Response<hyper::body::Incoming>) -> EventLines {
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
