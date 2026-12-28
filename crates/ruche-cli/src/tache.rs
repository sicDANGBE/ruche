//! `ruche tache`, et les tâches dans `ruche status`.

use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::{EtatTache, Issue, Resultat};
use serde_json::Value;

use crate::debug::printable;
use crate::mfa::call;
use crate::noeud::duree;
use crate::rendu::proche;
use crate::status::{json, text};

fn etat(t: &Value) -> Option<EtatTache> {
    serde_json::from_value(t["etat"].clone()).ok()?
}

fn secondes(de: i64, a: i64) -> String {
    duree(u64::try_from(a - de).unwrap_or(0))
}

/// Ce qu'a donné un passage.
fn issue(r: &Resultat) -> String {
    let dit = match &r.issue {
        Issue::Reussie => "réussie".to_owned(),
        Issue::Echec { code: Some(c) } => format!("échec (code {c})"),
        Issue::Echec { code: None } => "échec (tuée)".to_owned(),
        Issue::TropLongue => "trop longue, arrêtée".to_owned(),
        Issue::Arretee => "arrêtée".to_owned(),
        Issue::Interrompue => "interrompue avec la machine".to_owned(),
        Issue::NonLancee { raison } => format!("non lancée : {}", printable(raison)),
        Issue::Sautee => "sautée : la précédente tournait encore".to_owned(),
        Issue::Manquee => "manquée : Ruche ne pouvait pas la lancer".to_owned(),
    };
    match r.fois {
        0 | 1 => dit,
        n => format!("{dit} ({n} fois)"),
    }
}

/// Vrai si elle a tourné, même mal.
fn a_tourne(i: &Issue) -> bool {
    !matches!(i, Issue::NonLancee { .. } | Issue::Sautee | Issue::Manquee)
}

fn bien(i: &Issue) -> bool {
    matches!(i, Issue::Reussie | Issue::Arretee)
}

fn nom(t: &Value) -> String {
    format!("{}/{}", text(&t["namespace"]), text(&t["nom"]))
}

/// Où elle en est, et quand elle part.
fn ou_en_est(t: &Value, e: Option<&EtatTache>, t0: i64) -> (String, String) {
    let etat = match e {
        _ if t["invisible"] == true => "inconnu".to_owned(),
        Some(EtatTache {
            en_cours: Some(c), ..
        }) => format!("en cours ({})", secondes(c.debut, t0)),
        _ if t["arrete"].is_string() => "suspendue".to_owned(),
        _ => "en attente".to_owned(),
    };
    let prochain = e.and_then(|e| e.prochain);
    (etat, prochain.map_or("-".to_owned(), |p| proche(p, t0)))
}

/// Ce qu'il faut savoir, sous la ligne d'une tâche.
fn remarques(t: &Value, e: Option<&EtatTache>) -> Vec<String> {
    let (ns, n) = (text(&t["namespace"]), text(&t["nom"]));
    let mut out = Vec::new();
    if let Some(depuis) = t["vu_il_y_a"].as_u64() {
        let m = text(&t["machine"]);
        let il_y_a = duree(depuis);
        out.push(format!(
            "{m} ne répond pas : c'est son état d'il y a {il_y_a}"
        ));
    }
    if let Some(par) = t["arrete"].as_str() {
        out.push(format!(
            "suspendue par {par} ; `ruche start {n} -n {ns}` la reprend"
        ));
    }
    if t["invisible"] == true {
        out.push("sa machine n'a rien dit : regardez depuis elle, ou `ruche node`".to_owned());
    }
    let message = e.and_then(|e| e.message.as_deref()).unwrap_or_default();
    out.extend(message.lines().map(printable));
    let dernier = e.and_then(|e| e.resultats.first());
    if dernier.is_some_and(|r| a_tourne(&r.issue) && !bien(&r.issue)) {
        out.push(format!("pourquoi : `ruche logs {n} -n {ns}`"));
    }
    out
}

