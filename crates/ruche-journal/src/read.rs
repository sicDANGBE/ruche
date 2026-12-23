//! Lecture du journal, puis suivi à travers la rotation des fichiers.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::{DETAIL, Entry, Level, MAIN, previous};

/// Fichier ouvert, lu jusqu'ici.
#[derive(Debug)]
struct Open {
    file: BufReader<File>,
    inode: u64,
    /// Début de ligne sans sa fin.
    rest: Vec<u8>,
}

fn open(path: &Path) -> std::io::Result<Option<Open>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(Open {
        inode: file.metadata()?.ino(),
        file: BufReader::new(file),
        rest: vec![],
    }))
}

impl Open {
    /// Messages complets jusqu'à la fin actuelle du fichier.
    fn drain(&mut self, max: Level, mut f: impl FnMut(Entry)) {
        while let Ok(n) = self.file.read_until(b'\n', &mut self.rest)
            && n > 0
            && self.rest.last() == Some(&b'\n')
        {
            if let Ok(e) = serde_json::from_slice::<Entry>(&self.rest)
                && e.level <= max
            {
                f(e);
            }
            self.rest.clear();
        }
    }
}

#[derive(Debug)]
struct Source {
    path: PathBuf,
    now: Option<Open>,
}

impl Source {
    fn start(path: PathBuf, max: Level, n: usize) -> std::io::Result<(VecDeque<Entry>, Source)> {
        let (old, now) = loop {
            let now = open(&path)?;
            let old = open(&previous(&path))?;
            // Rotation entre les deux ouvertures : c'est le même fichier.
            if now.is_none() || now.as_ref().map(|o| o.inode) != old.as_ref().map(|o| o.inode) {
                break (old, now);
            }
        };
        let mut s = Source { path, now };
        let mut last = VecDeque::new();
        for o in [old].iter_mut().chain([&mut s.now]).flatten() {
            o.drain(max, |e| {
                last.push_back(e);
                if last.len() > n {
                    last.pop_front();
                }
            });
        }
        Ok((last, s))
    }

    fn more(&mut self, max: Level, out: &mut Vec<Entry>) {
        if let Some(o) = &mut self.now {
            o.drain(max, |e| out.push(e));
        }
        let inode = std::fs::metadata(&self.path).ok().map(|m| m.ino());
        if inode.is_none() || inode == self.now.as_ref().map(|o| o.inode) {
            return;
        }
        // Dernières lignes de l'ancien fichier, puis le nouveau.
        if let Some(o) = &mut self.now {
            o.drain(max, |e| out.push(e));
        }
        if let Ok(Some(mut o)) = open(&self.path) {
            o.drain(max, |e| out.push(e));
            self.now = Some(o);
        }
    }
}

/// Lecture en cours du journal.
#[derive(Debug)]
pub struct Reader {
    max: Level,
    sources: Vec<Source>,
}

impl Reader {
    /// Les `n` derniers messages de niveau `level` ou plus grave du journal
    /// écrit dans `dir`, et de quoi lire la suite.
    pub fn open(dir: &Path, level: Level, n: usize) -> std::io::Result<(Vec<Entry>, Reader)> {
        let mut names = vec![MAIN];
        if level == Level::Detail {
            names.push(DETAIL);
        }
        let mut all = Vec::new();
        let mut sources = Vec::new();
        for name in names {
            let (last, s) = Source::start(dir.join(name), level, n)?;
            all.extend(last);
            sources.push(s);
        }
        all.sort_by_key(|e| e.at_ms);
        let all = all.split_off(all.len().saturating_sub(n));
        let max = level;
        Ok((all, Reader { max, sources }))
    }

    /// Messages écrits depuis la dernière lecture.
    pub fn more(&mut self) -> Vec<Entry> {
        let mut out = Vec::new();
        for s in &mut self.sources {
            s.more(self.max, &mut out);
        }
        out.sort_by_key(|e| e.at_ms);
        out
    }
}
