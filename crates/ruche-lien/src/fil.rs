//! Socket d'une autre machine. Celle qui arrive par le 443 a déjà parlé : ses
//! premiers octets, lus par l'entrée, passent avant ceux de la socket.

use std::io::{Error, ErrorKind, Result};

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use nix::sys::socket::{MsgFlags, recv, send};
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::TcpStream;

/// Connexion TCP. Chaque lecture et chaque écriture demande de ne pas attendre :
/// l'entrée, si elle était piratée, pourrait rendre bloquante la socket qu'elle
/// partage encore.
#[derive(Debug)]
pub struct Fil {
    lu: Vec<u8>,
    rendu: usize,
    tcp: TcpStream,
}

impl Fil {
    /// `lu` : octets déjà reçus sur `tcp`.
    pub fn nouveau(tcp: std::net::TcpStream, lu: Vec<u8>) -> Result<Self> {
        tcp.set_nonblocking(true)?;
        Ok(Fil {
            lu,
            rendu: 0,
            tcp: TcpStream::from_std(tcp)?,
        })
    }
}

impl AsFd for Fil {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.tcp.as_fd()
    }
}

impl AsyncRead for Fil {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<()>> {
        let reste = &self.lu[self.rendu..];
        if !reste.is_empty() {
            let n = reste.len().min(buf.remaining());
            buf.put_slice(&reste[..n]);
            self.rendu += n;
            if self.rendu == self.lu.len() {
                (self.lu, self.rendu) = (Vec::new(), 0);
            }
            return Poll::Ready(Ok(()));
        }
        loop {
            ready!(self.tcp.poll_read_ready(cx))?;
            let place = buf.initialize_unfilled();
            let fd = self.tcp.as_raw_fd();
            let lire = || recv(fd, place, MsgFlags::MSG_DONTWAIT).map_err(Error::from);
            match self.tcp.try_io(Interest::READABLE, lire) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                r => {
                    buf.advance(r?);
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

impl AsyncWrite for Fil {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        octets: &[u8],
    ) -> Poll<Result<usize>> {
        let sans_attendre = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_NOSIGNAL;
        loop {
            ready!(self.tcp.poll_write_ready(cx))?;
            let ecrire = || send(self.tcp.as_raw_fd(), octets, sans_attendre).map_err(Error::from);
            match self.tcp.try_io(Interest::WRITABLE, ecrire) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                r => return Poll::Ready(r),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_socket_made_blocking_by_its_other_owner_never_blocks() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut loin = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (tcp, _) = l.accept().unwrap();
        let partagee = tcp.try_clone().unwrap();
        let mut f = Fil::nouveau(tcp, b"sal".to_vec()).unwrap();
        std::io::Write::write_all(&mut loin, b"ut").unwrap();
        let mut b = [0; 5];
        f.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"salut");
        partagee.set_nonblocking(false).unwrap();
        // Prête pour tokio, mais l'autre a déjà tout pris.
        std::io::Write::write_all(&mut loin, b"x").unwrap();
        f.tcp.readable().await.unwrap();
        std::io::Read::read_exact(&mut &partagee, &mut [0; 1]).unwrap();
        let court = Duration::from_millis(100);
        tokio::time::timeout(court, f.read(&mut b))
            .await
            .unwrap_err();
        // Écrire plus que la socket ne peut tenir.
        let gros = vec![0; 64 << 20];
        tokio::time::timeout(court, f.write_all(&gros))
            .await
            .unwrap_err();
    }
}
