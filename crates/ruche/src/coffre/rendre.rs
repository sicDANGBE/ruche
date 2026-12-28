//! Sur la machine qui a le disque, sans démon ni réseau, quand l'autre est perdue ou
//! piratée.
//!
//! `ruche disque rendre` : son dépôt, tel qu'il était à une date. Le contenu reste
//! chiffré ; restic et `ruche restaurer --machine` le lisent tel quel.
//!
//! `ruche disque mettre-de-cote` : ce dépôt change de nom, et l'autre machine, assainie,
//! repart dans un neuf.

use std::io::{ErrorKind, IsTerminal};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, UNIX_EPOCH};

use ruche_coffre::{DE_COTE, Dossier, Vue};
use ruche_core::human;

use super::cle;
use super::recevoir::A_NOUS;
use super::service::nom_depot;

/// Nom de dépôt au début de ce nom de dossier, même mis de côté.
fn nom_du_depot(dossier: &str) -> Option<&str> {
    let nom = dossier.split_once(DE_COTE).map_or(dossier, |(n, _)| n);
    let (m, n) = nom.strip_prefix("machine-")?.split_once('-')?;
    (nom == nom_depot(m.parse().ok()?, n.parse().ok()?)).then_some(nom)
}

/// Met ces dépôts de côté, sans rien effacer.
pub fn mettre_de_cote(depots: &[PathBuf]) -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    for d in depots {
        match de_cote(d) {
            Ok(la) => println!("✓ gardé dans {}", la.display()),
            Err(e) => {
                eprintln!("erreur : {} : {e}", d.display());
                code = ExitCode::FAILURE;
            }
        }
    }
    if code == ExitCode::SUCCESS {
        println!(
            "  pour que l'autre machine reparte dans un dépôt neuf : `sudo ruche disque accepter <nom du disque>`, ici et sur elle"
        );
    }
    code
}

fn de_cote(depot: &Path) -> Result<PathBuf, String> {
    let dit = |e: std::io::Error| match e.kind() {
        ErrorKind::PermissionDenied => "relancez avec `sudo`".to_owned(),
        _ => e.to_string(),
    };
    let reel = depot.canonicalize().map_err(dit)?;
    let nom = reel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let depot = nom_du_depot(nom);
    if depot.is_some_and(|d| d != nom) {
        return Ok(reel);
    }
    if depot.is_none() || !reel.is_dir() {
        return Err("donnez un dossier `machine-…` du disque".into());
    }
    ruche_coffre::mettre_de_cote(&reel).map_err(|e| match e.kind() {
        ErrorKind::WouldBlock => {
            "une machine s'en sert : arrêtez Ruche sur elle, ou excluez-la (`ruche node evict`)"
                .into()
        }
        _ => dit(e),
    })
}

/// Recopie dans `<vers>/<nom du dépôt>` ce dépôt ; avec `avant`, en secondes Unix, ce qui y était arrivé
/// avant cette date, corbeille comprise.
pub fn commande(depot: &Path, vers: &Path, avant: Option<u64>) -> ExitCode {
    match rendre(depot, vers, avant) {
        Ok((fichiers, octets, la)) => {
            println!(
                "✓ {fichiers} fichiers, {}, dans {}",
                human(octets),
                la.display()
            );
            println!(
                "  remonter ce serveur ailleurs : `ruche restaurer --machine --depuis {}`",
                vers.display()
            );
            println!(
                "  le mot de passe, pour restic : `ruche sauvegarde cle --depuis {}`",
                la.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("erreur : {e}");
            ExitCode::FAILURE
        }
    }
}

fn rendre(depot: &Path, vers: &Path, avant: Option<u64>) -> Result<(u64, u64, PathBuf), String> {
    let dit = |ou: &Path, e: std::io::Error| match e.kind() {
        ErrorKind::PermissionDenied => format!("{} : relancez avec `sudo`", ou.display()),
        _ => format!("{} : {e}", ou.display()),
    };
    let source = Dossier::ouvrir(depot).map_err(|e| dit(depot, e))?;
    let date = avant.map(|a| UNIX_EPOCH + Duration::from_secs(a));
    let vue = Vue::new(&source, date, A_NOUS, &mut || Ok(())).map_err(|e| dit(depot, e))?;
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
    let creer = |d: &Path| match std::fs::DirBuilder::new().mode(0o700).create(d) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(dit(d, e)),
        _ => Ok(()),
    };
    let reel = |p: &Path| p.canonicalize().map_err(|e| dit(p, e));
    let ici = reel(depot)?;
    let dossier = ici.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // `ruche restaurer --machine` ne connaît que ces noms.
    let nom = match nom_du_depot(dossier) {
        Some(nom) => nom.to_owned(),
        None => {
            let lu = std::fs::read(ici.join(cle::FICHIER)).ok();
            let machine = lu.and_then(|o| cle::lire(&o).ok()).map(|(m, _)| m);
            let machine = machine.ok_or(
                "ce dossier a perdu son nom : rendez-lui celui du dépôt, `machine-<numéro>-<n>`",
            )?;
            nom_depot(machine, 1)
        }
    };
    creer(vers)?;
    let arrivee = reel(vers)?;
    if arrivee.starts_with(&ici) || ici.parent() == Some(&arrivee) {
        return Err("choisissez un dossier hors du disque des copies".into());
    }
    let la = &arrivee.join(nom);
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
    creer(la)?;
    let ecran = std::io::stderr().is_terminal();
    let mut dite = u64::MAX;
    let mut suivi = |faits: u64| {
        let part = faits * 100 / octets.max(1);
        if ecran && part != dite {
            eprint!("\r\x1b[K  {part} % ({})", human(octets));
            dite = part;
        }
    };
    let fait = vue.rendre(&source, la, &mut suivi);
    if ecran {
        eprintln!();
    }
    fait.map_err(|e| match e.kind() {
        ErrorKind::DirectoryNotEmpty => format!("{} doit être vide", la.display()),
        ErrorKind::NotFound => {
            "une copie ou un ménage a bougé des fichiers pendant ce temps : videz le dossier d'arrivée, puis relancez".into()
        }
        _ => format!("copie arrêtée : {e} ; videz {} avant de relancer", la.display()),
    })?;
    Ok((fichiers, octets, la.clone()))
}
