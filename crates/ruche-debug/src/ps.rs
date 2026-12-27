//! Processus d'une instance, sans leurs arguments.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Un processus. Jamais ses arguments ni son environnement : ils peuvent
/// contenir des secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    /// Pid vu du conteneur.
    pub pid: u32,
    /// Nom du programme (15 caractères au plus).
    pub name: String,
    /// Utilisateur vu du conteneur.
    pub uid: u32,
    /// CPU consommé, en millisecondes.
    pub cpu_ms: u64,
    /// Mémoire résidente, en octets.
    pub rss: u64,
}

/// Coups d'horloge par seconde dans `/proc` (fixe depuis Linux 2.6).
const HZ: u64 = 100;

fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(str::trim)
}

/// Lit un processus dans `proc_root` ; `None` s'il vient de finir.
/// `first_uid` : uid hôte qui vaut 0 dans le conteneur.
pub fn read(proc_root: &Path, host_pid: u32, first_uid: u32) -> Option<Proc> {
    let dir = proc_root.join(host_pid.to_string());
    let status = std::fs::read_to_string(dir.join("status")).ok()?;
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let uid: u32 = field(&status, "Uid")?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    // Le nom, entre parenthèses, peut lui-même en contenir : on part de la fin.
    let after: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks: u64 = after.get(11)?.parse::<u64>().ok()? + after.get(12)?.parse::<u64>().ok()?;
    let rss = field(&status, "VmRSS")
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    Some(Proc {
        pid: field(&status, "NSpid")?
            .split_whitespace()
            .last()?
            .parse()
            .ok()?,
        name: field(&status, "Name")?.to_owned(),
        uid: uid.checked_sub(first_uid).unwrap_or(65_534),
        cpu_ms: ticks * 1000 / HZ,
        rss: rss * 1024,
    })
}

/// Vrai si le programme intercepte le signal `n`, d'après son `status`.
pub fn catches(status: &str, n: u32) -> bool {
    field(status, "SigCgt")
        .and_then(|m| u64::from_str_radix(m, 16).ok())
        .is_some_and(|m| (1..=64).contains(&n) && m >> (n - 1) & 1 == 1)
}

/// Vrai si un traceur tient ce fil, d'après son `status`.
pub fn traced(status: &str) -> bool {
    field(status, "TracerPid").is_some_and(|p| p != "0")
}

/// Vrai si le processus est arrêté par un signal, d'après son `status`.
pub fn stopped(status: &str) -> bool {
    field(status, "State").is_some_and(|s| s.starts_with('T'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "Name:\tnode (web)\nState:\tS (sleeping)\nPPid:\t41\nUid:\t166536\t166536\t166536\t166536\nNSpid:\t42\t2\nVmRSS:\t    2048 kB\nSigCgt:\t0000000000000004\n";
    const STAT: &str =
        "42 (node (web)) S 41 42 42 0 -1 4194560 100 0 0 0 150 50 0 0 20 0 1 0 100 1000000 512";

    #[test]
    fn ps_has_no_arguments() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("42");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("status"), STATUS).unwrap();
        std::fs::write(p.join("stat"), STAT).unwrap();
        std::fs::write(p.join("cmdline"), "node\0--mot-de-passe=x\0").unwrap();
        let got = read(d.path(), 42, 165_536).unwrap();
        let want = Proc {
            pid: 2,
            name: "node (web)".into(),
            uid: 1000,
            cpu_ms: 2000,
            rss: 2048 * 1024,
        };
        assert_eq!(got, want);
        assert!(
            !serde_json::to_string(&got)
                .unwrap()
                .contains("mot-de-passe")
        );
        assert_eq!(read(d.path(), 43, 0), None);
    }

    #[test]
    fn traced_and_stopped() {
        assert!(traced("TracerPid:\t812\n") && !traced("TracerPid:\t0\n"));
        assert!(!traced(STATUS) && !stopped(STATUS));
        assert!(stopped("State:\tT (stopped)\n"));
        assert!(!stopped("State:\tt (tracing stop)\n"));
    }

    #[test]
    fn caught_signals() {
        assert!(catches(STATUS, 3));
        assert!(!catches(STATUS, 2));
        assert!(!catches(STATUS, 0));
        assert!(!catches("Name:\tx\n", 3));
    }
}