/// Une ligne par tâche.
pub(crate) fn tableau(taches: &[Value], t0: i64) -> Vec<String> {
    let mut lignes = vec![["TÂCHE", "MACHINE", "ÉTAT", "PROCHAIN PASSAGE"].map(str::to_owned)];
    let mut fins = vec!["DERNIER RÉSULTAT".to_owned()];
    let mut sous = vec![vec![]];
    for t in taches {
        let e = etat(t);
        let (etat, prochain) = ou_en_est(t, e.as_ref(), t0);
        lignes.push([nom(t), text(&t["machine"]).to_owned(), etat, prochain]);
        let dernier = e.as_ref().and_then(|e| e.resultats.first());
        fins.push(dernier.map_or("aucun".to_owned(), |r| {
            let quand = proche(r.prevu.unwrap_or(r.debut), t0);
            format!("{}, {quand}", issue(r))
        }));
        sous.push(remarques(t, e.as_ref()));
    }
    // Hors d'un cluster, aucune tâche ne nomme de machine.
    let cluster = lignes[1..].iter().any(|l| !l[1].is_empty());
    let large = |c: usize| lignes.iter().map(|l| l[c].chars().count()).max();
    let larges: Vec<usize> = (0..4).map(|c| large(c).unwrap_or(0)).collect();
    let mut out = Vec::new();
    for ((l, fin), sous) in lignes.iter().zip(&fins).zip(&sous) {
        let mut ligne = String::new();
        for (c, (case, w)) in l.iter().zip(&larges).enumerate() {
            if c != 1 || cluster {
                ligne += &format!("{case:<w$}  ");
            }
        }
        out.push(ligne + fin);
        out.extend(sous.iter().map(|s| format!("  ↳ {s}")));
    }
    out
}

/// Une tâche et ses derniers résultats.
fn detail(t: &Value, t0: i64) -> Vec<String> {
    let e = etat(t);
    let (etat, prochain) = ou_en_est(t, e.as_ref(), t0);
    let mut out = vec![format!("tache/{} : {etat}", nom(t))];
    if prochain != "-" {
        out.push(format!("  prochain passage : {prochain}"));
    }
    if let Some(m) = t["machine"].as_str() {
        out.push(format!("  machine : {m}"));
    }
    out.extend(remarques(t, e.as_ref()).iter().map(|r| format!("  ↳ {r}")));
    let resultats = e.map(|e| e.resultats).unwrap_or_default();
    if resultats.is_empty() {
        out.push("\nElle n'a pas encore tourné.".to_owned());
        return out;
    }
    let lignes: Vec<[String; 3]> = resultats
        .iter()
        .map(|r| {
            let quand = match r.prevu {
                Some(p) => proche(p, t0),
                None => format!("{} (à la main)", proche(r.debut, t0)),
            };
            let duree = match a_tourne(&r.issue) {
                true => secondes(r.debut, r.fin),
                false => "-".to_owned(),
            };
            [quand, duree, issue(r)]
        })
        .collect();
    let large = lignes.iter().map(|l| l[0].chars().count()).max();
    let w = large.unwrap_or(0).max(8);
    out.push(format!("\n{:<w$}  {:<6}  RÉSULTAT", "PASSAGE", "DURÉE"));
    let montre = |[q, d, i]: &[String; 3]| format!("{q:<w$}  {d:<6}  {i}");
    out.extend(lignes.iter().map(montre));
    out
}

