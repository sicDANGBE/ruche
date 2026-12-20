//! Mesure du surcoût d'une plateforme (Ruche ou k3s) : RAM et CPU de la VM
//! moins ceux des cgroups des services, échantillonnés pendant une fenêtre.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Valeur `usage_usec` d'un `cpu.stat`.
pub fn parse_cpu_stat(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// Contenu de `memory.current`.
pub fn parse_memory_current(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// Mémoire utilisée de la machine : `MemTotal − MemAvailable`, en octets.
pub fn parse_meminfo_used(text: &str) -> Option<u64> {
    let field = |name: &str| -> Option<u64> {
        let l = text.lines().find(|l| l.starts_with(name))?;
        l.split_whitespace().nth(1)?.parse::<u64>().ok()
    };
    Some(field("MemTotal:")?.saturating_sub(field("MemAvailable:")?) * 1024)
}

/// Un échantillon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Instant, en millisecondes.
    pub t_ms: u64,
    /// Mémoire utilisée de la VM.
    pub total_mem: u64,
    /// Somme des `memory.current` des services.
    pub services_mem: u64,
    /// `usage_usec` du cgroup racine (toute la VM).
    pub total_cpu_usec: u64,
    /// Somme des `usage_usec` des services.
    pub services_cpu_usec: u64,
}

impl Sample {
    /// En-tête CSV.
    pub const CSV_HEADER: &'static str =
        "t_ms,total_mem,services_mem,total_cpu_usec,services_cpu_usec";

    /// Ligne CSV.
    pub fn to_csv(&self) -> String {
        format!(
            "{},{},{},{},{}",
            self.t_ms,
            self.total_mem,
            self.services_mem,
            self.total_cpu_usec,
            self.services_cpu_usec
        )
    }

    /// Lit une ligne CSV.
    pub fn from_csv(line: &str) -> Option<Self> {
        let v: Vec<u64> = line
            .split(',')
            .map(|f| f.trim().parse().ok())
            .collect::<Option<_>>()?;
        let [
            t_ms,
            total_mem,
            services_mem,
            total_cpu_usec,
            services_cpu_usec,
        ] = v[..]
        else {
            return None;
        };
        Some(Self {
            t_ms,
            total_mem,
            services_mem,
            total_cpu_usec,
            services_cpu_usec,
        })
    }
}

/// Lit un échantillon. `root` : racine cgroup v2 ; un cgroup de service
/// absent (instance remplacée) compte pour zéro.
pub fn sample(
    root: &Path,
    meminfo: &Path,
    services: &[PathBuf],
    t_ms: u64,
) -> std::io::Result<Sample> {
    let bad = |what: &Path| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} illisible", what.display()),
        )
    };
    let read = |p: &Path| std::fs::read_to_string(p);
    let cpu = root.join("cpu.stat");
    let total_cpu_usec = parse_cpu_stat(&read(&cpu)?).ok_or_else(|| bad(&cpu))?;
    let total_mem = parse_meminfo_used(&read(meminfo)?).ok_or_else(|| bad(meminfo))?;
    let (mut services_mem, mut services_cpu_usec) = (0, 0);
    for s in services {
        services_mem += read(&s.join("memory.current"))
            .ok()
            .and_then(|t| parse_memory_current(&t))
            .unwrap_or(0);
        services_cpu_usec += read(&s.join("cpu.stat"))
            .ok()
            .and_then(|t| parse_cpu_stat(&t))
            .unwrap_or(0);
    }
    Ok(Sample {
        t_ms,
        total_mem,
        services_mem,
        total_cpu_usec,
        services_cpu_usec,
    })
}

/// Surcoût de la plateforme sur une fenêtre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Overhead {
    /// Médiane de (mémoire de la VM − mémoire des services), en octets.
    pub mem_bytes: u64,
    /// CPU hors services sur la fenêtre, en millièmes de cœur.
    pub cpu_millicores: f64,
}

