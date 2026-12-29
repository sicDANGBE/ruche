use std::str::FromStr;

/// Erreur de lecture d'une quantité (CPU ou mémoire).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("quantité `{input}` invalide : {reason}")]
pub struct QuantityError {
    /// Texte lu.
    pub input: String,
    /// Explication et forme attendue.
    pub reason: &'static str,
}

impl QuantityError {
    /// Code de diagnostic stable.
    pub fn code(&self) -> &'static str {
        "R0110"
    }
}

/// CPU en millicœurs : `"500m"` = 500, `"2"` = 2000.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Cpu(pub u32);

impl FromStr for Cpu {
    type Err = QuantityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = |reason| QuantityError {
            input: s.to_owned(),
            reason,
        };
        let millis = match s.strip_suffix('m') {
            Some(n) => n
                .parse::<u32>()
                .map_err(|_| err("attendu un entier de millicœurs, par exemple `500m`"))?,
            None => s
                .parse::<u32>()
                .ok()
                .and_then(|c| c.checked_mul(1000))
                .ok_or_else(|| {
                    err("attendu un nombre entier de cœurs (`2`) ou des millicœurs (`500m`)")
                })?,
        };
        if millis == 0 {
            return Err(err("le CPU doit être supérieur à zéro"));
        }
        Ok(Cpu(millis))
    }
}

/// Mémoire en octets : `"512Mi"`, `"1Gi"` ou un nombre d'octets.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Memory(pub u64);

impl FromStr for Memory {
    type Err = QuantityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const UNITS: [(&str, u64); 4] = [
            ("Ki", 1 << 10),
            ("Mi", 1 << 20),
            ("Gi", 1 << 30),
            ("Ti", 1 << 40),
        ];
        let err = || QuantityError {
            input: s.to_owned(),
            reason: "attendu un entier suivi de Ki, Mi, Gi ou Ti, par exemple `512Mi`",
        };
        let (digits, factor) = UNITS
            .iter()
            .find_map(|(u, f)| s.strip_suffix(u).map(|d| (d, *f)))
            .unwrap_or((s, 1));
        let n: u64 = digits.parse().map_err(|_| err())?;
        let bytes = n.checked_mul(factor).ok_or_else(err)?;
        if bytes == 0 {
            return Err(QuantityError {
                input: s.to_owned(),
                reason: "la mémoire doit être supérieure à zéro",
            });
        }
        Ok(Memory(bytes))
    }
}

/// Un nombre de cœurs pour l'affichage : `1,5 cœur`, `4 cœurs`.
pub fn cores(c: Cpu) -> String {
    let (entiers, reste) = (c.0 / 1000, c.0 % 1000);
    let reste = format!("{reste:03}");
    let reste = match reste.trim_end_matches('0') {
        "" => String::new(),
        r => format!(",{r}"),
    };
    let s = if entiers > 1 { "s" } else { "" };
    format!("{entiers}{reste} cœur{s}")
}

/// Une taille pour l'affichage : `1,5 Gio`, à une décimale.
pub fn human(bytes: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("Gio", 1 << 30), ("Mio", 1 << 20), ("Kio", 1 << 10)];
    let (unit, n) = UNITS
        .into_iter()
        .find(|(_, n)| bytes >= *n)
        .unwrap_or(("Kio", 1 << 10));
    let tenths = u128::from(bytes) * 10 / u128::from(n);
    match tenths % 10 {
        0 => format!("{} {unit}", tenths / 10),
        d => format!("{},{d} {unit}", tenths / 10),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cores_are_shown_without_useless_zeros() {
        for (c, attendu) in [
            (4000, "4 cœurs"),
            (1500, "1,5 cœur"),
            (1000, "1 cœur"),
            (50, "0,05 cœur"),
            (2025, "2,025 cœurs"),
        ] {
            assert_eq!(cores(Cpu(c)), attendu);
        }
    }

    #[test]
    fn sizes_are_shown_with_one_decimal() {
        assert_eq!(human(1536), "1,5 Kio");
        assert_eq!(human(0), "0 Kio");
        assert_eq!(human(4 << 30), "4 Gio");
        assert_eq!(human(1000 << 10), "1000 Kio");
    }
}
