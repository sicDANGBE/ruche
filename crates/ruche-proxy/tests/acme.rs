mod support;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rcgen::{CertificateParams, KeyPair, date_time_ymd};
use ruche_proxy::acme::{AcmeConfig, CertStorage, CertStore, Outcome, Vault, not_after};
use ruche_proxy::certs::CertSource;

#[derive(Debug)]
struct TestVault {
    key: [u8; 32],
    n: AtomicU64,
}

impl TestVault {
    fn new(seed: u8) -> Arc<Self> {
        Arc::new(TestVault {
            key: [seed; 32],
            n: AtomicU64::new(1),
        })
    }
}

impl Vault for TestVault {
    fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
        let mut nonce = [0u8; 24];
        nonce[..8].copy_from_slice(&self.n.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        let c = XChaCha20Poly1305::new(&self.key.into());
        let mut out = nonce.to_vec();
        out.extend(
            c.encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: plain,
                    aad: label.as_bytes(),
                },
            )
            .map_err(|e| e.to_string())?,
        );
        Ok(out)
    }
    fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>, String> {
        let (n, ct) = sealed.split_at(24);
        let nonce: [u8; 24] = n.try_into().unwrap();
        XChaCha20Poly1305::new(&self.key.into())
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: ct,
                    aad: label.as_bytes(),
                },
            )
            .map_err(|_| "déchiffrement impossible".to_string())
    }
}

#[derive(Debug, Default)]
struct MemStorage {
    map: Mutex<BTreeMap<String, Vec<u8>>>,
    writes: Mutex<Vec<String>>,
}

impl CertStorage for MemStorage {
    fn load(&self, key: &str) -> Option<Vec<u8>> {
        self.map.lock().unwrap().get(key).cloned()
    }
    fn store(&self, key: &str, value: Vec<u8>) -> Result<(), String> {
        self.writes.lock().unwrap().push(key.to_string());
        self.map.lock().unwrap().insert(key.to_string(), value);
        Ok(())
    }
}

fn self_signed(host: &str, until: (i32, u8, u8)) -> (String, Vec<u8>) {
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::new(vec![host.to_string()]).unwrap();
    p.not_before = date_time_ymd(2026, 1, 1);
    p.not_after = date_time_ymd(until.0, until.1, until.2);
    (p.self_signed(&key).unwrap().pem(), key.serialize_der())
}

fn ymd(y: i32, m: u8, d: u8) -> SystemTime {
    let t = date_time_ymd(y, m, d).unix_timestamp();
    UNIX_EPOCH + Duration::from_secs(t as u64)
}

#[test]
fn not_after_reads_der() {
    let (pem, _) = self_signed("a.test", (2027, 3, 14));
    let der = rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
    assert_eq!(not_after(&der), Some(ymd(2027, 3, 14)));
    let (pem, _) = self_signed("a.test", (2051, 1, 1));
    let der = rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
    assert_eq!(
        not_after(&der),
        Some(ymd(2051, 1, 1)),
        "GeneralizedTime après 2049"
    );
    assert_eq!(not_after(b"\x30\x03\x02\x01"), None, "DER tronqué");
}

use rustls::pki_types::pem::PemObject;

#[tokio::test]
async fn renews_when_30_days_left() {
    let store = CertStore::new(Arc::new(MemStorage::default()), TestVault::new(7));
    let (pem, key) = self_signed("a.test", (2027, 6, 30));
    store.import("a.test", &pem, key).unwrap();
    assert!(
        !store.needs_renewal("a.test", ymd(2027, 5, 30)),
        "31 jours restants"
    );
    assert!(
        store.needs_renewal("a.test", ymd(2027, 6, 1)),
        "29 jours restants"
    );
    assert!(store.needs_renewal("b.test", ymd(2027, 1, 1)), "absent");
    let cfg = AcmeConfig::default();
    assert_eq!(
        store
            .ensure_cert("a.test", &cfg, ymd(2027, 5, 1))
            .await
            .unwrap(),
        Outcome::Fresh,
        "aucun appel ACME"
    );
    // À J-29, la passe de renouvellement tente l'émission (ici sans annuaire : erreur R0720).
    let due = store
        .renew_due(&["a.test".to_string()], &cfg, ymd(2027, 6, 1))
        .await;
    assert_eq!(due[0].1.as_ref().unwrap_err().code(), "R0720");
    assert!(
        store.server_cert("a.test").is_some(),
        "l'ancien certificat reste servi en cas d'échec"
    );
}

#[test]
fn cert_stored_encrypted() {
    let storage = Arc::new(MemStorage::default());
    let store = CertStore::new(storage.clone(), TestVault::new(7));
    let (pem, key) = self_signed("a.test", (2027, 6, 30));
    store.import("a.test", &pem, key.clone()).unwrap();
    let raw = storage.load("acme/cert/a.test").unwrap();
    assert!(
        !raw.windows(key.len()).any(|w| w == key.as_slice()),
        "clé privée en clair dans l'état"
    );
    assert!(
        !raw.windows(10).any(|w| w == b"BEGIN CERT"),
        "certificat en clair dans l'état"
    );
    // Relu au redémarrage avec le même coffre ; illisible avec un autre.
    let again = CertStore::new(storage.clone(), TestVault::new(7));
    assert!(again.server_cert("a.test").is_none());
    assert!(again.load("a.test").unwrap());
    assert!(again.server_cert("a.test").is_some());
    let other = CertStore::new(storage, TestVault::new(8));
    let err = other.load("a.test").unwrap_err();
    assert_eq!(err.code(), "R0722");
}

