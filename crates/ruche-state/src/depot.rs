//! Dépôts Git suivis : ce que Ruche en a vu, appliqué et accepté.
//!
//! Des blobs à part de la déclaration : redéclarer un dépôt ne les efface pas,
//! le supprimer, si.

use ruche_core::Name;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::store::{Command, Store};

/// Commit en service, écrit avec ses objets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applique {
    /// Son numéro.
    pub commit: String,
    /// Première ligne de son message.
    pub titre: String,
    /// Clé qui l'a signé, ou personne qui l'a accepté.
    pub par: String,
    /// Quand, en secondes Unix.
    pub le: u64,
    /// Déclaration avec laquelle il a été lu : si elle change, il est relu.
    pub source: String,
}

/// Où en est le suivi.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Etat {
    /// Le dernier commit est en service.
    AJour,
    /// Il attend un accord.
    Attente,
    /// Il est refusé.
    Echec,
    /// Le dépôt n'a pas pu être lu.
    Injoignable,
}

/// Dernier commit vu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vu {
    /// Son numéro.
    pub commit: String,
    /// Première ligne de son message.
    pub titre: String,
    /// Nom écrit par l'auteur : il n'est prouvé que par la signature.
    pub auteur: String,
    /// Sa date, en secondes Unix.
    pub date: i64,
}

/// Ce que le maître a vu en dernier ; écrit seulement quand cela change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suivi {
    /// État.
    pub etat: Etat,
    /// Dernier commit vu.
    pub vu: Option<Vu>,
    /// Pourquoi il attend, est refusé ou n'est pas lu.
    pub raison: Option<String>,
    /// Ce qu'un commit en attente changerait : signe et objet. S'il est en
    /// service, ce que Ruche a remis comme lui en dernier.
    #[serde(default)]
    pub objets: Vec<String>,
    /// Quand ces objets ont été remis comme dans le commit, en secondes Unix.
    #[serde(default)]
    pub corrige: Option<u64>,
    /// Objets que le dépôt n'a plus, laissés en place.
    #[serde(default)]
    pub en_trop: Vec<String>,
}

/// Suivi suspendu par une personne : rien n'est appliqué ni corrigé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// Qui.
    pub par: String,
    /// Depuis quand, en secondes Unix.
    pub le: u64,
}

/// Commit accepté par une personne.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepte {
    /// Son numéro.
    pub commit: String,
    /// Qui.
    pub par: String,
}

const APPLIQUE: &str = "applique";
const SUIVI: &str = "suivi";
const ACCEPTE: &str = "accepte";
const PAUSE: &str = "pause";

/// Début de ce qui est à ce dépôt. Tout part avec lui, même ce qu'une version
/// plus récente y a écrit : deux machines n'en gardent pas un état différent.
pub(crate) fn prefixe(nom: &Name) -> String {
    format!("depot/{nom}/")
}

fn blob(nom: &Name, quoi: &str) -> String {
    prefixe(nom) + quoi
}

fn lire<T: DeserializeOwned>(s: &Store, nom: &Name, quoi: &str) -> Option<T> {
    serde_json::from_slice(s.blob(&blob(nom, quoi))?).ok()
}

/// Commit en service.
pub fn applique(s: &Store, nom: &Name) -> Option<Applique> {
    lire(s, nom, APPLIQUE)
}

/// Où en est le suivi.
pub fn suivi(s: &Store, nom: &Name) -> Option<Suivi> {
    lire(s, nom, SUIVI)
}

/// Dernier commit accepté.
pub fn accepte(s: &Store, nom: &Name) -> Option<Accepte> {
    lire(s, nom, ACCEPTE)
}

/// Suivi suspendu.
pub fn pause(s: &Store, nom: &Name) -> Option<Pause> {
    lire(s, nom, PAUSE)
}

/// Suspend le suivi, ou le reprend.
pub fn suspendre(nom: &Name, p: Option<&Pause>) -> Command {
    Command::PutBlob {
        key: blob(nom, PAUSE),
        value: p.map_or(vec![], |p| serde_json::to_vec(p).unwrap_or_default()),
    }
}

/// Ce qui note le commit en service, à écrire avec ses objets. L'accord donné
/// est consommé : revenir plus tard à ce commit en demandera un autre.
pub fn noter_applique(nom: &Name, a: &Applique) -> [(String, Vec<u8>); 2] {
    let v = serde_json::to_vec(a).unwrap_or_default();
    [(blob(nom, APPLIQUE), v), (blob(nom, ACCEPTE), vec![])]
}

impl Suivi {
    /// Écriture.
    pub fn ecriture(&self, nom: &Name) -> Command {
        Command::PutBlob {
            key: blob(nom, SUIVI),
            value: serde_json::to_vec(self).unwrap_or_default(),
        }
    }
}

impl Accepte {
    /// Écriture.
    pub fn ecriture(&self, nom: &Name) -> Command {
        Command::PutBlob {
            key: blob(nom, ACCEPTE),
            value: serde_json::to_vec(self).unwrap_or_default(),
        }
    }
}
