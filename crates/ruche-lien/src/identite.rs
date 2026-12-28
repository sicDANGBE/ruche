//! Clé d'identité d'une machine, et registre des machines connues.

use std::fmt;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::str::FromStr;

use data_encoding::BASE64URL_NOPAD;
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use ruche_core::Name;
use serde::{Deserialize, Serialize};

use crate::LienError;

const FICHIER: &str = "noeud.cle";

/// Clé publique d'une machine.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClePublique([u8; 32]);

impl ClePublique {
    /// Depuis les 32 octets bruts.
    pub fn depuis(octets: [u8; 32]) -> Self {
        Self(octets)
    }

    /// Octets bruts.
    pub fn octets(&self) -> &[u8; 32] {
        &self.0
    }

    /// Forme courte (96 bits) pour l'œil et les journaux ; ne sert jamais à autoriser.
    pub fn empreinte(&self) -> String {
        blake3::hash(&self.0).to_hex()[..24].to_string()
    }

    /// Vrai si `signature` porte sur `message` et vient de cette machine.
    pub fn verifier(&self, message: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(&ED25519, &self.0)
            .verify(message, signature)
            .is_ok()
    }
}

impl fmt::Display for ClePublique {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&BASE64URL_NOPAD.encode(&self.0))
    }
}

impl fmt::Debug for ClePublique {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClePublique({})", self.empreinte())
    }
}

impl FromStr for ClePublique {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        BASE64URL_NOPAD
            .decode(s.as_bytes())
            .ok()
            .and_then(|b| b.try_into().ok())
            .map(Self)
            .ok_or_else(|| "clé de machine illisible".into())
    }
}

impl TryFrom<String> for ClePublique {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<ClePublique> for String {
    fn from(c: ClePublique) -> String {
        c.to_string()
    }
}

/// Clé privée : celle de cette machine, dans son dossier de données, ou celle
/// d'une personne.
pub struct Identite {
    paire: Ed25519KeyPair,
    pkcs8: Vec<u8>,
}

impl fmt::Debug for Identite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identite({})", self.cle().empreinte())
    }
}

