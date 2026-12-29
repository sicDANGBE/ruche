//! Quel dépôt du disque ouvrir pour remonter un serveur.
//!
//! Un disque en a plusieurs après `ruche sauvegarde cle --renouveler`, et chacun veut les
//! parts qui servaient à sa dernière copie : tous sont essayés avec celles données.

use ruche_cli::jour;
use ruche_secrets::Share;

use super::super::Echec;
use super::super::service::Lanceur;
use super::{Contenu, Depot, LESQUELLES};

/// Lit la copie dans le plus récent des dépôts qui s'ouvre et en a une. Ce que les autres
/// ont refusé est dans [`Contenu::alertes`].
pub async fn lire(
    lanceur: &Lanceur,
    depots: &[Depot],
    parts: &[Share],
    copie: Option<&str>,
) -> Result<Contenu, Echec> {
    let mut refuses: Vec<(&Depot, Echec)> = vec![];
    for (i, d) in depots.iter().enumerate() {
        let mut c = match Contenu::lire(lanceur, d, parts, copie).await {
            Ok(c) => c,
            Err(e) => {
                refuses.push((d, e));
                continue;
            }
        };
        c.loin = depots
            .iter()
            .filter(|d| d.loin.is_some())
            .cloned()
            .collect();
        let (vides, fermes): (Vec<_>, Vec<_>) =
            refuses.into_iter().partition(|(_, e)| e.code == "R1726");
        if copie.is_none() {
            c.plus_recent = vides.first().map(|(d, _)| d.chemin());
        }
        for (d, e) in fermes {
            c.alertes.push(format!(
                "dépôt plus récent, pas ouvert : {} ; ce qu'il a de plus que cette copie manquera",
                pourquoi(d, &e)
            ));
        }
        // Plus rien copié depuis `cle --renouveler` : le démon les y prendra aussi.
        for ancien in &depots[i + 1..] {
            if let Err(e) = c.completer(lanceur, ancien, parts).await {
                c.alertes.push(format!(
                    "dépôt plus ancien, pas ouvert : {} ; Ruche l'essaiera encore, avec la clé que son état garde",
                    pourquoi(ancien, &e)
                ));
            }
        }
        return Ok(c);
    }
    Err(aucun(refuses))
}

/// Ce que ce dépôt demande, ou ce qu'il a.
fn pourquoi(d: &Depot, e: &Echec) -> String {
    let ou = d.chemin();
    let ou = ou.display();
    match (e.code.as_str(), d.servait()) {
        ("R1401", Some(date)) => format!(
            "{ou} demande d'autres parts, celles qui servaient le {}",
            jour(date)
        ),
        ("R1401", None) => format!("{ou} demande d'autres parts"),
        _ => format!("{ou} : {}", e.texte),
    }
}

/// Aucun n'a donné de copie de l'état. De mauvaises parts d'abord : elles se corrigent.
fn aucun(refuses: Vec<(&Depot, Echec)>) -> Echec {
    if refuses.iter().any(|(_, e)| e.code == "R1401") {
        let tous: Vec<String> = refuses.iter().map(|(d, e)| pourquoi(d, e)).collect();
        return Echec::new(
            "R1401",
            format!(
                "ces parts n'ouvrent aucune copie de l'état : {} ; {LESQUELLES}",
                tous.join(" ; ")
            ),
        );
    }
    let mut erreurs: Vec<Echec> = refuses.into_iter().map(|(_, e)| e).collect();
    let panne = erreurs.iter().position(|e| e.code != "R1726");
    match erreurs.is_empty() {
        true => Echec::new("R1726", "aucune copie de l'état de Ruche"),
        false => erreurs.swap_remove(panne.unwrap_or(0)),
    }
}
