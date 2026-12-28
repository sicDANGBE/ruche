//! Clé des copies d'une machine, donnée contre 2 parts de la clé maître.

use std::fmt;

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::Identity;
use ruche_core::{Name, NameError};
use serde_json::json;
use zeroize::Zeroizing;

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, coded, commit, error, json_body, note, shares};

const TARGET: &str = "plateforme";

/// Mot de passe des copies d'une machine : effacé de la mémoire après usage,
/// jamais montré par `{:?}`.
#[derive(Clone, PartialEq, Eq)]
pub struct MotDePasse(Zeroizing<String>);

impl From<String> for MotDePasse {
    fn from(s: String) -> Self {
        MotDePasse(s.into())
    }
}

impl std::ops::Deref for MotDePasse {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MotDePasse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MotDePasse(***)")
    }
}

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
    /// Autre machine inconnue, ou sans clé de copie ; son nom ou son numéro.
    Machine(String),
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
                "sur une machine de confiance : `ruche sauvegarde cle --machine <nom de la machine copiée>`",
            ),
            CleCopieError::Machine(nom) => (
                S::NOT_FOUND,
                "R1719",
                format!("aucune clé de copie connue pour la machine « {nom} »"),
                "noms : `ruche node` ; chaque machine crée sa clé elle-même, à sa première copie ; pour une machine sortie du cluster, donnez son numéro, ou `--depuis <dossier du dépôt>`",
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

/// Le nom dans `machine=<nom>`, `None` sans paramètre.
fn machine(query: &str) -> Result<Option<Name>, String> {
    match query.split_once('=') {
        None if query.is_empty() => Ok(None),
        Some(("machine", nom)) => nom.parse().map(Some).map_err(|e: NameError| e.to_string()),
        _ => Err("paramètre inconnu : seul `machine` est permis".into()),
    }
}

/// `POST /v1/sauvegarde/cle`, et `?machine=<nom>` pour une autre machine.
pub(crate) async fn key(
    ctx: &ApiContext,
    id: &Identity,
    query: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "sauvegarde-cle";
    let given = match shares(ctx, id, ACTION, req).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let autre = match machine(query) {
        Ok(m) => m,
        Err(e) => {
            note(ctx, id, ACTION, TARGET, Outcome::Refus).await;
            return error(StatusCode::BAD_REQUEST, e, None);
        }
    };
    let machine = match ctx.sealer.copy_machine(&given, autre.as_ref()) {
        Ok(n) => n,
        Err(e) => return refused(ctx, id, e).await,
    };
    // Sans trace possible, aucune clé n'est créée et rien ne sort.
    let details = Some(json!({ "machine": machine }));
    if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, details).await {
        return unavailable(&e);
    }
    match ctx.sealer.copy_password(&given, machine).await {
        Ok(mot) => {
            let v = json!({ "machine": machine, "mot_de_passe": &*mot });
            json_body(StatusCode::OK, v)
        }
        Err(e) => refused(ctx, id, e).await,
    }
}

async fn refused(ctx: &ApiContext, id: &Identity, e: CleCopieError) -> Response<Body> {
    let outcome = match e {
        CleCopieError::Echec(_) => Outcome::Erreur,
        _ => Outcome::Refus,
    };
    note(ctx, id, "sauvegarde-cle", TARGET, outcome).await;
    e.response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_never_shows_in_debug() {
        let mot = MotDePasse::from("tres-secret".to_owned());
        assert_eq!(&*mot, "tres-secret");
        let texte = format!("{:?}", Ok::<_, ()>(mot));
        assert_eq!(texte, "Ok(MotDePasse(***))");
    }

    #[test]
    fn machine_query_is_checked() {
        assert_eq!(machine(""), Ok(None));
        assert_eq!(machine("machine=pc"), Ok(Some("pc".parse().unwrap())));
        for q in [
            "machine=",
            "machine=P%20C",
            "autre=pc",
            "machine",
            "machine=a&machine=b",
        ] {
            machine(q).unwrap_err();
        }
    }
}
