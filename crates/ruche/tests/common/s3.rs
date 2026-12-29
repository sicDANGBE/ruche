//! Faux stockage S3 en TLS, avec son autorité de certification.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, ServerConfig};

/// Ce que le seau fait d'un verrou demandé.
#[derive(Clone, Copy, PartialEq)]
pub enum LockMode {
    Honour,
    Refuse,
    Ignore,
}

/// Conduite du serveur, modifiable en cours de test.
pub struct Mode {
    pub lock: LockMode,
    /// Statut imposé ; 200 : normal ; 0 : ne répond jamais.
    pub status: u16,
    pub read: bool,
}

#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, k: &str) -> &str {
        self.headers.get(k).map_or("", String::as_str)
    }
}

struct Inner {
    mode: Mode,
    seen: Vec<Seen>,
    /// Chemin, contenu et verrou.
    objects: BTreeMap<String, (Vec<u8>, Option<String>)>,
}

#[derive(Clone)]
pub struct FakeS3 {
    inner: Arc<Mutex<Inner>>,
    port: u16,
    cert: CertificateDer<'static>,
}

#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl FakeS3 {
    pub async fn start() -> Self {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = c.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(c.signing_key.serialize_der()));
        let tls = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let tls = TlsAcceptor::from(Arc::new(tls));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = FakeS3 {
            inner: Arc::new(Mutex::new(Inner {
                mode: Mode {
                    lock: LockMode::Honour,
                    status: 200,
                    read: true,
                },
                seen: vec![],
                objects: BTreeMap::new(),
            })),
            port: l.local_addr().unwrap().port(),
            cert,
        };
        let me = s.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = l.accept().await.unwrap();
                let (tls, me) = (tls.clone(), me.clone());
                tokio::spawn(async move {
                    let Ok(io) = tls.accept(tcp).await else {
                        return;
                    };
                    let svc = hyper::service::service_fn(move |r| {
                        let me = me.clone();
                        async move { Ok::<_, Infallible>(me.answer(r).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(io), svc)
                        .await;
                });
            }
        });
        s
    }

    async fn answer(&self, r: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
        let (p, body) = r.into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        let seen = Seen {
            method: p.method.to_string(),
            path: p.uri.path().to_owned(),
            headers: p
                .headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
                .collect(),
            body,
        };
        let reply = |status: u16, body: &str| {
            Response::builder()
                .status(status)
                .body(Full::new(Bytes::from(body.to_owned())))
                .unwrap()
        };
        let status = {
            let mut i = self.inner.lock().unwrap();
            i.seen.push(seen.clone());
            i.mode.status
        };
        if status == 0 {
            return std::future::pending().await;
        }
        if status != 200 {
            return reply(status, "<Error><Code>AccessDenied</Code></Error>");
        }
        let mut i = self.inner.lock().unwrap();
        if seen.method == "HEAD" {
            if !i.mode.read {
                return reply(403, "");
            }
            let Some((_, lock)) = i.objects.get(&seen.path) else {
                return reply(404, "");
            };
            let mut r = reply(200, "");
            if let Some(l) = lock {
                r.headers_mut()
                    .insert("x-amz-object-lock-mode", l.parse().unwrap());
            }
            return r;
        }
        let asked = seen.headers.get("x-amz-object-lock-mode").cloned();
        if asked.is_some() && i.mode.lock == LockMode::Refuse {
            return reply(
                400,
                "<Error><Code>InvalidRequest</Code><Message>Bucket is missing Object Lock Configuration</Message></Error>",
            );
        }
        let lock = asked.filter(|_| i.mode.lock == LockMode::Honour);
        i.objects.insert(seen.path, (seen.body, lock));
        reply(200, "")
    }

    pub fn set(&self, f: impl FnOnce(&mut Mode)) {
        f(&mut self.inner.lock().unwrap().mode);
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.inner.lock().unwrap().seen.clone()
    }

    pub fn objects(&self) -> BTreeMap<String, Vec<u8>> {
        let i = self.inner.lock().unwrap();
        i.objects
            .iter()
            .map(|(k, v)| (k.clone(), v.0.clone()))
            .collect()
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://localhost:{}/{path}", self.port)
    }

    /// Son certificat, pour `SSL_CERT_FILE`.
    pub fn pem(&self) -> String {
        let b = data_encoding::BASE64.encode(&self.cert);
        format!("-----BEGIN CERTIFICATE-----\n{b}\n-----END CERTIFICATE-----\n")
    }

    /// Configuration cliente qui ne connaît que ce serveur.
    pub fn tls(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.clone()).unwrap();
        Arc::new(
            ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }
}
