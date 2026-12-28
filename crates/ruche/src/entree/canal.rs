//! Échange entre `ruche` et `ruche-entree`, par un socket local. `ruche` envoie
//! des vues entières ; l'entrée répond par de courts messages, et y joint les
//! connexions des autres machines, et ce qu'il faut leur passer.

use std::collections::VecDeque;
use std::io::{Error, ErrorKind, IoSlice, IoSliceMut, Result};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ruche_journal::Level;
use ruche_proxy::{Arrivee, Tete};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::{Deserialize, Serialize};
use tokio::io::Interest;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::moteur::{Passage, Relayee, Retours};
use super::vue::{Vue, VueError};

/// Taille d'un message, au plus.
const MAX_VUE: usize = 64 << 20;
const MAX_DIT: usize = 64 << 10;
/// Descripteurs joints à un seul envoi, et reçus sans leur message.
const JOINTS: usize = 4;
/// Messages de l'entrée repris au journal par minute, au plus.
const PAROLES: u32 = 60;
/// Entre deux essais de joindre `ruche`.
const RAPPEL: Duration = Duration::from_millis(200);

/// Début d'un message de `ruche` qui n'est pas une vue, mais un visiteur venu
/// d'une autre machine ; sa liaison est jointe. Jamais le numéro d'un format.
const RELAYEE: [u8; 4] = u32::MAX.to_le_bytes();

/// Ce que dit l'entrée.
#[derive(Debug, Serialize, Deserialize)]
enum Dit {
    /// La vue de ce numéro est servie.
    Servie(u64),
    /// Une autre machine est arrivée par le 443 ; sa socket est jointe.
    Machine { lu: Vec<u8>, adresse: SocketAddr },
    /// Message à garder dans le journal de Ruche.
    Journal { niveau: Level, texte: String },
    /// Visiteur à passer à une autre machine ; sa liaison est jointe.
    Passer { machine: u64, tete: Tete },
}

/// Lit des messages, et prend les descripteurs joints.
struct Lecteur<'a> {
    flux: &'a UnixStream,
    max: usize,
    recu: Vec<u8>,
    joints: VecDeque<OwnedFd>,
}

impl<'a> Lecteur<'a> {
    fn new(flux: &'a UnixStream, max: usize) -> Self {
        Lecteur {
            flux,
            max,
            recu: Vec::new(),
            joints: VecDeque::new(),
        }
    }

    /// Message suivant. Abandonner cette attente ne perd rien.
    async fn lire(&mut self) -> Result<Vec<u8>> {
        loop {
            if let Some((taille, reste)) = self.recu.split_first_chunk() {
                let taille = u32::from_le_bytes(*taille) as usize;
                if taille > self.max {
                    return Err(Error::other("message trop long"));
                }
                if let Some(m) = reste.get(..taille) {
                    let m = m.to_vec();
                    self.recu.drain(..4 + taille);
                    return Ok(m);
                }
            }
            self.flux.readable().await?;
            match self.flux.try_io(Interest::READABLE, || {
                recevoir(self.flux.as_fd(), &mut self.recu, &mut self.joints)
            }) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
            if self.joints.len() > JOINTS {
                return Err(Error::other("trop de descripteurs"));
            }
        }
    }
}

fn recevoir(
    flux: BorrowedFd<'_>,
    recu: &mut Vec<u8>,
    joints: &mut VecDeque<OwnedFd>,
) -> Result<usize> {
    let mut octets = [0; 16 << 10];
    let mut place = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(JOINTS))];
    let mut annexe = RecvAncillaryBuffer::new(&mut place);
    let mut iov = [IoSliceMut::new(&mut octets)];
    let sans_attendre = RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT;
    let n = recvmsg(flux, &mut iov, &mut annexe, sans_attendre)?.bytes;
    recu.extend_from_slice(&octets[..n]);
    for m in annexe.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = m {
            joints.extend(fds);
        }
    }
    Ok(n)
}

