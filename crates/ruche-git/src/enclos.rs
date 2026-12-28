//! Processus à part, sans droits, où se fait la lecture.

use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use landlock::{
    ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules,
};
use nix::sys::resource::{Resource, setrlimit};
use nix::unistd::{Gid, Uid, chdir, chown, geteuid, setgroups, setresgid, setresuid};

use crate::{Demande, Lecture};

/// `nobody` et `nogroup`, sur toutes les distributions.
const PERSONNE: u32 = 65534;
/// Mémoire que la lecture peut réserver, et plus gros fichier écrit.
const MEMOIRE: u64 = 1 << 30;
const FICHIER: u64 = 300 << 20;

/// `ruche __depot` : une [`Demande`] en JSON sur l'entrée, un
/// `Result<Lecture, String>` en JSON sur la sortie.
pub fn programme() -> ExitCode {
    let r = faire();
    match serde_json::to_string(&r) {
        Ok(t) => {
            println!("{t}");
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

fn faire() -> Result<Lecture, String> {
    let mut t = String::new();
    std::io::stdin()
        .read_to_string(&mut t)
        .map_err(|e| e.to_string())?;
    let mut d: Demande =
        serde_json::from_str(&t).map_err(|e| format!("demande illisible : {e}"))?;
    enfermer(&d.travail).map_err(|e| format!("lecture non lancée, faute d'isolement : {e}"))?;
    // Sans root, les dossiers au-dessus ne se traversent plus.
    d.travail = ".".into();
    crate::lire(&d)
}

/// Quitte root et ne garde que `/etc` à lire et `travail` à écrire.
fn enfermer(travail: &Path) -> Result<(), String> {
    let dit = |e: nix::Error| e.to_string();
    setrlimit(Resource::RLIMIT_AS, MEMOIRE, MEMOIRE).map_err(dit)?;
    setrlimit(Resource::RLIMIT_FSIZE, FICHIER, FICHIER).map_err(dit)?;
    setrlimit(Resource::RLIMIT_CORE, 0, 0).map_err(dit)?;
    chdir(travail).map_err(dit)?;
    if geteuid().is_root() {
        let (u, g) = (Uid::from_raw(PERSONNE), Gid::from_raw(PERSONNE));
        chown(".", Some(u), Some(g)).map_err(dit)?;
        setgroups(&[]).map_err(dit)?;
        setresgid(g, g, g).map_err(dit)?;
        setresuid(u, u, u).map_err(dit)?;
    }
    let abi = ABI::V2;
    // Certificats, `resolv.conf` et `hosts`, avec les dossiers où ils mènent.
    let mut a_lire: Vec<_> = [
        "/etc",
        "/usr/share/ca-certificates",
        "/usr/lib/ssl",
        "/run/systemd/resolve",
    ]
    .map(Into::into)
    .to_vec();
    for v in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        a_lire.extend(std::env::var_os(v).map(std::path::PathBuf::from));
    }
    a_lire.retain(|p| p.exists());
    let regles = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .and_then(|r| r.create())
        .and_then(|r| r.add_rules(path_beneath_rules(a_lire, AccessFs::from_read(abi))))
        .and_then(|r| r.add_rules(path_beneath_rules(["."], AccessFs::from_all(abi))))
        // Interdit aussi de reprendre des droits par un programme setuid.
        .and_then(|r| r.restrict_self());
    regles.map(drop).map_err(|e| format!("landlock : {e}"))
}
