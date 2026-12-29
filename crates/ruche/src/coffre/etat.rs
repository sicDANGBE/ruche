//! Ce que chaque copie a donné, par service et par disque.
//!
//! Gardé dans l'état propre à cette machine, et pas dans l'état commun : ce sont
//! ses disques, l'écrire ne doit pas dépendre des autres machines, et un
//! cluster n'a pas à se mettre d'accord à chaque étape d'une copie.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use ruche_coffre::Instantane;
use ruche_state::Local;
use serde::{Deserialize, Serialize};

use super::Echec;

/// Clé dans l'état local.
const CLE: &str = "coffre/copies";
/// Alertes gardées par copie, et leur longueur.
const ALERTES: usize = 20;
const LONGUEUR: usize = 300;
/// Place libre des disques après chaque jour de copies, dans l'état local.
const PLACES: &str = "coffre/remplissage";
/// Jours gardés, et temps entre deux.
const JOURS: usize = 14;
const JOUR: u64 = 24 * 3600;
const RELEVE: u64 = 20 * 3600;
/// En dessous, une suite de relevés ne montre rien.
const RELEVES: usize = 5;
/// Un disque plein plus tard que cela ne se dit pas : la corbeille se videra d'ici là.
const BIENTOT: f64 = 14.0;
/// Une fois dit, il l'est jusqu'à ce que ce soit nettement plus loin.
const LOIN: f64 = 21.0;
/// Part des écarts que la droite doit expliquer pour qu'une tendance soit nette.
const NETTE: f64 = 0.9;

/// Une copie écrite. Aucun nom de fichier : ils peuvent être privés.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compte {
    /// Instantané, dans le dépôt.
    pub instantane: String,
    /// Heure de son début, en secondes Unix.
    pub date: u64,
    /// Taille des données copiées.
    pub octets: u64,
    /// Octets ajoutés au disque.
    pub nouveaux: u64,
    /// Vrai si rien ne manque.
    pub complet: bool,
    /// Fichiers et dossiers qui manquent.
    pub manquants: u64,
    /// Fichiers modifiés ou effacés pendant leur copie.
    #[serde(default)]
    pub changes: u64,
    /// Ce qui n'allait pas.
    pub alertes: Vec<String>,
}

impl Compte {
    fn de(i: &Instantane) -> Self {
        let court = |a: &String| a.chars().take(LONGUEUR).collect();
        Compte {
            instantane: i.id.to_string(),
            date: secondes(i.date),
            octets: i.octets,
            nouveaux: i.nouveaux,
            complet: i.complet,
            manquants: i.non_copies_total,
            changes: i.changes,
            alertes: i.alertes.iter().take(ALERTES).map(court).collect(),
        }
    }

    fn bonne(&self) -> bool {
        self.complet && self.alertes.is_empty()
    }
}

/// Où en est le dernier essai.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Essai {
    /// Commencé à cette heure.
    EnCours(u64),
    /// Copie écrite, complète ou non.
    Faite(Compte),
    /// Rien n'a été écrit : heure, et raison, sans son détail.
    Manquee(u64, Echec),
}

/// Copies d'un service sur un disque.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suivi {
    /// Dernier essai.
    pub essai: Essai,
    /// Dernière copie sans rien qui manque, ni alerte.
    pub bonne: Option<Compte>,
    /// Passages prévus de suite sans une telle copie, et l'heure du premier, fini ou coupé.
    /// Un nouvel essai du même passage ne compte pas.
    #[serde(default)]
    pub manques: u32,
    #[serde(default)]
    pub depuis: u64,
    /// Passages coupés en route par un arrêt, depuis la dernière bonne.
    #[serde(default)]
    pub coupures: u32,
    /// Ce qui a fait manquer la dernière. Reste pendant qu'une autre est essayée.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echec: Option<Echec>,
}

impl Suivi {
    fn neuf(essai: Essai) -> Self {
        Suivi {
            essai,
            bonne: None,
            manques: 0,
            depuis: 0,
            coupures: 0,
            echec: None,
        }
    }

