//! Contournement d'un défaut de Pingora 0.9.1 avec les WebSocket.
//!
//! Pingora traite dans la même tâche le corps (vide) de la demande et la
//! réponse du service. Si la réponse « 101 » passe en premier, la fin de ce
//! corps est prise pour la fin de la liaison, qui est coupée. On fait donc
//! attendre la première lecture de quelques tours de la tâche : le corps vide
//! passe toujours avant. À retirer quand Pingora sera corrigé.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use pingora_core::connectors::l4::Connect;
use pingora_core::protocols::l4::socket::SocketAddr;
use pingora_core::protocols::l4::stream::Stream;
use pingora_core::protocols::l4::virt::{VirtualSockOpt, VirtualSocket, VirtualSocketStream};
use pingora_core::upstreams::peer::HttpPeer;
use pingora_core::{Error, ErrorType, OrErr, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::porche::{Octets, Relais, Tete, ouvrir};

/// Le premier tour remplit la file du corps, le deuxième la vide ; un de plus
/// au cas où la réponse est regardée avant.
const TOURS: u8 = 3;

/// Fait passer `peer` par une connexion neuve et patiente, jamais partagée
/// avec les requêtes ordinaires.
pub(crate) fn pour(peer: &mut HttpPeer) {
    neuve(peer, 1, Patient);
}

fn neuve(peer: &mut HttpPeer, groupe: u64, par: impl Connect + Send + Sync + 'static) {
    peer.options.custom_l4 = Some(Arc::new(par));
    peer.options.idle_timeout = Some(Duration::ZERO);
    peer.group_key = groupe;
}

/// Fait passer `peer` par une autre machine du cluster. Connexion neuve à
/// chaque fois : elle porte l'adresse du visiteur.
pub(crate) fn passer(peer: &mut HttpPeer, relais: Arc<dyn Relais>, machines: Vec<u64>, tete: Tete) {
    let par = Passeur {
        relais,
        machines,
        tete,
    };
    neuve(peer, 2, par);
}

#[derive(Debug)]
struct Passeur {
    relais: Arc<dyn Relais>,
    machines: Vec<u64>,
    tete: Tete,
}

#[async_trait]
impl Connect for Passeur {
    async fn connect(&self, _: &SocketAddr) -> Result<Stream> {
        let io = ouvrir(&*self.relais, &self.machines, 0, self.tete)
            .await
            .or_err(ErrorType::ConnectError, "machine injoignable")?;
        let flux = Flux { io, tours: TOURS };
        Ok(VirtualSocketStream::new(Box::new(flux)).into())
    }
}

#[derive(Debug)]
struct Patient;

#[async_trait]
impl Connect for Patient {
    async fn connect(&self, addr: &SocketAddr) -> Result<Stream> {
        let addr = addr
            .as_inet()
            .ok_or_else(|| Error::new(ErrorType::InternalError))?;
        let tcp = TcpStream::connect(addr)
            .await
            .or_err(ErrorType::ConnectError, "service injoignable")?;
        let _ = tcp.set_nodelay(true);
        let flux = Flux {
            io: tcp,
            tours: TOURS,
        };
        Ok(VirtualSocketStream::new(Box::new(flux)).into())
    }
}

#[derive(Debug)]
struct Flux<S> {
    io: S,
    tours: u8,
}

impl<S: AsyncRead + Unpin> AsyncRead for Flux<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.tours > 0 {
            self.tours -= 1;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Flux<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

impl<S: Octets> VirtualSocket for Flux<S> {
    /// Rien à régler : `nodelay` l'est à la connexion.
    fn set_socket_option(&self, _: VirtualSockOpt) -> std::io::Result<()> {
        Ok(())
    }
}
