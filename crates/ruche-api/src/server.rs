use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ruche_audit::{AuditEntry, Outcome};
use ruche_authz::{Decision, Identity, Verb, authorize, may_grant};
use ruche_config::{
    ConfigSpec, Diagnostic, Kind, Lieu, NamespaceSpec, Object, ObjectKey, SecretSource, SecretSpec,
    ServiceSpec, Severity, SourceMap, TacheSpec, load,
};
use ruche_core::{Name, NamespacePath};
use ruche_state::{Applied, Command, Event, NamespaceFilter, StateNode, Store, ensemble};
use serde_json::{Value, json};
use tokio::net::UnixListener;

use crate::audit::{Trail, TrailError, unavailable};
use crate::rekey::RekeyError;
use crate::sauvegarde::{CleCopieError, MotDePasse};
use crate::session::Mode;

pub(crate) type Body = UnsyncBoxBody<Bytes, Infallible>;

/// Ruche est verrouillée : la clé maître n'a pas été reconstituée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Locked;

/// Survie du déverrouillage à un plantage ou à une mise à jour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct EtatReprise {
    /// La clé est gardée hors de Ruche, en mémoire.
    pub reserve: bool,
    /// Plantages depuis `ruche unlock`.
    pub plantages: u32,
    /// Reprise après le dernier, en secondes Unix.
    pub dernier: u64,
}

/// Chiffrement des secrets avant leur entrée dans l'état.
pub trait Sealer: Send + Sync {
    /// Chiffre `plaintext` pour l'objet `key`.
    fn seal(&self, key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked>;
    /// Vrai tant que la clé maître est absente.
    fn is_locked(&self) -> bool;
    /// Vrai si cette machine n'aura jamais la clé maître.
    fn temoin(&self) -> bool {
        false
    }
    /// Secrets, volumes et certificats que ses services attendent d'une autre
    /// machine : des noms.
    fn manque(&self) -> Vec<String> {
        vec![]
    }
    /// Prépare (et enregistre dans l'état) la clé du namespace avant un
    /// premier `seal`. Par défaut : rien à faire.
    fn prepare<'a>(
        &'a self,
        _ns: &'a NamespacePath,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Locked>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
    /// Scelle une donnée sous une étiquette, avec la clé de `ns`.
    fn seal_label(
        &self,
        _ns: &NamespacePath,
        _label: &str,
        _plain: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        Err(Locked)
    }
    /// Ouvre une donnée scellée par [`Sealer::seal_label`] (même étiquette).
    fn open_label(
        &self,
        _ns: &NamespacePath,
        _label: &str,
        _sealed: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        Err(Locked)
    }
    /// Déverrouille avec des parts de la clé maître (texte, une par ligne).
    fn unlock(&self, _shares: &[String]) -> Result<(), String> {
        Err("déverrouillage non pris en charge par ce serveur".into())
    }
    /// Ce que devient la clé maître si Ruche plante ; `None` : sans objet.
    fn reprise(&self) -> Option<EtatReprise> {
        None
    }
    /// Prépare une clé maître neuve, prouvée par des parts de l'actuelle, et
    /// rend ses parts. Rien ne change avant [`Sealer::rekey_confirm`].
    fn rekey_begin(&self, _shares: &[String]) -> Result<Vec<String>, RekeyError> {
        Err(RekeyError::Locked)
    }
    /// Met en service la clé préparée, prouvée par ses parts. Faux si des
    /// traces de l'ancienne restent à effacer du disque.
    fn rekey_confirm<'a>(
        &'a self,
        _shares: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, RekeyError>> + Send + 'a>>
    {
        Box::pin(async { Err(RekeyError::NotPending) })
    }
    /// Numéro de la machine dont [`Sealer::copy_password`] donnera le mot de
    /// passe : `autre`, ou celle-ci. Vérifie tout, ne crée rien.
    fn copy_machine(
        &self,
        _shares: &[String],
        _autre: Option<&Name>,
    ) -> Result<u64, CleCopieError> {
        Err(CleCopieError::Verrouille)
    }
    /// Mot de passe des copies d'une machine, contre des parts de la clé
    /// maître. La clé de cette machine-ci est créée au besoin.
    fn copy_password<'a>(&'a self, _shares: &'a [String], _machine: u64) -> CopyPassword<'a> {
        Box::pin(async { Err(CleCopieError::Verrouille) })
    }
}

/// Réponse de [`Sealer::copy_password`].
pub type CopyPassword<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<MotDePasse, CleCopieError>> + Send + 'a>,
>;

/// Associe (uid, gid) de l'appelant à une identité Ruche.
pub type Resolver = Arc<dyn Fn(u32, u32) -> Identity + Send + Sync>;

/// Identité de l'appelant, relue à chaque appel.
pub(crate) type Who = Arc<dyn Fn() -> Identity + Send + Sync>;

/// Taille maximale du corps d'une requête.
const BODY_MAX: usize = 1 << 20;

/// Contrôles qui dépendent de l'état (portes, envols) ; vide = accepté.
pub type Validator =
    Arc<dyn Fn(&ruche_state::Store, &Object) -> Vec<ruche_config::Diagnostic> + Send + Sync>;

/// Refus inscrits à l'audit : un par un jusqu'à un plafond, puis comptés.
#[derive(Debug)]
pub struct Refusals {
    max: u32,
    window: Duration,
    /// Par compte : début de la fenêtre, inscrits, comptés.
    seen: Mutex<BTreeMap<String, (Instant, u32, u64)>>,
}

impl Default for Refusals {
    fn default() -> Self {
        Refusals {
            max: 20,
            window: Duration::from_secs(60),
            seen: Mutex::default(),
        }
    }
}

impl Refusals {
    /// `max` refus par compte et par `window`.
    pub fn new(max: u32, window: Duration) -> Arc<Self> {
        Arc::new(Refusals {
            max,
            window,
            seen: Mutex::default(),
        })
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (Instant, u32, u64)>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Vrai si ce refus s'inscrit seul. Sinon il est compté, et le compte
    /// s'inscrit à la fin de la fenêtre : rien ne se perd en silence.
    pub(crate) fn admit(ctx: &ApiContext, id: &Identity) -> bool {
        let me = &ctx.refusals;
        let mut seen = me.seen();
        // À part pour chaque origine : le compte dit d'où il vient.
        let who = match &id.distance {
            Some(d) => format!("{} {} {}", id.name, d.cle, d.adresse),
            None => id.name.clone(),
        };
        let e = seen.entry(who.clone()).or_insert((Instant::now(), 0, 0));
        if e.2 == 0 && e.0.elapsed() >= me.window {
            *e = (Instant::now(), 0, 0);
        }
        if e.1 < me.max {
            e.1 += 1;
            return true;
        }
        e.2 += 1;
        if e.2 == 1 {
            let (ctx, id, end) = (ctx.clone(), id.clone(), e.0 + me.window);
            tokio::spawn(async move {
                tokio::time::sleep_until(end.into()).await;
                let omitted = ctx.refusals.seen().remove(&who).map_or(0, |e| e.2);
                let entry = AuditEntry {
                    at: std::time::SystemTime::now(),
                    actor: id.name.clone(),
                    action: "refus-omis".into(),
                    target: "plateforme".into(),
                    outcome: Outcome::Refus,
                    details: crate::acces::origine(&id, Some(json!({ "omis": omitted }))),
                };
                if let Err(e) = ctx.audit.record(entry).await {
                    ruche_journal::error!("{e} (refus-omis : {omitted})");
                }
            });
        }
        false
    }
}

/// Ce dont l'API a besoin.
#[derive(Clone)]
pub struct ApiContext {
    /// État.
    pub state: Arc<StateNode>,
    /// Journal d'audit.
    pub audit: Arc<dyn Trail>,
    /// Chiffrement des secrets.
    pub sealer: Arc<dyn Sealer>,
    /// Seconds facteurs.
    pub mfa: Arc<crate::mfa::Mfa>,
    /// Codes donnés à distance.
    pub acces: Arc<crate::acces::Acces>,
    /// Clés de traçage.
    pub keys: Arc<crate::debug::TraceKeys>,
    /// Instances et sessions de débogage du nœud.
    pub debugger: Arc<dyn crate::debug::Debugger>,
    /// Services en marche sur ce nœud.
    pub operator: Arc<dyn crate::services::Operator>,
    /// Machines du cluster.
    pub noeuds: Arc<dyn crate::noeud::Noeuds>,
    /// Copies des services.
    pub sauvegardes: Arc<dyn crate::sauvegarde::Sauvegardes>,
    /// Copies demandées, en attente ou en cours.
    pub copies: Arc<crate::sauvegarde::Demandees>,
    /// Disques et leurs mesures.
    pub disques: Arc<dyn crate::disque::Disques>,
    /// Magasin et contrôle des images.
    pub images: Arc<dyn crate::images::Images>,
    /// Dossier du journal du démon.
    pub journal: PathBuf,
    /// Sessions de débogage en cours.
    pub sessions: Arc<crate::session::Sessions>,
    /// Plafond des refus inscrits.
    pub refusals: Arc<Refusals>,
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

/// Connexions ouvertes en même temps, au plus, par compte et en tout.
const PER_UID: u32 = 32;
const TOTAL: u32 = 256;
/// Temps laissé à un poste pour envoyer sa requête.
pub(crate) const HEADERS: Duration = Duration::from_secs(10);
/// Pause quand le système refuse une connexion (plus de descripteurs).
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// Réponse à une connexion de trop, sans même la lire.
const FULL: &str = concat!(
    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\n",
    "connection: close\r\n\r\n",
    r#"{"code":"R1025","erreur":"trop de connexions ouvertes à l'API","aide":"fermez-en, ou réessayez dans quelques secondes"}"#
);

async fn full(mut stream: tokio::net::UnixStream) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut b = [0u8; 1024];
    let _ = stream.read(&mut b).await?;
    stream.write_all(FULL.as_bytes()).await?;
    stream.shutdown().await?;
    while stream.read(&mut b).await? > 0 {}
    Ok(())
}

/// Connexions en cours, par compte.
#[derive(Default)]
struct Seats(Mutex<BTreeMap<u32, u32>>);

struct Seat {
    seats: Arc<Seats>,
    uid: u32,
}

impl Seats {
    fn open(&self) -> std::sync::MutexGuard<'_, BTreeMap<u32, u32>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Le plafond commun ne s'applique pas à root : il doit pouvoir intervenir.
    fn take(self: &Arc<Self>, uid: u32) -> Option<Seat> {
        let mut open = self.open();
        let total: u32 = open.values().sum();
        let mine = open.entry(uid).or_default();
        if *mine >= PER_UID || (uid != 0 && total >= TOTAL) {
            return None;
        }
        *mine += 1;
        Some(Seat {
            seats: self.clone(),
            uid,
        })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut open = self.seats.open();
        if let Some(n) = open.get_mut(&self.uid) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.uid);
            }
        }
    }
}

