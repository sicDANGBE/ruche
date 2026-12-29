//! `ruche depot` : dépôts Git suivis.

use std::io::{BufRead, IsTerminal};
use std::process::ExitCode;

use clap_complete::ArgValueCandidates as Noms;
use ruche_api::ApiClient;
use serde_json::{Value, json};

use crate::complete;
use crate::fail;
use crate::mfa::{call, refused};
use crate::rendu::{date, plain};

/// Actions sur un dépôt suivi.
#[derive(Debug, clap::Subcommand)]
pub enum DepotAction {
    /// Laisse passer le commit qui attend, et lui seul.
    ///
    /// Montre d'abord ce qu'il changerait, puis demande de confirmer. Avec le
    /// numéro du commit, ne demande rien.
    Accepter {
        /// Dépôt.
        #[arg(add = Noms::new(complete::depots))]
        nom: String,
        /// Commit attendu : ses 7 premiers caractères au moins.
        commit: Option<String>,
    },
    /// Suspend le suivi : rien n'est appliqué ni corrigé, le temps d'un incident.
    ///
    /// Ruche continue de lire le dépôt et de montrer ce qui changerait.
    Pause {
        /// Dépôt.
        #[arg(add = Noms::new(complete::depots))]
        nom: String,
    },
    /// Reprend le suivi : le dépôt fait foi de nouveau.
    ///
    /// Ce qui a été changé à la main pendant la pause est remis comme dans le
    /// dernier commit.
    Reprendre {
        /// Dépôt.
        #[arg(add = Noms::new(complete::depots))]
        nom: String,
    },
}

pub(crate) async fn run(api: &ApiClient, action: Option<&DepotAction>) -> ExitCode {
    let depots = match api.request("GET", "/v1/depots", None, &[]).await {
        Ok((200, b)) => serde_json::from_slice::<Value>(&b).unwrap_or_default(),
        Ok((_, b)) => return refused(&serde_json::from_slice(&b).unwrap_or_default()),
        Err(e) => return fail(e),
    };
    let depots = depots["depots"].as_array().cloned().unwrap_or_default();
    match action {
        None if depots.is_empty() => {
            println!("aucun dépôt suivi ; pour en déclarer un : `ruche explain depot`");
            ExitCode::SUCCESS
        }
        None => {
            let vus: Vec<String> = depots.iter().map(montrer).collect();
            print!("{}", vus.join("\n"));
            ExitCode::SUCCESS
        }
        Some(DepotAction::Accepter { nom, commit }) => {
            let Some(d) = depots.iter().find(|d| d["nom"] == nom.as_str()) else {
                fail(format!("aucun dépôt `{nom}`"));
                eprintln!("   = aide : les voir : `ruche depot`");
                return ExitCode::FAILURE;
            };
            accepter(api, nom, d, commit.as_deref()).await
        }
        Some(DepotAction::Pause { nom }) => {
            let fait = format!(
                "✓ `{nom}` en pause : rien n'est appliqué ni corrigé jusqu'à `ruche depot reprendre {nom}`"
            );
            suspendre(api, nom, "pause", &fait).await
        }
        Some(DepotAction::Reprendre { nom }) => {
            let fait = format!("✓ suivi de `{nom}` repris : où il en est, `ruche depot`");
            suspendre(api, nom, "reprendre", &fait).await
        }
    }
}

