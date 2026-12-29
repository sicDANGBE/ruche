//! `ruche image` : contrôle des images.

use std::io::Write;
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::ImageAction;
use crate::debug::printable;
use crate::mfa::{call, refused};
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
        ImageAction::Empreinte { image, namespace } => {
            empreinte(api, image, namespace.as_deref()).await
        }
        ImageAction::Sbom { image, namespace } => sbom(api, image, namespace.as_deref()).await,
    }
}

fn target(image: &str, ns: Option<&str>) -> Value {
    let mut body = json!({ "image": image });
    if let Some(ns) = ns {
        body["namespace"] = json!(ns);
    }
    body
}

/// Deux lignes à recopier sous `[image]`.
async fn empreinte(api: &ApiClient, image: &str, ns: Option<&str>) -> ExitCode {
    match call(api, "POST", "/v1/images/empreinte", target(image, ns)).await {
        Ok(v) => {
            println!("# {image}\nref = \"{}\"", printable(text(&v["reference"])));
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Rend les octets du nœud tels quels : ils ne changent pas d'un appel à l'autre.
async fn sbom(api: &ApiClient, image: &str, ns: Option<&str>) -> ExitCode {
    let body = target(image, ns).to_string().into_bytes();
    let sent = api.request("POST", "/v1/images/sbom", Some(body), &[]);
    let r = crate::patient(sent).await;
    match r {
        Ok((200, doc)) => match std::io::stdout().write_all(&doc) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => crate::fail(e),
        },
        Ok((_, b)) => refused(&serde_json::from_slice(&b).unwrap_or(Value::Null)),
        Err(e) => crate::fail(e),
    }
}

async fn check(api: &ApiClient, image: &str, ns: Option<&str>, as_json: bool) -> ExitCode {
    let sent = call(api, "POST", "/v1/images/check", target(image, ns));
    let v = match crate::patient(sent).await {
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

/// La référence va sur la sortie standard, le reste à côté : un script peut
/// la reprendre telle quelle.
pub(crate) async fn harden(api: &ApiClient, body: Value) -> ExitCode {
    let sent = call(api, "POST", "/v1/images/harden", body);
    let v = match crate::patient(sent).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let done = v["corrections"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if done.is_empty() {
        eprintln!("image déjà conforme, rien à corriger :");
    }
    for c in done.iter().take(MANY) {
        eprintln!("✓ {}", printable(text(c)));
    }
    if done.len() > MANY {
        eprintln!("✓ et {} autres corrections", done.len() - MANY);
    }
    if v["utilisateur_change"] == true {
        eprintln!(
            "\n⚠ L'application ne tourne plus sous l'utilisateur prévu par ses auteurs : essayez-la\n  \
             avant de la mettre en service. Beaucoup d'images officielles ont aussi une variante\n  \
             non root, comme `nginxinc/nginx-unprivileged`.\n  \
             Un volume déjà rempli garde son propriétaire : s'il n'est pas celui affiché plus haut,\n  \
             l'application ne lira plus ses données. Relancez alors avec `--user` et son numéro."
        );
    }
    if let Some(a) = v["alerte"].as_str() {
        eprintln!("\n⚠ {}", printable(a));
    }
    let mut left = v["regles"].clone();
    if let Some(l) = left.as_array_mut() {
        l.retain(|r| r["etat"] == "manque");
        if !l.is_empty() {
            eprint!(
                "\nReste à régler, l'image serait refusée :\n{}",
                report(&left)
            );
            return ExitCode::FAILURE;
        }
    }
    eprintln!("\nÀ mettre dans `[image] ref` du service :");
    println!("{}", text(&v["image"]));
    ExitCode::SUCCESS
}

/// Corrections montrées.
const MANY: usize = 40;