/// Sert l'API sur `listener` jusqu'à l'arrêt du processus.
pub async fn serve(listener: UnixListener, ctx: ApiContext) -> std::io::Result<()> {
    let seats = Arc::new(Seats::default());
    let polite = Arc::new(tokio::sync::Semaphore::new(PER_UID as usize));
    let mut failing = false;
    loop {
        // Le socket est ouvert à tout le groupe `ruche` : rien de ce que fait
        // un poste ne doit arrêter le démon.
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                if !failing {
                    ruche_journal::error!("connexion à l'API impossible : {e}");
                }
                failing = true;
                tokio::time::sleep(ACCEPT_PAUSE).await;
                continue;
            }
        };
        failing = false;
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        let Some(seat) = seats.take(cred.uid()) else {
            // Répondre avant la requête, ou fermer sans l'avoir lue, perdrait
            // la réponse. Au-delà de
            // quelques refus à la fois, tant pis pour la réponse.
            if let Ok(turn) = polite.clone().try_acquire_owned() {
                tokio::spawn(async move {
                    let _turn = turn;
                    let _ = tokio::time::timeout(Duration::from_secs(1), full(stream)).await;
                });
            }
            continue;
        };
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let _seat = seat;
            let svc = service_fn(move |req| {
                let ctx = ctx.clone();
                // À chaque requête : un droit retiré l'est tout de suite.
                let who: Who = {
                    let resolve = ctx.resolve.clone();
                    Arc::new(move || resolve(cred.uid(), cred.gid()))
                };
                async move { Ok::<_, Infallible>(logged(&ctx, who, req).await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADERS)
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades()
                .await;
        });
    }
}

pub(crate) fn json_body(status: StatusCode, v: Value) -> Response<Body> {
    let mut r = raw_json(v.to_string().into_bytes());
    *r.status_mut() = status;
    r
}

/// Document JSON déjà écrit.
pub(crate) fn raw_json(doc: Vec<u8>) -> Response<Body> {
    let mut r = Response::new(Full::new(Bytes::from(doc)).boxed_unsync());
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

/// Entrée d'une action sensible : validée dans l'état avant de rendre la main.
pub(crate) async fn commit(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    target: &str,
    outcome: Outcome,
    details: Option<Value>,
) -> Result<u64, TrailError> {
    ctx.audit
        .commit(AuditEntry {
            at: std::time::SystemTime::now(),
            actor: id.name.clone(),
            action: action.to_owned(),
            target: target.to_owned(),
            outcome,
            details: crate::acces::origine(id, details),
        })
        .await
}

/// Namespace de la plateforme.
pub(crate) fn platform() -> NamespacePath {
    "plateforme".parse().expect("nom valide")
}

pub(crate) async fn record(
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
            details: crate::acces::origine(id, None),
        })
        .await
}

/// Un refus reste un refus même si l'audit est en panne : on note au mieux.
pub(crate) async fn note(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    target: &str,
    outcome: Outcome,
) {
    if outcome == Outcome::Refus && !Refusals::admit(ctx, id) {
        return;
    }
    if let Err(e) = record(ctx, id, action, target, outcome).await {
        ruche_journal::error!("{e} ({action} {target}, {})", id.name);
    }
}

