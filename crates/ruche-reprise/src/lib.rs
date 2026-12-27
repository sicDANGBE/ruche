//! Ce que Ruche confie à systemd pour le retrouver après un plantage ou une
//! mise à jour (réserve de descripteurs, `sd_notify` `FDSTORE`).
//!
//! La clé maître y est dans une page de `memfd_secret` : jamais écrite dans le
//! fichier d'échange, absente des vidages mémoire, illisible par `read`.
//!
//! `unsafe` : retirer des variables d'environnement, prendre les descripteurs
//! reçus, `memfd_secret` (absent de rustix) et la page partagée.
#![deny(unsafe_code)]

#[cfg(feature = "test-util")]
pub mod essai;

use std::io::{Error, IoSlice, Result};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::ptr::NonNull;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::FdFlags;
use rustix::mm::{MapFlags, ProtFlags};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use zeroize::Zeroizing;

/// Début du nom des clés dans la réserve.
pub const CLE: &str = "cle-";

const PAGE: usize = 4096;
/// Disposition de la page : version, arrêt propre, plantages, dernier, clé.
const VERSION: u8 = 1;
const UTILE: usize = 48;
/// Au-delà, systemd ne répond pas : la clé n'est pas tenue pour gardée.
const ATTENTE: Duration = Duration::from_secs(2);

/// Ce que porte la page secrète.
#[derive(Clone, PartialEq, Eq)]
pub struct Contenu {
    /// Clé maître.
    pub cle: Zeroizing<[u8; 32]>,
    /// Ruche s'est arrêté de lui-même : sa reprise ne suit pas un plantage.
    pub propre: bool,
    /// Plantages depuis le déverrouillage.
    pub plantages: u32,
    /// Reprise après le dernier plantage, en secondes Unix.
    pub dernier: u64,
}

impl std::fmt::Debug for Contenu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contenu")
            .field("propre", &self.propre)
            .field("plantages", &self.plantages)
            .finish_non_exhaustive()
    }
}

/// Page secrète partagée avec la réserve : ce qu'on y écrit survit à Ruche.
#[derive(Debug)]
pub struct Coffre(NonNull<[u8; UTILE]>);

// SAFETY: la page n'appartient à aucun fil et reste projetée jusqu'au `Drop`.
#[allow(unsafe_code)]
unsafe impl Send for Coffre {}

impl Coffre {
    fn ouvrir(fd: BorrowedFd<'_>) -> Result<Self> {
        // Une page plus courte que prévu ferait mourir Ruche à la lecture.
        if rustix::fs::fstat(fd)?.st_size < PAGE as _ {
            return Err(Error::other("page trop courte"));
        }
        // SAFETY: nouvelle projection, à une adresse choisie par le noyau.
        #[allow(unsafe_code)]
        let p = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                PAGE,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                fd,
                0,
            )
        }?;
        NonNull::new(p.cast())
            .map(Coffre)
            .ok_or_else(|| Error::other("projection nulle"))
    }

    fn neuf() -> Result<(OwnedFd, Self)> {
        // SAFETY: appel sans pointeur ; un résultat positif est un descripteur
        // neuf, à nous seuls.
        #[allow(unsafe_code)]
        let fd = unsafe {
            let fd = libc::syscall(libc::SYS_memfd_secret, libc::O_CLOEXEC);
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd as RawFd)
        };
        rustix::fs::ftruncate(&fd, PAGE as u64)?;
        let c = Coffre::ouvrir(fd.as_fd())?;
        Ok((fd, c))
    }

    fn octets(&self) -> Zeroizing<[u8; UTILE]> {
        // SAFETY: projection valide de `PAGE` octets, alignée sur une page.
        // Volatile : la page est partagée.
        #[allow(unsafe_code)]
        Zeroizing::new(unsafe { self.0.as_ptr().read_volatile() })
    }

    /// Contenu, ou `None` s'il vient d'une version que celle-ci ne connaît pas.
    pub fn lire(&self) -> Option<Contenu> {
        let b = self.octets();
        if b[0] != VERSION {
            return None;
        }
        let mut cle = Zeroizing::new([0; 32]);
        cle.copy_from_slice(&b[16..]);
        Some(Contenu {
            cle,
            propre: b[1] == 1,
            plantages: u32::from_le_bytes(b[4..8].try_into().ok()?),
            dernier: u64::from_le_bytes(b[8..16].try_into().ok()?),
        })
    }

    /// Remplace le contenu.
    pub fn ecrire(&self, c: &Contenu) {
        let mut b = Zeroizing::new([0; UTILE]);
        b[0] = VERSION;
        b[1] = c.propre.into();
        b[4..8].copy_from_slice(&c.plantages.to_le_bytes());
        b[8..16].copy_from_slice(&c.dernier.to_le_bytes());
        b[16..].copy_from_slice(&*c.cle);
        // SAFETY: comme dans `octets`.
        #[allow(unsafe_code)]
        unsafe {
            self.0.as_ptr().write_volatile(*b);
        }
    }
}

