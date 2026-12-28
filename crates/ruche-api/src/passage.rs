//! Passage : porte une connexion d'administration jusqu'à une autre machine du
//! cluster, sans rien en lire. L'autre bout vérifie lui-même la clé et le code.

use hyper::body::Incoming;
use hyper::header::{HeaderValue, UPGRADE};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_authz::Identity;

use crate::server::{ApiContext, Body, coded};
use crate::session::PROTOCOL;

/// `POST /v1/noeuds/<nom>/passage`
pub(crate) async fn ouvrir(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    mut req: Request<Incoming>,
) -> Response<Body> {
    if req.headers().get(UPGRADE).map(HeaderValue::as_bytes) != Some(PROTOCOL.as_bytes()) {
        return coded(
            StatusCode::UPGRADE_REQUIRED,
            "R1805",
            format!("cette route demande `Upgrade: {PROTOCOL}`"),
            None,
        );
    }
    let Some(person) = &id.person else {
        return coded(
            StatusCode::FORBIDDEN,
            "R1805",
            "un passage ne s'ouvre qu'à une personne déclarée",
            None,
        );
    };
    let Some(compte) = ctx.acces.passer(person) else {
        return coded(
            StatusCode::TOO_MANY_REQUESTS,
            "R1805",
            "trop de passages ouverts à votre nom",
            Some("fermez des commandes en cours, comme `ruche logs -f`"),
        );
    };
    let mut la_bas = match ctx.noeuds.passage(nom).await {
        Ok(t) => t,
        Err(e) => return crate::noeud::refus(&e),
    };
    let upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let _compte = compte;
        if let Ok(ici) = upgrade.await {
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(ici), &mut la_bas).await;
        }
    });
    crate::load::switch()
}