pub(crate) fn diag_json(d: &ruche_config::Diagnostic, map: &SourceMap) -> Value {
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

fn object_json(state: &Store, key: &ObjectKey, revision: u64, o: &Object) -> Value {
    let mut v = serde_json::to_value(o).unwrap_or(Value::Null);
    if let Some(s) = v.get_mut("Secret") {
        s["source"] = json!("***");
    }
    let mut out = json!({ "key": key.to_string(), "revision": revision, "objet": v });
    if let Some(n) = ensemble::de(state, key) {
        out["ensemble"] = json!(n);
    }
    out
}

/// Sert une requête et en garde trace dans les détails du journal.
pub(crate) async fn logged(ctx: &ApiContext, who: Who, req: Request<Incoming>) -> Response<Body> {
    // Sans les paramètres. Lire le journal ne le remplit pas.
    let call = (req.uri().path() != "/v1/journal")
        .then(|| (format!("{} {}", req.method(), req.uri().path()), who().name));
    let r = route(ctx, who, req).await;
    if let Some((call, name)) = call {
        ruche_journal::detail!("API : {call} : {} ({name})", r.status().as_u16());
    }
    r
}

async fn route(ctx: &ApiContext, who: Who, req: Request<Incoming>) -> Response<Body> {
    let id = &who();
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
    if let Err(r) = crate::acces::garde(ctx, id, req.method(), &segs).await {
        return r;
    }
    match (req.method().clone(), segs.as_slice()) {
        (Method::GET, ["maj"]) => crate::noeud::versions(ctx, id, false).await,
        (Method::GET, ["maj", "publiee"]) => crate::noeud::versions(ctx, id, true).await,
        (Method::POST, ["maj"]) => crate::noeud::update(ctx, id, req).await,
        (Method::POST, ["acces"]) => crate::acces::ouvrir(ctx, id, req).await,
        (Method::GET | Method::PUT, ["acces", "exterieur"]) => {
            crate::acces::dehors(ctx, id, req).await
        }
        (Method::GET, ["status"]) => {
            let (services, taches) = crate::services::overview(ctx, id).await;
            let (menage, copies) = match authorize(id, Verb::Read, Kind::Disque, &platform()) {
                Decision::Allow => (ctx.sauvegardes.menage(), ctx.sauvegardes.problemes()),
                Decision::Deny(_) => (vec![], vec![]),
            };
            json_body(
                StatusCode::OK,
                json!({
                    "revision": ctx.state.read().revision(),
                    "services": services,
                    "taches": taches,
                    "verrouille": ctx.sealer.is_locked() && !ctx.sealer.temoin(),
                    "temoin": ctx.sealer.temoin(),
                    "manque": ctx.sealer.manque(),
                    "reprise": ctx.sealer.reprise(),
                    "entree": ctx.operator.entree(),
                    "sauvegarde": ctx.noeuds.sauvegarde(),
                    "menage": menage,
                    "copies": copies,
                    "occupation": ctx.sauvegardes.occupation(),
                    "remplacee": ctx.sauvegardes.remplacee() || ctx.disques.remplacee(),
                    "exposes": crate::secret::exposed(ctx, id),
                    "quotas": crate::quota::presque_pleins(ctx, id),
                    "traces_effacables": crate::debug::erasable(ctx, id),
                }),
            )
        }
        (Method::GET, ["mesures"]) => crate::mesures::read(ctx, id, &query).await,
        (Method::GET, ["quota"]) => crate::quota::montrer(ctx, id, None),
        (Method::GET, ["quota", ns @ ..]) => crate::quota::montrer(ctx, id, Some(&ns.join("/"))),
        (Method::GET, ["volumes"]) => crate::volume::montrer(ctx, id, None),
        (Method::GET, ["volumes", ns @ ..]) => crate::volume::montrer(ctx, id, Some(&ns.join("/"))),
        (Method::DELETE, ["volumes", ns @ .., service, volume]) if !ns.is_empty() => {
            let (Ok(ns), Ok(s), Ok(v)) = (ns.join("/").parse(), service.parse(), volume.parse())
            else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            let machine = query.strip_prefix("machine=");
            crate::volume::effacer(ctx, id, &ns, &s, &v, machine).await
        }
        (Method::GET, ["sante"]) => crate::services::health(ctx, id),
        (Method::POST, ["apply"]) => apply(ctx, id, req).await,
        (Method::POST, ["ensemble"]) => crate::ensemble::apply(ctx, id, req).await,
        (Method::GET, ["depots"]) => crate::depot::liste(ctx, id),
        (Method::POST, ["depots", n, "accepter"]) => crate::depot::accepter(ctx, id, n, req).await,
        (Method::POST, ["depots", n, "pause"]) => crate::depot::pause(ctx, id, n, true).await,
        (Method::POST, ["depots", n, "reprendre"]) => crate::depot::pause(ctx, id, n, false).await,
        (Method::POST, ["unlock"]) => unlock(ctx, id, req).await,
        (Method::POST, ["rekey"]) => crate::rekey::begin(ctx, id, req).await,
        (Method::POST, ["rekey", "confirmation"]) => crate::rekey::confirm(ctx, id, req).await,
        (Method::GET, ["alerte"]) => crate::alerte::read(ctx, id).await.unwrap_or_else(|r| r),
        (Method::PUT, ["alerte"]) => {
            let r = crate::alerte::change(ctx, id, Some(req)).await;
            r.unwrap_or_else(|r| r)
        }
        (Method::DELETE, ["alerte"]) => {
            let r = crate::alerte::change(ctx, id, None).await;
            r.unwrap_or_else(|r| r)
        }
        (Method::POST, ["alerte", "essai"]) => {
            crate::alerte::test(ctx, id).await.unwrap_or_else(|r| r)
        }
        (Method::POST, ["sauvegarde", "cle"]) => crate::sauvegarde::key(ctx, id, &query, req).await,
        (Method::POST, ["sauvegarde", "cle", "renouveler"]) => {
            crate::sauvegarde::renew(ctx, id).await
        }
        (Method::POST, ["sauvegarde", "lancer"]) => crate::sauvegarde::run(ctx, id, req).await,
        (Method::POST, ["sauvegarde", "accepter", ns @ .., name]) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::sauvegarde::accept_smaller(ctx, id, ns, name, req).await
        }
        (Method::POST, ["sauvegarde", "essayer", ns @ .., name]) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::sauvegarde::essayer(ctx, id, ns, name, req).await
        }
        (Method::POST, ["sauvegarde", "essayer-projet", ns @ ..]) if !ns.is_empty() => {
            let Ok(ns) = ns.join("/").parse() else {
                return error(StatusCode::BAD_REQUEST, "namespace invalide", None);
            };
            crate::sauvegarde::essayer_projet(ctx, id, ns).await
        }
        (Method::GET, ["sauvegarde"]) => crate::restaurer::table(ctx, id),
        (Method::GET, ["sauvegarde", "copies", ns @ .., name]) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::restaurer::copies(ctx, id, &ns, &name).await
        }
        (Method::POST, ["restaurer", ns @ .., name]) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::restaurer::open(ctx, who, &ns, &name, req).await
        }
        (Method::GET, ["restaurer-machine"]) => crate::serveur::state(ctx, id).await,
        (Method::POST, ["restaurer-machine"]) => crate::serveur::open(ctx, who, req).await,
        (Method::GET, ["disques"]) => crate::disque::list(ctx, id).await,
        (Method::POST, ["disques", nom, "mesurer"]) => crate::disque::measure(ctx, id, nom).await,
        (Method::POST, ["disques", nom, "accepter"]) => {
            crate::sauvegarde::accept(ctx, id, nom).await
        }
        (Method::GET, ["noeuds"]) => crate::noeud::list(ctx, id).await,
        (Method::POST, ["noeuds"]) => crate::noeud::add(ctx, id, req).await,
        (Method::POST, ["noeuds", "sauver"]) => crate::noeud::rescue(ctx, id, req).await,
        (Method::POST, ["noeuds", "sante"]) => crate::noeud::health(ctx, id, req).await,
        (Method::POST, ["noeuds", "carte"]) => crate::noeud::card(ctx, id, req).await,
        (Method::POST, ["noeuds", n, "passage"]) => crate::passage::ouvrir(ctx, id, n, req).await,
        (Method::POST, ["noeuds", n, "attestation"]) => {
            crate::acces::attester(ctx, id, n, req).await
        }
        (Method::DELETE, ["noeuds", n]) => crate::noeud::evict(ctx, id, n).await,
        (Method::PUT, ["noeuds", "maj"]) => crate::noeud::updates(ctx, id, req).await,
        (Method::PUT, ["noeuds", "ordre"]) => crate::noeud::order(ctx, id, req).await,
        (Method::PUT, ["noeuds", n, "role"]) => crate::noeud::role(ctx, id, n, req).await,
        (Method::PUT, ["noeuds", n, "auto"]) => crate::noeud::auto(ctx, id, n, req).await,
        (Method::PUT, ["noeuds", n, "entree"]) => crate::noeud::entrance(ctx, id, n, req).await,
        (Method::PUT, ["noeuds", n, "port"]) => crate::noeud::port(ctx, id, n, req).await,
        (Method::DELETE, ["rejoindre"]) => crate::noeud::cancel(ctx, id).await,
        (Method::POST, ["rejoindre"]) => crate::noeud::join(ctx, id, req).await,
        (Method::GET, ["audit"]) => crate::audit::list(ctx, id, &query).await,
        (Method::GET, ["audit", "verify"]) => crate::audit::verify(ctx, id, &query).await,
        (Method::POST, ["mfa", "enrolement"]) => crate::mfa::own(ctx, id, req, false).await,
        (Method::POST, ["mfa", "confirmation"]) => crate::mfa::own(ctx, id, req, true).await,
        (Method::POST, ["mfa", p, "invitation"]) => crate::mfa::admin(ctx, id, p, true).await,
        (Method::DELETE, ["mfa", p]) => crate::mfa::admin(ctx, id, p, false).await,
        (Method::POST, ["images", "check"]) => crate::images::check(ctx, id, req).await,
        (Method::POST, ["images", "empreinte"]) => crate::images::empreinte(ctx, id, req).await,
        (Method::POST, ["images", "harden"]) => crate::images::harden(ctx, id, req).await,
        (Method::POST, ["images", "sbom"]) => crate::images::sbom(ctx, id, req).await,
        (Method::GET, ["journal"]) => crate::journal::read(ctx, who, &query).await,
        (Method::GET, ["watch"]) => watch(ctx, who),
        (Method::POST, ["load", ns @ .., name]) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::load::open(ctx, who, &ns, &name, req).await
        }
        (
            method,
            [
                action @ ("logs" | "restart" | "lancer" | "stop" | "start" | "historique"
                | "revenir"),
                ns @ ..,
                name,
            ],
        ) if !ns.is_empty() => {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            match (method, *action) {
                (Method::GET, "logs") => crate::services::logs(ctx, who, &ns, &name, &query).await,
                (Method::GET, "historique") => crate::historique::list(ctx, id, &ns, &name).await,
                (Method::POST, "revenir") => {
                    crate::historique::back(ctx, id, &ns, &name, req).await
                }
                (Method::POST, "restart") => {
                    crate::services::restart(ctx, id, Kind::Service, &ns, &name).await
                }
                (Method::POST, "lancer") => {
                    crate::services::restart(ctx, id, Kind::Tache, &ns, &name).await
                }
                (Method::POST, a @ ("stop" | "start")) => {
                    crate::services::stop_or_start(ctx, id, a == "stop", &ns, &name).await
                }
                _ => error(StatusCode::METHOD_NOT_ALLOWED, "méthode non permise", None),
            }
        }
        (Method::GET, ["objects", kind]) => list(ctx, id, kind, &query),
        (Method::POST, ["secrets", ns @ .., name, action @ ("valeur" | "rotation")])
            if !ns.is_empty() =>
        {
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            crate::secret::change(ctx, id, &ns, &name, req, *action == "rotation").await
        }
        (Method::GET, ["debug", "sessions"]) => crate::session::list(ctx, id),
        (method, ["debug", more @ .., action]) if more.len() >= 2 => {
            let (name, ns) = more.split_last().expect("deux éléments au moins");
            let (Ok(ns), Ok(name)) = (ns.join("/").parse(), name.parse()) else {
                return error(StatusCode::BAD_REQUEST, "namespace ou nom invalide", None);
            };
            let key = crate::services::key(&ns, &name);
            if verb_check(id, Verb::Read, &key).is_ok()
                && let Some(r) = crate::services::ailleurs(ctx, &key, "ruche debug")
            {
                return r;
            }
            match (method, *action) {
                (Method::GET, "env") => crate::inspect::env(ctx, id, &ns, &name).await,
                (Method::GET, "ps") => crate::inspect::ps(ctx, id, &ns, &name).await,
                (Method::POST, "signal") => crate::inspect::signal(ctx, id, &ns, &name, req).await,
                (Method::POST, "cle") => crate::debug::key(ctx, id, &ns, &name, req).await,
                (Method::POST, "session") => {
                    crate::session::open(Mode::Session, ctx, who, &ns, &name, req).await
                }
                (Method::POST, "capture") => {
                    crate::session::open(Mode::Capture, ctx, who, &ns, &name, req).await
                }
                (Method::POST, "revocation") => crate::session::revoke(ctx, id, &ns, &name).await,
                _ => error(
                    StatusCode::NOT_FOUND,
                    format!("chemin inconnu `{path}`"),
                    None,
                ),
            }
        }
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
                "chemins : /v1/status, /v1/sante, /v1/quota[/<namespace>], /v1/mesures, /v1/alerte[/essai], /v1/apply, /v1/ensemble, /v1/depots[/<nom>/accepter|pause|reprendre], /v1/objects/<type>[/<namespace>/<nom>], /v1/watch, /v1/audit[/verify], /v1/logs/…, /v1/restart/…, /v1/lancer/…, /v1/stop/…, /v1/start/…, /v1/historique/…, /v1/revenir/…, /v1/load/…, /v1/mfa/…, /v1/secrets/…, /v1/images/check|sbom|harden, /v1/debug/…, /v1/sauvegarde[/copies/<namespace>/<nom>], /v1/sauvegarde/cle[/renouveler], /v1/sauvegarde/lancer, /v1/sauvegarde/accepter/…, /v1/sauvegarde/essayer/…, /v1/sauvegarde/essayer-projet/…, /v1/restaurer/…, /v1/restaurer-machine, /v1/disques[/<nom>/accepter|mesurer], /v1/noeuds[/carte|/ordre|/maj|/sante|/sauver|/<nom>[/auto|/entree|/port|/role|/passage|/attestation]], /v1/rejoindre, /v1/acces[/exterieur]",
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

