//! `ruche node plan` : dans quel ordre mettre à jour les machines. Ne lance
//! rien.

use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_config::matrice::{Accord, Matrice, Version, version};
use serde_json::Value;

use crate::debug::printable;
use crate::mfa::call;

/// Première version qui garde sa clé et ses ports pendant une relance.
const GARDE: Version = (0, 4, 0);

struct Machine {
    nom: String,
    version: Option<Version>,
    temoin: bool,
    maitre: bool,
    presente: bool,
    vote: bool,
}

fn machines(noeuds: &Value) -> Vec<Machine> {
    let toutes = noeuds.as_array().into_iter().flatten();
    toutes
        .map(|n| Machine {
            nom: printable(n["nom"].as_str().unwrap_or("?")).to_string(),
            version: n["version"].as_str().and_then(version),
            temoin: n["role"] == "temoin",
            maitre: n["maitre"] == true,
            presente: n["presente"] == true,
            vote: n["copie"] == "vote",
        })
        .collect()
}

fn ecrite(v: Version) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

fn noms<'a>(m: impl Iterator<Item = &'a Machine>) -> String {
    m.map(|m| m.nom.as_str()).collect::<Vec<_>>().join(", ")
}

/// Avancement d'une mise à jour, si les machines n'ont pas toutes la même
/// version.
pub(crate) fn avancement(noeuds: &Value) -> Option<String> {
    let m = machines(noeuds);
    let neuve = m.iter().filter_map(|m| m.version).max()?;
    let reste = || m.iter().filter(|m| m.version.is_some_and(|v| v < neuve));
    let connues = m.iter().filter(|m| m.version.is_some()).count();
    let reste_n = reste().count();
    (reste_n > 0).then(|| {
        format!(
            "{} : {} machines sur {connues}, reste {} (`ruche node plan`)\n",
            ecrite(neuve),
            connues - reste_n,
            noms(reste()),
        )
    })
}

/// Le plan pour amener toutes les machines à `cible`.
fn plan(noeuds: &Value, cible: Version, matrice: &Matrice) -> Result<String, String> {
    let toutes = machines(noeuds);
    if toutes.is_empty() {
        return Err("cette machine est seule : il n'y a pas d'ordre à suivre".into());
    }
    if matrice.ligne(cible).is_none() {
        return Err(format!(
            "ce Ruche ne connaît pas la {} : lancez `node plan` avec le binaire de cette version",
            ecrite(cible)
        ));
    }
    let mut suite: Vec<&Machine> = toutes
        .iter()
        .filter(|m| m.version.is_none_or(|v| v < cible))
        .collect();
    if suite.is_empty() {
        return Ok(format!(
            "Toutes les machines sont en {} ou plus.\n",
            ecrite(cible)
        ));
    }
    // Le maître, qui fera suivre les autres ; puis comme lui : le témoin, et les
    // copies en commençant par la fin de l'ordre.
    suite.reverse();
    suite.sort_by_key(|m| (!m.maitre, !m.temoin));
    let votants = toutes.iter().filter(|m| m.vote).count();
    let releve = votants >= 3;
    let suivante = toutes.iter().find(|m| !m.temoin && !m.maitre && m.vote);

    let mut t = format!(
        "Mettre à jour vers la {}, une machine à la fois :\n\n",
        ecrite(cible)
    );
    let large = suite
        .iter()
        .map(|m| m.nom.chars().count())
        .max()
        .unwrap_or(0);
    for (i, m) in suite.iter().enumerate() {
        let role = match (m.maitre, m.temoin) {
            (true, _) => "maître",
            (_, true) => "témoin",
            _ => "second",
        };
        let effet = match suivante {
            _ if m.temoin => "aucun effet sur les services".to_owned(),
            Some(s) if m.maitre && releve => {
                format!("{} devient maître, puis {} le redevient seul", s.nom, m.nom)
            }
            _ if m.maitre => "aucun changement possible pendant sa mise à jour".to_owned(),
            _ => "ses services continuent".to_owned(),
        };
        let nom = &m.nom;
        t += &format!("  {}. {nom:<large$}  {role}  {effet}\n", i + 1);
        let retrait = " ".repeat(large + 7);
        if !m.temoin {
            // Jusqu'à la 0.3, Ruche perdait sa clé et ses ports en s'arrêtant.
            let effet = match m.version {
                Some(v) if v >= GARDE => "les visiteurs attendent quelques secondes",
                _ => "sites coupés environ 3 s, puis `ruche unlock`",
            };
            t += &format!("{retrait}{effet}\n");
        }
        let depart = m.version.map(|v| (v, matrice.chemin(v, cible)));
        match depart {
            None => t += &format!("{retrait}version inconnue\n"),
            Some((v, None)) => {
                t += &format!("{retrait}passage depuis la {} non essayé\n", ecrite(v));
            }
            Some((v, Some(pas))) if pas.len() > 1 => {
                t += &format!(
                    "{retrait}depuis la {}, installez d'abord la {}\n",
                    ecrite(v),
                    pas[..pas.len() - 1].join(", puis la ")
                );
            }
            Some(_) => {}
        }
    }

    t += "\nLancez `sudo ruche update` sur le maître : 10 minutes après, il fait suivre les autres, \
          une par une, et s'arrête si l'une échoue.\n";
    let separees = || {
        let non = |m: &&Machine| {
            m.version
                .is_some_and(|v| matrice.accord(v, cible) == Accord::Non)
        };
        toutes.iter().filter(non)
    };
    if separees().next().is_some() {
        t += &format!(
            "Attention : {} et la {} ne se mélangent pas. Tant que toutes ne sont pas passées, \
             la relève n'est pas assurée.\n",
            noms(separees()),
            ecrite(cible)
        );
    }
    let absentes = || toutes.iter().filter(|m| !m.presente);
    if absentes().any(|a| suite.iter().any(|m| m.nom == a.nom)) {
        let a_faire = absentes().filter(|a| suite.iter().any(|m| m.nom == a.nom));
        t += &format!(
            "Absentes, à mettre à jour à leur retour : {}.\n",
            noms(a_faire)
        );
    }
    let muets = || absentes().filter(|m| m.vote);
    if releve && muets().next().is_some() {
        t += &format!(
            "Attendez plutôt le retour de {} : d'ici là, arrêter une autre machine qui vote \
             laisse le cluster sans maître. Les services continueraient.\n",
            noms(muets())
        );
    }
    Ok(t)
}

