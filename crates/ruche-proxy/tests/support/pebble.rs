//! Pebble (serveur ACME de test de Let's Encrypt) et un DNS minimal qui
//! renvoie 127.0.0.1 : `RUCHE_PEBBLE=/chemin/pebble`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use rcgen::{CertificateParams, KeyPair};

pub fn dns_answer(query: &[u8]) -> Option<Vec<u8>> {
    use hickory_proto::op::{Message, MessageType};
    use hickory_proto::rr::{RData, Record, RecordType, rdata::A};
    let q = Message::from_vec(query).ok()?;
    let mut r = Message::new(q.metadata.id, MessageType::Response, q.metadata.op_code);
    r.metadata.recursion_desired = q.metadata.recursion_desired;
    r.metadata.authoritative = true;
    for question in &q.queries {
        r.add_query(question.clone());
        if question.query_type() == RecordType::A {
            r.add_answer(Record::from_rdata(
                question.name().clone(),
                1,
                RData::A(A::new(127, 0, 0, 1)),
            ));
        }
    }
    r.to_vec().ok()
}

/// DNS minimal (UDP et TCP) qui répond 127.0.0.1 à toute question A.
pub async fn dns_stub() -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let udp = tokio::net::UdpSocket::bind(addr).await.unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
            if let Some(a) = dns_answer(&buf[..n]) {
                let _ = udp.send_to(&a, peer).await;
            }
        }
    });
    tokio::spawn(async move {
        loop {
            let (mut s, _) = tcp.accept().await.unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok(len) = s.read_u16().await else { return };
                    let mut q = vec![0u8; usize::from(len)];
                    if s.read_exact(&mut q).await.is_err() {
                        return;
                    }
                    let Some(a) = dns_answer(&q) else { return };
                    let _ = s.write_u16(a.len() as u16).await;
                    let _ = s.write_all(&a).await;
                }
            });
        }
    });
    addr
}

pub struct Pebble {
    cmd: std::process::Command,
    api: u16,
    pub child: std::process::Child,
    pub dir: tempfile::TempDir,
    pub pki: super::Pki,
    pub dir_url: String,
    pub mgmt: SocketAddr,
}

impl Drop for Pebble {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = &self.dir;
    }
}

impl Pebble {
    /// Client qui ne fait confiance qu'à l'autorité de Pebble.
    pub async fn visiteur(&self) -> super::Client {
        use rustls::pki_types::pem::PemObject;
        let c = super::Client::new(&self.pki);
        let pem = c.get(self.mgmt, "localhost", "/roots/0").await.unwrap();
        let racine = rustls::pki_types::CertificateDer::from_pem_slice(pem.body.as_bytes());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(racine.unwrap()).unwrap();
        super::Client { roots, ..c }
    }

    /// Repart à vide, à la même adresse : Pebble garde tout en mémoire.
    pub async fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = launch(&mut self.cmd, self.api).await;
    }
}

async fn launch(cmd: &mut std::process::Command, api: u16) -> std::process::Child {
    let child = cmd.spawn().unwrap();
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", api))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    child
}

pub async fn pebble(tls_port: u16) -> Option<Pebble> {
    let bin = PathBuf::from(std::env::var_os("RUCHE_PEBBLE")?);
    let pki = super::Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let key = KeyPair::generate().unwrap();
    let issuer_cert = {
        let p =
            CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        pki.sign(&p, &key)
    };
    std::fs::write(dir.path().join("cert.pem"), issuer_cert).unwrap();
    std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
    let (api, mgmt) = (super::free_port().await, super::free_port().await);
    let cfg = serde_json::json!({ "pebble": {
        "listenAddress": format!("127.0.0.1:{api}"),
        "managementListenAddress": format!("127.0.0.1:{mgmt}"),
        "certificate": dir.path().join("cert.pem"),
        "privateKey": dir.path().join("key.pem"),
        "httpPort": super::free_port().await,
        "tlsPort": tls_port,
        "ocspResponderURL": "",
        "externalAccountBindingRequired": false,
    }});
    std::fs::write(dir.path().join("pebble.json"), cfg.to_string()).unwrap();
    let dns = dns_stub().await;
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "-config",
        dir.path().join("pebble.json").to_str().unwrap(),
        "-dnsserver",
        &dns.to_string(),
    ])
    .env("PEBBLE_VA_NOSLEEP", "1")
    .env("PEBBLE_WFE_NONCEREJECT", "0")
    .env("PEBBLE_AUTHZREUSE", "0")
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    let child = launch(&mut cmd, api).await;
    Some(Pebble {
        cmd,
        api,
        child,
        dir,
        pki,
        dir_url: format!("https://localhost:{api}/dir"),
        mgmt: format!("127.0.0.1:{mgmt}").parse().unwrap(),
    })
}
