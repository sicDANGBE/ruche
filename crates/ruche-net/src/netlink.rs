//! Messages netlink minimaux (construction des attributs, envoi, accusés).
//! Sert à rtnetlink (ponts, veth, adresses) et à nf_tables.

use std::io;
use std::os::fd::OwnedFd;

use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, Protocol, RecvFlags, SendFlags, SocketType};

/// `NETLINK_ROUTE`.
pub const NETLINK_ROUTE: u32 = 0;
/// `NETLINK_NETFILTER`.
pub const NETLINK_NETFILTER: u32 = 12;

/// `NLM_F_REQUEST`.
pub const F_REQUEST: u16 = 0x1;
/// `NLM_F_ACK`.
pub const F_ACK: u16 = 0x4;
/// `NLM_F_EXCL`.
pub const F_EXCL: u16 = 0x200;
/// `NLM_F_CREATE`.
pub const F_CREATE: u16 = 0x400;
/// `NLM_F_APPEND`.
pub const F_APPEND: u16 = 0x800;
/// `NLM_F_DUMP` : lister au lieu de lire un seul objet.
pub const F_DUMP: u16 = 0x300;
/// `NLM_F_REPLACE`.
pub const F_REPLACE: u16 = 0x100;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
/// `NLM_F_DUMP_INTR` : l'objet listé a changé pendant la lecture.
const F_DUMP_INTR: u16 = 0x10;
const NLA_F_NESTED: u16 = 0x8000;
const HEADER: usize = 16;

fn align(n: usize) -> usize {
    (n + 3) & !3
}

/// Un message netlink en construction.
#[derive(Debug, Clone)]
pub struct Msg {
    buf: Vec<u8>,
    nests: Vec<usize>,
    /// Le message attend un accusé (`NLM_F_ACK`).
    pub wants_ack: bool,
}

impl Msg {
    /// En-tête de type `ty` avec les drapeaux `flags`.
    pub fn new(ty: u16, flags: u16) -> Self {
        let mut buf = vec![0u8; HEADER];
        buf[4..6].copy_from_slice(&ty.to_ne_bytes());
        buf[6..8].copy_from_slice(&flags.to_ne_bytes());
        Self {
            buf,
            nests: Vec::new(),
            wants_ack: flags & F_ACK != 0,
        }
    }

    /// Octets bruts (en-tête de famille : `nfgenmsg`, `ifinfomsg`…), alignés.
    pub fn raw(&mut self, data: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(data);
        self.buf.resize(align(self.buf.len()), 0);
        self
    }

    /// Attribut.
    pub fn attr(&mut self, ty: u16, data: &[u8]) -> &mut Self {
        let len = (4 + data.len()) as u16;
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&ty.to_ne_bytes());
        self.buf.extend_from_slice(data);
        self.buf.resize(align(self.buf.len()), 0);
        self
    }

    /// Chaîne terminée par un octet nul.
    pub fn attr_str(&mut self, ty: u16, s: &str) -> &mut Self {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.attr(ty, &v)
    }

    /// Entier 32 bits gros-boutiste (nf_tables).
    pub fn attr_be32(&mut self, ty: u16, v: u32) -> &mut Self {
        self.attr(ty, &v.to_be_bytes())
    }

    /// Entier 32 bits natif (rtnetlink).
    pub fn attr_u32(&mut self, ty: u16, v: u32) -> &mut Self {
        self.attr(ty, &v.to_ne_bytes())
    }

    /// Ouvre un attribut imbriqué.
    pub fn nest(&mut self, ty: u16) -> &mut Self {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&0u16.to_ne_bytes());
        self.buf
            .extend_from_slice(&(ty | NLA_F_NESTED).to_ne_bytes());
        self
    }

    /// Ferme le dernier attribut imbriqué.
    pub fn end(&mut self) -> &mut Self {
        let start = self.nests.pop().expect("nest/end équilibrés");
        let len = (self.buf.len() - start) as u16;
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        self
    }

    /// Octets finaux avec le numéro de séquence.
    pub fn finish(&self, seq: u32) -> Vec<u8> {
        assert!(self.nests.is_empty(), "attribut imbriqué non fermé");
        let mut b = self.buf.clone();
        let len = b.len() as u32;
        b[0..4].copy_from_slice(&len.to_ne_bytes());
        b[8..12].copy_from_slice(&seq.to_ne_bytes());
        b
    }
}