    /// Pourquoi la dernière copie n'a pas été faite, si elle ne l'a pas été.
    pub fn ratee(&self) -> Option<&Echec> {
        match &self.essai {
            Essai::Manquee(_, e) => Some(e),
            _ => None,
        }
    }
}

/// Place libre d'un disque, relevée une fois par jour de copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remplissage {
    /// Taille du disque : si elle change, c'en est un autre.
    total: u64,
    /// Heure en secondes Unix, et octets libres.
    releves: Vec<(u64, u64)>,
    /// Il a été dit bientôt plein.
    #[serde(default)]
    dit: bool,
}

impl Remplissage {
    fn relever(&mut self, quand: u64, (libre, total): (u64, u64)) {
        // L'heure a reculé : les relevés d'avant ne se comparent plus.
        let autre = self.releves.last().is_some_and(|(d, _)| *d > quand);
        if self.total != total || autre {
            *self = Remplissage {
                total,
                ..Remplissage::default()
            };
        }
        if self.releves.last().is_none_or(|(d, _)| quand - d >= RELEVE) {
            self.releves.push((quand, libre));
            let trop = self.releves.len().saturating_sub(JOURS);
            self.releves.drain(..trop);
            self.dit = match (self.dit, self.estimer()) {
                (_, None) => false,
                (false, Some((reste, nette))) => nette && reste <= BIENTOT,
                (true, Some((reste, _))) => reste <= LOIN,
            };
        }
    }

    /// Jours avant qu'il soit plein, si les relevés l'ont montré nettement.
    pub fn plein_dans(&self) -> Option<u64> {
        let (reste, _) = self.estimer().filter(|_| self.dit)?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(reste as u64)
    }

    /// Jours qui restent si la place baisse, et si la baisse est régulière.
    #[allow(clippy::cast_precision_loss)]
    fn estimer(&self) -> Option<(f64, bool)> {
        let (debut, _) = *self.releves.first()?;
        let (_, libre) = *self.releves.last()?;
        if self.releves.len() < RELEVES {
            return None;
        }
        let jour = |t: u64| (t - debut) as f64 / JOUR as f64;
        let points: Vec<(f64, f64)> = (self.releves.iter())
            .map(|(t, l)| (jour(*t), *l as f64))
            .collect();
        let n = points.len() as f64;
        let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
        let my = points.iter().map(|p| p.1).sum::<f64>() / n;
        let somme = |f: &dyn Fn(f64, f64) -> f64| -> f64 {
            points.iter().map(|(x, y)| f(x - mx, y - my)).sum()
        };
        let (xx, xy, yy) = (
            somme(&|x, _| x * x),
            somme(&|x, y| x * y),
            somme(&|_, y| y * y),
        );
        if xy >= 0.0 || xx == 0.0 {
            return None;
        }
        Some((libre as f64 / (-xy / xx), xy * xy >= NETTE * xx * yy))
    }
}

/// Par service (`projet/service`), puis par disque.
pub type Table = BTreeMap<String, BTreeMap<String, Suivi>>;

/// Suivi des copies de cette machine.
#[derive(Debug)]
pub struct Suivis {
    local: std::sync::Arc<Local>,
    table: Mutex<Table>,
    places: Mutex<BTreeMap<String, Remplissage>>,
}

