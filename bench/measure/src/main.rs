//! `measure sample` : échantillonne la VM et les services ; `measure
//! summarize` : résumé comparatif et verdict du critère.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use measure::{Sample, sample, summarize};

const USAGE: &str = "usage :
  measure sample --services FICHIER [--interval S] [--duration S] [--cgroup-root DIR]
      FICHIER : un dossier cgroup de service par ligne, relu à chaque échantillon.
      Écrit le CSV sur la sortie standard.
  measure summarize DOSSIER
      Lit <plateforme>-<phase>-<n>.csv et <plateforme>-startup.csv, écrit DOSSIER/summary.md.";

fn services(file: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn run_sample(args: &[String]) -> Result<(), String> {
    let mut file = None;
    let (mut interval, mut duration) = (5u64, 600u64);
    let mut root = PathBuf::from("/sys/fs/cgroup");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().ok_or(format!("{a} : valeur manquante"));
        match a.as_str() {
            "--services" => file = Some(PathBuf::from(val()?)),
            "--interval" => interval = val()?.parse().map_err(|e| format!("{a} : {e}"))?,
            "--duration" => duration = val()?.parse().map_err(|e| format!("{a} : {e}"))?,
            "--cgroup-root" => root = PathBuf::from(val()?),
            other => return Err(format!("option inconnue {other}")),
        }
    }
    let file = file.ok_or("--services requis")?;
    let start = Instant::now();
    println!("{}", Sample::CSV_HEADER);
    let meminfo = Path::new("/proc/meminfo");
    let mut next = Duration::ZERO;
    while next <= Duration::from_secs(duration) {
        let wait = next.saturating_sub(start.elapsed());
        std::thread::sleep(wait);
        let t_ms = start.elapsed().as_millis() as u64;
        let s = sample(&root, meminfo, &services(&file), t_ms).map_err(|e| e.to_string())?;
        println!("{}", s.to_csv());
        next += Duration::from_secs(interval.max(1));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("sample") => run_sample(&args[1..]),
        Some("summarize") if args.len() == 2 => summarize(Path::new(&args[1]))
            .map(|md| print!("{md}"))
            .map_err(|e| e.to_string()),
        _ => Err(USAGE.into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("erreur : {e}");
            ExitCode::FAILURE
        }
    }
}
