use std::fmt;
use std::str::FromStr;

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};

const ED25519: &str = "ssh-ed25519";
const MATERIEL: &str = "sk-ssh-ed25519@openssh.com";

/// Clé publique SSH qui signe des commits, comme dans `id_ed25519.pub`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CleSsh {
    octets: [u8; 32],
    /// Nom d'application d'une clé sur support physique.
    application: Option<String>,
}

/// Texte qui n'est pas une clé publique SSH acceptée.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CleSshError {
    /// RSA, ECDSA…
    #[error("seules les clés SSH `ed25519` sont acceptées")]
    Type,
    /// Mal recopiée.
    #[error("clé SSH abîmée ou incomplète")]
    Abimee,
}

/// Retire de `b` un champ du format SSH : sa longueur sur 4 octets, puis lui.
pub fn champ_ssh<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (n, reste) = b.split_first_chunk::<4>()?;
    let n = usize::try_from(u32::from_be_bytes(*n)).ok()?;
    let (champ, reste) = reste.split_at_checked(n)?;
    *b = reste;
    Some(champ)
}

impl CleSsh {
    /// Depuis la forme binaire, telle qu'une signature la contient.
    pub fn du_blob(mut b: &[u8]) -> Result<Self, CleSshError> {
        use CleSshError::{Abimee, Type};
        let genre = champ_ssh(&mut b).ok_or(Abimee)?;
        if ![ED25519.as_bytes(), MATERIEL.as_bytes()].contains(&genre) {
            return Err(Type);
        }
        let octets = champ_ssh(&mut b).and_then(|o| o.try_into().ok());
        let application = match genre == MATERIEL.as_bytes() {
            true => {
                let a = champ_ssh(&mut b).and_then(|a| std::str::from_utf8(a).ok());
                Some(a.ok_or(Abimee)?.to_owned())
            }
            false => None,
        };
        match b {
            [] => Ok(Self {
                octets: octets.ok_or(Abimee)?,
                application,
            }),
            _ => Err(Abimee),
        }
    }

    fn genre(&self) -> &'static str {
        match self.application {
            Some(_) => MATERIEL,
            None => ED25519,
        }
    }

    /// Forme binaire.
    pub fn blob(&self) -> Vec<u8> {
        let champs = [
            Some(self.genre().as_bytes()),
            Some(&self.octets[..]),
            self.application.as_deref().map(str::as_bytes),
        ];
        let mut out = vec![];
        for c in champs.into_iter().flatten() {
            out.extend((c.len() as u32).to_be_bytes());
            out.extend(c);
        }
        out
    }

    /// Clé Ed25519.
    pub fn octets(&self) -> &[u8; 32] {
        &self.octets
    }

    /// Nom d'application, pour une clé sur support physique.
    pub fn application(&self) -> Option<&str> {
        self.application.as_deref()
    }
}

impl fmt::Display for CleSsh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.genre(), BASE64.encode(&self.blob()))
    }
}

impl FromStr for CleSsh {
    type Err = CleSshError;

    /// Le commentaire qui suit la clé est ignoré.
    fn from_str(s: &str) -> Result<Self, CleSshError> {
        let mut mots = s.split_whitespace();
        let genre = mots.next().ok_or(CleSshError::Abimee)?;
        if ![ED25519, MATERIEL].contains(&genre) {
            return Err(CleSshError::Type);
        }
        let b = mots.next().and_then(|t| BASE64.decode(t.as_bytes()).ok());
        let cle = Self::du_blob(&b.ok_or(CleSshError::Abimee)?)?;
        match cle.genre() == genre {
            true => Ok(cle),
            false => Err(CleSshError::Abimee),
        }
    }
}

impl TryFrom<String> for CleSsh {
    type Error = CleSshError;

    fn try_from(s: String) -> Result<Self, CleSshError> {
        s.parse()
    }
}

impl From<CleSsh> for String {
    fn from(c: CleSsh) -> String {
        c.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLE: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";

    #[test]
    fn a_public_key_is_read_without_its_comment() {
        let c: CleSsh = format!("{CLE} romeo@pc").parse().unwrap();
        assert_eq!(c.octets(), &[1; 32]);
        assert_eq!(c.to_string(), CLE);
        let materielle = CleSsh {
            octets: [2; 32],
            application: Some("ssh:".into()),
        };
        assert_eq!(materielle.to_string().parse(), Ok(materielle));
    }

    #[test]
    fn other_keys_are_refused() {
        let lire = |s: &str| s.parse::<CleSsh>().unwrap_err();
        assert_eq!(lire("ssh-rsa AAAAB3NzaC1yc2E="), CleSshError::Type);
        assert_eq!(lire(&CLE[..CLE.len() - 8]), CleSshError::Abimee);
        assert_eq!(lire("ssh-ed25519"), CleSshError::Abimee);
        assert_eq!(lire(""), CleSshError::Abimee);
        let menti = CLE.replace("ssh-ed25519", MATERIEL);
        assert_eq!(lire(&menti), CleSshError::Abimee);
    }
}
