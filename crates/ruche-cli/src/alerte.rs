//! `ruche alerte` : être prévenu sans regarder.

use std::io::{IsTerminal, Read};
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::mfa::{call, read_hidden};
use crate::{AlerteAction, fail, printable};

pub(crate) async fn run(api: &ApiClient, action: Option<&AlerteAction>, as_json: bool) -> ExitCode {
    let r = match action {
        None => call(api, "GET", "/v1/alerte", Value::Null).await,
        Some(AlerteAction::Set { forme, sans }) => {
            let adresse = match adresse().await {
                Ok(a) => a,
                Err(e) => return fail(e),
            };
            let corps = json!({ "adresse": adresse, "forme": forme, "sans": sans });
            call(api, "PUT", "/v1/alerte", corps).await
        }
        Some(AlerteAction::Essai) => {
            let r = call(api, "POST", "/v1/alerte/essai", Value::Null).await;
            if r.is_ok() {
                println!("✓ message d'essai accepté : regardez s'il est arrivé");
            }
            return r.map_or_else(|(_, c)| c, |_| ExitCode::SUCCESS);
        }
        Some(AlerteAction::Retirer) => call(api, "DELETE", "/v1/alerte", Value::Null).await,
    };
    let v = match r {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    if as_json {
        return crate::status::json(&v);
    }
    print!("{}", dire(&v["alerte"]));
    if matches!(action, Some(AlerteAction::Set { .. })) {
        println!("Vérifiez qu'un message arrive : `sudo ruche alerte essai`");
    }
    ExitCode::SUCCESS
}

/// Adresse tapée sans écho, ou envoyée par un tube.
async fn adresse() -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        return Ok(read_hidden("Adresse (https://…) : ")
            .await
            .trim()
            .to_owned());
    }
    let mut v = String::new();
    let r = std::io::stdin().lock().take(4096).read_to_string(&mut v);
    r.map_err(|e| format!("entrée : {e}"))?;
    Ok(v.trim().to_owned())
}

fn dire(v: &Value) -> String {
    let texte = |k: &str| printable(v[k].as_str().unwrap_or("?"));
    if v.is_null() {
        return "Aucune alerte réglée : `sudo ruche alerte set`\n".into();
    }
    let mut out = format!(
        "Alertes envoyées à {} ({})\n",
        texte("hote"),
        texte("forme")
    );
    let sans: Vec<_> = v["sans"].as_array().into_iter().flatten().collect();
    if !sans.is_empty() {
        let sans: Vec<_> = sans
            .iter()
            .filter_map(|c| c.as_str())
            .map(printable)
            .collect();
        out += &format!("  sauf {}\n", sans.join(", "));
    }
    let quand = v["dernier"].as_u64().map(|s| crate::rendu::date(s * 1000));
    match (quand, v["erreur"].as_str()) {
        (None, _) => {}
        (Some(q), None) => out += &format!("  dernier message : {q}\n"),
        (Some(q), Some(e)) => {
            out += &format!("  ⚠ échec du dernier message, {q} : {}\n", printable(e));
        }
    }
    match v["attente"].as_u64() {
        None | Some(0) => {}
        Some(n) => out += &format!("  en attente : {n}\n"),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_in_words() {
        assert!(dire(&Value::Null).contains("alerte set"));
        let t = dire(&json!({
            "hote": "ntfy.sh", "forme": "ntfy", "sans": ["W1660"],
            "dernier": 1_798_390_000u64, "erreur": "pas de réponse", "attente": 2,
        }));
        assert!(
            t.contains("ntfy.sh (ntfy)") && t.contains("sauf W1660"),
            "{t}"
        );
        assert!(
            t.contains("pas de réponse") && t.contains("en attente : 2"),
            "{t}"
        );
    }
}
