//! Sessions de débogage (`/v1/debug/<namespace>/<service>/session`) :
//! contrôles, trace d'audit, puis relais entre le poste et le nœud.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hyper::body::Incoming;
use hyper::header::{CONNECTION, HeaderValue, UPGRADE};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_audit::Outcome;
use ruche_authz::{Identity, Right, is_admin, may_debug};
use ruche_config::{
    DebugPolicy, EnvValue, ImageRef, Kind, Object, ObjectKey, ServiceSpec, Usage, parse_duration,
};
use ruche_core::{Name, NamespacePath, looks_secret};
use ruche_debug::cle::fingerprint;
use ruche_debug::programme::Temoin;
use ruche_debug::trame::{Decodeur, Trame, encode};
use ruche_state::{Event, NamespaceFilter, Subscription};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::audit::unavailable;
use crate::debug::{Refusal, denied, grant_json, pick, refuse, refused, service, traceable};
use crate::mfa::person_of;
use crate::server::{ApiContext, Body, Who, coded, commit, json_body, read_json};

/// Protocole demandé dans `Upgrade`.
pub(crate) const PROTOCOL: &str = "ruche-debug/1";
/// Sessions à la fois sur un nœud.
const MAX_SESSIONS: usize = 4;
/// Mémoire d'une session, au plus.
pub const SESSION_MEMORY: u64 = 128 * 1024 * 1024;
/// Durée par défaut et durée maximale.
const TTL: Duration = Duration::from_secs(30 * 60);
const CAPTURE_TTL: Duration = Duration::from_secs(60);
const TTL_MAX: Duration = Duration::from_secs(4 * 3600);
/// Un poste qui ne lit plus pendant ce temps est considéré comme parti.
const STALLED: Duration = Duration::from_secs(30);

/// Image d'outils d'une session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    /// Image épinglée.
    pub image: ImageRef,
    /// Choisie par la policy : permise quels que soient les registres du
    /// namespace.
    pub anywhere: bool,
}

/// Réseau d'une session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Net {
    /// Celui de l'instance.
    Partage,
    /// Un autre, dans le même projet et avec les mêmes règles.
    Jumeau {
        /// Avec une sortie vers les dépôts de paquets de la policy.
        packages: bool,
    },
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Net::Partage => "partage",
            Net::Jumeau { packages: false } => "jumeau",
            Net::Jumeau { packages: true } => "jumeau, sortie vers les dépôts",
        })
    }
}

/// Session à ouvrir, droits et limites déjà contrôlés.
#[derive(Clone)]
pub struct SessionSpec {
    /// Identifiant.
    pub id: String,
    /// Service visé.
    pub service: ServiceSpec,
    /// Instance visée.
    pub instance: String,
    /// Images d'outils ; la première passe devant.
    pub tools: Vec<Tools>,
    /// Variables apportées par la personne.
    pub env: Vec<(String, String)>,
    /// Secrets de débogage du namespace du service.
    pub secrets: Vec<Name>,
    /// Réseau.
    pub net: Net,
    /// Durée de vie.
    pub ttl: Duration,
    /// Échéance de la clé, en traçage : préparer la session ne la repousse pas.
    pub until: Option<Instant>,
    /// Présent : la session trace une copie neuve du service, `instance`, où
    /// chaque secret du service laisse la place à un secret de débogage.
    pub copy: Option<BTreeMap<Name, Name>>,
    /// Présent : la session trace l'instance réelle. Chaque programme est
    /// soumis à ce témoin avant de partir.
    pub trace: Option<Temoin>,
}

impl SessionSpec {
    /// Durée encore permise à `now` ; `None` si la clé a expiré.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        match self.until {
            Some(end) => end.checked_duration_since(now).filter(|d| !d.is_zero()),
            None => Some(self.ttl),
        }
    }
}

impl std::fmt::Debug for SessionSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<&str> = self.env.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("SessionSpec")
            .field("id", &self.id)
            .field("instance", &self.instance)
            .field("tools", &self.tools)
            .field("env", &env)
            .field("secrets", &self.secrets)
            .field("net", &self.net)
            .field("ttl", &self.ttl)
            .field("copy", &self.copy)
            .field("trace", &self.trace.is_some())
            .finish_non_exhaustive()
    }
}

/// Session ouverte. Fermer `input` la termine ; `output` finit toujours par
/// une [`Trame::Cloture`], envoyée une fois tout nettoyé.
#[derive(Debug)]
pub struct Live {
    /// Du poste vers la session.
    pub input: mpsc::Sender<Trame>,
    /// De la session vers le poste.
    pub output: mpsc::Receiver<Trame>,
}

/// Le nœud n'a pas pu ouvrir la session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenError(pub String);

/// Une session en cours.
#[derive(Debug)]
struct Entry {
    genre: &'static str,
    actor: String,
    namespace: NamespacePath,
    service: Name,
    instance: String,
    since: SystemTime,
    /// Raison de la fermer, dès qu'il y en a une.
    cut: watch::Sender<Option<String>>,
}

