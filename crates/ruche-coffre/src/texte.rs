//! Écritures en texte du format : hexadécimal, base64 et dates.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Lit exactement `N` octets écrits en hexadécimal minuscule.
pub(crate) fn hex_lu<const N: usize>(texte: &str) -> Option<[u8; N]> {
    let t = texte.as_bytes();
    if t.len() != 2 * N {
        return None;
    }
    let chiffre = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut octets = [0; N];
    for (o, paire) in octets.iter_mut().zip(t.chunks_exact(2)) {
        *o = chiffre(paire[0])? << 4 | chiffre(paire[1])?;
    }
    Some(octets)
}

/// Ajoute `octets` en base64 à `sortie`, sans copie intermédiaire : l'appelant
/// efface `sortie` si c'est un secret.
pub(crate) fn base64_ecrit(octets: &[u8], sortie: &mut String) {
    for trio in octets.chunks(3) {
        let n = trio.iter().fold(0u32, |n, o| n << 8 | u32::from(*o)) << (8 * (3 - trio.len()));
        for i in 0..4 {
            if i <= trio.len() {
                sortie.push(char::from(BASE64[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                sortie.push('=');
            }
        }
    }
}

/// Lit du base64 avec ses `=` dans `sortie`. Rend le nombre d'octets lus, ou
/// rien si le texte est faux ou trop long.
pub(crate) fn base64_lu(texte: &str, sortie: &mut [u8]) -> Option<usize> {
    let t = texte.as_bytes();
    if t.is_empty() {
        return Some(0);
    }
    if !t.len().is_multiple_of(4) {
        return None;
    }
    let vides = t.iter().rev().take_while(|c| **c == b'=').count();
    let total = t.len() / 4 * 3;
    if vides > 2 || total - vides > sortie.len() {
        return None;
    }
    let utiles = &t[..t.len() - vides];
    let mut ecrits = 0;
    for groupe in utiles.chunks(4) {
        let mut n = 0u32;
        for c in groupe {
            n = n << 6 | BASE64.iter().position(|b| b == c)? as u32;
        }
        n <<= 6 * (4 - groupe.len());
        let octets = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        let (garde, reste) = octets.split_at(groupe.len() - 1);
        // Des bits perdus : deux textes donneraient les mêmes octets.
        if reste.iter().any(|o| *o != 0) {
            return None;
        }
        sortie[ecrits..ecrits + garde.len()].copy_from_slice(garde);
        ecrits += garde.len();
    }
    Some(ecrits)
}

/// Date en UTC, comme `2026-12-27T21:22:38.123456789Z`.
pub(crate) fn date_ecrite(date: SystemTime) -> String {
    let depuis = date.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (jours, s) = (depuis.as_secs() / 86_400, depuis.as_secs() % 86_400);
    // Calendrier grégorien compté depuis le 1er mars de l'an 0.
    let z = jours + 719_468;
    let (ere, jour_ere) = (z / 146_097, z % 146_097);
    let an_ere = (jour_ere - jour_ere / 1460 + jour_ere / 36_524 - jour_ere / 146_096) / 365;
    let jour_an = jour_ere - (365 * an_ere + an_ere / 4 - an_ere / 100);
    let m = (5 * jour_an + 2) / 153;
    let jour = jour_an - (153 * m + 2) / 5 + 1;
    let mois = if m < 10 { m + 3 } else { m - 9 };
    let an = an_ere + ere * 400 + u64::from(mois <= 2);
    format!(
        "{an:04}-{mois:02}-{jour:02}T{:02}:{:02}:{:02}.{:09}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        depuis.subsec_nanos()
    )
}

/// Lit une date RFC 3339, avec ou sans fraction, à l'heure UTC ou décalée.
pub(crate) fn date_lue(texte: &str) -> Option<SystemTime> {
    let nombre = |t: &str| -> Option<i64> {
        (!t.is_empty() && t.bytes().all(|c| c.is_ascii_digit()))
            .then(|| t.parse().ok())
            .flatten()
    };
    let separateurs = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    let t = texte.as_bytes();
    if separateurs.iter().any(|(i, c)| t.get(*i) != Some(c)) {
        return None;
    }
    let champ = |a: usize, b: usize| nombre(texte.get(a..b)?);
    let (an, mois, jour) = (champ(0, 4)?, champ(5, 7)?, champ(8, 10)?);
    let (h, min, s) = (champ(11, 13)?, champ(14, 16)?, champ(17, 19)?);
    if !(1..=12).contains(&mois) || !(1..=31).contains(&jour) || h > 23 || min > 59 || s > 60 {
        return None;
    }
    let mut reste = texte.get(19..)?;
    let mut nanos = 0;
    if let Some(suite) = reste.strip_prefix('.') {
        let fin = suite.find(|c: char| !c.is_ascii_digit())?;
        nanos = nombre(&format!("{:0<9.9}", &suite[..fin]))? as u32;
        reste = &suite[fin..];
    }
    let decalage = if reste == "Z" {
        0
    } else {
        let signe = match reste.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let (hh, mm) = reste.get(1..)?.split_once(':')?;
        signe * (nombre(hh)? * 3600 + nombre(mm)? * 60)
    };
    let an_mars = if mois <= 2 { an - 1 } else { an };
    let m = if mois > 2 { mois - 3 } else { mois + 9 };
    let ere = an_mars.div_euclid(400);
    let an_ere = an_mars.rem_euclid(400);
    let jour_ere = an_ere * 365 + an_ere / 4 - an_ere / 100 + (153 * m + 2) / 5 + jour - 1;
    let jours = ere * 146_097 + jour_ere - 719_468;
    let secondes = jours * 86_400 + h * 3600 + min * 60 + s - decalage;
    let base = if secondes >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secondes as u64))?
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secondes.unsigned_abs()))?
    };
    base.checked_add(Duration::from_nanos(nanos.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_and_refuses_the_rest() {
        for (clair, code) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut ecrit = String::new();
            base64_ecrit(clair.as_bytes(), &mut ecrit);
            assert_eq!(ecrit, code);
            let mut lu = [0; 6];
            let n = base64_lu(code, &mut lu).unwrap();
            assert_eq!(&lu[..n], clair.as_bytes());
        }
        for faux in ["Zg", "Zg=", "Z===", "Zh==", "Z g=", "====", "Zg==Zg=="] {
            assert_eq!(base64_lu(faux, &mut [0; 6]), None, "{faux}");
        }
        assert_eq!(base64_lu("Zm9v", &mut [0; 2]), None);
    }

    #[test]
    fn dates_match_known_instants() {
        for (texte, secondes, nanos) in [
            ("1970-01-01T00:00:00Z", 0, 0),
            ("2000-02-29T12:00:00Z", 951_825_600, 0),
            (
                "2015-06-27T12:18:51.759239612+02:00",
                1_435_400_331,
                759_239_612,
            ),
            ("2024-12-31T23:59:59.5-01:30", 1_735_694_999, 500_000_000),
        ] {
            let attendu = UNIX_EPOCH + Duration::new(secondes, nanos);
            assert_eq!(date_lue(texte), Some(attendu), "{texte}");
            assert_eq!(date_lue(&date_ecrite(attendu)), Some(attendu), "{texte}");
        }
        assert_eq!(
            date_ecrite(UNIX_EPOCH + Duration::new(951_825_600, 7)),
            "2000-02-29T12:00:00.000000007Z"
        );
        assert!(date_lue("0001-01-01T00:00:00Z").unwrap() < UNIX_EPOCH);
        for faux in [
            "",
            "2015-06-27",
            "2015-13-27T12:18:51Z",
            "2015-06-27T12:18:51",
            "é015-06-27T12:18:51Z",
        ] {
            assert_eq!(date_lue(faux), None, "{faux}");
        }
    }

    #[test]
    fn hex_is_lowercase_and_exact() {
        assert_eq!(hex_lu("00ff"), Some([0, 255]));
        assert_eq!(hex_lu::<2>("00FF"), None);
        assert_eq!(hex_lu::<2>("00f"), None);
    }
}
