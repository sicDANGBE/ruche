//! Ce qu'une machine offre aux autres, flux de données, et appel d'une adresse.

use std::fmt;
use std::future::Future;
use std::io::{Error, ErrorKind};
use std::net::IpAddr;
use std::os::fd::AsFd;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use nix::sys::socket::setsockopt;
use nix::sys::socket::sockopt::{KeepAlive, Priority, TcpKeepCount, TcpKeepIdle, TcpKeepInterval};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::{TlsConnector, TlsStream};

use crate::fil::Fil;
use crate::{ClePublique, Identite, LienError, Machine, tls};

/// Réponse à venir.
pub type Attente<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Connexion chiffrée avec une autre machine.
pub type TlsMachine = TlsStream<Fil>;

/// Une adresse locale répond vite ou pas du tout.
const DELAI_LOCAL: Duration = Duration::from_secs(3);
/// Délai pour joindre une adresse, poignée de main comprise.
const DELAI_APPEL: Duration = Duration::from_secs(10);

/// Ce que cette machine fait pour les autres. `de` vient du registre, relu à
/// chaque demande : son rôle est toujours le rôle actuel.
pub trait Service: Send + Sync + fmt::Debug {
    /// Répond à un appel.
    fn appel(&self, de: Machine, genre: u8, corps: Vec<u8>)
    -> Attente<'_, Result<Vec<u8>, String>>;
    /// Sert un flux.
    fn flux(&self, de: Machine, ouverture: Vec<u8>, flux: Flux) -> Attente<'_, ()>;
}

/// Flux de données avec une autre machine, coupé dès qu'elle quitte le registre.
pub struct Flux {
    tls: TlsMachine,
    exclue: Pin<Box<dyn Future<Output = ()> + Send + Sync>>,
}

impl fmt::Debug for Flux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Flux")
    }
}

impl Flux {
    pub(crate) fn nouveau(tls: TlsMachine, mut admise: watch::Receiver<bool>) -> Self {
        surveiller(tls.get_ref().0);
        Flux {
            tls,
            exclue: Box::pin(async move {
                let _ = admise.wait_for(|a| !a).await;
            }),
        }
    }

    fn admise(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
        match self.exclue.as_mut().poll(cx) {
            Poll::Pending => Ok(()),
            Poll::Ready(()) => {
                // Un futur fini ne se relance pas : la suite reste refusée.
                self.exclue = Box::pin(async {});
                Err(Error::new(ErrorKind::ConnectionAborted, "machine exclue"))
            }
        }
    }
}

impl AsyncRead for Flux {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.admise(cx)?;
        Pin::new(&mut self.tls).poll_read(cx, buf)
    }
}

impl AsyncWrite for Flux {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.admise(cx)?;
        Pin::new(&mut self.tls).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.admise(cx)?;
        Pin::new(&mut self.tls).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let _ = ready!(Pin::new(&mut self.tls).poll_shutdown(cx));
        Poll::Ready(Ok(()))
    }
}

/// Adresse de la maison (ou de la machine), à essayer avant de sortir sur Internet.
fn locale(adresse: &str) -> bool {
    let hote = adresse.rsplit_once(':').map_or(adresse, |(h, _)| h);
    match hote.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => a.is_private() || a.is_loopback() || a.is_link_local(),
        Ok(IpAddr::V6(a)) => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
        Err(_) => false,
    }
}

/// Adresses dans l'ordre d'essai : les locales d'abord, sinon l'ordre donné.
pub(crate) fn ordre(adresses: &[String]) -> Vec<&String> {
    let (mut a, b): (Vec<_>, Vec<_>) = adresses.iter().partition(|a| locale(a));
    a.extend(b);
    a
}

/// Appelle la machine `cle` à la première adresse qui répond avec cette clé,
/// `bonne` d'abord, et dit laquelle.
pub(crate) async fn joindre(
    moi: &Identite,
    cle: ClePublique,
    bonne: Option<&String>,
    adresses: &[String],
    prioritaire: bool,
) -> Result<(TlsMachine, String), LienError> {
    let cfg = tls::client(moi, cle)?;
    let autres = ordre(adresses).into_iter().filter(|a| Some(*a) != bonne);
    for adresse in bonne.into_iter().chain(autres) {
        let essai = async {
            let tcp = TcpStream::connect(adresse.as_str()).await?;
            let _ = tcp.set_nodelay(true);
            let fil = Fil::nouveau(tcp.into_std()?, Vec::new())?;
            if prioritaire {
                prioriser(&fil);
            }
            TlsConnector::from(cfg.clone())
                .connect(tls::nom(), fil)
                .await
        };
        let delai = if locale(adresse) {
            DELAI_LOCAL
        } else {
            DELAI_APPEL
        };
        match tokio::time::timeout(delai, essai).await {
            Ok(Ok(s)) => return Ok((TlsStream::from(s), adresse.clone())),
            Ok(Err(e)) => ruche_journal::detail!("machine à {adresse} : {e}"),
            Err(_) => ruche_journal::detail!("machine à {adresse} : pas de réponse"),
        }
    }
    Err(LienError::Absente)
}

/// Vrai si la machine `cle` répond à l'une de ces adresses. Elle prouve sa clé
/// avant de regarder qui appelle : pas besoin d'être dans son registre.
pub async fn repond(cle: ClePublique, adresses: &[String]) -> bool {
    match Identite::passagere() {
        Some(moi) => joindre(&moi, cle, None, adresses, false).await.is_ok(),
        None => false,
    }
}

/// Le contrôle passe avant les copies de données dans la file de la machine.
pub(crate) fn prioriser(fil: &Fil) {
    let _ = setsockopt(fil, Priority, &6);
}

/// Une connexion peut rester des heures sans un octet (une base de données) : TCP
/// vérifie que l'autre bout est là, ce qui empêche aussi une box de l'oublier,
/// et la dit morte au bout de 30 s.
pub fn surveiller(s: &impl AsFd) {
    let _ = setsockopt(s, TcpKeepIdle, &15);
    let _ = setsockopt(s, TcpKeepInterval, &5);
    let _ = setsockopt(s, TcpKeepCount, &3);
    let _ = setsockopt(s, KeepAlive, &true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_come_first() {
        let a = [
            "maison.example.org:443",
            "192.168.0.7:443",
            "203.0.113.4:443",
            "[fd00::7]:443",
        ]
        .map(String::from);
        let vus: Vec<_> = ordre(&a).into_iter().map(String::as_str).collect();
        assert_eq!(
            vus,
            [
                "192.168.0.7:443",
                "[fd00::7]:443",
                "maison.example.org:443",
                "203.0.113.4:443"
            ]
        );
    }
}
