//! Journal d'audit infalsifiable, chaîné par hachage BLAKE3.
//!
//! Une ligne JSON par entrée. Chaque entrée contient le hachage de la
//! précédente ; toute modification ou suppression casse la chaîne. Toutes les
//! 100 entrées, un point de contrôle (numéro + hachage) est renvoyé à
//! l'appelant pour être inscrit dans l'état Raft, ce qui détecte une
//! troncature de la fin du fichier.
#![forbid(unsafe_code)]

pub mod copie;

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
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
    /// Précisions (durée, commande, raison…) : jamais une valeur de secret.
    pub details: Option<serde_json::Value>,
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
            details: None,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendOutcome {
    /// Numéro de l'entrée ajoutée.
    pub seq: u64,
    /// Hachage de l'entrée ajoutée.
    pub hash: [u8; 32],
    /// Présent toutes les 100 entrées.
    pub checkpoint: Option<Checkpoint>,
    /// Ligne écrite, fin de ligne comprise.
    pub line: String,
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

/// Une entrée relue du journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggedEntry {
    /// Numéro (à partir de 1).
    pub seq: u64,
    /// Moment, en millisecondes depuis 1970 (UTC).
    pub at_ms: u64,
    /// Qui.
    pub actor: String,
    /// Quoi.
    pub action: String,
    /// Sur quoi.
    pub target: String,
    /// Résultat.
    pub outcome: Outcome,
    /// Précisions propres à l'action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Line {
    #[serde(flatten)]
    entry: LoggedEntry,
    prev: String,
    hash: String,
}

/// Les détails n'entrent dans le hachage que s'ils existent : les lignes du
/// jalon 1 gardent le leur.
fn digest(prev: &[u8; 32], e: &LoggedEntry) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(prev);
    h.update(&e.seq.to_le_bytes());
    h.update(&u128::from(e.at_ms).to_le_bytes());
    let mut part = |s: &str| {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    part(&e.actor);
    part(&e.action);
    part(&e.target);
    h.update(&[e.outcome as u8]);
    if let Some(d) = &e.details {
        let d = d.to_string();
        h.update(&(d.len() as u64).to_le_bytes());
        h.update(d.as_bytes());
    }
    *h.finalize().as_bytes()
}

/// Journal ouvert en ajout.
#[derive(Debug)]
pub struct AuditLog {
    file: File,
    seq: u64,
    head: [u8; 32],
    len: u64,
    /// Une écriture a échoué : revenir à `len` avant la suivante.
    dirty: bool,
}

impl AuditLog {
    /// Ouvre (ou crée) le journal et reprend la chaîne à la dernière entrée.
    pub fn open(path: &Path) -> Result<Self, AuditError> {
        Self::open_checked(path, None)
    }

    /// Comme [`AuditLog::open`], en exigeant la présence du point de contrôle.
    /// Une dernière ligne inachevée (coupure pendant l'écriture) est retirée :
    /// elle n'a jamais été confirmée.
    pub fn open_checked(path: &Path, checkpoint: Option<Checkpoint>) -> Result<Self, AuditError> {
        use std::os::unix::fs::OpenOptionsExt;
        let io = |source| AuditError::Io {
            path: path.to_owned(),
            source,
        };
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(io)?;
        let mut log = AuditLog {
            file,
            seq: 0,
            head: [0; 32],
            len: 0,
            dirty: false,
        };
        if log.file.metadata().map_err(io)?.is_file() {
            let w = walk(path, u64::MAX, checkpoint, &mut |_, _| {})?;
            if w.unfinished {
                log.file.set_len(w.len).map_err(io)?;
            }
            (log.seq, log.head, log.len) = (w.report.entries, w.report.head, w.len);
        }
        Ok(log)
    }

    /// Taille du journal, en octets, jusqu'à la dernière entrée confirmée.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Dernière entrée confirmée.
    pub fn last(&self) -> Option<Checkpoint> {
        (self.seq > 0).then_some(Checkpoint {
            seq: self.seq,
            hash: self.head,
        })
    }

