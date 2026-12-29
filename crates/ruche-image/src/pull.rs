//! Client minimal de l'API de distribution OCI (lecture seule) et
//! orchestration du tirage d'une image.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Uri, header};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use ruche_config::ImageRef;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt;

use crate::extract::scan_layer;
use crate::harden::LABEL_SOURCE;
use crate::place::{Borne, PAS};
use crate::store::{ImageConfig, ImageRecord, ImageStore, RootfsLayers, tempfile_in};
use crate::{ImageError, LOCAL, LayerFacts, digest_hex, registry_allowed};

/// Taille maximale d'un manifeste, d'un index ou d'une configuration.
const MAX_SMALL: u64 = 4 * 1024 * 1024;
/// Redirections suivies au plus (les registres renvoient les blobs vers un CDN).
const MAX_REDIRECTS: usize = 5;
/// Délai pour recevoir les en-têtes, puis entre deux morceaux du corps.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const MT_DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

const LAYER_TYPES: [&str; 4] = [
    "application/vnd.oci.image.layer.v1.tar+gzip",
    "application/vnd.oci.image.layer.v1.tar",
    "application/vnd.docker.image.rootfs.diff.tar.gzip",
    "application/vnd.docker.image.rootfs.diff.tar",
];

/// Client de registres OCI.
#[derive(Debug, Clone)]
pub struct Puller {
    client: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
    endpoints: HashMap<String, String>,
}

impl Puller {
    /// Client HTTPS avec les autorités de certification du système.
    pub fn new() -> Result<Self, ImageError> {
        // `ring` plutôt qu'`aws-lc-rs` : Rust pur (cible musl sans cmake) et
        // licences sans ambiguïté. rustls 0.23.48 le marque obsolète faute
        // d'échange de clés post-quantique ; acceptable pour tirer des
        // images vérifiées par empreinte. À revoir quand rustls 0.24 sort.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(|e| ImageError::Registry {
                registry: "*".into(),
                message: format!(
                    "aucune autorité de certification système ({e}) : installez ca-certificates"
                ),
            })?
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build(https);
        Ok(Self {
            client,
            endpoints: HashMap::new(),
        })
    }

    /// Fait joindre `registry` à l'adresse `base` (miroir). HTTP en clair
    /// n'est accepté que vers la boucle locale.
    pub fn with_endpoint(mut self, registry: &str, base: &str) -> Result<Self, ImageError> {
        let uri: Uri = base.parse().map_err(|_| ImageError::Registry {
            registry: registry.into(),
            message: format!("adresse invalide : {base}"),
        })?;
        check_scheme(registry, &uri)?;
        self.endpoints.insert(
            registry.to_ascii_lowercase(),
            base.trim_end_matches('/').to_string(),
        );
        Ok(self)
    }

    /// Une requête, redirections non suivies.
    async fn plain(&self, url: &Uri) -> Result<hyper::Response<Incoming>, String> {
        check_scheme("", url)
            .map_err(|_| format!("{url} : seul HTTPS est accepté (HTTP vers 127.0.0.1)"))?;
        let req = Request::get(url.clone())
            .header(header::USER_AGENT, "ruche")
            .body(Empty::new())
            .map_err(|e| e.to_string())?;
        tokio::time::timeout(IO_TIMEOUT, self.client.request(req))
            .await
            .map_err(|_| format!("{url} : délai dépassé"))?
            .map_err(|e| format!("{url} : {e}"))
    }

    /// Où `url` renvoie, sans y aller.
    pub async fn location(&self, url: &str) -> Result<String, String> {
        let uri = url
            .parse()
            .map_err(|_| format!("adresse invalide : {url}"))?;
        let r = self.plain(&uri).await?;
        let to = r.headers().get(header::LOCATION);
        match to.and_then(|v| v.to_str().ok()) {
            Some(to) if r.status().is_redirection() => Ok(to.to_owned()),
            _ => Err(format!("{url} : redirection attendue, reçu {}", r.status())),
        }
    }

    /// Le fichier à cette adresse, d'au plus `max` octets.
    pub async fn file(&self, url: &str, max: usize) -> Result<Vec<u8>, String> {
        let mut uri: Uri = url
            .parse()
            .map_err(|_| format!("adresse invalide : {url}"))?;
        for _ in 0..=MAX_REDIRECTS {
            let r = self.plain(&uri).await?;
            if r.status().is_redirection() {
                let to = r.headers().get(header::LOCATION);
                uri = to
                    .and_then(|v| v.to_str().ok())
                    .and_then(|to| resolve(&uri, to))
                    .ok_or_else(|| format!("{url} : redirection invalide"))?;
                continue;
            }
            if !r.status().is_success() {
                return Err(format!("{url} : réponse {}", r.status()));
            }
            let mut body = r.into_body();
            let mut out = Vec::new();
            while let Some(frame) = tokio::time::timeout(IO_TIMEOUT, body.frame())
                .await
                .map_err(|_| format!("{url} : délai dépassé"))?
            {
                let frame = frame.map_err(|e| format!("{url} : {e}"))?;
                if let Ok(data) = frame.into_data() {
                    if out.len() + data.len() > max {
                        return Err(format!("{url} : fichier trop gros"));
                    }
                    out.extend_from_slice(&data);
                }
            }
            return Ok(out);
        }
        Err(format!("{url} : trop de redirections"))
    }

    fn session<'a>(&'a self, image: &'a ImageRef) -> Session<'a> {
        self.depot(&image.registry, &image.repository)
    }

    fn depot<'a>(&'a self, registry: &'a str, repository: &'a str) -> Session<'a> {
        Session {
            puller: self,
            registry,
            repository,
            base: self.base(registry),
            token: None,
        }
    }

    fn base(&self, registry: &str) -> String {
        if let Some(b) = self.endpoints.get(&registry.to_ascii_lowercase()) {
            return b.clone();
        }
        match registry {
            "docker.io" | "index.docker.io" => "https://registry-1.docker.io".into(),
            r => format!("https://{r}"),
        }
    }
}