pub(crate) fn verb_check(id: &Identity, verb: Verb, key: &ObjectKey) -> Result<(), String> {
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

/// Corps d'une requête, borné : la socket est ouverte à des comptes non root.
pub(crate) async fn read_body(req: Request<Incoming>) -> Result<Bytes, Response<Body>> {
    match http_body_util::Limited::new(req.into_body(), BODY_MAX)
        .collect()
        .await
    {
        Ok(b) => Ok(b.to_bytes()),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "corps de plus de 1 Mio",
            None,
        )),
        Err(_) => Err(error(StatusCode::BAD_REQUEST, "corps illisible", None)),
    }
}

/// Corps JSON borné ; un corps vide vaut `null`.
pub(crate) async fn read_json(req: Request<Incoming>) -> Result<Value, Response<Body>> {
    let body = read_body(req).await?;
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&body).map_err(|e| {
        error(
            StatusCode::BAD_REQUEST,
            format!("JSON illisible : {e}"),
            None,
        )
    })
}

/// Droits, personnes et exceptions d'image : trace validée dans l'état avant d'agir.
pub(crate) async fn record_change(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    key: &ObjectKey,
    object: Option<&Object>,
    exceptions: &[String],
) -> Result<u64, TrailError> {
    let details = match object {
        Some(Object::Droit(d)) => json!({ "personne": d.person, "droits": d.rights }),
        Some(Object::Personne(p)) => {
            let cles: Vec<String> = p.cles.iter().map(|c| c.empreinte()).collect();
            json!({ "uid": p.uid, "cles": cles, "robot": p.robot })
        }
        // Ce que le profil d'image a laissé passer, à la demande du service.
        Some(Object::Service(_) | Object::Tache(_)) if !exceptions.is_empty() => {
            json!({ "exceptions": exceptions })
        }
        Some(Object::Namespace(n)) => match level_change(ctx, key, n) {
            Some(d) => d,
            None => return record(ctx, id, action, &key.to_string(), Outcome::Ok).await,
        },
        _ => return record(ctx, id, action, &key.to_string(), Outcome::Ok).await,
    };
    let target = key.to_string();
    commit(ctx, id, action, &target, Outcome::Ok, Some(details)).await
}

/// Niveau d'images qui change : qui a ouvert un namespace doit rester écrit.
fn level_change(
    ctx: &ApiContext,
    key: &ObjectKey,
    n: &ruche_config::NamespaceSpec,
) -> Option<Value> {
    let Some(Object::Namespace(old)) = stored(ctx, key) else {
        return None;
    };
    (old.image_level != n.image_level)
        .then(|| json!({ "niveau": { "avant": old.image_level, "apres": n.image_level } }))
}

/// L'appelant peut-il écrire `object` à la place de `old` ?
pub(crate) fn may_write(
    id: &Identity,
    object: &Object,
    old: Option<&Object>,
) -> Result<(), String> {
    let key = object.key();
    verb_check(id, Verb::Write, &key)?;
    if let Object::Service(s) = object
        && s.export
    {
        verb_check(id, Verb::Export, &key)?;
    }
    grant_check(id, Some(object))?;
    grant_check(id, old)
}

