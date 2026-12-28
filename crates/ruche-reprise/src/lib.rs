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
use std::net::{SocketAddr as Adresse, TcpListener, UdpSocket};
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

/// Début du nom des ports dans la réserve.
const TCP: &str = "tcp-";
const UDP: &str = "udp-";

/// Connexions qui peuvent attendre d'être acceptées ; le noyau plafonne au même
/// nombre par défaut.
const FILE: i32 = 4096;

const PAGE: usize = 4096;
/// Devant ce que garde `confier` : sa taille.
const ENTETE: usize = 8;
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

/// Mémoire secrète neuve : hors du fichier d'échange et des vidages mémoire.
fn memoire(taille: usize) -> Result<OwnedFd> {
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
    rustix::fs::ftruncate(&fd, taille as u64)?;
    Ok(fd)
}

/// `taille` octets d'un descripteur, visibles jusqu'au `Drop`.
#[derive(Debug)]
struct Projection(NonNull<std::ffi::c_void>, usize);

// SAFETY: la projection n'appartient à aucun fil.
#[allow(unsafe_code)]
unsafe impl Send for Projection {}

impl Projection {
    fn ouvrir(fd: BorrowedFd<'_>, taille: usize) -> Result<Self> {
        // SAFETY: nouvelle projection, à une adresse choisie par le noyau.
        #[allow(unsafe_code)]
        let p = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                taille,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                fd,
                0,
            )
        }?;
        let p = NonNull::new(p).ok_or_else(|| Error::other("projection nulle"))?;
        Ok(Projection(p, taille))
    }
}

impl Drop for Projection {
    fn drop(&mut self) {
        // SAFETY: projection faite par `ouvrir`, que plus personne ne lit.
        #[allow(unsafe_code)]
        let _ = unsafe { rustix::mm::munmap(self.0.as_ptr(), self.1) };
    }
}

/// Page secrète partagée avec la réserve : ce qu'on y écrit survit à Ruche.
#[derive(Debug)]
pub struct Coffre(Projection);

impl Coffre {
    fn ouvrir(fd: BorrowedFd<'_>) -> Result<Self> {
        // Une page plus courte que prévu ferait mourir Ruche à la lecture.
        if rustix::fs::fstat(fd)?.st_size < PAGE as _ {
            return Err(Error::other("page trop courte"));
        }
        let p = Projection::ouvrir(fd, PAGE)?;
        Ok(Coffre(p))
    }

    fn page(&self) -> *mut [u8; UTILE] {
        self.0.0.as_ptr().cast()
    }

    fn neuf() -> Result<(OwnedFd, Self)> {
        let fd = memoire(PAGE)?;
        let c = Coffre::ouvrir(fd.as_fd())?;
        Ok((fd, c))
    }

    fn octets(&self) -> Zeroizing<[u8; UTILE]> {
        // SAFETY: projection valide de `PAGE` octets, alignée sur une page.
        // Volatile : la page est partagée.
        #[allow(unsafe_code)]
        Zeroizing::new(unsafe { self.page().read_volatile() })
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
            self.page().write_volatile(*b);
        }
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

    /// Confie `octets` à systemd sous `nom`, dans une mémoire du même genre que
    /// celle de la clé.
    pub fn confier(&self, nom: &str, octets: &[u8]) -> Result<()> {
        let total = ENTETE + octets.len();
        let fd = memoire(total)?;
        let p = Projection::ouvrir(fd.as_fd(), total)?;
        let taille = (octets.len() as u64).to_le_bytes();
        // SAFETY: projection neuve de `total` octets, que personne d'autre ne
        // voit ; les deux copies y tiennent.
        #[allow(unsafe_code)]
        unsafe {
            let debut = p.0.cast::<u8>().as_ptr();
            debut.copy_from_nonoverlapping(taille.as_ptr(), ENTETE);
            debut
                .add(ENTETE)
                .copy_from_nonoverlapping(octets.as_ptr(), octets.len());
        }
        let texte = format!("FDSTORE=1\nFDNAME={nom}\nFDPOLL=0");
        self.dire(&texte, Some(fd.as_fd()))?;
        self.attendre()
    }

