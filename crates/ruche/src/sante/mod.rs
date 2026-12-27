//! `ruche doctor` : ce qui ne va pas sur cette machine, la cause d'abord.
//!
//! La commande lit la machine elle-même et ne demande au démon que ce que lui
//! seul sait : elle sert surtout quand il ne répond plus.

mod disque;
pub mod machine;

use serde::Serialize;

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
}

impl Bilan {
    fn bien(&mut self, t: Theme, s: impl Into<String>) {
        self.bien.push((t, s.into()));
    }

    fn non_vu(&mut self, t: Theme, s: impl Into<String>) {
        self.non_vus.push((t, s.into()));
    }

    fn a(&self, code: &str) -> bool {
        self.constats.iter().any(|c| c.code == code)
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