/// Refuse de toucher à un droit que l'appelant ne pourrait pas accorder.
pub(crate) fn grant_check(id: &Identity, o: Option<&Object>) -> Result<(), String> {
    match o {
        Some(Object::Droit(d)) => match may_grant(id, d) {
            Decision::Allow => Ok(()),
            Decision::Deny(r) => Err(r),
        },
        _ => Ok(()),
    }
}

pub(crate) fn stored(ctx: &ApiContext, key: &ObjectKey) -> Option<Object> {
    ctx.state.read().get(key).map(|v| v.value.clone())
}

/// Tenu pour supprimer un namespace, un disque ou une `config`, et pour écrire un
/// objet ou un ensemble : ils ne disparaissent pas sous un objet accepté juste avant.
pub(crate) static NAMESPACES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Ce qui empêche de supprimer un namespace : tout ce qu'il contient, ses
/// projets compris. Seuls les noms que l'appelant peut lire sont donnés.
pub(crate) fn content(state: &Store, id: &Identity, n: &NamespaceSpec) -> Option<Diagnostic> {
    let inside: Vec<ObjectKey> = Kind::ALL
        .into_iter()
        .flat_map(|k| state.list(k, Some(&n.path)))
        .map(|v| v.value.key())
        .collect();
    let readable = |k: &&ObjectKey| verb_check(id, Verb::Read, k).is_ok();
    let shown: Vec<&ObjectKey> = inside.iter().filter(readable).collect();
    let mut names: Vec<String> = shown.iter().map(|k| k.to_string()).collect();
    let hidden = inside.len() - names.len();
    // Les données aussi : une équipe du même nom en hériterait.
    let laisses = ruche_state::restes::restes(state, Some(&n.path));
    let laisse = laisses.first().map(|(v, _)| v.clone());
    let lisible = |ns| crate::quota::visible(id, ns);
    let laisses = laisses.iter().filter(|(v, _)| lisible(&v.namespace));
    names.extend(laisses.map(|(v, _)| format!("volume/{}", ruche_state::restes::nom(v))));
    if hidden > 0 {
        names.push(format!("{hidden} que vous ne pouvez pas lire"));
    }
    if names.is_empty() {
        return None;
    }
    let help = match shown.last() {
        None if let Some(v) = laisse => format!(
            "effacez d'abord les données laissées, par exemple `ruche volume delete {}/{} -n {}`",
            v.service, v.volume, v.namespace
        ),
        Some(k) => format!(
            "supprimez d'abord ce contenu, par exemple `ruche delete {} {} -n {}` ; les volumes restent sur le disque",
            k.kind, k.name, k.namespace
        ),
        None => "demandez à un administrateur de supprimer d'abord ce contenu".into(),
    };
    let msg = format!(
        "le namespace `{}` n'est pas vide : {}",
        n.path,
        names.join(", ")
    );
    Some(Diagnostic::error("R0824", msg).help(help))
}

/// Ce qui empêche de supprimer un secret : le disque qu'il ouvre.
fn opens(state: &Store, s: &SecretSpec) -> Option<Diagnostic> {
    let mut disques = state.list(Kind::Disque, Some(&s.namespace)).into_iter();
    let d = disques.find_map(|v| match &v.value {
        Object::Disque(d) => match &d.lieu {
            Lieu::S3 { secret, .. } if *secret == s.name => Some(&d.name),
            _ => None,
        },
        _ => None,
    })?;
    let msg = format!("le secret `{}` ouvre le disque `{d}`", s.name);
    Some(Diagnostic::error("R1708", msg).help(format!(
        "pour changer cette clé : `ruche secret set {} -n {}` ; sinon, supprimez d'abord le disque",
        s.name, s.namespace
    )))
}

/// Prévient pour un disque dont la clé manque encore.
pub(crate) fn no_key(state: &Store, o: &Object) -> Option<Diagnostic> {
    let Object::Disque(d) = o else { return None };
    let Lieu::S3 { secret, .. } = &d.lieu else {
        return None;
    };
    let key = ObjectKey {
        kind: Kind::Secret,
        namespace: d.namespace.clone(),
        name: secret.clone(),
    };
    let msg = format!(
        "le secret `{secret}` manque dans `{}` : rien ne se copiera sur `{}`",
        d.namespace, d.name
    );
    state.get(&key).is_none().then(|| {
        Diagnostic::warning("W0251", msg).help(format!(
            "`ruche secret set {secret} -n {}`, puis tapez `identifiant:clé`",
            d.namespace
        ))
    })
}

