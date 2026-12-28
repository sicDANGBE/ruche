//! `ruche disque` : les disques et leur latence mesurée.

use futures::future::BoxFuture;
use hyper::{Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use ruche_core::Name;
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, commit, error, json_body, note, platform};

/// Les disques que ce nœud voit, et leurs mesures.
pub trait Disques: Send + Sync {
    /// Document `{"disques": […]}`.
    fn lister(&self) -> BoxFuture<'_, Value>;
    /// Mesure un disque tout de suite, et rend le même document pour lui seul ;
    /// `None` s'il n'existe pas.
    fn mesurer<'a>(&'a self, nom: &'a Name) -> BoxFuture<'a, Option<Value>>;
    /// Vrai si un disque mesuré dit que ce serveur a été remonté ailleurs.
    fn remplacee(&self) -> bool {
        false
    }
}

/// Serveur qui ne mesure rien.
#[derive(Debug)]
pub struct SansDisques;

impl Disques for SansDisques {
    fn lister(&self) -> BoxFuture<'_, Value> {
        Box::pin(async { json!({ "disques": [] }) })
    }
    fn mesurer<'a>(&'a self, _: &'a Name) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async { None })
    }
}

/// `GET /v1/disques`
pub(crate) async fn list(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    match authorize(id, Verb::Read, Kind::Disque, &platform()) {
        Decision::Allow => json_body(StatusCode::OK, ctx.disques.lister().await),
        Decision::Deny(r) => error(StatusCode::FORBIDDEN, r, None),
    }
}

/// `POST /v1/disques/<nom>/mesurer`, réservé aux administrateurs.
pub(crate) async fn measure(ctx: &ApiContext, id: &Identity, nom: &str) -> Response<Body> {
    const ACTION: &str = "disque-mesurer";
    let cible = format!("disque/{nom}");
    if let Decision::Deny(r) = authorize(id, Verb::Write, Kind::Disque, &platform()) {
        note(ctx, id, ACTION, "plateforme", Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, r, None);
    }
    let nom: Name = match nom.parse() {
        Ok(n) => n,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("{e}"), None),
    };
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    match ctx.disques.mesurer(&nom).await {
        Some(v) => json_body(StatusCode::OK, v),
        None => error(
            StatusCode::NOT_FOUND,
            format!("aucun disque « {nom} »"),
            Some("les disques : `ruche disque`"),
        ),
    }
}
