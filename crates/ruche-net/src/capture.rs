//! Lecture des trames d'une interface de l'hôte (`AF_PACKET`).

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

use crate::link::index;

/// Écoute d'une seule interface, dans les deux sens.
#[derive(Debug)]
pub struct Sniffer(OwnedFd);

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn len_of<T>() -> libc::socklen_t {
    size_of::<T>() as libc::socklen_t
}

impl Sniffer {
    /// Écoute `iface`. [`Sniffer::recv`] rend la main au plus tard après `wait`.
    #[allow(unsafe_code)]
    pub fn open(iface: &str, wait: Duration) -> io::Result<Self> {
        let idx = index(iface).ok_or(io::ErrorKind::NotFound)?;
        // Protocole 0 : rien n'est reçu avant le `bind` sur l'interface.
        // SAFETY: appel sans pointeur ; le descripteur rendu est neuf.
        let fd = unsafe {
            let fd = check(libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                0,
            ))?;
            OwnedFd::from_raw_fd(fd)
        };
        rustix::net::sockopt::set_socket_timeout(
            &fd,
            rustix::net::sockopt::Timeout::Recv,
            Some(wait),
        )?;
        // SAFETY: tout à zéro est une valeur permise de cette structure.
        let mut a: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        a.sll_family = libc::AF_PACKET as u16;
        a.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        a.sll_ifindex = idx as i32;
        // SAFETY: `a` vit pendant l'appel et la longueur est la sienne.
        check(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const a).cast(),
                len_of::<libc::sockaddr_ll>(),
            )
        })?;
        Ok(Sniffer(fd))
    }

    /// Prochaine trame : début copié dans `buf`, longueur réelle rendue.
    /// `None` si rien n'est arrivé à temps.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        use rustix::net::RecvFlags;
        match rustix::net::recv(&self.0, buf, RecvFlags::TRUNC) {
            Ok((_, original)) => Ok(Some(original)),
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Trames perdues par le noyau depuis le dernier appel.
    #[allow(unsafe_code)]
    pub fn dropped(&self) -> u32 {
        let mut s = libc::tpacket_stats {
            tp_packets: 0,
            tp_drops: 0,
        };
        let mut len = len_of::<libc::tpacket_stats>();
        // SAFETY: `s` et `len` vivent pendant l'appel, `len` est la taille de `s`.
        let r = unsafe {
            libc::getsockopt(
                self.0.as_raw_fd(),
                libc::SOL_PACKET,
                libc::PACKET_STATISTICS,
                (&raw mut s).cast(),
                &raw mut len,
            )
        };
        if r == 0 { s.tp_drops } else { 0 }
    }
}
