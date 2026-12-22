use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_audit::{AuditEntry, Outcome};
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Kind, Object, ObjectKey, SecretSource, Severity, SourceMap, load};
use ruche_core::{Name, NamespacePath};
use ruche_state::{Applied, Command, Event, NamespaceFilter, StateNode};
use serde_json::{Value, json};
use tokio::net::UnixListener;

use crate::audit::{Trail, TrailError, unavailable};

pub(crate) type Body = UnsyncBoxBody<Bytes, Infallible>;

/// Ruche est verrouillée : la clé maître n'a pas été reconstituée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Locked;

/// Chiffrement des secrets avant leur entrée dans l'état.
pub trait Sealer: Send + Sync {
    /// Chiffre `plaintext` pour l'objet `key`.
    fn seal(&self, key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked>;
    /// Vrai tant que la clé maître est absente.
    fn is_locked(&self) -> bool;
    /// Prépare (et enregistre dans l'état) la clé du namespace avant un
    /// premier `seal`. Par défaut : rien à faire.
    fn prepare<'a>(
        &'a self,
        _ns: &'a NamespacePath,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Locked>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
    /// Déverrouille avec des parts de la clé maître (texte, une par ligne).
    fn unlock(&self, _shares: &[String]) -> Result<(), String> {
        Err("déverrouillage non pris en charge par ce serveur".into())
    }
}

/// Associe (uid, gid) de l'appelant à une identité Ruche.
pub type Resolver = Arc<dyn Fn(u32, u32) -> Identity + Send + Sync>;

/// Contrôles qui dépendent de l'état (portes, envols) ; vide = accepté.
pub type Validator =
    Arc<dyn Fn(&ruche_state::Store, &Object) -> Vec<ruche_config::Diagnostic> + Send + Sync>;

/// Ce dont l'API a besoin.
#[derive(Clone)]
pub struct ApiContext {
    /// État.
    pub state: Arc<StateNode>,
    /// Journal d'audit.
    pub audit: Arc<dyn Trail>,
    /// Chiffrement des secrets.
    pub sealer: Arc<dyn Sealer>,
    /// Identification des appelants.
    pub resolve: Resolver,
    /// Contrôles dépendant de l'état.
    pub validate: Validator,
}

impl std::fmt::Debug for ApiContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiContext").finish_non_exhaustive()
    }
}

/// Sert l'API sur `listener` jusqu'à l'arrêt du processus.
pub async fn serve(listener: UnixListener, ctx: ApiContext) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let cred = stream.peer_cred()?;
        let identity = Arc::new((ctx.resolve)(cred.uid(), cred.gid()));
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| {
                let ctx = ctx.clone();
                let id = identity.clone();
                async move { Ok::<_, Infallible>(route(&ctx, &id, req).await) }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        });
    }
}

pub(crate) fn json_body(status: StatusCode, v: Value) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::from(v.to_string())).boxed_unsync());
    *r.status_mut() = status;
    r.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("application/json"),
    );
    r
}

pub(crate) fn coded(
    status: StatusCode,
    code: &str,
    msg: impl Into<String>,
    help: Option<&str>,
) -> Response<Body> {
    let mut v = json!({ "code": code, "erreur": msg.into() });
    if let Some(h) = help {
        v["aide"] = json!(h);
    }
    json_body(status, v)
}

pub(crate) fn error(
    status: StatusCode,
    msg: impl Into<String>,
    help: Option<&str>,
) -> Response<Body> {
    let mut v = json!({ "erreur": msg.into() });
    if let Some(h) = help {
        v["aide"] = json!(h);
    }
    json_body(status, v)
}

async fn record(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    target: &str,
    outcome: Outcome,
) -> Result<u64, TrailError> {
    ctx.audit
        .record(AuditEntry {
            at: std::time::SystemTime::now(),
            actor: id.name.clone(),
            action: action.to_owned(),
            target: target.to_owned(),
            outcome,
            details: None,
        })
        .await
}

/// Un refus reste un refus même si l'audit est en panne : on note au mieux.
async fn note(ctx: &ApiContext, id: &Identity, action: &str, target: &str, outcome: Outcome) {
    if let Err(e) = record(ctx, id, action, target, outcome).await {
        eprintln!("ruche : {e} ({action} {target}, {})", id.name);
    }
}

fn diag_json(d: &ruche_config::Diagnostic, map: &SourceMap) -> Value {
    json!({
        "code": d.code,
        "gravite": if d.severity == Severity::Error { "erreur" } else { "avertissement" },
        "message": d.message,
        "fichier": d.file.display().to_string(),
        "ligne": d.line,
        "colonne": d.column,
        "rendu": d.render(map),
    })
}

fn object_json(key: &ObjectKey, revision: u64, o: &Object) -> Value {
    let mut v = serde_json::to_value(o).unwrap_or(Value::Null);
    if let Some(s) = v.get_mut("Secret") {
        s["source"] = json!("***");
    }
    json!({ "key": key.to_string(), "revision": revision, "objet": v })
}

