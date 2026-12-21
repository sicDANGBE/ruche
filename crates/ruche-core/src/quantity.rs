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
