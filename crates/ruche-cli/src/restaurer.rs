//! `ruche restaurer` : montre ce qui va changer, demande l'accord, suit la suite.

use std::io::IsTerminal;
use std::process::ExitCode;

use jiff::Zoned;
use ruche_api::{ApiClient, SessionStream};
use ruche_core::human;
use ruche_debug::trame::{Decodeur, Trame, encode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

use crate::debug::printable;
use crate::fail;
use crate::mfa::refused;
use crate::rendu::{jour, moment};
use crate::sauvegarde::{fichiers, numero};
use crate::status::text;

/// Ce qui a été demandé.
pub(crate) struct Demande<'a> {
    pub(crate) service: &'a str,
    pub(crate) namespace: &'a str,
    pub(crate) copie: Option<&'a str>,
    pub(crate) depuis: Option<&'a ruche_core::Name>,
    pub(crate) annuler: bool,
    pub(crate) renoncer: bool,
    /// Secondes Unix.
    pub(crate) avant: Option<u64>,
}

pub(crate) async fn run(api: &ApiClient, d: &Demande<'_>) -> ExitCode {
    let (nom, ns) = (d.service, d.namespace);
    let corps = json!({
        "copie": d.copie, "depuis": d.depuis, "annuler": d.annuler, "renoncer": d.renoncer,
        "avant": d.avant,
    });
    let chemin = format!("/v1/restaurer/{ns}/{nom}");
    let io = match api.session(&chemin, &corps).await {
        Ok(Ok(io)) => io,
        Ok(Err((_, v))) => return refused(&v),
        Err(e) => return fail(e),
    };
    match suivre(io, &format!("ruche restaurer {nom} -n {ns} --annuler")).await {
        Ok(code) => code,
        Err(e) => {
            let code = fail(e);
            eprintln!(
                "   = aide : avant l'accord, rien n'a changé ; après, Ruche finit seul : voyez `ruche sauvegarde` et `ruche status`"
            );
            code
        }
    }
}

/// Une ligne de l'entrée standard, ou `None` à sa fin. Dans un fil à part, qui
/// ne retient pas la sortie du programme.
fn saisie() -> oneshot::Receiver<Option<String>> {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let lu = std::io::stdin().read_line(&mut s);
        let _ = tx.send(matches!(lu, Ok(n) if n > 0).then(|| s.trim().to_owned()));
    });
    rx
}

/// Où en est l'échange avec le démon.
enum Etape {
    Preparation,
    /// Le mot attendu, et la saisie en cours.
    Question(&'static str, oneshot::Receiver<Option<String>>),
    Accordee,
    /// Refusée ou interrompue d'ici.
    Refusee,
}

async fn suivre(io: SessionStream, annuler: &str) -> std::io::Result<ExitCode> {
    let (mut rx, mut tx) = tokio::io::split(io);
    let (mut d, mut buf) = (Decodeur::default(), vec![0u8; 16 * 1024]);
    let mut etape = Etape::Preparation;
    let mut ecran = Ecran::default();
    let mut code = ExitCode::FAILURE;
    loop {
        while let Some(t) = d.suivante().map_err(std::io::Error::other)? {
            match t {
                Trame::Avis(a) if a.is_empty() => {}
                Trame::Avis(a) => ecran.avis(&a),
                Trame::Donnees(b) => {
                    ecran.finir();
                    let v: Value = serde_json::from_slice(&b).unwrap_or_default();
                    if v["proposition"].is_string() {
                        let (texte, mot) = proposition(&v, annuler, &Zoned::now());
                        eprint!("{texte}");
                        if std::io::stdin().is_terminal() {
                            eprint!("\nPour continuer, tapez « {mot} » : ");
                        }
                        etape = Etape::Question(mot, saisie());
                    } else if v["fait"].is_string() {
                        print!("{}", fait(&v, annuler));
                        code = ExitCode::SUCCESS;
                    } else if !matches!(etape, Etape::Refusee) {
                        code = refused(&v);
                    }
                }
                Trame::Cloture { .. } => {
                    ecran.finir();
                    if matches!(etape, Etape::Refusee) {
                        eprintln!("Rien n'a changé.");
                    }
                    return Ok(code);
                }
                _ => {}
            }
        }
        let mot = async {
            match &mut etape {
                Etape::Question(mot, lue) => lue.await.ok().flatten().as_deref() == Some(*mot),
                _ => std::future::pending().await,
            }
        };
        let envoi = tokio::select! {
            n = rx.read(&mut buf) => {
                match n? {
                    0 => return Err(std::io::Error::other("la connexion avec Ruche est coupée")),
                    n => d.push(&buf[..n]),
                }
                continue;
            }
            oui = mot => match oui {
                true => {
                    etape = Etape::Accordee;
                    Trame::Ligne("oui".into())
                }
                false => {
                    etape = Etape::Refusee;
                    Trame::Interruption
                }
            },
            _ = tokio::signal::ctrl_c() => {
                ecran.finir();
                eprintln!();
                match etape {
                    Etape::Accordee => {
                        eprintln!("L'échange des volumes est commencé : Ruche le finit seul.");
                        eprintln!("  `{annuler}` remettra le volume d'avant.");
                        return Ok(ExitCode::from(130));
                    }
                    Etape::Refusee => return Ok(ExitCode::from(130)),
                    _ => {
                        etape = Etape::Refusee;
                        code = ExitCode::from(130);
                        Trame::Interruption
                    }
                }
            }
        };
        // Un démon parti se voit à la lecture suivante.
        let _ = tx.write_all(&encode(&envoi)).await;
        let _ = tx.flush().await;
    }
}

/// Ce qui avance ; sur un terminal, un pourcentage remplace le précédent.
#[derive(Default)]
pub(crate) struct Ecran {
    en_cours: bool,
}

impl Ecran {
    pub(crate) fn avis(&mut self, a: &str) {
        let a = printable(a);
        if a.contains(" % (") && std::io::stderr().is_terminal() {
            eprint!("\r\x1b[K  {a}");
            self.en_cours = true;
            return;
        }
        self.finir();
        eprintln!("  {a}");
    }