async fn route(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    let path = req.uri().path().to_owned();
    let query = req.uri().query().unwrap_or("").to_owned();
    let Some(rest) = path.strip_prefix("/v1/") else {
        return error(
            StatusCode::NOT_FOUND,
            format!("chemin inconnu `{path}`"),
            Some("versions d'API servies : /v1/"),
        );
    };
    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    match (req.method().clone(), segs.as_slice()) {
        (Method::GET, ["status"]) => json_body(
            StatusCode::OK,
            json!({ "revision": ctx.state.read().revision(), "verrouille": ctx.sealer.is_locked() }),
        ),
        (Method::POST, ["apply"]) => apply(ctx, id, req).await,
        (Method::POST, ["unlock"]) => unlock(ctx, id, req).await,
        (Method::GET, ["audit"]) => crate::audit::list(ctx, id, &query).await,
        (Method::GET, ["audit", "verify"]) => crate::audit::verify(ctx, id).await,
        (Method::GET, ["watch"]) => watch(ctx, id),
        (Method::GET, ["objects", kind]) => list(ctx, id, kind, &query),
        (method, ["objects", kind, more @ ..]) if more.len() >= 2 => {
            let (name, ns) = more
                .split_last()
                .map(|(n, ns)| (*n, ns.join("/")))
                .unwrap_or_default();
            let Some(key) = parse_key(kind, &ns, name) else {
                return error(
                    StatusCode::BAD_REQUEST,
                    "type, namespace ou nom invalide",
                    None,
                );
            };
            match method {
                Method::GET => get(ctx, id, &key),
                Method::DELETE => delete(ctx, id, &key).await,
                _ => error(StatusCode::METHOD_NOT_ALLOWED, "méthode non permise", None),
            }
        }
        _ => error(
            StatusCode::NOT_FOUND,
            format!("chemin inconnu `{path}`"),
            Some(
                "chemins : /v1/status, /v1/apply, /v1/objects/<type>[/<namespace>/<nom>], /v1/watch, /v1/audit[/verify]",
            ),
        ),
    }
}

fn parse_key(kind: &str, ns: &str, name: &str) -> Option<ObjectKey> {
    Some(ObjectKey {
        kind: Kind::parse(kind)?,
        namespace: ns.parse::<NamespacePath>().ok()?,
        name: name.parse::<Name>().ok()?,
    })
}

fn verb_check(id: &Identity, verb: Verb, key: &ObjectKey) -> Result<(), String> {
    match authorize(id, verb, key.kind, &key.namespace) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => Err(r),
    }
}

fn random_text(len: u16) -> Result<String, Locked> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let mut bytes = vec![0u8; usize::from(len)];
    getrandom::fill(&mut bytes).map_err(|_| Locked)?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char)
        .collect())
}

async fn apply(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    let file = req
        .headers()
        .get("x-ruche-file")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<entrée>")
        .to_owned();
    let Ok(body) = req.into_body().collect().await else {
        return error(StatusCode::BAD_REQUEST, "corps illisible", None);
    };
    let Ok(source) = String::from_utf8(body.to_bytes().to_vec()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "le fichier n'est pas en UTF-8",
            None,
        );
    };
    let map = SourceMap::new(Path::new(&file), &source);
    let loaded = match load(Path::new(&file), &source) {
        Ok(l) => l,
        Err(diags) => {
            let list: Vec<Value> = diags.iter().map(|d| diag_json(d, &map)).collect();
            return json_body(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "erreur": format!("{file} refusé"), "diagnostics": list }),
            );
        }
    };
    let warnings: Vec<Value> = loaded.warnings.iter().map(|d| diag_json(d, &map)).collect();
    let mut object = loaded.object;
    let key = object.key();
    let target = key.to_string();

    let mut check = verb_check(id, Verb::Write, &key);
    if check.is_ok()
        && let Object::Service(s) = &object
        && s.export
    {
        check = verb_check(id, Verb::Export, &key);
    }
    if let Err(reason) = check {
        note(ctx, id, "apply", &target, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, reason, None);
    }

    let refused = (ctx.validate)(&ctx.state.read(), &object);
    if !refused.is_empty() {
        note(ctx, id, "apply", &target, Outcome::Refus).await;
        let list: Vec<Value> = refused
            .into_iter()
            .map(|mut d| {
                d.file = Path::new(&file).to_path_buf();
                diag_json(&d, &map)
            })
            .collect();
        return json_body(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "erreur": format!("{file} refusé"), "diagnostics": list }),
        );
    }

    if let Object::Secret(s) = &mut object {
        s.generated = match s.source {
            SecretSource::Generate(n) => Some(n),
            _ => None,
        };
        s.modified = Some(std::time::SystemTime::now());
        let plain = match &s.source {
            SecretSource::Value(v) => Ok(v.clone()),
            SecretSource::Generate(n) => random_text(*n),
            SecretSource::Sealed { .. } => Ok(String::new()),
        };
        let prepared = ctx.sealer.prepare(&key.namespace).await;
        let sealed = prepared
            .and(plain)
            .and_then(|p| ctx.sealer.seal(&key, p.as_bytes()));
        match sealed {
            Ok(src) => s.source = src,
            Err(Locked) => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Ruche est verrouillé : impossible de chiffrer ce secret",
                    Some("déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez"),
                );
            }
        }
    }

    // L'entrée d'abord : sans trace possible, pas d'action.
    if let Err(e) = record(ctx, id, "apply", &target, Outcome::Ok).await {
        return unavailable(&e);
    }
    match ctx.state.write(Command::Put(Box::new(object))).await {
        Ok(Applied::Put { revision }) => json_body(
            StatusCode::OK,
            json!({ "key": target, "revision": revision, "avertissements": warnings }),
        ),
        Ok(other) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("réponse inattendue : {other:?}"),
            None,
        ),
        Err(e) => {
            note(ctx, id, "apply", &target, Outcome::Erreur).await;
            error(StatusCode::SERVICE_UNAVAILABLE, e.to_string(), None)
        }
    }
}