/// Ce qui empêche de supprimer un disque : les services qui s'y copient.
fn copied_to(state: &Store, disk: &Name) -> Option<Diagnostic> {
    let uses = |s: &ServiceSpec| s.sauvegarde.iter().any(|b| b.vers.contains(disk));
    let names: Vec<String> = state
        .list(Kind::Service, None)
        .into_iter()
        .filter_map(|v| match &v.value {
            Object::Service(s) if uses(s) => Some(format!("{}/{}", s.namespace, s.name)),
            _ => None,
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let msg = format!(
        "le disque `{disk}` reçoit les copies de : {}",
        names.join(", ")
    );
    let aide = "retirez-le d'abord de `vers`, dans la section `[sauvegarde]` de ces services";
    Some(Diagnostic::error("R1708", msg).help(aide))
}

/// Refuse un changement de `[sauvegarde]` à qui n'administre pas la plateforme.
/// La même section, renvoyée avec le reste du service, passe. `old` : l'objet de
/// l'état.
pub(crate) fn backup_check(
    id: &Identity,
    new: &Object,
    old: Option<&Object>,
) -> Option<Diagnostic> {
    let Object::Service(new) = new else {
        return None;
    };
    let old = match old {
        Some(Object::Service(s)) => s.sauvegarde.as_ref(),
        _ => None,
    };
    let admin = authorize(id, Verb::Write, Kind::Disque, &platform()) == Decision::Allow;
    if admin || old == new.sauvegarde.as_ref() {
        return None;
    }
    let msg = format!(
        "{} ne peut pas ajouter, changer ni retirer `[sauvegarde]` du service `{}/{}`",
        id.name, new.namespace, new.name
    );
    let aide = "remettez la section telle qu'elle est dans `ruche get service`, ou demandez à un administrateur de la plateforme";
    Some(Diagnostic::error("R1709", msg).help(aide))
}

/// Refus faute de droit, sans fichier à montrer.
pub(crate) fn forbidden(d: &Diagnostic) -> Response<Body> {
    coded(StatusCode::FORBIDDEN, d.code, &d.message, d.help.as_deref())
}

async fn apply(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    let prendre = req.uri().query() == Some("prendre=1");
    let file = req
        .headers()
        .get("x-ruche-file")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<entrée>")
        .to_owned();
    let body = match read_body(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Ok(source) = String::from_utf8(body.to_vec()) else {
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
    let d = Declaration {
        action: "apply",
        file,
        map,
        warnings: loaded.warnings,
        prendre,
    };
    declare(ctx, id, loaded.object, d).await
}

/// Ce qui accompagne un objet à enregistrer.
pub(crate) struct Declaration {
    /// Verbe inscrit dans l'audit.
    pub action: &'static str,
    /// Nommé dans les messages, avec le texte qu'ils montrent.
    pub file: String,
    pub map: SourceMap,
    pub warnings: Vec<ruche_config::Diagnostic>,
    /// Le sortir de son ensemble s'il est dans un.
    pub prendre: bool,
}

/// Contrôle un objet, puis l'enregistre.
pub(crate) async fn declare(
    ctx: &ApiContext,
    id: &Identity,
    mut object: Object,
    d: Declaration,
) -> Response<Body> {
    let Declaration {
        action,
        file,
        map,
        mut warnings,
        prendre,
    } = d;
    let key = object.key();
    let target = key.to_string();
    if let Err(r) = crate::acces::garde_objet(ctx, id, action, key.kind).await {
        return r;
    }

    if let Err(reason) = may_write(id, &object, stored(ctx, &key).as_ref()) {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, reason, None);
    }
    if let Some(d) = backup_check(id, &object, stored(ctx, &key).as_ref()) {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return forbidden(&d);
    }

    etat_recu(ctx).await;
    // Tenu jusqu'à l'écriture : un renouvellement simultané n'est pas défait.
    let _guard = match &object {
        Object::Secret(_) => Some(crate::secret::CHANGES.lock().await),
        _ => None,
    };
    let levels = |ctx: &ApiContext| ctx.state.read().chain(&key.namespace).len();
    let declared = levels(ctx);
    let mut refused = (ctx.validate)(&ctx.state.read(), &object);
    refused.extend(crate::placer::homonyme(&ctx.state.read(), &object));
    // Là où il s'écrira : compté ailleurs que là où il est, il compterait deux fois.
    let mut place = object.clone();
    if object.programme().is_some() {
        // Avant l'image : inutile de la tirer pour une machine inconnue.
        let offres = offres(ctx).await;
        let choix = placement(ctx, id, offres.as_deref(), &mut place);
        refused.extend(choix.err().map(|d| *d));
    }
    {
        let etat = ctx.state.read();
        refused.extend(crate::quota::plafond(&etat, &etat, &object));
        refused.extend(crate::quota::sans_taille(&etat, &etat, &place));
        refused.extend(crate::quota::trop_petit(ctx, &etat, &etat, &place));
        refused.extend(crate::quota::essayer(&etat, &place));
    }
    let mut exceptions = vec![];
    match &mut object {
        _ if !refused.is_empty() => {}
        Object::Namespace(n) => {
            let settled = crate::images::settle_level(&ctx.state.read(), n);
            match settled {
                Ok((w, raised)) => {
                    warnings.extend(w);
                    if raised {
                        warnings.extend(ctx.images.review(n).await);
                    }
                    let mut apres = ctx.state.read().copie();
                    apres.essayer(Command::Put(Box::new(Object::Namespace(n.clone()))));
                    warnings.extend(crate::quota::avertir(ctx, &apres, n));
                }
                Err(d) => refused.push(*d),
            }
        }
        Object::Service(s) | Object::Tache(TacheSpec { programme: s, .. }) => {
            let chain = ctx.state.read().chain(&s.namespace);
            match ctx.images.admit(s, &chain).await {
                Ok(a) => {
                    exceptions = a.exceptions;
                    warnings.extend(a.warnings);
                    warnings.extend(crate::services::still_stopped(ctx, &s.namespace, &s.name));
                }
                Err(d) => refused = d,
            }
        }
        Object::Secret(s) => {
            if let Some(Object::Secret(old)) = stored(ctx, &key) {
                warnings.extend(crate::secret::keep_value(s, old));
            }
        }
        _ => {}
    }
    let shown = |list: Vec<ruche_config::Diagnostic>| -> Vec<Value> {
        let named = list.into_iter().map(|mut d| {
            d.file = Path::new(&file).to_path_buf();
            diag_json(&d, &map)
        });
        named.collect()
    };
    let refuse = async |list: Vec<Value>| {
        note(ctx, id, action, &target, Outcome::Refus).await;
        json_body(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "erreur": format!("{file} refusé"), "diagnostics": list }),
        )
    };
    if !refused.is_empty() {
        return refuse(shown(refused)).await;
    }

    let _namespaces = NAMESPACES.lock().await;
    let owner = ensemble::de(&ctx.state.read(), &key);
    if let Some(n) = &owner
        && !prendre
    {
        let depot = ctx.state.read().get(&crate::depot::cle(n)).is_some();
        note(ctx, id, action, &target, Outcome::Refus).await;
        return coded(
            StatusCode::CONFLICT,
            "R0826",
            format!("`{target}` est dans l'ensemble « {n} »"),
            Some(&match depot {
                true => format!(
                    "changez-le dans le dépôt Git ; pour le changer ici le temps d'un incident : `ruche depot pause {n}`, puis `--prendre`"
                ),
                false => format!(
                    "changez-le dans son dossier, puis `ruche apply --ensemble {n}` ; pour l'en sortir : `--prendre`"
                ),
            }),
        );
    }
    if levels(ctx) < declared {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return coded(
            StatusCode::CONFLICT,
            "R0823",
            format!("le namespace `{}` vient d'être supprimé", key.namespace),
            None,
        );
    }
    let homonyme = crate::placer::homonyme(&ctx.state.read(), &object);
    if let Some(d) = homonyme {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return conflict(&d);
    }
    // Revu ici : tirer l'image a pris du temps, d'autres sont passés.
    let place = placee(ctx, id, &object).await;
    let trop = crate::quota::essayer(&ctx.state.read(), &place);
    if !trop.is_empty() {
        return refuse(shown(trop)).await;
    }
    // La section a pu changer depuis : ne pas la défaire.
    if let Some(d) = backup_check(id, &object, stored(ctx, &key).as_ref()) {
        note(ctx, id, action, &target, Outcome::Refus).await;
        return forbidden(&d);
    }
    // Un disque nommé a pu partir, ou un autre devenir le disque par défaut.
    let disks = match &object {
        Object::Service(s) => s.sauvegarde.is_some(),
        o => matches!(o, Object::Disque(_)),
    };
    if disks {
        let refused = (ctx.validate)(&ctx.state.read(), &object);
        if !refused.is_empty() {
            return refuse(shown(refused)).await;
        }
    }
    if object.programme().is_some() {
        let offres = offres(ctx).await;
        let mut objet = object.clone();
        let essai = match placement(ctx, id, offres.as_deref(), &mut objet) {
            Ok(essai) => essai,
            // Le cluster a changé depuis le premier contrôle.
            Err(d) => return conflict(&d),
        };
        // Vus de l'état tel qu'il sera.
        let mut etat = ctx.state.read().copie();
        for c in essai.avant {
            etat.essayer(c);
        }
        etat.essayer(Command::Put(Box::new(objet.clone())));
        if let Some(s) = objet.programme() {
            let avant = ctx.state.read();
            warnings.extend(crate::services::overpromised(ctx, &avant, &etat, s));
            warnings.extend(crate::placer::sans_machine(&etat, s));
            warnings.extend(crate::placer::nom_coupe(&etat, s));
            warnings.extend(crate::restaurer::unsaved(ctx, &etat, s));
            warnings.extend(crate::restaurer::a_accepter(ctx, &avant, &etat, s));
        }
    }
    warnings.extend(no_key(&ctx.state.read(), &object));
    warnings.extend(crate::restaurer::a_confirmer(&ctx.state.read(), &object));
    // Sous quota, tout s'écrit d'un coup, ou rien.
    let mut lot = {
        let etat = ctx.state.read();
        let lot = crate::quota::concerne(&etat, &key) || crate::quota::reprend(&etat, &object);
        lot.then(Vec::new)
    };
    // Un objet du dépôt Git lui reste : il ne change ici que le temps d'une pause.
    let suivi = |n: &Name| crate::depot::tient(&ctx.state.read(), n, &key);
    if owner.as_ref().is_some_and(|n| !suivi(n)) {
        let (key, value) = ensemble::liberer(&key);
        if let Some(blobs) = &mut lot {
            blobs.push((key, value));
        } else if let Err(e) = ctx.state.write(Command::PutBlob { key, value }).await {
            return crate::noeud::ecriture_refusee(&e);
        }
    }
    put(ctx, id, action, object, exceptions, shown(warnings), lot).await
}

/// Attente de ce qu'une machine reliée peut recevoir.
const PREMIER_RELEVE: std::time::Duration = std::time::Duration::from_secs(3);

/// Ce que chaque machine peut recevoir ; `None` : l'une d'elles ne saurait pas
/// lire un choix de machine.
pub(crate) async fn offres(ctx: &ApiContext) -> Option<Vec<crate::Offre>> {
    let lot = Command::Lot {
        attendu: 0,
        objets: vec![],
        retires: vec![],
        blobs: vec![],
    };
    ctx.state.admet(&lot).ok()?;
    // Une machine tout juste reliée n'a pas encore dit sa mémoire.
    let debut = std::time::Instant::now();
    loop {
        let offres = ctx.noeuds.offres();
        let muette = (offres.iter()).any(|o| o.presente && o.memoire.is_none());
        if !muette || debut.elapsed() > PREMIER_RELEVE {
            return Some(offres);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Ce qui s'écrit avec un service, contrôlé sur une révision.
struct Essai {
    revision: u64,
    /// Historique du service, cette version comprise.
    version: Option<(String, Vec<u8>)>,
    avant: Vec<Command>,
}

/// Attend, un instant au plus, qu'une machine qui vient d'entrer dans un
/// cluster en ait reçu l'état : contrôler un objet demande de le lire entier.
pub(crate) async fn etat_recu(ctx: &ApiContext) {
    let recu = async {
        while matches!(
            ctx.state.placement(&ctx.state.read()),
            ruche_state::Placement::Inconnu
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), recu).await;
}

/// L'objet là où il s'écrira. Sans `node`, un service reste où il est : le
/// compter ailleurs le compterait deux fois.
async fn placee(ctx: &ApiContext, id: &Identity, o: &Object) -> Object {
    let mut o = o.clone();
    if o.programme().is_some() {
        let offres = offres(ctx).await;
        // Un refus est déjà dit ailleurs.
        let _ = placement(ctx, id, offres.as_deref(), &mut o);
    }
    o
}

fn placement(
    ctx: &ApiContext,
    id: &Identity,
    offres: Option<&[crate::Offre]>,
    objet: &mut Object,
) -> Result<Essai, Box<ruche_config::Diagnostic>> {
    let etat = ctx.state.read();
    let kind = objet.key().kind;
    let avant = match objet.programme_mut() {
        Some(s) => crate::placer::placer(&etat, &ctx.state.placement(&etat), kind, offres, s)?,
        None => vec![],
    };
    let version = match objet {
        Object::Service(s) => crate::historique::noter(&etat, s, id),
        _ => None,
    };
    Ok(Essai {
        revision: etat.revision(),
        version,
        avant,
    })
}

/// Essais d'une écriture que d'autres devancent.
const REPRISES: usize = 20;

/// Écrit un objet. Un service ou une tâche s'écrit d'un coup avec la machine choisie, sur
/// l'état où elle l'a été : deux machines ne choisissent pas chacune la leur.
/// `lot` : sous quota, ce qui s'écrit avec l'objet ; le quota est contrôlé sur ce même état.
async fn ecrire(
    ctx: &ApiContext,
    id: &Identity,
    object: Object,
    lot: Option<Vec<(String, Vec<u8>)>>,
) -> Result<u64, (Outcome, Response<Body>)> {
    let rate = |r| (Outcome::Erreur, r);
    let cle = object.key();
    if object.programme().is_none() && lot.is_none() {
        return match ctx.state.write(Command::Put(Box::new(object))).await {
            Ok(Applied::Put { revision }) => Ok(revision),
            Ok(other) => Err(rate(inattendue(&other))),
            Err(e) => Err(rate(crate::noeud::ecriture_refusee(&e))),
        };
    }
    let offres = match object.programme() {
        Some(_) => offres(ctx).await,
        None => None,
    };
    for _ in 0..REPRISES {
        let mut objet = object.clone();
        let essai =
            placement(ctx, id, offres.as_deref(), &mut objet).map_err(|d| rate(conflict(&d)))?;
        let (cmd, a_noter) = match essai.avant.is_empty() && lot.is_none() {
            true => (Command::Put(Box::new(objet)), essai.version),
            false => {
                let mut blobs = crate::placer::blobs(essai.avant);
                blobs.extend(essai.version);
                blobs.extend(lot.iter().flatten().cloned());
                let avant = ctx.state.read();
                if avant.revision() != essai.revision {
                    continue;
                }
                let ordre = |blobs| Command::Lot {
                    attendu: essai.revision,
                    objets: vec![objet.clone()],
                    retires: vec![],
                    blobs,
                };
                let mut apres = avant.copie();
                apres.essayer(ordre(blobs.clone()));
                blobs.extend(crate::quota::laisser(&avant, &mut apres));
                let trop = crate::quota::refus(&avant, &apres, &crate::quota::demandeur(&cle));
                if let Some(d) = trop.first() {
                    return Err((Outcome::Refus, conflict(d)));
                }
                (ordre(blobs), None)
            }
        };
        // Un lot note déjà les volumes qu'il laisse.
        if matches!(cmd, Command::Put(_))
            && let Err(e) = crate::quota::prevoir(ctx, cmd.clone()).await
        {
            return Err(rate(crate::noeud::ecriture_refusee(&e)));
        }
        match ctx.state.write(cmd).await {
            Ok(Applied::Put { revision } | Applied::Lot { revision }) => {
                // Le service est déjà en place : une version non notée se
                // retrouve au changement suivant.
                if let Some((key, value)) = a_noter
                    && let Err(e) = ctx.state.write(Command::PutBlob { key, value }).await
                {
                    ruche_journal::warn!("{cle} : version non gardée : {e}");
                }
                return Ok(revision);
            }
            // L'état de cette machine suit celui du maître d'un instant.
            Ok(Applied::Perime { .. }) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok(other) => return Err(rate(inattendue(&other))),
            Err(e) => return Err(rate(crate::noeud::ecriture_refusee(&e))),
        }
    }
    Err(rate(coded(
        StatusCode::CONFLICT,
        "R1534",
        "l'état du cluster change sans cesse : rien n'a été écrit",
        Some("relancez `ruche apply`"),
    )))
}

fn inattendue(r: &Applied) -> Response<Body> {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("réponse inattendue : {r:?}"),
        None,
    )
}

/// Vrai si ce secret garde la valeur déjà chiffrée.
pub(crate) fn kept_secret(o: &Object) -> bool {
    matches!(o, Object::Secret(s) if matches!(s.source, SecretSource::Sealed { .. }))
}

/// Ce que Ruche ajoute à un objet contrôlé, juste avant de l'écrire : valeur
/// chiffrée d'un secret, auteur et date d'un droit.
pub(crate) async fn complete(
    ctx: &ApiContext,
    id: &Identity,
    object: &mut Object,
) -> Result<(), Response<Body>> {
    let key = object.key();
    if let Object::Secret(s) = object
        && !matches!(s.source, SecretSource::Sealed { .. })
    {
        let (generated, plain) = match &s.source {
            SecretSource::Generate(n) => (Some(*n), random_text(*n)),
            SecretSource::Value(v) => (None, Ok(v.clone())),
            SecretSource::Sealed { .. } => unreachable!("valeur gardée"),
        };
        s.generated = generated;
        s.modified = Some(std::time::SystemTime::now());
        let prepared = ctx.sealer.prepare(&key.namespace).await;
        let sealed = prepared
            .and(plain)
            .and_then(|p| ctx.sealer.seal(&key, p.as_bytes()));
        match sealed {
            Ok(src) => s.source = src,
            Err(Locked) => {
                return Err(error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Ruche est verrouillé : impossible de chiffrer ce secret",
                    Some("déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez"),
                ));
            }
        }
    }

    if let Object::Droit(d) = object {
        d.granted_by = Some(id.name.clone());
        d.granted_at = Some(std::time::SystemTime::now());
    }
    Ok(())
}

/// Écrit un objet déjà contrôlé : secrets chiffrés, trace, puis état. `lot` :
/// sous quota, ce qui s'écrit avec lui, d'un coup.
pub(crate) async fn put(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    mut object: Object,
    exceptions: Vec<String>,
    warnings: Vec<Value>,
    lot: Option<Vec<(String, Vec<u8>)>>,
) -> Response<Body> {
    let key = object.key();
    let target = key.to_string();
    let kept = kept_secret(&object);
    if let Err(r) = complete(ctx, id, &mut object).await {
        return r;
    }

    // L'entrée d'abord : sans trace possible, pas d'action.
    if let Err(e) = record_change(ctx, id, action, &key, Some(&object), &exceptions).await {
        return unavailable(&e);
    }
    let cles = match &object {
        Object::Personne(p) => Some((p.name.clone(), p.cles.clone())),
        _ => None,
    };
    let before = kept.then(|| ctx.state.read().get(&key).cloned()).flatten();
    if let Some(old) = &before
        && old.value == object
    {
        return json_body(
            StatusCode::OK,
            json!({ "key": target, "revision": old.revision, "avertissements": warnings }),
        );
    }
    match ecrire(ctx, id, object, lot).await {
        Ok(revision) => {
            // Une clé retirée puis remise redemande un code.
            if let Some((p, cles)) = &cles {
                ctx.acces.oublier(p, cles);
            }
            if let Some(old) = before
                && let Err(e) =
                    crate::secret::still_exposed(ctx, &key, old.revision, revision).await
            {
                ruche_journal::error!("{target} : {e}");
            }
            ruche_journal::info!("{target} enregistré par {} (révision {revision})", id.name);
            json_body(
                StatusCode::OK,
                json!({ "key": target, "revision": revision, "avertissements": warnings }),
            )
        }
        Err((suite, r)) => {
            note(ctx, id, action, &target, suite).await;
            r
        }
    }
}

/// Parts de la clé maître envoyées pour `action`, une par ligne. Réservé à
/// l'admin plateforme : même droit qu'écrire la politique socle.
pub(crate) async fn shares(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    req: Request<Incoming>,
) -> Result<Vec<String>, Response<Body>> {
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Policy, &platform()) {
        note(ctx, id, action, "plateforme", Outcome::Refus).await;
        return Err(error(StatusCode::FORBIDDEN, r, None));
    }
    let body = read_body(req).await?;
    let text = String::from_utf8_lossy(&body);
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    Ok(lines.map(str::to_owned).collect())
}

async fn unlock(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    let shares = match shares(ctx, id, "unlock", req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match ctx.sealer.unlock(&shares) {
        Ok(()) => {
            note(ctx, id, "unlock", "plateforme", Outcome::Ok).await;
            ruche_journal::info!("Ruche déverrouillé par {}", id.name);
            json_body(StatusCode::OK, json!({ "verrouille": false }))
        }
        Err(e) => {
            note(ctx, id, "unlock", "plateforme", Outcome::Refus).await;
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                e,
                Some(
                    "donnez 2 des 3 parts affichées par `ruche init`, ou par le dernier `ruche rekey`",
                ),
            )
        }
    }
}

fn get(ctx: &ApiContext, id: &Identity, key: &ObjectKey) -> Response<Body> {
    if let Err(r) = verb_check(id, Verb::Read, key) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let state = ctx.state.read();
    match state.get(key) {
        Some(v) => json_body(
            StatusCode::OK,
            object_json(&state, key, v.revision, &v.value),
        ),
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
                .map(|()| object_json(&state, &key, v.revision, &v.value))
        })
        .collect();
    json_body(StatusCode::OK, Value::Array(items))
}

