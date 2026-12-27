//! Espace réservé à Ruche : un fichier ou un disque, formaté et monté à part
//! pour qu'il ne puisse jamais remplir le disque du système.

use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use ruche_cli::Taille;
use ruche_runtime::prereq::Finding;

use super::{DATA, error, run, unit};

pub const IMAGE: &str = "/var/lib/ruche.img";
const GIB: u64 = 1 << 30;
const DEFAULT: u64 = 20 * GIB;
/// En dessous, deux ou trois images suffisent à le remplir.
const MIN: u64 = 5 * GIB;

/// Où sont, ou seront, les données.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Déjà monté sur le dossier de données.
    Mounted(PathBuf),
    /// Une unité de montage existe, pas encore montée.
    Unit(PathBuf),
    /// Directement dans le dossier de données, sans disque à part.
    Direct,
    /// Un disque ou un fichier de Ruche, gardé par une désinstallation.
    Kept(PathBuf),
    /// Fichier à créer, de cette taille.
    NewFile(PathBuf, u64),
    /// Disque vierge à formater.
    NewDevice(PathBuf),
}

pub fn is_device(p: &Path) -> bool {
    p.starts_with("/dev")
}

fn gib(n: u64) -> String {
    format!("{} Gio", n / GIB)
}

/// Fichier ou disque monté sur le dossier de données.
fn mounted() -> Option<PathBuf> {
    let source = run("findmnt", &["-no", "SOURCE", "--mountpoint", DATA]).ok()?;
    let source = source.lines().next_back()?.trim().to_owned();
    if source.starts_with("/dev/loop") {
        let file = run("losetup", &["-nO", "BACK-FILE", &source]).ok()?;
        return Some(file.trim().into());
    }
    Some(source.into())
}

fn same(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    real(a) == real(b)
}

/// Trouve les données existantes, ou décide où les mettre.
pub fn find(want: Option<&Path>, size: Option<Taille>) -> Result<Place, Finding> {
    let unit = std::fs::read_to_string(Path::new(unit::UNITS).join(unit::MOUNT));
    let what = unit.ok().and_then(|t| {
        t.lines()
            .find_map(|l| Some(PathBuf::from(l.strip_prefix("What=")?.trim())))
    });
    let now = match (mounted(), what) {
        (Some(p), _) => Some(Place::Mounted(p)),
        (None, Some(p)) => Some(Place::Unit(p)),
        (None, None) => std::fs::read_dir(DATA)
            .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.file_name() != "lost+found")))
            .then_some(Place::Direct),
    };
    if let Some(now) = now {
        let at = match &now {
            Place::Mounted(p) | Place::Unit(p) => p.as_path(),
            _ => Path::new(DATA),
        };
        return match want {
            Some(w) if !same(w, at) => Err(error(
                "R0016",
                format!("les données de Ruche sont déjà sur {}", at.display()),
                "`ruche install` ne déplace pas les données",
                "relancez sans `--disque`, ou suivez « Changer de disque » dans docs/guide-installation.md",
            )),
            _ => sound(now),
        };
    }
    let image = Path::new(IMAGE);
    let path = want.unwrap_or(image);
    if image.exists() && !same(path, image) {
        return Err(error(
            "R0016",
            format!("un espace de Ruche existe déjà : {IMAGE}"),
            format!("Ruche repartirait vide sur {}", path.display()),
            "relancez sans `--disque` pour le reprendre, ou renommez-le s'il ne sert plus",
        ));
    }
    if !unit::plain_path(path) {
        return Err(error(
            "R0017",
            format!("chemin non pris en charge : {}", path.display()),
            "il est écrit dans une unité systemd",
            "donnez un chemin complet, sans espace, accent ni guillemet",
        ));
    }
    if path.exists() {
        return existing(path);
    }
    let dir = path.parent().unwrap_or(Path::new("/"));
    if is_device(path) || !dir.is_dir() {
        let missing = if is_device(path) { path } else { dir };
        return Err(error(
            "R0017",
            format!("{} n'existe pas", missing.display()),
            "`--disque` attend un fichier dans un dossier existant, ou un disque présent",
            "créez-le ou montez son disque d'abord",
        ));
    }
    let (free, total) = space(dir).map_err(|e| {
        error(
            "R0017",
            format!("{} illisible", dir.display()),
            e,
            "vérifiez ce disque",
        )
    })?;
    size_for(size.map(|t| t.0), free, total).map(|n| Place::NewFile(path.into(), n))
}