fn check_scheme(registry: &str, uri: &Uri) -> Result<(), ImageError> {
    let loopback = matches!(
        uri.host(),
        Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
    );
    match uri.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if loopback => Ok(()),
        _ => Err(ImageError::Registry {
            registry: registry.into(),
            message: format!(
                "{uri} : seul HTTPS est accepté (HTTP en clair uniquement vers 127.0.0.1)"
            ),
        }),
    }
}

/// Session de tirage : un registre, un dépôt, un jeton éventuel.
struct Session<'a> {
    puller: &'a Puller,
    registry: &'a str,
    repository: &'a str,
    base: String,
    token: Option<String>,
}

impl Session<'_> {
    fn err(&self, message: impl Into<String>) -> ImageError {
        ImageError::Registry {
            registry: self.registry.into(),
            message: message.into(),
        }
    }

    /// GET avec jeton anonyme si demandé et suivi des redirections.
    async fn get(
        &mut self,
        path: &str,
        accept: &[&str],
    ) -> Result<hyper::Response<Incoming>, ImageError> {
        let mut url: Uri = format!("{}/v2/{}/{}", self.base, self.repository, path)
            .parse()
            .map_err(|_| self.err(format!("chemin invalide : {path}")))?;
        let origin = url.authority().cloned();
        let mut authenticated = false;
        let mut redirects = 0;
        loop {
            let mut req = Request::get(url.clone()).header(header::USER_AGENT, "ruche");
            if !accept.is_empty() {
                req = req.header(header::ACCEPT, accept.join(", "));
            }
            // Le jeton ne part jamais vers un autre hôte (CDN).
            if let Some(t) = &self.token
                && url.authority() == origin.as_ref()
            {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            let req = req
                .body(Empty::new())
                .map_err(|e| self.err(e.to_string()))?;
            let resp = tokio::time::timeout(IO_TIMEOUT, self.puller.client.request(req))
                .await
                .map_err(|_| self.err(format!("délai dépassé pour {url}")))?
                .map_err(|e| self.err(format!("{url} : {e}")))?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            if status == http::StatusCode::UNAUTHORIZED && !authenticated {
                let challenge = resp
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
                    .ok_or_else(|| self.err("401 sans défi d'authentification"))?;
                self.token = Some(self.fetch_token(&challenge).await?);
                authenticated = true;
                continue;
            }
            if status.is_redirection() {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(self.err("trop de redirections"));
                }
                let loc = resp
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| self.err("redirection sans Location"))?;
                url = resolve(&url, loc)
                    .ok_or_else(|| self.err(format!("redirection invalide : {loc}")))?;
                check_scheme(self.registry, &url)?;
                continue;
            }
            return Err(match status {
                http::StatusCode::UNAUTHORIZED | http::StatusCode::FORBIDDEN => {
                    self.err(format!("accès refusé ({status}) à {}", self.repository))
                }
                http::StatusCode::NOT_FOUND => {
                    self.err(format!("{path} introuvable dans {}", self.repository))
                }
                s => self.err(format!("réponse {s} pour {path}")),
            });
        }
    }

    async fn fetch_token(&self, challenge: &str) -> Result<String, ImageError> {
        let params = parse_challenge(challenge)
            .ok_or_else(|| self.err(format!("défi non pris en charge : {challenge}")))?;
        let realm = params
            .get("realm")
            .ok_or_else(|| self.err("défi sans realm"))?;
        let mut url = realm.clone();
        let mut sep = if url.contains('?') { '&' } else { '?' };
        for k in ["service", "scope"] {
            if let Some(v) = params.get(k) {
                url.push(sep);
                url.push_str(k);
                url.push('=');
                url.push_str(&encode_query(v));
                sep = '&';
            }
        }
        let uri: Uri = url
            .parse()
            .map_err(|_| self.err(format!("realm invalide : {realm}")))?;
        check_scheme(self.registry, &uri)?;
        let req = Request::get(uri)
            .header(header::USER_AGENT, "ruche")
            .body(Empty::new())
            .map_err(|e| self.err(e.to_string()))?;
        let resp = tokio::time::timeout(IO_TIMEOUT, self.puller.client.request(req))
            .await
            .map_err(|_| self.err("délai dépassé pour le jeton"))?
            .map_err(|e| self.err(format!("jeton : {e}")))?;
        if !resp.status().is_success() {
            return Err(self.err(format!("jeton refusé ({})", resp.status())));
        }
        let body = read_small(resp, "jeton").await?;
        #[derive(Deserialize)]
        struct Tok {
            token: Option<String>,
            access_token: Option<String>,
        }
        let t: Tok = serde_json::from_slice(&body)
            .map_err(|e| self.err(format!("jeton illisible : {e}")))?;
        t.token
            .or(t.access_token)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| self.err("jeton vide"))
    }

    /// Manifeste ou index, vérifié contre son empreinte.
    async fn fetch_manifest(
        &mut self,
        digest: &str,
    ) -> Result<(Vec<u8>, Option<String>), ImageError> {
        let (body, ct) = self.fetch_named(digest).await?;
        verify(digest, &body, &format!("manifeste {digest}"))?;
        Ok((body, ct))
    }

    /// Manifeste ou index sous ce nom : une étiquette n'en garantit rien.
    async fn fetch_named(&mut self, nom: &str) -> Result<(Vec<u8>, Option<String>), ImageError> {
        let resp = self
            .get(
                &format!("manifests/{nom}"),
                &[
                    MT_OCI_MANIFEST,
                    MT_OCI_INDEX,
                    MT_DOCKER_MANIFEST,
                    MT_DOCKER_LIST,
                ],
            )
            .await?;
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok((read_small(resp, "manifeste").await?, ct))
    }

    async fn fetch_small_blob(&mut self, digest: &str, what: &str) -> Result<Vec<u8>, ImageError> {
        let resp = self.get(&format!("blobs/{digest}"), &[]).await?;
        let body = read_small(resp, what).await?;
        verify(digest, &body, what)?;
        Ok(body)
    }

    /// Télécharge un blob dans `dest` en calculant son empreinte au fil de l'eau.
    async fn fetch_blob_to(
        &mut self,
        digest: &str,
        size: u64,
        dest: &Path,
        borne: Option<&Borne>,
    ) -> Result<(), ImageError> {
        let resp = self.get(&format!("blobs/{digest}"), &[]).await?;
        let mut body = resp.into_body();
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| ImageError::io(dest, e))?;
        let mut hasher = Sha256::new();
        let (mut total, mut controle) = (0u64, PAS);
        loop {
            let frame = tokio::time::timeout(IO_TIMEOUT, body.frame())
                .await
                .map_err(|_| {
                    self.err(format!(
                        "délai dépassé pendant le téléchargement de {digest}"
                    ))
                })?;
            let Some(frame) = frame else { break };
            let frame = frame.map_err(|e| self.err(format!("{digest} : {e}")))?;
            if let Ok(data) = frame.into_data() {
                total += data.len() as u64;
                if total > size {
                    return Err(ImageError::TooLarge {
                        what: format!("couche {digest}"),
                        limit: size,
                    });
                }
                // Un autre tirage a pu passer le premier contrôle avec celui-ci.
                if total >= controle {
                    controle = total + PAS;
                    if borne.is_some_and(|b| b.libre() == Some(0)) {
                        return Err(ImageError::NoRoom {
                            image: String::new(),
                            besoin: size,
                            libre: 0,
                        });
                    }
                }
                hasher.update(&data);
                file.write_all(&data)
                    .await
                    .map_err(|e| ImageError::io(dest, e))?;
            }
        }
        file.sync_all().await.map_err(|e| ImageError::io(dest, e))?;
        let actual = format!("sha256:{}", hex::encode(hasher.finalize()));
        if actual != digest {
            return Err(ImageError::DigestMismatch {
                what: format!("couche de {}", self.repository),
                expected: digest.into(),
                actual,
            });
        }
        Ok(())
    }
}

