//! Clé publique d'une personne, déclarée pour administrer à distance.

use std::fmt;
use std::str::FromStr;

use data_encoding::BASE64URL_NOPAD;
use serde::{Deserialize, Serialize};

const PREFIXE: &str = "ruche-cle1.";
/// Octets de contrôle à la fin : une clé mal recopiée se voit tout de suite.
const CONTROLE: usize = 4;

/// Clé publique Ed25519 d'une personne. Rien de secret : elle peut vivre dans
/// un dépôt git. Son préfixe la distingue de la carte d'une machine.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CleAdmin([u8; 32]);

impl CleAdmin {
    /// Depuis les 32 octets bruts.
    pub fn depuis(octets: [u8; 32]) -> Self {
        Self(octets)
    }

    /// Octets bruts.
    pub fn octets(&self) -> &[u8; 32] {
        &self.0
    }

    /// Forme courte pour l'œil, l'audit et les journaux ; n'autorise rien.
    pub fn empreinte(&self) -> String {
        blake3::hash(&self.0).to_hex()[..24].to_string()
    }

    fn controle(&self) -> [u8; CONTROLE] {
        let mut h = blake3::Hasher::new();
        h.update(PREFIXE.as_bytes()).update(&self.0);
        let mut c = [0; CONTROLE];
        c.copy_from_slice(&h.finalize().as_bytes()[..CONTROLE]);
        c
    }
}

impl fmt::Display for CleAdmin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = [&self.0[..], &self.controle()].concat();
        write!(f, "{PREFIXE}{}", BASE64URL_NOPAD.encode(&b))
    }
}

impl fmt::Debug for CleAdmin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CleAdmin({})", self.empreinte())
    }
}

/// Texte qui n'est pas une clé de personne.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CleError {
    /// Carte d'une machine.
    #[error("c'est la carte d'une machine, pas la clé d'une personne")]
    Carte,
    /// Mal recopiée.
    #[error("clé abîmée ou incomplète")]
    Abimee,
}

impl FromStr for CleAdmin {
    type Err = CleError;

    fn from_str(s: &str) -> Result<Self, CleError> {
        let s = s.trim();
        if s.starts_with("ruche1.") {
            return Err(CleError::Carte);
        }
        let b = s
            .strip_prefix(PREFIXE)
            .and_then(|t| BASE64URL_NOPAD.decode(t.as_bytes()).ok())
            .ok_or(CleError::Abimee)?;
        let (cle, controle) = b.split_at_checked(32).ok_or(CleError::Abimee)?;
        let cle = Self(cle.try_into().map_err(|_| CleError::Abimee)?);
        if cle.controle() != *controle {
            return Err(CleError::Abimee);
        }
        Ok(cle)
    }
}

impl TryFrom<String> for CleAdmin {
    type Error = CleError;

    fn try_from(s: String) -> Result<Self, CleError> {
        s.parse()
    }
}

impl From<CleAdmin> for String {
    fn from(c: CleAdmin) -> String {
        c.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_key_is_never_read() {
        let c = CleAdmin::depuis([7; 32]);
        let t = c.to_string();
        assert!(t.starts_with("ruche-cle1."));
        assert_eq!(format!(" {t}\n").parse(), Ok(c));
        for i in 0..t.len() {
            let mut b = t.clone().into_bytes();
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            let abimee = String::from_utf8(b).unwrap();
            assert!(abimee.parse::<CleAdmin>().is_err(), "octet {i}");
        }
        for t in ["", "ruche-cle1.", &t[..t.len() - 1]] {
            assert_eq!(t.parse::<CleAdmin>(), Err(CleError::Abimee));
        }
        assert_eq!("ruche1.AAAA".parse::<CleAdmin>(), Err(CleError::Carte));
        assert!(!format!("{c:?}").contains(&t[11..20]));
    }
}
