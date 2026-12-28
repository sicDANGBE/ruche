//! `ruche sauvegarde` : mot de passe des copies.

use std::path::Path;
use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::Name;

use crate::debug::printable;
use crate::fail;
use crate::master::{Screen, give_up, line, read_shares, send};
use crate::mfa::{Echo, refused};

pub(crate) async fn cle(api: &ApiClient, machine: Option<&Name>) -> ExitCode {
    let what = "Collez 2 parts de la clé maître, une par ligne";
    let Some(shares) = read_shares(what, true).await else {
        give_up("Rien n'a été affiché.");
    };
    let mut chemin = "/v1/sauvegarde/cle".to_owned();
    if let Some(nom) = machine {
        chemin = format!("{chemin}?machine={nom}");
    }
    match send(api, &chemin, &shares).await {
        Ok((200, v)) => {
            let Some(mot) = v["mot_de_passe"].as_str() else {
                return fail("réponse du démon illisible");
            };
            montrer(mot, v["machine"].as_u64().unwrap_or_default(), None).await;
            ExitCode::SUCCESS
        }
        Ok((_, v)) => refused(&v),
        Err(e) => fail(e),
    }
}

/// Affiche le mot de passe des copies d'une machine, puis comment s'en servir :
/// sur le second écran dans un terminal, seul sur la sortie standard sinon.
pub async fn montrer(mot_de_passe: &str, machine: u64, depot: Option<&Path>) {
    let depot = depot.map_or("<dossier du dépôt>".into(), |d| {
        citer(&printable(&d.display().to_string()))
    });
    let screen = Screen::open();
    eprintln!("Mot de passe des copies de la machine numéro {machine} :");
    eprintln!();
    println!("{mot_de_passe}");
    eprintln!();
    if screen.0 {
        let _echo = Echo::off();
        eprint!("Entrée quand il est copié (il disparaîtra de l'écran) : ");
        if line().await.is_none() {
            drop((_echo, screen));
            give_up("Le mot de passe est effacé de l'écran.");
        }
    }
    drop(screen);
    eprintln!("⚠ Il ouvre à lui seul toutes les copies de cette machine, même après un");
    eprintln!("  `ruche rekey`. Ne le gardez pas et ne l'envoyez pas : 2 parts le redonnent.");
    eprintln!();
    eprintln!("Pour lire les copies avec restic, dans un terminal root (`sudo -s`) :");
    eprintln!("  read -rs RESTIC_PASSWORD");
    eprintln!("puis collez le mot de passe et validez : rien ne s'affiche, et il n'entre pas");
    eprintln!("dans l'historique du terminal. Ensuite :");
    eprintln!("  export RESTIC_PASSWORD");
    eprintln!("  restic -r {depot} snapshots");
    eprintln!("  unset RESTIC_PASSWORD");
}

/// Chemin à recopier dans un shell.
fn citer(chemin: &str) -> String {
    let simple = |c: char| c.is_alphanumeric() || "/._-+,:@%=".contains(c);
    match !chemin.is_empty() && chemin.chars().all(simple) {
        true => chemin.to_owned(),
        false => format!("'{}'", chemin.replace('\'', r"'\''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_path_is_safe_to_paste() {
        assert_eq!(citer("/mnt/disque2/ruche"), "/mnt/disque2/ruche");
        assert_eq!(citer("/mnt/mon disque"), "'/mnt/mon disque'");
        assert_eq!(citer("/mnt/$(id)'x"), r"'/mnt/$(id)'\''x'");
    }
}
