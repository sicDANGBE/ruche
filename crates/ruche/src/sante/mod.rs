//! `ruche doctor` : ce qui ne va pas sur cette machine, la cause d'abord.
//!
//! La commande lit la machine elle-même et ne demande au démon que ce que lui
//! seul sait : elle sert surtout quand il ne répond plus.

mod affichage;
mod demon;
mod disque;
mod essai_disque;
mod essai_reseau;
pub mod machine;
mod reseau;
pub mod ronde;
mod systeme;

pub use disque::pris_a_plus_de;

use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;

use ruche_cli::{DoctorArgs, TestAction};
use serde::Serialize;

use affichage::Ecran;
use disque::Noyau;
use machine::Machine;

/// Où chaque code est expliqué.
const GUIDE: &str = "docs/guide-sante.md";

/// Gravité d'un constat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Gravite {
    /// À corriger bientôt ; tout marche encore.
    Avertissement,
    /// Quelque chose ne marche pas, ou des données sont en danger.
    Probleme,
}

/// Partie examinée. L'ordre est celui des causes : un disque en panne fait
/// tomber le démon, puis les services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Disque,
    Demon,
    Systeme,
    Reseau,
    Services,
    Certificats,
    Machines,
}

/// Quelque chose à corriger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Constat {
    pub code: &'static str,
    pub gravite: Gravite,
    pub theme: Theme,
    pub titre: String,
    /// Ce qui a été vu.
    pub details: Vec<String>,
    /// Ce que cela empêche.
    pub suites: Vec<String>,
    /// Quoi faire, dans l'ordre.
    pub remede: Vec<String>,
}

impl Constat {
    /// La première lettre du code dit la gravité.
    fn new(code: &'static str, theme: Theme, titre: impl Into<String>) -> Self {
        Constat {
            code,
            gravite: match code.starts_with('R') {
                true => Gravite::Probleme,
                false => Gravite::Avertissement,
            },
            theme,
            titre: titre.into(),
            details: vec![],
            suites: vec![],
            remede: vec![],
        }
    }

    fn detail(mut self, d: impl Into<String>) -> Self {
        self.details.push(d.into());
        self
    }

    fn remede(mut self, r: impl Into<String>) -> Self {
        self.remede.push(r.into());
        self
    }
}

/// Tout ce qui a été vu, et ce qui n'a pas pu l'être.
#[derive(Debug, Default, Serialize)]
pub struct Bilan {
    pub constats: Vec<Constat>,
    pub bien: Vec<(Theme, String)>,
    pub non_vus: Vec<(Theme, String)>,
    /// Erreurs de câble comptées par chaque disque, par numéro de série.
    #[serde(skip)]
    crc: std::collections::BTreeMap<String, disque::Crc>,
}

impl Bilan {
    fn bien(&mut self, t: Theme, s: impl Into<String>) {
        self.bien.push((t, s.into()));
    }

    fn non_vu(&mut self, t: Theme, s: impl Into<String>) {
        self.non_vus.push((t, s.into()));
    }

    /// Le plus grave d'abord, puis la cause avant ce qu'elle entraîne.
    fn ranger(&mut self, garder: Option<Theme>) {
        self.constats
            .sort_by_key(|c| (std::cmp::Reverse(c.gravite), c.theme));
        if let Some(t) = garder {
            self.constats.retain(|c| c.theme == t);
            self.bien.retain(|(u, _)| *u == t);
            self.non_vus.retain(|(u, _)| *u == t);
        }
    }

    /// 0 rien, 1 avertissement, 2 problème, 3 rien vu et pas en droit de voir.
    fn sortie(&self, root: bool) -> u8 {
        match self.constats.iter().map(|c| c.gravite).max() {
            Some(Gravite::Probleme) => 2,
            Some(Gravite::Avertissement) => 1,
            None if !root && !self.non_vus.is_empty() => 3,
            None => 0,
        }
    }
}

/// `90 s` devient `1 min`.
fn duree(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..172_800 => format!("{} h", s / 3600),
        _ => format!("{} jours", s / 86_400),
    }
}

/// `1,5 Gio`, `12 Mio`.
fn taille(o: u64) -> String {
    const GIO: u64 = 1 << 30;
    match o {
        0..GIO => format!("{} Mio", o >> 20),
        _ if o < 10 * GIO => format!("{:.1} Gio", o as f64 / GIO as f64).replace('.', ","),
        _ => format!("{} Gio", o / GIO),
    }
}

/// « 1 erreur », « 3 erreurs ».
fn nombre(n: usize, un: &str, plusieurs: &str) -> String {
    format!("{n} {}", if n > 1 { plusieurs } else { un })
}