/// Sessions en cours sur ce nœud.
#[derive(Debug, Default)]
pub struct Sessions(Mutex<BTreeMap<String, Entry>>);

/// Place prise par une session, rendue à la destruction.
struct Slot {
    sessions: Arc<Sessions>,
    id: String,
    instance: String,
    cut: watch::Receiver<Option<String>>,
}

const TRACE: &str = "trace";

impl Sessions {
    fn live(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sans `instance`, la session a la sienne : une copie neuve.
    fn reserve(
        self: &Arc<Self>,
        genre: &'static str,
        id: &Identity,
        svc: &ServiceSpec,
        instance: Option<String>,
    ) -> Result<Slot, Refusal> {
        let actor = id.name.clone();
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).map_err(|e| {
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "R1004",
                e.to_string(),
                None,
            )
        })?;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let id = format!("dbg-{hex}");
        let instance = instance.unwrap_or_else(|| format!("{id}-copie"));
        let mut live = self.live();
        if live.len() >= MAX_SESSIONS {
            return Err(refuse(
                StatusCode::TOO_MANY_REQUESTS,
                "R1006",
                format!("{MAX_SESSIONS} sessions de débogage sont déjà ouvertes sur ce nœud"),
                Some("fermez-en une, ou attendez la fin de sa durée de vie"),
            ));
        }
        // Un processus n'a qu'un traceur : le second échouerait à moitié.
        let same = |e: &Entry| e.genre == TRACE && e.instance == instance;
        if genre == TRACE && live.values().any(same) {
            return Err(refuse(
                StatusCode::CONFLICT,
                "R1022",
                format!("`{instance}` est déjà tracée"),
                Some("attendez la fin de l'autre session"),
            ));
        }
        let (tx, cut) = watch::channel(None);
        let entry = Entry {
            genre,
            actor,
            namespace: svc.namespace.clone(),
            service: svc.name.clone(),
            instance: instance.clone(),
            since: SystemTime::now(),
            cut: tx,
        };
        live.insert(id.clone(), entry);
        Ok(Slot {
            sessions: self.clone(),
            id,
            instance,
            cut,
        })
    }

    /// Demande la fin des sessions d'un service ; renvoie leur nombre.
    fn cut(&self, ns: &NamespacePath, service: &Name, why: &str) -> usize {
        let mut n = 0;
        for e in self.live().values() {
            if e.namespace == *ns && e.service == *service {
                e.cut.send_replace(Some(why.to_owned()));
                n += 1;
            }
        }
        n
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.sessions.live().remove(&self.id);
    }
}

/// Corps de la demande.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Ask {
    outils: Vec<String>,
    ttl: Option<String>,
    instance: Option<String>,
    env: BTreeMap<String, String>,
    secrets: Vec<Name>,
    net: AskNet,
    sortie_paquets: bool,
    copie: bool,
    tracer: bool,
    cle: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AskNet {
    #[default]
    Partage,
    Jumeau,
}

fn malformed(msg: impl Into<String>, help: Option<&str>) -> Refusal {
    refuse(StatusCode::BAD_REQUEST, "R1004", msg, help)
}

/// Corps d'une demande de capture.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AskCapture {
    ttl: Option<String>,
    instance: Option<String>,
}

fn parse<T: Default + serde::de::DeserializeOwned>(v: Value) -> Result<T, Refusal> {
    if v.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(v).map_err(|e| malformed(format!("demande illisible : {e}"), None))
}

fn ttl(asked: Option<&str>, default: Duration) -> Result<Duration, Refusal> {
    let Some(t) = asked else { return Ok(default) };
    parse_duration(t)
        .filter(|d| !d.is_zero() && *d <= TTL_MAX)
        .ok_or_else(|| {
            malformed(
                format!("durée `{t}` impossible"),
                Some("4 heures au plus, par exemple `--ttl 45m`"),
            )
        })
}

impl Ask {
    fn read(v: Value) -> Result<Self, Refusal> {
        let ask: Ask = parse(v)?;
        for (k, v) in &ask.env {
            let name = !k.is_empty() && !k.contains(['=', '\0']);
            if !name || v.contains('\0') {
                return Err(malformed(
                    format!("variable `{}` impossible", k.escape_debug()),
                    Some("forme attendue : `--env NOM=valeur`"),
                ));
            }
        }
        let alone = !ask.copie && matches!(ask.net, AskNet::Partage) && !ask.sortie_paquets;
        if ask.tracer && !alone {
            return Err(malformed(
                "le traçage se fait dans l'instance réelle, sur son réseau",
                Some("retirez `--copie`, `--net` et `--sortie-paquets`"),
            ));
        }
        if ask.copie && ask.instance.is_some() {
            return Err(malformed(
                "une copie est toujours neuve : elle ne vise aucune instance",
                Some("retirez `--instance`"),
            ));
        }
        Ok(ask)
    }

