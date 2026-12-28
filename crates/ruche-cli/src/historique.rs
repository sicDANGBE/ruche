//! `ruche historique` et `ruche revenir`.

use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::mfa::call;
use crate::print_diags;

pub(crate) async fn list(api: &ApiClient, service: &str, ns: &str) -> ExitCode {
    let path = format!("/v1/historique/{ns}/{service}");
    let v = match call(api, "GET", &path, Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let all = v["versions"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if all.is_empty() {
        println!("Aucune version gardée : l'historique commence au prochain changement.");
        return ExitCode::SUCCESS;
    }
    let text = |v: &Value| crate::rendu::plain(v.as_str().unwrap_or("?"));
    let width = all.iter().map(|v| text(&v["par"]).chars().count());
    let width = width.max().unwrap_or(0).max(3);
    println!(
        "{:<8} {:<20} {:<width$}  {:<44} CHANGÉ",
        "VERSION", "DATE", "PAR", "IMAGE"
    );
    for (i, v) in all.iter().enumerate() {
        let date = v["quand"].as_u64();
        let date = date.map_or("?".to_owned(), |s| {
            crate::rendu::date(s.saturating_mul(1000))
        });
        let changed: Vec<String> = v["change"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect();
        let mut end = changed.join(", ");
        if i == 0 {
            let sep = if end.is_empty() { "" } else { " " };
            end = format!("{end}{sep}(en place)");
        }
        println!(
            "{:<8} {date:<20} {:<width$}  {:<44} {end}",
            v["version"].as_u64().unwrap_or(0),
            text(&v["par"]),
            image(&text(&v["image"])),
        );
    }
    if all.len() > 1 {
        println!("Revenir à la précédente : `ruche revenir {service} -n {ns}`");
    }
    ExitCode::SUCCESS
}

/// Image avec le début de son empreinte : assez pour les distinguer.
fn image(reference: &str) -> String {
    match reference.split_once("@sha256:") {
        Some((name, d)) => format!("{name}@{}…", d.chars().take(12).collect::<String>()),
        None => reference.to_owned(),
    }
}

pub(crate) async fn back(
    api: &ApiClient,
    service: &str,
    ns: &str,
    version: Option<u64>,
    prendre: bool,
) -> ExitCode {
    let path = format!("/v1/revenir/{ns}/{service}");
    let body = json!({ "version": version, "prendre": prendre });
    match call(api, "POST", &path, body).await {
        Ok(v) => {
            print_diags(v.get("avertissements"));
            let n = v["version"].as_u64().unwrap_or(0);
            println!("✓ service/{ns}/{service} revenu à la version {n}");
            println!("  suivez-le avec `ruche status -n {ns}` ; corrigez aussi son fichier");
            ExitCode::SUCCESS
        }
        Err((v, code)) => {
            print_diags(v.get("diagnostics"));
            code
        }
    }
}