fn verify(expected: &str, data: &[u8], what: &str) -> Result<(), ImageError> {
    let actual = format!("sha256:{}", hex::encode(Sha256::digest(data)));
    if actual == expected {
        Ok(())
    } else {
        Err(ImageError::DigestMismatch {
            what: what.into(),
            expected: expected.into(),
            actual,
        })
    }
}

async fn read_small(resp: hyper::Response<Incoming>, what: &str) -> Result<Vec<u8>, ImageError> {
    let limited = http_body_util::Limited::new(resp.into_body(), MAX_SMALL as usize);
    let collected = tokio::time::timeout(IO_TIMEOUT, limited.collect())
        .await
        .map_err(|_| ImageError::Registry {
            registry: "*".into(),
            message: format!("délai dépassé pour {what}"),
        })?
        .map_err(|_| ImageError::TooLarge {
            what: what.into(),
            limit: MAX_SMALL,
        })?;
    Ok(collected.to_bytes().to_vec())
}

fn resolve(base: &Uri, location: &str) -> Option<Uri> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.parse().ok();
    }
    if location.starts_with('/') {
        let s = format!("{}://{}{}", base.scheme_str()?, base.authority()?, location);
        return s.parse().ok();
    }
    None
}

fn parse_challenge(h: &str) -> Option<HashMap<String, String>> {
    let rest = h
        .strip_prefix("Bearer ")
        .or_else(|| h.strip_prefix("bearer "))?;
    let mut out = HashMap::new();
    let mut s = rest.trim();
    while !s.is_empty() {
        let (k, after) = s.split_once('=')?;
        let after = after.trim_start();
        let (v, tail) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], &q[end + 1..])
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        out.insert(k.trim().to_ascii_lowercase(), v.to_string());
        s = tail.trim_start().trim_start_matches(',').trim_start();
    }
    Some(out)
}

