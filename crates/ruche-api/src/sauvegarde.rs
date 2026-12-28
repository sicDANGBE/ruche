//! Sauvegardes : clé des copies, donnée contre 2 parts de la clé maître, et
//! ordres d'administrateur (copier, reconnaître un disque, changer de clé).

use std::fmt;

use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Decision, Identity, Verb, authorize};
use ruche_config::{Kind, ObjectKey};
use ruche_core::{Name, NameError, NamespacePath};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::audit::unavailable;
use crate::server::{
    ApiContext, Body, coded, commit, error, json_body, note, platform, read_json, shares,
};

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

/// Copies des services et de l'état de cette machine.
pub trait Sauvegardes: Send + Sync {
    /// Services qui ont un disque où aller, dans l'ordre où les copier.
    fn a_copier(&self, projet: Option<&NamespacePath>) -> Vec<ObjectKey>;
    /// Copie un service, et rend un objet JSON par disque.
    fn copier<'a>(&'a self, service: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>>;
    /// Vrai si l'état de Ruche se copie d'ici.
    fn etat_a_copier(&self) -> bool;
    /// Copie l'état de Ruche, ces services, puis l'état encore s'il a changé.
    fn tout<'a>(&'a self, services: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>>;
    /// Reconnaît un disque neuf ; faux s'il n'est pas déclaré.
    fn accepter<'a>(&'a self, disque: &'a Name) -> BoxFuture<'a, Result<bool, String>>;
    /// Change la clé des copies de cette machine ; rend le nom du dépôt neuf.
    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>>;
}

/// Serveur sans copies.
#[derive(Debug)]
pub struct SansSauvegardes;

impl Sauvegardes for SansSauvegardes {
    fn a_copier(&self, _: Option<&NamespacePath>) -> Vec<ObjectKey> {
        vec![]
    }
    fn copier<'a>(&'a self, _: &'a ObjectKey) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![] })
    }
    fn etat_a_copier(&self) -> bool {
        false
    }
    fn tout<'a>(&'a self, _: &'a [ObjectKey]) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async { vec![] })
    }
    fn accepter<'a>(&'a self, _: &'a Name) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn renouveler(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Err("pas de copies sur ce serveur".into()) })
    }
}

/// Seuls les administrateurs de la plateforme touchent aux copies.
async fn admin(ctx: &ApiContext, id: &Identity, action: &str) -> Result<(), Response<Body>> {
    match authorize(id, Verb::Write, Kind::Disque, &platform()) {
        Decision::Allow => Ok(()),
        Decision::Deny(r) => {
            note(ctx, id, action, TARGET, Outcome::Refus).await;
            Err(error(StatusCode::FORBIDDEN, r, None))
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Demande {
    namespace: Option<NamespacePath>,
    service: Option<Name>,
}

/// `POST /v1/sauvegarde/lancer` : copie un service, ceux d'un projet, ou
/// tout, avec l'état de Ruche.
pub(crate) async fn run(ctx: &ApiContext, id: &Identity, req: Request<Incoming>) -> Response<Body> {
    const ACTION: &str = "sauvegarde-lancer";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let v = match read_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let invalide = |e: String| error(StatusCode::BAD_REQUEST, e, None);
    let d: Demande = match v {
        Value::Null => Demande::default(),
        v => match serde_json::from_value(v) {
            Ok(d) => d,
            Err(e) => return invalide(e.to_string()),
        },
    };
    let etat = d.namespace.is_none() && d.service.is_none() && ctx.sauvegardes.etat_a_copier();
    let services = match (d.namespace, d.service) {
        (Some(namespace), Some(name)) => vec![ObjectKey {
            kind: Kind::Service,
            namespace,
            name,
        }],
        (None, Some(_)) => return invalide("`service` demande `namespace`".into()),
        (ns, None) => ctx.sauvegardes.a_copier(ns.as_ref()),
    };
    if services.is_empty() && !etat {
        return coded(
            StatusCode::CONFLICT,
            "R1724",
            "rien à copier : aucun service n'a de disque de sauvegarde",
            Some("voyez `ruche explain disque`, et `ruche explain service` pour `[sauvegarde]`"),
        );
    }
    let cible = match &services[..] {
        [seul] if !etat => seul.to_string(),
        _ => TARGET.to_owned(),
    };
    let details = json!({ "services": services.len(), "etat": etat });
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, Some(details)).await {
        return unavailable(&e);
    }
    // Dans sa propre tâche : un client qui coupe n'arrête pas la copie.
    let copies = ctx.sauvegardes.clone();
    let fait = tokio::spawn(async move {
        if etat {
            return copies.tout(&services).await;
        }
        let mut faits = Vec::new();
        for s in &services {
            faits.extend(copies.copier(s).await);
        }
        faits
    });
    match fait.await {
        Ok(faits) => json_body(StatusCode::OK, json!({ "copies": faits })),
        Err(e) => echec(format!("copie interrompue : {e}")),
    }
}

fn echec(e: String) -> Response<Body> {
    coded(
        StatusCode::INTERNAL_SERVER_ERROR,
        "R1723",
        e,
        Some("rien n'a changé ; voyez `ruche logs`, puis relancez"),
    )
}

/// `POST /v1/disques/<nom>/accepter`
pub(crate) async fn accept(ctx: &ApiContext, id: &Identity, nom: &str) -> Response<Body> {
    const ACTION: &str = "disque-accepter";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    let nom: Name = match nom.parse() {
        Ok(n) => n,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("{e}"), None),
    };
    let cible = format!("disque/{nom}");
    if let Err(e) = commit(ctx, id, ACTION, &cible, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    match ctx.sauvegardes.accepter(&nom).await {
        Ok(true) => json_body(StatusCode::OK, json!({ "disque": nom })),
        Ok(false) => error(
            StatusCode::NOT_FOUND,
            format!("aucun disque de sauvegarde « {nom} »"),
            Some("les disques déclarés : `ruche get disque`"),
        ),
        Err(e) => echec(e),
    }
}

/// `POST /v1/sauvegarde/cle/renouveler`
pub(crate) async fn renew(ctx: &ApiContext, id: &Identity) -> Response<Body> {
    const ACTION: &str = "sauvegarde-cle-renouveler";
    if let Err(r) = admin(ctx, id, ACTION).await {
        return r;
    }
    if ctx.sealer.is_locked() {
        note(ctx, id, ACTION, TARGET, Outcome::Refus).await;
        return CleCopieError::Verrouille.response();
    }
    if let Err(e) = commit(ctx, id, ACTION, TARGET, Outcome::Ok, None).await {
        return unavailable(&e);
    }
    let copies = ctx.sauvegardes.clone();
    let fait = tokio::spawn(async move { copies.renouveler().await }).await;
    match fait.unwrap_or_else(|e| Err(e.to_string())) {
        Ok(depot) => json_body(StatusCode::OK, json!({ "depot": depot })),
        Err(e) => CleCopieError::Echec(e).response(),
    }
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
