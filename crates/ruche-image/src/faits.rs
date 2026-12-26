//! Faits relevés dans une couche au moment où on la lit.
//!
//! L'extraction retire setuid et capacités de fichier, et une couche du
//! dessus peut cacher un secret : après coup, le magasin ne permet plus de
//! savoir ce que l'image contenait. On le note donc au passage. Un secret
//! trouvé n'est décrit que par son chemin et son genre, jamais par sa valeur.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::extract::is_file;

/// Fichier d'essai d'une bibliothèque publiée : tout le monde l'a déjà, ce
/// n'est le secret de personne.
pub(crate) fn published(path: &str) -> bool {
    let mut parts = path.split('/').rev().skip(1);
    let mut tests = false;
    parts.any(|p| {
        tests |= ["test", "tests", "__tests__", "fixtures"].contains(&p);
        tests && ["node_modules", "site-packages", "dist-packages"].contains(&p)
    })
}

/// À augmenter quand la recherche change : les faits d'avant sont refaits.
const VERSION: u32 = 1;
/// Octets lus au plus dans chaque fichier pour y chercher un secret.
const MAX_SCAN: u64 = 1024 * 1024;

/// Secret trouvé dans une couche.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretHit {
    /// Chemin absolu dans l'image.
    pub path: String,
    /// Genre de secret, en clair (« clé privée PEM »).
    pub motif: String,
}

/// Ce qu'une couche contenait avant nettoyage. Chemins absolus, triés.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerFacts {
    /// Fichiers setuid ou setgid.
    pub setuid: Vec<String>,
    /// Fichiers portant des capacités.
    pub file_caps: Vec<String>,
    /// Fichiers et dossiers inscriptibles par tous, hors `/tmp` et `/var/tmp`.
    pub world_writable: Vec<String>,
    /// Secrets reconnus.
    pub secrets: Vec<SecretHit>,
    /// Toutes les entrées portent la même date.
    pub fixed_time: bool,
    #[serde(default)]
    version: u32,
}

impl LayerFacts {
    /// Relit des faits rangés ; `None` s'ils sont illisibles ou d'une version précédente.
    pub(crate) fn from_json(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice::<Self>(bytes)
            .ok()
            .filter(|f| f.version == VERSION)
    }
}

/// Entrée de la couche, chemin déjà normalisé.
pub(crate) struct Entry<'a> {
    pub path: &'a Path,
    pub kind: tar::EntryType,
    pub mode: u32,
    pub mtime: Option<u64>,
    pub caps: bool,
    /// Cible normalisée d'un lien physique.
    pub link: Option<&'a Path>,
}

/// Rassemble les faits au fil des entrées.
#[derive(Default)]
pub(crate) struct Collector {
    setuid: BTreeSet<String>,
    file_caps: BTreeSet<String>,
    world_writable: BTreeSet<String>,
    secrets: BTreeMap<String, BTreeSet<&'static str>>,
    mtimes: BTreeSet<Option<u64>>,
}

fn absolute(p: &Path) -> String {
    format!("/{}", p.to_string_lossy())
}

impl Collector {
    pub(crate) fn entry(&mut self, e: &Entry) {
        use tar::EntryType as T;
        let file = is_file(e.kind);
        // Le reste n'est pas posé à l'extraction, donc ne remplace rien.
        if !file && !matches!(e.kind, T::Directory | T::Symlink | T::Link) {
            return;
        }
        let path = absolute(e.path);
        // Deux dates suffisent pour savoir qu'elles diffèrent.
        if self.mtimes.len() < 2 {
            self.mtimes.insert(e.mtime);
        }
        // Une entrée remplace la précédente de même nom.
        for set in [
            &mut self.setuid,
            &mut self.file_caps,
            &mut self.world_writable,
        ] {
            let linked = e.link.is_some_and(|l| set.contains(&absolute(l)));
            set.remove(&path);
            if linked {
                set.insert(path.clone());
            }
        }
        if !file && e.kind != T::Directory {
            return;
        }
        if file && e.mode & 0o6000 != 0 {
            self.setuid.insert(path.clone());
        }
        if file && e.caps {
            self.file_caps.insert(path.clone());
        }
        let tmp = e.path.starts_with("tmp") || e.path == Path::new("var/tmp");
        if e.mode & 0o002 != 0 && !tmp {
            self.world_writable.insert(path);
        }
    }

    /// Cherche des secrets dans le début d'un fichier.
    fn content(&mut self, path: &Path, head: &[u8]) {
        let name = by_name(path, head);
        let found: Vec<_> = name.into_iter().chain(by_content(head)).collect();
        if !found.is_empty() {
            self.secrets
                .entry(absolute(path))
                .or_default()
                .extend(found);
        }
    }

