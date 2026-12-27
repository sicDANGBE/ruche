//! Quelles versions de Ruche vont ensemble : `compatibilite.toml`, à la racine
//! du dépôt, inclus dans le binaire.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::OnceLock;

use toml_edit::{DocumentMut, TableLike};

const SOURCE: &str = include_str!("../../../compatibilite.toml");

/// Numéro d'une version : majeur, mineur, correctif.
pub type Version = (u64, u64, u64);
type Mineure = (u64, u64);

/// Lit `0.4.1`, `v0.4.1` ou `0.4.1-essai`.
pub fn version(texte: &str) -> Option<Version> {
    let nu = texte.strip_prefix('v').unwrap_or(texte);
    let nu = nu.split(['-', '+']).next()?;
    let mut n = nu.split('.').map(|p| p.parse().ok());
    let v = (n.next()??, n.next()??, n.next()??);
    n.next().is_none().then_some(v)
}

fn mineure(texte: &str) -> Option<Mineure> {
    version(&format!("{texte}.0")).map(|v| (v.0, v.1))
}

/// Ce qu'une version mineure sait faire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ligne {
    /// Niveaux de l'état qu'elle lit ; `None` : elle ne le copie pas.
    pub niveaux: Option<(u32, u32)>,
    /// Formes de messages de copie qu'elle parle.
    pub messages: Option<(u32, u32)>,
    avec: BTreeSet<Mineure>,
    depuis: BTreeSet<Mineure>,
}

/// Deux versions dans le même cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accord {
    /// Elles vont ensemble.
    Oui,
    /// Elles ne se mélangent pas.
    Non,
    /// La plus récente n'est pas dans cette matrice : c'est à elle de le dire.
    Inconnu,
}

/// La matrice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matrice(BTreeMap<Mineure, Ligne>);

impl Matrice {
    /// Celle de ce programme.
    ///
    /// # Panics
    ///
    /// Si `compatibilite.toml` est faux, ce qu'un essai vérifie.
    pub fn ici() -> &'static Matrice {
        static ICI: OnceLock<Matrice> = OnceLock::new();
        #[allow(clippy::expect_used)]
        ICI.get_or_init(|| Matrice::lire(SOURCE).expect("compatibilite.toml"))
    }

    /// Lit un `compatibilite.toml`.
    pub fn lire(source: &str) -> Result<Self, String> {
        let doc: DocumentMut = source.parse().map_err(|e| format!("{e}"))?;
        let versions = doc.get("versions").and_then(|v| v.as_table_like());
        let mut out = BTreeMap::new();
        for (nom, ligne) in versions.ok_or("table `versions` absente")?.iter() {
            let v = mineure(nom).ok_or_else(|| format!("version `{nom}` illisible"))?;
            let t = ligne
                .as_table_like()
                .ok_or("ligne qui n'est pas une table")?;
            let connus = ["niveaux", "messages", "avec", "depuis"];
            if let Some((k, _)) = t.iter().find(|(k, _)| !connus.contains(k)) {
                return Err(format!("{nom} : `{k}` inconnu"));
            }
            let l = Ligne {
                niveaux: plage(t, "niveaux")?,
                messages: plage(t, "messages")?,
                avec: liste(t, "avec")?,
                depuis: liste(t, "depuis")?,
            };
            if l.avec.iter().chain(&l.depuis).any(|a| *a >= v) {
                return Err(format!("{nom} : ne cite que des versions plus anciennes"));
            }
            out.insert(v, l);
        }
        Ok(Matrice(out))
    }

    /// Ligne d'une version.
    pub fn ligne(&self, v: Version) -> Option<&Ligne> {
        self.0.get(&(v.0, v.1))
    }

    /// Ligne la plus récente.
    pub fn derniere(&self) -> Option<&Ligne> {
        self.0.last_key_value().map(|(_, l)| l)
    }

    /// Vrai si ces deux versions vont dans le même cluster.
    pub fn accord(&self, a: Version, b: Version) -> Accord {
        let (a, b) = ((a.0, a.1), (b.0, b.1));
        let (vieille, neuve) = (a.min(b), a.max(b));
        if vieille == neuve {
            return Accord::Oui;
        }
        match self.0.get(&neuve) {
            Some(l) if l.avec.contains(&vieille) => Accord::Oui,
            Some(_) => Accord::Non,
            None => Accord::Inconnu,
        }
    }

    /// Versions mineures à installer l'une après l'autre pour aller de `de` à
    /// `vers`, celle-ci comprise. Vide : même version mineure. `None` : aucun
    /// chemin connu.
    pub fn chemin(&self, de: Version, vers: Version) -> Option<Vec<String>> {
        let (de, vers) = ((de.0, de.1), (vers.0, vers.1));
        let mut suite: BTreeMap<Mineure, Mineure> = BTreeMap::new();
        let mut file = VecDeque::from([vers]);
        while let Some(v) = file.pop_front() {
            if v == de {
                let pas = std::iter::successors(suite.get(&v), |v| suite.get(v));
                return Some(pas.map(|(a, b)| format!("{a}.{b}")).collect());
            }
            for d in self.0.get(&v).into_iter().flat_map(|l| &l.depuis) {
                if *d != vers && !suite.contains_key(d) {
                    suite.insert(*d, v);
                    file.push_back(*d);
                }
            }
        }
        None
    }
}

