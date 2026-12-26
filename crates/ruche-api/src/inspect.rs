//! Regarder un service sans ouvrir de session : variables, processus, et le
//! seul signal permis (`/v1/debug/<namespace>/<service>/{env,ps,signal}`).

use std::time::UNIX_EPOCH;

use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use ruche_audit::Outcome;
use ruche_authz::{Identity, Right, may_debug};
use ruche_config::{EnvValue, Kind, Object, ObjectKey};
use ruche_core::{Name, NamespacePath, looks_secret};
use serde_json::{Value, json};

use crate::audit::unavailable;
use crate::debug::{Refusal, denied, pick, refuse, service};
use crate::server::{ApiContext, Body, commit, json_body, note, read_json};

/// Pourquoi un signal n'est pas parti.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalError {
    /// Le programme ne l'intercepte pas : il en mourrait.
    NotCaught,
    /// L'instance ou son programme n'est plus là.
    Gone,
}

async fn answer(
    ctx: &ApiContext,
    id: &Identity,
    action: &str,
    ns: &NamespacePath,
    name: &Name,
    r: Result<Value, Refusal>,
) -> Response<Body> {
    match r {
        Ok(v) => json_body(StatusCode::OK, v),
        Err(r) => {
            let target = format!("{}/{ns}/{name}", Kind::Service.as_str());
            note(ctx, id, action, &target, Outcome::Refus).await;
            r.response
        }
    }
}

/// `GET …/env` : ce que dit la configuration, jamais le processus.
pub(crate) async fn env(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let r = variables(ctx, id, ns, name);
    answer(ctx, id, "debug-env", ns, name, r).await
}

fn variables(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Result<Value, Refusal> {
    may_debug(id, Right::Debug, ns).map_err(denied)?;
    let svc = service(ctx, ns, name)?;
    let state = ctx.state.read();
    let from_secret = |nom: &str, secret: &Name| {
        let key = ObjectKey {
            kind: Kind::Secret,
            namespace: ns.clone(),
            name: secret.clone(),
        };
        let mut e = json!({ "nom": nom, "secret": secret });
        match state.get(&key).map(|v| (v.revision, &v.value)) {
            Some((revision, Object::Secret(s))) => {
                e["revision"] = json!(revision);
                if let Some(d) = s.modified.and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
                    e["modifie"] = json!(d.as_secs());
                }
            }
            _ => e["absent"] = json!(true),
        }
        e
    };
    let mut out: Vec<Value> = svc
        .env
        .iter()
        .map(|(k, v)| match v {
            EnvValue::Secret(s) => from_secret(k, s),
            EnvValue::Plain(v) if looks_secret(k, v) => json!({ "nom": k, "masque": true }),
            EnvValue::Plain(v) => json!({ "nom": k, "valeur": v }),
        })
        .collect();
    out.extend(svc.secret_files.iter().map(|(s, p)| from_secret(p, s)));
    Ok(json!({ "env": out }))
}

/// `GET …/ps` : processus de chaque instance en marche, sans arguments.
pub(crate) async fn ps(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
) -> Response<Body> {
    let r = (|| {
        may_debug(id, Right::Debug, ns).map_err(denied)?;
        let svc = service(ctx, ns, name)?;
        pick(ctx, &svc, None)?;
        let all = ctx.debugger.running(ns, name).into_iter();
        let list: Vec<Value> = all
            .map(|r| json!({ "instance": r.id, "processus": ctx.debugger.processes(&r.id) }))
            .collect();
        Ok(json!({ "instances": list }))
    })();
    answer(ctx, id, "debug-ps", ns, name, r).await
}

/// `POST …/signal`
pub(crate) async fn signal(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    req: Request<Incoming>,
) -> Response<Body> {
    let body = match read_json(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let r = send(ctx, id, ns, name, &body).await;
    answer(ctx, id, "debug-signal", ns, name, r).await
}

async fn send(
    ctx: &ApiContext,
    id: &Identity,
    ns: &NamespacePath,
    name: &Name,
    body: &Value,
) -> Result<Value, Refusal> {
    may_debug(id, Right::Debug, ns).map_err(denied)?;
    if body["signal"].as_str() != Some("QUIT") {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "R1008",
            "seul le signal QUIT est permis",
            Some("les autres peuvent arrêter le programme ou ouvrir un accès à ses secrets"),
        ));
    }
    let svc = service(ctx, ns, name)?;
    let instance = pick(ctx, &svc, body["instance"].as_str())?.id;
    let target = format!("{}/{ns}/{name}", Kind::Service.as_str());
    let details = json!({ "instance": instance, "signal": "QUIT" });
    commit(
        ctx,
        id,
        "debug-signal",
        &target,
        Outcome::Ok,
        Some(details.clone()),
    )
    .await
    .map_err(|e| Refusal {
        code: "R1201",
        response: unavailable(&e),
    })?;
    ctx.debugger
        .quit(&instance)
        .map(|()| details)
        .map_err(|e| match e {
            SignalError::NotCaught => refuse(
                StatusCode::CONFLICT,
                "R1008",
                "le programme n'intercepte pas QUIT : il s'arrêterait",
                Some("ce signal sert aux programmes qui l'écoutent, par exemple une JVM"),
            ),
            SignalError::Gone => refuse(
                StatusCode::NOT_FOUND,
                "R1003",
                format!("l'instance `{instance}` n'est plus en marche"),
                None,
            ),
        })
}
