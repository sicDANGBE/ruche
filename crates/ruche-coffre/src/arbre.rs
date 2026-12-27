//! Arbres : la description d'un dossier, au format JSON de restic. Un nœud par
//! fichier, triés par nom, octet par octet.

use std::fmt::Write;

use data_encoding::BASE64;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{CoffreError, Empreinte};

const DEBUT: &[u8] = b"{\"nodes\":[";
const FIN: &[u8] = b"]}\n";

/// Ce qu'est un nœud. Les autres sortes (tube, prise) ne sont pas copiées.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) enum Genre {
    #[default]
    #[serde(rename = "file")]
    Fichier,
    #[serde(rename = "dir")]
    Dossier,
    #[serde(rename = "symlink")]
    Lien,
    #[serde(rename = "dev")]
    Bloc,
    #[serde(rename = "chardev")]
    Caractere,
    /// Écrit par restic, jamais par nous.
    #[serde(other)]
    Autre,
}

/// Attribut étendu, sa valeur en base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Attribut {
    pub(crate) name: String,
    pub(crate) value: String,
}

/// Un fichier, un dossier ou un lien. Champs et ordre de restic.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Noeud {
    /// Écrit par `citer`.
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) genre: Genre,
    /// Droits, au format du langage Go.
    #[serde(default)]
    pub(crate) mode: u32,
    pub(crate) mtime: String,
    pub(crate) atime: String,
    pub(crate) ctime: String,
    /// Relatif à la plage de l'instance.
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    #[serde(default)]
    pub(crate) inode: u64,
    #[serde(default)]
    pub(crate) device_id: u64,
    #[serde(default, skip_serializing_if = "est_nul")]
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "est_nul")]
    pub(crate) links: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) linktarget: String,
    /// Cible exacte, en base64, quand elle n'est pas de l'UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) linktarget_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) extended_attributes: Vec<Attribut>,
    #[serde(default, skip_serializing_if = "est_nul")]
    pub(crate) device: u64,
    /// Morceaux d'un fichier ; `null` pour le reste.
    pub(crate) content: Option<Vec<Empreinte>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) subtree: Option<Empreinte>,
    /// Propriétaires remplacés par « personne » dans ce nœud.
    #[serde(skip)]
    pub(crate) remplaces: u64,
    /// Des attributs manquent : il y en avait trop.
    #[serde(skip)]
    pub(crate) coupe: bool,
}

fn est_nul(n: &u64) -> bool {
    *n == 0
}

impl Noeud {
    #[inline(never)]
    pub(crate) fn json(&self) -> Result<Vec<u8>, CoffreError> {
        serde_json::to_vec(self).map_err(|_| CoffreError::Interne("arbre impossible à écrire"))
    }

    /// Range la cible d'un lien.
    pub(crate) fn viser(&mut self, cible: &[u8]) {
        self.linktarget = String::from_utf8_lossy(cible).into_owned();
        if std::str::from_utf8(cible).is_err() {
            self.linktarget_raw = Some(BASE64.encode(cible));
        }
    }
}

/// Droits au format de Go : les bits spéciaux n'y sont pas à la place d'Unix.
pub(crate) fn mode(unix: u32, genre: Genre) -> u32 {
    let genre = match genre {
        Genre::Dossier => 1 << 31,
        Genre::Lien => 1 << 27,
        Genre::Bloc => 1 << 26,
        Genre::Caractere => 1 << 26 | 1 << 21,
        Genre::Fichier | Genre::Autre => 0,
    };
    let bit = |de: u32, vers: u32| if unix & de == 0 { 0 } else { 1 << vers };
    genre | unix & 0o777 | bit(0o4000, 23) | bit(0o2000, 22) | bit(0o1000, 20)
}

/// Date d'un fichier. Hors des années 0 à 9999, que Go refuse, la plus proche.
pub(crate) fn date(secondes: i64, nanos: i32) -> String {
    const AN_0: i64 = -62_167_219_200;
    let min = Timestamp::from_second(AN_0).unwrap_or(Timestamp::MIN);
    let lue =
        Timestamp::new(secondes, nanos).unwrap_or(if secondes < 0 { min } else { Timestamp::MAX });
    lue.max(min).to_string()
}

