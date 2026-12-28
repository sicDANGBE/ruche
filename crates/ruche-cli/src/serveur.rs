//! `ruche restaurer --machine` : ce qui est montré, et le suivi des services.

use std::process::ExitCode;

use ruche_api::{ApiClient, SessionStream};
use ruche_core::human;
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::debug::printable;
use crate::fail;
use crate::mfa::refused;
use crate::rendu::jour;
use crate::restaurer::Ecran;
use crate::sauvegarde::numero;
use crate::status::text;

fn liste(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn mots(v: &Value) -> String {
    let mots = liste(v).iter().map(|m| printable(text(m)));
    mots.collect::<Vec<_>>().join(", ")
}

/// Une alerte et sa liste, si elle n'est pas vide.
fn alerte(t: &mut String, titre: &str, v: &Value) {
    if !liste(v).is_empty() {
        t.push_str(&format!("\n⚠ {titre}\n"));
        for l in liste(v) {
            t.push_str(&format!("    {}\n", printable(text(l))));
        }
    }
}

/// Ce que contient la copie d'un serveur, et ce qui va changer ici.
pub fn montrer(v: &Value) -> String {
    let nom = printable(text(&v["nom"]));
    let date = jour(v["date"].as_u64().unwrap_or_default());
    let mut t = format!(
        "\nCopie de « {nom} » du {date}, Ruche {}\n  {}, numéro {}\n",
        printable(text(&v["ruche"])),
        printable(text(&v["depot"])),
        numero(&v["copie"]),
    );
    let services = liste(&v["services"]);
    let large = services.iter().map(|s| text(&s["nom"]).chars().count());
    let large = large.max().unwrap_or(0).max(7);
    match services.is_empty() {
        true => t.push_str("\nAucun service à remonter.\n"),
        false => t.push_str(&format!("\n{:<large$}  DERNIÈRE COPIE\n", "SERVICE")),
    }
    for s in services {
        let quoi = match (s["date"].as_u64(), s["donnees"] == true) {
            (Some(d), _) => {
                let taille = human(s["octets"].as_u64().unwrap_or_default());
                let mal = match s["complet"] == false {
                    true => ", ⚠ incomplète",
                    false => "",
                };
                format!("{}, {taille}{mal}", jour(d))
            }
            (None, false) => "aucune donnée à garder".to_owned(),
            (None, true) => {
                "⚠ aucune sur ce disque : sans une autre copie, il restera arrêté".to_owned()
            }
        };
        t.push_str(&format!("{:<large$}  {quoi}\n", printable(text(&s["nom"]))));
    }
    if v["volumes_seuls"] == true {
        t.push_str(
            "\nCe cluster a encore son état : il ne change pas. Seuls ces volumes reviennent.\n",
        );
        if !liste(&v["gardes"]).is_empty() {
            t.push_str(&format!("Pas touchés : {}\n", mots(&v["gardes"])));
        }
    }
    if let Some(a) = v["architecture"].as_str() {
        t.push_str(&format!(
            "\n⚠ Autre processeur : l'ancien serveur était en {}, celui-ci est en {}.\n  \
             Les images faites sur l'ancien sont à refaire ici ; les autres doivent exister pour les deux.\n",
            printable(a),
            std::env::consts::ARCH
        ));
    }
    alerte(
        &mut t,
        "Images qui manqueront, leurs services ne démarreront pas sans elles :",
        &v["images"],
    );
    if let Some(p) = v["porteuse"].as_str() {
        t.push_str(&format!(
            "\n⚠ Copie faite sur « {nom} », mais les services tournaient sur « {} » : ses copies à elle ont leurs données.\n",
            printable(p)
        ));
    }
    if !liste(&v["perdues"]).is_empty() {
        t.push_str(&format!(
            "\n⚠ Sortent du cluster, et ne pourront plus y revenir : {}\n",
            mots(&v["perdues"])
        ));
    }
    if v["volumes_seuls"] != true {
        t.push_str(&format!(
            "\nCe serveur devient « {nom} ». Tout ce que Ruche sait ici est remplacé{}.\n\
             Les 3 parts que `ruche install` a données ici ne serviront plus : détruisez-les.\n\
             Celles de « {nom} » restent les bonnes.\n",
            match liste(&v["objets"]).is_empty() {
                true => String::new(),
                false => format!(", dont : {}", mots(&v["objets"])),
            }
        ));
    }
    t.push_str(&match v["verifie"] == true {
        true => format!("\n« {nom} » ne répond plus sur le réseau.\n"),
        false => format!("\n⚠ Ruche ne peut pas vérifier d'ici que « {nom} » est éteint.\n"),
    });
    t
}

/// Rend leurs volumes aux services. Le code dit si tout est revenu.
pub async fn suivre(api: &ApiClient, corps: &Value) -> ExitCode {
    let fait = match api.session("/v1/restaurer-machine", corps).await {
        Ok(Ok(io)) => trames(io).await,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    fait.unwrap_or_else(|e| {
        let code = fail(e);
        eprintln!("   = aide : relancez la même commande, elle reprend où elle en était");
        code
    })
}

async fn trames(io: SessionStream) -> std::io::Result<ExitCode> {
    let (mut rx, mut tx) = tokio::io::split(io);
    let (mut d, mut buf) = (Decodeur::default(), vec![0u8; 16 * 1024]);
    let mut ecran = Ecran::default();
    let mut code = ExitCode::FAILURE;
    let mut arrete = false;
    loop {
        while let Some(t) = d.suivante().map_err(std::io::Error::other)? {
            match t {
                Trame::Avis(a) if a.is_empty() => {}
                Trame::Avis(a) => ecran.avis(&a),
                Trame::Donnees(b) => {
                    ecran.finir();
                    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                    match v["fait"].is_string() {
                        true => print!("{}", bilan(&v)),
                        false if arrete => {}
                        false => {
                            refused(&v);
                        }
                    }
                }
                Trame::Cloture { code: c, .. } => {
                    ecran.finir();
                    if c == 0 {
                        code = ExitCode::SUCCESS;
                    } else if arrete {
                        eprintln!(
                            "Arrêté. Relancez la même commande : elle reprend où elle en était."
                        );
                    }
                    return Ok(code);
                }
                _ => {}
            }
        }
        tokio::select! {
            n = rx.read(&mut buf) => match n? {
                0 => return Err(std::io::Error::other("la connexion avec Ruche est coupée")),
                n => d.push(&buf[..n]),
            },
            _ = tokio::signal::ctrl_c() => {
                ecran.finir();
                if arrete {
                    return Ok(ExitCode::from(130));
                }
                (arrete, code) = (true, ExitCode::from(130));
                eprintln!("\nArrêt demandé ; un échange de volumes commencé va au bout.");
                // Un démon parti se voit à la lecture suivante.
                let _ = tx.write_all(&encode(&Trame::Interruption)).await;
                let _ = tx.flush().await;
            }
        }
    }
}

fn bilan(v: &Value) -> String {
    let n = v["rendus"].as_u64().unwrap_or_default();
    let nom = printable(text(&v["fait"]));
    let (manques, pas_prets) = (liste(&v["manques"]), liste(&v["pas_prets"]));
    let mut t = match (manques.is_empty(), v["volumes_seuls"] == true) {
        (true, false) => format!("✓ {nom} est remonté, avec {n} service(s)\n"),
        (true, true) => format!("✓ volumes de {nom} revenus pour {n} service(s)\n"),
        (false, _) => format!(
            "⚠ {nom} n'est pas entièrement remonté : {n} service(s) sur {}\n",
            n as usize + manques.len()
        ),
    };
    let mut ligne = |titre: &str, l: &[Value]| {
        if !l.is_empty() {
            t.push_str(&format!("\n{titre}\n"));
        }
        for s in l {
            let code = s["code"].as_str().map(|c| format!(" ({c})"));
            t.push_str(&format!(
                "  {} : {}{}\n",
                printable(text(&s["service"])),
                printable(text(&s["raison"])),
                code.unwrap_or_default()
            ));
        }
    };
    ligne("Restent arrêtés, sans leurs données :", manques);
    ligne("Rendus, mais pas prêts :", pas_prets);
    ligne("À contrôler :", liste(&v["reserves"]));
    if !liste(&v["arretes"]).is_empty() {
        t.push_str(&format!(
            "\nArrêtés avant la copie, ils le restent : {}\n",
            mots(&v["arretes"])
        ));
    }
    if !liste(&v["images"]).is_empty() {
        t.push_str(&format!(
            "\nImages pas complétées : {}\n",
            mots(&v["images"])
        ));
    }
    if !manques.is_empty() {
        t.push_str(
            "\nLa même commande réessaie ceux-là seulement. Pour repartir sans données : `ruche start`.\n",
        );
    }
    if !pas_prets.is_empty() {
        t.push_str("\n`ruche status` et `ruche logs` disent ce qui bloque.\n");
    }
    t
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn copie() -> Value {
        json!({ "nom": "vieux", "date": 1_798_416_000u64, "ruche": "0.3.0",
            "depot": "/mnt/coffre/machine-1-1", "copie": "0123456789abcdef", "verifie": false,
            "services": [
                { "nom": "m/base", "donnees": true, "date": 1_798_416_000u64, "octets": 2 << 20, "complet": true },
                { "nom": "m/web", "donnees": false },
                { "nom": "m/seul", "donnees": true } ] })
    }

    #[test]
    fn other_architecture_is_said_before_starting() {
        assert!(!montrer(&copie()).contains("processeur"));
        let mut v = copie();
        v["architecture"] = json!("aarch64");
        v["images"] = json!(["local/web : faite sur l'ancien serveur"]);
        let t = montrer(&v);
        for m in [
            "l'ancien serveur était en aarch64",
            std::env::consts::ARCH,
            "local/web",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
    }

    #[test]
    fn contents_and_what_changes_here_are_shown() {
        let t = montrer(&copie());
        for m in [
            "Copie de « vieux » du",
            "numéro 01234567",
            "2 Mio",
            "m/web    aucune donnée",
            "m/seul   ⚠ aucune",
            "`ruche install` a données ici ne serviront plus",
            "Celles de « vieux » restent les bonnes",
            "ne peut pas vérifier",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        let mut v = copie();
        v["volumes_seuls"] = json!(true);
        v["gardes"] = json!(["m/vivant"]);
        let t = montrer(&v);
        assert!(
            t.contains("Pas touchés : m/vivant") && !t.contains("devient"),
            "{t}"
        );
    }

    #[test]
    fn report_names_every_service_that_failed() {
        let v = json!({ "fait": "« vieux »", "rendus": 2,
            "manques": [{ "service": "m/a", "code": "R1726", "raison": "aucune copie" }],
            "pas_prets": [{ "service": "m/b", "raison": "pas prêt après 5 min" }],
            "reserves": [], "arretes": ["m/c"], "images": [] });
        let t = bilan(&v);
        for m in [
            "2 service(s) sur 3",
            "m/a : aucune copie (R1726)",
            "m/b : pas prêt",
            "m/c",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        let v = json!({ "fait": "« vieux »", "rendus": 2 });
        assert_eq!(bilan(&v), "✓ « vieux » est remonté, avec 2 service(s)\n");
    }
}
