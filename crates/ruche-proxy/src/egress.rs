//! Proxy de sortie : `CONNECT hôte:port` autorisé seulement selon les envols
//! du namespace source ; destinations internes refusées ; connexions comptées.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::porche::{Origine, Porche, Reprise, Visite};
use crate::table::{EgressDenied, RouteTable};

/// Port du proxy de sortie sur la passerelle de chaque pont.
pub const EGRESS_PORT: u16 = 3128;
const MAX_HEAD: usize = 8192;
const ETABLIE: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Vrai pour une adresse joignable sur Internet (ni privée, ni locale,
/// ni réservée) : le proxy de sortie ne sert pas à entrer dans le réseau interne.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => public_v4(v4),
            None => public_v6(v6),
        },
    }
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)
        || o[0] >= 240)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] & 0xffc0) == 0xfe80
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x0064 && s[1] == 0xff9b))
}

/// Proxy de sortie.
#[derive(Debug)]
pub struct Egress {
    table: watch::Receiver<Arc<RouteTable>>,
    counters: Mutex<BTreeMap<(String, String), u64>>,
    allow_internal: bool,
    porche: Option<Arc<Porche>>,
}

impl Egress {
    /// Proxy de sortie suivant la table.
    pub fn new(table: watch::Receiver<Arc<RouteTable>>) -> Arc<Self> {
        Arc::new(Egress {
            table,
            counters: Mutex::new(BTreeMap::new()),
            allow_internal: false,
            porche: None,
        })
    }

    /// Variante qui laisse joindre les adresses internes : bancs d'essai
    /// et tests seulement, jamais en production.
    pub fn new_allowing_internal(table: watch::Receiver<Arc<RouteTable>>) -> Arc<Self> {
        Arc::new(Egress {
            table,
            counters: Mutex::new(BTreeMap::new()),
            allow_internal: true,
            porche: None,
        })
    }

    /// Un nom que le cluster sert lui-même va droit au `porche`, sans sortir.
    pub fn par(porche: Arc<Porche>) -> Arc<Self> {
        Arc::new(Egress {
            table: porche.table.clone(),
            counters: Mutex::new(BTreeMap::new()),
            allow_internal: false,
            porche: Some(porche),
        })
    }

    fn compter(&self, ns: String, host: String) {
        let mut c = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        *c.entry((ns, host)).or_default() += 1;
    }

    /// Connexions établies, par (namespace, domaine).
    pub fn counters(&self) -> BTreeMap<(String, String), u64> {
        self.counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Sert les connexions d'une écoute.
    pub async fn serve(self: Arc<Self>, l: TcpListener) -> std::io::Result<()> {
        loop {
            let (tcp, peer) = crate::accueil::accepter(&l).await;
            let me = self.clone();
            tokio::spawn(async move {
                let _ = me.handle(tcp, peer).await;
            });
        }
    }

    async fn handle(&self, mut tcp: TcpStream, peer: SocketAddr) -> std::io::Result<()> {
        let mut head = Vec::with_capacity(512);
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            if head.len() > MAX_HEAD {
                return reply(&mut tcp, "431 Request Header Fields Too Large").await;
            }
            let n = tokio::time::timeout(TIMEOUT, tcp.read(&mut buf))
                .await
                .map_err(std::io::Error::other)??;
            if n == 0 {
                return Ok(());
            }
            head.extend_from_slice(&buf[..n]);
        }
        let line =
            String::from_utf8_lossy(&head[..head.iter().position(|&b| b == b'\r').unwrap_or(0)])
                .into_owned();
        let mut parts = line.split(' ');
        let (Some("CONNECT"), Some(target)) = (parts.next(), parts.next()) else {
            return reply(&mut tcp, "405 Method Not Allowed").await;
        };
        let Some((host, port)) = target
            .rsplit_once(':')
            .and_then(|(h, p)| Some((h.to_ascii_lowercase(), p.parse::<u16>().ok()?)))
        else {
            return reply(&mut tcp, "400 Bad Request").await;
        };
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let table = self.table.borrow().clone();
        let ns = match table.egress_allowed(peer.ip(), &host, port) {
            Ok(ns) => ns.to_string(),
            Err(EgressDenied::UnknownSource | EgressDenied::NotAllowed { .. }) => {
                return reply(&mut tcp, "403 Forbidden").await;
            }
        };
        // Octets déjà lus après l'en-tête (client pressé).
        let fin = head.windows(4).position(|w| w == b"\r\n\r\n");
        let lus = head.split_off(fin.map_or(head.len(), |p| p + 4));
        let porche = self.porche.as_ref();
        if let Some(p) = porche.filter(|_| table.repond(&host, port)) {
            self.compter(ns, host);
            tcp.write_all(ETABLIE).await?;
            let visite = Visite {
                visiteur: peer,
                fd: tcp.as_raw_fd(),
                origine: Origine::Directe,
            };
            p.recevoir(port, Reprise { lus, io: tcp }, visite).await;
            return Ok(());
        }
        let addrs: Vec<SocketAddr> =
            match tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host.as_str(), port)))
                .await
            {
                Ok(Ok(a)) => a
                    .filter(|a| self.allow_internal || is_public(a.ip()))
                    .collect(),
                _ => return reply(&mut tcp, "502 Bad Gateway").await,
            };
        if addrs.is_empty() {
            return reply(&mut tcp, "403 Forbidden").await;
        }
        let mut up = None;
        for a in addrs {
            if let Ok(Ok(s)) = tokio::time::timeout(TIMEOUT, TcpStream::connect(a)).await {
                up = Some(s);
                break;
            }
        }
        let Some(mut up) = up else {
            return reply(&mut tcp, "502 Bad Gateway").await;
        };
        self.compter(ns, host);
        tcp.write_all(ETABLIE).await?;
        up.write_all(&lus).await?;
        tokio::io::copy_bidirectional(&mut tcp, &mut up)
            .await
            .map(|_| ())
    }
}

async fn reply(tcp: &mut TcpStream, status: &str) -> std::io::Result<()> {
    tcp.write_all(
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
}