    /// Vrai si le journal n'a aucune entrée.
    pub fn is_empty(&self) -> bool {
        self.seq == 0
    }

    /// Ajoute une entrée, écrite et synchronisée sur disque avant de rendre la
    /// main. En cas d'échec, rien n'est ajouté, même en partie.
    pub fn append(&mut self, e: AuditEntry) -> Result<AppendOutcome, std::io::Error> {
        if self.dirty {
            self.rollback()?;
        }
        let seq = self.seq + 1;
        let entry = LoggedEntry {
            seq,
            at_ms: e
                .at
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            actor: e.actor,
            action: e.action,
            target: e.target,
            outcome: e.outcome,
            details: e.details,
        };
        let hash = digest(&self.head, &entry);
        let line = Line {
            entry,
            prev: hex::encode(self.head),
            hash: hex::encode(hash),
        };
        let mut text = serde_json::to_string(&line).map_err(std::io::Error::other)?;
        text.push('\n');
        if let Err(e) = self
            .file
            .write_all(text.as_bytes())
            .and_then(|()| self.file.sync_data())
        {
            self.dirty = true;
            let _ = self.rollback();
            return Err(e);
        }
        self.seq = seq;
        self.head = hash;
        self.len += text.len() as u64;
        Ok(AppendOutcome {
            seq,
            hash,
            checkpoint: seq
                .is_multiple_of(CHECKPOINT_EVERY)
                .then_some(Checkpoint { seq, hash }),
            line: text,
        })
    }

    fn rollback(&mut self) -> std::io::Result<()> {
        self.file.set_len(self.len)?;
        self.file.sync_data()?;
        self.dirty = false;
        Ok(())
    }
}

/// Vérifie toute la chaîne, et la présence du point de contrôle s'il est fourni.
pub fn verify(path: &Path, checkpoint: Option<Checkpoint>) -> Result<VerifyReport, AuditError> {
    visit(path, u64::MAX, checkpoint, &mut |_| {})
}

/// Comme [`verify`], en passant chaque entrée à `f`. Seuls les `limit`
/// premiers octets sont lus : le reste est en cours d'écriture.
pub fn visit(
    path: &Path,
    limit: u64,
    checkpoint: Option<Checkpoint>,
    f: &mut dyn FnMut(LoggedEntry),
) -> Result<VerifyReport, AuditError> {
    finie(walk(path, limit, checkpoint, &mut |e, _| f(e))?, path)
}

/// Comme [`visit`], pour le journal d'une autre machine, lu dans `r` ; `nom`
/// ne sert qu'aux messages. Elle peut être piratée : une ligne sans fin
/// n'emplit pas la mémoire.
pub fn visit_from(
    r: &mut dyn BufRead,
    nom: &Path,
    checkpoint: Option<Checkpoint>,
    f: &mut dyn FnMut(LoggedEntry),
) -> Result<VerifyReport, AuditError> {
    finie(
        walk_from(r, nom, LINE_MAX, checkpoint, &mut |e, _| f(e))?,
        nom,
    )
}

/// Plus longue ligne admise d'une autre machine.
const LINE_MAX: u64 = 1 << 20;

fn finie(w: Walk, path: &Path) -> Result<VerifyReport, AuditError> {
    if w.unfinished {
        return Err(AuditError::Tampered {
            path: path.to_owned(),
            line: w.report.entries + 1,
            reason: "ligne inachevée",
        });
    }
    Ok(w.report)
}

/// Lignes gardées au plus par [`fin`], et leur taille.
pub const FIN_LIGNES: usize = 1000;
/// Voir [`FIN_LIGNES`].
pub const FIN_OCTETS: usize = 1 << 20;

/// Fin d'un journal, pour une sauvegarde. Seule, elle ne prouve rien de ce qui
/// la précède : un journal qui la suit doit dire qu'il a été coupé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fin {
    /// Numéro de la dernière entrée.
    pub numero: u64,
    /// Son hachage, en hexadécimal.
    pub hachage: String,
    /// Dernières lignes, telles qu'écrites, de la plus ancienne à la plus récente.
    pub lignes: Vec<String>,
}

