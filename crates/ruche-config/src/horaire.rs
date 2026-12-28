//! Quand lancer ce qui revient : tâches et sauvegardes.

use std::time::Duration;

use jiff::civil::{Date, Weekday};
use jiff::tz::{TimeZone, TimeZoneDatabase};
use jiff::{Timestamp, ToSpan};

/// Quand lancer, et jusqu'où attendre.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Horaire {
    /// Passages.
    pub quand: Quand,
    /// Retard admis après un arrêt ; zéro : pas de rattrapage.
    pub rattrapage: Duration,
    /// Temps au plus d'une exécution.
    pub duree_max: Duration,
}

/// Passages d'un [`Horaire`]. Les instants sont en secondes depuis 1970.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Quand {
    /// Une heure de la journée.
    Heure {
        /// 0 à 23.
        heure: u8,
        /// 0 à 59.
        minute: u8,
        /// Jours choisis ; vide : tous.
        jours: Vec<Jour>,
        /// Fuseau IANA.
        fuseau: String,
    },
    /// À intervalle régulier, compté depuis 1970.
    ToutesLes(Duration),
}

/// Jour de la semaine.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[allow(missing_docs)]
pub enum Jour {
    Lundi,
    Mardi,
    Mercredi,
    Jeudi,
    Vendredi,
    Samedi,
    Dimanche,
}

impl Jour {
    /// Tous, dans l'ordre.
    pub const ALL: [Jour; 7] = [
        Jour::Lundi,
        Jour::Mardi,
        Jour::Mercredi,
        Jour::Jeudi,
        Jour::Vendredi,
        Jour::Samedi,
        Jour::Dimanche,
    ];

    /// Nom TOML.
    pub fn as_str(self) -> &'static str {
        match self {
            Jour::Lundi => "lundi",
            Jour::Mardi => "mardi",
            Jour::Mercredi => "mercredi",
            Jour::Jeudi => "jeudi",
            Jour::Vendredi => "vendredi",
            Jour::Samedi => "samedi",
            Jour::Dimanche => "dimanche",
        }
    }

    /// Jour de ce nom TOML.
    pub fn parse(s: &str) -> Option<Jour> {
        Jour::ALL.into_iter().find(|j| j.as_str() == s)
    }

    fn est(self, w: Weekday) -> bool {
        self as i8 == w.to_monday_zero_offset()
    }
}

/// La base du binaire, jamais celle du système : deux machines ne donnent pas
/// des heures différentes au même fichier.
fn fuseau(nom: &str) -> Option<TimeZone> {
    TimeZoneDatabase::bundled().get(nom).ok()
}

/// Vrai si ce fuseau existe.
pub fn fuseau_connu(nom: &str) -> bool {
    fuseau(nom).is_some()
}

impl Quand {
    /// Premier passage après `t`.
    pub fn prochain(&self, t: i64) -> Option<i64> {
        match self {
            Quand::ToutesLes(p) => {
                let p = periode(*p)?;
                t.checked_sub(t.rem_euclid(p))?.checked_add(p)
            }
            // Une semaine, et la veille : un passage décalé peut passer minuit.
            Quand::Heure { .. } => self.autour(t, -1..=8).into_iter().find(|n| *n > t),
        }
    }

    /// Dernier passage après `vu`, jusqu'à `t` compris.
    pub fn dernier(&self, vu: i64, t: i64) -> Option<i64> {
        let n = match self {
            Quand::ToutesLes(p) => t.checked_sub(t.rem_euclid(periode(*p)?)),
            Quand::Heure { .. } => {
                let tous = self.autour(t, -8..=1).into_iter();
                tous.rev().find(|n| *n <= t)
            }
        };
        n.filter(|n| *n > vu)
    }