    pub(crate) fn finir(&mut self) {
        if std::mem::take(&mut self.en_cours) {
            eprintln!();
        }
    }
}

/// Ce qui va changer, et le mot qui l'accepte.
fn proposition(v: &Value, annuler: &str, now: &Zoned) -> (String, &'static str) {
    let service = printable(text(&v["service"]));
    let date = v["date"].as_u64().unwrap_or_default();
    let depuis = moment(date, now);
    if v["proposition"] == "annuler" {
        let mut t = format!(
            "\nRemet {service} comme il était avant sa restauration du {}.\n\
             Quitte le service : tout ce qui a été écrit depuis {depuis}, gardé 7 jours.\n\
             Le service s'arrête le temps de l'échange.\n\
             `{annuler}`, relancé ensuite, y revient : il alterne entre ces deux-là.\n",
            jour(date)
        );
        t.push_str(&plus_anciennes(v));
        for a in v["avertissements"].as_array().into_iter().flatten() {
            t.push_str(&format!("\n⚠ {}\n", printable(text(a))));
        }
        return (t, "annuler");
    }
    if v["proposition"] == "renoncer" {
        let mut t = format!(
            "\nRenonce à ce qui n'est pas revenu dans {service} (copie du {}).\n",
            jour(date)
        );
        if v["octets"].is_u64() {
            t.push_str(&format!("N'arriveront pas : {}.\n", attendus(v)));
        }
        let perdus = v["manquants_total"].as_u64().unwrap_or_default();
        if perdus > 0 {
            t.push_str(&format!(
                "Ne seront plus signalés : {perdus} fichier(s), que `ruche sauvegarde` nomme.\n"
            ));
        }
        t.push_str(&format!(
            "\n⚠ C'est définitif : cette restauration ne reprendra pas. Pour ravoir ces fichiers,\n\
             il faudra tout restaurer, et perdre ce que le service écrit depuis :\n\
             `{}`, tant que cette copie existe.\n\
             Le service garde ce qu'il a, et ne s'arrête pas. Ses copies reprennent, sans ces\n\
             fichiers, et se diront complètes ; le ménage peut retirer celle d'où ils venaient.\n",
            annuler.replace("--annuler", &format!("--copie {}", numero(&v["copie"]))),
        ));
        return (t, "renoncer");
    }
    let taille = human(v["octets"].as_u64().unwrap_or_default());
    let mut t = format!(
        "\nCopie de {service} du {}, {taille}\n  disque « {} », numéro {}\n\n\
         {}\n",
        jour(date),
        printable(text(&v["disque"])),
        numero(&v["copie"]),
        match v["avant"] == false {
            true =>
                "Ce service n'a pas de volume à remplacer : rien ne sera perdu, et il n'y aura\n\
                     rien à remettre avec `--annuler`."
                    .to_owned(),
            false => format!(
                "Sera perdu : tout ce qui a été écrit depuis {depuis}.\n\
                 Le service s'arrête le temps de l'échange. Son volume actuel est gardé 7 jours :\n\
                 `{annuler}` le remet."
            ),
        },
    );
    t.push_str(&plus_anciennes(v));
    if v["reste"].is_object() {
        t.push_str(&format!(
            "\nLe service repart dès maintenant avec {} (`demarrer_apres`).\n\
             Arrivera pendant qu'il tourne : {}.\n\
             Un fichier qu'il crée ou modifie d'ici là reste. Mais un fichier créé puis effacé\n\
             avant l'arrivée de celui de la copie revient.\n",
            printable(text(&v["reste"]["tot"])),
            attendus(&v["reste"])
        ));
    }
    let liste = |n: &str| v[n].as_array().cloned().unwrap_or_default();
    let mut manque = |titre: &str, n: &str| {
        let total = v[format!("{n}_total")].as_u64().unwrap_or_default();
        if total > 0 {
            t.push_str(&format!("\n⚠ {titre} : {total} fichier(s) ou dossier(s)\n"));
            t.push_str(&fichiers(&liste(n), total));
        }
    };
    manque("absents de cette copie dès l'origine", "non_copies");
    manque("abîmés sur le disque, ou rendus en partie", "manquants");
    let complet = v["complet"] == true;
    if let Some(d) = v["derniere_complete"]["date"].as_u64() {
        t.push_str(&format!(
            "\n⚠ La dernière copie complète date du {} : `--copie {}`\n",
            jour(d),
            numero(&v["derniere_complete"]["copie"])
        ));
    }
    let changes = v["changes"].as_u64().unwrap_or_default();
    if changes > 0 {
        t.push_str(&format!(
            "\n⚠ modifié(s) pendant la copie, contenu peut-être mélangé : {changes} fichier(s)\n"
        ));
        let noms: Vec<Value> = liste("changes_pendant");
        for n in &noms {
            t.push_str(&format!("    {}\n", printable(text(n))));
        }
        t.push_str(&reste(changes, noms.len()));
    }
    for a in liste("alertes").iter().chain(&liste("avertissements")) {
        t.push_str(&format!("\n⚠ {}\n", printable(text(a))));
    }
    let mot = match complet {
        true => "restaurer",
        false => "restaurer quand même",
    };
    (t, mot)
}

/// Ce qui arrive encore : « 200 Gio en 1200 fichier(s), environ 3 h ».
pub(crate) fn attendus(r: &Value) -> String {
    let n = |c: &str| r[c].as_u64().unwrap_or_default();
    let mut t = format!("{} en {} fichier(s)", human(n("octets")), n("fichiers"));
    if let Some(s) = r["secondes"].as_u64() {
        t.push_str(&format!(", environ {}", duree(s)));
    }
    t
}

fn duree(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        _ => format!("{} h {:02}", s / 3600, s % 3600 / 60),
    }
}