/// Médiane (moyenne des deux valeurs centrales pour un nombre pair).
pub fn median(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// Surcoût d'un passage. `None` si la fenêtre est nulle.
pub fn overhead(samples: &[Sample]) -> Option<Overhead> {
    let (first, last) = (samples.first()?, samples.last()?);
    // Un compteur de services qui recule : un cgroup a disparu (instance
    // redémarrée), la fenêtre ne mesure plus la même chose.
    if samples
        .windows(2)
        .any(|w| w[1].services_cpu_usec < w[0].services_cpu_usec)
    {
        return None;
    }
    let dt_ms = last.t_ms.checked_sub(first.t_ms).filter(|d| *d > 0)?;
    let mem: Vec<f64> = samples
        .iter()
        .map(|s| s.total_mem.saturating_sub(s.services_mem) as f64)
        .collect();
    let total = last.total_cpu_usec.saturating_sub(first.total_cpu_usec);
    let services = last
        .services_cpu_usec
        .saturating_sub(first.services_cpu_usec);
    // usec de CPU par ms de temps réel = cœurs ; × 1000 → millicœurs.
    let cpu_millicores = total.saturating_sub(services) as f64 / dt_ms as f64;
    Some(Overhead {
        mem_bytes: median(&mem)? as u64,
        cpu_millicores,
    })
}

/// Comparaison au critère : Ruche consomme au moins 2× moins en RAM ET en CPU.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Verdict {
    /// RAM k3s / RAM Ruche.
    pub ram_ratio: f64,
    /// CPU k3s / CPU Ruche.
    pub cpu_ratio: f64,
    /// Critère atteint.
    pub met: bool,
}

/// Verdict du critère.
pub fn verdict(k3s: &Overhead, ruche: &Overhead) -> Verdict {
    let ratio = |a: f64, b: f64| if b <= 0.0 { f64::INFINITY } else { a / b };
    let ram_ratio = ratio(k3s.mem_bytes as f64, ruche.mem_bytes as f64);
    let cpu_ratio = ratio(k3s.cpu_millicores, ruche.cpu_millicores);
    Verdict {
        ram_ratio,
        cpu_ratio,
        met: ram_ratio >= 2.0 && cpu_ratio >= 2.0,
    }
}

fn read_samples(path: &Path) -> std::io::Result<Vec<Sample>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter_map(Sample::from_csv)
        .collect())
}

/// Médiane et écart (max − min) d'une série.
fn stats(v: &[f64]) -> Option<(f64, f64)> {
    let m = median(v)?;
    let max = v.iter().copied().fold(f64::MIN, f64::max);
    let min = v.iter().copied().fold(f64::MAX, f64::min);
    Some((m, max - min))
}

const MIB: f64 = 1024.0 * 1024.0;
const PLATFORMS: [&str; 2] = ["k3s", "ruche"];
/// Phases publiées ; `vm` (VM nue, avant installation) sert de référence.
const PHASES: [&str; 3] = ["vm", "platform", "services"];
/// Phases jugées par le critère.
const JUDGED: [&str; 2] = ["platform", "services"];

