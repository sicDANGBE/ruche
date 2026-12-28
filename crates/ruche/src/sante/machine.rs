//! Ce que `doctor` lit sur la machine, sans jamais rester figé.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Temps laissé à une commande ou à une lecture de disque.
pub const DELAI: Duration = Duration::from_secs(5);
/// Absents du PATH de certains `sudo` et `su`.
const SBIN: &str = ":/usr/local/sbin:/usr/sbin:/sbin";

/// Ce qu'une commande a rendu. `smartctl`, par exemple, sort en erreur avec
/// une réponse complète.
#[derive(Debug, Clone, Default)]
pub struct Sortie {
    pub code: i32,
    pub texte: String,
}

/// Lance `cmd` ; passé `delai`, la tue et l'abandonne. Une lecture sur un
/// disque mourant résiste à `kill -9` : ne jamais attendre sa fin.
pub fn borne(mut cmd: Command, delai: Duration) -> Result<Sortie, String> {
    let nom = cmd.get_program().to_string_lossy().into_owned();
    let mut fils = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("`{nom}` n'est pas installé"),
            _ => format!("`{nom}` : {e}"),
        })?;
    let (tx, rx) = mpsc::channel();
    if let Some(mut sortie) = fils.stdout.take() {
        std::thread::spawn(move || {
            let mut lu = Vec::new();
            let _ = sortie.read_to_end(&mut lu);
            let _ = tx.send(lu);
        });
    }
    let debut = Instant::now();
    let fige = |fils: &mut std::process::Child| {
        let _ = fils.kill();
        // Sans quoi un fils vraiment mort resterait zombie.
        std::thread::sleep(Duration::from_millis(20));
        let _ = fils.try_wait();
        Err(format!("`{nom}` ne répond pas"))
    };
    let Ok(lu) = rx.recv_timeout(delai) else {
        return fige(&mut fils);
    };
    loop {
        match fils.try_wait() {
            Ok(Some(s)) => {
                return Ok(Sortie {
                    code: s.code().unwrap_or(-1),
                    texte: String::from_utf8_lossy(&lu).into_owned(),
                });
            }
            Ok(None) if debut.elapsed() < delai => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => return fige(&mut fils),
            Err(e) => return Err(format!("`{nom}` : {e}")),
        }
    }
}

/// La machine examinée ; en test, un dossier et des réponses préparées.
#[derive(Debug, Default)]
pub struct Machine {
    racine: PathBuf,
    /// Lancé par root : le reste ne voit ni le noyau ni les disques.
    pub root: bool,
    /// Interroger les disques eux-mêmes (`smartctl`), ce qui les réveille.
    pub smart: bool,
    #[cfg(test)]
    pub reponses: Option<std::collections::BTreeMap<String, Result<Sortie, String>>>,
}

impl Machine {
    pub fn ici() -> Self {
        Machine {
            racine: "/".into(),
            root: nix::unistd::geteuid().is_root(),
            smart: true,
            #[cfg(test)]
            reponses: None,
        }
    }

    #[cfg(test)]
    pub fn fausse(racine: &Path) -> Self {
        Machine {
            racine: racine.into(),
            root: true,
            smart: true,
            reponses: Some(Default::default()),
        }
    }

    #[cfg(test)]
    pub fn repond(&mut self, ligne: &str, r: Result<&str, &str>) {
        let r = match r {
            Ok(t) => Ok(Sortie {
                code: 0,
                texte: t.into(),
            }),
            Err(e) => Err(e.to_owned()),
        };
        self.reponses
            .get_or_insert_default()
            .insert(ligne.into(), r);
    }

    /// `p` est absolu. Pour `/proc`, `/sys` et `/etc` seulement : un fichier
    /// d'un disque de données passe par [`Machine::sonder`].
    pub fn chemin(&self, p: &str) -> PathBuf {
        self.racine.join(p.trim_start_matches('/'))
    }

    pub fn lire(&self, p: &str) -> Option<String> {
        let s = std::fs::read_to_string(self.chemin(p)).ok()?;
        Some(s.trim_end().to_owned())
    }

    pub fn lancer(&self, cmd: &str, args: &[&str]) -> Result<Sortie, String> {
        #[cfg(test)]
        if let Some(r) = &self.reponses {
            let ligne = [&[cmd], args].concat().join(" ");
            let absente = || Err(format!("`{cmd}` n'est pas installé"));
            return r.get(&ligne).cloned().unwrap_or_else(absente);
        }
        let mut c = Command::new(cmd);
        let mut path = std::env::var_os("PATH").unwrap_or_default();
        path.push(SBIN);
        c.args(args).env("PATH", path).env("LC_ALL", "C");
        borne(c, DELAI)
    }