/// Examine toute la machine. Un disque qui ne répond plus coûte 5 s, pas plus.
fn examiner(m: &Machine, data: &Path, r: &demon::Reponses, noyau: &Result<Noyau, String>) -> Bilan {
    let mut b = Bilan::default();
    let erreurs = disque::examiner(m, data, noyau, &mut b);
    let tourne = demon::examiner(m, r, &erreurs, &mut b);
    systeme::noyau(&mut b);
    systeme::examiner(m, noyau.as_ref().ok(), &mut b);
    let regles = m.root.then(|| ruche_net::nft::present().ok()).flatten();
    reseau::examiner(m, tourne, regles, &mut b);
    if let Ok(s) = &r.statut {
        demon::services(s, &mut b);
        let verrou = s["verrouille"] == true;
        match &r.sante {
            // Verrouillé, il ne les a pas ouverts.
            _ if verrou => {}
            Some(s) => demon::certificats(s, m.maintenant(), &mut b),
            None => b.non_vu(Theme::Certificats, "réservés à l'administrateur de Ruche"),
        }
        if let Some(n) = &r.noeuds {
            let statut = r.statut.as_ref();
            demon::machines(
                n,
                statut.map_or(&serde_json::Value::Null, |s| &s["sauvegarde"]),
                &mut b,
            );
        }
    }
    b
}

fn theme(mot: &str) -> Option<Theme> {
    Some(match mot {
        "disque" => Theme::Disque,
        "demon" => Theme::Demon,
        "systeme" => Theme::Systeme,
        "reseau" => Theme::Reseau,
        "services" => Theme::Services,
        "certificats" => Theme::Certificats,
        "machines" => Theme::Machines,
        _ => return None,
    })
}

/// Ce que le démon répond, ou pourquoi rien.
fn demander(socket: &Path) -> Result<demon::Reponses, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let rt = rt.map_err(|e| e.to_string())?;
    Ok(rt.block_on(demon::interroger(socket)))
}

/// `ruche doctor`
pub fn doctor(a: &DoctorArgs, socket: &Path) -> ExitCode {
    let m = Machine::ici();
    let (r, noyau) = std::thread::scope(|s| {
        let noyau = s.spawn(|| Noyau::lire(&m));
        let r = demander(socket);
        let noyau = noyau.join();
        (
            r,
            noyau.unwrap_or_else(|_| Err("lecture interrompue".into())),
        )
    });
    let r = match r {
        Ok(r) => r,
        Err(e) => {
            eprintln!("erreur : {e}");
            return ExitCode::from(3);
        }
    };
    let mut b = examiner(&m, &a.data, &r, &noyau);
    b.ranger(a.theme.as_deref().and_then(theme));

    let titre = titre();
    if let Some(p) = &a.rapport {
        let nu = Ecran {
            couleur: false,
            largeur: None,
        };
        let texte = affichage::masquer(&format!("{titre}\n\n{}", nu.rendre(&b, true)));
        // Jamais par-dessus un fichier existant.
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(p);
        if let Err(e) = f.and_then(|mut f| f.write_all(texte.as_bytes())) {
            eprintln!("erreur : {} : {e}", p.display());
            return ExitCode::from(3);
        }
        println!("✓ rapport écrit dans {}", p.display());
        println!(
            "  Domaines et adresses IP en sont retirés, pas les noms de vos services : relisez-le avant de l'envoyer."
        );
        return ExitCode::from(b.sortie(m.root));
    }
    montrer(&b, &titre, a.json, a.detail, m.root);
    ExitCode::from(b.sortie(m.root))
}

/// Écrit le bilan, pour un humain ou un script.
fn montrer(b: &Bilan, titre: &str, json: bool, detail: bool, root: bool) {
    let mut out = std::io::stdout();
    let texte = if json {
        serde_json::to_string_pretty(b).unwrap_or_default() + "\n"
    } else {
        let terminal = out.is_terminal();
        let sans = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let largeur = rustix::termios::tcgetwinsize(&out).ok();
        let e = Ecran {
            couleur: terminal && !sans,
            largeur: largeur.map(|w| w.ws_col.into()).filter(|w| *w >= 40),
        };
        let mut t = format!("{titre}\n\n{}", e.rendre(b, detail));
        if !root {
            t += "Lancé sans root, ce contrôle ne voit pas tout : `sudo ruche doctor`\n";
        }
        t
    };
    // Lecteur parti (`| head`) : rien à dire.
    let _ = out.write_all(texte.as_bytes());
}