/// Lit `<plateforme>-<phase>-<n>.csv` et `<plateforme>-startup.csv` de
/// `dir`, écrit `dir/summary.md` et le renvoie.
pub fn summarize(dir: &Path) -> std::io::Result<String> {
    // (plateforme, phase) → surcoûts des passages
    let mut runs: BTreeMap<(String, String), Vec<Overhead>> = BTreeMap::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in &entries {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".csv") else {
            continue;
        };
        let parts: Vec<&str> = stem.split('-').collect();
        if let [plat, phase, _n] = parts[..]
            && PLATFORMS.contains(&plat)
            && PHASES.contains(&phase)
            && let Some(o) = overhead(&read_samples(p)?)
        {
            runs.entry((plat.into(), phase.into())).or_default().push(o);
        }
    }
    let startup = |plat: &str| -> Vec<f64> {
        std::fs::read_to_string(dir.join(format!("{plat}-startup.csv")))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split(',').nth(1)?.trim().parse().ok())
            .collect()
    };
    let cell = |v: Option<(f64, f64)>, unit_div: f64| match v {
        Some((m, spread)) => (
            format!("{:.0}", m / unit_div),
            format!("{:.0}", spread / unit_div),
        ),
        None => ("—".into(), "—".into()),
    };
    let series = |plat: &str, phase: &str, f: &dyn Fn(&Overhead) -> f64| -> Option<(f64, f64)> {
        let v: Vec<f64> = runs
            .get(&(plat.into(), phase.into()))?
            .iter()
            .map(f)
            .collect();
        stats(&v)
    };
    let mem = |o: &Overhead| o.mem_bytes as f64;
    let cpu = |o: &Overhead| o.cpu_millicores;

    let mut md = String::new();
    let _ = writeln!(md, "# Banc Ruche / k3s\n");
    let _ = writeln!(
        md,
        "Surcoût de la plateforme = VM entière − cgroups des services. Médiane des passages ; écart = max − min. Phase `vm` : VM nue avant installation (système seul), pour référence.\n"
    );
    if let Ok(notes) = std::fs::read_to_string(dir.join("notes.md")) {
        let _ = writeln!(md, "## Conditions\n\n{}\n", notes.trim());
    }
    let _ = writeln!(md, "## RAM (Mio)\n");
    let _ = writeln!(md, "| phase | k3s | Ruche | écart k3s | écart Ruche |");
    let _ = writeln!(md, "|---|---|---|---|---|");
    for phase in PHASES {
        let (k, ks) = cell(series("k3s", phase, &mem), MIB);
        let (r, rs) = cell(series("ruche", phase, &mem), MIB);
        let _ = writeln!(md, "| {phase} | {k} | {r} | {ks} | {rs} |");
    }
    let _ = writeln!(md, "\n## CPU (millicœurs)\n");
    let _ = writeln!(md, "| phase | k3s | Ruche | écart k3s | écart Ruche |");
    let _ = writeln!(md, "|---|---|---|---|---|");
    for phase in PHASES {
        let (k, ks) = cell(series("k3s", phase, &cpu), 1.0);
        let (r, rs) = cell(series("ruche", phase, &cpu), 1.0);
        let _ = writeln!(md, "| {phase} | {k} | {r} | {ks} | {rs} |");
    }
    let _ = writeln!(md, "\n## Démarrage (secondes)\n");
    let _ = writeln!(md, "| phase | k3s | Ruche | écart k3s | écart Ruche |");
    let _ = writeln!(md, "|---|---|---|---|---|");
    let (k, ks) = cell(stats(&startup("k3s")), 1.0);
    let (r, rs) = cell(stats(&startup("ruche")), 1.0);
    let _ = writeln!(md, "| startup | {k} | {r} | {ks} | {rs} |");

    let _ = writeln!(
        md,
        "\n## Critère : au moins 2× moins de RAM et de CPU que k3s\n"
    );
    let _ = writeln!(md, "| phase | RAM k3s/Ruche | CPU k3s/Ruche | critère |");
    let _ = writeln!(md, "|---|---|---|---|");
    let mut all = true;
    for phase in JUDGED {
        let med = |plat: &str| -> Option<Overhead> {
            Some(Overhead {
                mem_bytes: series(plat, phase, &mem)?.0 as u64,
                cpu_millicores: series(plat, phase, &cpu)?.0,
            })
        };
        match (med("k3s"), med("ruche")) {
            (Some(k), Some(r)) => {
                let v = verdict(&k, &r);
                all &= v.met;
                let _ = writeln!(
                    md,
                    "| {phase} | {:.2}× | {:.2}× | {} |",
                    v.ram_ratio,
                    v.cpu_ratio,
                    if v.met { "atteint" } else { "non atteint" }
                );
            }
            _ => {
                all = false;
                let _ = writeln!(
                    md,
                    "| {phase} | — | — | données manquantes ou invalides (instance redémarrée pendant la mesure ?) |"
                );
            }
        }
    }
    let _ = writeln!(
        md,
        "\n**{}**",
        if all {
            "Critère atteint."
        } else {
            "Critère non atteint."
        }
    );
    std::fs::write(dir.join("summary.md"), &md)?;
    Ok(md)
}
