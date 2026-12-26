//! Écriture de l'audit et consultation (`/v1/audit…`).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use hyper::{Response, StatusCode};
use ruche_audit::{
    AuditEntry, AuditError, AuditLog, Checkpoint, LoggedEntry, Outcome, VerifyReport,
};
use ruche_authz::{Identity, is_admin};
use ruche_core::NamespacePath;
use ruche_state::{Command, StateNode};
use serde_json::json;
use tokio::sync::Mutex;

use crate::server::{ApiContext, Body, coded, error, json_body};

/// Entrée écrite au démarrage quand le journal précédent est altéré.
const BROKEN: &str = "audit-rompu";
/// Entrées renvoyées au plus par une consultation.
const LIST_MAX: usize = 1000;

/// L'entrée n'a pas pu être rendue durable : l'action doit être refusée.
#[derive(Debug, Clone, thiserror::Error)]
pub enum TrailError {
    /// Écriture du fichier impossible.
    #[error("écriture du journal d'audit impossible : {0}")]
    Write(String),
    /// Point de contrôle non inscrit dans l'état.
    #[error("point de contrôle d'audit non inscrit : {0}")]
    State(String),
    /// Copie hors du nœud, demandée par le namespace, impossible.
    #[error("trace non copiée hors du nœud : {0}")]
    Copy(String),
}

impl TrailError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            TrailError::Copy(_) => "R1210",
            TrailError::Write(_) | TrailError::State(_) => "R1201",
        }
    }
}

/// Où vivent les traces d'un namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// Seulement sur ce nœud : aucun service de trace configuré.
    Locale,
    /// Copiées, mais la destination ne les protège pas de l'effacement.
    SansVerrou,
    /// Copiées et verrouillées pendant ce nombre de jours.
    Verrouillee {
        /// Jours.
        jours: u16,
    },
    /// Service de trace configuré, encore jamais utilisé par ce démon.
    Configuree,
}

impl Kept {
    /// Vrai si root sur ce nœud, ou le propriétaire du stockage, peut effacer.
    pub fn erasable(self) -> bool {
        matches!(self, Kept::Locale | Kept::SansVerrou)
    }
}

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Kept::Locale => {
                f.write_str("trace effaçable localement : aucune copie hors de ce nœud")
            }
            Kept::SansVerrou => {
                f.write_str("trace copiée hors du nœud, mais effaçable : verrouillage absent")
            }
            Kept::Verrouillee { jours } => {
                write!(f, "trace copiée hors du nœud, verrouillée {jours} jours")
            }
            Kept::Configuree => f.write_str("trace copiée hors du nœud"),
        }
    }
}

/// Le journal d'audit vu par le démon.
pub trait Trail: Send + Sync {
    /// Action ordinaire : synchronisée sur le disque, point de contrôle dans
    /// l'état toutes les 100 entrées. Renvoie le numéro de l'entrée.
    fn record(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>>;
    /// Action sensible : ne rend la main qu'une fois l'entrée sur le disque
    /// **et** son hachage validé dans l'état.
    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>>;
    /// Où vivent les traces de `ns`.
    fn kept(&self, _ns: &NamespacePath) -> Kept {
        Kept::Locale
    }
    /// Vérifie le journal jusqu'au dernier point de contrôle et au-delà, en
    /// passant chaque entrée à `f`.
    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError>;
}

/// Journal dans un fichier local, points de contrôle dans l'état.
pub struct FileTrail {
    path: PathBuf,
    state: Arc<StateNode>,
    log: Mutex<AuditLog>,
    /// Taille et dernière entrée confirmées, lisibles sans attendre une écriture.
    end: std::sync::Mutex<(u64, Option<Checkpoint>)>,
}

impl std::fmt::Debug for FileTrail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FileTrail").field(&self.path).finish()
    }
}

fn head(state: &StateNode) -> Option<Checkpoint> {
    let (seq, hash) = state.read().audit_head()?;
    Some(Checkpoint { seq, hash })
}

