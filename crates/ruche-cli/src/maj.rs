//! `ruche --sur <machine> update` : mettre à jour une machine depuis le poste.
//!
//! La machine télécharge et vérifie elle-même la version signée : le poste ne
//! lui envoie aucun programme.

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use ruche_api::ApiClient;
use ruche_config::matrice::version;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::debug::printable;
use crate::mfa::{call, refused};
use crate::{UpdateArgs, fail};

/// Téléchargement, installation, 5 minutes pour être saine, retour à l'ancienne.
const PATIENCE: Duration = Duration::from_secs(20 * 60);
const TOUR: Duration = Duration::from_secs(2);

async fn lire(api: &ApiClient, chemin: &str) -> Result<Value, ExitCode> {
    match api.request("GET", chemin, None, &[]).await {
        Ok((200, b)) => Ok(serde_json::from_slice(&b).unwrap_or_default()),
        Ok((_, b)) => Err(refused(&serde_json::from_slice(&b).unwrap_or_default())),
        Err(e) => Err(fail(e)),
    }
}

pub(crate) async fn run(api: &ApiClient, sur: &str, a: &UpdateArgs) -> ExitCode {
    if a.suspendre || a.reprendre {
        return match crate::regler_maj(api, a.suspendre).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("erreur : {e}");
                ExitCode::FAILURE
            }
        };
    }
    if a.rester_verrouille {
        eprintln!("erreur : `--rester-verrouille` ne sert que sur la machine même");
        return ExitCode::FAILURE;
    }
    mettre_a_jour(api, sur, a).await.unwrap_or_else(|code| code)
}

async fn mettre_a_jour(api: &ApiClient, sur: &str, a: &UpdateArgs) -> Result<ExitCode, ExitCode> {
    let vers = match &a.version {
        Some(v) => {
            let vers = v.trim_start_matches('v').to_owned();
            let ici = texte(&lire(api, "/v1/maj").await?["ici"]);
            if version(&vers).is_some_and(|v| version(&ici).is_some_and(|i| i >= v)) {
                println!("✓ « {sur} » est déjà en Ruche {ici} : on ne revient pas en arrière");
                return Ok(ExitCode::SUCCESS);
            }
            println!("« {sur} » : Ruche {ici} → {vers}");
            vers
        }
        None => {
            let v = lire(api, "/v1/maj/publiee").await?;
            let (ici, publiee) = (texte(&v["ici"]), texte(&v["publiee"]));
            if v["plus_recente"] != true {
                println!("✓ « {sur} » est à jour : Ruche {ici}");
                return Ok(ExitCode::SUCCESS);
            }
            println!("« {sur} » : Ruche {ici} → {publiee}");
            println!("notes : https://github.com/sicDANGBE/ruche/releases/tag/v{publiee}");
            publiee
        }
    };
    if a.verifier {
        println!("  Rien n'a été modifié. Pour l'installer : ruche --sur {sur} update {vers}");
        return Ok(ExitCode::SUCCESS);
    }
    let r = call(api, "POST", "/v1/maj", json!({ "version": vers })).await;
    r.map_err(|(_, code)| code)?;
    println!("✓ signature vérifiée ; la machine télécharge, puis s'installe");
    println!("  Ctrl-C n'arrête rien. Si la nouvelle version ne va pas, elle remet l'ancienne.");
    Ok(suivre(api, sur, &vers).await)
}

/// Attend la fin. La machine redémarre Ruche : ne pas répondre est normal.
async fn suivre(api: &ApiClient, sur: &str, vers: &str) -> ExitCode {
    let mut debut = Instant::now();
    let mut dit = false;
    while debut.elapsed() < PATIENCE {
        tokio::time::sleep(TOUR).await;
        eprint!(".");
        let _ = std::io::stderr().flush();
        let r = tokio::time::timeout(TOUR * 5, api.request("GET", "/v1/maj", None, &[])).await;
        let Ok(Ok((200, b))) = r else { continue };
        let v: Value = serde_json::from_slice(&b).unwrap_or_default();
        if v["version"] != vers {
            continue;
        }
        // Elle a sa propre limite, une heure : ce temps ne compte pas ici.
        if let Some(quoi) = v["attend"].as_str() {
            if !dit {
                eprintln!();
                println!(
                    "  une {} est en cours : la machine attend sa fin, 1 h au plus",
                    printable(quoi)
                );
                dit = true;
            }
            debut = Instant::now();
        }
        match v["etat"].as_str() {
            Some("faite") => {
                eprintln!();
                println!("✓ « {sur} » est en Ruche {vers}, déverrouillé, services prêts");
                println!(
                    "  Dans un cluster, si c'est le maître, les autres suivent 10 minutes après :"
                );
                println!("  ruche --sur {sur} node");
                return ExitCode::SUCCESS;
            }
            Some("echec") => {
                eprintln!();
                eprintln!(
                    "error[R1815]: mise à jour échouée : {}",
                    texte(&v["raison"])
                );
                eprintln!("   = aide : « {sur} » tourne en Ruche {}", texte(&v["ici"]));
                return ExitCode::FAILURE;
            }
            _ => {}
        }
    }
    eprintln!();
    eprintln!("error[R1815]: « {sur} » n'a pas dit si la mise à jour est finie");
    eprintln!(
        "   = aide : `ruche --sur {sur} status` ; sinon, à l'écran : `journalctl -u ruche-maj`"
    );
    ExitCode::FAILURE
}

fn texte(v: &Value) -> String {
    printable(v.as_str().unwrap_or("?")).to_string()
}