fn encode_query(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~:/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    #[serde(default)]
    media_type: String,
    digest: String,
    size: u64,
    #[serde(default)]
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    #[serde(default)]
    media_type: Option<String>,
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Vec<Descriptor>,
    #[serde(default)]
    manifests: Vec<Descriptor>,
}

fn current_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// Début d'une permission sur les images locales d'un namespace.
const LOCAL_OF: &str = "local/";

/// Registre permis et image référencée par empreinte.
fn check_registry(registry: &str, allowed: &[String]) -> Result<(), ImageError> {
    if !registry_allowed(registry, allowed) {
        let shown = allowed.iter().map(String::as_str);
        let shown: Vec<&str> = shown.filter(|a| !a.starts_with(LOCAL_OF)).collect();
        let list = match shown.is_empty() {
            true => "aucun".to_string(),
            false => shown.join(", "),
        };
        return Err(ImageError::RegistryNotAllowed {
            registry: registry.to_owned(),
            allowed: list,
        });
    }
    Ok(())
}

fn check_reference(image: &ImageRef, allowed: &[String]) -> Result<(), ImageError> {
    check_registry(&image.registry, allowed)?;
    if digest_hex(&image.digest).is_none() {
        return Err(ImageError::InvalidReference(format!(
            "{} : empreinte sha256 attendue",
            image.reference
        )));
    }
    Ok(())
}

