//! `ruche uninstall`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ruche_cli::UninstallArgs;

use crate::entree::COMPTE;

use super::disk::{self, Place};
use super::{DATA, ENTREE, ask, need_root, run, unit};

const CGROUPS: [&str; 3] = [
    "/sys/fs/cgroup/ruche",
    "/sys/fs/cgroup/ruche-debug",
    "/sys/fs/cgroup/ruche-reprise",
];

/// Une étape déjà faite n'est pas une erreur.
fn gone(r: std::io::Result<()>, what: &Path) -> Result<(), String> {
    match r {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(format!("{} : {e}", what.display())),
        _ => Ok(()),
    }
}

fn dirs(p: &Path) -> Vec<PathBuf> {
    let all = std::fs::read_dir(p).into_iter().flatten().flatten();
    all.map(|e| e.path())
        .filter(|p| p.is_dir() && !p.is_symlink())
        .collect()
}

fn alive(cg: &Path) -> bool {
    std::fs::read_to_string(cg.join("cgroup.events")).is_ok_and(|t| t.contains("populated 1"))
}

/// Cgroups des instances, y compris dans les groupes des équipes : eux seuls
/// ont un point dans leur nom.
fn instances(cg: &Path) -> Vec<PathBuf> {
    let groupe = |d: &Path| {
        d.file_name()
            .is_some_and(|n| n.to_string_lossy().contains('.'))
    };
    let (groupes, mut out): (Vec<_>, Vec<_>) = dirs(cg).into_iter().partition(|d| groupe(d));
    out.extend(groupes.iter().flat_map(|g| instances(g)));
    out
}

fn remove_tree(cg: &Path) -> Result<(), String> {
    for d in dirs(cg) {
        remove_tree(&d)?;
    }
    gone(std::fs::remove_dir(cg), cg)
}

/// Tue tous les conteneurs d'un cgroup de Ruche et le retire.
fn stop_containers(cg: &Path) -> Result<(), String> {
    if !cg.exists() {
        return Ok(());
    }
    std::fs::write(cg.join("cgroup.kill"), "1").map_err(|e| format!("{} : {e}", cg.display()))?;
    for _ in 0..50 {
        if !alive(cg) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if alive(cg) {
        return Err(format!(
            "des conteneurs ne s'arrêtent pas ({})",
            cg.display()
        ));
    }
    // Tout est constaté arrêté : le noter, sinon un Ruche réinstallé garderait
    // ces instances « inconnues » et ne relancerait pas leurs services.
    for d in instances(cg) {
        let Some(id) = d.file_name() else { continue };
        let i = Path::new(DATA).join("instances").join(id);
        let exit = i.join("exit");
        if i.is_dir() && std::fs::metadata(&exit).map_or(0, |m| m.len()) == 0 {
            std::fs::write(&exit, "137\n").map_err(|e| format!("{} : {e}", exit.display()))?;
        }
    }
    remove_tree(cg)
}

/// Montages du dossier de données et de ce qu'il contient, les plus récents d'abord.
fn mounts(table: &str) -> Vec<String> {
    let under = |t: &&str| *t == DATA || t.starts_with(&format!("{DATA}/"));
    let targets = table.lines().filter_map(|l| l.split_whitespace().nth(1));
    let mut all: Vec<String> = targets.filter(under).map(str::to_owned).collect();
    all.reverse();
    all
}

pub fn uninstall(a: &UninstallArgs) -> Result<(), String> {
    need_root("uninstall")?;
    let place = disk::find(None, None)
        .ok()
        .filter(|p| !matches!(p, Place::NewFile(..) | Place::NewDevice(_)));
    if place.is_none() && !Path::new(unit::BIN).exists() {
        println!("Ruche n'est pas installé sur cette machine.");
        return Ok(());
    }
    if !a.oui {
        let (what, word) = if a.effacer_donnees {
            (
                "Tous les services s'arrêtent, et leurs volumes, leurs secrets et l'état de Ruche sont EFFACÉS, sans retour.",
                "effacer",
            )
        } else {
            (
                "Tous les services s'arrêtent. Leurs données restent sur le disque.",
                "oui",
            )
        };
        eprintln!("{what}");
        match ask(&format!("Tapez « {word} » pour continuer : ")) {
            None => return Err("pas de terminal pour confirmer : ajoutez `--oui`".into()),
            Some(r) if r != word => return Err("abandon, rien n'a été modifié".into()),
            Some(_) => {}
        }
    }

    let units = Path::new(unit::UNITS);
    if units.join("ruche.service").exists() {
        run("systemctl", &["disable", "--now", "ruche.service"])?;
    }
    if units.join(ENTREE).exists() {
        run("systemctl", &["disable", "--now", ENTREE])?;
    }
    for cg in CGROUPS {
        stop_containers(Path::new(cg))?;
    }
    println!("✓ Ruche et ses conteneurs sont arrêtés");

    for l in std::fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = l.file_name().to_string_lossy().into_owned();
        let ours = |p| name.strip_prefix(p).is_some_and(|h: &str| h.len() == 8);
        if ours("rb-") || ours("rv-") {
            ruche_net::link::delete_link(&name).map_err(|e| e.to_string())?;
        }
    }
    ruche_net::nft::remove().map_err(|e| e.to_string())?;
    println!("✓ réseau de Ruche retiré");

    let table = std::fs::read_to_string("/proc/self/mounts").map_err(|e| e.to_string())?;
    for m in mounts(&table) {
        run("umount", &[&m])?;
    }
    if units.join(unit::MOUNT).exists() {
        run("systemctl", &["disable", "--now", unit::MOUNT])?;
    }
    let extra = units.join("ruche.service.d");
    gone(std::fs::remove_dir_all(&extra), &extra)?;
    for f in [
        units.join("ruche.service"),
        units.join(ENTREE),
        units.join(unit::MOUNT),
        unit::BIN.into(),
    ]
    .into_iter()
    .chain(ruche_cli::completion_files())
    {
        gone(std::fs::remove_file(&f), &f)?;
    }
    let avant = Path::new(super::ordre::AVANT);
    gone(std::fs::remove_dir_all(avant), avant)?;
    run("systemctl", &["daemon-reload"])?;
    if nix::unistd::User::from_name(COMPTE).is_ok_and(|u| u.is_some()) {
        run("userdel", &[COMPTE])?;
    }
    println!("✓ binaire et unités systemd retirés");

    let at = match place {
        None => return Ok(()),
        Some(Place::Mounted(p) | Place::Unit(p) | Place::Kept(p)) => p,
        Some(_) => DATA.into(),
    };
    if !a.effacer_donnees {
        println!("  Données gardées dans {}.", at.display());
        if at == Path::new(DATA) || at == Path::new(disk::IMAGE) {
            println!("  `ruche install` les reprend.");
        } else {
            println!("  `ruche install --disque {}` les reprend.", at.display());
        }
        return Ok(());
    }
    erase(&at)?;
    println!("✓ données effacées ({})", at.display());
    Ok(())
}

