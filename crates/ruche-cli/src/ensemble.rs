//! `ruche apply --ensemble` : tout un dossier, ou rien.

use std::path::Path;
use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::{fail, objects, patient, print_diags, print_refusal};

/// Ce qui arrive à un objet : code de l'API, signe, et accord au compte.
const ACTIONS: [(&str, &str, &str); 4] = [
    ("cree", "+", "créé"),
    ("change", "~", "changé"),
    ("retire", "-", "retiré"),
    ("en-trop", "!", "absent du dossier"),
];

/// `options` : `essai`, `retirer` et `prendre`.
pub(crate) async fn apply(api: &ApiClient, path: &Path, nom: &str, mut options: Value) -> ExitCode {
    let fichiers = match objects(path) {
        Ok((f, true)) => f,
        Ok((_, false)) => return fail("rien n'a été envoyé"),
        Err(code) => return code,
    };
    let fichiers = fichiers.into_iter();
    let fichiers = fichiers.map(|(f, t)| json!({ "nom": f.display().to_string(), "texte": t }));
    options["nom"] = json!(nom);
    options["fichiers"] = fichiers.collect();
    let essai = options["essai"] == true;
    let corps = Some(options.to_string().into_bytes());
    match patient(api.request("POST", "/v1/ensemble", corps, &[])).await {
        Ok((200, corps)) => {
            let v: Value = serde_json::from_slice(&corps).unwrap_or(Value::Null);
            print_diags(v.get("avertissements"));
            montrer(nom, &v, essai);
            ExitCode::SUCCESS
        }
        Ok((_, corps)) => {
            print_refusal(nom, &corps);
            if corps_a_diagnostics(&corps) {
                eprintln!("Rien n'a été changé.");
            }
            ExitCode::FAILURE
        }
        Err(e) => fail(e),
    }
}

fn corps_a_diagnostics(corps: &[u8]) -> bool {
    serde_json::from_slice::<Value>(corps).is_ok_and(|v| v["diagnostics"].is_array())
}

/// « 2 créés », « 1 changé ».
fn compte(n: usize, mot: &str) -> String {
    format!("{n} {mot}{}", if n > 1 { "s" } else { "" })
}

fn montrer(nom: &str, v: &Value, essai: bool) {
    let objets = v["objets"].as_array().map(Vec::as_slice);
    let objets = objets.unwrap_or_default();
    let mut bilan = vec![];
    for (action, signe, mot) in ACTIONS {
        let siens: Vec<&Value> = objets.iter().filter(|o| o["action"] == action).collect();
        for o in &siens {
            let cle = printable(o["key"].as_str().unwrap_or("?"));
            println!("{signe} {cle}");
        }
        if !siens.is_empty() && action != "en-trop" {
            bilan.push(compte(siens.len(), mot));
        }
    }
    for o in objets.iter().filter(|o| o["de"].is_string()) {
        let cle = printable(o["key"].as_str().unwrap_or("?"));
        let de = printable(o["de"].as_str().unwrap_or("?"));
        let pris = if essai { "serait pris" } else { "pris" };
        println!("  {cle} {pris} à l'ensemble « {de} »");
    }
    let egaux = objets.iter().filter(|o| o["action"] == "inchange").count();
    if egaux > 0 {
        bilan.push(compte(egaux, "inchangé"));
    }
    let bilan = bilan.join(", ");
    match essai {
        true => println!("{nom} : {bilan}. Rien n'a été changé (`--dry-run`)."),
        false => println!("✓ {nom} : {bilan} (révision {})", v["revision"]),
    }
    if objets.iter().any(|o| o["action"] == "en-trop") {
        eprintln!(
            "Les objets marqués « ! » ne sont plus dans le dossier. Ils sont gardés ; pour les supprimer : `--retirer`"
        );
    }
}
