//! Registre OCI de test, en mémoire, servi par hyper sur 127.0.0.1.
#![allow(dead_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_config::ImageRef;
use sha2::{Digest, Sha256};

pub const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
pub const CONFIG: &str = "application/vnd.oci.image.config.v1+json";

pub fn sha256(data: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data)))
}

#[derive(Default)]
struct Inner {
    /// empreinte → (type de média, octets servis)
    objects: HashMap<String, (String, Vec<u8>)>,
    /// jeton exigé (None = registre ouvert)
    token: Option<String>,
}

pub struct TestRegistry {
    pub addr: SocketAddr,
    /// Requêtes reçues sur /v2/ (hors jeton).
    pub hits: Arc<AtomicUsize>,
    inner: Arc<Mutex<Inner>>,
}

impl TestRegistry {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(Mutex::new(Inner::default()));
        let (h, i) = (hits.clone(), inner.clone());
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (h, i) = (h.clone(), i.clone());
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        let (h, i) = (h.clone(), i.clone());
                        async move { Ok::<_, Infallible>(handle(req, &h, &i, addr)) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Self { addr, hits, inner }
    }

    pub fn registry(&self) -> String {
        self.addr.to_string()
    }

    pub fn require_token(&self, token: &str) {
        self.inner.lock().unwrap().token = Some(token.to_string());
    }

    /// Fait désigner ce manifeste par une étiquette.
    pub fn tag(&self, name: &str, digest: &str) {
        let mut inner = self.inner.lock().unwrap();
        let o = inner.objects[digest].clone();
        inner.objects.insert(name.into(), o);
    }

    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    /// Sert `served` sous l'empreinte de `declared`.
    pub fn put_raw(&self, media: &str, declared: &[u8], served: Vec<u8>) -> String {
        let d = sha256(declared);
        self.inner
            .lock()
            .unwrap()
            .objects
            .insert(d.clone(), (media.to_string(), served));
        d
    }

    pub fn put(&self, media: &str, data: Vec<u8>) -> String {
        let d = sha256(&data);
        self.inner
            .lock()
            .unwrap()
            .objects
            .insert(d.clone(), (media.to_string(), data));
        d
    }

    pub fn config(&self, cmd: &[&str]) -> (String, usize) {
        let cfg = serde_json::json!({
            "architecture": arch(), "os": "linux",
            "config": {"Cmd": cmd, "Env": ["PATH=/usr/bin"], "WorkingDir": "/srv", "User": "999"},
            "rootfs": {"type": "layers", "diff_ids": []}
        });
        let bytes = serde_json::to_vec(&cfg).unwrap();
        let len = bytes.len();
        (self.put(CONFIG, bytes), len)
    }

    /// Configuration dont la section `config` est donnée telle quelle.
    pub fn raw_config(&self, config: serde_json::Value) -> (String, usize) {
        let cfg = serde_json::json!({
            "architecture": arch(), "os": "linux", "config": config,
            "rootfs": {"type": "layers", "diff_ids": []}
        });
        let bytes = serde_json::to_vec(&cfg).unwrap();
        let len = bytes.len();
        (self.put(CONFIG, bytes), len)
    }

    /// Publie une image ; renvoie l'empreinte du manifeste. `layers` : (empreinte, taille).
    pub fn put_manifest(&self, config: (String, usize), layers: &[(String, usize)]) -> String {
        self.put(MANIFEST, manifest_bytes(config, layers))
    }

    pub fn put_layer(&self, tgz: Vec<u8>) -> (String, usize) {
        let len = tgz.len();
        (self.put(LAYER_GZIP, tgz), len)
    }

    pub fn image(&self, repo: &str, manifest: &str) -> ImageRef {
        ImageRef {
            reference: format!("{}/{repo}@{manifest}", self.registry()),
            registry: self.registry(),
            repository: repo.to_string(),
            digest: manifest.to_string(),
        }
    }
}

pub fn manifest_bytes(config: (String, usize), layers: &[(String, usize)]) -> Vec<u8> {
    let layers: Vec<_> = layers
        .iter()
        .map(|(d, s)| serde_json::json!({"mediaType": LAYER_GZIP, "digest": d, "size": s}))
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2, "mediaType": MANIFEST,
        "config": {"mediaType": CONFIG, "digest": config.0, "size": config.1},
        "layers": layers
    }))
    .unwrap()
}

