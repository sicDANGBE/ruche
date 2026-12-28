//! Changement de la clé maître, en deux temps : préparer (rend les nouvelles
//! parts), puis confirmer avec elles. Une part mal rangée ne peut donc pas
//! fermer Ruche pour toujours.

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::Identity;
use ruche_config::{Kind, Object, UsageDisque};
use serde_json::json;

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, coded, commit, json_body, note, shares};

const TARGET: &str = "plateforme";

/// Pourquoi la clé maître n'a pas été changée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RekeyError {
    /// Ruche est verrouillée.
    Locked,
    /// Parts illisibles ou fausses.
    Shares(String),
    /// Aucune clé préparée, ou trop ancienne.
    NotPending,
    /// Échec avant toute écriture.
    Unchanged(String),
    /// Échec pendant l'écriture : l'ancienne clé ou la nouvelle est en service.
    Unknown(String),
}

impl RekeyError {
    fn response(self) -> Response<Body> {
        use StatusCode as S;
        let (status, code, msg, help) = match self {
            RekeyError::Locked => (
                S::SERVICE_UNAVAILABLE,
                "R1400",
                "Ruche est verrouillé".into(),
                "déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez",
            ),
            RekeyError::Shares(e) => (
                S::UNPROCESSABLE_ENTITY,
                "R1401",
                e,
                "rien n'a changé ; donnez 2 parts différentes, une par ligne",
            ),
            RekeyError::NotPending => (
                S::CONFLICT,
                "R1402",
                "aucun changement de clé en cours, ou il a trop attendu".into(),
                "rien n'a changé, les parts actuelles restent bonnes ; relancez `ruche rekey`",
            ),
            RekeyError::Unchanged(e) => (
                S::INTERNAL_SERVER_ERROR,
                "R1403",
                e,
                "rien n'a changé, les parts actuelles restent bonnes",
            ),
            RekeyError::Unknown(e) => (
                S::INTERNAL_SERVER_ERROR,
                "R1404",
                format!("changement de clé interrompu : {e}"),
                "gardez les anciennes et les nouvelles parts : au prochain `ruche unlock`, un seul des deux jeux ouvrira",
            ),
        };
        coded(status, code, msg, Some(help))
    }
}

/// `POST /v1/rekey`
pub(crate) async fn begin(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "rekey-demande";
    let given = match shares(ctx, id, ACTION, req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match ctx.sealer.rekey_begin(&given) {
        Ok(parts) => {
            // Sans trace possible, les nouvelles parts ne sortent pas.
            if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, None).await {
                return unavailable(&e);
            }
            json_body(StatusCode::OK, json!({ "parts": parts }))
        }
        Err(e) => refused(ctx, id, ACTION, e).await,
    }
}

/// `POST /v1/rekey/confirmation`
pub(crate) async fn confirm(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "rekey";
    let given = match shares(ctx, id, ACTION, req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Dans sa propre tâche : un client qui coupe n'arrête pas un changement
    // commencé.
    let (ctx, id) = (ctx.clone(), id.clone());
    let done = tokio::spawn(async move {
        match ctx.sealer.rekey_confirm(&given).await {
            Ok(clean) => {
                note(&ctx, &id, ACTION, TARGET, Outcome::Ok).await;
                ruche_journal::info!("clé maître changée par {}", id.name);
                let v = json!({ "nettoye": clean, "disques": disques(&ctx) });
                json_body(StatusCode::OK, v)
            }
            Err(e) => refused(&ctx, &id, ACTION, e).await,
        }
    });
    done.await
        .unwrap_or_else(|e| RekeyError::Unknown(e.to_string()).response())
}

/// Disques de sauvegarde déclarés : `ruche.cle` y reste sous l'ancienne clé
/// maître jusqu'à la prochaine copie.
fn disques(ctx: &ApiContext) -> Vec<String> {
    let etat = ctx.state.read();
    let disques = etat.list(Kind::Disque, None).into_iter();
    let noms = disques.filter_map(|v| match &v.value {
        Object::Disque(d) if d.usage == UsageDisque::Sauvegarde => Some(d.name.to_string()),
        _ => None,
    });
    noms.collect()
}

async fn refused(ctx: &ApiContext, id: &Identity, action: &str, e: RekeyError) -> Response<Body> {
    let outcome = match e {
        RekeyError::Unchanged(_) | RekeyError::Unknown(_) => Outcome::Erreur,
        _ => Outcome::Refus,
    };
    note(ctx, id, action, TARGET, outcome).await;
    e.response()
}
