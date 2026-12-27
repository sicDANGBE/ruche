//! Machines du cluster : inviter, rejoindre, lister, exclure.

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::Kind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::server::{ApiContext, Body, coded, commit, error, json_body, note, platform, read_json};

/// Refus d'une opération sur le cluster.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("error[{code}]: {message}")]
pub struct NoeudError {
    /// Code `R15xx`.
    pub code: &'static str,
    /// Ce qui s'est passé.
    pub message: String,
    /// Quoi faire.
    pub aide: String,
}

impl NoeudError {
    /// Refus, avec le remède.
    pub fn new(code: &'static str, message: impl Into<String>, aide: impl Into<String>) -> Self {
        NoeudError {
            code,
            message: message.into(),
            aide: aide.into(),
        }
    }
}

/// Demande d'invitation.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invitation {
    /// Nom de la future machine.
    pub nom: String,
    /// Ne pourra ni ouvrir les secrets ni donner d'ordres.
    #[serde(default)]
    pub temoin: bool,
    /// Où joindre cette machine-ci ; vide : adresses devinées.
    #[serde(default)]
    pub adresses: Vec<String>,
    /// Jeton de la future machine, si c'est elle qui attend.
    #[serde(default)]
    pub jeton: Option<String>,
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("nom", &self.nom)
            .field("temoin", &self.temoin)
            .field("adresses", &self.adresses)
            .finish_non_exhaustive()
    }
}

/// Invitation prête.
#[derive(Clone, Serialize)]
pub struct Invite {
    /// À donner à l'autre machine ; absent si elle est déjà jointe.
    pub jeton: Option<String>,
    /// Adresses que celle qui a le jeton essaie.
    pub adresses: Vec<String>,
    /// Adresse qui a répondu, si la machine est déjà jointe.
    pub jointe: Option<String>,
}

impl std::fmt::Debug for Invite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invite")
            .field("adresses", &self.adresses)
            .finish_non_exhaustive()
    }
}

/// Cluster rejoint.
#[derive(Debug, Clone, Serialize)]
pub struct Arrivee {
    /// Nom de cette machine.
    pub nom: String,
    /// Machine qui l'a admise.
    pub par: String,
    /// Adresse qui a répondu.
    pub adresse: String,
}

/// Machine retirée du cluster.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Exclusion {
    /// C'est celle qui répond : elle est seule à nouveau.
    pub ici: bool,
    /// L'autre bout l'a su aussitôt.
    pub prevenue: bool,
}

/// Une machine, vue d'ici.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoeudVu {
    /// Nom.
    pub nom: String,
    /// `maitre`, `second` ou `temoin`.
    pub role: &'static str,
    /// Celle qui répond.
    pub ici: bool,
    /// Reliée en ce moment.
    pub presente: bool,
    /// Secondes depuis le dernier signe de vie ; absent : jamais vue depuis
    /// le démarrage.
    pub vue_il_y_a: Option<u64>,
    /// Aller-retour, en millisecondes.
    pub aller_retour_ms: Option<u64>,
    /// Version de Ruche.
    pub version: Option<String>,
    /// Pourquoi elle refuse le lien.
    pub refus: Option<String>,
    /// Adresses connues.
    pub adresses: Vec<String>,
}

/// Le cluster, vu par l'API.
pub trait Noeuds: Send + Sync {
    /// Prépare l'arrivée d'une machine.
    fn inviter(&self, d: Invitation) -> BoxFuture<'_, Result<Invite, NoeudError>>;
    /// Rejoint le cluster qui a donné ce jeton.
    fn rejoindre(&self, jeton: String) -> BoxFuture<'_, Result<Arrivee, NoeudError>>;
    /// Prépare cette machine à être appelée par celle qui invite.
    fn attendre(&self, adresses: Vec<String>) -> BoxFuture<'_, Result<Invite, NoeudError>>;
    /// Retire une machine.
    fn evincer(&self, nom: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>>;
    /// Change le port où une machine reçoit les autres.
    fn port(&self, nom: String, port: u16) -> BoxFuture<'_, Result<(), NoeudError>>;
    /// Machines, dans l'ordre de reprise ; vide si celle-ci est seule.
    fn lister(&self) -> Vec<NoeudVu>;
}

/// Serveur sans cluster (tests).
#[derive(Debug, Clone, Copy)]
pub struct SansNoeuds;

impl Noeuds for SansNoeuds {
    fn inviter(&self, _: Invitation) -> BoxFuture<'_, Result<Invite, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn rejoindre(&self, _: String) -> BoxFuture<'_, Result<Arrivee, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn attendre(&self, _: Vec<String>) -> BoxFuture<'_, Result<Invite, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn evincer(&self, _: String) -> BoxFuture<'_, Result<Exclusion, NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn port(&self, _: String, _: u16) -> BoxFuture<'_, Result<(), NoeudError>> {
        Box::pin(async { Err(absent()) })
    }
    fn lister(&self) -> Vec<NoeudVu> {
        Vec::new()
    }
}

