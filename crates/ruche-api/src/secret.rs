//! Secrets : nouvelle valeur, renouvellement, et ceux qu'un traçage a pu
//! montrer (`/v1/secrets/<namespace>/<nom>/{valeur,rotation}`).

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Verb};
use ruche_config::{Kind, Object, ObjectKey, SecretSource, SecretSpec, ServiceSpec, Usage};
use ruche_core::{Name, NamespacePath};
use ruche_state::Command;
use serde_json::{Map, Value, json};

use crate::server::{ApiContext, Body, coded, error, note, put, read_json, stored, verb_check};
use crate::session::secrets_of;

fn key(ns: &NamespacePath, name: &Name) -> ObjectKey {
    ObjectKey {
        kind: Kind::Secret,
        namespace: ns.clone(),
        name: name.clone(),
    }
}

/// `POST …/valeur` (`rotate` faux) et `POST …/rotation` (`rotate` vrai).
pub(crate) async fn change(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    req: Request<Incoming>,
    rotate: bool,
) -> Response<Body> {
    let action = if rotate {
        "secret-rotation"
    } else {
        "secret-valeur"
    };
    let key = key(ns, name);
    let body = match read_json(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    if let Err(e) = verb_check(id, Verb::Write, &key) {
        note(ctx, id, action, &key.to_string(), Outcome::Refus).await;
        return error(StatusCode::FORBIDDEN, e, None);
    }
    let known = match stored(ctx, &key) {
        Some(Object::Secret(s)) => Some(s),
        _ => None,
    };
    let source = if rotate {
        match known.as_ref().map(|s| s.generated) {
            None => return error(StatusCode::NOT_FOUND, format!("`{key}` n'existe pas"), None),
            Some(None) => {
                return coded(
                    StatusCode::CONFLICT,
                    "R1030",
                    format!("Ruche n'a pas généré `{name}` : il ne sait pas le renouveler"),
                    Some(&format!(
                        "changez-le là où il est émis, puis donnez sa valeur à `ruche secret set {name} -n {ns}`"
                    )),
                );
            }
            Some(Some(n)) => SecretSource::Generate(n),
        }
    } else {
        match body["valeur"].as_str() {
            Some(v) if !v.is_empty() => SecretSource::Value(v.to_owned()),
            _ => return error(StatusCode::BAD_REQUEST, "valeur vide ou absente", None),
        }
    };
    let (usage, replaces) = known.map_or((Usage::Service, None), |s| (s.usage, s.replaces));
    let object = Object::Secret(SecretSpec {
        name: name.clone(),
        namespace: ns.clone(),
        source,
        usage,
        replaces,
        generated: None,
        modified: None,
    });
    put(ctx, id, action, object, vec![], vec![]).await
}

const EXPOSED: &str = "expose/";

/// Note la révision des secrets qu'un traçage peut montrer. Une révision plus
/// récente efface l'exposition d'elle-même.
pub(crate) async fn expose(
    ctx: &ApiContext,
    ns: &NamespacePath,
    seen: &Map<String, Value>,
) -> Result<(), String> {
    for (name, revision) in seen {
        let key = format!("{EXPOSED}{ns}/{name}");
        let value = revision.to_string().into_bytes();
        if ctx.state.read().blob(&key) == Some(&value) {
            continue;
        }
        let done = ctx.state.write(Command::PutBlob { key, value }).await;
        done.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Secrets exposés et pas encore changés, parmi ceux que l'appelant peut lire.
pub(crate) fn exposed(ctx: &ApiContext, id: &Identity) -> Vec<Value> {
    let state = ctx.state.read();
    let mut out = vec![];
    for blob in state.blob_keys(EXPOSED) {
        let Some((ns, name)) = blob[EXPOSED.len()..].rsplit_once('/') else {
            continue;
        };
        let (Ok(ns), Ok(name)) = (ns.parse(), name.parse()) else {
            continue;
        };
        let key = key(&ns, &name);
        if verb_check(id, Verb::Read, &key).is_err() {
            continue;
        }
        let Some(v) = state.get(&key) else { continue };
        let Object::Secret(s) = &v.value else {
            continue;
        };
        if state.blob(blob) != Some(v.revision.to_string().as_bytes()) {
            continue;
        }
        let uses = |s: &ServiceSpec| s.namespace == ns && secrets_of(s).contains(&name);
        let services: Vec<Name> = state
            .list(Kind::Service, Some(&ns))
            .into_iter()
            .filter_map(|v| match &v.value {
                Object::Service(s) if uses(s) => Some(s.name.clone()),
                _ => None,
            })
            .collect();
        out.push(json!({
            "namespace": ns,
            "nom": name,
            "genere": s.generated.is_some(),
            "services": services,
        }));
    }
    out
}