async fn unlock(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    // Réservé à l'admin plateforme : même droit qu'écrire la politique socle.
    let platform: NamespacePath = match "plateforme".parse() {
        Ok(p) => p,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "namespace plateforme",
                None,
            );
        }
    };
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Policy, &platform) {
        note(ctx, id, "unlock", "plateforme", Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let Ok(body) = req.into_body().collect().await else {
        return error(StatusCode::BAD_REQUEST, "corps illisible", None);
    };
    let text = String::from_utf8_lossy(&body.to_bytes()).into_owned();
    let shares: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    match ctx.sealer.unlock(&shares) {
        Ok(()) => {
            note(ctx, id, "unlock", "plateforme", Outcome::Ok).await;
            json_body(StatusCode::OK, json!({ "verrouille": false }))
        }
        Err(e) => {
            note(ctx, id, "unlock", "plateforme", Outcome::Refus).await;
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                e,
                Some("donnez 2 des 3 parts affichées par `ruche init`, une par ligne"),
            )
        }
    }
}

fn get(ctx: &ApiContext, id: &Identity, key: &ObjectKey) -> Response<Body> {
    if let Err(r) = verb_check(id, Verb::Read, key) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    match ctx.state.read().get(key) {
        Some(v) => json_body(StatusCode::OK, object_json(key, v.revision, &v.value)),
        None => error(StatusCode::NOT_FOUND, format!("`{key}` n'existe pas"), None),
    }
}

fn list(ctx: &ApiContext, id: &Identity, kind: &str, query: &str) -> Response<Body> {
    let Some(kind) = Kind::parse(kind) else {
        let known: Vec<&str> = Kind::ALL.iter().map(|k| k.as_str()).collect();
        return error(
            StatusCode::NOT_FOUND,
            format!("type inconnu `{kind}`"),
            Some(&format!("types : {}", known.join(", "))),
        );
    };
    let ns = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("namespace="))
        .and_then(|n| n.parse::<NamespacePath>().ok());
    let state = ctx.state.read();
    let items: Vec<Value> = state
        .list(kind, ns.as_ref())
        .into_iter()
        .filter_map(|v| {
            let key = v.value.key();
            verb_check(id, Verb::Read, &key)
                .ok()
                .map(|()| object_json(&key, v.revision, &v.value))
        })
        .collect();
    json_body(StatusCode::OK, Value::Array(items))
}

async fn delete(ctx: &ApiContext, id: &Identity, key: &ObjectKey) -> Response<Body> {
    let target = key.to_string();
    if let Err(r) = verb_check(id, Verb::Delete, key) {
        note(ctx, id, "delete", &target, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let absent = || error(StatusCode::NOT_FOUND, format!("`{key}` n'existe pas"), None);
    if ctx.state.read().get(key).is_none() {
        return absent();
    }
    if let Err(e) = record(ctx, id, "delete", &target, Outcome::Ok).await {
        return unavailable(&e);
    }
    match ctx.state.write(Command::Delete(key.clone())).await {
        Ok(Applied::Deleted { revision }) => json_body(
            StatusCode::OK,
            json!({ "key": target, "revision": revision }),
        ),
        Ok(_) => absent(),
        Err(e) => {
            note(ctx, id, "delete", &target, Outcome::Erreur).await;
            error(StatusCode::SERVICE_UNAVAILABLE, e.to_string(), None)
        }
    }
}

fn watch(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    let sub = ctx.state.bus().subscribe(NamespaceFilter::All);
    let id = id.clone();
    let stream = futures::stream::unfold((sub, id), |(mut sub, id)| async move {
        loop {
            let e = sub.recv().await;
            let line = match &e {
                Event::Changed { key, revision } | Event::Deleted { key, revision } => {
                    if verb_check(&id, Verb::Read, key).is_err() {
                        continue;
                    }
                    let ty = if matches!(e, Event::Changed { .. }) {
                        "modifie"
                    } else {
                        "supprime"
                    };
                    json!({ "type": ty, "key": key.to_string(), "revision": revision })
                }
                Event::Resync => json!({ "type": "resync" }),
            };
            let frame = Frame::data(Bytes::from(format!("{line}\n")));
            return Some((Ok::<_, Infallible>(frame), (sub, id)));
        }
    });
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(stream.boxed())));
    r.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("application/x-ndjson"),
    );
    r
}
