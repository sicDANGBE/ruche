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
    alerte(&mut t, "À savoir avant de dire oui :", &v["avertissements"]);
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
    alerte(
        &mut t,
        &format!("Si « {nom} » se rallume, il pourra encore écrire sur ce qui suit :"),
        &v["disques"],
    );
    if let Some(p) = v["recent"].as_str() {
        t.push_str(&format!(
            "\n⚠ Cette copie vient d'avant un `ruche sauvegarde cle --renouveler`. Le dépôt en service depuis,\n  \
             {}, n'a pas de copie de l'état : les services reviendront à leur dernière copie d'avant.\n  \
             Ce qu'il a de plus récent se lit avec restic : `ruche sauvegarde cle --depuis {0}` donne son mot de passe.\n  \
             Remonté, ce serveur copiera de nouveau avec la clé d'avant : relancez alors `ruche sauvegarde cle --renouveler`.\n",
            printable(p)
        ));
    }
    for (machine, siens) in v["ailleurs"].as_object().into_iter().flatten() {
        t.push_str(&format!(
            "\n⚠ Pas remontés, ils étaient sur « {} » : {}.\n  \
             Leurs données sont dans ses copies à elle ; ils ne tournent pas sans elle.\n",
            printable(machine),
            mots(siens)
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
    let (incomplets, non_remis) = (liste(&v["incomplets"]), liste(&v["non_remis"]));
    let perdues = v["perdues"].as_object().filter(|p| !p.is_empty());
    let absents = manques.len() + non_remis.len();
    let reserve = !incomplets.is_empty() || !liste(&v["images"]).is_empty() || perdues.is_some();
    let mut t = match (absents, reserve, v["volumes_seuls"] == true) {
        (0, false, false) => format!("✓ {nom} est remonté, avec {n} service(s)\n"),
        (0, false, true) => format!("✓ volumes de {nom} revenus pour {n} service(s)\n"),
        (0, true, _) => format!("⚠ {nom} est remonté, mais tout n'est pas revenu\n"),
        _ => format!(
            "⚠ {nom} n'est pas entièrement remonté : {n} service(s) sur {}\n",
            n as usize + absents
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
    ligne("Tournent sans leurs données :", non_remis);
    ligne("Rendus, mais des données manquent :", incomplets);
    ligne("Rendus, mais pas prêts :", pas_prets);
    ligne("À contrôler :", liste(&v["reserves"]));
    if !liste(&v["copies"]).is_empty() {
        t.push_str("\nDonnées revenues à leur copie du :\n");
        for c in liste(&v["copies"]) {
            let date = jour(c["date"].as_u64().unwrap_or_default());
            t.push_str(&format!("  {} : {date}\n", printable(text(&c["service"]))));
        }
    }
    if v["cle_remplacee"] == true {
        t.push_str(
            "\n⚠ Ce serveur a repris une clé de copie remplacée depuis. Si elle a pu être lue par quelqu'un :\n  `ruche sauvegarde cle --renouveler`.\n",
        );
    }
    if !liste(&v["arretes"]).is_empty() {
        t.push_str(&format!(
            "\nArrêtés par quelqu'un, ils le restent : {}\n",
            mots(&v["arretes"])
        ));
    }
    if !liste(&v["perdus"]).is_empty() {
        t.push_str(&format!(
            "\nArrêtés, les volumes de leur machine perdue ne sont pas ici : {}\nDonnez-leur ce serveur (`node`, puis `ruche apply`), puis rendez leurs données depuis le disque de\nleur machine (`ruche restaurer --machine`), ou repartez à vide : `ruche start`.\n",
            mots(&v["perdus"])
        ));
    }
    if !liste(&v["images"]).is_empty() {
        t.push_str(&format!(
            "\nImages pas complétées : {}\n",
            mots(&v["images"])
        ));
    }
    if let Some(p) = perdues {
        t.push_str("\nImages perdues, à refaire ici avant de relancer leurs services :\n");
        for (i, raison) in p {
            t.push_str(&format!(
                "  {} : {}\n",
                printable(i),
                printable(text(raison))
            ));
        }
    }
    if !liste(&v["pannes"]).is_empty() {
        t.push_str("\nDisques qui n'ont pas pu être lus :\n");
        for p in liste(&v["pannes"]) {
            t.push_str(&format!("  {}\n", printable(text(p))));
        }
    }
    if !non_remis.is_empty() {
        t.push_str(
            "\nPour leur rendre leurs données : `ruche stop`, puis la même commande. Ce qu'ils ont écrit\ndepuis est gardé 7 jours, et `ruche restaurer <service> --annuler` y revient.\n",
        );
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
        v["disques"] = json!(["disque « usb » : pas branché"]);
        v["recent"] = json!("/mnt/coffre/machine-1-2");
        v["avertissements"] = json!(["la dernière copie de l'état est abîmée"]);
        let t = montrer(&v);
        for m in [
            "« usb »",
            "cle --depuis /mnt/coffre/machine-1-2",
            "À savoir avant de dire oui :\n    la dernière copie de l'état est abîmée",
            "cle --renouveler`.\n",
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
            "reserves": [], "arretes": ["m/c"], "images": [], "perdus": ["m/d"] });
        let t = bilan(&v);
        for m in [
            "2 service(s) sur 3",
            "m/a : aucune copie (R1726)",
            "m/b : pas prêt",
            "m/c",
            "m/d",
            "`ruche start`",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        // Rien n'a échoué, mais des données manquent : ce n'est pas un succès.
        let dit = |cle: &str, quoi: Value| {
            let mut v = json!({ "fait": "« vieux »", "rendus": 2 });
            v[cle] = quoi;
            bilan(&v)
        };
        let un = |raison: &str| json!([{ "service": "m/a", "raison": raison }]);
        for (t, mot) in [
            (
                dit("incomplets", un("copie incomplète")),
                "copie incomplète",
            ),
            (dit("non_remis", un("relancé à la main")), "`ruche stop`"),
            (dit("images", json!(["sha256:ab"])), "sha256:ab"),
            (
                dit("perdues", json!({ "sha256:cd": "illisible" })),
                "sha256:cd : illisible",
            ),
        ] {
            assert!(t.starts_with('⚠') && t.contains(mot), "{t}");
        }
        let t = dit("pannes", json!(["disque « usb » : muet"]));
        assert!(t.starts_with('✓') && t.contains("« usb »"), "{t}");
        let t = dit(
            "copies",
            json!([{ "service": "m/a", "date": 1_798_416_000u64 }]),
        );
        // Le second service n'a rien à garder : il compte, sans être dit revenu à une copie.
        assert!(
            t.starts_with("✓ « vieux » est remonté, avec 2 service(s)\n")
                && t.contains("\nDonnées revenues à leur copie du :\n  m/a : 2026-12-2"),
            "{t}"
        );
        assert!(dit("cle_remplacee", json!(true)).contains("--renouveler"));
        let v = json!({ "fait": "« vieux »", "rendus": 2 });
        assert_eq!(bilan(&v), "✓ « vieux » est remonté, avec 2 service(s)\n");
    }
}
