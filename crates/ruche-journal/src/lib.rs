//! Journal du démon : ce que fait Ruche, daté et classé par niveau.
//!
//! Le démon l'écrit lui-même dans son dossier de données, borné en taille :
//! `ruche logs` le montre sans passer par journald, même si le démon ne
//! répond plus. Les mêmes messages, sauf les détails, partent sur la sortie
//! d'erreur.
#![forbid(unsafe_code)]

mod read;

pub use read::Reader;

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Gravité d'un message, de la plus forte à la plus faible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Quelque chose ne marche pas.
    #[serde(rename = "erreur")]
    Error,
    /// À surveiller : Ruche continue.
    #[serde(rename = "avertissement")]
    Warning,
    /// Ce que fait Ruche.
    Info,
    /// Chaque appel et chaque étape.
    Detail,
}

impl Level {
    /// Du plus grave au plus bavard.
    pub const ALL: [Level; 4] = [Level::Error, Level::Warning, Level::Info, Level::Detail];

    /// Nom affiché.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "erreur",
            Level::Warning => "avertissement",
            Level::Info => "info",
            Level::Detail => "detail",
        }
    }

    /// Niveau de ce nom.
    pub fn parse(s: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.as_str() == s)
    }
}

/// Un message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Millisecondes depuis 1970.
    pub at_ms: u64,
    /// Gravité.
    #[serde(rename = "niveau")]
    pub level: Level,
    /// Texte.
    #[serde(rename = "texte")]
    pub text: String,
}

/// Fichier du journal, dans le dossier de données.
pub const MAIN: &str = "ruche.log";
/// Les détails ont le leur : quel que soit le nombre d'appels à l'API, ils ne
/// chassent pas une erreur du journal.
const DETAIL: &str = "ruche-detail.log";
/// Taille d'un fichier ; le précédent est gardé, en `.1`.
const FILE_MAX: u64 = 4 << 20;
/// Un message plus long est coupé.
const TEXT_MAX: usize = 8 << 10;

fn previous(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".1");
    PathBuf::from(p)
}

/// Fichier qui tourne quand il est plein.
#[derive(Debug)]
struct Ring {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
}

fn append(path: &Path) -> std::io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(f)
}

impl Ring {
    fn open(path: PathBuf, max: u64) -> std::io::Result<Ring> {
        let mut file = append(&path)?;
        let mut size = file.metadata()?.len();
        // Ligne coupée par un arrêt brutal : la suivante ne s'y colle pas.
        if size > 0 {
            let mut last = [0];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")?;
                size += 1;
            }
        }
        Ok(Ring {
            path,
            file,
            size,
            max,
        })
    }

    fn write(&mut self, line: &[u8]) -> std::io::Result<()> {
        let len = line.len() as u64;
        if self.size > 0 && self.size + len > self.max {
            std::fs::rename(&self.path, previous(&self.path))?;
            self.file = append(&self.path)?;
            self.size = 0;
        }
        self.file.write_all(line)?;
        self.size += len;
        Ok(())
    }
}

#[derive(Debug)]
struct Journal {
    main: Ring,
    detail: Ring,
}

impl Journal {
    fn open(dir: &Path, max: u64) -> std::io::Result<Journal> {
        Ok(Journal {
            main: Ring::open(dir.join(MAIN), max)?,
            detail: Ring::open(dir.join(DETAIL), max)?,
        })
    }

    fn write(&mut self, e: &Entry) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(e)?;
        line.push(b'\n');
        match e.level {
            Level::Detail => self.detail.write(&line),
            _ => self.main.write(&line),
        }
    }
}

type Relais = Box<dyn Fn(Level, &str) + Send + Sync>;

static RELAIS: OnceLock<Relais> = OnceLock::new();

/// Passe aussi à `relais` chaque message, sauf les détails : pour un programme qui
/// n'a pas accès au dossier de données. Le premier appel compte.
pub fn relayer(relais: impl Fn(Level, &str) + Send + Sync + 'static) {
    let _ = RELAIS.set(Box::new(relais));
}

static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

/// Écrit désormais le journal de ce processus dans `dir`, fins brutales
/// comprises. Sans cet appel, les messages ne vont que sur la sortie d'erreur.
pub fn open(dir: &Path) -> std::io::Result<()> {
    let j = Journal::open(dir, FILE_MAX)?;
    if JOURNAL.set(Mutex::new(j)).is_ok() {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |p| {
            usual(p);
            keep(Level::Error, &format!("arrêt anormal : {p}"));
        }));
    }
    Ok(())
}

