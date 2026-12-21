//! Journal d'audit infalsifiable, chaîné par hachage BLAKE3.
//!
//! Une ligne JSON par entrée. Chaque entrée contient le hachage de la
//! précédente ; toute modification ou suppression casse la chaîne. Toutes les
//! 100 entrées, un point de contrôle (numéro + hachage) est renvoyé à
//! l'appelant pour être inscrit dans l'état Raft, ce qui détecte une
//! troncature de la fin du fichier.
#![forbid(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ruche_config::ObjectKey;
use serde::{Deserialize, Serialize};

/// Nombre d'entrées entre deux points de contrôle.
pub const CHECKPOINT_EVERY: u64 = 100;

/// Résultat d'une action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Réussie.
    Ok,
    /// Refusée (droits, validation).
    Refus,
    /// Échouée (erreur interne).
    Erreur,
}

/// Ce que l'appelant fournit pour une entrée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Moment de l'action.
    pub at: SystemTime,
    /// Qui (`uid:1000`, `ruche`, nom d'identité…).
    pub actor: String,
    /// Quoi (`apply`, `delete`, `unlock`…).
    pub action: String,
    /// Sur quoi : jamais une valeur de secret.
    pub target: String,
    /// Résultat.
    pub outcome: Outcome,
}

impl AuditEntry {
    /// Entrée portant sur un objet : seule sa clé est inscrite, jamais son contenu.
    pub fn for_object(actor: &str, action: &str, key: &ObjectKey, outcome: Outcome) -> Self {
        AuditEntry {
            at: SystemTime::now(),
            actor: actor.to_owned(),
            action: action.to_owned(),
            target: key.to_string(),
            outcome,
        }
    }
}

/// Point de contrôle à inscrire dans l'état.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Numéro de l'entrée (à partir de 1).
    pub seq: u64,
    /// Hachage de cette entrée.
    pub hash: [u8; 32],
}

/// Résultat d'un ajout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendOutcome {
    /// Hachage de l'entrée ajoutée.
    pub hash: [u8; 32],
    /// Présent toutes les 100 entrées.
    pub checkpoint: Option<Checkpoint>,
}

/// Rapport de vérification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyReport {
    /// Entrées vérifiées.
    pub entries: u64,
    /// Hachage de tête.
    pub head: [u8; 32],
}

/// Erreur d'audit.
#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    /// Entrée ou chaîne modifiée.
    #[error("journal d'audit {path} altéré à la ligne {line} : {reason}")]
    Tampered {
        /// Fichier.
        path: PathBuf,
        /// Ligne (à partir de 1).
        line: u64,
        /// Explication.
        reason: &'static str,
    },
    /// Fin du journal supprimée.
    #[error(
        "journal d'audit {path} tronqué : {entries} entrées, le point de contrôle en attend au moins {expected}"
    )]
    Truncated {
        /// Fichier.
        path: PathBuf,
        /// Entrées présentes.
        entries: u64,
        /// Entrées attendues.
        expected: u64,
    },
    /// Entrée/sortie.
    #[error("journal d'audit {path} : {source}")]
    Io {
        /// Fichier.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    seq: u64,
    at_ms: u128,
    actor: String,
    action: String,
    target: String,
    outcome: Outcome,
    prev: String,
    hash: String,
}

fn digest(prev: &[u8; 32], seq: u64, at_ms: u128, e: (&str, &str, &str, Outcome)) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(prev);
    h.update(&seq.to_le_bytes());
    h.update(&at_ms.to_le_bytes());
    for part in [e.0, e.1, e.2] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    h.update(&[e.3 as u8]);
    *h.finalize().as_bytes()
}

/// Journal ouvert en ajout.
#[derive(Debug)]
pub struct AuditLog {
    file: File,
    seq: u64,
    head: [u8; 32],
}

impl AuditLog {
    /// Ouvre (ou crée) le journal et reprend la chaîne à la dernière entrée.
    pub fn open(path: &Path) -> Result<Self, AuditError> {
        let io = |source| AuditError::Io {
            path: path.to_owned(),
            source,
        };
        let (seq, head) = if path.exists() {
            let r = verify(path, None)?;
            (r.entries, r.head)
        } else {
            (0, [0; 32])
        };
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(io)?;
        Ok(AuditLog { file, seq, head })
    }

    /// Ajoute une entrée, écrite et synchronisée sur disque avant de rendre la main.
    pub fn append(&mut self, e: AuditEntry) -> Result<AppendOutcome, std::io::Error> {
        let seq = self.seq + 1;
        let at_ms =
            e.at.duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
        let hash = digest(
            &self.head,
            seq,
            at_ms,
            (&e.actor, &e.action, &e.target, e.outcome),
        );
        let line = Line {
            seq,
            at_ms,
            actor: e.actor,
            action: e.action,
            target: e.target,
            outcome: e.outcome,
            prev: hex::encode(self.head),
            hash: hex::encode(hash),
        };
        let mut text = serde_json::to_string(&line).map_err(std::io::Error::other)?;
        text.push('\n');
        self.file.write_all(text.as_bytes())?;
        self.file.sync_data()?;
        self.seq = seq;
        self.head = hash;
        Ok(AppendOutcome {
            hash,
            checkpoint: seq
                .is_multiple_of(CHECKPOINT_EVERY)
                .then_some(Checkpoint { seq, hash }),
        })
    }
}

/// Vérifie toute la chaîne, et la présence du point de contrôle s'il est fourni.
pub fn verify(path: &Path, checkpoint: Option<Checkpoint>) -> Result<VerifyReport, AuditError> {
    let tampered = |line, reason| AuditError::Tampered {
        path: path.to_owned(),
        line,
        reason,
    };
    let file = File::open(path).map_err(|source| AuditError::Io {
        path: path.to_owned(),
        source,
    })?;
    let mut head = [0u8; 32];
    let mut n = 0u64;
    let mut checkpoint_seen = false;
    for (i, raw) in BufReader::new(file).lines().enumerate() {
        let lineno = i as u64 + 1;
        let raw = raw.map_err(|source| AuditError::Io {
            path: path.to_owned(),
            source,
        })?;
        let l: Line =
            serde_json::from_str(&raw).map_err(|_| tampered(lineno, "ligne illisible"))?;
        if l.seq != lineno || l.prev != hex::encode(head) {
            return Err(tampered(
                lineno,
                "chaîne rompue (ligne supprimée ou insérée)",
            ));
        }
        let h = digest(
            &head,
            l.seq,
            l.at_ms,
            (&l.actor, &l.action, &l.target, l.outcome),
        );
        if l.hash != hex::encode(h) {
            return Err(tampered(lineno, "contenu modifié"));
        }
        if let Some(c) = checkpoint
            && c.seq == l.seq
        {
            if c.hash != h {
                return Err(tampered(lineno, "ne correspond pas au point de contrôle"));
            }
            checkpoint_seen = true;
        }
        head = h;
        n = lineno;
    }
    if let Some(c) = checkpoint
        && !checkpoint_seen
    {
        return Err(AuditError::Truncated {
            path: path.to_owned(),
            entries: n,
            expected: c.seq,
        });
    }
    Ok(VerifyReport { entries: n, head })
}
