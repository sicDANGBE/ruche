//! `ruche restaurer --machine`, côté démon : `/v1/restaurer-machine`.
//!
//! L'état du serveur est déjà là, posé Ruche arrêté ; ici reviennent les volumes de
//! ses services.

use std::time::Instant;

use hyper::body::Incoming;
use hyper::header::{HeaderValue, UPGRADE};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::audit::unavailable;
use crate::load::switch;
use crate::restaurer::{Fin, relay};
use crate::sauvegarde::{TARGET, admin};
use crate::server::{ApiContext, Body, Who, coded, commit, error, json_body, platform, read_json};
use crate::session::PROTOCOL;

const ACTION: &str = "restaurer-machine";

/// `GET /v1/restaurer-machine` : ce serveur, et la restauration commencée.
pub(crate) async fn state(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    if let Err(r) = admin(ctx, id, "restaurer-machine-lire").await {
        return r;
    }
    json_body(StatusCode::OK, ctx.sauvegardes.serveur())
}

/// `POST /v1/restaurer-machine`
pub(crate) async fn open(ctx: &ApiContext, who: Who, mut req: Request<Incoming>) -> Response<Body> {
    let id = who();
    if let Err(r) = admin(ctx, &id, ACTION).await {
        return r;
    }
    if req.headers().get(UPGRADE).map(HeaderValue::as_bytes) != Some(PROTOCOL.as_bytes()) {
        return coded(
            StatusCode::UPGRADE_REQUIRED,
            "R1309",
            format!("cette route demande `Upgrade: {PROTOCOL}`"),
            Some("remontez un serveur avec `ruche restaurer --machine`"),
        );
    }
    let upgrade = hyper::upgrade::on(&mut req);
    let demande = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (reply, answer) = oneshot::channel();
    // Hors de cette requête : même si le poste part, la fin est inscrite.
    tokio::spawn(run(ctx.clone(), who, id, demande, upgrade, reply));
    answer.await.unwrap_or_else(|_| {
        let msg = "restauration interrompue";
        error(StatusCode::INTERNAL_SERVER_ERROR, msg, None)
    })
}

/// Trace d'ouverture, relais, trace de fin.
async fn run(
    ctx: ApiContext,
    who: Who,
    id: Identity,
    demande: Value,
    upgrade: OnUpgrade,
    reply: oneshot::Sender<Response<Body>>,
) {
    let v = &demande["volumes"];
    let details = json!({ "volumes_seuls": v.is_object(), "copie": v["copie"], "nom": v["nom"] });
    if let Err(e) = commit(&ctx, &id, ACTION, TARGET, Outcome::Ok, Some(details)).await {
        let _ = reply.send(unavailable(&e));
        return;
    }
    let debut = Instant::now();
    let _ = reply.send(switch());
    let mut fin = Fin::default();
    match upgrade.await {
        Ok(io) => {
            let live = ctx.sauvegardes.clone().remonter(demande);
            let encore = || {
                let now = who();
                now.name == id.name
                    && authorize(&now, Verb::Write, Kind::Disque, &platform()) == Decision::Allow
            };
            relay(TokioIo::new(io), live, &ctx, &id, TARGET, &encore, &mut fin).await;
        }
        Err(_) => fin.code = Some("R1730".into()),
    }
    let outcome = match fin.reussie {
        true => Outcome::Ok,
        false => Outcome::Erreur,
    };
    let details = json!({ "code": fin.code, "duree": debut.elapsed().as_secs() });
    let fini = commit(
        &ctx,
        &id,
        "restaurer-machine-fin",
        TARGET,
        outcome,
        Some(details),
    )
    .await;
    if let Err(e) = fini {
        ruche_journal::error!("{e} (restaurer-machine-fin, {})", id.name);
    }
}
