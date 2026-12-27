//! Carte d'une machine : sa clé publique et ses adresses.
//!
//! Rien n'y est secret : elle peut vivre dans un dépôt git. La voler ne donne
//! aucun accès, puisqu'il faut prouver qu'on a la clé privée. La **remplacer**
//! en chemin, oui : elle se copie par un canal sûr (SSH, dépôt relu).

use data_encoding::BASE64URL_NOPAD;
use serde::{Deserialize, Serialize};

use crate::ClePublique;

const PREFIXE: &str = "ruche1.";
/// Octets de contrôle à la fin : dit « mal recopiée » plutôt que
/// « injoignable ». Ne protège pas contre une carte fabriquée.
const CONTROLE: usize = 4;
/// Une carte écrite à la main ne remplit pas le registre.
const ADRESSES: usize = 16;

/// Ce qu'une machine montre pour être inscrite chez une autre.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Carte {
    /// Seule celle qui a la clé privée peut s'en servir.
    pub cle: ClePublique,
    /// Où la joindre ; vide ou fausses, c'est elle qui devra appeler.
    pub adresses: Vec<String>,
}

impl Carte {
    /// Texte à recopier.
    pub fn texte(&self) -> Result<String, String> {
        let mut b =
            postcard::to_stdvec(&(self.cle.octets(), &self.adresses)).map_err(|e| e.to_string())?;
        let c = blake3::hash(&b);
        b.extend_from_slice(&c.as_bytes()[..CONTROLE]);
        Ok(format!("{PREFIXE}{}", BASE64URL_NOPAD.encode(&b)))
    }

    /// Relit une carte ; `None` si elle est abîmée.
    pub fn lire(texte: &str) -> Option<Self> {
        // Un terminal coupe les longues lignes : les blancs ne comptent pas.
        let t: String = texte.split_whitespace().collect();
        let b = BASE64URL_NOPAD
            .decode(t.strip_prefix(PREFIXE)?.as_bytes())
            .ok()?;
        let (corps, controle) = b.split_at_checked(b.len().checked_sub(CONTROLE)?)?;
        if blake3::hash(corps).as_bytes()[..CONTROLE] != *controle {
            return None;
        }
        let (cle, adresses): ([u8; 32], Vec<String>) = postcard::from_bytes(corps).ok()?;
        let adresses = adresses
            .iter()
            .take(ADRESSES)
            .filter(|a| a.len() < 300)
            .map(|a| completer(a).ok())
            .collect::<Option<_>>()?;
        Some(Carte {
            cle: ClePublique::depuis(cle),
            adresses,
        })
    }
}

/// Adresse complète : le port est le 443 s'il manque.
pub fn completer(adresse: &str) -> Result<String, String> {
    completer_port(adresse, 443)
}

/// Adresse complète : le port est `defaut` s'il manque.
pub fn completer_port(adresse: &str, defaut: u16) -> Result<String, String> {
    let defaut = defaut.to_string();
    let a = adresse.trim();
    let nue = a.is_empty() || a.contains(['/', ' ', '@']);
    let (hote, port) = match a.rsplit_once(':') {
        // Une IPv6 nue a aussi des deux-points.
        Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h.to_string(), p),
        Some(_) if a.ends_with(']') => (a.to_string(), defaut.as_str()),
        Some(_) => (format!("[{a}]"), defaut.as_str()),
        None => (a.to_string(), defaut.as_str()),
    };
    match port.parse::<u16>() {
        Ok(p) if p > 0 && !nue && !hote.is_empty() => Ok(format!("{hote}:{p}")),
        _ => Err(format!("adresse illisible : « {a} »")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_survives_line_wrapping_but_not_alteration() {
        let c = Carte {
            cle: ClePublique::depuis([3; 32]),
            adresses: vec!["maison.test:443".into()],
        };
        let t = c.texte().unwrap();
        assert!(t.starts_with("ruche1."));
        let coupe = format!("  {}\n{} \n", &t[..40], &t[40..]);
        assert_eq!(Carte::lire(&coupe), Some(c));
        for i in 0..t.len() {
            let mut b = t.clone().into_bytes();
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            let abimee = String::from_utf8(b).unwrap();
            assert!(Carte::lire(&abimee).is_none(), "octet {i}");
        }
        assert!(Carte::lire("").is_none() && Carte::lire("ruche1.").is_none());
    }

    #[test]
    fn addresses_get_port_443() {
        for (a, b) in [
            ("maison.test", "maison.test:443"),
            ("maison.test:30001", "maison.test:30001"),
            ("192.168.1.4", "192.168.1.4:443"),
            ("fd00::4", "[fd00::4]:443"),
            ("[fd00::4]", "[fd00::4]:443"),
            ("[fd00::4]:30001", "[fd00::4]:30001"),
        ] {
            assert_eq!(completer(a).as_deref(), Ok(b));
        }
        for a in ["", "https://maison.test", "a:b", "a:0", ":443"] {
            assert!(completer(a).is_err(), "{a}");
        }
    }
}
