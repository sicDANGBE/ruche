//! Ce qu'une machine offre aux autres, flux de données, et appel d'une adresse.

use std::fmt;
use std::future::Future;
use std::io::{Error, ErrorKind};
use std::net::IpAddr;
use std::os::fd::AsFd;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use nix::sys::socket::{setsockopt, sockopt::Priority};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::{TlsConnector, TlsStream};

use crate::trame::{self, Accueil, MAX_CORPS, Ouverture};
use crate::{ClePublique, Identite, LienError, Machine, tls};

/// Réponse à venir.
pub type Attente<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Connexion chiffrée avec une autre machine.
pub type TlsMachine = TlsStream<TcpStream>;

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
    /// Machine inconnue qui présente une invitation. Refusé par défaut.
    fn rejoindre(&self, cle: ClePublique, corps: Vec<u8>) -> Attente<'_, Result<Vec<u8>, String>> {
        let _ = (cle, corps);
        Box::pin(async { Err("aucune invitation en cours".into()) })
    }
}

/// Flux de données avec une autre machine, coupé dès qu'elle quitte le registre.
pub struct Flux {
    tls: TlsMachine,
    exclue: Attente<'static, ()>,
}

impl fmt::Debug for Flux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Flux")
    }
}

impl Flux {
    pub(crate) fn nouveau(tls: TlsMachine, mut admise: watch::Receiver<bool>) -> Self {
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

/// Appelle la machine `cle` à la première adresse qui répond avec cette clé.
pub(crate) async fn joindre(
    moi: &Identite,
    cle: ClePublique,
    adresses: &[String],
    prioritaire: bool,
) -> Result<(String, TlsMachine), LienError> {
    let cfg = tls::client(moi, cle)?;
    for adresse in ordre(adresses) {
        let essai = async {
            let tcp = TcpStream::connect(adresse.as_str()).await?;
            let _ = tcp.set_nodelay(true);
            if prioritaire {
                prioriser(&tcp);
            }
            TlsConnector::from(cfg.clone())
                .connect(tls::nom(), tcp)
                .await
        };
        let delai = if locale(adresse) {
            DELAI_LOCAL
        } else {
            DELAI_APPEL
        };
        match tokio::time::timeout(delai, essai).await {
            Ok(Ok(s)) => return Ok((adresse.clone(), TlsStream::from(s))),
            Ok(Err(e)) => ruche_journal::detail!("machine à {adresse} : {e}"),
            Err(_) => ruche_journal::detail!("machine à {adresse} : pas de réponse"),
        }
    }
    Err(LienError::Absente)
}

/// Le contrôle passe avant les copies de données dans la file de la machine.
pub(crate) fn prioriser(tcp: &TcpStream) {
    let _ = setsockopt(&tcp.as_fd(), Priority, &6);
}

/// Présente une invitation à la machine `cle`, sans être encore au registre.
/// Rend l'adresse qui a répondu, et la réponse.
pub async fn rejoindre(
    moi: &Identite,
    cle: ClePublique,
    adresses: &[String],
    corps: Vec<u8>,
) -> Result<(String, Vec<u8>), LienError> {
    let (adresse, mut s) = joindre(moi, cle, adresses, false).await?;
    let echange = async {
        trame::envoyer(&mut s, &Ouverture::Rejoindre { corps }).await?;
        trame::recevoir(&mut s, MAX_CORPS).await
    };
    match tokio::time::timeout(Duration::from_secs(30), echange).await {
        Ok(Ok(Accueil::Bienvenue { corps, .. })) => Ok((adresse, corps)),
        Ok(Ok(Accueil::Refus { raison })) => Err(LienError::Refus(raison)),
        _ => Err(LienError::SansReponse),
    }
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