/// Refus de supprimer une `config` dont un service se sert : il ne pourrait
/// plus redémarrer.
pub(crate) fn config_users(state: &Store, c: &ConfigSpec) -> Option<Diagnostic> {
    let users: Vec<String> = state
        .programmes(Some(&c.namespace))
        .filter(|s| s.config_names().any(|n| *n == c.name))
        .map(|s| s.name.to_string())
        .collect();
    if users.is_empty() {
        return None;
    }
    let msg = format!("`{}` sert à : {}", c.name, users.join(", "));
    Some(
        Diagnostic::error("R0825", msg)
            .help("retirez-la d'abord de `[configs]` et de `env_de` dans ces objets"),
    )
}

/// Refus dû à l'état, sans fichier à montrer.
pub(crate) fn conflict(d: &Diagnostic) -> Response<Body> {
    coded(StatusCode::CONFLICT, d.code, &d.message, d.help.as_deref())
}

/// Ce qui empêche de supprimer cet objet.
pub(crate) fn still_needed(state: &Store, id: &Identity, o: &Object) -> Option<Diagnostic> {
    match o {
        Object::Namespace(n) => content(state, id, n),
        Object::Disque(d) => copied_to(state, &d.name),
        Object::Config(c) => config_users(state, c),
        Object::Secret(s) => opens(state, s),
        _ => None,
    }
}