/// Envoie un message ; `joint` part avec son premier octet.
async fn envoyer(flux: &UnixStream, corps: &[u8], joint: Option<BorrowedFd<'_>>) -> Result<()> {
    let taille = u32::try_from(corps.len()).map_err(Error::other)?;
    let taille = taille.to_le_bytes();
    let mut parti = 0;
    if let Some(fd) = joint {
        parti = flux
            .async_io(Interest::WRITABLE, || {
                let mut place = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut annexe = SendAncillaryBuffer::new(&mut place);
                let fds = [fd];
                if !annexe.push(SendAncillaryMessage::ScmRights(&fds)) {
                    return Err(Error::other("pas de place pour un descripteur"));
                }
                let iov = [IoSlice::new(&taille)];
                let sans_attendre = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
                Ok(sendmsg(flux, &iov, &mut annexe, sans_attendre)?)
            })
            .await?;
    }
    ecrire(flux, &taille[parti..]).await?;
    ecrire(flux, corps).await
}

async fn ecrire(flux: &UnixStream, mut octets: &[u8]) -> Result<()> {
    while !octets.is_empty() {
        flux.writable().await?;
        match flux.try_write(octets) {
            Ok(n) => octets = &octets[n..],
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Une seule ligne, sans rien qui commande un terminal.
fn sobre(texte: &str) -> String {
    let net = |c: char| if c.is_control() { ' ' } else { c };
    texte.chars().take(2000).map(net).collect()
}

/// Côté `ruche` : garde le contact avec l'entrée. Seul le compte `uid` est écouté.
pub async fn tenir(
    l: UnixListener,
    uid: u32,
    vues: watch::Receiver<Option<Arc<Vue>>>,
    mut relayees: mpsc::Receiver<Relayee>,
    retours: Retours,
    reliee: watch::Sender<bool>,
) {
    let suivante = || async {
        loop {
            match l.accept().await {
                Ok((flux, _)) if flux.peer_cred().is_ok_and(|c| c.uid() == uid) => return flux,
                Ok(_) => ruche_journal::warn!("socket de l'entrée : compte inconnu refusé"),
                Err(_) => tokio::time::sleep(RAPPEL).await,
            }
        }
    };
    let mut prochaine = None;
    loop {
        let flux = match prochaine.take() {
            Some(f) => f,
            None => suivante().await,
        };
        reliee.send_replace(true);
        tokio::select! {
            e = parler(&flux, vues.clone(), &mut relayees, &retours) => {
                reliee.send_replace(false);
                ruche_journal::detail!("entrée partie : {e}");
            }
            // L'entrée a redémarré sans que l'ancienne connexion soit tombée.
            f = suivante() => prochaine = Some(f),
        }
    }
}

async fn parler(
    flux: &UnixStream,
    mut vues: watch::Receiver<Option<Arc<Vue>>>,
    relayees: &mut mpsc::Receiver<Relayee>,
    retours: &Retours,
) -> Error {
    let dire = async {
        vues.mark_changed();
        loop {
            tokio::select! {
                Ok(()) = vues.changed() => {}
                Some(r) = relayees.recv() => {
                    if let Err(e) = remettre(flux, &r).await {
                        return e;
                    }
                    continue;
                }
                else => std::future::pending::<()>().await,
            }
            let vue = vues.borrow_and_update().clone();
            if let Some(v) = vue
                && let Err(e) = envoyer(flux, &v.octets(), None).await
            {
                return e;
            }
        }
    };
    let ecouter = async {
        let mut lecteur = Lecteur::new(flux, MAX_DIT);
        let (mut depuis, mut paroles) = (Instant::now(), 0);
        loop {
            let m = match lecteur.lire().await {
                Ok(m) => m,
                Err(e) => return e,
            };
            match postcard::from_bytes(&m) {
                Ok(Dit::Servie(n)) => {
                    retours.servie.send_replace(n);
                }
                Ok(Dit::Machine { lu, adresse }) => {
                    let Some(fd) = lecteur.joints.pop_front() else {
                        return Error::other("connexion annoncée mais absente");
                    };
                    let _ = retours
                        .machines
                        .try_send((TcpStream::from(fd), lu, adresse));
                }
                Ok(Dit::Passer { machine, tete }) => {
                    let Some(fil) = lecteur.joints.pop_front() else {
                        return Error::other("visiteur annoncé mais absent");
                    };
                    let p = Passage { machine, tete, fil };
                    let _ = retours.passages.try_send(p);
                }
                Ok(Dit::Journal { niveau, texte }) => {
                    if depuis.elapsed() > Duration::from_secs(60) {
                        (depuis, paroles) = (Instant::now(), 0);
                    }
                    paroles += 1;
                    if paroles <= PAROLES {
                        ruche_journal::emit(niveau, &format!("entrée : {}", sobre(&texte)));
                    } else if paroles == PAROLES + 1 {
                        ruche_journal::warn!(
                            "entrée : trop de messages, la suite est dans `journalctl -u ruche-entree`"
                        );
                    }
                }
                // D'une version plus récente.
                Err(_) => {}
            }
        }
    };
    tokio::select! { e = dire => e, e = ecouter => e }
}

async fn remettre(flux: &UnixStream, r: &Relayee) -> Result<()> {
    let m = postcard::to_extend(&(r.tete, r.sure), RELAYEE.to_vec()).map_err(Error::other)?;
    envoyer(flux, &m, Some(r.fil.as_fd())).await
}

/// Ce que l'entrée fait passer à `ruche`.
#[derive(Debug)]
pub struct Envois {
    /// Dernière vue servie.
    pub servie: watch::Receiver<u64>,
    /// Connexions des autres machines.
    pub machines: mpsc::Receiver<Arrivee>,
    /// Visiteurs à passer aux autres machines.
    pub passages: mpsc::Receiver<Passage>,
    /// Messages du journal.
    pub journal: mpsc::Receiver<(Level, String)>,
}

/// Côté entrée : reçoit les vues de `ruche`, et le rappelle quand il s'arrête.
/// Rend la main quand `encore` devient faux.
pub async fn suivre(
    socket: &Path,
    vues: &watch::Sender<Option<Arc<Vue>>>,
    relayees: &mpsc::Sender<Relayee>,
    mut envois: Envois,
    encore: impl Fn() -> bool,
) {
    while encore() {
        if let Ok(flux) = UnixStream::connect(socket).await {
            // Celles d'avant ont abandonné.
            while envois.machines.try_recv().is_ok() {}
            let e = ecouter(&flux, vues, relayees, &mut envois).await;
            ruche_journal::detail!("`ruche` est parti : {e}");
            continue;
        }
        tokio::time::sleep(RAPPEL).await;
    }
}

async fn ecouter(
    flux: &UnixStream,
    vues: &watch::Sender<Option<Arc<Vue>>>,
    relayees: &mpsc::Sender<Relayee>,
    envois: &mut Envois,
) -> Error {
    let mut lecteur = Lecteur::new(flux, MAX_VUE);
    let mut inconnu = None;
    loop {
        let (dit, joint) = tokio::select! {
            m = lecteur.lire() => {
                if let Ok(Some(suite)) = m.as_ref().map(|m| m.strip_prefix(&RELAYEE)) {
                    let Some(fil) = lecteur.joints.pop_front() else {
                        return Error::other("visiteur annoncé mais absent");
                    };
                    if let Ok((tete, sure)) = postcard::from_bytes(suite) {
                        let fil = fil.into();
                        let _ = relayees.try_send(Relayee { tete, sure, fil });
                    }
                    continue;
                }
                match m.map(|m| Vue::lire(&m)) {
                    Ok(Ok(mut v)) => {
                        if let Some(a) = &*vues.borrow() {
                            v.completer(a);
                        }
                        vues.send_replace(Some(Arc::new(v)));
                    }
                    Ok(Err(e)) if inconnu.as_ref() != Some(&e) => {
                        dire_inconnu(&e);
                        inconnu = Some(e);
                    }
                    Ok(Err(_)) => {}
                    Err(e) => return e,
                }
                continue;
            }
            Ok(()) = envois.servie.changed() => (Dit::Servie(*envois.servie.borrow_and_update()), None),
            Some((tcp, lu, adresse)) = envois.machines.recv() => (Dit::Machine { lu, adresse }, Some(tcp.into())),
            Some(p) = envois.passages.recv() => {
                let Passage { machine, tete, fil } = p;
                (Dit::Passer { machine, tete }, Some(fil))
            }
            Some((niveau, texte)) = envois.journal.recv() => (Dit::Journal { niveau, texte }, None),
        };
        let Ok(m) = postcard::to_stdvec(&dit) else {
            continue;
        };
        if let Err(e) = envoyer(flux, &m, joint.as_ref().map(OwnedFd::as_fd)).await {
            return e;
        }
    }
}

fn dire_inconnu(e: &VueError) {
    ruche_journal::error!(
        "réglages de `ruche` refusés ({e}) : les précédents restent servis. \
         Relancez l'entrée : `sudo systemctl restart ruche-entree`"
    );
}
