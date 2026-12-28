//! Dernières versions d'un service : les montrer (`GET /v1/historique/…`) et
//! y revenir (`POST /v1/revenir/…`).

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_authz::{Identity, Verb};
use ruche_config::{Object, ServiceSpec, SourceMap};
use ruche_core::{Name, NamespacePath};
use ruche_state::Store;
use ruche_state::historique::{self, Version};
use serde_json::{Value, json};

use crate::server::{ApiContext, Body, Declaration, coded, declare, error, json_body, read_json};
use crate::services::{allowed, key};

/// Écriture qui ajoute cette version à l'historique du service.
pub(crate) fn noter(s: &Store, neuf: &ServiceSpec, id: &Identity) -> Option<(String, Vec<u8>)> {
    let par = id.person.as_ref().map_or(id.name.as_str(), Name::as_str);
    historique::noter(s, neuf, par, SystemTime::now())
}

/// Sections du fichier TOML qui diffèrent entre deux versions.
fn changes(before: &ServiceSpec, after: &ServiceSpec) -> BTreeSet<String> {
    let fields = |s: &ServiceSpec| match serde_json::to_value(s) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    let (a, b) = (fields(before), fields(after));
    let differ = a.keys().chain(b.keys()).filter(|k| a.get(*k) != b.get(*k));
    differ
        .map(|k| match k.as_str() {
            "image_exceptions" => "image",
            "probe_timing" => "probe",
            "tmpfs_sizes" => "tmpfs",
            "secret_files" => "secrets",
            "env_from" => "env_de",
            "start" => "demarrage",
            k => k,
        })
        .map(str::to_owned)
        .collect()
}

/// `GET /v1/historique/<namespace>/<service>` : la plus récente d'abord.
pub(crate) async fn list(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let key = key(ns, name);
    if let Err(r) = allowed(ctx, id, Verb::Read, "historique", &key).await {
        return r;
    }
    let all = historique::lire(&ctx.state.read(), &key);
    let shown = all.iter().enumerate().map(|(i, v)| {
        let quand = v.quand.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        json!({
            "version": v.numero,
            "quand": quand.map(|d| d.as_secs()),
            "par": v.par,
            "image": v.service.image.reference,
            "change": all.get(i + 1).map(|w| changes(&w.service, &v.service)),
        })
    });
    let shown: Vec<Value> = shown.collect();
    json_body(
        StatusCode::OK,
        json!({ "key": key.to_string(), "versions": shown }),
    )
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Retour {
    /// Celle d'avant si rien n'est dit.
    version: Option<u64>,
    prendre: bool,
}

/// `POST /v1/revenir/<namespace>/<service>` : redéclare une version gardée,
/// avec les contrôles et les droits d'un `apply`.
pub(crate) async fn back(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    req: Request<Incoming>,
) -> Response<Body> {
    let key = key(ns, name);
    if let Err(r) = allowed(ctx, id, Verb::Write, "revenir", &key).await {
        return r;
    }
    let asked = match read_json(req).await {
        Ok(Value::Null) => Ok(Retour::default()),
        Ok(v) => serde_json::from_value(v),
        Err(r) => return r,
    };
    let asked: Retour = match asked {
        Ok(a) => a,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("demande : {e}"), None),
    };
    let (all, now) = {
        let s = ctx.state.read();
        let now = s.get(&key).map(|v| v.value.clone());
        (historique::lire(&s, &key), now)
    };
    let in_place = |v: &Version| matches!(&now, Some(Object::Service(s)) if *s == v.service);
    let see = format!("versions gardées : `ruche historique {name} -n {ns}`");
    let found = match asked.version {
        Some(n) => all.into_iter().find(|v| v.numero == n),
        None => all.into_iter().find(|v| !in_place(v)),
    };
    let Some(v) = found else {
        return match asked.version {
            Some(n) => coded(
                StatusCode::NOT_FOUND,
                "R1321",
                format!("version {n} de `{key}` inconnue, ou trop ancienne"),
                Some(&see),
            ),
            None => coded(
                StatusCode::CONFLICT,
                "R1320",
                format!("`{key}` n'a pas de version précédente"),
                Some(&see),
            ),
        };
    };
    let file = format!("version {} de {name}", v.numero);
    let d = Declaration {
        action: "revenir",
        map: SourceMap::new(Path::new(&file), ""),
        file,
        warnings: vec![],
        prendre: asked.prendre,
    };
    let r = declare(ctx, id, Object::Service(v.service), d).await;
    if r.status() != StatusCode::OK {
        return r;
    }
    // Dire laquelle, quand la demande n'en nommait pas.
    let Ok(body) = r.into_body().collect().await;
    let mut out: Value = serde_json::from_slice(&body.to_bytes()).unwrap_or_default();
    out["version"] = json!(v.numero);
    json_body(StatusCode::OK, out)
}