async fn delete(ctx: &ApiContext, id: &Identity, key: &ObjectKey) -> Response<Body> {
    let target = key.to_string();
    let _guard = match key.kind {
        Kind::Secret => Some(crate::secret::CHANGES.lock().await),
        _ => None,
    };
    let object = stored(ctx, key);
    let check = verb_check(id, Verb::Delete, key).and_then(|()| grant_check(id, object.as_ref()));
    if let Err(r) = check {
        note(ctx, id, "delete", &target, Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let absent = || error(StatusCode::NOT_FOUND, format!("`{key}` n'existe pas"), None);
    let Some(object) = object else {
        return absent();
    };
    let _namespaces = match &object {
        Object::Namespace(_) | Object::Disque(_) | Object::Config(_) => {
            Some(NAMESPACES.lock().await)
        }
        _ => None,
    };
    let refused = still_needed(&ctx.state.read(), id, &object);
    if let Some(d) = refused {
        note(ctx, id, "delete", &target, Outcome::Refus).await;
        return conflict(&d);
    }
    // Les droits d'une personne partent avant elle : une autre personne du
    // même nom n'en hérite pas.
    let mut todo = Vec::new();
    if let Object::Personne(p) = &object {
        todo.extend(
            ctx.state
                .read()
                .list(Kind::Droit, None)
                .into_iter()
                .filter(|v| matches!(&v.value, Object::Droit(d) if d.person == p.name))
                .map(|v| v.value.clone()),
        );
    }
    todo.push(object);
    let mut last = absent();
    for o in todo {
        let key = o.key();
        if let Err(e) = record_change(ctx, id, "delete", &key, Some(&o), &[]).await {
            return unavailable(&e);
        }
        if let Object::Personne(p) = &o
            && let Err(e) = ctx.mfa.reset(&p.name).await
        {
            return e.response();
        }
        let ordre = Command::Delete(key.clone());
        let ecrit = match crate::quota::prevoir(ctx, ordre.clone()).await {
            Ok(()) => ctx.state.write(ordre).await,
            Err(e) => Err(e),
        };
        last = match ecrit {
            Ok(Applied::Deleted { revision }) => {
                if let Object::Personne(p) = &o {
                    ctx.acces.oublier(&p.name, &[]);
                }
                if key.kind == Kind::Service {
                    let (cle, value) = ruche_state::historique::oublier(&key);
                    if let Err(e) = ctx.state.write(Command::PutBlob { key: cle, value }).await {
                        ruche_journal::warn!("{key} : anciennes versions gardées : {e}");
                    }
                }
                ruche_journal::info!("{key} supprimé par {}", id.name);
                let volumes = o.programme().map(|s| s.volumes.keys().collect::<Vec<_>>());
                json_body(
                    StatusCode::OK,
                    json!({ "key": key.to_string(), "revision": revision, "volumes": volumes.unwrap_or_default() }),
                )
            }
            Ok(_) => absent(),
            Err(e) => {
                note(ctx, id, "delete", &key.to_string(), Outcome::Erreur).await;
                return crate::noeud::ecriture_refusee(&e);
            }
        };
    }
    last
}

fn watch(ctx: &ApiContext, who: Who) -> Response<Body> {
    let sub = ctx.state.bus().subscribe(NamespaceFilter::All);
    let stream = futures::stream::unfold((sub, who), |(mut sub, who)| async move {
        loop {
            let e = sub.recv().await;
            let line = match &e {
                Event::Changed { key, revision } | Event::Deleted { key, revision } => {
                    if verb_check(&who(), Verb::Read, key).is_err() {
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
            return Some((Ok::<_, Infallible>(frame), (sub, who)));
        }
    });
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(stream.boxed())));
    r.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("application/x-ndjson"),
    );
    r
}
