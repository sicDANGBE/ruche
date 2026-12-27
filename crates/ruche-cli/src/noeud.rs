//! `ruche node` et `ruche join` : machines du cluster.

use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::debug::printable;
use crate::mfa::{call, read_hidden};

fn texte(v: &Value) -> String {
    printable(v.as_str().unwrap_or("?")).to_string()
}

/// Jeton prêt à recopier, avec la commande qui l'attend.
fn donner(v: &Value, commande: &str) {
    eprintln!("Sur l'autre machine, dans les 15 minutes :\n");
    println!("  sudo ruche {commande}{}", texte(&v["jeton"]));
    let vers: Vec<String> = v["adresses"]
        .as_array()
        .into_iter()
        .flatten()
        .map(texte)
        .collect();
    eprintln!("\nElle joindra cette machine par : {}", vers.join(", "));
}

pub(crate) async fn invite(
    api: &ApiClient,
    nom: &str,
    temoin: bool,
    adresses: &[String],
    jeton: Option<&str>,
) -> ExitCode {
    let jeton = match jeton {
        Some("-") => Some(read_hidden("Jeton : ").await),
        j => j.map(str::to_owned),
    };
    let body = json!({ "nom": nom, "temoin": temoin, "adresses": adresses, "jeton": jeton });
    match call(api, "POST", "/v1/noeuds/invitations", body).await {
        Ok(v) if v["jointe"].is_string() => {
            println!(
                "✓ {nom} joint par {}, identité vérifiée : il est dans le cluster",
                texte(&v["jointe"])
            );
            ExitCode::SUCCESS
        }
        Ok(v) => {
            donner(&v, "join ");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// `ruche join --attendre`
pub(crate) async fn wait(api: &ApiClient, adresses: &[String]) -> ExitCode {
    let body = json!({ "adresses": adresses });
    match call(api, "POST", "/v1/rejoindre/attente", body).await {
        Ok(v) => {
            donner(&v, "node invite <nom> --jeton ");
            eprintln!("Ajoutez `--temoin` si cette machine est louée. Résultat : `ruche node`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn join(api: &ApiClient, jeton: Option<&str>) -> ExitCode {
    let jeton = match jeton {
        Some(j) => j.to_owned(),
        None => read_hidden("Jeton : ").await,
    };
    match call(api, "POST", "/v1/rejoindre", json!({ "jeton": jeton })).await {
        Ok(v) => {
            println!(
                "✓ {} joint par {}, identité vérifiée",
                texte(&v["par"]),
                texte(&v["adresse"])
            );
            println!(
                "✓ cette machine s'appelle « {} » et a rejoint le cluster",
                texte(&v["nom"])
            );
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn list(api: &ApiClient, en_json: bool) -> ExitCode {
    match call(api, "GET", "/v1/noeuds", Value::Null).await {
        Ok(v) if en_json => {
            println!("{v:#}");
            ExitCode::SUCCESS
        }
        Ok(v) => {
            print!("{}", tableau(&v["noeuds"]));
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn evict(api: &ApiClient, nom: &str) -> ExitCode {
    match call(api, "DELETE", &format!("/v1/noeuds/{nom}"), Value::Null).await {
        Ok(v) => {
            let prevenue = v["prevenue"] == true;
            if v["ici"] == true {
                println!("✓ cette machine a quitté le cluster ; elle garde ses services");
                if !prevenue {
                    println!(
                        "  Les autres ne l'ont pas su : lancez `ruche node evict {nom}` sur la machine qui a créé le cluster"
                    );
                }
            } else {
                println!("✓ {nom} est retiré du cluster : sa clé n'ouvre plus rien ici");
                if !prevenue {
                    println!(
                        "  Il était absent : ses services tournent peut-être encore. Pour qu'il oublie le cluster : `ruche node evict {nom}` sur lui"
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

pub(crate) async fn port(api: &ApiClient, nom: &str, port: u16) -> ExitCode {
    let path = format!("/v1/noeuds/{nom}/port");
    match call(api, "PUT", &path, json!({ "port": port })).await {
        Ok(_) if port == 443 => {
            println!("✓ les machines joignent {nom} par le 443");
            ExitCode::SUCCESS
        }
        Ok(_) => {
            println!("✓ les machines joignent {nom} par le port {port}, sinon par le 443");
            println!("  Ouvrez {port}/tcp dans son pare-feu, et chez son hébergeur");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

fn duree(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..172_800 => format!("{} h", s / 3600),
        _ => format!("{} j", s / 86_400),
    }
}

fn etat(n: &Value) -> String {
    if n["ici"] == true {
        return "présent (ici)".into();
    }
    if let Some(r) = n["refus"].as_str() {
        return format!("refusé : {}", printable(r));
    }
    if n["presente"] == true {
        return match n["aller_retour_ms"].as_u64() {
            Some(ms) => format!("présent ({ms} ms)"),
            None => "présent".into(),
        };
    }
    match n["vue_il_y_a"].as_u64() {
        Some(s) => format!("absent depuis {}", duree(s)),
        None => "absent".into(),
    }
}

/// Tableau de `ruche node`.
fn tableau(noeuds: &Value) -> String {
    let noeuds = noeuds.as_array().map(Vec::as_slice).unwrap_or_default();
    if noeuds.is_empty() {
        return "Cette machine est seule. En ajouter une : `ruche node invite <nom>`\n".into();
    }
    let mut lignes = vec![["NOM", "RÔLE", "ÉTAT", "VERSION"].map(String::from)];
    lignes.extend(noeuds.iter().map(|n| {
        let role = match n["role"].as_str() {
            Some("maitre") => "maître",
            Some("temoin") => "témoin",
            _ => "second",
        };
        [
            texte(&n["nom"]),
            role.into(),
            etat(n),
            n["version"]
                .as_str()
                .map_or("-".into(), |v| printable(v).to_string()),
        ]
    }));
    let large = |i: usize| {
        lignes
            .iter()
            .map(|l| l[i].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (a, b, c) = (large(0), large(1), large(2));
    lignes
        .iter()
        .map(|[n, r, e, v]| format!("{n:<a$}  {r:<b$}  {e:<c$}  {v}\n"))
        .collect::<String>()
        + "Dans cette version, chaque machine garde ses propres services et réglages.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_shows_role_and_state() {
        let v = json!([
            { "nom": "dsm01", "role": "maitre", "ici": true, "presente": true, "version": "0.2.0" },
            { "nom": "pc", "role": "second", "presente": false, "vue_il_y_a": 10_900, "version": "0.2.0" },
            { "nom": "ionos", "role": "temoin", "presente": true, "aller_retour_ms": 24, "version": "0.2.0" },
            { "nom": "neuf", "role": "second", "presente": false },
        ]);
        let attendu = "\
NOM    RÔLE    ÉTAT               VERSION
dsm01  maître  présent (ici)      0.2.0
pc     second  absent depuis 3 h  0.2.0
ionos  témoin  présent (24 ms)    0.2.0
neuf   second  absent             -
";
        assert!(tableau(&v).starts_with(attendu), "{}", tableau(&v));
        assert!(tableau(&json!([])).contains("seule"));
    }
}