/// Nom de fichier tel que restic l'écrit : entre guillemets à la mode de Go,
/// sans les guillemets. Go échappe aussi des caractères UTF-8 qu'il juge
/// invisibles ; les laisser tels quels se relit pareil.
pub(crate) fn citer(nom: &[u8]) -> String {
    let mut texte = String::with_capacity(nom.len());
    for bout in nom.utf8_chunks() {
        for c in bout.valid().chars() {
            match c {
                '"' | '\\' => texte.extend(['\\', c]),
                '\x07' => texte.push_str("\\a"),
                '\x08' => texte.push_str("\\b"),
                '\x0c' => texte.push_str("\\f"),
                '\n' => texte.push_str("\\n"),
                '\r' => texte.push_str("\\r"),
                '\t' => texte.push_str("\\t"),
                '\x0b' => texte.push_str("\\v"),
                '\0'..' ' | '\x7f' => echapper(&mut texte, c as u8),
                _ => texte.push(c),
            }
        }
        for o in bout.invalid() {
            echapper(&mut texte, *o);
        }
    }
    texte
}

fn echapper(texte: &mut String, octet: u8) {
    // Écrire dans une chaîne n'échoue pas.
    let _ = write!(texte, "\\x{octet:02x}");
}

/// Lit un nom écrit par `citer` ou par restic. Rien s'il est mal écrit.
pub(crate) fn nom_lu(texte: &str) -> Option<Vec<u8>> {
    let mut nom = Vec::with_capacity(texte.len());
    let mut suite = texte;
    while let Some(i) = suite.find('\\') {
        nom.extend_from_slice(&suite.as_bytes()[..i]);
        let mut reste = suite[i + 1..].chars();
        let c = reste.next()?;
        suite = reste.as_str();
        let mut hexa = |n: usize| {
            let (chiffres, apres) = suite.split_at_checked(n)?;
            suite = apres;
            let bons = chiffres.bytes().all(|c| c.is_ascii_hexdigit());
            bons.then(|| u32::from_str_radix(chiffres, 16).ok())?
        };
        match c {
            '"' | '\\' => nom.push(c as u8),
            'a' => nom.push(7),
            'b' => nom.push(8),
            'f' => nom.push(12),
            'n' => nom.push(b'\n'),
            'r' => nom.push(b'\r'),
            't' => nom.push(b'\t'),
            'v' => nom.push(11),
            'x' => nom.push(hexa(2)? as u8),
            'u' | 'U' => {
                let lu = char::from_u32(hexa(if c == 'u' { 4 } else { 8 })?)?;
                nom.extend_from_slice(lu.encode_utf8(&mut [0; 4]).as_bytes());
            }
            _ => return None,
        }
    }
    nom.extend_from_slice(suite.as_bytes());
    Some(nom)
}

/// Arbre en cours d'écriture, directement en JSON : les nœuds d'un gros
/// dossier ne sont jamais tous en mémoire à côté de lui.
pub(crate) struct Ecriture(Vec<u8>);

impl Ecriture {
    pub(crate) fn new() -> Self {
        Ecriture(DEBUT.to_vec())
    }

    /// Ajoute le JSON d'un nœud. L'appelant suit l'ordre des noms.
    pub(crate) fn ajouter(&mut self, noeud: &[u8]) {
        if self.0.len() > DEBUT.len() {
            self.0.push(b',');
        }
        self.0.extend_from_slice(noeud);
    }

    /// Taille de l'arbre s'il finissait ici.
    pub(crate) fn taille(&self) -> usize {
        self.0.len() + FIN.len()
    }

    pub(crate) fn finir(mut self) -> Vec<u8> {
        self.0.extend_from_slice(FIN);
        self.0
    }
}

/// Arbre lu nœud par nœud, sans le décoder en entier.
pub(crate) struct Lecture {
    json: Vec<u8>,
    place: usize,
    /// Nœud lu en avance, et son nom.
    tete: Option<(Vec<u8>, Box<Noeud>)>,
}

impl Lecture {
    pub(crate) fn new(json: Vec<u8>) -> Self {
        let mut lecture = Lecture {
            json,
            place: 0,
            tete: None,
        };
        lecture.rembobiner();
        lecture
    }

    pub(crate) fn taille(&self) -> usize {
        self.json.len()
    }