impl Fin {
    /// Vrai si les lignes se suivent jusqu'à la dernière entrée.
    pub fn verifier(&self) -> bool {
        let mut avant: Option<(u64, String)> = None;
        for texte in &self.lignes {
            let Ok(l) = serde_json::from_str::<Line>(texte) else {
                return false;
            };
            let suit = match &avant {
                Some((n, h)) => l.entry.seq == n + 1 && l.prev == *h,
                None => l.entry.seq > 0,
            };
            let prev = hex::decode(&l.prev).ok().and_then(|p| p.try_into().ok());
            if !suit || prev.is_none_or(|p| hex::encode(digest(&p, &l.entry)) != l.hash) {
                return false;
            }
            avant = Some((l.entry.seq, l.hash));
        }
        avant.is_none_or(|(n, h)| n == self.numero && h == self.hachage)
    }
}

/// Vérifie tout le journal comme [`visit`], et rend sa fin ; `None` s'il est vide.
pub fn fin(
    path: &Path,
    limit: u64,
    checkpoint: Option<Checkpoint>,
) -> Result<Option<Fin>, AuditError> {
    let (mut lignes, mut taille) = (VecDeque::<String>::new(), 0);
    let w = walk(path, limit, checkpoint, &mut |_, brute| {
        let ligne = String::from_utf8_lossy(brute).trim_end().to_owned();
        taille += ligne.len();
        lignes.push_back(ligne);
        while lignes.len() > FIN_LIGNES || taille > FIN_OCTETS {
            taille -= lignes.pop_front().map_or(0, |l| l.len());
        }
    })?;
    Ok((w.report.entries > 0).then(|| Fin {
        numero: w.report.entries,
        hachage: hex::encode(w.report.head),
        lignes: lignes.into(),
    }))
}

struct Walk {
    report: VerifyReport,
    /// Octets jusqu'à la fin de la dernière ligne complète.
    len: u64,
    unfinished: bool,
}

fn walk(
    path: &Path,
    limit: u64,
    checkpoint: Option<Checkpoint>,
    f: &mut dyn FnMut(LoggedEntry, &[u8]),
) -> Result<Walk, AuditError> {
    let file = File::open(path).map_err(|source| AuditError::Io {
        path: path.to_owned(),
        source,
    })?;
    let mut r = BufReader::new(file.take(limit));
    walk_from(&mut r, path, u64::MAX, checkpoint, f)
}

fn walk_from(
    r: &mut dyn BufRead,
    path: &Path,
    line_max: u64,
    checkpoint: Option<Checkpoint>,
    f: &mut dyn FnMut(LoggedEntry, &[u8]),
) -> Result<Walk, AuditError> {
    let io = |source| AuditError::Io {
        path: path.to_owned(),
        source,
    };
    let mut head = [0u8; 32];
    let (mut n, mut len, mut unfinished) = (0u64, 0u64, false);
    let mut checkpoint_seen = false;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let mut one = (&mut *r).take(line_max);
        let read = one.read_until(b'\n', &mut raw).map_err(io)?;
        if read == 0 {
            break;
        }
        if raw.last() != Some(&b'\n') {
            unfinished = true;
            break;
        }
        let line = n + 1;
        let tampered = |reason| AuditError::Tampered {
            path: path.to_owned(),
            line,
            reason,
        };
        let l: Line = serde_json::from_slice(&raw).map_err(|_| tampered("ligne illisible"))?;
        if l.entry.seq != line || l.prev != hex::encode(head) {
            return Err(tampered("chaîne rompue (ligne supprimée ou insérée)"));
        }
        let h = digest(&head, &l.entry);
        if l.hash != hex::encode(h) {
            return Err(tampered("contenu modifié"));
        }
        if let Some(c) = checkpoint
            && c.seq == line
        {
            if c.hash != h {
                return Err(tampered("ne correspond pas au point de contrôle"));
            }
            checkpoint_seen = true;
        }
        head = h;
        n = line;
        len += read as u64;
        f(l.entry, &raw);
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
    Ok(Walk {
        report: VerifyReport { entries: n, head },
        len,
        unfinished,
    })
}