/// Secondes depuis 1970.
pub(crate) fn maintenant() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// `ruche tache [<nom>]`
pub(crate) async fn show(
    api: &ApiClient,
    voulue: Option<&str>,
    ns: Option<&str>,
    as_json: bool,
) -> ExitCode {
    let v = match call(api, "GET", "/v1/status", Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    let mut taches = v["taches"].as_array().cloned().unwrap_or_default();
    taches.retain(|t| {
        let ici = text(&t["namespace"]);
        match voulue {
            Some(n) => t["nom"] == *n && ns == Some(ici),
            None => ns.is_none_or(|n| ici == n || ici.starts_with(&format!("{n}/"))),
        }
    });
    let lignes = match (voulue, taches.first()) {
        (Some(n), None) => {
            crate::fail(format!(
                "aucune tâche `{n}` dans `{}`",
                ns.unwrap_or_default()
            ));
            eprintln!("   = aide : celles qui sont déclarées : `ruche tache`");
            return ExitCode::FAILURE;
        }
        (Some(_), Some(t)) if as_json => return json(t),
        (Some(_), Some(t)) => detail(t, maintenant()),
        (None, _) if as_json => return json(&Value::Array(taches)),
        (None, None) => vec!["Aucune tâche déclarée.".to_owned()],
        (None, _) => tableau(&taches, maintenant()),
    };
    lignes.iter().for_each(|l| println!("{l}"));
    ExitCode::SUCCESS
}

/// `ruche tache lancer <nom>`
pub(crate) async fn launch(api: &ApiClient, tache: &str, ns: &str) -> ExitCode {
    let path = format!("/v1/lancer/{ns}/{tache}");
    match call(api, "POST", &path, Value::Null).await {
        Ok(_) => {
            println!("✓ lancement de tache/{ns}/{tache} demandé");
            println!("  suivez-la avec `ruche logs {tache} -n {ns} -f`");
            println!("  puis son résultat : `ruche tache {tache} -n {ns}`");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const T0: i64 = 1_800_000_000;

    fn tache(etat: Value) -> Value {
        json!({ "namespace": "a/x", "nom": "nuit", "machine": null, "arrete": null,
                "etat": etat, "vu_il_y_a": null, "invisible": false })
    }

    fn resultat(issue: Value, fois: u32) -> Value {
        json!({ "prevu": T0 - 90, "debut": T0 - 90, "fin": T0 - 78, "issue": issue, "fois": fois })
    }

    fn etat(resultats: Value) -> Value {
        json!({ "en_cours": null, "prochain": T0 + 60, "resultats": resultats, "message": null })
    }

    #[test]
    fn a_line_tells_the_next_run_and_the_last_result() {
        let t = tache(etat(json!([resultat(json!("reussie"), 1)])));
        let l = tableau(&[t], T0);
        assert_eq!(l.len(), 2, "{l:?}");
        assert!(!l[0].contains("MACHINE") && l[0].starts_with("TÂCHE"));
        assert!(l[1].starts_with("a/x/nuit  en attente"), "{}", l[1]);
        assert!(l[1].contains(&proche(T0 + 60, T0)), "{}", l[1]);
        assert!(l[1].contains("réussie, "), "{}", l[1]);
        let mut loin = tache(Value::Null);
        loin["machine"] = "pc".into();
        loin["invisible"] = true.into();
        let l = tableau(&[loin], T0);
        assert!(l[0].contains("MACHINE") && l[1].contains("inconnu"));
        assert!(l[2].contains("ruche node"), "{l:?}");
    }

    #[test]
    fn a_failure_leads_to_the_logs() {
        let echec = json!({ "echec": { "code": 3 } });
        let l = tableau(&[tache(etat(json!([resultat(echec, 1)])))], T0);
        assert!(l[1].contains("échec (code 3)"), "{l:?}");
        assert_eq!(l[2], "  ↳ pourquoi : `ruche logs nuit -n a/x`");
    }

    #[test]
    fn a_suspended_or_running_task_says_so() {
        let mut t = tache(etat(json!([])));
        t["arrete"] = "romeo".into();
        t["etat"]["prochain"] = Value::Null;
        let l = tableau(std::slice::from_ref(&t), T0);
        assert!(
            l[1].contains("suspendue") && l[1].ends_with("aucun"),
            "{l:?}"
        );
        assert!(l[2].contains("`ruche start nuit -n a/x`"), "{l:?}");
        t["etat"]["en_cours"] = json!({ "instance": "i", "debut": T0 - 180 });
        assert!(tableau(&[t], T0)[1].contains("en cours (3 min)"));
    }

    #[test]
    fn the_detail_lists_every_result() {
        let t = tache(etat(json!([
            resultat(json!("sautee"), 4),
            resultat(
                json!({ "non_lancee": { "raison": "image\u{1b}[31m absente" } }),
                1
            ),
            resultat(json!("trop_longue"), 1),
        ])));
        let l = detail(&t, T0).join("\n");
        assert!(l.contains("(4 fois)") && l.contains("12 s"), "{l}");
        assert!(l.contains("trop longue, arrêtée"), "{l}");
        assert!(!l.contains('\u{1b}'), "{l}");
        assert!(
            detail(&tache(Value::Null), T0)
                .join("\n")
                .contains("pas encore tourné")
        );
    }
}