/// Garde un message sans l'écrire sur la sortie d'erreur.
pub fn keep(level: Level, text: &str) {
    let Some(j) = JOURNAL.get() else { return };
    let mut j = match j.try_lock() {
        Ok(j) => j,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        // Une panique pendant l'écriture ne doit pas attendre ce même verrou.
        Err(TryLockError::WouldBlock) if std::thread::panicking() => return,
        Err(TryLockError::WouldBlock) => j.lock().unwrap_or_else(|e| e.into_inner()),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let mut end = text.len().min(TEXT_MAX);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let entry = Entry {
        at_ms: now.map_or(0, |d| d.as_millis() as u64),
        level,
        text: text[..end].to_owned(),
    };
    // Disque plein : le message est déjà sur la sortie d'erreur.
    let _ = j.write(&entry);
}

/// Écrit un message : voir [`error!`], [`warn!`], [`info!`] et [`detail!`].
pub fn emit(level: Level, text: &str) {
    if level != Level::Detail {
        let _ = writeln!(std::io::stderr(), "ruche : {text}");
        if let Some(r) = RELAIS.get() {
            r(level, text);
        }
    }
    keep(level, text);
}

/// Quelque chose ne marche pas.
#[macro_export]
macro_rules! error {
    ($($t:tt)*) => { $crate::emit($crate::Level::Error, &format!($($t)*)) };
}

/// À surveiller : Ruche continue.
#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => { $crate::emit($crate::Level::Warning, &format!($($t)*)) };
}

/// Ce que fait Ruche.
#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { $crate::emit($crate::Level::Info, &format!($($t)*)) };
}

/// Chaque appel et chaque étape : gardé, mais pas sur la sortie d'erreur.
#[macro_export]
macro_rules! detail {
    ($($t:tt)*) => { $crate::emit($crate::Level::Detail, &format!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at_ms: u64, level: Level) -> Entry {
        Entry {
            at_ms,
            level,
            text: format!("message {at_ms}"),
        }
    }

    fn times(l: &[Entry]) -> Vec<u64> {
        l.iter().map(|e| e.at_ms).collect()
    }

    #[test]
    fn filters_by_level_and_merges_in_order() {
        let d = tempfile::tempdir().unwrap();
        let mut j = Journal::open(d.path(), FILE_MAX).unwrap();
        let levels = [
            Level::Info,
            Level::Detail,
            Level::Error,
            Level::Detail,
            Level::Warning,
        ];
        for (i, l) in levels.into_iter().enumerate() {
            j.write(&entry(i as u64, l)).unwrap();
        }
        let get = |n, l| times(&Reader::open(d.path(), l, n).unwrap().0);
        assert_eq!(get(9, Level::Error), [2]);
        assert_eq!(get(9, Level::Warning), [2, 4]);
        assert_eq!(get(9, Level::Info), [0, 2, 4]);
        assert_eq!(get(9, Level::Detail), [0, 1, 2, 3, 4]);
        assert_eq!(get(2, Level::Detail), [3, 4]);
        assert_eq!(get(0, Level::Detail), [0; 0]);
        for f in [MAIN, DETAIL] {
            let m = std::fs::metadata(d.path().join(f)).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn stays_bounded_and_details_do_not_evict_errors() {
        let d = tempfile::tempdir().unwrap();
        let mut j = Journal::open(d.path(), 2000).unwrap();
        j.write(&entry(0, Level::Error)).unwrap();
        for i in 1..500 {
            j.write(&entry(i, Level::Detail)).unwrap();
        }
        let sizes = std::fs::read_dir(d.path()).unwrap();
        let total: u64 = sizes.map(|f| f.unwrap().metadata().unwrap().len()).sum();
        assert!(total <= 4 * 2000, "{total}");
        let (all, _) = Reader::open(d.path(), Level::Detail, 1000).unwrap();
        assert_eq!(all[0], entry(0, Level::Error));
        // Le fichier précédent est relu : rien ne manque entre les deux.
        let t = times(&all[1..]);
        assert!(t.len() > 20);
        assert!(t.windows(2).all(|w| w[1] == w[0] + 1), "{t:?}");
        assert_eq!(t.last(), Some(&499));
    }

    #[test]
    fn follows_across_rotation() {
        let d = tempfile::tempdir().unwrap();
        let mut j = Journal::open(d.path(), 2000).unwrap();
        let (first, mut r) = Reader::open(d.path(), Level::Info, 10).unwrap();
        assert!(first.is_empty());
        let mut seen = Vec::new();
        for i in 0..200 {
            j.write(&entry(i, Level::Info)).unwrap();
            if i % 7 == 0 {
                seen.extend(times(&r.more()));
            }
        }
        seen.extend(times(&r.more()));
        assert_eq!(seen, (0..200).collect::<Vec<_>>());
        assert!(r.more().is_empty());
    }

    #[test]
    fn a_cut_line_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(MAIN), "{\"at_ms\":1,\"niv").unwrap();
        let mut j = Journal::open(d.path(), FILE_MAX).unwrap();
        j.write(&entry(2, Level::Info)).unwrap();
        let (all, _) = Reader::open(d.path(), Level::Info, 10).unwrap();
        assert_eq!(times(&all), [2]);
    }
}
