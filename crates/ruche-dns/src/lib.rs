//! DNS interne, un serveur par projet (sur l'adresse de passerelle du pont).
//!
//! - noms internes `<service>.<projet>.<equipe>.ruche.internal` : services du
//!   projet et services exportés du namespace d'équipe parent ;
//! - noms externes : transmis au résolveur amont **seulement** s'ils sont
//!   listés dans une `envol` du projet (un `*.` initial couvre les
//!   sous-domaines) ; sinon NXDOMAIN.
//!
//! Serveur minimal sur hickory-proto (encodage des messages), sans
//! hickory-server : moins de mémoire, et nos besoins tiennent en une zone.
#![deny(unsafe_code)]

pub mod caa;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, Query, ResponseCode};
use hickory_proto::rr::{RData, Record, RecordType};
use ruche_config::{Kind, Object, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_reprise::Reserve;
use ruche_state::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;

/// Domaine racine interne.
pub const SUFFIX: &str = "ruche.internal";
/// Durée de vie d'une réponse interne, en secondes.
pub const TTL: u32 = 5;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
/// Entre deux questions à un serveur qui ne répond pas encore.
const REESSAI: Duration = Duration::from_millis(100);

/// Domaine d'un namespace : `equipe/web` → `web.equipe.ruche.internal`.
pub fn domain_of(ns: &NamespacePath) -> String {
    let mut parts: Vec<&str> = ns.segments().iter().map(|s| s.as_str()).collect();
    parts.reverse();
    format!("{}.{SUFFIX}", parts.join("."))
}

/// Vue DNS d'un projet.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Zone {
    names: BTreeMap<String, Vec<Ipv4Addr>>,
    forward: Vec<String>,
    search: String,
}

impl Zone {
    /// Zone qui ne connaît que ces services de `ns` et ne transmet rien : aucune question
    /// ne sort.
    pub fn fermee(ns: &NamespacePath, services: &BTreeMap<Name, Vec<Ipv4Addr>>) -> Self {
        let domaine = domain_of(ns);
        let noms = services.iter();
        Zone {
            names: noms
                .map(|(n, a)| (format!("{n}.{domaine}."), a.clone()))
                .collect(),
            forward: vec![],
            search: domaine,
        }
    }

    /// Adresses d'un nom complet (avec point final).
    pub fn lookup(&self, fqdn: &str) -> Option<&Vec<Ipv4Addr>> {
        self.names.get(&fqdn.to_ascii_lowercase())
    }

    /// Domaine de recherche à mettre dans `resolv.conf`.
    pub fn search_domain(&self) -> &str {
        &self.search
    }

    /// Le nom externe peut-il être transmis à l'amont ?
    pub fn may_forward(&self, fqdn: &str) -> bool {
        let name = fqdn.trim_end_matches('.').to_ascii_lowercase();
        self.forward.iter().any(|d| match d.strip_prefix("*.") {
            Some(base) => name.ends_with(&format!(".{base}")),
            None => name == *d,
        })
    }
}

/// Construit la zone du projet `ns`. `addrs` donne les adresses des
/// instances prêtes d'un service.
pub fn zone_for(
    ns: &NamespacePath,
    store: &Store,
    addrs: &dyn Fn(&ServiceSpec) -> Vec<Ipv4Addr>,
) -> Zone {
    let mut names = BTreeMap::new();
    for v in store.list(Kind::Service, None) {
        if let Object::Service(svc) = &v.value
            && ruche_authz::can_reach(ns, svc)
        {
            let fqdn = format!("{}.{}.", svc.name, domain_of(&svc.namespace));
            names.insert(fqdn, addrs(svc));
        }
    }
    let mut forward = Vec::new();
    for v in store.list(Kind::Envol, Some(ns)) {
        if let Object::Envol(e) = &v.value
            && &e.namespace == ns
        {
            forward.extend(
                e.domains
                    .iter()
                    .map(|d| d.trim_end_matches('.').to_ascii_lowercase()),
            );
        }
    }
    forward.sort();
    forward.dedup();
    Zone {
        names,
        forward,
        search: domain_of(ns),
    }
}

enum Reply {
    Local(Vec<u8>),
    Forward,
    Drop,
}

fn answer(zone: &Zone, query: &[u8]) -> Reply {
    let Ok(q) = Message::from_vec(query) else {
        return Reply::Drop;
    };
    if q.metadata.message_type != MessageType::Query {
        return Reply::Drop;
    }
    let mut r = Message::response(q.metadata.id, q.metadata.op_code);
    r.metadata.recursion_desired = q.metadata.recursion_desired;
    r.metadata.recursion_available = true;
    let [question] = q.queries.as_slice() else {
        r.metadata.response_code = ResponseCode::FormErr;
        return Reply::Local(r.to_vec().unwrap_or_default());
    };
    r.add_query(question.clone());
    let name = question.name().to_ascii().to_ascii_lowercase();
    let name = if name.ends_with('.') {
        name
    } else {
        format!("{name}.")
    };
    if name.ends_with(&format!(".{SUFFIX}.")) {
        r.metadata.authoritative = true;
        match zone.lookup(&name) {
            Some(ips) => {
                if question.query_type() == RecordType::A {
                    for ip in ips {
                        r.add_answer(Record::from_rdata(
                            question.name().clone(),
                            TTL,
                            RData::A((*ip).into()),
                        ));
                    }
                }
            }
            None => r.metadata.response_code = ResponseCode::NXDomain,
        }
        return Reply::Local(r.to_vec().unwrap_or_default());
    }
    if zone.may_forward(&name) {
        return Reply::Forward;
    }
    r.metadata.response_code = ResponseCode::NXDomain;
    Reply::Local(r.to_vec().unwrap_or_default())
}

