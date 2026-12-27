//! Demandes à distance : ce que la clé permet seule, ce qui demande en plus
//! un code du téléphone, et la trace de l'origine dans l'audit.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ruche_audit::Outcome;
use ruche_authz::Identity;
use ruche_config::Kind;
use ruche_core::{CleAdmin, Name};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::audit::unavailable;
use crate::mfa::{Clock, MfaRefusal, system_clock};
use crate::server::{
    ApiContext, Body, HEADERS, Who, coded, commit, json_body, logged, note, platform, read_json,
};

/// Durée pendant laquelle un code permet de modifier.
const SESSION: u64 = 8 * 3600;
/// Âge maximal du code pour une action grave.
const GRAVE: u64 = 5 * 60;

/// Heure du dernier code accepté, par personne et par clé. En mémoire : un
/// redémarrage de Ruche redemande un code.
pub struct Acces {
    clock: Clock,
    codes: Mutex<Codes>,
}

#[derive(Default)]
struct Codes {
    acceptes: HashMap<(Name, String), u64>,
    /// Avance à chaque oubli : un code vérifié juste avant ne compte plus.
    oublis: u64,
}

impl std::fmt::Debug for Acces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Acces").finish_non_exhaustive()
    }
}

impl Default for Acces {
    fn default() -> Self {
        Acces {
            clock: system_clock(),
            codes: Mutex::default(),
        }
    }
}

impl Acces {
    /// Avec une horloge choisie.
    pub fn with_clock(clock: Clock) -> Arc<Self> {
        Arc::new(Acces {
            clock,
            codes: Mutex::default(),
        })
    }

    fn codes(&self) -> std::sync::MutexGuard<'_, Codes> {
        self.codes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// À lire avant de vérifier un code, puis à rendre à [`Self::ouvrir`].
    pub(crate) fn oublis(&self) -> u64 {
        self.codes().oublis
    }

    /// Retient un code accepté ; faux si un téléphone ou une clé a été oublié
    /// depuis la lecture de `oublis`.
    pub(crate) fn ouvrir(&self, personne: &Name, cle: &str, oublis: u64) -> bool {
        let now = (self.clock)();
        let mut c = self.codes();
        if c.oublis != oublis {
            return false;
        }
        c.acceptes.retain(|_, t| recent(*t, now, SESSION));
        c.acceptes.insert((personne.clone(), cle.to_owned()), now);
        true
    }

    /// Vrai si le dernier code de cette clé a moins de `max` secondes.
    fn ouvert(&self, personne: &Name, cle: &str, max: u64) -> bool {
        let t = self
            .codes()
            .acceptes
            .get(&(personne.clone(), cle.to_owned()))
            .copied();
        t.is_some_and(|t| recent(t, (self.clock)(), max))
    }

    /// Oublie les codes d'une personne, sauf ceux des clés `gardees`. À
    /// appeler une fois le téléphone réinitialisé ou la clé retirée.
    pub(crate) fn oublier(&self, personne: &Name, gardees: &[CleAdmin]) {
        let gardees: Vec<String> = gardees.iter().map(CleAdmin::empreinte).collect();
        let mut c = self.codes();
        c.oublis += 1;
        c.acceptes
            .retain(|(p, cle), _| p != personne || gardees.contains(cle));
    }
}

/// Une horloge revenue en arrière ne prolonge rien.
fn recent(t: u64, now: u64, max: u64) -> bool {
    now.checked_sub(t).is_some_and(|age| age < max)
}

/// Sert l'API sur une connexion à distance déjà authentifiée. `who` est
/// appelée à chaque requête et doit rendre une identité avec son origine.
pub async fn serve_remote<S>(ctx: ApiContext, io: S, who: Arc<dyn Fn() -> Identity + Send + Sync>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let (ctx, who): (_, Who) = (ctx.clone(), who.clone());
        async move { Ok::<_, std::convert::Infallible>(logged(&ctx, who, req).await) }
    });
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS)
        .serve_connection(TokioIo::new(io), svc)
        .with_upgrades()
        .await;
}

/// Ajoute aux détails d'une entrée d'audit l'origine d'une demande à distance.
pub(crate) fn origine(id: &Identity, details: Option<Value>) -> Option<Value> {
    let Some(d) = &id.distance else {
        return details;
    };
    let mut v = details.unwrap_or_else(|| json!({}));
    if !v.is_object() {
        v = json!({ "details": v });
    }
    v["distance"] = json!({ "cle": d.cle, "adresse": d.adresse });
    Some(v)
}

/// Âge maximal du code pour cette demande ; `None` : la clé suffit.
fn exige(method: &Method, segs: &[&str]) -> Option<u64> {
    match (method, segs) {
        (&Method::GET, _)
        // Preuves à part : 2 parts, une invitation, ou un code du téléphone.
        | (_, ["unlock" | "acces"] | ["mfa", "enrolement" | "confirmation"])
        | (_, ["debug", .., "cle"])
        // Ne changent rien.
        | (_, ["images", "check" | "sbom"]) => None,
        // Donner une adresse à la carte demande plus : voir `noeud::card`.
        (_, ["noeuds", "carte"]) => Some(SESSION),
        (_, ["rekey" | "mfa" | "noeuds" | "rejoindre", ..]) => Some(GRAVE),
        (_, ["objects", kind, ..]) if Kind::parse(kind).is_some_and(grave) => Some(GRAVE),
        _ => Some(SESSION),
    }
}