fn plage(t: &dyn TableLike, cle: &str) -> Result<Option<(u32, u32)>, String> {
    let Some(v) = t.get(cle) else { return Ok(None) };
    let lue = || {
        let (a, b) = v.as_str()?.split_once("..")?;
        let (a, b) = (a.parse().ok()?, b.parse().ok()?);
        (a <= b).then_some((a, b))
    };
    let lue = lue().ok_or_else(|| format!("`{cle}` : attendu \"1..3\""))?;
    Ok(Some(lue))
}

fn liste(t: &dyn TableLike, cle: &str) -> Result<BTreeSet<Mineure>, String> {
    let Some(v) = t.get(cle) else {
        return Ok(BTreeSet::new());
    };
    let faux = || format!("`{cle}` : attendu [\"0.3\"]");
    let a = v.as_array().ok_or_else(faux)?;
    let lues = a.iter().map(|v| v.as_str().and_then(mineure));
    lues.map(|m| m.ok_or_else(faux)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESSAI: &str = r#"
[versions."0.4"]
[versions."0.5"]
avec = ["0.4"]
depuis = ["0.4"]
[versions."0.6"]
niveaux = "1..3"
avec = ["0.5"]
depuis = ["0.5"]
"#;

    fn v(t: &str) -> Version {
        version(t).unwrap()
    }

    #[test]
    fn the_newest_decides() {
        let m = Matrice::lire(ESSAI).unwrap();
        for (a, b, attendu) in [
            ("0.4.0", "0.4.9", Accord::Oui),
            ("0.4.0", "0.5.1", Accord::Oui),
            ("0.5.1", "0.4.0", Accord::Oui),
            ("0.4.0", "0.6.0", Accord::Non),
            ("0.6.0", "0.7.0", Accord::Inconnu),
            ("0.7.0", "0.7.1", Accord::Oui),
        ] {
            assert_eq!(m.accord(v(a), v(b)), attendu, "{a} {b}");
        }
        assert_eq!(m.derniere().unwrap().niveaux, Some((1, 3)));
    }

    #[test]
    fn a_path_goes_through_tried_updates() {
        let m = Matrice::lire(ESSAI).unwrap();
        let c = |a, b| m.chemin(v(a), v(b));
        assert_eq!(c("0.4.0", "0.6.0").unwrap(), ["0.5", "0.6"]);
        assert_eq!(c("0.5.0", "0.6.2").unwrap(), ["0.6"]);
        assert!(c("0.6.0", "0.6.2").unwrap().is_empty());
        assert_eq!(c("0.3.0", "0.6.0"), None);
        assert_eq!(c("0.6.0", "0.5.0"), None);
    }

    #[test]
    fn a_wrong_matrix_is_refused() {
        for faux in [
            "",
            "[versions.\"0.4\"]\navec = [\"0.4\"]",
            "[versions.\"0.4\"]\nniveaux = \"3..1\"",
            "[versions.\"0.4\"]\nniveau = \"1..1\"",
            "[versions.\"0.4\"]\ndepuis = [\"0\"]",
        ] {
            assert!(Matrice::lire(faux).is_err(), "{faux}");
        }
        assert_eq!(version("v0.4.1-essai"), Some((0, 4, 1)));
        assert_eq!(version("0.4"), None);
    }

    /// Une version sans ligne ne sait pas avec qui elle va.
    #[test]
    fn this_version_has_its_line() {
        let ici = v(env!("CARGO_PKG_VERSION"));
        assert!(Matrice::ici().ligne(ici).is_some(), "compatibilite.toml");
    }
}
