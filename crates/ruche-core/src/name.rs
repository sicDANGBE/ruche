use std::fmt;
use std::str::FromStr;

/// Nom réservé du namespace de niveau 1 (admin plateforme).
pub const PLATFORM: &str = "plateforme";

/// Erreur de nom ou de chemin de namespace.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct NameError {
    /// Explication lisible.
    pub reason: String,
}

impl NameError {
    /// Code de diagnostic stable.
    pub fn code(&self) -> &'static str {
        "R0111"
    }
}

/// Nom d'objet : `[a-z0-9-]`, 1 à 32 caractères, ni début ni fin par `-`.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct Name(String);

impl Name {
    /// Le nom sous forme de texte.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Name {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = |reason: &str| NameError {
            reason: format!("nom `{s}` invalide : {reason}"),
        };
        if s.is_empty() || s.len() > 32 {
            return Err(err("il doit faire de 1 à 32 caractères"));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(err("seuls les minuscules, les chiffres et `-` sont permis"));
        }
        if s.starts_with('-') || s.ends_with('-') {
            return Err(err("il ne peut ni commencer ni finir par `-`"));
        }
        Ok(Name(s.to_owned()))
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Chemin de namespace : `plateforme` (niveau 1), `equipe` (niveau 2)
/// ou `equipe/projet` (niveau 3).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct NamespacePath(Vec<Name>);

impl NamespacePath {
    /// Nombre de segments (1 ou 2).
    pub fn depth(&self) -> usize {
        self.0.len()
    }

    /// Vrai pour le namespace `plateforme`.
    pub fn is_platform(&self) -> bool {
        self.0.len() == 1 && self.0[0].as_str() == PLATFORM
    }

    /// Le parent direct (`equipe` pour `equipe/projet`), `None` pour un niveau 2.
    pub fn parent(&self) -> Option<NamespacePath> {
        (self.0.len() > 1).then(|| NamespacePath(self.0[..self.0.len() - 1].to_vec()))
    }

    /// Vrai si `self` est `other` ou un de ses descendants.
    pub fn is_within(&self, other: &NamespacePath) -> bool {
        self.0.starts_with(&other.0)
    }

    /// Segments du chemin.
    pub fn segments(&self) -> &[Name] {
        &self.0
    }
}

impl FromStr for NamespacePath {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() > 2 {
            return Err(NameError {
                reason: format!(
                    "namespace `{s}` trop profond : deux segments au plus (`equipe/projet`)"
                ),
            });
        }
        let names = parts
            .into_iter()
            .map(Name::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        if names.len() == 2 && names[0].as_str() == PLATFORM {
            return Err(NameError {
                reason: format!("`{PLATFORM}` ne peut pas avoir de projet"),
            });
        }
        Ok(NamespacePath(names))
    }
}

impl fmt::Display for NamespacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("/")?;
            }
            f.write_str(n.as_str())?;
        }
        Ok(())
    }
}

impl TryFrom<String> for Name {
    type Error = NameError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Name> for String {
    fn from(n: Name) -> String {
        n.0
    }
}

impl TryFrom<String> for NamespacePath {
    type Error = NameError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<NamespacePath> for String {
    fn from(p: NamespacePath) -> String {
        p.to_string()
    }
}
