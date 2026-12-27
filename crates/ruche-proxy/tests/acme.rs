mod support;

use std::collections::BTreeMap;
use std::net::SocketAddr;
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

#[tokio::test]
#[ignore = "serveur ACME de test : RUCHE_PEBBLE=/chemin/pebble cargo test -- --ignored"]
async fn issues_cert_via_tls_alpn01_and_reuses_account() {
    let tls_port = support::free_port().await;
    let p = support::pebble::pebble(tls_port)
        .await
        .expect("RUCHE_PEBBLE doit désigner le binaire pebble");
    let storage = Arc::new(MemStorage::default());
    let store = CertStore::new(storage.clone(), TestVault::new(3));
    let (_tx, rx) = tokio::sync::watch::channel(Arc::new(ruche_proxy::RouteTable::default()));
    let (_stx, srx) = tokio::sync::watch::channel(false);
    let l = tokio::net::TcpListener::bind(("127.0.0.1", tls_port))
        .await
        .unwrap();
    tokio::spawn(ruche_proxy::https::serve_https(
        l,
        rx,
        store.clone(),
        ruche_proxy::aucune_machine(),
        srx,
    ));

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

/// L'autorité a oublié le compte (Pebble redémarré, compte purgé) : Ruche en
/// crée un autre au lieu de réessayer sans fin avec l'ancien.
#[tokio::test]
#[ignore = "serveur ACME de test : RUCHE_PEBBLE=/chemin/pebble cargo test -- --ignored"]
async fn forgotten_account_is_created_again() {
    let tls_port = support::free_port().await;
    let mut p = support::pebble::pebble(tls_port)
        .await
        .expect("RUCHE_PEBBLE doit désigner le binaire pebble");
    let storage = Arc::new(MemStorage::default());
    let store = CertStore::new(storage.clone(), TestVault::new(3));
    let (_tx, rx) = tokio::sync::watch::channel(Arc::new(ruche_proxy::RouteTable::default()));
    let (_stx, srx) = tokio::sync::watch::channel(false);
    let l = tokio::net::TcpListener::bind(("127.0.0.1", tls_port))
        .await
        .unwrap();
    tokio::spawn(ruche_proxy::https::serve_https(
        l,
        rx,
        store.clone(),
        ruche_proxy::aucune_machine(),
        srx,
    ));
    let cfg = AcmeConfig {
        directory_url: p.dir_url.clone(),
        contact: vec![],
        extra_roots: vec![p.pki.root_der()],
    };
    let accounts = || {
        let w = storage.writes.lock().unwrap();
        w.iter().filter(|k| *k == "acme/compte").count()
    };
    let now = SystemTime::now();
    store.ensure_cert("a.test", &cfg, now).await.unwrap();
    p.restart().await;
    let r = store.ensure_cert("b.test", &cfg, now).await;
    assert_eq!(r.unwrap(), Outcome::Issued);
    assert_eq!(accounts(), 2);
    // Le nouveau compte est gardé.
    store.ensure_cert("c.test", &cfg, now).await.unwrap();
    assert_eq!(accounts(), 2);
}