/// Image faite sur ce nœud. `allowed` contient `local/<namespace>`, ou `local`
/// pour l'administrateur, qui les voit toutes.
fn local(
    image: &ImageRef,
    allowed: &[String],
    store: &ImageStore,
) -> Result<RootfsLayers, ImageError> {
    let missing = || ImageError::LocalMissing(image.reference.clone());
    let rec = store.load_record(&image.digest).ok_or_else(missing)?;
    let owners = rec.local.ok_or_else(missing)?;
    let open = |a: &String| match a.strip_prefix(LOCAL) {
        Some("") => true,
        Some(ns) => ns.strip_prefix('/').is_some_and(|ns| owners.contains(ns)),
        None => false,
    };
    if !allowed.iter().any(open) {
        return Err(ImageError::LocalForbidden(image.reference.clone()));
    }
    store.cached(&image.digest).ok_or_else(missing)
}

/// Garantit que l'image est en magasin et renvoie ses couches prêtes à monter.
///
/// L'image doit être référencée par empreinte et venir d'un registre de
/// `allowed` (liste effective du namespace ; vide = rien d'autorisé). Une
/// image déjà complète en magasin ne déclenche aucune requête réseau.
pub async fn ensure(
    image: &ImageRef,
    allowed: &[String],
    store: &ImageStore,
    puller: &Puller,
) -> Result<RootfsLayers, ImageError> {
    let _busy = store.busy();
    if image.registry == LOCAL {
        return local(image, allowed, store);
    }
    check_reference(image, allowed)?;
    let made_here = |r: ImageRecord| r.local.is_some();
    if store.load_record(&image.digest).is_some_and(made_here) {
        return Err(ImageError::LocalForbidden(image.reference.clone()));
    }
    if let Some(r) = store.cached(&image.digest) {
        store.touch(&image.digest);
        return Ok(r);
    }
    let mut s = puller.session(image);

    let (bytes, ct) = s.fetch_manifest(&image.digest).await?;
    let mut manifest_digest = image.digest.clone();
    let mut m: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| s.err(format!("manifeste illisible : {e}")))?;
    let media = m.media_type.clone().or(ct).unwrap_or_default();
    if est_un_index(&m, &media) {
        let pick = plateforme(&m, &image.digest)?;
        manifest_digest = pick.digest.clone();
        if digest_hex(&manifest_digest).is_none() {
            return Err(ImageError::Unsupported(format!(
                "empreinte {manifest_digest}"
            )));
        }
        let (inner, _) = s.fetch_manifest(&manifest_digest).await?;
        m = serde_json::from_slice(&inner)
            .map_err(|e| s.err(format!("manifeste illisible : {e}")))?;
        store.write_atomic(&store.blob_path(&manifest_digest).expect("vérifié"), &inner)?;
    }
    store.write_atomic(&store.blob_path(&image.digest).expect("vérifié"), &bytes)?;
    let config = m
        .config
        .ok_or_else(|| s.err("manifeste sans configuration"))?;
    if digest_hex(&config.digest).is_none() {
        return Err(ImageError::Unsupported(format!(
            "empreinte {}",
            config.digest
        )));
    }
    for l in &m.layers {
        if !l.media_type.is_empty() && !LAYER_TYPES.contains(&l.media_type.as_str()) {
            return Err(ImageError::Unsupported(format!(
                "type de couche {}",
                l.media_type
            )));
        }
        if digest_hex(&l.digest).is_none() {
            return Err(ImageError::Unsupported(format!("empreinte {}", l.digest)));
        }
    }

    let cfg_bytes = s.fetch_small_blob(&config.digest, "configuration").await?;
    let cfg = ImageConfig::from_oci_json(&cfg_bytes)
        .map_err(|e| s.err(format!("configuration illisible : {e}")))?;
    store.write_atomic(
        &store.blob_path(&config.digest).expect("vérifié"),
        &cfg_bytes,
    )?;

    poser(&mut s, store, &m.layers)
        .await
        .map_err(|e| e.pour(&image.reference))?;

    let rec = ImageRecord {
        manifest: manifest_digest,
        config: config.digest.clone(),
        layers: m.layers.iter().map(|l| l.digest.clone()).collect(),
        sbom: None,
        local: None,
        faites: vec![],
    };
    store.save_record(&image.digest, &rec)?;
    let lower_dirs = rec
        .layers
        .iter()
        .rev()
        .map(|l| store.layer_path(l).expect("vérifié"))
        .collect();
    Ok(RootfsLayers {
        lower_dirs,
        config: cfg,
    })
}