pub fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn handle(
    req: Request<Incoming>,
    hits: &AtomicUsize,
    inner: &Mutex<Inner>,
    addr: SocketAddr,
) -> Response<Full<Bytes>> {
    let path = req.uri().path().to_string();
    let inner = inner.lock().unwrap();
    if path == "/token" {
        let body = serde_json::json!({"token": inner.token.clone().unwrap_or_default()});
        return Response::new(Full::new(Bytes::from(body.to_string())));
    }
    hits.fetch_add(1, Ordering::SeqCst);
    if let Some(t) = &inner.token {
        let ok = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == format!("Bearer {t}"));
        if !ok {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    "www-authenticate",
                    format!(r#"Bearer realm="http://{addr}/token",service="test",scope="repository:x:pull""#),
                )
                .body(Full::new(Bytes::new()))
                .unwrap();
        }
    }
    let digest = path.rsplit('/').next().unwrap_or_default();
    match inner.objects.get(digest) {
        Some((media, data)) => Response::builder()
            .header("content-type", media.as_str())
            .body(Full::new(Bytes::from(data.clone())))
            .unwrap(),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::new()))
            .unwrap(),
    }
}

/// Entrée d'une couche de test.
pub enum E<'a> {
    File(&'a str, &'a [u8]),
    /// Fichier exécutable (0755).
    Exec(&'a str, &'a [u8]),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    /// Fichier au mode donné.
    Mode(&'a str, u32, &'a [u8]),
    /// Dossier au mode donné.
    DirMode(&'a str, u32),
    /// Fichier au propriétaire donné.
    Owned(&'a str, u32, &'a [u8]),
    /// Dossier au propriétaire donné (0700).
    OwnedDir(&'a str, u32),
    /// Tube nommé, ignoré à l'extraction.
    Fifo(&'a str),
    /// Fichier ouvert à tous, au nom qui n'est pas de l'UTF-8.
    Latin(&'a [u8]),
    /// Fichier portant des capacités (`security.capability`).
    Caps(&'a str, &'a [u8]),
    /// Lien physique.
    Hard(&'a str, &'a str),
    /// Fichier daté.
    Dated(&'a str, u64, &'a [u8]),
    /// Chemin écrit tel quel dans l'en-tête, sans validation du crate tar.
    RawFile(&'a str, &'a [u8]),
}

pub fn layer(entries: &[E]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut b = tar::Builder::new(gz);
    for e in entries {
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        match e {
            E::File(p, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::Exec(p, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(0o755);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::Dir(p) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o755);
                h.set_size(0);
                b.append_data(&mut h, p, std::io::empty()).unwrap();
            }
            E::Symlink(p, target) => {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                b.append_link(&mut h, p, target).unwrap();
            }
            E::Mode(p, mode, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(*mode);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::DirMode(p, mode) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(*mode);
                h.set_size(0);
                b.append_data(&mut h, p, std::io::empty()).unwrap();
            }
            E::Owned(p, uid, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_uid(u64::from(*uid));
                h.set_gid(u64::from(*uid));
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::OwnedDir(p, uid) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o700);
                h.set_uid(u64::from(*uid));
                h.set_gid(u64::from(*uid));
                h.set_size(0);
                b.append_data(&mut h, p, std::io::empty()).unwrap();
            }
            E::Fifo(p) => {
                h.set_entry_type(tar::EntryType::Fifo);
                h.set_mode(0o600);
                h.set_size(0);
                b.append_data(&mut h, p, std::io::empty()).unwrap();
            }
            E::Latin(p) => {
                use std::os::unix::ffi::OsStrExt;
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(0o666);
                h.set_size(0);
                let name = std::ffi::OsStr::from_bytes(p);
                b.append_data(&mut h, name, std::io::empty()).unwrap();
            }
            E::Caps(p, data) => {
                b.append_pax_extensions([(
                    "SCHILY.xattr.security.capability",
                    &b"\x01\0\0\x02"[..],
                )])
                .unwrap();
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(0o755);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::Hard(p, target) => {
                h.set_entry_type(tar::EntryType::Link);
                h.set_size(0);
                b.append_link(&mut h, p, target).unwrap();
            }
            E::Dated(p, t, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mtime(*t);
                h.set_size(data.len() as u64);
                b.append_data(&mut h, p, *data).unwrap();
            }
            E::RawFile(p, data) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_size(data.len() as u64);
                let name = &mut h.as_old_mut().name;
                name[..p.len()].copy_from_slice(p.as_bytes());
                h.set_cksum();
                b.append(&h, *data).unwrap();
            }
        }
    }
    b.into_inner().unwrap().finish().unwrap()
}

/// Nettoie sans délai, après le premier passage qui ne fait que noter.
pub fn sweep(store: &ruche_image::ImageStore, keep: &[&str]) -> ruche_image::Swept {
    let k = ruche_image::Keep {
        services: keep
            .iter()
            .enumerate()
            .map(|(i, d)| (format!("s{i}"), (*d).to_owned()))
            .collect(),
        ..Default::default()
    };
    match store.gc(&k).unwrap().unwrap() {
        s if s == Default::default() => store.gc(&k).unwrap().unwrap(),
        s => s,
    }
}
