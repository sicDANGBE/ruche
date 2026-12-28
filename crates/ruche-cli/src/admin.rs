//! `ruche admin` : par où s'administre une machine à distance.

use std::process::ExitCode;

use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::fail;
use crate::mfa::{call, refused};

/// Réglages de l'administration à distance.
#[derive(Debug, clap::Subcommand)]
pub enum AdminAction {
    /// Permet ou non d'administrer depuis l'extérieur, par le port 443.
    ///
    /// Mêmes clés et même code du téléphone que sur le réseau local. Sans ce
    /// réglage, le 443 refuse ce protocole comme tout protocole inconnu.
    Exterieur {
        /// `oui` ou `non`.
        #[arg(value_parser = ["oui", "non"])]
        etat: String,
    },
}

const CHEMIN: &str = "/v1/acces/exterieur";

pub(crate) async fn run(api: &ApiClient, action: Option<&AdminAction>) -> ExitCode {
    let Some(AdminAction::Exterieur { etat }) = action else {
        return montrer(api).await;
    };
    let oui = etat == "oui";
    if let Err((_, code)) = call(api, "PUT", CHEMIN, json!({ "exterieur": oui })).await {
        return code;
    }
    dire(oui);
    if oui {
        println!("\nSur votre poste, retenez cette entrée sous un autre nom :\n");
        println!("  ruche cible add dehors <carte> --adresse <nom ou adresse publique>:443\n");
        println!("(la carte : `ruche node carte` ; le 443 doit arriver jusqu'à cette machine)");
    }
    ExitCode::SUCCESS
}

async fn montrer(api: &ApiClient) -> ExitCode {
    match api.request("GET", CHEMIN, None, &[]).await {
        Ok((statut, b)) => {
            let v: Value = serde_json::from_slice(&b).unwrap_or_default();
            if statut != 200 {
                return refused(&v);
            }
            dire(v["exterieur"] == true);
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn dire(oui: bool) {
    if oui {
        println!("administration de l'extérieur : ouverte, par le 443");
    } else {
        println!("administration de l'extérieur : fermée");
    }
}
