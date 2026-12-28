//! Machine neuve : une seule personne y entre, pour créer la clé maître et en
//! recevoir les parts.

use std::sync::Arc;

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ruche_core::Name;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::server::{Body, HEADERS, coded, json_body, read_json};

/// Ce qu'une machine neuve sait faire.
pub trait Neuve: Send + Sync {
    /// Crée la clé maître pour cette personne. Rien n'est définitif avant
    /// [`Self::confirmer`] : redemander repart de zéro.
    fn creer(&self, personne: Name) -> BoxFuture<'_, Result<Value, String>>;
    /// Garde la création `jeton`, dont les parts sont rangées ; faux si une
    /// autre l'a remplacée.
    fn confirmer(&self, jeton: String) -> BoxFuture<'_, Result<bool, String>>;
}

/// Sert une machine neuve sur une connexion déjà authentifiée.
pub async fn servir_neuve<S>(n: Arc<dyn Neuve>, io: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let svc = service_fn(move |req| {
        let n = n.clone();
        async move { Ok::<_, std::convert::Infallible>(repondre(n.as_ref(), req).await) }
    });
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS)
        .serve_connection(TokioIo::new(io), svc)
        .await;
}

async fn repondre(n: &dyn Neuve, req: Request<Incoming>) -> Response<Body> {
    let interne = |e: String| coded(StatusCode::INTERNAL_SERVER_ERROR, "R1808", e, None);
    let chemin = (req.method().clone(), req.uri().path().to_owned());
    if chemin.0 != Method::POST
        || !matches!(chemin.1.as_str(), "/v1/init" | "/v1/init/confirmation")
    {
        return coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "R1807",
            "cette machine est neuve : elle n'a pas encore de clé maître",
            Some("créez-la depuis votre poste : `ruche --sur <machine> init`"),
        );
    }
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if chemin.1 == "/v1/init" {
        let Ok(personne) = v["personne"].as_str().unwrap_or("").parse::<Name>() else {
            return coded(
                StatusCode::BAD_REQUEST,
                "R1808",
                "nom de personne invalide",
                None,
            );
        };
        return match n.creer(personne).await {
            Ok(v) => json_body(StatusCode::OK, v),
            Err(e) => interne(e),
        };
    }
    let jeton = v["jeton"].as_str().unwrap_or("").to_owned();
    match n.confirmer(jeton).await {
        Ok(true) => json_body(StatusCode::OK, json!({})),
        Ok(false) => coded(
            StatusCode::CONFLICT,
            "R1808",
            "une autre création a remplacé celle-ci : ces parts n'ouvrent rien",
            Some("détruisez-les, et relancez `init`"),
        ),
        Err(e) => interne(e),
    }
}
