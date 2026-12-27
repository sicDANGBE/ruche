//! Faux systemd : garde ce qu'on lui confie, comme une unité avec
//! `FileDescriptorStoreMax`.

use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};

use crate::Reserve;

type Gardes = Arc<Mutex<Vec<(String, OwnedFd)>>>;

/// La réserve, qui survit aux trousseaux du test.
#[derive(Debug)]
pub struct Systemd {
    adresse: SocketAddr,
    gardes: Gardes,
    _socket: Option<UnixDatagram>,
}

fn ecouter(s: &UnixDatagram, gardes: &Gardes) -> std::io::Result<()> {
    loop {
        let mut octets = [0; 512];
        let mut place = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
        let mut joint = RecvAncillaryBuffer::new(&mut place);
        let mut iov = [IoSliceMut::new(&mut octets)];
        let n = recvmsg(s, &mut iov, &mut joint, RecvFlags::CMSG_CLOEXEC)?.bytes;
        let fds: Vec<OwnedFd> = joint
            .drain()
            .filter_map(|m| match m {
                RecvAncillaryMessage::ScmRights(f) => Some(f),
                _ => None,
            })
            .flatten()
            .collect();
        let texte = String::from_utf8_lossy(&octets[..n]).into_owned();
        let champ = |k: &str| {
            let mut l = texte.lines().filter_map(|l| l.split_once('='));
            l.find(|(c, _)| *c == k).map(|(_, v)| v.to_owned())
        };
        let mut g = gardes.lock().unwrap_or_else(|e| e.into_inner());
        let nom = champ("FDNAME").unwrap_or_default();
        if champ("FDSTORE").is_some() {
            g.extend(fds.into_iter().map(|f| (nom.clone(), f)));
        } else if champ("FDSTOREREMOVE").is_some() {
            g.retain(|(n, _)| *n != nom);
        }
        // `BARRIER` : le tube reçu se ferme ici.
    }
}

impl Systemd {
    fn a(muet: bool) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let nom = format!("ruche-essai-{}-{n}", std::process::id());
        let adresse = SocketAddr::from_abstract_name(nom).expect("nom court");
        let s = UnixDatagram::bind_addr(&adresse).expect("socket d'essai");
        let gardes = Gardes::default();
        let g = gardes.clone();
        let garde = match muet {
            true => Some(s),
            false => {
                std::thread::spawn(move || ecouter(&s, &g));
                None
            }
        };
        Systemd {
            adresse,
            gardes,
            _socket: garde,
        }
    }

    /// Réserve vide.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self::a(false)
    }

    /// Ne répond jamais.
    pub fn muet() -> Self {
        Self::a(true)
    }

    /// Ce que reçoit un Ruche qui démarre.
    pub fn reserve(&self) -> Reserve {
        let g = self.gardes.lock().unwrap_or_else(|e| e.into_inner());
        let copie = |(n, f): &(String, OwnedFd)| Some((n.clone(), f.try_clone().ok()?));
        Reserve {
            notify: Some(self.adresse.clone()),
            recus: Mutex::new(g.iter().filter_map(copie).collect()),
        }
    }

    /// Noms gardés.
    pub fn noms(&self) -> Vec<String> {
        let g = self.gardes.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().map(|(n, _)| n.clone()).collect()
    }
}
