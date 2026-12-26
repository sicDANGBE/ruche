//! Contrôle des images (`/v1/images/…`).

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb};
use ruche_config::{ImageRef, Kind, ObjectKey};
use ruche_core::NamespacePath;
use ruche_image::{ImageError, Status, Verdict};
use serde_json::{Value, json};

use crate::server::{
    ApiContext, Body, coded, error, json_body, note, platform, read_json, verb_check,
};

/// Ce que le nœud sait faire des images.
pub trait Images: Send + Sync {
    /// Compare une image au profil Ruche, en la tirant au besoin. Sans
    /// namespace, tout registre convient.
    fn check<'a>(
        &'a self,
        ns: Option<&'a NamespacePath>,
        image: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>>;
}

/// Serveur sans magasin d'images.
#[derive(Debug, Clone, Copy)]
pub struct NoImages;

impl Images for NoImages {
    fn check<'a>(
        &'a self,
        _: Option<&'a NamespacePath>,
        _: &'a ImageRef,
    ) -> BoxFuture<'a, Result<Vec<Verdict>, ImageError>> {
        let e = ImageError::Unsupported("ce serveur n'a pas de magasin d'images".into());
        Box::pin(async { Err(e) })
    }
}

/// Erreur d'image : le registre ou l'image est en cause, pas la requête.
pub(crate) fn refused(e: &ImageError) -> Response<Body> {
    coded(
        StatusCode::UNPROCESSABLE_ENTITY,
        e.code(),
        e.to_string(),
        e.help(),
    )
}

/// Image et namespace demandés, si l'appelant peut y déployer : le contrôle
/// tire l'image, donc occupe le réseau et le disque du nœud.
async fn target(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    v: &Value,
) -> Result<(Option<NamespacePath>, ImageRef), Response<Body>> {
    let text = v["image"].as_str().unwrap_or_default();
    let image: ImageRef = text.parse().map_err(|e| {
        coded(
            StatusCode::BAD_REQUEST,
            "R0210",
            format!("{e}"),
            Some("donnez l'empreinte : `docker.io/library/nginx@sha256:…`"),
        )
    })?;
    let ns = match v["namespace"].as_str() {
        None => None,
        Some(s) => Some(s.parse().map_err(|e| {
            error(
                StatusCode::BAD_REQUEST,
                format!("namespace `{s}` : {e}"),
                None,
            )
        })?),
    };
    let key = ObjectKey {
        kind: Kind::Service,
        namespace: ns.clone().unwrap_or_else(platform),
        name: "image".parse().expect("nom valide"),
    };
    if let Err(r) = verb_check(id, Verb::Write, &key) {
        note(ctx, id, action, &image.reference, Outcome::Refus).await;
        return Err(error(StatusCode::FORBIDDEN, r, None));
    }
    Ok((ns, image))
}

pub(crate) fn verdict_json(v: &Verdict) -> Value {
    json!({
        "regle": v.rule,
        "code": v.rule.code(),
        "titre": v.rule.title(),
        "etat": v.status,
        "bloquante": v.rule.blocking(),
        "details": v.details,
        "aide": v.fix,
    })
}

/// `POST /v1/images/check` : `{ "image": …, "namespace": … }`
pub(crate) async fn check(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (ns, image) = match target(ctx, id, "image-check", &v).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match ctx.images.check(ns.as_ref(), &image).await {
        Ok(list) => json_body(
            StatusCode::OK,
            json!({
                "image": image.reference,
                "conforme": list.iter().all(|v| v.status != Status::Manque),
                "regles": list.iter().map(verdict_json).collect::<Vec<_>>(),
            }),
        ),
        Err(e) => refused(&e),
    }
}