fn absent() -> NoeudError {
    NoeudError::new("R1500", "ce serveur ne gère pas de cluster", "")
}

fn refus(e: &NoeudError) -> Response<Body> {
    coded(StatusCode::CONFLICT, e.code, &*e.message, Some(&e.aide))
}

/// Seuls les administrateurs de la plateforme touchent au cluster.
async fn admin(ctx: &ApiContext, id: &Identity, action: &str) -> Result<(), Response<Body>> {
    match authorize(id, Verb::Write, Kind::Policy, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => {
            note(ctx, id, action, "plateforme", Outcome::Refus).await;
            Err(error(StatusCode::FORBIDDEN, r, None))
        }
    }
}

/// `POST /v1/noeuds/invitations`
pub(crate) async fn invite(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-invite";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let d = match read_json(req).await.map(serde_json::from_value) {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => return error(StatusCode::BAD_REQUEST, e.to_string(), None),
        Err(r) => return r,
    };
    let Invitation { nom, temoin, .. } = &d;
    let (cible, role) = (
        format!("noeud/{nom}"),
        if *temoin { "temoin" } else { "confiance" },
    );
    match ctx.noeuds.inviter(d).await {
        Ok(i) => {
            // Sans trace possible, le jeton ne sort pas.
            let details = Some(json!({ "role": role }));
            if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, details).await {
                return unavailable(&e);
            }
            json_body(StatusCode::OK, json!(i))
        }
        Err(e) => {
            note(ctx, id, ACTION, &cible, Outcome::Refus).await;
            refus(&e)
        }
    }
}

/// `POST /v1/rejoindre/attente`
pub(crate) async fn wait(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-wait";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v: Value = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Ok(adresses) = serde_json::from_value(v["adresses"].clone()) else {
        return error(StatusCode::BAD_REQUEST, "adresses illisibles", None);
    };
    match ctx.noeuds.attendre(adresses).await {
        Ok(i) => {
            if let Err(e) = commit(ctx, id, ACTION, "plateforme", Outcome::Ok, None).await {
                return unavailable(&e);
            }
            json_body(StatusCode::OK, json!(i))
        }
        Err(e) => {
            note(ctx, id, ACTION, "plateforme", Outcome::Refus).await;
            refus(&e)
        }
    }
}

/// `POST /v1/rejoindre`
pub(crate) async fn join(
    ctx: &ApiContext,
    id: &Identity,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-join";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v: Value = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(jeton) = v["jeton"].as_str().map(str::to_owned) else {
        return error(StatusCode::BAD_REQUEST, "jeton manquant", None);
    };
    // Dans sa propre tâche : un client qui coupe n'arrête pas une arrivée
    // commencée.
    let (ctx, id) = (ctx.clone(), id.clone());
    let fait = tokio::spawn(async move {
        match ctx.noeuds.rejoindre(jeton).await {
            Ok(a) => {
                note(&ctx, &id, ACTION, &format!("noeud/{}", a.nom), Outcome::Ok).await;
                json_body(StatusCode::OK, json!(a))
            }
            Err(e) => {
                note(&ctx, &id, ACTION, "plateforme", Outcome::Refus).await;
                refus(&e)
            }
        }
    });
    fait.await
        .unwrap_or_else(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string(), None))
}

/// `DELETE /v1/noeuds/<nom>`
pub(crate) async fn evict(ctx: &ApiContext, id: &Identity, nom: &str) -> Response<Body> {
    const ACTION: &str = "node-evict";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let cible = format!("noeud/{nom}");
    let (issue, reponse) = match ctx.noeuds.evincer(nom.to_owned()).await {
        Ok(e) => (Outcome::Ok, json_body(StatusCode::OK, json!(e))),
        Err(e) => (Outcome::Refus, refus(&e)),
    };
    note(ctx, id, ACTION, &cible, issue).await;
    reponse
}

/// `PUT /v1/noeuds/<nom>/port`
pub(crate) async fn port(
    ctx: &ApiContext,
    id: &Identity,
    nom: &str,
    req: Request<Incoming>,
) -> Response<Body> {
    const ACTION: &str = "node-port";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v: Value = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(port) = v["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
        return error(StatusCode::BAD_REQUEST, "port illisible", None);
    };
    let cible = format!("noeud/{nom}");
    let (issue, reponse) = match ctx.noeuds.port(nom.to_owned(), port).await {
        Ok(()) => (Outcome::Ok, json_body(StatusCode::OK, json!({}))),
        Err(e) => (Outcome::Refus, refus(&e)),
    };
    note(ctx, id, ACTION, &cible, issue).await;
    reponse
}

/// `GET /v1/noeuds`
pub(crate) async fn list(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    if let Decision::Deny(r) = authorize(id, Verb::Read, Kind::Policy, &platform()) {
        return error(StatusCode::FORBIDDEN, r, None);
    }
    json_body(StatusCode::OK, json!({ "noeuds": ctx.noeuds.lister() }))
}
