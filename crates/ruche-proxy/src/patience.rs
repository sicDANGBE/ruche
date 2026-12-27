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

/// Le premier tour remplit la file du corps, le deuxième la vide ; un de plus
/// au cas où la réponse est regardée avant.
const TOURS: u8 = 3;

/// Fait passer `peer` par une connexion neuve et patiente, jamais partagée
/// avec les requêtes ordinaires.
pub(crate) fn pour(peer: &mut HttpPeer) {
    peer.options.custom_l4 = Some(Arc::new(Patient));
    peer.options.idle_timeout = Some(Duration::ZERO);
    peer.group_key = 1;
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
        let flux = Flux { tcp, tours: TOURS };
        Ok(VirtualSocketStream::new(Box::new(flux)).into())
    }
}

#[derive(Debug)]
struct Flux {
    tcp: TcpStream,
    tours: u8,
}

impl AsyncRead for Flux {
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
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Flux {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

impl VirtualSocket for Flux {
    fn set_socket_option(&self, opt: VirtualSockOpt) -> std::io::Result<()> {
        match opt {
            VirtualSockOpt::NoDelay => self.tcp.set_nodelay(true),
            _ => Ok(()),
        }
    }
}