impl Identite {
    /// Lit l'identité de `dossier`, créée au premier appel.
    pub fn ouvrir(dossier: &Path) -> Result<Self, LienError> {
        let chemin = dossier.join(FICHIER);
        let err = |cause: String| LienError::Identite {
            chemin: chemin.display().to_string(),
            cause,
        };
        let pkcs8 = match std::fs::read(&chemin) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                creer(dossier, &chemin).map_err(|e| err(e.to_string()))?
            }
            Err(e) => return Err(err(e.to_string())),
        };
        // Une clé abîmée n'est jamais remplacée : la machine changerait
        // d'identité sans que personne ne le voie.
        Self::depuis_pkcs8(pkcs8).ok_or_else(|| err("clé illisible".into()))
    }

    /// Clé neuve, gardée en mémoire seulement ; `None` si l'aléa manque.
    pub fn neuve() -> Option<Self> {
        let b = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).ok()?;
        Self::depuis_pkcs8(b.as_ref().to_vec())
    }

    /// Clé déjà lue ; `None` si elle est abîmée.
    pub fn depuis_pkcs8(pkcs8: Vec<u8>) -> Option<Self> {
        let paire = Ed25519KeyPair::from_pkcs8(&pkcs8).ok()?;
        Some(Self { paire, pkcs8 })
    }

    /// Contenu de la clé de `dossier`, pour une sauvegarde chiffrée ; `None` tant
    /// que cette machine n'en a pas eu besoin.
    pub fn exporter(dossier: &Path) -> Result<Option<Vec<u8>>, LienError> {
        match dossier.join(FICHIER).try_exists() {
            Ok(false) => Ok(None),
            _ => Self::ouvrir(dossier).map(|i| Some(i.pkcs8)),
        }
    }

    /// Une identité sauvegardée, sans rien écrire ; `None` si elle est abîmée.
    pub fn relire(octets: &[u8]) -> Option<Self> {
        let paire = Ed25519KeyPair::from_pkcs8(octets).ok()?;
        let pkcs8 = octets.to_vec();
        Some(Self { paire, pkcs8 })
    }

    /// Clé publique d'une identité sauvegardée ; `None` si elle est abîmée.
    pub fn exportee(octets: &[u8]) -> Option<ClePublique> {
        Self::relire(octets).map(|i| i.cle())
    }

    /// Remet dans `dossier` une identité sauvegardée, à la place de la sienne.
    pub fn remettre(dossier: &Path, octets: &[u8]) -> Result<Self, LienError> {
        let chemin = dossier.join(FICHIER);
        let err = |cause: String| LienError::Identite {
            chemin: chemin.display().to_string(),
            cause,
        };
        if Self::exportee(octets).is_none() {
            return Err(err("clé illisible".into()));
        }
        ecrire(dossier, &chemin, octets).map_err(|e| err(e.to_string()))?;
        Self::ouvrir(dossier)
    }

    /// Une identité qui ne sert qu'une fois, écrite nulle part.
    pub(crate) fn passagere() -> Option<Self> {
        let neuve = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).ok()?;
        let paire = Ed25519KeyPair::from_pkcs8(neuve.as_ref()).ok()?;
        let pkcs8 = neuve.as_ref().to_vec();
        Some(Self { paire, pkcs8 })
    }

    /// Clé publique, à inscrire au registre.
    pub fn cle(&self) -> ClePublique {
        let mut k = [0; 32];
        k.copy_from_slice(self.paire.public_key().as_ref());
        ClePublique(k)
    }

    /// Signe `message`.
    pub fn signer(&self, message: &[u8]) -> Vec<u8> {
        self.paire.sign(message).as_ref().to_vec()
    }

    /// Clé privée, à ne garder que chiffrée.
    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }
}

/// Tire la clé, ou rend celle qu'un autre vient de créer : `ruche install` et
/// le démon la demandent en même temps.
fn creer(dossier: &Path, chemin: &Path) -> std::io::Result<Vec<u8>> {
    let verrou = std::fs::File::open(dossier)?;
    rustix::fs::flock(&verrou, rustix::fs::FlockOperation::LockExclusive)?;
    match std::fs::read(chemin) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        lue => return lue,
    }
    let neuve = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| std::io::Error::other("tirage de la clé impossible"))?;
    ecrire(dossier, chemin, neuve.as_ref())?;
    Ok(neuve.as_ref().to_vec())
}

/// Écrit la clé en 0600, entière ou pas du tout.
fn ecrire(dossier: &Path, chemin: &Path, cle: &[u8]) -> std::io::Result<()> {
    let neuf = chemin.with_extension("neuf");
    match std::fs::remove_file(&neuf) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&neuf)?;
    f.write_all(cle)?;
    f.sync_all()?;
    std::fs::rename(&neuf, chemin)?;
    std::fs::File::open(dossier)?.sync_all()
}

/// Ce qu'une machine a le droit de faire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Peut être maître, ouvrir les secrets et donner des ordres.
    Confiance,
    /// Vote et fait tourner ses services, rien de plus.
    Temoin,
}

/// Machine inscrite au registre.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// Numéro, jamais réutilisé.
    pub id: u64,
    /// Nom choisi à l'inscription.
    pub nom: Name,
    /// Clé publique.
    pub cle: ClePublique,
    /// Rôle.
    pub role: Role,
    /// Adresses `hôte:port`, dans l'ordre d'essai. Vide : elle appelle les autres.
    pub adresses: Vec<String>,
}

/// Machines admises. Relu à chaque connexion : une machine exclue l'est aussitôt.
pub trait Annuaire: Send + Sync + fmt::Debug {
    /// Machine qui a cette clé.
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine>;
    /// Toutes les machines.
    fn toutes(&self) -> Vec<Machine>;
}