fn est_un_index(m: &Manifest, media: &str) -> bool {
    media.starts_with(MT_OCI_INDEX)
        || media.starts_with(MT_DOCKER_LIST)
        || (!m.manifests.is_empty() && m.config.is_none())
}

/// La variante d'un index faite pour cette machine.
fn plateforme<'a>(m: &'a Manifest, digest: &str) -> Result<&'a Descriptor, ImageError> {
    let arch = current_arch();
    let pour_ici = |d: &&Descriptor| {
        let p = d.platform.as_ref();
        p.is_some_and(|p| p.os == "linux" && p.architecture == arch)
    };
    m.manifests
        .iter()
        .find(pour_ici)
        .ok_or_else(|| ImageError::NoPlatform {
            digest: digest.to_owned(),
            arch: arch.into(),
        })
}

/// Demande au registre s'il a encore cette image, et pour cette machine, sans la
/// tirer.
pub async fn presente(image: &ImageRef, puller: &Puller) -> Result<(), ImageError> {
    if image.registry == LOCAL {
        return Err(ImageError::LocalMissing(image.reference.clone()));
    }
    let mut s = puller.session(image);
    let (octets, ct) = s.fetch_manifest(&image.digest).await?;
    pour_ici(&s, &octets, ct, &image.digest)
}

/// Ce manifeste convient-il à cette machine ?
fn pour_ici(
    s: &Session<'_>,
    octets: &[u8],
    ct: Option<String>,
    digest: &str,
) -> Result<(), ImageError> {
    let m: Manifest =
        serde_json::from_slice(octets).map_err(|e| s.err(format!("manifeste illisible : {e}")))?;
    let media = m.media_type.clone().or(ct).unwrap_or_default();
    match est_un_index(&m, &media) {
        true => plateforme(&m, digest).map(drop),
        false => Ok(()),
    }
}

/// Image nommée par une étiquette (`docker.io/library/nginx:1.29`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Etiquette {
    /// Nom sans l'étiquette, tel qu'écrit.
    pub nom: String,
    /// Registre (`docker.io` si absent).
    pub registry: String,
    repository: String,
    etiquette: String,
}

impl std::str::FromStr for Etiquette {
    type Err = ImageError;

    fn from_str(s: &str) -> Result<Self, ImageError> {
        let refus = |m: &str| ImageError::InvalidReference(format!("{s} : {m}"));
        if s.contains('@') {
            return Err(refus("cette image a déjà son empreinte"));
        }
        let coupe = s.rsplit_once(':').filter(|(_, e)| !e.contains('/'));
        let (nom, etiquette) = coupe
            .ok_or_else(|| refus("étiquette attendue, par exemple `docker.io/n8nio/n8n:1.99.0`"))?;
        let permis = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        if etiquette.is_empty() || etiquette.len() > 128 || !etiquette.bytes().all(permis) {
            return Err(refus("étiquette impossible"));
        }
        // Les mêmes règles que pour une image déclarée.
        let r: ImageRef = format!("{nom}@sha256:{}", "0".repeat(64))
            .parse()
            .map_err(|_| refus("nom d'image impossible"))?;
        Ok(Etiquette {
            nom: nom.to_owned(),
            registry: r.registry,
            repository: r.repository,
            etiquette: etiquette.to_owned(),
        })
    }
}

/// Référence par empreinte de l'image que cette étiquette désigne en ce moment,
/// sans la tirer. Refuse une image qui n'est pas pour cette machine.
pub async fn empreinte(
    e: &Etiquette,
    allowed: &[String],
    puller: &Puller,
) -> Result<String, ImageError> {
    if e.registry == LOCAL {
        return Err(ImageError::InvalidReference(format!(
            "{} : une image faite ici n'a pas d'étiquette, `ruche harden` a donné sa référence",
            e.nom
        )));
    }
    check_registry(&e.registry, allowed)?;
    let mut s = puller.depot(&e.registry, &e.repository);
    let (octets, ct) = s.fetch_named(&e.etiquette).await?;
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&octets)));
    pour_ici(&s, &octets, ct, &digest)?;
    Ok(format!("{}@{digest}", e.nom))
}

