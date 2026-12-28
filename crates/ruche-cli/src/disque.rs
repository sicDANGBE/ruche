//! `ruche disque` : les disques et leur latence mesurée.

use std::process::ExitCode;

use ruche_api::ApiClient;
use ruche_core::{Name, human};
use serde_json::Value;

use crate::debug::printable;
use crate::mfa::call;
use crate::status::{json, text};

/// Largeur du tableau.
const LARGEUR: usize = 80;
/// Noms plus longs : coupés ; `--json` les donne entiers.
const NOM: usize = 12;
const MACHINE: usize = 10;
const TITRES: [&str; 7] = [
    "NOM",
    "TYPE",
    "MACHINE",
    "ÉCRITURE",
    "LECTURE",
    "LIBRE",
    "USAGE",
];

/// `ruche disque`
pub(crate) async fn liste(api: &ApiClient, en_json: bool) -> ExitCode {
    montrer(api, "GET", "/v1/disques", en_json).await
}

/// `ruche disque mesurer <nom>`
pub(crate) async fn mesurer(api: &ApiClient, nom: &Name, en_json: bool) -> ExitCode {
    let chemin = format!("/v1/disques/{nom}/mesurer");
    montrer(api, "POST", &chemin, en_json).await
}

async fn montrer(api: &ApiClient, methode: &str, chemin: &str, en_json: bool) -> ExitCode {
    match call(api, methode, chemin, Value::Null).await {
        Ok(v) if en_json => json(&v),
        Ok(v) => {
            print!("{}", tableau(&v));
            ExitCode::SUCCESS
        }
        Err((_, code)) => code,
    }
}

/// Le nombre et son unité : `0,3` ms, `38` ms, `1,2` s.
fn duree(ms: f64) -> (String, &'static str) {
    let virgule = |n: f64| format!("{n:.1}").replace('.', ",");
    match ms {
        m if m < 0.05 => ("<0,1".into(), "ms"),
        m if m < 0.95 => (virgule(m), "ms"),
        m if m < 999.5 => (format!("{m:.0}"), "ms"),
        m if m < 9950.0 => (virgule(m / 1000.0), "s"),
        m => (format!("{:.0}", m / 1000.0), "s"),
    }
}

fn ecriture(d: &Value) -> String {
    let (Some(mediane), Some(pire)) = (d["ecriture_ms"].as_f64(), d["pire_ms"].as_f64()) else {
        return "-".into();
    };
    let ((m, um), (p, up)) = (duree(mediane), duree(pire));
    match (m == p && um == up, um == up) {
        (true, _) => format!("{m} {um}"),
        (_, true) => format!("{m} {um} (pire {p})"),
        _ => format!("{m} {um} (pire {p} {up})"),
    }
}

fn lecture(d: &Value) -> String {
    let Some(ms) = d["lecture_ms"].as_f64() else {
        return "-".into();
    };
    let (n, unite) = duree(ms);
    // Pas lu sur le disque à coup sûr : la valeur n'est qu'approchée.
    let environ = if d["lecture_directe"] == false {
        "~"
    } else {
        ""
    };
    format!("{environ}{n} {unite}")
}

fn coupe(s: &str, max: usize) -> String {
    let s = printable(s);
    match s.chars().count() > max {
        true => s.chars().take(max - 1).chain(['…']).collect(),
        false => s,
    }
}

/// Découpe aux espaces, et au milieu d'un mot trop long.
fn replier(s: &str, largeur: usize) -> Vec<String> {
    let mut lignes = vec![String::new()];
    for mot in s.split_whitespace() {
        let mut mot: Vec<char> = mot.chars().collect();
        let fin = lignes.last_mut().expect("jamais vide");
        if !fin.is_empty() && fin.chars().count() + 1 + mot.len() <= largeur {
            fin.push(' ');
            fin.extend(mot);
            continue;
        }
        if !fin.is_empty() {
            lignes.push(String::new());
        }
        while mot.len() > largeur {
            let reste = mot.split_off(largeur);
            *lignes.last_mut().expect("jamais vide") = mot.into_iter().collect();
            lignes.push(String::new());
            mot = reste;
        }
        lignes.last_mut().expect("jamais vide").extend(mot);
    }
    lignes
}