    fn net(&self, policy: &DebugPolicy) -> Result<Net, Refusal> {
        let refused =
            |msg: &str, help: &str| refuse(StatusCode::BAD_REQUEST, "R1007", msg, Some(help));
        // Une copie a toujours sa propre adresse : la session la partage.
        let net = if self.copie {
            &AskNet::Jumeau
        } else {
            &self.net
        };
        match (net, self.sortie_paquets) {
            (AskNet::Partage, false) => Ok(Net::Partage),
            (AskNet::Partage, true) => Err(refused(
                "la sortie vers les dépôts demande un réseau jumeau",
                "ajoutez `--net jumeau` : sur le réseau partagé, l'application en profiterait aussi",
            )),
            (AskNet::Jumeau, true) if policy.repositories.is_empty() => Err(refused(
                "la policy ne permet aucun dépôt de paquets",
                "ajoutez à sa section `[debug]` : `depots = [\"dl-cdn.alpinelinux.org\"]`",
            )),
            (AskNet::Jumeau, packages) => Ok(Net::Jumeau { packages }),
        }
    }
}

fn debug_policy(ctx: &ApiContext) -> DebugPolicy {
    ctx.state
        .read()
        .list(Kind::Policy, None)
        .into_iter()
        .find_map(|v| match &v.value {
            Object::Policy(p) => Some(p.debug.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn tools(policy: DebugPolicy, trace: bool, asked: &[String]) -> Result<Vec<Tools>, Refusal> {
    if asked.is_empty() {
        let image = if trace {
            policy.trace_tools.or(policy.tools)
        } else {
            policy.tools
        };
        let image = image.ok_or_else(|| {
            refuse(
                StatusCode::CONFLICT,
                "R1002",
                "aucune image d'outils n'est configurée",
                Some(
                    "ajoutez à la policy `[debug]` puis `outils = \"registre/image@sha256:…\"`, \
                     ou choisissez une image avec `--outils`",
                ),
            )
        })?;
        return Ok(vec![Tools {
            image,
            anywhere: true,
        }]);
    }
    asked
        .iter()
        .map(|t| match t.parse::<ImageRef>() {
            Ok(image) => Ok(Tools {
                image,
                anywhere: false,
            }),
            Err(e) => Err(malformed(
                e.to_string(),
                Some("par exemple `--outils docker.io/library/alpine@sha256:<empreinte>`"),
            )),
        })
        .collect()
}

/// Seuls les secrets faits pour le débogage peuvent entrer dans une session.
fn debug_secrets(ctx: &ApiContext, ns: &NamespacePath, asked: &[Name]) -> Result<(), Refusal> {
    let state = ctx.state.read();
    for name in asked {
        let key = ObjectKey {
            kind: Kind::Secret,
            namespace: ns.clone(),
            name: name.clone(),
        };
        let ok = matches!(
            state.get(&key).map(|v| &v.value),
            Some(Object::Secret(s)) if s.usage == Usage::Debug
        );
        if !ok {
            return Err(refuse(
                StatusCode::FORBIDDEN,
                "R1005",
                format!("`{name}` n'est pas un secret de débogage de `{ns}`"),
                Some("une session ne reçoit que des secrets déclarés avec `usage = \"debug\"`"),
            ));
        }
    }
    Ok(())
}

/// Secrets de débogage qui remplacent ceux du service dans une copie. Jamais
/// un vrai secret : s'il en manque un seul, pas de copie.
fn replacements(ctx: &ApiContext, svc: &ServiceSpec) -> Result<BTreeMap<Name, Name>, Refusal> {
    plain_secrets(svc)?;
    let mut known = BTreeMap::new();
    for v in ctx
        .state
        .read()
        .list(Kind::Secret, Some(&svc.namespace))
        .into_iter()
        .rev()
    {
        if let Object::Secret(s) = &v.value
            && s.namespace == svc.namespace
            && s.usage == Usage::Debug
            && let Some(real) = &s.replaces
        {
            known.insert(real.clone(), s.name.clone());
        }
    }
    let used = secrets_of(svc);
    let missing: Vec<&Name> = used
        .iter()
        .copied()
        .filter(|n| !known.contains_key(*n))
        .collect();
    if missing.is_empty() {
        return Ok(used
            .into_iter()
            .map(|n| (n.clone(), known[n].clone()))
            .collect());
    }
    let list: Vec<String> = missing.iter().map(|n| format!("`{n}`")).collect();
    let objects: Vec<String> = missing
        .iter()
        .map(|n| {
            format!(
                "api = \"ruche/v1\"\nkind = \"secret\"\nname = \"{n}-debug\"\nnamespace = \"{}\"\nusage = \"debug\"\nremplace = \"{n}\"\nvaleur = \"…\"",
                svc.namespace
            )
        })
        .collect();
    Err(refuse(
        StatusCode::CONFLICT,
        "R1010",
        format!(
            "aucun secret de débogage ne remplace {} : une copie ne reçoit jamais les vrais secrets",
            list.join(", ")
        ),
        Some(&format!(
            "écrivez un fichier par secret, puis `ruche apply -f` :\n\n{}",
            objects.join("\n\n")
        )),
    ))
}

/// Une valeur écrite en clair n'a pas de remplaçant : la copie la montrerait
/// à qui n'a que le droit `debug`.
fn plain_secrets(svc: &ServiceSpec) -> Result<(), Refusal> {
    let plain: Vec<&String> = svc
        .env
        .iter()
        .filter(|(k, v)| matches!(v, EnvValue::Plain(p) if looks_secret(k, p)))
        .map(|(k, _)| k)
        .collect();
    if plain.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = plain.iter().map(|k| format!("`{k}`")).collect();
    let lines: Vec<String> = plain
        .iter()
        .map(|k| {
            let name = k.to_ascii_lowercase().replace('_', "-");
            format!("{k} = {{ secret = \"{name}\" }}")
        })
        .collect();
    Err(refuse(
        StatusCode::CONFLICT,
        "R1010",
        format!(
            "{} : secret écrit en clair dans `[env]`, une copie le montrerait",
            list.join(", ")
        ),
        Some(&format!(
            "rangez chaque valeur dans un objet `secret`, puis écrivez dans le service :\n\n{}",
            lines.join("\n")
        )),
    ))
}

/// Une copie ne doit pas pousser le nœud à manquer de mémoire.
fn room(ctx: &ApiContext, svc: &ServiceSpec) -> Result<(), Refusal> {
    const MIB: u64 = 1024 * 1024;
    let need = svc.resources.memory.0 + SESSION_MEMORY;
    match ctx.debugger.memory_available() {
        Some(free) if free < need => Err(refuse(
            StatusCode::INSUFFICIENT_STORAGE,
            "R1011",
            format!(
                "mémoire insuffisante pour une copie : {} Mio libres, il en faut {}",
                free / MIB,
                need / MIB
            ),
            Some("libérez de la mémoire sur le nœud, ou réduisez `memory` du service"),
        )),
        _ => Ok(()),
    }
}

/// Ce que demande une route à bascule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// `…/session` : conteneur d'outils.
    Session,
    /// `…/session` avec une clé : traçage de l'instance réelle.
    Trace,
    /// `…/capture` : en-têtes du trafic d'une instance, en pcap.
    Capture,
}

impl Mode {
    /// Droit demandé, à l'ouverture et jusqu'à la fin.
    fn right(self) -> Right {
        match self {
            Mode::Trace => Right::DebugTracer,
            Mode::Session | Mode::Capture => Right::Debug,
        }
    }

    /// Actions inscrites à l'audit à l'ouverture et à la fin.
    fn actions(self) -> (&'static str, &'static str) {
        match self {
            Mode::Session => ("debug-ouverture", "debug-fermeture"),
            Mode::Trace => ("trace-ouverture", "trace-fin"),
            Mode::Capture => ("debug-capture", "debug-capture-fin"),
        }
    }
}

/// Ce que le nœud doit ouvrir.
enum Work {
    /// Avec ce que l'audit d'un traçage retient en plus.
    Session(Box<SessionSpec>, Value),
    Capture {
        instance: String,
        ttl: Duration,
    },
}

impl Work {
    fn details(&self, id: &str) -> Value {
        match self {
            Work::Session(s, more) => opening(s, more),
            Work::Capture { instance, ttl } => json!({
                "session": id,
                "instance": instance,
                "ttl": ttl.as_secs(),
            }),
        }
    }

    async fn open(self, ctx: &ApiContext) -> Result<Live, OpenError> {
        match self {
            Work::Session(s, more) => {
                if let Some(seen) = more["exposes"].as_object() {
                    let noted = crate::secret::expose(ctx, &s.service.namespace, seen);
                    noted.await.map_err(OpenError)?;
                }
                ctx.debugger.open(*s).await
            }
            Work::Capture { instance, ttl } => ctx.debugger.capture(&instance, ttl),
        }
    }
}

/// `POST /v1/debug/<namespace>/<service>/{session,capture}`
pub(crate) async fn open(
    mut mode: Mode,
    ctx: &ApiContext,
    who: Who,
    ns: &NamespacePath,
    name: &Name,
    mut req: Request<Incoming>,
) -> Response<Body> {
    // Abonné avant le premier contrôle : aucun retrait ne passe entre les deux.
    let changes = ctx.state.bus().subscribe(NamespaceFilter::All);
    let id = &who();
    let target = format!("{}/{ns}/{name}", Kind::Service.as_str());
    let wants = req.headers().get(UPGRADE).map(HeaderValue::as_bytes) == Some(PROTOCOL.as_bytes());
    let upgrade = hyper::upgrade::on(&mut req);
    let body = match read_json(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if mode == Mode::Session && body["tracer"] == true {
        mode = Mode::Trace;
    }
    let action = mode.actions().0;
    let scribe = Arc::new(Scribe {
        ctx: ctx.clone(),
        id: id.clone(),
        target: target.clone(),
        session: OnceLock::new(),
        broken: Notify::new(),
    });
    match prepare(mode, &scribe, ns, name, wants, body) {
        Ok((slot, work)) => {
            // Hors de cette requête : même si le poste part maintenant, la
            // session est fermée et sa fin inscrite.
            let (reply, answer) = oneshot::channel();
            let watched = Watched {
                right: mode.right(),
                namespace: ns.clone(),
                person: id.person.clone(),
                who,
                changes,
                cut: slot.cut.clone(),
            };
            tokio::spawn(run(mode, scribe, slot, work, upgrade, reply, watched));
            answer.await.unwrap_or_else(|_| {
                crate::server::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "session interrompue",
                    None,
                )
            })
        }
        Err(r) => {
            refused(ctx, id, action, &target, json!({ "raison": r.code })).await;
            r.response
        }
    }
}

/// Ce qui peut mettre fin à une session avant l'heure.
struct Watched {
    right: Right,
    namespace: NamespacePath,
    person: Option<Name>,
    who: Who,
    changes: Subscription,
    cut: watch::Receiver<Option<String>>,
}

impl Watched {
    /// Attend une révocation, ou le retrait du droit ou de la personne.
    async fn ended(mut self) -> String {
        loop {
            if let Some(why) = self.cut.borrow_and_update().clone() {
                return why;
            }
            let id = (self.who)();
            if id.person != self.person || may_debug(&id, self.right, &self.namespace).is_err() {
                return "droit de débogage retiré : session coupée".into();
            }
            tokio::select! {
                // L'émetteur vit autant que la place de la session.
                Ok(()) = self.cut.changed() => {}
                () = rights_changed(&mut self.changes) => {}
            }
        }
    }
}

async fn rights_changed(changes: &mut Subscription) {
    loop {
        match changes.recv().await {
            Event::Changed { key, .. } | Event::Deleted { key, .. }
                if !matches!(key.kind, Kind::Droit | Kind::Personne) => {}
            _ => return,
        }
    }
}

/// `POST /v1/debug/<namespace>/<service>/revocation` : coupe les sessions et
/// annule les clés pas encore utilisées.
pub(crate) async fn revoke(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    const ACTION: &str = "debug-revocation";
    let target = format!("{}/{ns}/{name}", Kind::Service.as_str());
    if !is_admin(id, ns) {
        let details = json!({ "raison": "R1024" });
        refused(ctx, id, ACTION, &target, details).await;
        return coded(
            StatusCode::FORBIDDEN,
            "R1024",
            format!("{} n'est pas administrateur de `{ns}`", id.name),
            Some("un administrateur du namespace peut révoquer"),
        );
    }
    // Couper passe avant la trace : un audit en panne ne doit pas laisser une
    // session ouverte.
    let keys = ctx.keys.revoke(ns, name);
    let why = format!("session révoquée par {}", id.name);
    let sessions = ctx.sessions.cut(ns, name, &why);
    let done = json!({ "sessions": sessions, "cles": keys });
    match commit(ctx, id, ACTION, &target, Outcome::Ok, Some(done.clone())).await {
        Ok(_) => json_body(StatusCode::OK, done),
        Err(e) => coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "R1201",
            format!(
                "{sessions} sessions coupées et {keys} clés annulées, mais rien d'inscrit : {e}"
            ),
            Some("vérifiez la place libre et l'état du disque du nœud"),
        ),
    }
}

/// `GET /v1/debug/sessions` : ses sessions, et celles des namespaces dont
/// l'appelant est administrateur.
pub(crate) fn list(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    let live = ctx.sessions.live();
    let seen = live
        .iter()
        .filter(|(_, e)| e.actor == id.name || is_admin(id, &e.namespace));
    let all: Vec<Value> = seen
        .map(|(session, e)| {
            json!({
                "session": session,
                "genre": e.genre,
                "personne": e.actor,
                "service": format!("{}/{}", e.namespace, e.service),
                "instance": e.instance,
                "depuis": e.since.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            })
        })
        .collect();
    json_body(StatusCode::OK, json!({ "sessions": all }))
}

/// Écrit à l'audit au nom d'une session.
struct Scribe {
    ctx: ApiContext,
    id: Identity,
    target: String,
    session: OnceLock<String>,
    /// L'audit n'a pas pu écrire : la session doit finir.
    broken: Notify,
}

impl Scribe {
    /// Inscrit ce qui va se passer. `false` : rien ne doit se passer.
    async fn write(&self, action: &str, mut details: Value) -> bool {
        details["session"] = json!(self.session.get());
        let (ctx, id) = (&self.ctx, &self.id);
        let done = commit(ctx, id, action, &self.target, Outcome::Ok, Some(details));
        match done.await {
            Ok(_) => true,
            Err(e) => {
                ruche_journal::error!("{e} ({action} {}, {})", self.target, id.name);
                self.broken.notify_one();
                false
            }
        }
    }

    /// Témoin des programmes de la session.
    fn temoin(self: &Arc<Self>) -> Temoin {
        let me = self.clone();
        Temoin::new(move |p| {
            let me = me.clone();
            Box::pin(async move {
                let mut details = json!({ "programme": p.path, "arguments": p.args });
                if p.truncated {
                    details["coupe"] = json!(true);
                }
                me.write("trace-programme", details).await
            })
        })
    }
}

/// Accès à l'instance réelle : droit, accord du service, puis clé.
/// Renvoie la place, le temps restant à la clé et ce que l'audit retient.
fn redeem(
    ctx: &ApiContext,
    id: &Identity,
    svc: &ServiceSpec,
    ask: &Ask,
) -> Result<(Slot, Duration, Value), Refusal> {
    let grant = may_debug(id, Right::DebugTracer, &svc.namespace)
        .map_err(denied)?
        .ok_or_else(|| denied(format!("{} n'a pas le droit `debug-tracer`", id.name)))?;
    let person = person_of(id).map_err(|response| Refusal {
        code: "R1115",
        response,
    })?;
    let running = pick(ctx, svc, ask.instance.as_deref())?;
    traceable(svc, &running)?;
    // Avant la clé : un refus ici ne la consomme pas.
    let slot = ctx
        .sessions
        .reserve(TRACE, id, svc, Some(running.id.clone()))?;
    let bad = |e: String| {
        refuse(
            StatusCode::FORBIDDEN,
            "R1023",
            e,
            Some("relancez `ruche debug --tracer` : chaque session demande une clé neuve"),
        )
    };
    let key = ask.cle.as_deref().unwrap_or("");
    let claims = ctx
        .keys
        .redeem(&svc.namespace, &running.id, key)
        .map_err(|e| bad(e.to_string()))?;
    if claims.person != *person || claims.service != svc.name {
        return Err(bad("clé de traçage émise pour quelqu'un d'autre".into()));
    }
    let left = Duration::from_secs(claims.expires.saturating_sub(ctx.keys.now()));
    let state = ctx.state.read();
    let used: BTreeMap<&Name, u64> = secrets_of(svc)
        .into_iter()
        .filter_map(|n| {
            let key = ObjectKey {
                kind: Kind::Secret,
                namespace: svc.namespace.clone(),
                name: n.clone(),
            };
            Some((n, state.get(&key)?.revision))
        })
        .collect();
    let more = json!({
        "personne": person,
        "uid": id.uid,
        "mfa": "totp",
        "droit": grant_json(grant),
        "cle": fingerprint(key),
        "expire": claims.expires,
        "image": svc.image.reference,
        "exposes": used,
    });
    Ok((slot, left, more))
}

/// Secrets que reçoit un service, en variables ou en fichiers.
pub(crate) fn secrets_of(svc: &ServiceSpec) -> BTreeSet<&Name> {
    let env = svc.env.values().filter_map(|v| match v {
        EnvValue::Secret(n) => Some(n),
        EnvValue::Plain(_) => None,
    });
    env.chain(svc.secret_files.keys()).collect()
}

fn prepare(
    mode: Mode,
    scribe: &Arc<Scribe>,
    ns: &NamespacePath,
    name: &Name,
    wants: bool,
    body: Value,
) -> Result<(Slot, Work), Refusal> {
    let (ctx, id) = (&scribe.ctx, &scribe.id);
    may_debug(id, mode.right(), ns).map_err(denied)?;
    if !wants {
        return Err(malformed(
            format!("cette route demande `Upgrade: {PROTOCOL}`"),
            Some("ouvrez la session avec `ruche debug`"),
        ));
    }
    if mode == Mode::Capture {
        let ask: AskCapture = parse(body)?;
        let ttl = ttl(ask.ttl.as_deref(), CAPTURE_TTL)?;
        let svc = service(ctx, ns, name)?;
        let instance = pick(ctx, &svc, ask.instance.as_deref())?.id;
        let slot = ctx
            .sessions
            .reserve("capture", id, &svc, Some(instance.clone()))?;
        return Ok((slot, Work::Capture { instance, ttl }));
    }
    let ask = Ask::read(body)?;
    let mut ttl = ttl(ask.ttl.as_deref(), TTL)?;
    let svc = service(ctx, ns, name)?;
    let policy = debug_policy(ctx);
    let net = ask.net(&policy)?;
    let tools = tools(policy, ask.copie || ask.tracer, &ask.outils)?;
    debug_secrets(ctx, ns, &ask.secrets)?;
    let copy = if ask.copie {
        let r = replacements(ctx, &svc)?;
        room(ctx, &svc)?;
        Some(r)
    } else {
        None
    };
    let mut more = Value::Null;
    let mut until = None;
    let slot = if ask.tracer {
        let (slot, left, m) = redeem(ctx, id, &svc, &ask)?;
        ttl = ttl.min(left);
        until = Some(Instant::now() + ttl);
        more = m;
        slot
    } else if copy.is_some() {
        ctx.sessions.reserve("copie", id, &svc, None)?
    } else {
        let running = pick(ctx, &svc, ask.instance.as_deref())?;
        ctx.sessions
            .reserve("session", id, &svc, Some(running.id))?
    };
    let _ = scribe.session.set(slot.id.clone());
    let spec = SessionSpec {
        id: slot.id.clone(),
        service: svc,
        instance: slot.instance.clone(),
        tools,
        env: ask.env.into_iter().collect(),
        secrets: ask.secrets,
        net,
        ttl,
        until,
        copy,
        trace: ask.tracer.then(|| scribe.temoin()),
    };
    Ok((slot, Work::Session(Box::new(spec), more)))
}

fn opening(s: &SessionSpec, more: &Value) -> Value {
    let env: Vec<&str> = s.env.iter().map(|(k, _)| k.as_str()).collect();
    let tools: Vec<&str> = s.tools.iter().map(|t| t.image.reference.as_str()).collect();
    let mut v = json!({
        "session": s.id,
        "instance": s.instance,
        "outils": tools,
        "env": env,
        "secrets": s.secrets,
        "net": s.net.to_string(),
        "ttl": s.ttl.as_secs(),
    });
    if let Some(c) = &s.copy {
        v["copie"] = json!(c);
    }
    for (k, m) in more.as_object().into_iter().flatten() {
        v[k] = m.clone();
    }
    v
}

/// Vie d'une session : trace d'ouverture, ouverture, relais, trace de fin.
async fn run(
    mode: Mode,
    scribe: Arc<Scribe>,
    slot: Slot,
    work: Work,
    upgrade: OnUpgrade,
    reply: oneshot::Sender<Response<Body>>,
    watched: Watched,
) {
    let (opened, closed) = mode.actions();
    let (ctx, id, target) = (&scribe.ctx, &scribe.id, &scribe.target);
    let details = Some(work.details(&slot.id));
    if let Err(e) = commit(ctx, id, opened, target, Outcome::Ok, details).await {
        // L'ouverture est peut-être déjà inscrite ici : dire qu'elle n'a pas
        // eu lieu.
        let details = json!({ "session": slot.id, "raison": e.code() });
        refused(ctx, id, closed, target, details).await;
        let _ = reply.send(unavailable(&e));
        return;
    }
    let start = Instant::now();
    let lines = (mode == Mode::Trace).then_some(&*scribe);
    let (outcome, raison, code) = match work.open(ctx).await {
        Ok(live) => {
            let notice = lines.map(|_| ctx.audit.kept(&watched.namespace).to_string());
            let (raison, code) = serve(live, upgrade, reply, lines, watched, notice).await;
            (Outcome::Ok, raison, code)
        }
        Err(OpenError(e)) => {
            let r = refuse(
                StatusCode::BAD_GATEWAY,
                "R1009",
                format!("la session n'a pas pu s'ouvrir : {e}"),
                None,
            );
            let _ = reply.send(r.response);
            (Outcome::Erreur, e, 1)
        }
    };
    let details = json!({
        "session": slot.id,
        "raison": raison,
        "code": code,
        "duree": start.elapsed().as_secs(),
    });
    let done = commit(ctx, id, closed, target, outcome, Some(details));
    if let Err(e) = done.await {
        ruche_journal::error!("{e} ({closed} {target}, {})", id.name);
    }
}

async fn serve(
    live: Live,
    upgrade: OnUpgrade,
    reply: oneshot::Sender<Response<Body>>,
    lines: Option<&Scribe>,
    watched: Watched,
    notice: Option<String>,
) -> (String, i32) {
    let mut r = crate::server::json_body(StatusCode::SWITCHING_PROTOCOLS, Value::Null);
    *r.body_mut() = Body::default();
    r.headers_mut().clear();
    r.headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("upgrade"));
    r.headers_mut()
        .insert(UPGRADE, HeaderValue::from_static(PROTOCOL));
    // Poste déjà parti : la réponse n'arrive pas et la bascule échoue.
    let _ = reply.send(r);
    match upgrade.await {
        Ok(io) => relay(TokioIo::new(io), live, lines, watched, notice).await,
        Err(_) => gone(live, GONE).await,
    }
}

const GONE: &str = "poste déconnecté";
/// Longueur d'une ligne, au plus : au-delà, le terminal la couperait.
const LINE_MAX: usize = 4000;

/// Ferme la session et attend que le nœud ait tout nettoyé.
async fn gone(live: Live, raison: &str) -> (String, i32) {
    let Live { input, mut output } = live;
    drop(input);
    while output.recv().await.is_some() {}
    (raison.to_owned(), 1)
}

/// Trame à transmettre à la session. En traçage, une ligne est d'abord
/// inscrite à l'audit, et rien d'autre ne peut être tapé.
async fn typed(t: Trame, lines: Option<&Scribe>) -> Result<Trame, &'static str> {
    let Some(scribe) = lines else {
        return Ok(t);
    };
    match t {
        // Une touche de contrôle changerait la ligne après son inscription.
        Trame::Ligne(l) if l.len() > LINE_MAX || l.contains(char::is_control) => {
            Err("ligne refusée : trop longue, ou avec des caractères de contrôle")
        }
        Trame::Ligne(l) => {
            if !scribe.write("trace-ligne", json!({ "ligne": l })).await {
                return Err(NO_TRAIL);
            }
            Ok(Trame::Donnees((l + "\n").into_bytes()))
        }
        Trame::Donnees(_) => Err("en traçage, seules des lignes entières sont acceptées"),
        t => Ok(t),
    }
}