    pub(crate) fn finish(self) -> LayerFacts {
        LayerFacts {
            setuid: self.setuid.into_iter().collect(),
            file_caps: self.file_caps.into_iter().collect(),
            world_writable: self.world_writable.into_iter().collect(),
            secrets: self
                .secrets
                .into_iter()
                .flat_map(|(path, motifs)| {
                    motifs.into_iter().map(move |m| SecretHit {
                        path: path.clone(),
                        motif: m.to_string(),
                    })
                })
                .collect(),
            fixed_time: self.mtimes.len() < 2,
            version: VERSION,
        }
    }

    /// Recopie un fichier vers `out` en examinant son début.
    pub(crate) fn copy(
        &mut self,
        path: &Path,
        from: &mut impl Read,
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        let mut head = Vec::new();
        from.by_ref().take(MAX_SCAN).read_to_end(&mut head)?;
        self.content(path, &head);
        out.write_all(&head)?;
        std::io::copy(from, out)?;
        Ok(())
    }
}

/// Secret reconnu à son emplacement.
fn by_name(path: &Path, head: &[u8]) -> Option<&'static str> {
    if head.is_empty() {
        return None;
    }
    let text = || String::from_utf8_lossy(head);
    let is = |p: &str| path.ends_with(p);
    if is(".env") {
        Some("fichier .env")
    } else if is("id_rsa") || is("id_ed25519") {
        Some("clé SSH privée")
    } else if is(".git-credentials") {
        Some("identifiants git")
    } else if is(".aws/credentials") {
        Some("identifiants AWS")
    } else if is(".npmrc") {
        // `${NPM_TOKEN}` renvoie à une variable : rien n'est écrit dans l'image.
        text()
            .lines()
            .filter_map(|l| l.split_once("_authToken"))
            .map(|(_, v)| v.trim_start_matches([' ', '=']).trim())
            .any(|v| !v.is_empty() && !v.starts_with("${"))
            .then_some("jeton npm")
    } else if is(".docker/config.json") {
        let auths = serde_json::from_slice::<serde_json::Value>(head)
            .ok()
            .and_then(|v| v.get("auths")?.as_object().map(|o| !o.is_empty()));
        auths
            .unwrap_or_else(|| text().contains("\"auths\""))
            .then_some("identifiants de registre Docker")
    } else {
        None
    }
}

/// Vrai si `s` commence par `n` octets acceptés par `ok`. On ne regarde jamais
/// plus loin : un fichier hostile rendrait sinon la recherche interminable.
fn starts(s: &[u8], n: usize, ok: impl Fn(u8) -> bool) -> bool {
    s.len() >= n && s[..n].iter().all(|b| ok(*b))
}

/// Secrets reconnus à leur forme. Le préfixe seul ne suffit pas : les
/// programmes qui savent lire ces secrets le contiennent aussi.
pub(crate) fn by_content(data: &[u8]) -> BTreeSet<&'static str> {
    let mut out = BTreeSet::new();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let token = |b: u8| word(b) || b == b'-';
    for (i, b) in data.iter().enumerate() {
        let s = &data[i..];
        let start = i == 0 || !word(data[i - 1]);
        match b {
            b'-' if s.starts_with(b"-----BEGIN ") && private_key(s) => {
                out.insert("clé privée PEM");
            }
            b'A' if start && s.starts_with(b"AKIA") => {
                let key = starts(s, 20, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
                // `…EXAMPLE` : clé de la documentation d'AWS.
                if key && !s.get(20).is_some_and(|b| word(*b)) && !s[..20].ends_with(b"EXAMPLE") {
                    out.insert("clé d'accès AWS");
                }
            }
            b'g' if start
                && ((s.starts_with(b"ghp_")
                    && starts(&s[4..], 36, |b| b.is_ascii_alphanumeric()))
                    || (s.starts_with(b"github_pat_") && starts(&s[11..], 22, word))) =>
            {
                out.insert("jeton GitHub");
            }
            b'g' if start && s.starts_with(b"glpat-") && starts(&s[6..], 20, token) => {
                out.insert("jeton GitLab");
            }
            b'x' if start
                && (s.starts_with(b"xoxb-") || s.starts_with(b"xoxp-"))
                && starts(&s[5..], 20, token) =>
            {
                out.insert("jeton Slack");
            }
            _ => {}
        }
    }
    out
}

/// `s` commence par `-----BEGIN ` : clé privée suivie d'un vrai contenu ?
fn private_key(s: &[u8]) -> bool {
    const END: &[u8] = b"PRIVATE KEY-----";
    let head = &s[..s.len().min(64)];
    let Some(at) = head.windows(END.len()).position(|w| w == END) else {
        return false;
    };
    // Une clé chiffrée a d'abord quelques lignes d'en-tête.
    let body = &s[at + END.len()..];
    let body = &body[..body.len().min(256)];
    let b64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=".contains(&b);
    body.split(|b| !b64(*b)).any(|w| w.len() >= 40)
}