impl Drop for Coffre {
    fn drop(&mut self) {
        // SAFETY: projection faite par `ouvrir`, que plus personne ne lit.
        #[allow(unsafe_code)]
        let _ = unsafe { rustix::mm::munmap(self.0.as_ptr().cast(), PAGE) };
    }
}

/// La réserve de ce processus.
#[derive(Debug, Default)]
pub struct Reserve {
    notify: Option<SocketAddr>,
    recus: Mutex<Vec<(String, OwnedFd)>>,
}

fn adresse(texte: &str) -> Option<SocketAddr> {
    match texte.strip_prefix('@') {
        Some(nom) => SocketAddr::from_abstract_name(nom).ok(),
        None => SocketAddr::from_pathname(texte).ok(),
    }
}

impl Reserve {
    /// Sans systemd : rien n'est gardé.
    pub fn aucune() -> Self {
        Self::default()
    }

    /// Prend ce que systemd rend, et retire ses variables de l'environnement.
    /// À appeler au tout début de `main`, avant de créer un fil.
    pub fn recevoir() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        let nombre = |k: &str| var(k).and_then(|v| v.parse::<u32>().ok());
        let mut recus = Vec::new();
        if nombre("LISTEN_PID") == Some(std::process::id()) {
            let n = nombre("LISTEN_FDS").unwrap_or(0);
            let noms = var("LISTEN_FDNAMES").unwrap_or_default();
            for (fd, nom) in (3..).take(n as usize).zip(noms.split(':')) {
                // SAFETY: systemd l'a ouvert pour ce processus (`LISTEN_PID`), et
                // personne d'autre ne l'a encore pris.
                #[allow(unsafe_code)]
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                if rustix::io::fcntl_setfd(&fd, FdFlags::CLOEXEC).is_ok() {
                    recus.push((nom.to_owned(), fd));
                } else {
                    // Annoncé mais absent : ne pas fermer le numéro d'un autre.
                    std::mem::forget(fd);
                }
            }
        }
        // `FDSTORE` : places de la réserve, absent si l'unité n'en a pas.
        let places = nombre("FDSTORE").unwrap_or(0);
        let notify = var("NOTIFY_SOCKET").filter(|_| places > 0);
        for k in [
            "LISTEN_PID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
            "NOTIFY_SOCKET",
            "FDSTORE",
        ] {
            // SAFETY: un seul fil, voir la documentation de la fonction.
            #[allow(unsafe_code)]
            unsafe {
                std::env::remove_var(k);
            }
        }
        Reserve {
            notify: notify.as_deref().and_then(adresse),
            recus: Mutex::new(recus),
        }
    }

    /// systemd peut garder quelque chose pour ce processus.
    pub fn possible(&self) -> bool {
        self.notify.is_some()
    }

    fn dire(&self, texte: &str, fd: Option<BorrowedFd<'_>>) -> Result<()> {
        let a = self.notify.as_ref();
        let a = a.ok_or_else(|| Error::other("pas de réserve systemd"))?;
        let s = UnixDatagram::unbound()?;
        s.connect_addr(a)?;
        let mut place = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut joint = SendAncillaryBuffer::new(&mut place);
        let fds: Vec<_> = fd.into_iter().collect();
        if !fds.is_empty() && !joint.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(Error::other("message trop long"));
        }
        let iov = [IoSlice::new(texte.as_bytes())];
        sendmsg(&s, &iov, &mut joint, SendFlags::NOSIGNAL)?;
        Ok(())
    }

    /// Attend que systemd ait traité ce qui précède : il ferme alors sa copie
    /// du tube.
    fn attendre(&self) -> Result<()> {
        let (lit, ecrit) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        self.dire("BARRIER=1", Some(ecrit.as_fd()))?;
        drop(ecrit);
        let delai = Timespec::try_from(ATTENTE).map_err(Error::other)?;
        match poll(&mut [PollFd::new(&lit, PollFlags::empty())], Some(&delai))? {
            0 => Err(Error::other("systemd ne répond pas")),
            _ => Ok(()),
        }
    }

    /// Confie `c` à systemd sous `nom`.
    pub fn deposer(&self, nom: &str, c: &Contenu) -> Result<Coffre> {
        let (fd, coffre) = Coffre::neuf()?;
        coffre.ecrire(c);
        // `FDPOLL=0` : systemd n'a pas à surveiller cette page.
        let texte = format!("FDSTORE=1\nFDNAME={nom}\nFDPOLL=0");
        self.dire(&texte, Some(fd.as_fd()))?;
        self.attendre()?;
        Ok(coffre)
    }

    /// Fait oublier `nom` à systemd.
    pub fn retirer(&self, nom: &str) -> Result<()> {
        self.dire(&format!("FDSTOREREMOVE=1\nFDNAME={nom}"), None)?;
        self.attendre()
    }

    /// Clés reçues au démarrage, une seule fois. Une page illisible est retirée
    /// de la réserve.
    pub fn coffres(&self) -> Vec<(String, Coffre)> {
        let mut recus = self.recus.lock().unwrap_or_else(PoisonError::into_inner);
        let cles = recus.extract_if(.., |(nom, _)| nom.starts_with(CLE));
        let mut out = Vec::new();
        for (nom, fd) in cles {
            match Coffre::ouvrir(fd.as_fd()) {
                Ok(c) => out.push((nom, c)),
                Err(_) => {
                    let _ = self.retirer(&nom);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use essai::Systemd;

    fn contenu(n: u8) -> Contenu {
        Contenu {
            cle: Zeroizing::new([n; 32]),
            propre: false,
            plantages: 7,
            dernier: 1_800_000_000,
        }
    }

    #[test]
    fn what_is_stored_comes_back_and_stays_shared() {
        let s = Systemd::new();
        let r = s.reserve();
        assert!(r.possible() && r.coffres().is_empty());
        let a = r.deposer("cle-a", &contenu(1)).unwrap();
        r.deposer("cle-b", &contenu(2)).unwrap();
        // Écrit après le dépôt, comme à l'arrêt.
        let propre = Contenu {
            propre: true,
            ..contenu(1)
        };
        a.ecrire(&propre);
        drop(a);
        let r = s.reserve();
        let lus: Vec<_> = r.coffres().into_iter().collect();
        assert_eq!(lus[0].1.lire(), Some(propre));
        assert_eq!(lus[1].1.lire(), Some(contenu(2)));
        assert!(r.coffres().is_empty(), "prises une seule fois");
        r.retirer("cle-a").unwrap();
        assert_eq!(s.noms(), ["cle-b"]);
    }

    #[test]
    fn odd_pages_are_ignored() {
        let s = Systemd::new();
        let r = s.reserve();
        let c = r.deposer("cle-a", &contenu(1)).unwrap();
        // SAFETY: page de ce test.
        #[allow(unsafe_code)]
        unsafe {
            c.0.as_ptr().cast::<u8>().write_volatile(VERSION + 1);
        }
        let court = rustix::fs::memfd_create("court", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        r.dire("FDSTORE=1\nFDNAME=cle-court", Some(court.as_fd()))
            .unwrap();
        r.attendre().unwrap();
        let r = s.reserve();
        let lus = r.coffres();
        assert_eq!(lus.len(), 1);
        assert_eq!(lus[0].1.lire(), None);
        assert_eq!(s.noms(), ["cle-a"], "page trop courte retirée");
    }

    #[test]
    fn the_page_cannot_be_read_as_a_file() {
        let (fd, c) = Coffre::neuf().unwrap();
        c.ecrire(&contenu(1));
        rustix::io::read(&fd, &mut [0; 48]).unwrap_err();
    }

    #[test]
    fn nothing_is_kept_without_systemd() {
        let r = Reserve::aucune();
        assert!(!r.possible());
        r.deposer("cle-a", &contenu(1)).unwrap_err();
    }

    #[test]
    fn a_silent_systemd_does_not_count_as_stored() {
        let s = Systemd::muet();
        s.reserve().deposer("cle-a", &contenu(1)).unwrap_err();
    }
}
