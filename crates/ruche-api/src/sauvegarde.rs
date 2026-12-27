//! Clé des copies de cette machine, donnée contre 2 parts de la clé maître.

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::Identity;
use serde_json::json;

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, coded, commit, json_body, note, shares};

const TARGET: &str = "plateforme";

/// Pourquoi le mot de passe des copies n'a pas été donné.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleCopieError {
    /// La clé reste à créer, et Ruche est verrouillé.
    Verrouille,
    /// Parts illisibles ou fausses.
    Parts(String),
    /// Un témoin n'ouvre aucun secret.
    Temoin,
    /// Ni clé, ni disque de sauvegarde : il n'y a pas de copies.
    SansDisque,
    /// Clé absente, abîmée ou impossible à enregistrer.
    Echec(String),
}

impl CleCopieError {
    fn response(self) -> Response<Body> {
        use StatusCode as S;
        let (status, code, msg, help) = match self {
            CleCopieError::Verrouille => (
                S::SERVICE_UNAVAILABLE,
                "R1400",
                "Ruche est verrouillé".into(),
                "déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez",
            ),
            CleCopieError::Parts(e) => (
                S::UNPROCESSABLE_ENTITY,
                "R1401",
                e,
                "donnez 2 parts différentes, une par ligne ; après un `ruche rekey`, seules les nouvelles servent",
            ),
            CleCopieError::SansDisque => (
                S::CONFLICT,
                "R1714",
                "aucun disque de sauvegarde n'est déclaré : il n'y a pas de copies à ouvrir".into(),
                "déclarez-en un (`ruche explain disque`) ; pour un disque venu d'ailleurs : `ruche sauvegarde cle --depuis <dossier du dépôt>`",
            ),
            CleCopieError::Temoin => (
                S::CONFLICT,
                "R1717",
                "cette machine est témoin : elle n'ouvre pas les copies".into(),
                "lancez la commande sur la machine dont vous cherchez les copies",
            ),
            CleCopieError::Echec(e) => (
                S::INTERNAL_SERVER_ERROR,
                "R1718",
                format!("clé des copies indisponible : {e}"),
                "relancez ; si l'erreur reste, `ruche.cle` dans le dépôt donne aussi le mot de passe : `ruche sauvegarde cle --depuis <dossier du dépôt>`",
            ),
        };
        coded(status, code, msg, Some(help))
    }
}

/// `POST /v1/sauvegarde/cle`
pub(crate) async fn key(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    const ACTION: &str = "sauvegarde-cle";
    let given = match shares(ctx, id, ACTION, req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match ctx.sealer.copy_password(&given).await {
        Ok((machine, password)) => {
            // Sans trace possible, le mot de passe ne sort pas.
            let details = Some(json!({ "machine": machine }));
            if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, details).await {
                return unavailable(&e);
            }
            let v = json!({ "machine": machine, "mot_de_passe": *password });
            json_body(StatusCode::OK, v)
        }
        Err(e) => {
            let outcome = match e {
                CleCopieError::Echec(_) => Outcome::Erreur,
                _ => Outcome::Refus,
            };
            note(ctx, id, ACTION, TARGET, outcome).await;
            e.response()
        }
    }
}