fn grave(kind: Kind) -> bool {
    matches!(kind, Kind::Personne | Kind::Droit)
}

/// Contrôle une demande avant de la servir. Sans effet sur la machine même.
/// Un refus s'inscrit : une clé volée sans le téléphone laisse des traces.
pub(crate) async fn garde(
    ctx: &ApiContext,
    id: &Identity,
    method: &Method,
    segs: &[&str],
) -> Result<(), Response<Body>> {
    let r = controle(ctx, id, method, segs);
    if r.is_err() {
        inscrire(ctx, id, &format!("{method} /v1/{}", segs.join("/"))).await;
    }
    r
}

async fn inscrire(ctx: &ApiContext, id: &Identity, demande: &str) {
    let demande: String = demande.chars().take(200).collect();
    let details = json!({ "demande": demande });
    crate::debug::refused(ctx, id, "distance", "plateforme", details).await;
}

fn controle(
    ctx: &ApiContext,
    id: &Identity,
    method: &Method,
    segs: &[&str],
) -> Result<(), Response<Body>> {
    if id.distance.is_none() {
        return Ok(());
    }
    if id.person.is_none() {
        return Err(coded(
            StatusCode::FORBIDDEN,
            "R1602",
            "cette clé n'est plus déclarée",
            Some("un administrateur doit l'ajouter à `cles` dans votre `personne`"),
        ));
    }
    let toujours = matches!(
        (method, segs),
        (&Method::GET, ["status"]) | (&Method::POST, ["unlock"])
    );
    if ctx.sealer.is_locked() && !toujours {
        return Err(coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "R1601",
            "Ruche est verrouillé : à distance, seuls `status` et `unlock` répondent",
            Some("déverrouillez avec `ruche --sur <machine> unlock` (2 parts sur 3)"),
        ));
    }
    match exige(method, segs) {
        Some(max) => code_recent(ctx, id, max),
        None => Ok(()),
    }
}

/// Contrôle de plus, une fois l'objet lu : personnes et droits.
pub(crate) async fn garde_objet(
    ctx: &ApiContext,
    id: &Identity,
    kind: Kind,
) -> Result<(), Response<Body>> {
    if !grave(kind) {
        return Ok(());
    }
    garde_grave(ctx, id, &format!("apply {}", kind.as_str())).await
}

/// Exige un code tout récent, quand seule la demande lue dit qu'il en faut un.
pub(crate) async fn garde_grave(
    ctx: &ApiContext,
    id: &Identity,
    demande: &str,
) -> Result<(), Response<Body>> {
    let r = code_recent(ctx, id, GRAVE);
    if r.is_err() {
        inscrire(ctx, id, demande).await;
    }
    r
}

fn code_recent(ctx: &ApiContext, id: &Identity, max: u64) -> Result<(), Response<Body>> {
    let Some(d) = &id.distance else {
        return Ok(());
    };
    if id
        .person
        .as_ref()
        .is_some_and(|p| ctx.acces.ouvert(p, &d.cle, max))
    {
        return Ok(());
    }
    let msg = if max == GRAVE {
        "cette action demande un code du téléphone de moins de 5 minutes"
    } else {
        "modifier à distance demande un code du téléphone, valable 8 heures"
    };
    Err(coded(StatusCode::UNAUTHORIZED, "R1600", msg, None))
}

/// `POST /v1/acces` : donne un code du téléphone, qui permet de modifier.
pub(crate) async fn ouvrir(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let (Some(d), Some(person)) = (&id.distance, &id.person) else {
        return coded(
            StatusCode::BAD_REQUEST,
            "R1603",
            "aucun code n'est demandé sur la machine même",
            None,
        );
    };
    let body = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let t = format!("{}/{}/{person}", Kind::Personne.as_str(), platform());
    let code = body["code"].as_str().unwrap_or("");
    let oublis = ctx.acces.oublis();
    if let Err(e) = ctx.mfa.verify(person, code).await {
        note(ctx, id, "acces", &t, Outcome::Refus).await;
        return match e {
            MfaRefusal::Refused(ruche_debug::mfa::MfaError::NotEnrolled) => coded(
                StatusCode::FORBIDDEN,
                e.code(),
                e.to_string(),
                Some(
                    "sur la machine : `sudo ruche mfa inviter <personne>` ; puis ici : `ruche --sur <machine> mfa enroler`",
                ),
            ),
            e => e.response(),
        };
    }
    if let Err(e) = commit(ctx, id, "acces", &t, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    if !ctx.acces.ouvrir(person, &d.cle, oublis) {
        return coded(
            StatusCode::CONFLICT,
            "R1600",
            "un second facteur ou une clé vient de changer : ce code ne compte pas",
            Some("recommencez avec le code suivant"),
        );
    }
    json_body(StatusCode::OK, json!({ "valable_s": SESSION }))
}
