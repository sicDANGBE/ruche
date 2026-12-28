//! `ruche disque rendre` : le dépôt d'une autre machine, tel qu'il était à une date.
//!
//! Se lance sur la machine qui a le disque, sans démon ni réseau : c'est le dernier
//! recours quand l'autre est perdue ou piratée. Le contenu reste chiffré ; restic et
//! `ruche restaurer --machine` le lisent tel quel.

use std::io::{ErrorKind, IsTerminal};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, UNIX_EPOCH};

use ruche_coffre::{Dossier, Vue};
use ruche_core::human;

use super::recevoir::A_NOUS;

/// Recopie dans `vers` ce dépôt ; avec `avant`, en secondes Unix, ce qui y était arrivé
/// avant cette date, corbeille comprise.
pub fn commande(depot: &Path, vers: &Path, avant: Option<u64>) -> ExitCode {
    match rendre(depot, vers, avant) {
        Ok((fichiers, octets)) => {
            println!(
                "✓ {fichiers} fichiers, {}, dans {}",
                human(octets),
                vers.display()
            );
            println!(
                "  remonter ce serveur ailleurs : `ruche restaurer --machine --depuis <ce dossier>`"
            );
            println!(
                "  le mot de passe, pour restic : `ruche sauvegarde cle --depuis <ce dossier>`"
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("erreur : {e}");
            ExitCode::FAILURE
        }
    }
}

fn rendre(depot: &Path, vers: &Path, avant: Option<u64>) -> Result<(u64, u64), String> {
    let dit = |ou: &Path, e: std::io::Error| match e.kind() {
        ErrorKind::PermissionDenied => format!("{} : relancez avec `sudo`", ou.display()),
        _ => format!("{} : {e}", ou.display()),
    };
    let source = Dossier::ouvrir(depot).map_err(|e| dit(depot, e))?;
    let date = avant.map(|a| UNIX_EPOCH + Duration::from_secs(a));
    let vue = Vue::new(&source, date, A_NOUS).map_err(|e| dit(depot, e))?;
    if vue.vide() {
        return Err(match avant {
            Some(_) => format!(
                "rien n'était encore arrivé dans {} à cette date",
                depot.display()
            ),
            None => format!(
                "{} n'est pas un dépôt ; donnez le dossier `machine-…` du disque",
                depot.display()
            ),
        });
    }
    let (fichiers, octets) = vue.taille();
    match std::fs::DirBuilder::new().mode(0o700).create(vers) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(dit(vers, e)),
        _ => {}
    }
    let reel = |p: &Path| p.canonicalize().map_err(|e| dit(p, e));
    if reel(vers)?.starts_with(reel(depot)?) {
        return Err("choisissez un dossier hors du dépôt".into());
    }
    let (libre, _) = Dossier::ouvrir(vers)
        .and_then(|d| d.libre())
        .map_err(|e| dit(vers, e))?;
    if libre < octets {
        return Err(format!(
            "{} : il faut {}, il reste {}",
            vers.display(),
            human(octets),
            human(libre)
        ));
    }
    let ecran = std::io::stderr().is_terminal();
    let mut dite = u64::MAX;
    let mut suivi = |faits: u64| {
        let part = faits * 100 / octets.max(1);
        if ecran && part != dite {
            eprint!("\r\x1b[K  {part} % ({})", human(octets));
            dite = part;
        }
    };
    let fait = vue.rendre(&source, vers, &mut suivi);
    if ecran {
        eprintln!();
    }
    fait.map_err(|e| match e.kind() {
        ErrorKind::DirectoryNotEmpty => format!("{} doit être vide", vers.display()),
        ErrorKind::NotFound => {
            "une copie ou un ménage a bougé des fichiers pendant ce temps : videz le dossier d'arrivée, puis relancez".into()
        }
        _ => format!("copie arrêtée : {e} ; videz {} avant de relancer", vers.display()),
    })?;
    Ok((fichiers, octets))
}