pub(crate) async fn afficher(api: &ApiClient, cible: Option<&str>) -> ExitCode {
    let cible = cible.unwrap_or(env!("CARGO_PKG_VERSION"));
    let Some(v) = version(cible) else {
        eprintln!(
            "error[R1524]: `{}` n'est pas une version, comme 0.4.0",
            printable(cible)
        );
        return ExitCode::FAILURE;
    };
    let vue = match call(api, "GET", "/v1/noeuds", Value::Null).await {
        Ok(vue) => vue,
        Err((_, code)) => return code,
    };
    match plan(&vue["noeuds"], v, Matrice::ici()) {
        Ok(t) => {
            print!("{t}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error[R1524]: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trois(dsm: &str, pc: &str, pc_la: bool, ionos: &str) -> Value {
        json!([
            { "nom": "dsm01", "role": "maitre", "maitre": true, "copie": "vote", "presente": true, "version": dsm },
            { "nom": "pc", "role": "second", "copie": "vote", "presente": pc_la, "version": pc },
            { "nom": "ionos", "role": "temoin", "copie": "vote", "presente": true, "version": ionos },
        ])
    }

    fn matrice() -> Matrice {
        Matrice::lire(
            r#"
[versions."0.2"]
[versions."0.3"]
depuis = ["0.2"]
[versions."0.4"]
avec = ["0.3"]
depuis = ["0.3"]
"#,
        )
        .unwrap()
    }

    fn faire(v: &Value, cible: &str) -> String {
        plan(v, version(cible).unwrap(), &matrice()).unwrap()
    }

    #[test]
    fn master_first_then_the_witness() {
        let t = faire(&trois("0.4.0", "0.4.0", true, "0.4.0"), "0.4.1");
        let attendu = "\
Mettre à jour vers la 0.4.1, une machine à la fois :

  1. dsm01  maître  pc devient maître, puis dsm01 le redevient seul
            les visiteurs attendent quelques secondes
  2. ionos  témoin  aucun effet sur les services
  3. pc     second  ses services continuent
            les visiteurs attendent quelques secondes

Lancez `sudo ruche update` sur le maître : 10 minutes après, il fait suivre les autres, une par une, et s'arrête si l'une échoue.
";
        assert_eq!(t, attendu);
    }

    #[test]
    fn plan_tells_what_is_in_the_way() {
        let t = faire(&trois("0.4.1", "0.4.0", false, "0.4.1"), "0.4.1");
        assert!(t.contains("1. pc") && !t.contains("2."), "{t}");
        assert!(
            t.contains("à leur retour : pc") && t.contains("Attendez"),
            "{t}"
        );
        let t = faire(&trois("0.4.0", "0.2.0", true, "0.4.0"), "0.4.0");
        assert!(t.contains("installez d'abord la 0.3\n"), "{t}");
        assert!(t.contains("pc et la 0.4.0 ne se mélangent pas"), "{t}");
        let t = faire(&trois("0.4.0", "0.4.0", true, "0.4.0"), "0.4.0");
        assert!(t.contains("Toutes les machines"), "{t}");
        let e = plan(
            &trois("0.4.0", "0.4.0", true, "0.4.0"),
            (0, 99, 0),
            &matrice(),
        );
        assert!(e.unwrap_err().contains("ne connaît pas la 0.99.0"));
        assert!(plan(&json!([]), (0, 4, 0), &matrice()).is_err());
    }

    #[test]
    fn progress_shows_only_between_versions() {
        assert_eq!(avancement(&trois("0.4.0", "0.4.0", true, "0.4.0")), None);
        let t = avancement(&trois("0.4.0", "0.4.1", true, "0.4.1")).unwrap();
        assert!(
            t.starts_with("0.4.1 : 2 machines sur 3, reste dsm01"),
            "{t}"
        );
    }
}