/// Socket netlink vers le noyau.
#[derive(Debug)]
pub struct Socket {
    fd: OwnedFd,
}

impl Socket {
    /// Ouvre une socket du protocole donné, dans le namespace réseau courant du fil.
    pub fn open(protocol: u32) -> io::Result<Self> {
        let proto = Protocol::from_raw(
            std::num::NonZeroU32::new(protocol).unwrap_or(std::num::NonZeroU32::MIN),
        );
        let proto = if protocol == 0 { None } else { Some(proto) };
        let fd = rustix::net::socket(AddressFamily::NETLINK, SocketType::RAW, proto)?;
        rustix::net::bind(&fd, &SocketAddrNetlink::new(0, 0))?;
        Ok(Self { fd })
    }

    /// Envoie des messages (concaténés) et attend un accusé pour chacun de
    /// ceux qui en demandent. Renvoie la première erreur du noyau.
    pub fn transact(&self, msgs: &[(u32, &Msg)]) -> io::Result<()> {
        let mut out = Vec::new();
        let mut pending: Vec<u32> = Vec::new();
        for (seq, m) in msgs {
            out.extend_from_slice(&m.finish(*seq));
            if m.wants_ack {
                pending.push(*seq);
            }
        }
        rustix::net::sendto(
            &self.fd,
            &out,
            SendFlags::empty(),
            &SocketAddrNetlink::new(0, 0),
        )?;
        let mut buf = vec![0u8; 64 * 1024];
        while !pending.is_empty() {
            let n = rustix::net::recv(&self.fd, &mut buf, RecvFlags::empty())?.0;
            let mut off = 0;
            while off + HEADER <= n {
                let len =
                    u32::from_ne_bytes(buf[off..off + 4].try_into().expect("4 octets")) as usize;
                let ty = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().expect("2 octets"));
                let seq = u32::from_ne_bytes(buf[off + 8..off + 12].try_into().expect("4 octets"));
                if len < HEADER || off + len > n {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "réponse netlink tronquée",
                    ));
                }
                if ty == NLMSG_ERROR {
                    let code = i32::from_ne_bytes(
                        buf[off + HEADER..off + HEADER + 4]
                            .try_into()
                            .expect("4 octets"),
                    );
                    pending.retain(|s| *s != seq);
                    if code != 0 {
                        return Err(io::Error::from_raw_os_error(-code));
                    }
                } else if ty == NLMSG_DONE {
                    pending.retain(|s| *s != seq);
                }
                off += align(len);
            }
        }
        Ok(())
    }

    /// Demande une liste (`NLM_F_DUMP`) et renvoie le corps de chaque réponse,
    /// sans l'en-tête netlink. `Interrupted` si la liste a changé entre-temps.
    pub fn dump(&self, msg: &Msg) -> io::Result<Vec<Vec<u8>>> {
        rustix::net::sendto(
            &self.fd,
            &msg.finish(1),
            SendFlags::empty(),
            &SocketAddrNetlink::new(0, 0),
        )?;
        let truncated = || io::Error::new(io::ErrorKind::InvalidData, "réponse netlink tronquée");
        let mut out = Vec::new();
        let mut interrupted = false;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = rustix::net::recv(&self.fd, &mut buf, RecvFlags::empty())?.0;
            let mut rest = &buf[..n];
            while rest.len() >= HEADER {
                let len = u32::from_ne_bytes(rest[..4].try_into().expect("4 octets")) as usize;
                let ty = u16::from_ne_bytes(rest[4..6].try_into().expect("2 octets"));
                let flags = u16::from_ne_bytes(rest[6..8].try_into().expect("2 octets"));
                let body = rest.get(HEADER..len).ok_or_else(truncated)?;
                interrupted |= flags & F_DUMP_INTR != 0;
                match ty {
                    // Les deux commencent par un code d'erreur, nul si tout va bien.
                    NLMSG_ERROR | NLMSG_DONE => {
                        let code = body.get(..4).ok_or_else(truncated)?;
                        let code = i32::from_ne_bytes(code.try_into().expect("4 octets"));
                        return match code {
                            0 if interrupted => Err(io::ErrorKind::Interrupted.into()),
                            0 => Ok(out),
                            c => Err(io::Error::from_raw_os_error(-c)),
                        };
                    }
                    _ => out.push(body.to_vec()),
                }
                rest = rest.get(align(len)..).unwrap_or_default();
            }
        }
    }
}
