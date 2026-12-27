//! Débogage : clés de traçage (`/v1/debug/<namespace>/<service>/cle`).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::{AuditEntry, Outcome};
use ruche_authz::{Grant, Identity, Right, Verb, may_debug};
use ruche_config::{Kind, Object, ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_debug::cle::{self, Authority, Claims, KeyError, KeyRegistry};
use ruche_debug::ps::Proc;
use ruche_state::{Command, StateNode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::audit::unavailable;
use crate::inspect::SignalError;
use crate::mfa::{Clock, person_of, system_clock};
use crate::server::{
    ApiContext, Body, Refusals, Sealer, coded, commit, json_body, read_json, verb_check,
};
use crate::session::{Live, OpenError, SessionSpec};

/// Une instance en marche, vue par le débogage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// Identifiant.
    pub id: String,
    /// Accord de traçage au moment de sa création.
    pub trace: bool,
}

/// Ce que le nœud sait faire pour le débogage.
pub trait Debugger: Send + Sync {
    /// Instances en marche d'un service, triées.
    fn running(&self, ns: &NamespacePath, service: &Name) -> Vec<Running>;
    /// Processus d'une instance, sans leurs arguments.
    fn processes(&self, instance: &str) -> Vec<Proc>;
    /// Envoie `SIGQUIT` au programme de l'instance, s'il l'intercepte.
    fn quit(&self, instance: &str) -> Result<(), SignalError>;
    /// Mémoire que le nœud peut encore donner, en octets, s'il le sait.
    fn memory_available(&self) -> Option<u64>;
    /// Capture les en-têtes du trafic d'une instance, au format pcap.
    fn capture(&self, instance: &str, ttl: Duration) -> Result<Live, OpenError>;
    /// Ouvre une session à côté d'une instance.
    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<Live, OpenError>>;
}

/// Nœud sans conteneurs : aucune instance.
#[derive(Debug, Clone, Copy)]
pub struct NoDebugger;

impl Debugger for NoDebugger {
    fn running(&self, _ns: &NamespacePath, _service: &Name) -> Vec<Running> {
        vec![]
    }

    fn processes(&self, _instance: &str) -> Vec<Proc> {
        vec![]
    }

    fn quit(&self, _instance: &str) -> Result<(), SignalError> {
        Err(SignalError::Gone)
    }

    fn memory_available(&self) -> Option<u64> {
        None
    }

    fn capture(&self, _instance: &str, _ttl: Duration) -> Result<Live, OpenError> {
        Err(OpenError("ce serveur ne lance pas de conteneurs".into()))
    }

    fn open(&self, _spec: SessionSpec) -> BoxFuture<'_, Result<Live, OpenError>> {
        Box::pin(async { Err(OpenError("ce serveur ne lance pas de conteneurs".into())) })
    }
}

/// Autorité de traçage d'un namespace, telle que rangée dans l'état.
#[derive(Serialize, Deserialize)]
struct StoredAuthority {
    public: [u8; 32],
    sealed: Vec<u8>,
}

/// Émission et consommation des clés de traçage.
pub struct TraceKeys {
    state: Arc<StateNode>,
    sealer: Arc<dyn Sealer>,
    clock: Clock,
    registry: std::sync::Mutex<KeyRegistry>,
    /// Une seule création d'autorité à la fois.
    creating: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for TraceKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceKeys").finish_non_exhaustive()
    }
}

const LABEL: &str = "trace-ca";

fn blob(ns: &NamespacePath) -> String {
    format!("{LABEL}/{ns}")
}

impl TraceKeys {
    /// Avec l'horloge du système.
    pub fn new(state: Arc<StateNode>, sealer: Arc<dyn Sealer>) -> Arc<Self> {
        Self::with_clock(state, sealer, system_clock())
    }

    /// Avec une horloge choisie.
    pub fn with_clock(state: Arc<StateNode>, sealer: Arc<dyn Sealer>, clock: Clock) -> Arc<Self> {
        Arc::new(TraceKeys {
            state,
            sealer,
            clock,
            registry: std::sync::Mutex::default(),
            creating: tokio::sync::Mutex::new(()),
        })
    }

    fn stored(&self, ns: &NamespacePath) -> Option<StoredAuthority> {
        serde_json::from_slice(self.state.read().blob(&blob(ns))?).ok()
    }