impl FileTrail {
    /// Ouvre le journal. S'il est altéré ou tronqué, il est mis de côté et un
    /// nouveau commence par une entrée qui le dit : Ruche démarre, mais la
    /// rupture ne s'efface plus.
    pub async fn open(path: &Path, state: Arc<StateNode>) -> Result<Arc<Self>, String> {
        let (log, broken) = match AuditLog::open_checked(path, head(&state)) {
            Ok(l) => (l, None),
            Err(e @ AuditError::Io { .. }) => return Err(e.to_string()),
            // Un périphérique (tests) n'a rien à mettre de côté.
            Err(e) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                let mut old = path.as_os_str().to_owned();
                old.push(format!(".rompu-{now}"));
                let old = PathBuf::from(old);
                std::fs::rename(path, &old).map_err(|e| format!("{} : {e}", path.display()))?;
                ruche_journal::error!("ATTENTION, {e} ; gardé dans {}", old.display());
                let log = AuditLog::open(path).map_err(|e| e.to_string())?;
                (log, Some((e, old)))
            }
        };
        let trail = Arc::new(FileTrail {
            path: path.to_owned(),
            state,
            end: std::sync::Mutex::new((log.len(), log.last())),
            log: Mutex::new(log),
        });
        if let Some((e, old)) = broken {
            trail
                .commit(AuditEntry {
                    at: SystemTime::now(),
                    actor: "ruche".into(),
                    action: BROKEN.into(),
                    target: "plateforme".into(),
                    outcome: Outcome::Erreur,
                    details: Some(json!({
                        "raison": e.to_string(),
                        "ancien_fichier": old.display().to_string(),
                    })),
                })
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(trail)
    }

    /// Inscrit la dernière entrée dans l'état : à l'arrêt du démon, pour
    /// qu'une fin de journal effacée entre-temps se voie au démarrage.
    pub async fn checkpoint(&self) {
        let log = self.log.lock().await;
        if let Some(Checkpoint { seq, hash }) = log.last() {
            let _ = self.state.write(Command::AuditHead { seq, hash }).await;
        }
    }

    async fn write(
        &self,
        e: AuditEntry,
        always_checkpoint: bool,
    ) -> Result<(u64, String), TrailError> {
        // Verrou gardé jusqu'à l'état : les points de contrôle y arrivent dans l'ordre.
        let mut log = self.log.lock().await;
        let out = log
            .append(e)
            .map_err(|e| TrailError::Write(e.to_string()))?;
        *self.end.lock().unwrap_or_else(|e| e.into_inner()) = (log.len(), log.last());
        if always_checkpoint || out.checkpoint.is_some() {
            let r = self
                .state
                .write(Command::AuditHead {
                    seq: out.seq,
                    hash: out.hash,
                })
                .await;
            if always_checkpoint {
                r.map_err(|e| TrailError::State(e.to_string()))?;
            }
        }
        Ok((out.seq, out.line))
    }

    /// Comme [`Trail::commit`], avec la ligne écrite en plus.
    pub async fn commit_line(&self, e: AuditEntry) -> Result<(u64, String), TrailError> {
        self.write(e, true).await
    }
}

impl Trail for FileTrail {
    fn record(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async { Ok(self.write(e, false).await?.0) })
    }

    fn commit(&self, e: AuditEntry) -> BoxFuture<'_, Result<u64, TrailError>> {
        Box::pin(async { Ok(self.write(e, true).await?.0) })
    }

    fn visit(&self, f: &mut dyn FnMut(LoggedEntry)) -> Result<VerifyReport, AuditError> {
        // La dernière entrée écrite par ce démon doit y être : plus strict que
        // le point de contrôle de l'état, vérifié à l'ouverture.
        let (len, last) = *self.end.lock().unwrap_or_else(|e| e.into_inner());
        ruche_audit::visit(&self.path, len, last, f)
    }
}

/// Réponse quand l'audit est indisponible : l'action n'a pas eu lieu.
pub(crate) fn unavailable(e: &TrailError) -> Response<Body> {
    coded(
        StatusCode::SERVICE_UNAVAILABLE,
        e.code(),
        format!("action refusée : {e}"),
        Some(match e {
            TrailError::Copy(_) => {
                "rien n'a été ouvert ; vérifiez la section `[trace]` du namespace et sa destination"
            }
            _ => "rien n'a été modifié ; vérifiez la place libre et l'état du disque du nœud",
        }),
    )
}