    /// Nombre de passages après `vu`, jusqu'à `t` compris ; 1000 au plus.
    pub fn combien(&self, vu: i64, t: i64) -> u32 {
        const MAX: usize = 1000;
        let suivants = std::iter::successors(Some(vu), |v| self.prochain(*v)).skip(1);
        let n = suivants.take_while(|n| *n <= t).take(MAX).count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Passages des jours `ecarts` autour de `t`, dans l'ordre.
    fn autour(&self, t: i64, ecarts: std::ops::RangeInclusive<i64>) -> Vec<i64> {
        let Quand::Heure {
            heure,
            minute,
            jours,
            fuseau: nom,
        } = self
        else {
            return vec![];
        };
        let (Some(tz), Ok(t)) = (fuseau(nom), Timestamp::from_second(t)) else {
            return vec![];
        };
        let jour: Date = t.to_zoned(tz.clone()).date();
        let voulu = |d: &Date| jours.is_empty() || jours.iter().any(|j| j.est(d.weekday()));
        ecarts
            .filter_map(|n| jour.checked_add(n.days()).ok())
            .filter(voulu)
            .filter_map(|d| {
                // Heure inexistante : une heure plus tard. Double : la première.
                let quand = d.at(
                    i8::try_from(*heure).ok()?,
                    i8::try_from(*minute).ok()?,
                    0,
                    0,
                );
                Some(
                    tz.to_ambiguous_zoned(quand)
                        .compatible()
                        .ok()?
                        .timestamp()
                        .as_second(),
                )
            })
            .collect()
    }
}

fn periode(p: Duration) -> Option<i64> {
    i64::try_from(p.as_secs()).ok().filter(|p| *p > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(t: &str) -> i64 {
        t.parse::<Timestamp>().unwrap().as_second()
    }

    fn a(heure: u8, minute: u8, jours: &[Jour]) -> Quand {
        Quand::Heure {
            heure,
            minute,
            jours: jours.to_vec(),
            fuseau: "Europe/Paris".into(),
        }
    }

    /// Tous les passages après `de`, jusqu'à `fin` compris.
    fn tous(q: &Quand, de: &str, fin: &str) -> Vec<String> {
        let (mut t, fin) = (s(de), s(fin));
        let mut out = vec![];
        while let Some(n) = q.prochain(t).filter(|n| *n <= fin) {
            assert_eq!(q.dernier(t, n), Some(n), "les deux sens s'accordent");
            assert_eq!(q.dernier(t, n - 1), None);
            out.push(Timestamp::from_second(n).unwrap().to_string());
            t = n;
        }
        out
    }

    #[test]
    fn each_day_has_one_run_when_the_clock_changes() {
        // Le 28 mars 2027, 02:30 n'existe pas à Paris.
        assert_eq!(
            tous(
                &a(2, 30, &[]),
                "2027-03-27T00:00:00Z",
                "2027-03-30T00:00:00Z"
            ),
            [
                "2027-03-27T01:30:00Z",
                "2027-03-28T01:30:00Z",
                "2027-03-29T00:30:00Z"
            ]
        );
        // Le 31 octobre 2027, 02:30 existe deux fois.
        assert_eq!(
            tous(
                &a(2, 30, &[]),
                "2027-10-30T00:00:00Z",
                "2027-11-02T00:00:00Z"
            ),
            [
                "2027-10-30T00:30:00Z",
                "2027-10-31T00:30:00Z",
                "2027-11-01T01:30:00Z"
            ]
        );
    }

    #[test]
    fn only_the_chosen_days_are_kept() {
        // Le 28 décembre 2026 est un lundi.
        assert_eq!(
            tous(
                &a(3, 0, &[Jour::Lundi, Jour::Jeudi]),
                "2026-12-28T02:00:00Z",
                "2027-01-07T02:00:00Z"
            ),
            [
                "2026-12-31T02:00:00Z",
                "2027-01-04T02:00:00Z",
                "2027-01-07T02:00:00Z"
            ]
        );
    }

    #[test]
    fn a_long_stop_gives_only_the_latest_run() {
        let q = a(3, 0, &[]);
        let dernier = q.dernier(s("2026-01-01T00:00:00Z"), s("2026-12-28T12:00:00Z"));
        assert_eq!(dernier, Some(s("2026-12-28T02:00:00Z")));
        let q = Quand::ToutesLes(Duration::from_secs(900));
        let dernier = q.dernier(s("2026-01-01T00:00:00Z"), s("2026-12-28T12:14:59Z"));
        assert_eq!(dernier, Some(s("2026-12-28T12:00:00Z")));
    }

    #[test]
    fn a_period_falls_on_round_times() {
        assert_eq!(
            tous(
                &Quand::ToutesLes(Duration::from_secs(900)),
                "2026-12-28T12:07:00Z",
                "2026-12-28T12:45:00Z"
            ),
            [
                "2026-12-28T12:15:00Z",
                "2026-12-28T12:30:00Z",
                "2026-12-28T12:45:00Z"
            ]
        );
    }

    #[test]
    fn a_time_zone_is_known_without_the_system_files() {
        assert!(fuseau_connu("Europe/Paris"));
        assert!(fuseau_connu("UTC"));
        assert!(!fuseau_connu("Europe/Pari"));
        assert!(!fuseau_connu(""));
    }
}
