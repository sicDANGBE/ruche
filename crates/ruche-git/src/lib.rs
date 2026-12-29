//! Lecture d'un dépôt Git : dernier commit d'une branche, ce qu'il contient, qui
//! l'a signé, et s'il suit celui qui est en service.
//!
//! Tout se passe dans un processus à part, sans droits, lancé pour chaque
//! lecture ([`programme`]) : ce que répond un serveur n'est jamais lu par Ruche.
#![forbid(unsafe_code)]

mod enclos;
mod https;
mod lecture;
mod signature;

use std::path::PathBuf;

use ruche_core::CleSsh;
use serde::{Deserialize, Serialize};

pub use enclos::programme;
pub use lecture::lire;
pub use signature::Signature;

/// Ce qu'il faut lire.
#[derive(Clone, Serialize, Deserialize)]
pub struct Demande {
    /// Adresse HTTPS.
    pub url: String,
    /// Branche.
    pub branche: String,
    /// Dossier des objets ; vide : tout le dépôt.
    pub dossier: String,
    /// `jeton` ou `utilisateur:jeton`.
    pub acces: Option<String>,
    /// Clés acceptées.
    pub signatures: Vec<CleSsh>,
    /// Commit déjà lu : s'il est toujours le dernier, rien de plus n'est lu.
    pub connu: Option<String>,
    /// Commit en service.
    pub base: Option<String>,
    /// Dossier vide où travailler.
    pub travail: PathBuf,
}

impl std::fmt::Debug for Demande {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Demande({} {})", self.url, self.branche)
    }
}

/// Réponse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lecture {
    /// Le commit connu est toujours le dernier.
    Inchange,
    /// Un autre commit.
    Neuf(Box<Contenu>),
}

/// Un commit et ses fichiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contenu {
    /// Numéro.
    pub commit: String,
    /// Première ligne du message.
    pub titre: String,
    /// Nom que l'auteur s'est donné.
    pub auteur: String,
    /// Date, en secondes Unix.
    pub date: i64,
    /// Signature.
    pub signature: Signature,
    /// Il descend du commit en service, ou rien n'est encore en service.
    pub suit: bool,
    /// Fichiers `*.toml`, prêts à envoyer, ou ce qui empêche de les lire.
    pub fichiers: Result<Vec<Fichier>, String>,
}

/// Un fichier d'objet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fichier {
    /// Chemin dans le dépôt.
    pub nom: String,
    /// Contenu, fichiers `depuis` compris.
    pub texte: String,
}
