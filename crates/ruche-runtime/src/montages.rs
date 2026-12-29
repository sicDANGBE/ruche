//! Savoir qu'un disque vient d'être monté, sans regarder sans cesse : le noyau l'annonce
//! sur `/proc/thread-self/mountinfo`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::PathBuf;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

const TABLE: &str = "/proc/thread-self/mountinfo";

/// Dossier de chaque montage, par numéro.
pub type Montes = BTreeMap<u64, PathBuf>;

/// Attend que la table des montages change.
#[derive(Debug)]
pub struct Veille(AsyncFd<File>);

impl Veille {
    /// Ce qui change à partir de maintenant sera vu.
    pub fn ouvrir() -> io::Result<Self> {
        let f = File::open(TABLE)?;
        let quoi = Interest::PRIORITY | Interest::ERROR;
        // SAFETY: `f` est un descripteur ouvert dont ce bloc a la propriété, et
        // l'`AsyncFd` le possède jusqu'à la fin de cette veille.
        #[allow(unsafe_code)]
        let f = unsafe { AsyncFd::register_with_interest(f, quoi) };
        Ok(Veille(f.map_err(io::Error::from)?))
    }

    /// Rend la main au prochain changement.
    pub async fn change(&self) -> io::Result<()> {
        let quoi = Interest::PRIORITY | Interest::ERROR;
        self.0.ready(quoi).await?.clear_ready();
        Ok(())
    }
}

/// Ce qui est monté. Aucun disque n'est touché.
pub fn montes() -> io::Result<Montes> {
    Ok(comprendre(&std::fs::read_to_string(TABLE)?))
}

/// `36 35 98:0 /mnt1 /mnt2 rw,noatime …`
fn comprendre(table: &str) -> Montes {
    let une = |l: &str| {
        let mut mots = l.split(' ');
        let id = mots.next()?.parse().ok()?;
        Some((id, PathBuf::from(clair(mots.nth(3)?))))
    };
    table.lines().filter_map(une).collect()
}

/// Le noyau écrit `\040` pour une espace.
fn clair(mot: &str) -> String {
    let codes = [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\134", "\\"),
    ];
    codes
        .iter()
        .fold(mot.to_owned(), |m, (code, vrai)| m.replace(code, vrai))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_points_are_read() {
        let t = "36 35 98:0 / / rw - ext4 /dev/sda rw\n40 36 8:17 / /mnt/mon\\040disque rw shared:1 - ext4 /dev/sdb1 rw\n";
        let m = comprendre(t);
        assert_eq!(m[&40], PathBuf::from("/mnt/mon disque"));
        assert_eq!(m.len(), 2);
        assert!(!montes().unwrap().is_empty());
    }

    /// Rien ne bouge : la veille ne rend pas la main. Le reste demande root.
    #[tokio::test]
    async fn quiet_table_stays_quiet() {
        let v = Veille::ouvrir().unwrap();
        // Un autre programme de cette machine a pu monter quelque chose.
        let avant = montes().unwrap();
        let court = std::time::Duration::from_millis(100);
        let vu = tokio::time::timeout(court, v.change()).await;
        assert!(vu.is_err() || montes().unwrap() != avant);
    }

    /// Dans un espace à part, un montage se voit.
    #[test]
    #[ignore = "demande root"]
    fn mounted_disk_is_announced() {
        use rustix::mount::{MountFlags, MountPropagationFlags as Propage, mount, mount_change};
        let la = tempfile::tempdir().unwrap();
        let ici = la.path().to_owned();
        let fil = std::thread::spawn(move || {
            // SAFETY: ce fil est neuf, et finit avec cet essai.
            #[allow(unsafe_code)]
            unsafe { rustix::thread::unshare_unsafe(rustix::thread::UnshareFlags::NEWNS) }.unwrap();
            mount_change("/", Propage::PRIVATE | Propage::REC).unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                for _ in 0..2 {
                    let v = Veille::ouvrir().unwrap();
                    let avant = montes().unwrap();
                    mount("tmpfs", &ici, "tmpfs", MountFlags::empty(), None).unwrap();
                    let max = std::time::Duration::from_secs(5);
                    tokio::time::timeout(max, v.change())
                        .await
                        .unwrap()
                        .unwrap();
                    let neufs = montes().unwrap();
                    let neuf = neufs.iter().find(|(id, _)| !avant.contains_key(id));
                    assert_eq!(neuf.unwrap().1, &ici);
                    // Rien de plus : la main n'est pas rendue une seconde fois.
                    let court = std::time::Duration::from_millis(100);
                    tokio::time::timeout(court, v.change()).await.unwrap_err();
                }
            });
        });
        fil.join().unwrap();
    }
}