fn erase(at: &Path) -> Result<(), String> {
    let p = at.display().to_string();
    if disk::is_device(at) {
        // Seulement s'il porte bien le système de fichiers de Ruche.
        let label = run("blkid", &["-p", "-s", "LABEL", "-o", "value", &p]).unwrap_or_default();
        if label.trim() != "ruche" {
            return Err(format!(
                "{p} ne porte pas l'étiquette de Ruche : non effacé"
            ));
        }
        return run("wipefs", &["-aq", &p]).map(drop);
    }
    let r = if at.is_dir() {
        std::fs::remove_dir_all(at)
    } else {
        std::fs::remove_file(at)
    };
    gone(r, at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instances_are_found_inside_the_groups() {
        let d = tempfile::tempdir().unwrap();
        for i in ["seule-1", "eq.a/web-1", "eq.a/pr.b/base-1/app", "eq.vide"] {
            std::fs::create_dir_all(d.path().join(i)).unwrap();
        }
        let mut vues = instances(d.path());
        vues.sort();
        let attendu = ["eq.a/pr.b/base-1", "eq.a/web-1", "seule-1"];
        assert_eq!(vues, attendu.map(|i| d.path().join(i)));
        remove_tree(d.path()).unwrap();
        assert!(!d.path().exists());
    }

    #[test]
    fn only_ruche_mounts_deepest_first() {
        let t = "/dev/sda1 / ext4 rw 0 0
/dev/loop0 /var/lib/ruche ext4 rw 0 0
/dev/sdb /var/lib/ruche-autre ext4 rw 0 0
overlay /var/lib/ruche/instances/a/rootfs overlay rw 0 0\n";
        assert_eq!(
            mounts(t),
            ["/var/lib/ruche/instances/a/rootfs", "/var/lib/ruche"]
        );
    }
}
