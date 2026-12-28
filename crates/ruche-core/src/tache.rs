//! Ce qu'ont donné les exécutions d'une tâche. Instants en secondes depuis
//! 1970.

use serde::{Deserialize, Serialize};

/// Fin d'une exécution, ou pourquoi elle n'a pas eu lieu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    /// Code 0.
    Reussie,
    /// Autre code ; `None` : tuée, par exemple faute de mémoire.
    Echec {
        /// Code de sortie.
        code: Option<i32>,
    },
    /// Arrêtée à `duree_max`.
    TropLongue,
    /// Arrêtée par `ruche stop`.
    Arretee,
    /// Coupée avec la machine.
    Interrompue,
    /// N'a pas pu démarrer.
    NonLancee {
        /// Pourquoi.
        raison: String,
    },
    /// La précédente tournait encore.
    Sautee,
    /// Machine éteinte ou Ruche verrouillé à l'heure dite, trop longtemps.
    Manquee,
}

/// Une exécution finie, ou des passages sans exécution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resultat {
    /// Heure prévue ; `None` : demandée à la main.
    pub prevu: Option<i64>,
    /// Lancement.
    pub debut: i64,
    /// Fin.
    pub fin: i64,
    /// Ce que cela a donné.
    pub issue: Issue,
    /// Passages comptés par cette ligne : ceux sautés ou manqués de suite.
    pub fois: u32,
}

/// Exécution en cours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnCours {
    /// Instance.
    pub instance: String,
    /// Lancement.
    pub debut: i64,
}

/// Une tâche, vue de la machine qui la lance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EtatTache {
    /// Exécution en cours.
    pub en_cours: Option<EnCours>,
    /// Prochain départ ; `None` : suspendue.
    pub prochain: Option<i64>,
    /// Derniers résultats, le plus récent d'abord.
    pub resultats: Vec<Resultat>,
    /// Ce qui retient un départ dont l'heure est passée.
    pub message: Option<String>,
}
