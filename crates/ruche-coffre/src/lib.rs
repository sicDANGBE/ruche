//! ruche-coffre : écrit et relit des dépôts de sauvegarde au format restic,
//! version 2. Le programme `restic` lit ce que ce crate écrit, et l'inverse.
//!
//! Tout est chiffré avant d'atteindre le support, qui ne voit que des tailles
//! et des dates. Le format est décrit par restic dans son document « Design ».
//! Ce crate ne sait rien de Ruche.
#![forbid(unsafe_code)]

mod arbre;
mod carte;
mod chiffre;
mod cible;
mod corbeille;
mod decoupe;
mod depot;
pub mod distant;
mod echantillon;
mod ecrire;
mod fichier;
mod index;
mod instantane;
mod lecteur;
mod lire;
mod menage;
mod paquet;
mod polynome;
mod recevoir;
mod relecture;
pub mod s3;
mod soin;
mod source;
mod support;
mod verrou;

use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};

pub use corbeille::Calendrier;
pub use depot::Depot;
pub use distant::Distant;
pub use echantillon::Preleve;
pub use ecrire::{Choix, Copie, Origine};
pub use instantane::{Copies, Instantane, NonCopie};
pub use lire::{Debut, Progres, Rendu};
pub use menage::{Abime, Bilan, Bornes, Regle, Retire, Retreci, Tri};
pub use recevoir::{
    DE_COTE, Depositaire, Droit, Horloge, Pas, Recu, Regles, Vue, mettre_de_cote, occupe, retenir,
};
pub use relecture::{NUITS, Relu, Ronde, lire_relus, noter_relus, relire, repond_encore, sonder};
pub use soin::{Chercheur, Lieu, Manque, Soin, paquets};
pub use support::{Avance, Dossier, Support};
pub use verrou::Jeton;

/// Plus gros morceau de fichier : 8 Mio, comme la découpe de restic.
pub const MAX_MORCEAU: usize = 8 << 20;
/// Plus gros arbre : 64 Mio. Un dossier n'est pas découpé, son arbre grandit
/// donc avec le nombre de ses fichiers.
pub const MAX_ARBRE: usize = 64 << 20;

