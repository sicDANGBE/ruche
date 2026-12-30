//! Reprise estimée : combien de temps `ruche restaurer` mettrait, d'après ce qui a été
//! mesuré ici. Rien n'est deviné : sans mesure, ou trop loin d'elle, c'est « inconnue ».
//!
//! Une vraie restauration, celle d'un essai comprise, est chronométrée en entier. Pour des
//! fichiers jamais restaurés, l'essai de chaque semaine donne la vitesse de lecture.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Au-dessous, la durée vient surtout du démarrage : elle ne dit pas de débit.
const ASSEZ: u64 = 64 << 20;
const LONGTEMPS: f64 = 2.0;
/// De combien la copie peut dépasser ce qui a été mesuré, faute d'un débit : une
/// restauration entière, et une part de 3 % lue par un essai.
const PLUS_GRANDE: f64 = 2.0;
const PART: f64 = 100.0;

/// Ce qu'il a fallu pour lire ou rendre une copie.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) struct Mesuree {
    pub(super) octets: u64,
    pub(super) secondes: f64,
    /// Rendue pour de bon, et non une part seulement lue.
    pub(super) rendue: bool,
    /// Un export rechargé dans une base, et non des fichiers.
    #[serde(default)]
    base: bool,
}

impl Mesuree {
    pub(super) fn new(octets: u64, duree: Duration, rendue: bool) -> Self {
        Mesuree {
            octets,
            secondes: duree.as_secs_f64(),
            rendue,
            base: false,
        }
    }

    /// La même, pour un export rechargé dans une base.
    pub(super) fn base(self) -> Self {
        Mesuree { base: true, ..self }
    }

    /// Temps qu'il faudrait pour ces octets.
    fn pour(&self, octets: u64) -> Option<f64> {
        let fois = octets as f64 / self.octets.max(1) as f64;
        if self.octets >= ASSEZ && self.secondes >= LONGTEMPS {
            return Some(self.secondes * fois);
        }
        match self.rendue {
            // Une petite restauration ne descend pas sous le temps de démarrer.
            true => (fois <= PLUS_GRANDE).then(|| self.secondes * fois.max(1.0)),
            false => (fois <= PART).then_some(self.secondes * fois),
        }
    }
}

/// Ce qui a été mesuré d'un service.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Mesurees {
    /// Par disque.
    disques: BTreeMap<String, Mesuree>,
    /// De même, pour la suite d'une restauration en deux temps.
    suites: BTreeMap<String, Mesuree>,
    /// `demarrer_apres`, et la taille de ce qu'il demande.
    premiers: Option<(Vec<String>, u64)>,
}

// Des durées ne sont jamais « pas un nombre ».
impl Eq for Mesurees {}

impl Mesurees {
    /// Retient la dernière mesure. Une simple lecture ne remplace pas une restauration.
    pub(super) fn noter(&mut self, disque: &str, m: Mesuree) {
        let connue = self.disques.get(disque);
        if m.octets > 0 && (m.rendue || connue.is_none_or(|c| !c.rendue || c.base != m.base)) {
            self.disques.insert(disque.to_owned(), m);
        }
    }

    pub(super) fn noter_suite(&mut self, disque: &str, m: Mesuree) {
        if m.octets > 0 {
            self.suites.insert(disque.to_owned(), m);
        }
    }

    pub(super) fn noter_premiers(&mut self, dossiers: &[String], octets: u64) {
        self.premiers = (!dossiers.is_empty()).then(|| (dossiers.to_vec(), octets));
    }

    /// Temps pour rendre d'ici une copie de cette taille ; avec `demarrer_apres`, le temps
    /// avant que le service reparte, puis celui du reste.
    fn estimer(
        &self,
        disque: &str,
        octets: u64,
        demarrer_apres: &[String],
        base: bool,
    ) -> Option<(f64, Option<f64>)> {
        // Recharger une base ne va pas à la vitesse des fichiers, ni l'inverse.
        let m = self.disques.get(disque).filter(|m| m.base == base)?;
        if demarrer_apres.is_empty() {
            return Some((m.pour(octets)?, None));
        }
        let (dossiers, premiers) = self.premiers.as_ref()?;
        if dossiers != demarrer_apres {
            return None;
        }
        let premiers = octets.min(*premiers);
        let suite = self.suites.get(disque).unwrap_or(m);
        // Une part de la copie : aussi vite qu'elle, et jamais plus longtemps.
        let debut = m.pour(premiers)?;
        Some((debut, Some(suite.pour(octets - premiers)?)))
    }