/// Télécharge et pose les couches qui manquent. Si la place vient à manquer,
/// celles de cet envoi repartent.
async fn poser(
    s: &mut Session<'_>,
    store: &ImageStore,
    couches: &[Descriptor],
) -> Result<(), ImageError> {
    let absente = |l: &&Descriptor| !store.layer_path(&l.digest).expect("vérifié").is_dir();
    let absentes: Vec<&Descriptor> = couches.iter().filter(absente).collect();
    let besoin = store.besoin(absentes.iter().map(|l| (l.digest.as_str(), l.size)));
    let libre = {
        // Mesurer des volumes peut prendre du temps.
        let store = store.clone();
        let libre = tokio::task::spawn_blocking(move || store.loger(besoin)).await;
        libre.map_err(|e| ImageError::io("place", std::io::Error::other(e)))??
    };
    let mut posees: Vec<(&str, u64)> = Vec::new();
    for l in absentes {
        // Une même couche peut être citée deux fois.
        if !absente(&l) {
            continue;
        }
        let blob = tempfile_in(&store.tmp_dir());
        let result = async {
            store.loger(l.size)?;
            s.fetch_blob_to(&l.digest, l.size, &blob, Some(store.borne()))
                .await?;
            let (store, b, d) = (store.clone(), blob.clone(), l.digest.clone());
            tokio::task::spawn_blocking(move || store.install_layer(&b, &d))
                .await
                .map_err(|e| ImageError::io(&blob, std::io::Error::other(e)))?
        }
        .await;
        let _ = std::fs::remove_file(&blob);
        match result {
            Ok(deplie) => posees.push((&l.digest, deplie)),
            Err(ImageError::NoRoom {
                image: nom, besoin, ..
            }) => {
                store.retirer(&posees);
                let avant = posees.iter().map(|(_, n)| *n);
                let besoin = avant.fold(besoin, u64::saturating_add);
                return Err(ImageError::NoRoom {
                    image: nom,
                    besoin,
                    // Un autre tirage a pu en prendre une partie entre-temps.
                    libre: libre.min(besoin),
                });
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Faits de chaque couche, dans l'ordre de [`RootfsLayers::lower_dirs`].
///
/// Une couche tirée par une version de Ruche qui ne les relevait pas est
/// retéléchargée pour être lue, sans toucher au dossier déjà extrait : un
/// service peut être en train de s'en servir.
pub async fn ensure_facts(
    image: &ImageRef,
    allowed: &[String],
    store: &ImageStore,
    puller: &Puller,
) -> Result<Vec<LayerFacts>, ImageError> {
    let _busy = store.busy();
    let layers = ensure(image, allowed, store, puller).await?;
    let missing =
        |what: &str| ImageError::InvalidReference(format!("{} : {what}", image.reference));
    let rec = store
        .load_record(&image.digest)
        .ok_or_else(|| missing("enregistrement absent du magasin"))?;
    let origin = origine(&rec, &layers.config);
    let mut s = puller.session(origin.as_ref().unwrap_or(image));
    let mut out = Vec::with_capacity(rec.layers.len());
    for digest in rec.layers.iter().rev() {
        if let Some(f) = store.load_facts(digest) {
            out.push(f);
            continue;
        }
        if let Some(kept) = store.blob_path(digest).filter(|p| p.is_file()) {
            let d = digest.clone();
            let f = tokio::task::spawn_blocking(move || scan_layer(&kept, &d))
                .await
                .map_err(|e| missing(&e.to_string()))??;
            store.save_facts(digest, &f)?;
            out.push(f);
            continue;
        }
        let sizes = tailles(store, &rec)?;
        let size = sizes.get(digest);
        let size = *size.ok_or_else(|| missing("couche hors du manifeste"))?;
        let blob = tempfile_in(&store.tmp_dir());
        let result = async {
            // Image déjà acceptée : elle ne prend cette place qu'un instant.
            s.fetch_blob_to(digest, size, &blob, None).await?;
            let (b, d) = (blob.clone(), digest.clone());
            tokio::task::spawn_blocking(move || scan_layer(&b, &d))
                .await
                .map_err(|e| ImageError::io(&blob, std::io::Error::other(e)))?
        }
        .await;
        let _ = std::fs::remove_file(&blob);
        let f = result?;
        store.save_facts(digest, &f)?;
        out.push(f);
    }
    Ok(out)
}

/// Image d'où viennent les couches du dessous d'une image faite ici.
fn origine(rec: &ImageRecord, config: &ImageConfig) -> Option<ImageRef> {
    let source = config.labels.get(LABEL_SOURCE);
    source
        .filter(|_| rec.local.is_some())
        .and_then(|s| s.parse().ok())
}

/// Taille de l'archive de chaque couche, d'après le manifeste en magasin.
fn tailles(store: &ImageStore, rec: &ImageRecord) -> Result<HashMap<String, u64>, ImageError> {
    let absent = || ImageError::InvalidReference(rec.manifest.clone());
    let path = store.blob_path(&rec.manifest).ok_or_else(absent)?;
    let bytes = std::fs::read(&path).map_err(|e| ImageError::io(&path, e))?;
    let m: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| ImageError::io(&path, e.into()))?;
    Ok(m.layers.into_iter().map(|l| (l.digest, l.size)).collect())
}

/// Garde en magasin l'archive des couches que cette image a d'un registre, tirées de
/// nouveau si besoin : `ensure` n'en garde que le contenu, d'où elles ne se refont
/// pas. À faire avant [`crate::harden`], pour que l'image obtenue se copie entière.
///
/// Elles restent tant qu'une image du magasin a ces couches.
pub async fn garder_archives(
    image: &ImageRef,
    allowed: &[String],
    store: &ImageStore,
    puller: &Puller,
) -> Result<(), ImageError> {
    let _busy = store.busy();
    let layers = ensure(image, allowed, store, puller).await?;
    let rec = store
        .load_record(&image.digest)
        .ok_or_else(|| ImageError::InvalidReference(image.reference.clone()))?;
    let origin = origine(&rec, &layers.config);
    tirer_archives(&rec, origin.as_ref().unwrap_or(image), store, puller).await
}

/// Vrai si l'archive gardée est encore celle de `digest`. Sa taille ne suffit pas : un
/// disque abîmé ne la change pas.
async fn intacte(kept: &Path, size: u64, digest: &str) -> bool {
    if !std::fs::metadata(kept).is_ok_and(|m| m.len() == size) {
        return false;
    }
    let (kept, digest) = (kept.to_owned(), digest.to_owned());
    let lire = move || {
        let mut somme = Sha256::new();
        std::io::copy(&mut std::fs::File::open(kept)?, &mut somme)?;
        Ok::<_, std::io::Error>(format!("sha256:{}", hex::encode(somme.finalize())) == digest)
    };
    matches!(tokio::task::spawn_blocking(lire).await, Ok(Ok(true)))
}

/// Tire de `origin` les archives qui manquent ou sont abîmées, sauf celles des couches faites ici.
pub(crate) async fn tirer_archives(
    rec: &ImageRecord,
    origin: &ImageRef,
    store: &ImageStore,
    puller: &Puller,
) -> Result<(), ImageError> {
    let sizes = tailles(store, rec)?;
    let config = store.blob_path(&rec.config);
    let config = config.and_then(|p| std::fs::read(p).ok());
    let config = serde_json::from_slice(&config.unwrap_or_default()).unwrap_or_default();
    let faites = rec.faites_ici(&config);
    let mut s = puller.session(origin);
    for (digest, size) in &sizes {
        let absent = || ImageError::InvalidReference(digest.clone());
        let kept = store.blob_path(digest).ok_or_else(absent)?;
        if faites.contains(digest) || intacte(&kept, *size, digest).await {
            continue;
        }
        let place = store.loger(*size).map(drop);
        place.map_err(|e| e.pour(&origin.reference))?;
        let tmp = tempfile_in(&store.tmp_dir());
        let result = s
            .fetch_blob_to(digest, *size, &tmp, Some(store.borne()))
            .await;
        let result = result
            .and_then(|()| std::fs::rename(&tmp, &kept).map_err(|e| ImageError::io(&kept, e)));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|e| e.pour(&origin.reference))?;
    }
    Ok(())
}
