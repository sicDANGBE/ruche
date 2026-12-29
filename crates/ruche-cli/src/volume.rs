//! `ruche volume` : où sont les données, et effacer celles qu'un service a
//! laissées.

use std::io::IsTerminal;
use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::human;
use serde_json::Value;

use crate::master::line;
use crate::mfa::call;
use crate::rendu::proche;
use crate::status::{self, text};
use crate::tache::maintenant;

async fn lire(api: &ApiClient, ns: Option<&str>) -> Result<Value, ExitCode> {
    let chemin = match ns {
        Some(n) => format!("/v1/volumes/{n}"),
        None => "/v1/volumes".to_owned(),
    };
    let r = call(api, "GET", &chemin, Value::Null).await;
    r.map_err(|(_, code)| code)
}

pub(crate) async fn show(api: &ApiClient, ns: Option<&str>, as_json: bool) -> ExitCode {
    let v = match lire(api, ns).await {
        Ok(v) => v,
        Err(code) => return code,
    };
    if as_json {
        return status::json(&v);
    }
    let volumes = v["volumes"].as_array().map(Vec::as_slice);
    let volumes = volumes.unwrap_or_default();
    if volumes.is_empty() {
        println!("Aucun volume.");
        return ExitCode::SUCCESS;
    }
    let t0 = maintenant();
    tableau(volumes, t0).iter().for_each(|l| println!("{l}"));
    ExitCode::SUCCESS
}

fn octets(v: &Value) -> String {
    v.as_u64().map_or("-".to_owned(), human)
}

fn laisse(v: &Value, t0: i64) -> Option<String> {
    let depuis = i64::try_from(v["laisse"].as_u64()?).ok()?;
    Some(format!("laissé depuis {}", proche(depuis, t0)))
}

/// Une ligne par volume, ceux qui restent d'anciens services après les autres.
fn tableau(volumes: &[Value], t0: i64) -> Vec<String> {
    let titres = ["VOLUME", "MACHINE", "TAILLE", "OCCUPÉ", "ÉTAT"];
    let mut lignes = vec![titres.map(str::to_owned)];
    for v in volumes {
        let [ns, s, n] = ["namespace", "service", "volume"].map(|c| text(&v[c]));
        lignes.push([
            format!("{ns}/{s}/{n}"),
            text(&v["machine"]).to_owned(),
            octets(&v["taille"]),
            octets(&v["occupe"]),
            match laisse(v, t0) {
                _ if v["effacement"] == true => "effacement à finir".to_owned(),
                Some(l) => l,
                None => "déclaré".to_owned(),
            },
        ]);
    }
    // Hors d'un cluster, aucun volume ne nomme de machine.
    let cluster = lignes[1..].iter().any(|l| !l[1].is_empty());
    let large = |c: usize| lignes.iter().map(|l| l[c].chars().count()).max();
    let larges: Vec<usize> = (0..5).map(|c| large(c).unwrap_or(0)).collect();
    let mut out: Vec<String> = lignes
        .iter()
        .map(|l| {
            let cases = l.iter().zip(&larges).enumerate();
            let cases = cases.filter(|(c, _)| *c != 1 || cluster);
            let l: String = cases.map(|(_, (t, w))| format!("{t:<w$}  ")).collect();
            l.trim_end().to_owned()
        })
        .collect();
    if volumes.iter().any(|v| v["laisse"].is_u64()) {
        out.push(
            "Effacer un volume laissé : `ruche volume delete <service>/<volume> -n <namespace>`"
                .into(),
        );
    }
    out
}

/// Après la suppression d'un service : ce qu'il laisse, et comment l'effacer.
pub(crate) fn restent(ns: &str, service: &str, volumes: &Value) {
    let noms: Vec<_> = volumes.as_array().into_iter().flatten().map(text).collect();
    if noms.is_empty() {
        return;
    }
    println!("  Ses données restent, et comptent dans le disque de l'équipe. Pour les effacer :");
    for v in noms {
        println!("    ruche volume delete {service}/{v} -n {ns}");
    }
}

pub(crate) async fn delete(
    api: &ApiClient,
    volume: &str,
    ns: &str,
    machine: Option<&str>,
    oui: bool,
) -> ExitCode {
    let Some((service, nom)) = volume.split_once('/').filter(|(_, n)| !n.contains('/')) else {
        eprintln!("error: attendu `service/volume`, pas `{volume}`");
        eprintln!("   = aide : leurs noms : `ruche volume -n {ns}`");
        return ExitCode::FAILURE;
    };
    if !oui {
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "error: ces données seraient perdues : sans terminal, confirmez avec `--oui`"
            );
            return ExitCode::FAILURE;
        }
        let tous = match lire(api, Some(ns)).await {
            Ok(v) => v,
            Err(code) => return code,
        };
        let lui = |v: &&Value| {
            v["laisse"].is_u64()
                && v["namespace"] == ns
                && v["service"] == service
                && v["volume"] == nom
                && machine.is_none_or(|m| v["machine"] == m)
        };
        // Absent ou encore déclaré : Ruche dira pourquoi, sans rien effacer.
        if let Some(v) = tous["volumes"].as_array().into_iter().flatten().find(lui) {
            let t0 = maintenant();
            let place = v["occupe"].as_u64().or(v["taille"].as_u64());
            let place = place.map_or(String::new(), |p| format!(", {}", human(p)));
            println!(
                "Volume {ns}/{volume}{place}, {}.",
                laisse(v, t0).unwrap_or_default()
            );
        }
        eprint!("Ses données seront perdues. Pour continuer, tapez `{volume}` : ");
        if !confirme(volume, line().await.as_deref()) {
            eprintln!("Rien n'a changé.");
            return ExitCode::FAILURE;
        }
    }
    let mut chemin = format!("/v1/volumes/{ns}/{service}/{nom}");
    if let Some(m) = machine {
        chemin += &format!("?machine={m}");
    }
    match call(api, "DELETE", &chemin, Value::Null).await {
        Ok(_) => {
            println!("✓ volume {ns}/{volume} effacé");
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

fn confirme(volume: &str, tape: Option<&str>) -> bool {
    tape == Some(volume)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nothing_without_typing_the_name() {
        for t in [None, Some(""), Some("oui"), Some("base"), Some("base/dat")] {
            assert!(!confirme("base/data", t), "{t:?}");
        }
        assert!(confirme("base/data", Some("base/data")));
    }

    #[test]
    fn leftovers_say_since_when_and_how_to_delete_them() {
        let v = |service: &str, laisse: Option<u64>, machine: Option<&str>| {
            json!({
                "namespace": "b/site", "service": service, "volume": "data", "machine": machine,
                "taille": 5u64 << 30, "occupe": laisse.map(|_| 1u64 << 30), "laisse": laisse,
            })
        };
        let t = tableau(&[v("base", None, None), v("vieux", Some(0), None)], 0);
        assert_eq!(t[0], "VOLUME             TAILLE  OCCUPÉ  ÉTAT");
        assert_eq!(t[1], "b/site/base/data   5 Gio   -       déclaré");
        assert!(t[2].starts_with("b/site/vieux/data  5 Gio   1 Gio   laissé depuis aujourd'hui"));
        assert!(t[3].contains("ruche volume delete"));
        let t = tableau(&[v("base", None, Some("pc"))], 0);
        assert_eq!(t[1], "b/site/base/data  pc       5 Gio   -       déclaré");
        assert_eq!(t.len(), 2);
    }
}