/// Saisie lue d'avance pendant que la session n'en prend plus.
const AHEAD: usize = 256 * 1024;

/// Remet une trame à la session. Pendant qu'elle fait attendre, on continue de
/// lire le poste : c'est le seul moyen de voir qu'il est parti.
async fn hand(
    rx: &mut (impl AsyncRead + Unpin),
    d: &mut Decodeur,
    input: &mpsc::Sender<Trame>,
    t: Trame,
) -> Result<(), &'static str> {
    let send = input.send(t);
    tokio::pin!(send);
    let mut buf = vec![0u8; 4096];
    loop {
        let sent = tokio::select! {
            biased;
            r = &mut send => r,
            n = rx.read(&mut buf), if d.attente() < AHEAD => match n {
                Ok(0) | Err(_) => return Err(GONE),
                Ok(n) => {
                    d.push(&buf[..n]);
                    continue;
                }
            },
            () = tokio::time::sleep(STALLED), if d.attente() >= AHEAD => {
                return Err("saisie trop longue : le programme ne la lit plus");
            }
        };
        return match sent {
            Ok(()) => Ok(()),
            // La session finit : sa clôture arrive de l'autre côté.
            Err(_) => std::future::pending().await,
        };
    }
}

const NO_TRAIL: &str = "l'audit ne peut plus écrire : session coupée";

