//! `ruche secret` : valeur et renouvellement des secrets.

use std::io::{IsTerminal, Read};
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::mfa::{call, read_hidden};
use crate::{SecretAction, fail};

/// Un secret qu'un traçage a pu montrer, d'après `/v1/status`.
pub(crate) struct Exposed {
    pub(crate) namespace: String,
    pub(crate) name: String,
    generated: bool,
    services: Vec<String>,
}

impl Exposed {
    /// Commande qui le change.
    pub(crate) fn command(&self) -> String {
        let what = if self.generated { "rotate" } else { "set" };
        format!("ruche secret {what} {} -n {}", self.name, self.namespace)
    }
}

pub(crate) fn exposed(status: &Value) -> Vec<Exposed> {
    let text = |v: &Value| v.as_str().unwrap_or("?").to_owned();
    let all = status["exposes"].as_array().into_iter().flatten();
    all.map(|v| Exposed {
        namespace: text(&v["namespace"]),
        name: text(&v["nom"]),
        generated: v["genere"] == true,
        services: v["services"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect(),
    })
    .collect()
}

pub(crate) async fn run(api: &ApiClient, action: &SecretAction) -> ExitCode {
    let (path, body, namespace, nom) = match action {
        SecretAction::Rotate {
            namespace,
            service: Some(s),
            ..
        } => return to_change(api, namespace, s).await,
        SecretAction::Rotate { nom, namespace, .. } => {
            let nom = nom.as_deref().unwrap_or_default();
            ("rotation", Value::Null, namespace, nom)
        }
        SecretAction::Set { nom, namespace } => match value().await {
            Ok(v) => ("valeur", json!({ "valeur": v }), namespace, nom.as_str()),
            Err(e) => return fail(e),
        },
    };
    let path = format!("/v1/secrets/{namespace}/{nom}/{path}");
    match call(api, "POST", &path, body).await {
        Ok(v) => {
            println!("✓ secret/{namespace}/{nom} (révision {})", v["revision"]);
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Valeur tapée sans écho, ou tout ce qu'envoie un tube, moins la dernière
/// fin de ligne.
async fn value() -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        return Ok(read_hidden("Valeur : ").await);
    }
    let mut v = String::new();
    std::io::stdin()
        .lock()
        .read_to_string(&mut v)
        .map_err(|e| format!("valeur illisible : {e}"))?;
    if v.ends_with('\n') {
        v.pop();
    }
    Ok(v)
}

async fn to_change(api: &ApiClient, namespace: &str, service: &str) -> ExitCode {
    let status = match call(api, "GET", "/v1/status", Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let mine: Vec<Exposed> = exposed(&status)
        .into_iter()
        .filter(|e| e.namespace == namespace && e.services.iter().any(|s| s == service))
        .collect();
    if mine.is_empty() {
        println!("Aucun secret de {service} à changer.");
        return ExitCode::SUCCESS;
    }
    println!("Secrets de {service} lisibles pendant un traçage. Rien n'a été changé.");
    for e in &mine {
        println!("  {}", e.command());
    }
    println!(
        "Le mot de passe d'une base déjà créée ne change pas avec le secret : changez-le \
         aussi dans la base, sinon {service} n'y accédera plus."
    );
    ExitCode::SUCCESS
}