/// Refuse un espace disparu ou en panne : le remplacer par un vide ferait
/// repartir Ruche sans ses données.
fn sound(place: Place) -> Result<Place, Finding> {
    let help = "rebranchez ou réparez ce disque, et sauvegardez-le, avant toute mise à jour";
    match &place {
        Place::Unit(p) if !p.exists() => Err(error(
            "R0019",
            format!("{}, le disque de Ruche, a disparu", p.display()),
            "Ruche repartirait sans ses données",
            help,
        )),
        Place::Mounted(_) | Place::Direct => match readable(Path::new(DATA)) {
            Ok(()) => Ok(place),
            Err(e) => Err(error(
                "R0019",
                "les données de Ruche ne se lisent plus",
                e,
                help,
            )),
        },
        _ => Ok(place),
    }
}

/// Lit assez du dossier de données pour voir un disque en panne ou débranché.
pub fn readable(data: &Path) -> Result<(), String> {
    let list = |p: &Path| -> Result<Vec<PathBuf>, String> {
        let all = std::fs::read_dir(p).and_then(|d| d.map(|e| Ok(e?.path())).collect());
        all.map_err(|e: std::io::Error| format!("{} : {e}", p.display()))
    };
    for p in list(data)? {
        if p.is_dir() {
            list(&p)?;
        }
    }
    let check = data.join("master.check");
    if data.join("state").exists() {
        std::fs::read(&check).map_err(|e| format!("{} : {e}", check.display()))?;
    }
    Ok(())
}

/// Un fichier ou un disque présent : le nôtre, vierge, ou à quelqu'un d'autre.
fn existing(path: &Path) -> Result<Place, Finding> {
    let p = path.display().to_string();
    let found = run(
        "wipefs",
        &["-n", "--noheadings", "--output", "TYPE,LABEL", &p],
    )
    .map_err(|e| {
        error(
            "R0017",
            format!("{p} illisible"),
            e,
            "vérifiez que c'est bien un disque",
        )
    })?;
    let words: Vec<&str> = found.split_whitespace().collect();
    match words[..] {
        ["ext4", "ruche"] => Ok(Place::Kept(path.into())),
        [] if is_device(path) => Ok(Place::NewDevice(path.into())),
        _ => Err(error(
            "R0017",
            format!("{p} contient déjà autre chose ({})", words.join(" ")),
            "Ruche veut un disque vierge ou un nouveau fichier, pour lui seul",
            "choisissez-en un autre avec `--disque`",
        )),
    }
}