/// Namespace d'une cible `type/namespace/nom` ; `plateforme` pour le reste.
pub fn scope(target: &str) -> NamespacePath {
    let parts: Vec<&str> = target.split('/').collect();
    let ns = match parts.as_slice() {
        [_, ns @ .., _] if !ns.is_empty() => ns.join("/").parse().ok(),
        _ => None,
    };
    ns.unwrap_or_else(|| "plateforme".parse().expect("nom valide"))
}

fn forbidden(id: &Identity) -> Response<Body> {
    error(
        StatusCode::FORBIDDEN,
        format!("{} n'est administrateur d'aucun namespace", id.name),
        None,
    )
}

async fn scan<T: Send + 'static>(
    ctx: &ApiContext,
    start: T,
    mut each: impl FnMut(&mut T, LoggedEntry) + Send + 'static,
) -> Result<(VerifyReport, T), Response<Body>> {
    let trail = ctx.audit.clone();
    let r = tokio::task::spawn_blocking(move || {
        let mut acc = start;
        let r = trail.visit(&mut |e| each(&mut acc, e))?;
        Ok::<_, AuditError>((r, acc))
    })
    .await;
    match r {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(coded(
            StatusCode::CONFLICT,
            "R1202",
            e.to_string(),
            Some("gardez une copie du dossier de données avant toute autre action"),
        )),
        Err(e) => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            e.to_string(),
            None,
        )),
    }
}

/// `GET /v1/audit/verify`
pub(crate) async fn verify(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    if id.roles.iter().all(|b| !is_admin(id, &b.scope)) {
        return forbidden(id);
    }
    let r = scan(ctx, 0u64, |n, e| *n += u64::from(e.action == BROKEN)).await;
    match r {
        Ok((r, breaks)) => json_body(
            StatusCode::OK,
            json!({ "entrees": r.entries, "ruptures": breaks }),
        ),
        Err(r) => r,
    }
}

#[derive(Default)]
struct Filter {
    namespace: Option<NamespacePath>,
    service: Option<String>,
    action: Option<String>,
    since_ms: u64,
}

fn filter(query: &str) -> Result<Filter, String> {
    let mut f = Filter::default();
    for kv in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match k {
            "namespace" => {
                f.namespace = Some(v.parse().map_err(|e| format!("namespace `{v}` : {e}"))?);
            }
            "service" => f.service = Some(v.to_owned()),
            "action" => f.action = Some(v.to_owned()),
            "depuis" => {
                let d = ruche_config::parse_duration(v)
                    .ok_or_else(|| format!("durée `{v}` invalide, par exemple `24h`"))?;
                f.since_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .saturating_sub(d)
                    .as_millis() as u64;
            }
            _ => return Err(format!("filtre inconnu `{k}`")),
        }
    }
    Ok(f)
}

/// `GET /v1/audit?namespace=&service=&action=&depuis=` : les dernières entrées
/// des namespaces dont l'appelant est administrateur.
pub(crate) async fn list(ctx: &ApiContext, id: &Identity, query: &str) -> Response<Body> {
    if id.roles.iter().all(|b| !is_admin(id, &b.scope)) {
        return forbidden(id);
    }
    let f = match filter(query) {
        Ok(f) => f,
        Err(e) => return error(StatusCode::BAD_REQUEST, e, None),
    };
    let id = id.clone();
    let start = (VecDeque::<LoggedEntry>::new(), false);
    let r = scan(ctx, start, move |(out, cut), e| {
        let ns = scope(&e.target);
        let kept = is_admin(&id, &ns)
            && e.at_ms >= f.since_ms
            && f.namespace.as_ref().is_none_or(|n| ns.is_within(n))
            && f.action.as_ref().is_none_or(|a| *a == e.action)
            && f.service
                .as_ref()
                .is_none_or(|s| e.target == format!("service/{ns}/{s}"));
        if kept {
            if out.len() == LIST_MAX {
                out.pop_front();
                *cut = true;
            }
            out.push_back(e);
        }
    })
    .await;
    match r {
        Ok((_, (out, cut))) => json_body(StatusCode::OK, json!({ "entrees": out, "tronque": cut })),
        Err(r) => r,
    }
}
