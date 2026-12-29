//! cgroup v2 d'une instance.

use std::fs;
use std::path::{Path, PathBuf};

use crate::RuntimeError;

/// Période CPU (µs) : 1 000 millièmes de cœur = 100 000 µs par période.
const CPU_PERIOD: u64 = 100_000;

/// Un dossier cgroup v2.
#[derive(Debug, Clone)]
pub(crate) struct Cgroup {
    dir: PathBuf,
}

impl Cgroup {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn err(&self, message: impl Into<String>) -> RuntimeError {
        RuntimeError::Cgroup {
            path: self.dir.clone(),
            message: message.into(),
        }
    }

    pub(crate) fn write(&self, file: &str, value: &str) -> Result<(), RuntimeError> {
        fs::write(self.dir.join(file), value)
            .map_err(|e| self.err(format!("écriture de {file} = {value} : {e}")))
    }

    fn read(&self, file: &str) -> Result<String, RuntimeError> {
        fs::read_to_string(self.dir.join(file))
            .map_err(|e| self.err(format!("lecture de {file} : {e}")))
    }

    pub(crate) fn create(&self) -> Result<(), RuntimeError> {
        match fs::create_dir(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(self.err(e.to_string())),
        }
    }

    pub(crate) fn set_limits(
        &self,
        cpu_millis: u32,
        memory: u64,
        pids: u64,
    ) -> Result<(), RuntimeError> {
        self.set_cpu(cpu_millis)?;
        self.write("memory.max", &memory.to_string())?;
        // Pas d'échange : une limite mémoire doit être une vraie limite.
        let _ = self.write("memory.swap.max", "0");
        self.write("pids.max", &pids.to_string())
    }

    pub(crate) fn set_cpu(&self, cpu_millis: u32) -> Result<(), RuntimeError> {
        let v = if cpu_millis == 0 {
            format!("max {CPU_PERIOD}")
        } else {
            format!("{} {CPU_PERIOD}", u64::from(cpu_millis) * CPU_PERIOD / 1000)
        };
        self.write("cpu.max", &v)
    }

    /// Passe après tous les autres pour le processeur. Au mieux : sans ce
    /// réglage, la copie marche aussi bien.
    pub(crate) fn set_last(&self) {
        let _ = self.write("cpu.weight", "1");
    }

    /// Vrai si le noyau a tué un processus d'ici, faute de mémoire.
    pub(crate) fn oom(&self) -> bool {
        let lu = self.read("memory.events").unwrap_or_default();
        lu.lines()
            .any(|l| l.strip_prefix("oom_kill ").is_some_and(|n| n != "0"))
    }

    /// Change `memory.max` ; refuse de descendre sous l'usage courant.
    pub(crate) fn set_memory(&self, memory: u64) -> Result<(), RuntimeError> {
        let current: u64 = self
            .read("memory.current")?
            .trim()
            .parse()
            .map_err(|_| self.err("memory.current illisible"))?;
        if memory < current {
            return Err(RuntimeError::ResizeBelowUsage {
                current,
                requested: memory,
            });
        }
        self.write("memory.max", &memory.to_string())
    }

    pub(crate) fn add_process(&self, pid: u32) -> Result<(), RuntimeError> {
        self.write("cgroup.procs", &pid.to_string())
    }

    /// Processus du cgroup ; erreur si le fichier est illisible.
    pub(crate) fn procs(&self) -> Result<Vec<u32>, RuntimeError> {
        Ok(self
            .read("cgroup.procs")?
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect())
    }

    /// Tue tous les processus (`cgroup.kill`, noyau ≥ 5.14).
    pub(crate) fn kill(&self) -> Result<(), RuntimeError> {
        self.write("cgroup.kill", "1")
    }

    /// Supprime le cgroup (vide).
    pub(crate) fn remove(&self) -> Result<(), RuntimeError> {
        match fs::remove_dir(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(self.err(e.to_string())),
        }
    }
}