/// Les volumes gardés que `--annuler` n'atteint pas, et où ils sont.
fn plus_anciennes(v: &Value) -> String {
    let gardes = v["plus_anciennes"].as_array().into_iter().flatten();
    let dites = gardes.map(|g| {
        format!(
            "  gardé aussi, hors de portée de `--annuler` : celui remplacé le {}, dans {}\n",
            jour(g["date"].as_u64().unwrap_or_default()),
            printable(text(&g["dossier"]))
        )
    });
    dites.collect()
}

/// Ce que la liste ne montre pas.
pub(crate) fn reste(total: u64, montres: usize) -> String {
    match total.saturating_sub(montres as u64) {
        0 => String::new(),
        n => format!("    … et {n} autre(s)\n"),
    }
}

fn fait(v: &Value, annuler: &str) -> String {
    let mut t = format!("✓ {}\n", printable(text(&v["fait"])));
    if v["arrete"] == true {
        t.push_str("  le service est arrêté : `ruche start` le relance\n");
    }
    if v["reste"].is_object() {
        t.push_str(&format!(
            "  il manque encore {} : ils arrivent pendant que le service tourne ; `ruche status` dit où cela en est\n",
            attendus(&v["reste"])
        ));
    }
    if v["avant"] == true {
        let jours = v["garde_jours"].as_u64().unwrap_or_default();
        t.push_str(&format!(
            "  le volume remplacé est gardé {jours} jours : `{annuler}` le remet\n"
        ));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANNULER: &str = "ruche restaurer site -n maison --annuler";

    fn midi() -> Zoned {
        let d = jiff::civil::date(2026, 12, 28).at(12, 0, 0, 0);
        d.to_zoned(jiff::tz::TimeZone::system()).unwrap()
    }

    fn copie(complet: bool) -> Value {
        let date = midi().timestamp().as_second() - 9 * 3600;
        json!({ "proposition": "restaurer", "service": "maison/site", "disque": "coffre",
            "copie": "0123456789abcdef", "date": date, "octets": 2 << 20, "complet": complet,
            "non_copies_total": 0, "manquants_total": 0, "changes": 0 })
    }

    #[test]
    fn agreement_shows_the_date_the_size_and_what_is_lost() {
        let (t, mot) = proposition(&copie(true), ANNULER, &midi());
        for m in [
            "du 2026-12-28 à 03:00, 2 Mio",
            "disque « coffre », numéro 01234567\n",
            "tout ce qui a été écrit depuis 03:00.",
            "gardé 7 jours",
            ANNULER,
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        assert!(!t.contains('⚠'), "{t}");
        assert_eq!(mot, "restaurer");
    }

    #[test]
    fn incomplete_copy_lists_what_is_missing_and_asks_more() {
        let mut v = copie(false);
        v["non_copies_total"] = json!(3);
        v["non_copies"] = json!([{ "chemin": "v/a", "raison": "illisible" }]);
        v["manquants_total"] = json!(1);
        v["manquants"] = json!([{ "chemin": "v/b\u{1b}", "raison": "abîmé" }]);
        v["derniere_complete"] = json!({ "copie": "ffff000011112222", "date": v["date"] });
        v["changes"] = json!(1);
        v["changes_pendant"] = json!(["v/c"]);
        v["alertes"] = json!(["base en marche"]);
        v["avertissements"] = json!(["volume `w` : il reste"]);
        let (t, mot) = proposition(&v, ANNULER, &midi());
        for m in [
            "3 fichier(s)",
            "v/a : illisible",
            "et 2 autre(s)",
            "v/b· : abîmé",
            "--copie ffff0000",
            "v/c",
            "⚠ base en marche",
            "⚠ volume `w`",
        ] {
            assert!(t.contains(m), "{m} : {t}");
        }
        assert_eq!(mot, "restaurer quand même");
    }

    #[test]
    fn undo_says_what_leaves_the_service() {
        let hier = midi().timestamp().as_second() - 24 * 3600;
        let v = json!({ "proposition": "annuler", "service": "maison/site", "date": hier });
        let (t, mot) = proposition(&v, ANNULER, &midi());
        assert!(t.contains("écrit depuis hier 12:00, gardé 7 jours"), "{t}");
        assert_eq!(mot, "annuler");
        assert!(
            t.contains("alterne") && !t.contains("hors de portée"),
            "{t}"
        );
        let mut v = v;
        v["plus_anciennes"] = json!([{ "date": hier, "dossier": "/v/_gardes/m_s/3" }]);
        let (t, _) = proposition(&v, ANNULER, &midi());
        assert!(
            t.contains("remplacé le 2026-12-27 à 12:00, dans /v/_gardes/m_s/3"),
            "{t}"
        );
    }

    #[test]
    fn early_start_says_what_will_come_later() {
        let mut v = copie(true);
        v["reste"] = json!({ "fichiers": 1200, "octets": 200_u64 << 30, "tot": "data/config",
            "secondes": 11_100 });
        let (t, mot) = proposition(&v, ANNULER, &midi());
        assert!(
            t.contains("repart dès maintenant avec data/config")
                && t.contains("200 Gio en 1200 fichier(s), environ 3 h 05.")
                && t.contains("créé puis effacé\navant l'arrivée de celui de la copie revient"),
            "{t}"
        );
        assert_eq!(mot, "restaurer");
        let fini = fait(&v, ANNULER);
        assert!(fini.contains("il manque encore 200 Gio"), "{fini}");
    }

    #[test]
    fn giving_up_names_what_will_not_come() {
        let v = json!({ "proposition": "renoncer", "service": "maison/site", "disque": "usb",
            "copie": "1f3a9c2e00", "date": 0, "fichiers": 3, "octets": 2 << 20, "secondes": null });
        let (t, mot) = proposition(&v, ANNULER, &midi());
        assert!(
            t.contains("N'arriveront pas : 2 Mio en 3 fichier(s).") && !t.contains("signalés"),
            "{t}"
        );
        // Dit avant l'accord, avec le seul moyen de les ravoir.
        assert!(t.contains("définitif"), "{t}");
        assert!(
            t.contains("`ruche restaurer site -n maison --copie 1f3a9c2e`"),
            "{t}"
        );
        assert_eq!(mot, "renoncer");
        // Tout est arrivé, sauf ce qui ne le pouvait pas.
        let v = json!({ "proposition": "renoncer", "service": "maison/site",
            "copie": "1f3a9c2e00", "date": 0, "manquants_total": 4 });
        let (t, _) = proposition(&v, ANNULER, &midi());
        assert!(t.contains("signalés : 4 fichier(s)"), "{t}");
        assert!(!t.contains("N'arriveront"), "{t}");
    }

    #[test]
    fn nothing_to_lose_without_an_old_volume() {
        let mut v = copie(true);
        v["avant"] = json!(false);
        let (t, _) = proposition(&v, ANNULER, &midi());
        assert!(
            t.contains("rien ne sera perdu") && !t.contains("Sera perdu"),
            "{t}"
        );
        assert!(!t.contains("7 jours"), "{t}");
    }
}