    /// Revient au premier nœud.
    pub(crate) fn rembobiner(&mut self) {
        self.tete = None;
        self.place = if self.json.starts_with(DEBUT) {
            DEBUT.len()
        } else {
            self.json.len()
        };
    }

    /// Nœud suivant. Rien à la fin, ou si la suite est illisible.
    fn suivant(&mut self) -> Option<(Vec<u8>, Box<Noeud>)> {
        let reste = self.json.get(self.place..)?;
        let mut lus = serde_json::Deserializer::from_slice(reste).into_iter::<Box<Noeud>>();
        let noeud = lus.next()?.ok()?;
        // Le nœud, puis une virgule ou la fin de l'arbre.
        self.place += lus.byte_offset() + 1;
        Some((nom_lu(&noeud.name)?, noeud))
    }

    /// Nœud de ce nom. Les noms se demandent dans l'ordre : ceux d'avant sont
    /// passés.
    #[inline(never)]
    pub(crate) fn chercher(&mut self, nom: &[u8]) -> Option<Box<Noeud>> {
        loop {
            if self.tete.is_none() {
                self.tete = self.suivant();
            }
            match self.tete.as_ref()?.0.as_slice().cmp(nom) {
                std::cmp::Ordering::Less => self.tete = None,
                std::cmp::Ordering::Equal => return self.tete.take().map(|(_, n)| n),
                std::cmp::Ordering::Greater => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_quoted_like_restic() {
        for (nom, cite) in [
            (&b"simple"[..], "simple"),
            ("été".as_bytes(), "été"),
            (b"a\"b\\c", r#"a\"b\\c"#),
            (b"\x07\x08\x0c\n\r\t\x0b", r"\a\b\f\n\r\t\v"),
            (b"\x00\x1f\x7f", r"\x00\x1f\x7f"),
            (b"x\xff\xc3(", r"x\xff\xc3("),
            (b"\xed\xa0\x80", r"\xed\xa0\x80"),
            ("\u{fffd}".as_bytes(), "\u{fffd}"),
        ] {
            assert_eq!(citer(nom), cite);
            assert_eq!(nom_lu(cite).unwrap(), nom);
        }
        // Écrit par restic pour une espace insécable et un emoji à part.
        assert_eq!(
            nom_lu(r"a\u00a0\U000e0001").unwrap(),
            "a\u{a0}\u{e0001}".as_bytes()
        );
        for faux in [r"\", r"\x4", r"\x+1", r"\q", r"\ud800", r"\xé"] {
            assert_eq!(nom_lu(faux), None, "{faux}");
        }
    }

    #[test]
    fn dates_stay_within_what_go_accepts() {
        assert_eq!(date(0, 5), "1970-01-01T00:00:00.000000005Z");
        assert_eq!(date(-1, 0), "1969-12-31T23:59:59Z");
        assert_eq!(date(i64::MIN, 0), "0000-01-01T00:00:00Z");
        assert_eq!(date(-70_000_000_000, 0), "0000-01-01T00:00:00Z");
        assert!(date(i64::MAX, 0).starts_with("9999-12-30T"));
    }

    #[test]
    fn tree_is_read_node_by_node() {
        let mut arbre = Ecriture::new();
        for nom in ["a", "b\n", "d"] {
            let noeud = Noeud {
                name: citer(nom.as_bytes()),
                ..Noeud::default()
            };
            arbre.ajouter(&noeud.json().unwrap());
        }
        let taille = arbre.taille();
        let json = arbre.finir();
        assert_eq!(json.len(), taille);
        let mut lu = Lecture::new(json.clone());
        for _ in 0..2 {
            assert!(lu.chercher(b"A").is_none());
            assert!(lu.chercher(b"a").is_some());
            assert!(lu.chercher(b"b\n").is_some());
            assert!(lu.chercher(b"c").is_none());
            assert!(lu.chercher(b"d").is_some());
            assert!(lu.chercher(b"e").is_none());
            lu.rembobiner();
        }
        // Illisible en route : on ne reconnaît plus rien, sans boucler.
        let mut lu = Lecture::new(json[..json.len() - 20].to_vec());
        assert!(lu.chercher(b"d").is_none());
        for vide in [&b"{\"nodes\":[]}\n"[..], b"{\"nodes\":null}", b""] {
            assert!(Lecture::new(vide.to_vec()).chercher(b"a").is_none());
        }
    }
}
