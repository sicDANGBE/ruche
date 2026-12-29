//! `ruche quota` : ce qu'une équipe a reçu, et ce qu'elle a promis.

use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::{Cpu, cores, human};
use serde_json::{Value, json};

use crate::mfa::call;
use crate::status::{self, text};

pub(crate) async fn run(api: &ApiClient, ns: Option<&str>, as_json: bool) -> ExitCode {
    let chemin = match ns {
        Some(n) => format!("/v1/quota/{n}"),
        None => "/v1/quota".to_owned(),
    };
    let v = match call(api, "GET", &chemin, Value::Null).await {
        Ok(v) => v,
        Err((_, code)) => return code,
    };
    if as_json {
        return status::json(&v);
    }
    let equipes = v["equipes"].as_array().map(Vec::as_slice);
    let equipes = equipes.unwrap_or_default();
    if equipes.is_empty() {
        println!("Aucune équipe déclarée.");
        return ExitCode::SUCCESS;
    }
    tableau(equipes).iter().for_each(|l| println!("{l}"));
    ExitCode::SUCCESS
}

/// Part promise d'un quota : `88 %`.
pub(crate) fn part(promis: u64, accorde: u64) -> String {
    let p = u128::from(promis) * 100 / u128::from(accorde.max(1));
    format!("{p} %")
}

/// Une ligne par ressource de l'équipe, puis une par projet.
fn tableau(equipes: &[Value]) -> Vec<String> {
    let detail = |e: &'_ Value| e["detail"].as_array().cloned().unwrap_or_default();
    let noms = equipes.iter().flat_map(detail);
    let large = noms.map(|p| text(&p["namespace"]).chars().count() + 2);
    let large = large.max().unwrap_or(0).max(16);
    let ligne = |nom: &str, v: &Value, dire: fn(u64) -> String| {
        let promis = v["promis"].as_u64().unwrap_or(0);
        let (accorde, part) = match v["accorde"].as_u64() {
            Some(0) if promis == 0 => ("0".to_owned(), String::new()),
            Some(a) => (dire(a), part(promis, a)),
            None => ("sans limite".to_owned(), String::new()),
        };
        let l = format!("  {nom:<large$}  {:<10}  {accorde:<12}{part}", dire(promis));
        l.trim_end().to_owned()
    };
    let nombre = |n: u64| n.to_string();
    let coeurs = |n: u64| cores(Cpu(u32::try_from(n).unwrap_or(u32::MAX)));
    let debit = |n: u64| format!("{}/s", human(n));
    // Ce qui se partage ne se promet pas.
    let partage = |nom: &str, v: &Value, dire: fn(u64) -> String| {
        let accorde = v["accorde"].as_u64()?;
        Some(format!(
            "  {nom:<large$}  {:<10}  {}",
            "partagé",
            dire(accorde)
        ))
    };
    let mut out = vec![format!(
        "{:<w$}  {:<10}  ACCORDÉ",
        "ÉQUIPE",
        "PROMIS",
        w = large + 2
    )];
    for e in equipes {
        out.push(text(&e["namespace"]).to_owned());
        out.extend(partage("processeur", &e["processeur"], coeurs));
        for p in detail(e) {
            let nom = format!("  {}", text(&p["namespace"]));
            out.extend(partage(&nom, &p["processeur"], coeurs));
        }
        for (nom, champ) in [("mémoire", "memoire"), ("disque", "disque")] {
            out.push(ligne(nom, &e[champ], human));
            for p in detail(e) {
                // Un projet sans volume n'apprend rien ici.
                if champ == "memoire" || p[champ] != json!({ "promis": 0, "accorde": null }) {
                    let nom = format!("  {}", text(&p["namespace"]));
                    out.push(ligne(&nom, &p[champ], human));
                }
            }
        }
        out.extend(partage("débit du disque", &e["debit_disque"], debit));
        out.push(ligne("projets", &e["projets"], nombre));
        out.push(ligne("ports `tls`", &e["ports"], nombre));
        for v in e["non_comptes"].as_array().into_iter().flatten() {
            out.push(format!("  volume sans `size`, non compté : {}", text(v)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_fits_in_80_columns() {
        let gi = |n: u64| n << 30;
        let equipes = [
            json!({
                "namespace": "boutique",
                "processeur": { "accorde": 4000 },
                "debit_disque": { "accorde": 50 << 20 },
                "memoire": { "promis": gi(7), "accorde": gi(8) },
                "disque": { "promis": gi(30), "accorde": gi(100) },
                "non_comptes": ["boutique/admin/web/data"],
                "projets": { "promis": 3, "accorde": 10 },
                "ports": { "promis": 1, "accorde": 2 },
                "detail": [
                    { "namespace": "boutique/site", "processeur": { "accorde": 1500 }, "memoire": { "promis": gi(5), "accorde": gi(6) }, "disque": { "promis": gi(30), "accorde": null } },
                    { "namespace": "boutique/admin", "memoire": { "promis": gi(2), "accorde": null }, "disque": { "promis": 0, "accorde": null } },
                ],
            }),
            json!({
                "namespace": "libre",
                "memoire": { "promis": 0, "accorde": null },
                "disque": { "promis": 0, "accorde": null },
                "projets": { "promis": 0, "accorde": null },
                "ports": { "promis": 0, "accorde": 0 },
                "detail": [],
            }),
        ];
        let attendu = [
            "ÉQUIPE              PROMIS      ACCORDÉ",
            "boutique",
            "  processeur        partagé     4 cœurs",
            "    boutique/site   partagé     1,5 cœur",
            "  mémoire           7 Gio       8 Gio       87 %",
            "    boutique/site   5 Gio       6 Gio       83 %",
            "    boutique/admin  2 Gio       sans limite",
            "  disque            30 Gio      100 Gio     30 %",
            "    boutique/site   30 Gio      sans limite",
            "  débit du disque   partagé     50 Mio/s",
            "  projets           3           10          30 %",
            "  ports `tls`       1           2           50 %",
            "  volume sans `size`, non compté : boutique/admin/web/data",
            "libre",
            "  mémoire           0 Kio       sans limite",
            "  disque            0 Kio       sans limite",
            "  projets           0           sans limite",
            "  ports `tls`       0           0",
        ];
        assert_eq!(tableau(&equipes), attendu);
    }

    #[test]
    fn a_team_above_its_quota_shows_more_than_100_percent() {
        assert_eq!(part(3, 2), "150 %");
        assert_eq!(part(u64::MAX, 1 << 30), "1717986918399 %");
    }
}
