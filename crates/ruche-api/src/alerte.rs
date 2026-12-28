//! `/v1/alerte` : l'adresse à prévenir quand quelque chose ne va pas.

use std::sync::Arc;

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::server::{ApiContext, Body, error, json_body, note, platform, read_json, record};

/// Ce que l'on règle.
#[derive(Clone, Serialize, Deserialize)]
pub struct AlerteReglage {
    /// Adresse HTTPS ; contient souvent un jeton.
    pub adresse: String,
    /// `ntfy`, `discord`, `slack` ou `json` ; `None` : d'après l'adresse.
    #[serde(default)]
    pub forme: Option<String>,
    /// Codes à taire.
    #[serde(default)]
    pub sans: Vec<String>,
}

impl std::fmt::Debug for AlerteReglage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AlerteReglage({:?}, sans {:?})", self.forme, self.sans)
    }
}

/// Ce que l'on montre : jamais l'adresse entière.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlerteVue {
    /// Nom de la machine jointe.
    pub hote: String,
    /// Forme des messages.
    pub forme: String,
    /// Codes tus.
    pub sans: Vec<String>,
    /// Dernier envoi, en secondes depuis 1970.
    pub dernier: Option<u64>,
    /// Pourquoi il a échoué.
    pub erreur: Option<String>,
    /// Annonces pas encore parties.
    pub attente: usize,
}

/// Les alertes de cette machine.
pub trait Alertes: Send + Sync {
    /// `None` : aucune adresse.
    fn voir(&self) -> Option<AlerteVue>;
    /// Remplace le réglage, ou le retire. Écrit sur le disque.
    fn regler(&self, r: Option<AlerteReglage>) -> Result<(), String>;
    /// Envoie un message d'essai et attend la réponse, 20 s au plus.
    fn essayer(&self) -> Result<(), String>;
}

fn alertes(ctx: &ApiContext) -> Result<Arc<dyn Alertes>, Response<Body>> {
    let sans = || {
        let m = "ce serveur ne surveille rien";
        error(StatusCode::NOT_FOUND, m, None)
    };
    ctx.operator.alertes().ok_or_else(sans)
}

async fn admin(ctx: &ApiContext, id: &Identity, action: &str) -> Result<(), Response<Body>> {
    match authorize(id, Verb::Write, Kind::Policy, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => {
            note(ctx, id, action, "plateforme", Outcome::Refus).await;
            Err(error(StatusCode::FORBIDDEN, r, None))
        }
    }
}

/// Hors de l'exécuteur : le disque ou le réseau peuvent se taire.
async fn faire(
    a: Arc<dyn Alertes>,
    f: impl FnOnce(&dyn Alertes) -> Result<(), String> + Send + 'static,
) -> Result<(), Response<Body>> {
    let r = tokio::task::spawn_blocking(move || f(&*a)).await;
    let r = r.unwrap_or_else(|e| Err(e.to_string()));
    r.map_err(|e| error(StatusCode::UNPROCESSABLE_ENTITY, e, None))
}

fn vue(a: &dyn Alertes) -> Response<Body> {
    json_body(StatusCode::OK, json!({ "alerte": a.voir() }))
}

/// `GET /v1/alerte`
pub(crate) async fn read(
    ctx: &ApiContext,
    id: &Identity,
) -> Result<Response<Body>, Response<Body>> {
    admin(ctx, id, "alerte-read").await?;
    Ok(vue(&*alertes(ctx)?))
}

/// `PUT /v1/alerte`, ou `DELETE` : `req` absente.
pub(crate) async fn change(
    ctx: &ApiContext,
    id: &Identity,
    req: Option<Request<Incoming>>,
) -> Result<Response<Body>, Response<Body>> {
    let action = if req.is_some() {
        "alerte-set"
    } else {
        "alerte-remove"
    };
    admin(ctx, id, action).await?;
    let a = alertes(ctx)?;
    let r = match req {
        None => None,
        Some(req) => {
            let r = serde_json::from_value::<AlerteReglage>(read_json(req).await?);
            // L'erreur de serde citerait l'adresse.
            Some(r.map_err(|_| error(StatusCode::BAD_REQUEST, "réglage illisible", None))?)
        }
    };
    // Avant d'agir : pas de changement sans trace.
    record(ctx, id, action, "plateforme", Outcome::Ok)
        .await
        .map_err(|e| crate::audit::unavailable(&e))?;
    faire(a.clone(), move |a| a.regler(r)).await?;
    Ok(vue(&*a))
}

/// `POST /v1/alerte/essai`
pub(crate) async fn test(
    ctx: &ApiContext,
    id: &Identity,
) -> Result<Response<Body>, Response<Body>> {
    admin(ctx, id, "alerte-test").await?;
    let a = alertes(ctx)?;
    faire(a.clone(), |a| a.essayer()).await?;
    Ok(vue(&*a))
}