fn tableau(v: &Value) -> String {
    let disques = v["disques"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let cases: Vec<[String; 7]> = disques
        .iter()
        .map(|d| {
            let libre = d["libre"].as_u64().map_or("-".into(), human);
            [
                coupe(text(&d["nom"]), NOM),
                coupe(text(&d["type"]), 4),
                coupe(text(&d["machine"]), MACHINE),
                ecriture(d),
                lecture(d),
                libre,
                coupe(text(&d["usage"]), 10),
            ]
        })
        .collect();
    let mut largeurs = TITRES.map(|t| t.chars().count());
    for c in &cases {
        for (l, case) in largeurs.iter_mut().zip(c) {
            *l = (*l).max(case.chars().count());
        }
    }
    // Deux espaces entre les colonnes, un seul si la place manque.
    let total: usize = largeurs.iter().sum::<usize>() + 2 * 7 + 4;
    let entre = if total > LARGEUR { " " } else { "  " };
    let ligne = |cases: &[&str]| -> String {
        let colonnes = cases.iter().zip(largeurs);
        colonnes.map(|(c, l)| format!("{c:<l$}{entre}")).collect()
    };
    let mut t = format!("{}ÉTAT\n", ligne(&TITRES));
    for (d, c) in disques.iter().zip(&cases) {
        let c: Vec<&str> = c.iter().map(String::as_str).collect();
        let debut = format!("{}{}", ligne(&c), printable(text(&d["signe"])));
        let remarques = d["remarques"].as_array().into_iter().flatten();
        let remarques: Vec<String> = remarques.map(|r| printable(text(r))).collect();
        let dit = remarques.join(" ; ");
        t.push_str(&debut);
        if dit.is_empty() {
            t.push('\n');
        } else if debut.chars().count() + 2 + dit.chars().count() <= LARGEUR {
            t.push_str(&format!("  {dit}\n"));
        } else {
            t.push('\n');
            for r in &remarques {
                for (i, l) in replier(r, LARGEUR - 4).iter().enumerate() {
                    let marque = if i == 0 { "↳" } else { " " };
                    t.push_str(&format!("  {marque} {l}\n"));
                }
            }
        }
    }
    let depuis = match v["depuis_s"].as_u64() {
        Some(s @ ..3600) => format!("depuis {} min, redémarrage de Ruche", s / 60),
        Some(s) => format!("depuis {} h, redémarrage de Ruche", s / 3600),
        None => "des dernières 24 h".into(),
    };
    t.push_str(&format!("\nÉcriture : médiane et pire {depuis}.\n"));
    if v["periodique"] == false {
        t.push_str("Aucun disque déclaré : la mesure ne se fait qu'à la consultation.\n");
    }
    t
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn disque(nom: &str, machine: &str, signe: &str, remarques: &[&str]) -> Value {
        json!({
            "nom": nom, "type": "vm", "machine": machine, "usage": "sauvegarde",
            "ecriture_ms": 6.2, "pire_ms": 9.0, "lecture_ms": 0.42, "lecture_directe": true,
            "libre": 410u64 << 30, "signe": signe, "remarques": remarques,
        })
    }

    #[test]
    fn table_fits_in_80_columns() {
        let long = "x".repeat(63);
        let mut lent = disque(&long, &long, "⚠", &["lent par moments pour une base"]);
        lent["ecriture_ms"] = json!(12_345.0);
        lent["pire_ms"] = json!(99_999.0);
        lent["lecture_directe"] = json!(false);
        lent["libre"] = json!(1023u64 << 30);
        let erreur = format!("/mnt/{long}/{long} : introuvable");
        let v = json!({ "disques": [
            disque("coffre", "dsm01", "✓", &["même machine que les données"]),
            lent,
            disque("nas", "pc", "✗", &[&erreur]),
        ], "periodique": false, "depuis_s": 7300 });
        let t = tableau(&v);
        for l in t.lines() {
            assert!(l.chars().count() <= 80, "{} : {l}\n{t}", l.chars().count());
        }
        assert!(t.contains("depuis 2 h, redémarrage"), "{t}");
        assert!(t.contains("~0,4 ms"), "{t}");
        assert!(t.contains("12 s (pire 100)"), "{t}");
    }

    #[test]
    fn values_are_written_as_in_the_guide() {
        let v = json!({ "disques": [disque("coffre", "dsm01", "✓", &[])], "periodique": true });
        let t = tableau(&v);
        assert!(t.contains("6 ms (pire 9)"), "{t}");
        assert!(t.contains("0,4 ms") && t.contains("410 Gio"), "{t}");
        assert!(t.ends_with("des dernières 24 h.\n"), "{t}");
    }
}
