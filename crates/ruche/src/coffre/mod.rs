//! Sauvegardes : clé, processus de copie, copie des services et de l'état.

pub mod cle;
mod etat;
pub mod hote;
pub mod machine;
pub mod mesure;
pub mod processus;
pub mod service;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

/// Pourquoi une copie n'a pas été faite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echec {
    /// Code `R17xx`.
    pub code: String,
    /// En clair, sans secret ni donnée.
    pub texte: String,
}

impl Echec {
    /// Une cause et son code.
    pub fn new(code: &str, texte: impl Into<String>) -> Self {
        Echec {
            code: code.into(),
            texte: texte.into(),
        }
    }

    /// Quoi faire.
    pub fn aide(&self) -> &'static str {
        match self.code.as_str() {
            "R1400" => "déverrouillez avec `ruche unlock` (2 parts sur 3), puis relancez",
            "R1703" => {
                "branchez et montez le bon disque ; si vous l'avez remplacé : `ruche disque accepter <nom>`"
            }
            "R1713" => {
                "une restauration a déjà repris ces copies ailleurs : n'y écrivez plus depuis cette machine"
            }
            "R1720" => "vérifiez que le disque est branché et monté, puis relancez",
            "R1721" => {
                "montez-y le disque ; si ce dossier est bien l'endroit voulu : `ruche disque accepter <nom>`"
            }
            "R1722" => {
                "rien n'a été gardé de cette copie ; essayez la commande d'export dans le service, et voyez `ruche logs`"
            }
            "R1723" => "les copies précédentes restent lisibles ; corrigez la cause et relancez",
            "R1724" => "voyez `ruche explain service` pour `[sauvegarde]`, et `ruche get disque`",
            _ => "relancez : `ruche sauvegarde lancer`",
        }
    }
}

impl std::fmt::Display for Echec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} : {}", self.code, self.texte)
    }
}