fn titre() -> String {
    let hote = nix::unistd::gethostname().unwrap_or_default();
    format!(
        "Ruche {} sur {}",
        env!("CARGO_PKG_VERSION"),
        hote.to_string_lossy()
    )
}

/// `ruche test …`
pub fn essayer(a: &TestAction, socket: &Path) -> ExitCode {
    let m = Machine::ici();
    if !m.root {
        eprintln!("erreur : cet essai demande root : `sudo ruche test …`");
        return ExitCode::from(3);
    }
    let (complet, quand_meme, json, data) = match a {
        TestAction::Reseau { json } => return essayer_reseau(&m, socket, *json),
        TestAction::Disque {
            complet,
            quand_meme,
            json,
            data,
        } => (complet, quand_meme, json, data),
    };
    let anime = !json && std::io::stderr().is_terminal();
    match essai_disque::examiner(&m, data, *complet, *quand_meme, anime) {
        Err(e) => {
            eprintln!("essai refusé : {e}");
            eprintln!(
                "  = aide : `sudo ruche doctor disque` ; pour essayer malgré tout, `--quand-meme`"
            );
            ExitCode::from(3)
        }
        Ok(mut b) => {
            b.ranger(None);
            montrer(&b, &format!("Disque de {}", titre()), *json, true, m.root);
            if !json && !complet {
                println!("\nPour relire tout le disque : `sudo ruche test disque --complet`");
            }
            ExitCode::from(b.sortie(m.root))
        }
    }
}

fn essayer_reseau(m: &Machine, socket: &Path, json: bool) -> ExitCode {
    let r = match demander(socket) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("erreur : {e}");
            return ExitCode::from(3);
        }
    };
    let mut b = Bilan::default();
    essai_reseau::examiner(m, &r, &mut b);
    b.ranger(None);
    montrer(&b, &format!("Réseau de {}", titre()), json, true, m.root);
    ExitCode::from(b.sortie(m.root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cause_comes_first_and_exit_codes() {
        let mut b = Bilan::default();
        assert_eq!((b.sortie(true), b.sortie(false)), (0, 0));
        b.non_vu(Theme::Disque, "x");
        assert_eq!((b.sortie(true), b.sortie(false)), (0, 3));
        b.constats
            .push(Constat::new("W1602", Theme::Disque, "câble"));
        assert_eq!(b.sortie(false), 1);
        b.constats
            .push(Constat::new("R1620", Theme::Services, "web"));
        b.constats.push(Constat::new("R1601", Theme::Disque, "sdb"));
        b.ranger(None);
        let codes: Vec<_> = b.constats.iter().map(|c| c.code).collect();
        assert_eq!(codes, ["R1601", "R1620", "W1602"]);
        assert_eq!(b.sortie(true), 2);
        b.ranger(theme("services"));
        assert_eq!((b.constats.len(), b.non_vus.len()), (1, 0));
    }

    /// Chaque code que `doctor` peut afficher a sa section dans le guide.
    #[test]
    fn every_code_is_in_the_guide() {
        let guide = include_str!("../../../../docs/guide-sante.md");
        let source = [
            include_str!("disque.rs"),
            include_str!("demon.rs"),
            include_str!("essai_disque.rs"),
            include_str!("essai_reseau.rs"),
            include_str!("reseau.rs"),
            include_str!("systeme.rs"),
        ];
        let mut n = 0;
        for s in source {
            let s = s.split("#[cfg(test)]").next().unwrap_or("");
            for mot in s.split('"') {
                let code = mot.len() == 5
                    && mot.starts_with(['R', 'W'])
                    && mot[1..].bytes().all(|b| b.is_ascii_digit());
                if code {
                    assert!(guide.contains(mot), "{mot} manque dans docs/guide-sante.md");
                    n += 1;
                }
            }
            // Et les sections citées par les remèdes existent.
            for cite in s.split("{GUIDE}#").skip(1) {
                let ancre = cite.split(['"', ')']).next().unwrap_or("");
                let titres = guide.lines().filter(|l| l.starts_with("## "));
                let mut ancres = titres.map(|t| t[3..].to_lowercase().replace(' ', "-"));
                assert!(ancres.any(|a| a == ancre), "section {ancre}");
            }
        }
        assert!(n > 25, "{n}");
        // Un code ne veut dire qu'une chose.
        let mut decrits = std::collections::BTreeSet::new();
        for l in guide.lines().filter_map(|l| l.strip_prefix("- `")) {
            let code = l.split('`').next().unwrap_or("");
            assert!(decrits.insert(code), "{code} est décrit deux fois");
        }
    }
}