pub fn secondes(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Copie qu'un arrêt a coupée.
pub fn interrompue() -> Echec {
    Echec::new(
        "R1725",
        "copie interrompue : Ruche s'est arrêté, ou le service a été supprimé",
    )
}

impl Suivis {
    /// Relit ce qui est gardé. Une copie encore en cours a été coupée.
    pub fn ouvrir(local: std::sync::Arc<Local>) -> Self {
        let lu = local.lire(CLE).and_then(|b| match b {
            Some(b) => Ok(serde_json::from_slice(&b)?),
            None => Ok(Table::default()),
        });
        let mut table = lu.unwrap_or_else(|e| {
            ruche_journal::error!("suivi des copies illisible, il repart de zéro : {e}");
            Table::default()
        });
        for s in table.values_mut().flat_map(BTreeMap::values_mut) {
            if let Essai::EnCours(quand) = s.essai {
                s.essai = Essai::Manquee(quand, interrompue());
            }
        }
        // Perdus, ils se refont en quelques jours.
        let places = local.lire(PLACES).ok().flatten();
        let places = places.and_then(|b| serde_json::from_slice(&b).ok());
        Suivis {
            local,
            table: Mutex::new(table),
            places: Mutex::new(places.unwrap_or_default()),
        }
    }

    /// Une copie commence.
    pub fn commence(&self, service: &str, disque: &str) {
        self.noter(service, disque, Essai::EnCours(secondes(SystemTime::now())));
    }

    /// Elle a fini.
    pub fn finit(&self, service: &str, disque: &str, r: &Result<Instantane, Echec>) {
        let essai = match r {
            Ok(i) => Essai::Faite(Compte::de(i)),
            Err(e) => Essai::Manquee(secondes(SystemTime::now()), e.sans_detail()),
        };
        self.noter(service, disque, essai);
    }

    fn noter(&self, service: &str, disque: &str, essai: Essai) {
        self.changer(|t| {
            let disques = t.entry(service.to_owned()).or_default();
            let avant = disques.remove(disque);
            let echec = match &essai {
                Essai::Manquee(_, e) => Some(e.clone()),
                Essai::Faite(_) => None,
                Essai::EnCours(_) => avant.as_ref().and_then(|s| s.echec.clone()),
            };
            let suivi = match (&essai, avant) {
                (Essai::Faite(c), _) if c.bonne() => Suivi {
                    bonne: Some(c.clone()),
                    ..Suivi::neuf(essai)
                },
                (_, Some(s)) => Suivi { essai, echec, ..s },
                (_, None) => Suivi {
                    echec,
                    ..Suivi::neuf(essai)
                },
            };
            disques.insert(disque.to_owned(), suivi);
        });
    }

    /// Un passage prévu est fini, à cette heure : il compte s'il n'a pas donné une copie
    /// complète.
    pub fn passage(&self, service: &str, disque: &str, quand: u64) {
        self.changer(|t| {
            let suivi = t.get_mut(service).and_then(|d| d.get_mut(disque));
            let bon = |s: &Suivi| matches!(&s.essai, Essai::Faite(c) if c.bonne());
            if let Some(s) = suivi.filter(|s| !bon(s)) {
                if s.depuis == 0 {
                    s.depuis = quand;
                }
                s.manques = s.manques.saturating_add(1);
            }
        });
    }

    /// Un passage prévu, commencé à cette heure, a été coupé avant d'avoir fini celle-ci.
    pub fn coupee(&self, service: &str, disque: &str, quand: u64) {
        self.changer(|t| {
            let disques = t.entry(service.to_owned()).or_default();
            let neuf = || Suivi::neuf(Essai::Manquee(quand, interrompue()));
            let s = disques.entry(disque.to_owned()).or_insert_with(neuf);
            if s.depuis == 0 {
                s.depuis = quand;
            }
            s.coupures = s.coupures.saturating_add(1);
            s.echec = Some(interrompue());
        });
    }

    /// Pourquoi la dernière copie de ce service sur ce disque a manqué, si elle a manqué.
    pub fn ratee(&self, service: &str, disque: &str) -> Option<Echec> {
        let t = self.table.lock().unwrap_or_else(|e| e.into_inner());
        t.get(service)?.get(disque)?.ratee().cloned()
    }

    /// Vrai si la dernière copie de ce service sur ce disque a été écrite.
    pub fn faite(&self, service: &str, disque: &str) -> bool {
        let t = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let suivi = t.get(service).and_then(|d| d.get(disque));
        suivi.is_some_and(|s| matches!(s.essai, Essai::Faite(_)))
    }

    /// Note la place libre de ce disque, et sa taille.
    pub fn relever(&self, disque: &str, quand: u64, place: (u64, u64)) {
        let mut p = self.places.lock().unwrap_or_else(|e| e.into_inner());
        let sien = p.entry(disque.to_owned()).or_default();
        let avant = sien.clone();
        sien.relever(quand, place);
        if *sien == avant {
            return;
        }
        let octets = serde_json::to_vec(&*p).expect("sérialisation sans échec");
        if let Err(e) = self.local.ecrire(PLACES, &octets) {
            ruche_journal::error!("place des disques non enregistrée : {e}");
        }
    }

    /// Jours avant que ce disque soit plein, si c'est net et bientôt.
    pub fn plein_dans(&self, disque: &str) -> Option<u64> {
        let p = self.places.lock().unwrap_or_else(|e| e.into_inner());
        p.get(disque)?.plein_dans()
    }

    /// Oublie les services qui n'existent plus.
    pub fn garder(&self, existe: impl Fn(&str) -> bool) {
        self.changer(|t| t.retain(|s, _| existe(s)));
    }

    fn changer(&self, f: impl FnOnce(&mut Table)) {
        let mut t = self.table.lock().unwrap_or_else(|e| e.into_inner());
        let avant = t.clone();
        f(&mut t);
        if *t == avant {
            return;
        }
        let octets = serde_json::to_vec(&*t).expect("sérialisation sans échec");
        if let Err(e) = self.local.ecrire(CLE, &octets) {
            ruche_journal::error!("suivi des copies non enregistré : {e}");
        }
    }

    /// Tout le suivi.
    pub fn lire(&self) -> Table {
        self.table.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIO: u64 = 1 << 30;

    /// Place libre, un jour après l'autre, en Gio.
    fn jours(libres: &[u64]) -> Remplissage {
        let mut r = Remplissage::default();
        for (j, l) in (0..).zip(libres) {
            r.relever(1_800_000_000 + j * JOUR, (l * GIO, 1000 * GIO));
        }
        r
    }

    #[test]
    fn disk_full_in_n_days() {
        assert_eq!(jours(&[100, 90, 80, 70, 60, 50]).plein_dans(), Some(5));
        assert_eq!(jours(&[100, 91, 79, 71, 60, 49]).plein_dans(), Some(4));
        // Trop peu de jours, trop loin, sans tendance, ou place rendue.
        assert_eq!(jours(&[100, 90, 80, 70]).plein_dans(), None);
        assert_eq!(jours(&[900, 890, 880, 870, 860, 850]).plein_dans(), None);
        assert_eq!(jours(&[60, 60, 60, 60, 60, 60]).plein_dans(), None);
        assert_eq!(jours(&[60, 20, 70, 15, 60, 10]).plein_dans(), None);
        assert_eq!(jours(&[10, 20, 30, 40, 50, 60]).plein_dans(), None);
        // Un gros ajout, une fois, n'est pas une tendance.
        assert_eq!(jours(&[100, 100, 100, 100, 100, 40]).plein_dans(), None);
        // Un autre disque sous le même nom : tout repart.
        let mut r = jours(&[100, 90, 80, 70, 60, 50]);
        r.relever(1_800_000_000 + 6 * JOUR, (40 * GIO, 500 * GIO));
        assert_eq!(r.plein_dans(), None);
        // Dix services dans la même nuit : un relevé.
        let mut r = Remplissage::default();
        (0..10).for_each(|i| r.relever(1_800_000_000 + i, ((100 - i) * GIO, 1000 * GIO)));
        assert_eq!(r.releves.len(), 1);
    }

    /// Autour de 14 jours, il ne va pas et vient d'un jour à l'autre.
    #[test]
    fn full_disk_warning_does_not_flicker() {
        let mut r = Remplissage::default();
        let mut jour = 0;
        let mut releve = |libre: u64| {
            r.relever(1_800_000_000 + jour * JOUR, (libre * GIO, 5000 * GIO));
            jour += 1;
            r.plein_dans()
        };
        let mut vus = vec![];
        for libre in [205, 195, 185, 175, 165, 155, 145, 135] {
            vus.push(releve(libre));
        }
        assert_eq!(vus[..6], [None; 6]);
        assert_eq!(vus[7], Some(13));
        // La baisse ralentit un peu : 15 jours, puis 17.
        for libre in [131, 129] {
            assert!(releve(libre).is_some(), "{libre}");
        }
        // On a fait de la place.
        assert_eq!(releve(900), None);
        assert_eq!(releve(890), None);
    }
}