    /// Pour `ruche sauvegarde` : `secondes`, absent si rien ne le dit ; et `suite`, avec le
    /// nom de ce qui vient d'abord. `base` : la copie est un export à recharger.
    pub(super) fn json(
        &self,
        disque: &str,
        octets: u64,
        demarrer_apres: &[String],
        base: bool,
    ) -> Value {
        let estimee = self.estimer(disque, octets, demarrer_apres, base);
        let arrondi = |s: f64| s.ceil().max(1.0) as u64;
        let premiers = match demarrer_apres {
            [seul] => seul.rsplit('/').next().unwrap_or(seul),
            _ => "premiers dossiers",
        };
        json!({
            "disque": disque,
            "secondes": estimee.map(|(s, _)| arrondi(s)),
            "suite": estimee.and_then(|(_, s)| s).map(arrondi),
            "premiers": estimee.and_then(|(_, s)| s).map(|_| premiers),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIO: u64 = 1 << 30;

    fn mesure(octets: u64, secondes: u64, rendue: bool) -> Mesuree {
        Mesuree::new(octets, Duration::from_secs(secondes), rendue)
    }

    #[test]
    fn estimate_uses_measured_speed() {
        let mut m = Mesurees::default();
        assert_eq!(
            m.json("pc", GIO, &[], false)["secondes"],
            Value::Null,
            "inconnue"
        );
        // Un essai a lu 1 Gio en 10 s.
        m.noter("pc", mesure(GIO, 10, false));
        assert_eq!(m.json("pc", 212 * GIO, &[], false)["secondes"], 2120);
        assert_eq!(m.json("usb", GIO, &[], false)["secondes"], Value::Null);
        // Une vraie restauration compte aussi l'écriture : elle l'emporte, et le reste.
        m.noter("pc", mesure(10 * GIO, 200, true));
        m.noter("pc", mesure(GIO, 10, false));
        assert_eq!(m.json("pc", 20 * GIO, &[], false)["secondes"], 400);
    }

    #[test]
    fn files_and_database_are_not_measured_alike() {
        let mut m = Mesurees::default();
        m.noter("pc", mesure(40 * GIO, 200, true));
        assert_eq!(m.json("pc", 2 * GIO, &[], true)["secondes"], Value::Null);
        m.noter("pc", mesure(2 * GIO, 300, true).base());
        assert_eq!(m.json("pc", 2 * GIO, &[], true)["secondes"], 300);
        assert_eq!(m.json("pc", 2 * GIO, &[], false)["secondes"], Value::Null);
        // De retour aux fichiers, une simple lecture suffit.
        m.noter("pc", mesure(GIO, 10, false));
        assert_eq!(m.json("pc", GIO, &[], false)["secondes"], 10);
    }

    #[test]
    fn small_measures_do_not_invent_a_speed() {
        let mut m = Mesurees::default();
        // Presque tout ce temps est celui du démarrage.
        m.noter("pc", mesure(1000, 20, true));
        assert_eq!(m.json("pc", 1000, &[], false)["secondes"], 20);
        assert_eq!(m.json("pc", 10, &[], false)["secondes"], 20);
        assert_eq!(m.json("pc", 212 * GIO, &[], false)["secondes"], Value::Null);
        m.noter("pc", mesure(0, 1, true));
        assert_eq!(
            m.json("pc", 1000, &[], false)["secondes"],
            20,
            "rien de rendu"
        );
    }

    #[test]
    fn early_start_gives_both_times() {
        let mut m = Mesurees::default();
        let tot = ["data/config".to_owned()];
        m.noter("pc", mesure(GIO, 10, false));
        assert_eq!(
            m.json("pc", 212 * GIO, &tot, false)["secondes"],
            Value::Null
        );
        m.noter_premiers(&tot, GIO / 2);
        let v = m.json("pc", 212 * GIO + GIO / 2, &tot, false);
        assert_eq!((&v["secondes"], &v["suite"]), (&json!(5), &json!(2120)));
        assert_eq!(v["premiers"], "config");
        // La suite a sa propre vitesse, une fois mesurée.
        m.noter_suite("pc", mesure(100 * GIO, 500, true));
        assert_eq!(m.json("pc", 100 * GIO + GIO / 2, &tot, false)["suite"], 500);
        // Un autre réglage : ce qu'il demande n'a pas été mesuré.
        let autre = ["data/reglages".to_owned()];
        assert_eq!(m.json("pc", GIO, &autre, false)["secondes"], Value::Null);
    }
}
