//! Arbres : la description d'un dossier, au format JSON de restic. Un nœud par
//! fichier, triés par nom, octet par octet.

use std::fmt::{self, Write};
use std::marker::PhantomData;
use std::ops::Range;

use data_encoding::BASE64;
use jiff::Timestamp;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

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

/// Attributs d'un fichier, au plus. Le noyau en liste moins de 9400 : leurs
/// noms tiennent dans 64 Kio.
pub(crate) const MAX_NOMBRE_ATTRIBUTS: usize = 10_000;

/// Lit une liste et n'en garde que les `N` premiers. `null` est une liste vide.
pub(crate) fn au_plus<'de, const N: usize, T, D>(d: D) -> Result<Vec<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    struct Lecteur<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Lecteur<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("une liste")
        }
        fn visit_unit<E>(self) -> Result<Vec<T>, E> {
            Ok(Vec::new())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut suite: A) -> Result<Vec<T>, A::Error> {
            let mut liste = Vec::new();
            while liste.len() < N {
                let Some(un) = suite.next_element()? else {
                    return Ok(liste);
                };
                liste.push(un);
            }
            while suite.next_element::<IgnoredAny>()?.is_some() {}
            Ok(liste)
        }
    }
    d.deserialize_any(Lecteur::<T, N>(PhantomData))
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
    /// Un de plus que `MAX_NOMBRE_ATTRIBUTS` : il y en avait trop.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "au_plus::<{ MAX_NOMBRE_ATTRIBUTS + 1 }, _, _>"
    )]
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
    /// Dossier dont on ne connaît que le contenu.
    pub(crate) fn dossier(arbre: Empreinte) -> Self {
        Noeud {
            genre: Genre::Dossier,
            subtree: Some(arbre),
            ..Noeud::default()
        }
    }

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

/// L'inverse de `mode`, sans le genre.
pub(crate) fn mode_unix(go: u32) -> u32 {
    let bit = |de: u32, vers: u32| if go & 1 << de == 0 { 0 } else { vers };
    go & 0o777 | bit(23, 0o4000) | bit(22, 0o2000) | bit(20, 0o1000)
}

/// Date d'un fichier. Hors des années 0 à 9999, que Go refuse, la plus proche.
pub(crate) fn date(secondes: i64, nanos: i32) -> String {
    const AN_0: i64 = -62_167_219_200;
    let min = Timestamp::from_second(AN_0).unwrap_or(Timestamp::MIN);
    let lue =
        Timestamp::new(secondes, nanos).unwrap_or(if secondes < 0 { min } else { Timestamp::MAX });
    lue.max(min).to_string()
}

/// Lit une date écrite par `date` ou par restic, en secondes et nanosecondes.
/// Ces dernières ne sont jamais négatives.
pub(crate) fn instant(texte: &str) -> Option<(i64, i64)> {
    let nanos = texte.parse::<Timestamp>().ok()?.as_nanosecond();
    let secondes = i64::try_from(nanos.div_euclid(1_000_000_000)).ok()?;
    Some((secondes, nanos.rem_euclid(1_000_000_000) as i64))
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

/// La suite d'un arbre ne se lit pas.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Illisible;

/// Arbre lu nœud par nœud, sans le décoder en entier.
pub(crate) struct Lecture {
    json: Vec<u8>,
    place: usize,
    /// Où est écrit le dernier nœud lu.
    dernier: Range<usize>,
    /// Nœud lu en avance, et son nom.
    tete: Option<(Vec<u8>, Box<Noeud>)>,
}

impl Lecture {
    pub(crate) fn new(json: Vec<u8>) -> Self {
        let mut lecture = Lecture {
            json,
            place: 0,
            dernier: 0..0,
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

    /// Nœud suivant, ou rien à la fin.
    pub(crate) fn suivant(&mut self) -> Result<Option<Box<Noeud>>, Illisible> {
        let reste = self.json.get(self.place..).unwrap_or_default();
        match reste.first() {
            Some(b']') => return Ok(None),
            // restic écrit ainsi un dossier vide, selon sa version.
            None if self.json.starts_with(b"{\"nodes\":null") => return Ok(None),
            _ => {}
        }
        let mut lus = serde_json::Deserializer::from_slice(reste).into_iter::<Box<Noeud>>();
        let noeud = lus.next().and_then(Result::ok).ok_or(Illisible)?;
        let taille = lus.byte_offset();
        self.dernier = self.place..self.place + taille;
        self.place += match reste.get(taille) {
            Some(b',') => taille + 1,
            Some(b']') => taille,
            _ => return Err(Illisible),
        };
        Ok(Some(noeud))
    }

    /// JSON du dernier nœud rendu par `suivant`.
    pub(crate) fn dernier(&self) -> &[u8] {
        &self.json[self.dernier.clone()]
    }

    /// Nœud de ce nom. Rien aussi si la suite est illisible. Les noms se
    /// demandent dans l'ordre : ceux d'avant sont passés.
    #[inline(never)]
    pub(crate) fn chercher(&mut self, nom: &[u8]) -> Option<Box<Noeud>> {
        loop {
            if self.tete.is_none() {
                let noeud = self.suivant().ok().flatten()?;
                self.tete = Some((nom_lu(&noeud.name)?, noeud));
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
    fn dates_and_modes_are_read_back() {
        for (s, n) in [(0, 0), (1_798_000_000, 5), (-1, 0), (-86_401, 999_999_999)] {
            assert_eq!(instant(&date(s, n)), Some((s, n.into())));
        }
        // Écrite par restic, à l'heure locale.
        assert_eq!(
            instant("1970-01-01T01:00:00.5+01:00"),
            Some((0, 500_000_000))
        );
        assert_eq!(instant("hier"), None);
        for unix in [0o644, 0o7777, 0o4711, 0o2750, 0o1777] {
            for genre in [Genre::Fichier, Genre::Dossier, Genre::Caractere] {
                assert_eq!(mode_unix(mode(unix, genre)), unix);
            }
        }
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
        while let Ok(noeud) = lu.suivant() {
            assert!(noeud.is_some(), "une coupure n'est pas la fin");
        }
        for vide in [&b"{\"nodes\":[]}\n"[..], b"{\"nodes\":null}"] {
            let mut lu = Lecture::new(vide.to_vec());
            assert!(lu.chercher(b"a").is_none());
            assert!(matches!(lu.suivant(), Ok(None)));
        }
        for faux in [&b""[..], b"{}", b"{\"nodes\":[", b"{\"nodes\":[3]}"] {
            let mut lu = Lecture::new(faux.to_vec());
            assert!(lu.suivant().is_err());
        }
    }
}