/// Erreur d'un dépôt de sauvegarde.
#[derive(Debug, thiserror::Error)]
pub enum CoffreError {
    /// Le support a refusé de lire ou d'écrire.
    #[error("{fichier} : {cause}")]
    Support {
        /// Fichier ou dossier du dépôt.
        fichier: String,
        /// Cause.
        #[source]
        cause: io::Error,
    },
    /// Contenu qui ne correspond pas à son sceau ou à son nom.
    #[error("{0} : contenu abîmé ou modifié, rien n'en a été tiré")]
    Altere(String),
    /// Un dépôt sans mot de passe serait lisible par tous.
    #[error("mot de passe vide : en donner un pour créer le dépôt")]
    MotDePasseVide,
    /// Aucune clé du dépôt ne s'ouvre avec ce mot de passe.
    #[error("mot de passe refusé par ce dépôt")]
    MotDePasse,
    /// Rien à ouvrir ici.
    #[error("aucun dépôt ici : le fichier `config` manque")]
    Absent,
    /// On ne crée pas un dépôt par-dessus un autre.
    #[error("il y a déjà un dépôt ici : l'ouvrir, ou choisir un dossier vide")]
    DejaLa,
    /// Version du format que ce crate ne sait pas lire.
    #[error("dépôt au format restic {0} : seul le format 2 est accepté")]
    Version(u32),
    /// Un autre programme s'est réservé le dépôt.
    #[error(
        "dépôt réservé par {par} depuis {depuis} : attendre sa fin et recommencer ; si ce programme ne tourne plus, `restic unlock --remove-all`"
    )]
    Verrouille {
        /// Machine et processus qui tiennent le verrou.
        par: String,
        /// Date du verrou, telle qu'écrite.
        depuis: String,
    },
    /// Le ménage veut le dépôt pour lui seul, et quelqu'un s'en sert.
    #[error("une copie ou une lecture de ce dépôt est en cours ({par}, depuis {depuis})")]
    Occupe {
        /// Machine et processus qui tiennent le verrou.
        par: String,
        /// Date du verrou, telle qu'écrite.
        depuis: String,
    },
    /// Quelque chose ne se lit pas : on ne sait plus ce qui sert encore.
    #[error("ménage impossible, aucune donnée n'a été retirée : {0}")]
    MenageImpossible(#[source] Box<CoffreError>),
    /// Paquet dont une copie gardée a besoin.
    #[error(
        "{0} : paquet absent ou coupé, une copie gardée en a besoin ; `restic check` dit lesquelles"
    )]
    PaquetPerdu(String),
    /// La plupart des copies sont datées du futur.
    #[error("la plupart des copies sont datées du futur : l'horloge de la machine retarde")]
    Horloge,
    /// La date a bondi depuis le dernier ménage : elle est peut-être fausse.
    #[error(
        "la date est passée de {avant} à {apres} depuis le dernier ménage : si elle est bonne, il reprend à son prochain passage, un jour d'après ; sinon, remettre la machine à l'heure"
    )]
    HorlogeSautee {
        /// Jour du dernier ménage.
        avant: String,
        /// Jour de celui-ci.
        apres: String,
    },
    /// Verrou récent qui ne se lit pas : on ne sait pas ce qu'il protège.
    #[error(
        "{0} : verrou abîmé, il compte encore 30 minutes ; si aucun autre programme ne se sert de ce dépôt, `restic unlock --remove-all` l'enlève"
    )]
    VerrouAbime(String),
    /// Fichier d'index qui ne se lit pas. Les données, elles, sont peut-être bonnes.
    #[error(
        "{0} : index abîmé, rien n'en a été tiré ; `restic repair index` le refait à partir des données"
    )]
    IndexAbime(String),
    /// Notre verrou n'a pas été prolongé à temps : un autre programme a pu
    /// effacer des morceaux entre-temps.
    #[error("verrou du dépôt expiré pendant le travail : rouvrir le dépôt et recommencer")]
    VerrouPerdu,
    /// Une écriture a échoué plus tôt : ce dépôt ouvert n'écrit plus.
    #[error("écriture arrêtée après une erreur : rouvrir le dépôt et recommencer")]
    Interrompu,
    /// Morceau absent de l'index.
    #[error("morceau {0} absent du dépôt")]
    Inconnu(Empreinte),
    /// Morceau trop gros : sa taille, puis la limite de sa sorte.
    #[error("morceau de {0} octets : {1} au plus")]
    TropGros(usize, usize),
    /// Dossier demandé que le noyau refuse de lire, ou flux qui s'arrête.
    #[error("{fichier} : lecture impossible, copie abandonnée : {cause}")]
    Lecture {
        /// Volume et chemin, ou nom du flux.
        fichier: String,
        /// Cause.
        #[source]
        cause: io::Error,
    },
    /// Un dossier demandé manque : ne pas le taire, la copie paraîtrait bonne.
    #[error(
        "{0} : aucun dossier de ce nom dans le volume, corriger la liste des dossiers à copier"
    )]
    DossierAbsent(String),
    /// Nom ou chemin demandé qui ne peut pas être copié.
    #[error("`{chemin}` : {raison}")]
    Chemin {
        /// Tel que demandé.
        chemin: String,
        /// Ce qui ne va pas.
        raison: &'static str,
    },
    /// Aucune copie de ce nom.
    #[error("aucune copie `{0}` dans ce dépôt")]
    CopieAbsente(String),
    /// Fichier d'une copie qui ne se relit pas.
    #[error("{fichier} : {cause}")]
    Contenu {
        /// `volume/chemin`, ou nom du flux.
        fichier: String,
        /// Cause.
        #[source]
        cause: Box<CoffreError>,
    },
    /// Le disque où l'on restaure ne prend plus rien, ou celui qui reçoit un
    /// flux s'est arrêté.
    #[error("{fichier} : écriture impossible, restauration arrêtée : {cause}")]
    Ecriture {
        /// `volume/chemin`, ou nom du flux.
        fichier: String,
        /// Cause.
        #[source]
        cause: io::Error,
    },
    /// L'appelant a demandé l'arrêt.
    #[error("arrêté en route, à la demande")]
    Annule,
    /// Entrée d'une copie qu'une restauration ne rendrait pas, ou pas entière.
    #[error("{0}")]
    Irrecuperable(&'static str),
    /// Une copie sans rien dedans ferait croire que tout va bien.
    #[error("rien à copier : aucun fichier ni flux, vérifier les volumes et la liste des dossiers")]
    Vide,
    /// Aléa du noyau indisponible.
    #[error("aléa du noyau indisponible")]
    Alea,
    /// Échec d'une bibliothèque, sans rapport avec les données.
    #[error("{0}")]
    Interne(&'static str),
}

/// SHA-256 d'un contenu en clair (morceau) ou d'un fichier du dépôt : c'est
/// aussi son nom.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Empreinte([u8; 32]);

impl Empreinte {
    /// Empreinte de `contenu`.
    pub fn de(contenu: &[u8]) -> Self {
        let h = ring::digest::digest(&ring::digest::SHA256, contenu);
        let mut octets = [0; 32];
        octets.copy_from_slice(h.as_ref());
        Empreinte(octets)
    }

    /// Lit 64 chiffres hexadécimaux en minuscules, comme les écrit restic.
    pub fn lire(texte: &str) -> Option<Self> {
        let mut octets = [0; 32];
        (texte.len() == 64).then_some(())?;
        data_encoding::HEXLOWER
            .decode_mut(texte.as_bytes(), &mut octets)
            .ok()?;
        Some(Empreinte(octets))
    }

    /// Octets bruts.
    pub fn octets(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Empreinte {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        data_encoding::HEXLOWER.encode_display(&self.0).fmt(f)
    }
}

impl fmt::Debug for Empreinte {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Empreinte({self})")
    }
}

impl Serialize for Empreinte {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Empreinte {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Lecteur;
        impl serde::de::Visitor<'_> for Lecteur {
            type Value = Empreinte;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("64 chiffres hexadécimaux")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Empreinte, E> {
                Empreinte::lire(v).ok_or_else(|| E::custom("empreinte illisible"))
            }
        }
        d.deserialize_str(Lecteur)
    }
}

/// Ce que contient un morceau. Un paquet n'en range qu'une sorte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Sorte {
    /// Contenu d'un fichier.
    #[serde(rename = "data")]
    Donnees,
    /// Description d'un dossier.
    #[serde(rename = "tree")]
    Arbre,
}

impl Sorte {
    /// Plus grande taille en clair.
    pub(crate) fn max(self) -> usize {
        match self {
            Sorte::Donnees => MAX_MORCEAU,
            Sorte::Arbre => MAX_ARBRE,
        }
    }
}