    /// Ce que [`Reserve::confier`] a gardé sous un nom qui commence par `debut`,
    /// une seule fois.
    pub fn confies(&self, debut: &str) -> Vec<(String, Zeroizing<Vec<u8>>)> {
        let recus = self.extraire(|nom| nom.starts_with(debut));
        let lire = |fd: &OwnedFd| {
            let total = usize::try_from(rustix::fs::fstat(fd).ok()?.st_size).ok()?;
            if total < ENTETE {
                return None;
            }
            let p = Projection::ouvrir(fd.as_fd(), total).ok()?;
            // SAFETY: projection de `total` octets, au moins l'en-tête. Personne
            // n'y écrit plus après `confier`.
            #[allow(unsafe_code)]
            let tout = unsafe { std::slice::from_raw_parts(p.0.cast::<u8>().as_ptr(), total) };
            let (taille, reste) = tout.split_first_chunk::<ENTETE>()?;
            let taille = usize::try_from(u64::from_le_bytes(*taille)).ok()?;
            Some(Zeroizing::new(reste.get(..taille)?.to_vec()))
        };
        let lus = recus
            .iter()
            .filter_map(|(n, fd)| Some((n.clone(), lire(fd)?)));
        lus.collect()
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

    /// Ouvre `a` en TCP, ou reprend le port gardé : les visiteurs arrivés
    /// entre-temps y attendent. Non bloquant.
    pub fn tcp(&self, a: Adresse) -> Result<TcpListener> {
        if let Some(l) = self.reprendre(TCP, a, |l: &TcpListener| l.local_addr()) {
            l.set_nonblocking(true)?;
            return Ok(l);
        }
        let l = TcpListener::bind(a)?;
        // Les visiteurs d'une relance entière y attendent ; 128 par défaut.
        rustix::net::listen(&l, FILE)?;
        l.set_nonblocking(true)?;
        self.garder(TCP, l.local_addr()?, l.as_fd());
        Ok(l)
    }

    /// Comme [`Reserve::tcp`], en UDP.
    pub fn udp(&self, a: Adresse) -> Result<UdpSocket> {
        if let Some(s) = self.reprendre(UDP, a, |s: &UdpSocket| s.local_addr()) {
            s.set_nonblocking(true)?;
            return Ok(s);
        }
        let s = UdpSocket::bind(a)?;
        s.set_nonblocking(true)?;
        self.garder(UDP, s.local_addr()?, s.as_fd());
        Ok(s)
    }

    /// Rend un port TCP qui ne sert plus. Sans cela systemd le garderait ouvert,
    /// et les visiteurs attendraient une réponse qui ne viendra pas.
    pub fn fermer_tcp(&self, a: Adresse) {
        self.oublier(&nom(TCP, a));
    }

    /// Comme [`Reserve::fermer_tcp`], en UDP.
    pub fn fermer_udp(&self, a: Adresse) {
        self.oublier(&nom(UDP, a));
    }

    /// Rend les ports reçus au démarrage que personne n'a repris.
    pub fn fermer_le_reste(&self) {
        for (nom, _) in self.extraire(|nom| nom.starts_with(TCP) || nom.starts_with(UDP)) {
            self.oublier(&nom);
        }
    }

    fn extraire(&self, voulu: impl Fn(&str) -> bool) -> Vec<(String, OwnedFd)> {
        let mut recus = self.recus.lock().unwrap_or_else(PoisonError::into_inner);
        recus.extract_if(.., |(nom, _)| voulu(nom)).collect()
    }

    fn reprendre<S: From<OwnedFd>>(
        &self,
        genre: &str,
        a: Adresse,
        adresse: impl Fn(&S) -> Result<Adresse>,
    ) -> Option<S> {
        let voulu = nom(genre, a);
        let mut pris = None;
        for (_, fd) in self.extraire(|n| n == voulu) {
            pris = Some(S::from(fd)).filter(|s| adresse(s).is_ok_and(|l| l == a));
        }
        if pris.is_none() {
            // Même port sur une adresse qui recouvre celle-ci : l'ancien
            // réglage empêcherait d'ouvrir le nouveau.
            let recouvre = |n: &str| {
                let Some(reste) = n.strip_prefix(genre) else {
                    return false;
                };
                let Some((ip, port)) = reste.rsplit_once('_') else {
                    return false;
                };
                let partout = |ip: &str| ip == "0.0.0.0" || ip == "[__]";
                port == a.port().to_string() && (partout(ip) || a.ip().is_unspecified())
            };
            let genants = self.extraire(|n| n == voulu || recouvre(n));
            for (n, fd) in genants {
                drop(fd);
                self.oublier(&n);
                // Le port n'est libre qu'une fois la copie de systemd fermée.
                let _ = self.attendre();
            }
        }
        pris
    }

    /// Un port non gardé marche quand même : il se fermera avec Ruche.
    fn garder(&self, genre: &str, a: Adresse, fd: BorrowedFd<'_>) {
        if self.possible() {
            let texte = format!("FDSTORE=1\nFDNAME={}\nFDPOLL=0", nom(genre, a));
            let _ = self.dire(&texte, Some(fd));
        }
    }

    fn oublier(&self, nom: &str) {
        if self.possible() {
            let _ = self.dire(&format!("FDSTOREREMOVE=1\nFDNAME={nom}"), None);
        }
    }
}

/// systemd refuse `:` dans un nom.
fn nom(genre: &str, a: Adresse) -> String {
    format!("{genre}{}", a.to_string().replace(':', "_"))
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
            c.page().cast::<u8>().write_volatile(VERSION + 1);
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
    fn any_bytes_can_be_kept() {
        let s = Systemd::new();
        let r = s.reserve();
        let gros: Vec<u8> = (0..100_000u32).map(|n| n as u8).collect();
        r.confier("vue-1", &gros).unwrap();
        r.confier("vue-2", b"").unwrap();
        let court = rustix::fs::memfd_create("court", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        r.dire("FDSTORE=1\nFDNAME=vue-court", Some(court.as_fd()))
            .unwrap();
        r.attendre().unwrap();
        let lus = s.reserve().confies("vue-");
        assert_eq!(lus.len(), 2);
        assert_eq!(*lus[0].1, gros);
        assert!(lus[1].1.is_empty());
        assert!(s.reserve().coffres().is_empty());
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
    fn a_port_stays_open_between_two_runs() {
        use std::io::{Read, Write};
        let s = Systemd::new();
        let r = s.reserve();
        let l = r.tcp("127.0.0.1:0".parse().unwrap()).unwrap();
        let a = l.local_addr().unwrap();
        let u = r.udp(a).unwrap();
        r.attendre().unwrap();
        // Ruche meurt ; un visiteur arrive avant le suivant.
        drop((l, u, r));
        let mut visiteur = std::net::TcpStream::connect(a).unwrap();
        visiteur.write_all(b"?").unwrap();
        let q = UdpSocket::bind("127.0.0.1:0").unwrap();
        q.send_to(b"!", a).unwrap();
        let r = s.reserve();
        let l = r.tcp(a).unwrap();
        l.set_nonblocking(false).unwrap();
        let mut b = [0; 1];
        l.accept().unwrap().0.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"?");
        assert_eq!(r.udp(a).unwrap().recv(&mut b).unwrap(), 1);
        r.fermer_le_reste();
        r.attendre().unwrap();
        assert_eq!(s.noms().len(), 2, "repris, pas redéposés");
        r.fermer_tcp(a);
        r.fermer_udp(a);
        r.attendre().unwrap();
        drop(l);
        assert!(s.noms().is_empty());
        std::net::TcpStream::connect(a).unwrap_err();
    }

    #[test]
    fn a_port_nobody_wants_is_closed() {
        let s = Systemd::new();
        let r = s.reserve();
        let l = r.tcp("0.0.0.0:0".parse().unwrap()).unwrap();
        let port = l.local_addr().unwrap().port();
        let k = r.tcp("127.0.0.1:0".parse().unwrap()).unwrap();
        let autre = k.local_addr().unwrap();
        r.deposer("cle-a", &contenu(1)).unwrap();
        drop((l, k, r));
        let r = s.reserve();
        // L'adresse a changé : l'ancienne ne bloque pas la nouvelle.
        let a = Adresse::from(([127, 0, 0, 1], port));
        let l = r.tcp(a).unwrap();
        assert_eq!(l.local_addr().unwrap(), a);
        std::net::TcpStream::connect(autre).unwrap();
        r.fermer_le_reste();
        r.attendre().unwrap();
        std::net::TcpStream::connect(autre).unwrap_err();
        assert_eq!(s.noms(), ["cle-a".to_owned(), nom(TCP, a)]);
    }

    /// Plus que la file par défaut (128), arrivés pendant la relance.
    #[test]
    fn a_crowd_waits_for_the_next_run() {
        let s = Systemd::new();
        let r = s.reserve();
        let a = r.tcp("127.0.0.1:0".parse().unwrap()).unwrap();
        let a = a.local_addr().unwrap();
        r.attendre().unwrap();
        drop(r);
        let delai = Duration::from_millis(500);
        let foule: Vec<_> = (0..400)
            .map(|_| std::net::TcpStream::connect_timeout(&a, delai).unwrap())
            .collect();
        let l = s.reserve().tcp(a).unwrap();
        l.set_nonblocking(false).unwrap();
        for _ in &foule {
            l.accept().unwrap();
        }
    }

    #[test]
    fn ports_open_without_systemd() {
        let r = Reserve::aucune();
        let a = "127.0.0.1:0".parse().unwrap();
        let l = r.tcp(a).unwrap();
        r.tcp(l.local_addr().unwrap()).unwrap_err();
        r.udp(a).unwrap();
        r.fermer_le_reste();
    }

    #[test]
    fn a_silent_systemd_does_not_count_as_stored() {
        let s = Systemd::muet();
        s.reserve().deposer("cle-a", &contenu(1)).unwrap_err();
    }
}