    /// Lit `p` dans un processus à part.
    pub fn sonder(&self, quoi: Quoi, p: &Path) -> Result<Sonde, String> {
        let args = ["__sante", quoi.mot(), &p.to_string_lossy()].map(str::to_owned);
        let args = args.each_ref().map(String::as_str);
        #[cfg(test)]
        let moi = "ruche";
        // Marche encore après une mise à jour, quand ce binaire a été remplacé.
        #[cfg(not(test))]
        let moi = "/proc/self/exe";
        let r = self.lancer(moi, &args);
        let texte = r.map_err(|_| "le disque ne répond pas".to_owned())?.texte;
        serde_json::from_str(&texte).map_err(|_| "la lecture a échoué".to_owned())
    }

    /// Secondes depuis 1970.
    pub fn maintenant(&self) -> u64 {
        let d = SystemTime::now().duration_since(UNIX_EPOCH);
        d.map_or(0, |d| d.as_secs())
    }
}

/// Ce que lit un processus à part.
#[derive(Debug, Clone, Copy)]
pub enum Quoi {
    /// Le dossier de données de Ruche.
    Dossier,
    /// Le fichier qui lui sert de disque.
    Fichier,
}

impl Quoi {
    fn mot(self) -> &'static str {
        match self {
            Quoi::Dossier => "dossier",
            Quoi::Fichier => "fichier",
        }
    }
}

/// Ce qu'il a lu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sonde {
    /// Rien à cet endroit.
    pub absent: bool,
    /// Place libre et utilisable du système de fichiers, en octets.
    pub libre: u64,
    pub total: u64,
    /// Fichier : ce qu'il lui reste à prendre sur son disque.
    pub a_prendre: u64,
    /// Pourquoi une lecture a échoué.
    pub illisible: Option<String>,
    /// Dernières erreurs du journal de Ruche.
    pub erreurs: Vec<ruche_journal::Entry>,
    /// Compteurs des câbles, au dernier contrôle régulier.
    pub crc: BTreeMap<String, super::disque::Crc>,
}

/// Compteurs gardés par les contrôles réguliers, dans le dossier de données.
pub const MEMOIRE: &str = "sante.json";

/// `ruche __sante dossier|fichier|ronde|ronde-smart <chemin>`, la ronde qui
/// interroge aussi le démon (`… <chemin> <socket>`), et ce que
/// demandent les autres machines.
pub fn sonde_main(args: &[String]) -> std::process::ExitCode {
    match args {
        [q, data, api] if q == "distant" => {
            return super::distant::examen_main(Path::new(data), Path::new(api));
        }
        [q, data, socket] if q.starts_with("ronde") => {
            let socket = Some(Path::new(socket));
            return super::ronde::tour_main(Path::new(data), q == "ronde-smart", socket);
        }
        [q, sites] if q == "sites" => return super::distant::essai_main(sites),
        _ => {}
    }
    let [quoi, chemin] = args else {
        return std::process::ExitCode::FAILURE;
    };
    let p = Path::new(chemin);
    if quoi.starts_with("ronde") {
        return super::ronde::tour_main(p, quoi == "ronde-smart", None);
    }
    let mut s = Sonde::default();
    match rustix::fs::statvfs(p) {
        Ok(v) => {
            s.libre = v.f_bavail * v.f_frsize;
            // Comme `df` et `ruche disque` : sans la réserve de root.
            let pris = v.f_blocks.saturating_sub(v.f_bfree);
            s.total = (pris + v.f_bavail) * v.f_frsize;
        }
        Err(rustix::io::Errno::NOENT) => s.absent = true,
        Err(e) => s.illisible = Some(e.to_string()),
    }
    if s.absent {
        // Ruche n'est pas installé : le démon le dira.
    } else if quoi == "dossier" {
        if let Err(e) = crate::install::readable(p) {
            s.illisible = Some(e);
        }
        if let Ok((lus, _)) = ruche_journal::Reader::open(p, ruche_journal::Level::Error, 5) {
            s.erreurs = lus;
        }
        let crc = std::fs::read(p.join(MEMOIRE)).unwrap_or_default();
        s.crc = serde_json::from_slice(&crc).unwrap_or_default();
    } else if let Ok(m) = std::fs::metadata(p) {
        use std::os::unix::fs::MetadataExt;
        s.a_prendre = m.len().saturating_sub(m.blocks() * 512);
    }
    println!("{}", serde_json::to_string(&s).unwrap_or_default());
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn a_stuck_command_is_abandoned() {
        let debut = Instant::now();
        // Le petit-fils garde le tube ouvert après la mort de `sh`.
        for script in ["exec sleep 30", "sleep 30; true", "exec >&-; exec sleep 30"] {
            let e = borne(sh(script), Duration::from_millis(300)).unwrap_err();
            assert!(e.contains("ne répond pas"), "{e}");
        }
        assert!(debut.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn big_output_and_exit_code_are_kept() {
        let s = borne(sh("head -c 1048576 /dev/zero; exit 4"), DELAI).unwrap();
        assert_eq!((s.code, s.texte.len()), (4, 1 << 20));
        let e = borne(Command::new("absente-de-partout"), DELAI).unwrap_err();
        assert!(e.contains("pas installé"), "{e}");
    }
}