/// Libre et total.
fn space(dir: &Path) -> Result<(u64, u64), String> {
    let s = rustix::fs::statvfs(dir).map_err(|e| e.to_string())?;
    Ok((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
}

/// Taille du fichier : celle demandée, sinon 20 Gio ou ce que le disque permet
/// en gardant 20 % libres.
fn size_for(want: Option<u64>, free: u64, total: u64) -> Result<u64, Finding> {
    let most = free.saturating_sub(total / 5) / GIB * GIB;
    let size = want.unwrap_or(DEFAULT.min(most));
    if size <= most && (want.is_some() || size >= MIN) {
        return Ok(size);
    }
    let asked = want.unwrap_or(MIN);
    let help = if want.is_some() && most >= GIB {
        format!(
            "donnez au plus `--taille {}G`, libérez de la place, ou choisissez un autre disque avec `--disque`",
            most / GIB
        )
    } else {
        "libérez de la place, ou choisissez un autre disque avec `--disque`".into()
    };
    Err(error(
        "R0018",
        format!(
            "pas assez de place : {} libres sur {}",
            gib(free),
            gib(total)
        ),
        format!(
            "réserver {} laisserait moins de 20 % de libre au système",
            gib(asked)
        ),
        help,
    ))
}

/// Le disque qui porte `p` est chiffré (LUKS), directement ou sous LVM ou RAID.
pub fn encrypted(p: &Path) -> bool {
    let source = if is_device(p) {
        p.display().to_string()
    } else {
        let dir = if p.is_dir() {
            p
        } else {
            p.parent().unwrap_or(p)
        };
        let dir = dir.display().to_string();
        run("findmnt", &["-no", "SOURCE", "--target", &dir]).unwrap_or_default()
    };
    // btrfs ajoute le sous-volume : /dev/sda2[/@].
    let source = source.trim().split('[').next().unwrap_or_default();
    run("lsblk", &["-sno", "TYPE", source])
        .is_ok_and(|t| t.split_whitespace().any(|t| t == "crypt"))
}

fn format(path: &str) -> Result<(), String> {
    let args = [
        "-q", "-F", "-m", "0", "-L", "ruche", "-O", "encrypt", "--", path,
    ];
    run("mkfs.ext4", &args).map(drop)
}

/// Ajoute à un disque **démonté** les quotas qui font respecter la taille des
/// volumes. `Err` : pourquoi il restera sans ; il marche quand même.
fn add_quotas(disk: &Path) -> Result<(), String> {
    let disk = &disk.display().to_string();
    let about = run("dumpe2fs", &["-h", disk])?;
    let features = about
        .lines()
        .find_map(|l| l.strip_prefix("Filesystem features:"));
    if features.is_some_and(|f| f.split_whitespace().any(|w| w == "quota")) {
        return Ok(());
    }
    // Sans ce module, un disque qui a des quotas ne se monte plus.
    run("modprobe", &["-q", "quota_v2"]).map_err(|_| {
        "ce noyau n'a pas le module quota_v2 (sur Ubuntu : paquet linux-generic, puis redémarrage)"
    })?;
    // Un premier passage qui répare rend 1 ; le second dit si le disque est sain.
    run("e2fsck", &["-fp", disk]).or_else(|_| run("e2fsck", &["-fp", disk]))?;
    let only_projects = "^usrquota,^grpquota,prjquota";
    let args = ["-O", "quota,project", "-Q", only_projects, disk];
    run("tune2fs", &args).map(drop)
}

fn reserve(f: &std::fs::File, size: u64) -> Result<(), String> {
    let all = rustix::fs::FallocateFlags::empty();
    rustix::fs::fallocate(f, all, 0, size).map_err(|e| format!("réservation de l'espace : {e}"))
}

impl Place {
    /// Une phrase sur ce qui sera fait.
    pub fn describe(&self) -> String {
        match self {
            Place::Mounted(p) | Place::Unit(p) => {
                format!("données existantes gardées ({})", p.display())
            }
            Place::Direct => format!("données existantes gardées ({DATA})"),
            Place::Kept(p) => format!("données de {} reprises", p.display()),
            Place::NewFile(p, n) => format!("{} réservés dans {}", gib(*n), p.display()),
            Place::NewDevice(p) => format!("{} formaté pour Ruche", p.display()),
        }
    }

    /// Emplacement d'un espace pas encore en service.
    pub fn fresh(&self) -> Option<&Path> {
        match self {
            Place::NewFile(p, _) | Place::NewDevice(p) | Place::Kept(p) => Some(p),
            _ => None,
        }
    }

    /// Crée l'espace s'il manque, et le monte.
    pub fn prepare(&self) -> Result<(), String> {
        match self {
            Place::NewFile(path, size) => {
                // Provisoire puis renommé : une coupure ne laisse pas un disque à moitié fait.
                let tmp = super::beside(path, "tmp");
                let made = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)
                    .map_err(|e| e.to_string())
                    .and_then(|f| reserve(&f, *size))
                    .and_then(|()| format(&tmp.display().to_string()))
                    .and_then(|()| std::fs::rename(&tmp, path).map_err(|e| e.to_string()));
                if let Err(e) = made {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("{} : {e}", path.display()));
                }
            }
            Place::NewDevice(path) => format(&path.display().to_string())?,
            _ => {}
        }
        if let Some(p) = self.fresh() {
            let to = Path::new(unit::UNITS).join(unit::MOUNT);
            super::put(&to, unit::mount(p).as_bytes(), 0o644)?;
        }
        if !matches!(self, Place::Direct | Place::Mounted(_)) {
            let unmounted = match self {
                Place::Unit(p) => Some(p.as_path()),
                p => p.fresh(),
            };
            if let Some(Err(e)) = unmounted.map(add_quotas) {
                eprintln!("⚠ la taille des volumes ne sera pas imposée : {e}");
            }
            run("systemctl", &["daemon-reload"])?;
            run("systemctl", &["enable", "--now", unit::MOUNT])?;
        }
        Ok(())
    }

    /// Agrandit l'espace pendant que Ruche tourne. Ne réduit jamais.
    pub fn grow(&self, want: Taille) -> Result<Option<String>, String> {
        let Some(at) = mounted() else {
            return Err(format!(
                "les données sont directement dans {DATA} : leur place est celle du système"
            ));
        };
        let before = space(Path::new(DATA))?.1;
        let device = run("findmnt", &["-no", "SOURCE", "--mountpoint", DATA])?;
        let device = device.trim();
        if !is_device(&at) {
            let f = std::fs::OpenOptions::new().write(true).open(&at);
            let f = f.map_err(|e| format!("{} : {e}", at.display()))?;
            let size = f.metadata().map_err(|e| e.to_string())?.len();
            if want.0 < size {
                return Err(format!(
                    "l'espace de Ruche fait {} : il s'agrandit, mais ne se réduit pas",
                    gib(size)
                ));
            }
            if want.0 > size {
                let dir = at.parent().unwrap_or(Path::new("/"));
                let (free, total) = space(dir)?;
                size_for(Some(want.0 - size), free, total)
                    .map_err(|f| format!("{} ; {}", f.message, f.note))?;
                if let Err(e) = reserve(&f, want.0) {
                    let _ = f.set_len(size);
                    return Err(e);
                }
            }
            run("losetup", &["-c", device])?;
        }
        run("resize2fs", &[device])?;
        let after = space(Path::new(DATA))?.1;
        Ok((after > before).then(|| format!("espace agrandi à {}", gib(after))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_disk_or_master_check_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let gone = Place::Unit(d.path().join("ruche.img"));
        assert_eq!(sound(gone).unwrap_err().code, "R0019");
        assert!(readable(&d.path().join("absent")).is_err());
        assert_eq!(readable(d.path()), Ok(()));
        // Un état sans témoin : surtout pas un nouveau `init` par-dessus.
        std::fs::create_dir(d.path().join("state")).unwrap();
        assert!(readable(d.path()).unwrap_err().contains("master.check"));
        std::fs::write(d.path().join("master.check"), "x").unwrap();
        assert_eq!(readable(d.path()), Ok(()));
    }

    #[test]
    fn default_size_fits_the_machine() {
        let ok = |want, free, total| size_for(want, free * GIB, total * GIB).map(|n| n / GIB);
        assert_eq!(ok(None, 90, 100), Ok(20));
        // Petite VM : moins que 20 Gio, en gardant 20 % libres.
        assert_eq!(ok(None, 17, 20), Ok(13));
        assert_eq!(ok(Some(2 * GIB), 17, 20), Ok(2));
        assert_eq!(ok(None, 8, 20).unwrap_err().code, "R0018");
        let e = ok(Some(15 * GIB), 17, 20).unwrap_err();
        assert!(e.help.contains("--taille 13G"), "{}", e.help);
        assert_eq!(ok(None, 1, 100).unwrap_err().code, "R0018");
    }
}