async fn forward(upstream: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let bind: SocketAddr = if upstream.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let sock = UdpSocket::bind(bind).await.ok()?;
    sock.send_to(query, upstream).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(UPSTREAM_TIMEOUT, sock.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    // Même identifiant que la question, sinon on jette.
    (n >= 2 && query.len() >= 2 && buf[..2] == query[..2]).then(|| buf[..n].to_vec())
}

/// Attend que `serveur` réponde à une question posée depuis `sock`. Faux : rien
/// en `delai`.
pub async fn attendre(sock: std::net::UdpSocket, serveur: SocketAddr, delai: Duration) -> bool {
    let mut q = Message::query();
    let nom = hickory_proto::rr::Name::from_ascii(format!("pret.{SUFFIX}.")).unwrap_or_default();
    q.add_query(Query::query(nom, RecordType::A));
    let sock = sock
        .set_nonblocking(true)
        .map(|()| UdpSocket::from_std(sock));
    let (Ok(q), Ok(Ok(sock))) = (q.to_vec(), sock) else {
        return false;
    };
    let essais = async {
        let mut buf = [0u8; 512];
        loop {
            // Refusée ou perdue tant que le réseau n'est pas prêt : on repose.
            let _ = sock.send_to(&q, serveur).await;
            let recu = tokio::time::timeout(REESSAI, sock.recv_from(&mut buf)).await;
            match recu {
                Ok(Ok((n, de))) if de == serveur && n >= 2 && buf[..2] == q[..2] => return,
                Ok(_) => tokio::time::sleep(REESSAI).await,
                Err(_) => {}
            }
        }
    };
    tokio::time::timeout(delai, essais).await.is_ok()
}

/// Erreur du serveur DNS.
#[derive(Debug, thiserror::Error)]
#[error("DNS sur {addr} : {source}")]
pub struct DnsError {
    /// Adresse d'écoute.
    pub addr: SocketAddr,
    /// Cause.
    pub source: std::io::Error,
}

/// Serveur DNS d'un projet (UDP et TCP sur la même adresse).
#[derive(Debug)]
pub struct DnsServer {
    udp: Arc<UdpSocket>,
    tcp: TcpListener,
    zone: watch::Receiver<Arc<Zone>>,
    upstream: SocketAddr,
}

impl DnsServer {
    /// Écoute sur `addr` ; la zone suit `zone` (mise à jour par le démon à chaque événement du bus).
    pub async fn bind(
        addr: SocketAddr,
        zone: watch::Receiver<Arc<Zone>>,
        upstream: SocketAddr,
        reserve: &Reserve,
    ) -> Result<Self, DnsError> {
        let err = |source| DnsError { addr, source };
        let udp = UdpSocket::from_std(reserve.udp(addr).map_err(err)?).map_err(err)?;
        let local = udp.local_addr().map_err(err)?;
        let tcp = reserve.tcp(local).and_then(TcpListener::from_std);
        let tcp = tcp.map_err(|source| DnsError {
            addr: local,
            source,
        })?;
        Ok(Self {
            udp: Arc::new(udp),
            tcp,
            zone,
            upstream,
        })
    }

    /// Adresse effective.
    pub fn local_addr(&self) -> SocketAddr {
        self.udp.local_addr().expect("socket liée")
    }

    /// Sert jusqu'à l'abandon de la tâche.
    pub async fn run(self) {
        let Self {
            udp,
            tcp,
            zone,
            upstream,
        } = self;
        let tcp_zone = zone.clone();
        let par_tcp = async move {
            loop {
                let Ok((mut stream, _)) = tcp.accept().await else {
                    continue;
                };
                let zone = tcp_zone.clone();
                tokio::spawn(async move {
                    let mut len = [0u8; 2];
                    if stream.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let mut q = vec![0u8; u16::from_be_bytes(len) as usize];
                    if stream.read_exact(&mut q).await.is_err() {
                        return;
                    }
                    let z = zone.borrow().clone();
                    let resp = match answer(&z, &q) {
                        Reply::Local(r) => Some(r),
                        Reply::Forward => forward(upstream, &q).await,
                        Reply::Drop => None,
                    };
                    if let Some(r) = resp {
                        let _ = stream.write_all(&(r.len() as u16).to_be_bytes()).await;
                        let _ = stream.write_all(&r).await;
                    }
                });
            }
        };
        let par_udp = async move {
            let mut buf = vec![0u8; 4096];
            loop {
                let Ok((n, from)) = udp.recv_from(&mut buf).await else {
                    continue;
                };
                let q = buf[..n].to_vec();
                let z = zone.borrow().clone();
                match answer(&z, &q) {
                    Reply::Local(r) => {
                        let _ = udp.send_to(&r, from).await;
                    }
                    Reply::Forward => {
                        let udp = udp.clone();
                        tokio::spawn(async move {
                            if let Some(r) = forward(upstream, &q).await {
                                let _ = udp.send_to(&r, from).await;
                            }
                        });
                    }
                    Reply::Drop => {}
                }
            }
        };
        // Une seule tâche : l'abandonner ferme les deux.
        tokio::join!(par_tcp, par_udp);
    }
}
