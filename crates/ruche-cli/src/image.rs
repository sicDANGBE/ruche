//! `ruche image` : contrôle des images.

use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::ImageAction;
use crate::debug::printable;
use crate::mfa::call;
use crate::status::{self, text};

/// Détails montrés par règle ; `--json` les donne tous.
const SHOWN: usize = 10;

pub(crate) async fn run(api: &ApiClient, action: &ImageAction) -> ExitCode {
    match action {
        ImageAction::Check {
            image,
            namespace,
            json,
        } => check(api, image, namespace.as_deref(), *json).await,
    }
}

async fn check(api: &ApiClient, image: &str, ns: Option<&str>, as_json: bool) -> ExitCode {
    let mut body = json!({ "image": image });
    if let Some(ns) = ns {
        body["namespace"] = json!(ns);
    }
    let v = match crate::patient(call(api, "POST", "/v1/images/check", body)).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    if as_json {
        status::json(&v);
    } else {
        println!("{image}\n");
        print!("{}", report(&v["regles"]));
        match v["conforme"] == true {
            true => println!("\n✓ acceptée au niveau `durci`"),
            false => println!("\n✗ refusée au niveau `durci`"),
        }
    }
    match v["conforme"] == true {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    }
}

/// Une ligne par règle, puis ce qui ne va pas. Les chemins viennent de
/// l'image : ils ne doivent pas piloter le terminal.
pub(crate) fn report(rules: &Value) -> String {
    let mut out = String::new();
    for r in rules.as_array().into_iter().flatten() {
        let mark = match text(&r["etat"]) {
            "ok" => "✓",
            "averti" => "⚠",
            _ => "✗",
        };
        out += &format!("{mark} {:<3}  {}\n", text(&r["regle"]), text(&r["titre"]));
        let details = r["details"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        for d in details.iter().take(SHOWN) {
            let note = match d["note"].as_str() {
                Some(n) => format!(" : {}", printable(n)),
                None => String::new(),
            };
            out += &format!("       {}{note}\n", printable(text(&d["sujet"])));
        }
        if details.len() > SHOWN {
            out += &format!("       et {} autres\n", details.len() - SHOWN);
        }
        if let Some(a) = r["aide"].as_str() {
            out += &format!("       = aide : {a}\n");
        }
    }
    out
}