    /// Autorité du namespace, créée et scellée au premier besoin.
    async fn authority(&self, ns: &NamespacePath) -> Result<Authority, String> {
        let _g = self.creating.lock().await;
        let locked = |_| "Ruche est verrouillé ou l'autorité de traçage est illisible".to_owned();
        if let Some(s) = self.stored(ns) {
            let seed = self
                .sealer
                .open_label(ns, LABEL, &s.sealed)
                .map_err(locked)?;
            return Authority::from_seed(&Zeroizing::new(seed)).map_err(|e| e.to_string());
        }
        self.sealer.prepare(ns).await.map_err(locked)?;
        let seed = Authority::new_seed().map_err(|e| e.to_string())?;
        let a = Authority::from_seed(&*seed).map_err(|e| e.to_string())?;
        let s = StoredAuthority {
            public: a.public(),
            sealed: self.sealer.seal_label(ns, LABEL, &*seed).map_err(locked)?,
        };
        self.state
            .write(Command::PutBlob {
                key: blob(ns),
                value: serde_json::to_vec(&s).map_err(|e| e.to_string())?,
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(a)
    }

    fn registry(&self) -> std::sync::MutexGuard<'_, KeyRegistry> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Signe une clé. Elle ne vaut rien tant que [`TraceKeys::activate`] n'a
    /// pas été appelé, une fois l'entrée d'audit validée.
    async fn sign(
        &self,
        person: &Name,
        svc: &ServiceSpec,
        instance: &str,
        grant: &Grant,
    ) -> Result<(String, Claims), String> {
        let a = self.authority(&svc.namespace).await?;
        let c = Claims::new(
            person.clone(),
            svc.namespace.clone(),
            svc.name.clone(),
            instance.to_owned(),
            grant.by.clone(),
            (self.clock)(),
        )
        .map_err(|e| e.to_string())?;
        Ok((cle::sign(&a, &c), c))
    }

    fn activate(&self, c: &Claims) {
        self.registry().issued(c, (self.clock)());
    }

    /// Révoque les clés pas encore utilisées d'un service.
    pub(crate) fn revoke(&self, ns: &NamespacePath, service: &Name) -> usize {
        self.registry()
            .revoke(|c| c.namespace == *ns && c.service == *service)
    }

    /// Heure qui fait foi pour les clés.
    pub(crate) fn now(&self) -> u64 {
        (self.clock)()
    }

    /// Vérifie et consomme une clé pour ouvrir une session sur `instance`.
    pub fn redeem(
        &self,
        ns: &NamespacePath,
        instance: &str,
        text: &str,
    ) -> Result<Claims, KeyError> {
        let public = self.stored(ns).ok_or(KeyError::Invalid)?.public;
        let now = (self.clock)();
        let c = cle::verify(&public, text, instance, now)?;
        self.registry().redeem(&c, now)?;
        Ok(c)
    }
}

/// Refus d'une demande de débogage : réponse et code inscrit à l'audit.
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) response: Response<Body>,
}

pub(crate) fn refuse(
    status: StatusCode,
    code: &'static str,
    msg: impl Into<String>,
    help: Option<&str>,
) -> Refusal {
    Refusal {
        code,
        response: coded(status, code, msg, help),
    }
}

/// Service déclaré ; `404` sinon.
pub(crate) fn service(
    ctx: &ApiContext,
    ns: &NamespacePath,
    name: &Name,
) -> Result<ServiceSpec, Refusal> {
    let key = ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone(),
        name: name.clone(),
    };
    match ctx.state.read().get(&key).map(|v| &v.value) {
        Some(Object::Service(s)) => Ok(s.clone()),
        _ => Err(refuse(
            StatusCode::NOT_FOUND,
            "R1003",
            format!("`{key}` n'existe pas"),
            None,
        )),
    }
}

/// Instance demandée, ou la première en marche.
pub(crate) fn pick(
    ctx: &ApiContext,
    svc: &ServiceSpec,
    wanted: Option<&str>,
) -> Result<Running, Refusal> {
    let all = ctx.debugger.running(&svc.namespace, &svc.name);
    let found = match wanted {
        Some(w) => all.iter().find(|r| r.id == w),
        None => all.first(),
    };
    found.cloned().ok_or_else(|| {
        let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
        let help = if ids.is_empty() {
            format!(
                "déboguez une copie : `ruche debug {} -n {} --copie`",
                svc.name, svc.namespace
            )
        } else {
            format!("instances en marche : {}", ids.join(", "))
        };
        refuse(
            StatusCode::NOT_FOUND,
            "R1003",
            match wanted {
                Some(w) => format!("l'instance `{w}` n'est pas en marche"),
                None => format!("aucune instance de `{}` n'est en marche", svc.name),
            },
            Some(&help),
        )
    })
}

/// Qui a donné un droit, et quand.
pub(crate) fn grant_json(g: &Grant) -> Value {
    let le = g.at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    json!({ "par": g.by, "le": le })
}

