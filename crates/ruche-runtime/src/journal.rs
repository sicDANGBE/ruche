//! Taille des journaux d'instance.
//!
//! L'application écrit elle-même dans son fichier, sans passer par le démon :
//! ses lignes survivent à un redémarrage de Ruche. Pour borner ce fichier, le
//! démon rend au disque les blocs du début. L'application n'y perd rien de ce
//! qu'elle écrit au même moment, et la position des lignes gardées ne change
//! pas pour qui les suit.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::fs::FallocateFlags;

/// Fin de journal gardée pour chaque instance.
pub const LOG_KEEP: u64 = 16 << 20;
/// Dépassement toléré, pour ne pas toucher au fichier à chaque ligne.
const SLACK: u64 = 1 << 20;
/// Multiple de la taille de bloc : aucun bloc gardé n'est à moitié effacé.
const ALIGN: u64 = 64 << 10;

/// Rend au disque le début de `path` au-delà des `keep` derniers octets.
/// Vrai si quelque chose a été effacé.
pub fn trim(path: &Path, keep: u64) -> std::io::Result<bool> {
    let meta = std::fs::metadata(path)?;
    let end = meta.len().saturating_sub(keep) / ALIGN * ALIGN;
    if end == 0 || meta.blocks() * 512 <= keep + SLACK {
        return Ok(false);
    }
    let f = OpenOptions::new().write(true).open(path)?;
    let how = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
    rustix::fs::fallocate(&f, how, 0, end)?;
    Ok(true)
}

/// Les `max` derniers octets de `path`, vide s'il est illisible.
pub fn tail(path: &Path, max: u64) -> Vec<u8> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = File::open(path)?;
        let from = f.metadata()?.len().saturating_sub(max);
        f.seek(SeekFrom::Start(from))?;
        let mut out = Vec::new();
        f.take(max).read_to_end(&mut out)?;
        Ok(out)
    };
    read().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn trim_frees_the_beginning_and_keeps_the_end() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("output.log");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .unwrap();
        let used = || std::fs::metadata(&p).unwrap().blocks() * 512;
        let keep = 2 << 20;
        let mut n = 0;
        for round in 0..3 {
            for _ in 0..(5 << 20) / 16 {
                writeln!(f, "{n:015}").unwrap();
                n += 1;
            }
            f.sync_all().unwrap();
            assert!(used() >= 5 << 20, "tour {round}");
            assert!(trim(&p, keep).unwrap());
            assert!(used() <= keep + SLACK, "tour {round} : {}", used());
            assert!(!trim(&p, keep).unwrap(), "rien de plus à rendre");
        }
        // L'écriture continue au même endroit, et la fin est intacte.
        writeln!(f, "fin").unwrap();
        let end = String::from_utf8(tail(&p, keep)).unwrap();
        assert!(!end.contains('\0'));
        assert!(end.ends_with(&format!("{:015}\nfin\n", n - 1)));
        assert!(end.lines().count() as u64 > keep / 16 - 2);
        assert_eq!(tail(&d.path().join("absent"), 10), b"");
    }
}