// ---- Contre Pebble (serveur ACME de test) : RUCHE_PEBBLE=/chemin/pebble ----

fn dns_answer(query: &[u8]) -> Option<Vec<u8>> {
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
async fn dns_stub() -> SocketAddr {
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

struct Pebble {
    child: std::process::Child,
    dir: tempfile::TempDir,
    pki: support::Pki,
    dir_url: String,
    mgmt: SocketAddr,
}

impl Drop for Pebble {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = &self.dir;
    }
}

async fn pebble(tls_port: u16) -> Option<Pebble> {
    let bin = PathBuf::from(std::env::var_os("RUCHE_PEBBLE")?);
    let pki = support::Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let key = KeyPair::generate().unwrap();
    let issuer_cert = {
        let p =
            CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        pki.sign(&p, &key)
    };
    std::fs::write(dir.path().join("cert.pem"), issuer_cert).unwrap();
    std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
    let (api, mgmt) = (support::free_port().await, support::free_port().await);
    let cfg = serde_json::json!({ "pebble": {
        "listenAddress": format!("127.0.0.1:{api}"),
        "managementListenAddress": format!("127.0.0.1:{mgmt}"),
        "certificate": dir.path().join("cert.pem"),
        "privateKey": dir.path().join("key.pem"),
        "httpPort": support::free_port().await,
        "tlsPort": tls_port,
        "ocspResponderURL": "",
        "externalAccountBindingRequired": false,
    }});
    std::fs::write(dir.path().join("pebble.json"), cfg.to_string()).unwrap();
    let dns = dns_stub().await;
    let child = std::process::Command::new(bin)
        .args([
            "-config",
            dir.path().join("pebble.json").to_str().unwrap(),
            "-dnsserver",
            &dns.to_string(),
        ])
        .env("PEBBLE_VA_NOSLEEP", "1")
        .env("PEBBLE_WFE_NONCEREJECT", "0")
        .env("PEBBLE_AUTHZREUSE", "0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", api))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Some(Pebble {
        child,
        dir,
        pki,
        dir_url: format!("https://localhost:{api}/dir"),
        mgmt: format!("127.0.0.1:{mgmt}").parse().unwrap(),
    })
}

#[tokio::test]
#[ignore = "serveur ACME de test : RUCHE_PEBBLE=/chemin/pebble cargo test -- --ignored"]
async fn issues_cert_via_tls_alpn01_and_reuses_account() {
    let tls_port = support::free_port().await;
    let p = pebble(tls_port)
        .await
        .expect("RUCHE_PEBBLE doit désigner le binaire pebble");
    let storage = Arc::new(MemStorage::default());
    let store = CertStore::new(storage.clone(), TestVault::new(3));
    let (_tx, rx) = tokio::sync::watch::channel(Arc::new(ruche_proxy::RouteTable::default()));
    let (_stx, srx) = tokio::sync::watch::channel(false);
    let l = tokio::net::TcpListener::bind(("127.0.0.1", tls_port))
        .await
        .unwrap();
    tokio::spawn(ruche_proxy::https::serve_https(l, rx, store.clone(), srx));

    let cfg = AcmeConfig {
        directory_url: p.dir_url.clone(),
        contact: vec![],
        extra_roots: vec![p.pki.root_der()],
    };
    let now = SystemTime::now();
    assert_eq!(
        store
            .ensure_cert("n8n.maison.test", &cfg, now)
            .await
            .unwrap(),
        Outcome::Issued
    );
    assert_eq!(
        store
            .ensure_cert("n8n.maison.test", &cfg, now)
            .await
            .unwrap(),
        Outcome::Fresh
    );
    assert!(
        store.acme_challenge("n8n.maison.test").is_none(),
        "certificat de défi retiré"
    );

    // Le certificat servi par le proxy est bien celui de l'autorité de test.
    let root_pem = support::Client::new(&p.pki)
        .get(p.mgmt, "localhost", "/roots/0")
        .await
        .unwrap()
        .body;
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_slice(root_pem.as_bytes()).unwrap())
        .unwrap();
    let client = support::Client {
        roots,
        tls12_only: false,
        client_cert: None,
    };
    let addr: SocketAddr = format!("127.0.0.1:{tls_port}").parse().unwrap();
    let r = client.get(addr, "n8n.maison.test", "/").await.unwrap();
    assert_eq!(
        r.status, 404,
        "poignée de main validée par la chaîne ACME ; aucune route"
    );

    // Deuxième domaine : même compte, pas de nouvelle inscription.
    assert_eq!(
        store
            .ensure_cert("pg.maison.test", &cfg, now)
            .await
            .unwrap(),
        Outcome::Issued
    );
    let writes = storage.writes.lock().unwrap().clone();
    assert_eq!(
        writes.iter().filter(|k| *k == "acme/compte").count(),
        1,
        "{writes:?}"
    );
    // Relu après redémarrage, sans ACME.
    let again = CertStore::new(storage.clone(), TestVault::new(3));
    let later = SystemTime::now();
    assert_eq!(
        again
            .ensure_cert("pg.maison.test", &AcmeConfig::default(), later)
            .await
            .unwrap(),
        Outcome::Fresh
    );
}