/// Accord de traçage : celui du service et celui de l'instance en marche.
pub(crate) fn traceable(svc: &ServiceSpec, r: &Running) -> Result<(), Refusal> {
    let msg = if !svc.trace {
        format!("le service `{}` n'autorise pas le traçage", svc.name)
    } else if !r.trace {
        format!("l'instance `{}` a été lancée sans accord de traçage", r.id)
    } else {
        return Ok(());
    };
    Err(refuse(
        StatusCode::FORBIDDEN,
        "R1021",
        msg,
        Some(
            "ajoutez `trace = \"autorise\"` au service et appliquez-le : une instance neuve remplace l'ancienne",
        ),
    ))
}

pub(crate) fn denied(e: String) -> Refusal {
    refuse(
        StatusCode::FORBIDDEN,
        "R1001",
        e,
        Some("un administrateur du namespace l'accorde avec un objet `droit`"),
    )
}

/// `POST /v1/debug/<namespace>/<service>/cle`
pub(crate) async fn key(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    req: Request<Incoming>,
) -> Response<Body> {
    let body = match read_json(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let target = format!("{}/{ns}/{name}", Kind::Service.as_str());
    match request_key(ctx, id, ns, name, &body, &target).await {
        Ok(v) => json_body(StatusCode::OK, v),
        Err(r) => {
            let details = json!({ "raison": r.code });
            refused(ctx, id, "debug-cle", &target, details).await;
            r.response
        }
    }
}

/// Inscrit un refus. Si la copie hors du nœud vient d'échouer, elle n'est pas
/// tentée une seconde fois.
pub(crate) async fn refused(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    target: &str,
    details: Value,
) {
    if !Refusals::admit(ctx, id) {
        return;
    }
    let e = AuditEntry {
        at: SystemTime::now(),
        actor: id.name.clone(),
        action: action.to_owned(),
        target: target.to_owned(),
        outcome: Outcome::Refus,
        details: crate::acces::origine(id, Some(details)),
    };
    let done = if e.details.as_ref().is_some_and(|d| d["raison"] == "R1210") {
        ctx.audit.record(e).await
    } else {
        ctx.audit.commit(e).await
    };
    if let Err(e) = done {
        ruche_journal::error!("{e} ({action} {target}, {})", id.name);
    }
}

/// Services traçables dont la trace peut être effacée, parmi ceux que
/// l'appelant peut lire.
pub(crate) fn erasable(ctx: &ApiContext, id: &Identity) -> Vec<String> {
    let all: Vec<ObjectKey> = ctx
        .state
        .read()
        .list(Kind::Service, None)
        .into_iter()
        .filter(|v| matches!(&v.value, Object::Service(s) if s.trace))
        .map(|v| v.value.key())
        .filter(|k| verb_check(id, Verb::Read, k).is_ok())
        .collect();
    all.into_iter()
        .filter(|k| ctx.audit.kept(&k.namespace).erasable())
        .map(|k| format!("{}/{}", k.namespace, k.name))
        .collect()
}

async fn request_key(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    body: &Value,
    target: &str,
) -> Result<Value, Refusal> {
    let grant = may_debug(id, Right::DebugTracer, ns)
        .map_err(denied)?
        .ok_or_else(|| denied(format!("{} n'a pas le droit `debug-tracer`", id.name)))?;
    let person = person_of(id).map_err(|response| Refusal {
        code: "R1115",
        response,
    })?;
    let svc = service(ctx, ns, name)?;
    let instance = pick(ctx, &svc, body["instance"].as_str())?;
    traceable(&svc, &instance)?;
    let oublis = ctx.acces.oublis();
    ctx.mfa
        .verify(person, body["code"].as_str().unwrap_or(""))
        .await
        .map_err(|e| Refusal {
            code: e.code(),
            response: e.response(),
        })?;
    // À distance, ouvrir la session demanderait sinon un second code.
    if let Some(d) = &id.distance {
        ctx.acces.ouvrir(person, &d.cle, oublis);
    }
    let failed = |e: String| refuse(StatusCode::SERVICE_UNAVAILABLE, "R1020", e, None);
    let (text, claims) = ctx
        .keys
        .sign(person, &svc, &instance.id, grant)
        .await
        .map_err(failed)?;
    let details = json!({
        "instance": instance.id,
        "mfa": "totp",
        "droit": grant_json(grant),
        "cle": cle::fingerprint(&text),
        "expire": claims.expires,
    });
    commit(ctx, id, "debug-cle", target, Outcome::Ok, Some(details))
        .await
        .map_err(|e| Refusal {
            code: e.code(),
            response: unavailable(&e),
        })?;
    ctx.keys.activate(&claims);
    Ok(json!({ "cle": text, "instance": instance.id, "expire": claims.expires }))
}