async fn suspendre(api: &ApiClient, nom: &str, action: &str, fait: &str) -> ExitCode {
    let chemin = format!("/v1/depots/{nom}/{action}");
    match call(api, "POST", &chemin, Value::Null).await {
        Ok(_) => {
            println!("{fait}");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

fn texte(v: &Value) -> String {
    plain(v.as_str().unwrap_or_default())
}

fn court(v: &Value) -> String {
    texte(v).chars().take(12).collect()
}

/// Un dépôt, en quelques lignes ; la suite à donner en dernier.
fn montrer(d: &Value) -> String {
    let (s, nom) = (&d["suivi"], texte(&d["nom"]));
    let pause = &d["pause"];
    let etat = match s["etat"].as_str() {
        Some("a-jour" | "attente") if pause.is_object() => "⏸ en pause",
        Some("a-jour") => "✓ appliqué",
        Some("attente") => "⏸ attend votre accord",
        Some("echec") => "✗ refusé",
        Some("injoignable") => "✗ dépôt non lu",
        _ => "… pas encore lu",
    };
    let mut out = format!("{nom}  {etat}\n");
    let mut ligne = |quoi: &str, v: String| out.push_str(&format!("  {quoi:<11}{v}\n"));
    let dossier = match texte(&d["dossier"]) {
        f if f.is_empty() => f,
        f => format!(", dossier {f}"),
    };
    ligne(
        "dépôt",
        format!(
            "{}, branche {}{dossier}",
            texte(&d["url"]),
            texte(&d["branche"])
        ),
    );
    let (a, vu) = (&d["applique"], &s["vu"]);
    if a.is_object() {
        let le = date(a["le"].as_u64().unwrap_or_default().saturating_mul(1000));
        ligne(
            "en service",
            format!("{} {}", court(&a["commit"]), texte(&a["titre"])),
        );
        ligne("", format!("le {le}, {}", texte(&a["par"])));
    } else {
        ligne("en service", "rien".into());
    }
    if vu.is_object() && vu["commit"] != a["commit"] {
        let auteur = texte(&vu["auteur"]);
        ligne(
            "dernier vu",
            format!(
                "{} {} (auteur écrit : {auteur})",
                court(&vu["commit"]),
                texte(&vu["titre"])
            ),
        );
    }
    if let Some(r) = s["raison"].as_str() {
        let r = r.lines().map(plain).collect::<Vec<_>>();
        ligne("raison", r.join("\n             "));
    }
    let quand = |v: &Value| date(v.as_u64().unwrap_or_default().saturating_mul(1000));
    let liste = |v: &Value| -> Vec<String> {
        let noms = v.as_array().into_iter().flatten();
        noms.map(texte).collect()
    };
    let objets = liste(&s["objets"]);
    if s["corrige"].is_u64() && s["etat"] != "attente" {
        let titre = format!("le {}, remis comme dans le dépôt :", quand(&s["corrige"]));
        let lignes = [vec![titre], objets.clone()].concat();
        ligne("écart", lignes.join("\n             "));
    }
    let en_trop = liste(&s["en_trop"]);
    if !en_trop.is_empty() {
        let lignes = [
            vec!["plus dans le dépôt, laissé en place :".into()],
            en_trop,
        ]
        .concat();
        ligne("en trop", lignes.join("\n             "));
    }
    if s["etat"] == "attente" {
        let v = match objets.is_empty() {
            true => "aucun objet".into(),
            false => objets.join("\n             "),
        };
        ligne("changerait", v);
        if !pause.is_object() {
            ligne("accepter", format!("ruche depot accepter {nom}"));
        }
    }
    if pause.is_object() {
        let (le, par) = (quand(&pause["le"]), texte(&pause["par"]));
        ligne("en pause", format!("depuis le {le}, par {par}"));
        ligne("reprendre", format!("ruche depot reprendre {nom}"));
    }
    out
}

async fn accepter(api: &ApiClient, nom: &str, d: &Value, voulu: Option<&str>) -> ExitCode {
    let commit = texte(&d["suivi"]["vu"]["commit"]);
    if d["suivi"]["etat"] != "attente" {
        fail(format!("aucun commit de `{nom}` n'attend d'accord"));
        eprint!("{}", montrer(d));
        return ExitCode::FAILURE;
    }
    match voulu {
        Some(v) if v.len() >= 7 && commit.starts_with(v) => {}
        Some(v) => {
            fail(format!("ce n'est pas `{v}` qui attend"));
            eprint!("{}", montrer(d));
            return ExitCode::FAILURE;
        }
        None => {
            eprint!("{}", montrer(d));
            if !std::io::stdin().is_terminal() {
                eprintln!("pour l'accepter : ruche depot accepter {nom} {commit}");
                return ExitCode::FAILURE;
            }
            eprint!("\nAccepter ce commit ? [oui/non] ");
            let mut r = String::new();
            let _ = std::io::stdin().lock().read_line(&mut r);
            if !matches!(r.trim(), "oui" | "o") {
                eprintln!("rien n'a été changé");
                return ExitCode::FAILURE;
            }
        }
    }
    let chemin = format!("/v1/depots/{nom}/accepter");
    match call(api, "POST", &chemin, json!({ "commit": commit })).await {
        Ok(_) => {
            println!("✓ accepté : Ruche l'applique dans quelques secondes (`ruche depot`)");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_commit_says_why_and_what_to_type() {
        let d = json!({
            "nom": "maison", "url": "https://git.exemple.fr/a.git", "branche": "main",
            "dossier": "prod", "applique": null,
            "suivi": {
                "etat": "attente",
                "vu": { "commit": "a".repeat(40), "titre": "Un\u{1b}[31m", "auteur": "Alice", "date": 1 },
                "raison": "il n'est pas signé", "objets": ["+ config/a/x/un", "- config/a/x/deux"],
            },
        });
        assert_eq!(
            montrer(&d),
            "maison  ⏸ attend votre accord\n\
             \x20 dépôt      https://git.exemple.fr/a.git, branche main, dossier prod\n\
             \x20 en service rien\n\
             \x20 dernier vu aaaaaaaaaaaa Un (auteur écrit : Alice)\n\
             \x20 raison     il n'est pas signé\n\
             \x20 changerait + config/a/x/un\n\
             \x20            - config/a/x/deux\n\
             \x20 accepter   ruche depot accepter maison\n"
        );
    }

    #[test]
    fn a_pause_and_a_corrected_change_are_shown() {
        let d = json!({
            "nom": "maison", "url": "https://git.exemple.fr/a.git", "branche": "main", "dossier": "",
            "applique": { "commit": "a".repeat(40), "titre": "Un", "par": "clé x", "le": 0 },
            "suivi": {
                "etat": "a-jour", "vu": { "commit": "a".repeat(40) }, "raison": null,
                "objets": ["~ config/a/x/un"], "corrige": 0, "en_trop": ["config/a/x/deux"],
            },
            "pause": { "par": "alice", "le": 0 },
        });
        let t = montrer(&d);
        assert!(t.starts_with("maison  ⏸ en pause\n"), "{t}");
        for attendu in [
            ", remis comme dans le dépôt :\n             ~ config/a/x/un\n",
            "  en trop    plus dans le dépôt, laissé en place :\n             config/a/x/deux\n",
            ", par alice\n  reprendre  ruche depot reprendre maison\n",
        ] {
            assert!(t.contains(attendu), "{attendu}\n{t}");
        }
    }
}