async fn relay(
    io: impl AsyncRead + AsyncWrite,
    mut live: Live,
    lines: Option<&Scribe>,
    watched: Watched,
    notice: Option<String>,
) -> (String, i32) {
    let (mut rx, mut tx) = tokio::io::split(io);
    let input = live.input.clone();
    let up = async move {
        let mut d = Decodeur::default();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = match rx.read(&mut buf).await {
                Ok(0) | Err(_) => return GONE,
                Ok(n) => n,
            };
            d.push(&buf[..n]);
            loop {
                match d.suivante() {
                    Ok(Some(t)) => {
                        let t = match typed(t, lines).await {
                            Ok(t) => t,
                            Err(why) => return why,
                        };
                        if let Err(why) = hand(&mut rx, &mut d, &input, t).await {
                            return why;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => return GONE,
                }
            }
        }
    };
    let down = async {
        if let Some(n) = notice {
            let _ = tokio::time::timeout(STALLED, tx.write_all(&encode(&Trame::Avis(n)))).await;
        }
        while let Some(t) = live.output.recv().await {
            let sent = tokio::time::timeout(STALLED, async {
                tx.write_all(&encode(&t)).await?;
                tx.flush().await
            });
            let ok = matches!(sent.await, Ok(Ok(())));
            if let Trame::Cloture { raison, code } = t {
                let _ = tokio::time::timeout(STALLED, tx.shutdown()).await;
                return Ok((raison, code));
            }
            if !ok {
                return Err(GONE);
            }
        }
        Ok(("session interrompue".into(), 1))
    };
    let broken = async {
        match lines {
            Some(s) => s.broken.notified().await,
            None => std::future::pending().await,
        }
    };
    let end = tokio::select! {
        why = up => Err(why.to_owned()),
        r = down => r.map_err(str::to_owned),
        () = broken => Err(NO_TRAIL.to_owned()),
        why = watched.ended() => Err(why),
    };
    match end {
        Ok(r) => r,
        Err(why) => {
            let (raison, code) = gone(live, &why).await;
            if why != GONE {
                let end = encode(&Trame::Cloture {
                    raison: raison.clone(),
                    code,
                });
                let _ = tokio::time::timeout(STALLED, tx.write_all(&end)).await;
                let _ = tokio::time::timeout(STALLED, tx.shutdown()).await;
            }
            (raison, code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn endless_input_ends_instead_of_piling_up() {
        let (mut post, mut node) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move { while post.write_all(&[b'x'; 4096]).await.is_ok() {} });
        let (input, mut rx) = mpsc::channel(1);
        input.send(Trame::Fin).await.unwrap();
        let mut d = Decodeur::default();
        let start = tokio::time::Instant::now();
        let r = hand(&mut node, &mut d, &input, Trame::Fin).await;
        assert!(r.unwrap_err().contains("saisie"));
        assert!(start.elapsed() >= STALLED && d.attente() < AHEAD + 4096);
        // Un programme lent, mais qui lit, garde sa session.
        tokio::spawn(async move {
            tokio::time::sleep(STALLED / 2).await;
            let _ = rx.recv().await;
            std::future::pending::<()>().await;
            drop(rx);
        });
        assert!(hand(&mut node, &mut d, &input, Trame::Fin).await.is_ok());
    }
}
