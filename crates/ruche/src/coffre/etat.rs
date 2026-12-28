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
}

/// Par service (`projet/service`), puis par disque.
type Table = BTreeMap<String, BTreeMap<String, Suivi>>;

/// Suivi des copies de cette machine.
#[derive(Debug)]
pub struct Suivis {
    local: std::sync::Arc<Local>,
    table: Mutex<Table>,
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
        Suivis {
            local,
            table: Mutex::new(table),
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
            let avant = disques.remove(disque).and_then(|s| s.bonne);
            let bonne = match &essai {
                Essai::Faite(c) if c.bonne() => Some(c.clone()),
                _ => avant,
            };
            disques.insert(disque.to_owned(), Suivi { essai, bonne });
        });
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
    #[cfg(test)]
    pub fn lire(&self) -> Table {
        self.table.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
