use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use ruche_lien::{Annuaire, ClePublique, Identite, Machine, Role, tls};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[derive(Debug, Default)]
struct Liste(Mutex<Vec<Machine>>);

impl Liste {
    fn avec(ids: &[&Identite]) -> Arc<Self> {
        let l = Self::default();
        for (i, id) in ids.iter().enumerate() {
            l.0.lock().unwrap().push(Machine {
                id: i as u64 + 1,
                nom: format!("m{i}").parse().unwrap(),
                cle: id.cle(),
                role: Role::Confiance,
                adresses: vec![],
            });
        }
        Arc::new(l)
    }
}

impl Annuaire for Liste {
    fn par_cle(&self, cle: &ClePublique) -> Option<Machine> {
        self.toutes().into_iter().find(|m| m.cle == *cle)
    }
    fn toutes(&self) -> Vec<Machine> {
        self.0.lock().unwrap().clone()
    }
}

fn id() -> Identite {
    Identite::ouvrir(tempfile::tempdir().unwrap().path()).unwrap()
}

/// Poignée de main puis un octet dans chaque sens ; rend la clé vue par le serveur.
async fn echange(
    srv: Arc<rustls::ServerConfig>,
    cli: Arc<rustls::ClientConfig>,
) -> Result<ClePublique, String> {
    let (a, b): (DuplexStream, DuplexStream) = tokio::io::duplex(65536);
    let serveur = async {
        let mut s = TlsAcceptor::from(srv)
            .accept(a)
            .await
            .map_err(|e| e.to_string())?;
        let cle = tls::cle_du_pair(s.get_ref().1.peer_certificates()).ok_or("sans clé")?;
        assert_eq!(s.get_ref().1.alpn_protocol(), Some(tls::ALPN));
        let x = s.read_u8().await.map_err(|e| e.to_string())?;
        s.write_u8(x + 1).await.map_err(|e| e.to_string())?;
        s.flush().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(cle)
    };
    let client = async {
        let mut s = TlsConnector::from(cli)
            .connect(tls::nom(), b)
            .await
            .map_err(|e| e.to_string())?;
        s.write_u8(7).await.map_err(|e| e.to_string())?;
        s.flush().await.map_err(|e| e.to_string())?;
        assert_eq!(s.read_u8().await.map_err(|e| e.to_string())?, 8);
        Ok::<_, String>(())
    };
    let (s, c) = tokio::join!(serveur, client);
    c.and(s)
}

#[test]
fn identity_is_stable_and_0600() {
    let d = tempfile::tempdir().unwrap();
    let a = Identite::ouvrir(d.path()).unwrap();
    let b = Identite::ouvrir(d.path()).unwrap();
    assert_eq!(a.cle(), b.cle());
    let m = std::fs::metadata(d.path().join("noeud.cle")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    assert_ne!(a.cle(), id().cle());
    let sig = a.signer(b"ordre");
    assert!(b.cle().verifier(b"ordre", &sig));
    assert!(!b.cle().verifier(b"autre", &sig));
    let texte = serde_json::to_string(&a.cle()).unwrap();
    assert_eq!(
        serde_json::from_str::<ClePublique>(&texte).unwrap(),
        a.cle()
    );
}

/// `ruche install` et le démon qu'il vient de lancer la demandent ensemble.
#[test]
fn a_new_identity_is_the_same_for_everyone() {
    for _ in 0..20 {
        let d = tempfile::tempdir().unwrap();
        let depart = std::sync::Barrier::new(8);
        let cles: Vec<_> = std::thread::scope(|s| {
            let un = || {
                depart.wait();
                Identite::ouvrir(d.path()).map(|i| i.cle())
            };
            let tous: Vec<_> = (0..8).map(|_| s.spawn(un)).collect();
            tous.into_iter()
                .map(|t| t.join().unwrap().unwrap())
                .collect()
        });
        assert!(cles.iter().all(|c| *c == cles[0]), "{cles:?}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }
}

#[test]
fn damaged_identity_is_never_replaced() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("noeud.cle"), b"abime").unwrap();
    assert!(Identite::ouvrir(d.path()).is_err());
    assert_eq!(std::fs::read(d.path().join("noeud.cle")).unwrap(), b"abime");
}

#[tokio::test]
async fn known_peers_connect() {
    let (a, b) = (id(), id());
    let r = echange(
        tls::serveur(&a, Liste::avec(&[&a, &b])).unwrap(),
        tls::client(&b, a.cle()).unwrap(),
    )
    .await;
    assert_eq!(r, Ok(b.cle()));
}

#[tokio::test]
async fn unknown_client_key_is_refused() {
    let (a, b) = (id(), id());
    let r = echange(
        tls::serveur(&a, Liste::avec(&[&a])).unwrap(),
        tls::client(&b, a.cle()).unwrap(),
    )
    .await;
    assert!(r.is_err());
}

#[tokio::test]
async fn wrong_server_key_is_refused() {
    let (a, b, c) = (id(), id(), id());
    let r = echange(
        tls::serveur(&a, Liste::avec(&[&a, &b, &c])).unwrap(),
        tls::client(&b, c.cle()).unwrap(),
    )
    .await;
    assert!(r.is_err());
}

#[tokio::test]
async fn removed_key_is_refused_next_time() {
    let (a, b) = (id(), id());
    let liste = Liste::avec(&[&a, &b]);
    let srv = tls::serveur(&a, liste.clone()).unwrap();
    let cli = tls::client(&b, a.cle()).unwrap();
    assert!(echange(srv.clone(), cli.clone()).await.is_ok());
    liste.0.lock().unwrap().retain(|m| m.cle != b.cle());
    assert!(echange(srv, cli).await.is_err());
}

/// Même un client qui garde ses sessions repasse par le registre.
#[tokio::test]
async fn a_kept_session_does_not_bring_back_a_removed_key() {
    let (a, b) = (id(), id());
    let liste = Liste::avec(&[&a, &b]);
    let srv = tls::serveur(&a, liste.clone()).unwrap();
    let mut cli = (*tls::client(&b, a.cle()).unwrap()).clone();
    cli.resumption = rustls::client::Resumption::default();
    let cli = Arc::new(cli);
    for _ in 0..2 {
        assert!(echange(srv.clone(), cli.clone()).await.is_ok());
    }
    liste.0.lock().unwrap().retain(|m| m.cle != b.cle());
    assert!(echange(srv, cli).await.is_err());
}

/// Certificat de l'an 2000 pour la clé `pkcs8`.
fn certificat_de(pkcs8: &[u8]) -> CertificateDer<'static> {
    let k = rcgen::KeyPair::try_from(pkcs8).unwrap();
    let mut p = rcgen::CertificateParams::new(vec!["x.test".to_string()]).unwrap();
    p.not_before = rcgen::date_time_ymd(2000, 1, 1);
    p.not_after = rcgen::date_time_ymd(2000, 1, 2);
    p.self_signed(&k).unwrap().der().clone()
}

/// Client qui ne vérifie pas le serveur et signe avec `cle`, même si elle ne
/// va pas avec le certificat.
fn client_avec(cert: CertificateDer<'static>, cle: Vec<u8>) -> Arc<rustls::ClientConfig> {
    #[allow(deprecated)]
    let p = Arc::new(rustls::crypto::ring::default_provider());
    let cle = p
        .key_provider
        .load_private_key(PrivateKeyDer::try_from(cle).unwrap())
        .unwrap();
    let mut c = rustls::ClientConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Tout))
        .with_client_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(
            rustls::sign::CertifiedKey::new(vec![cert], cle),
        )));
    c.alpn_protocols = vec![tls::ALPN.to_vec()];
    Arc::new(c)
}

#[derive(Debug)]
struct Tout;

impl ServerCertVerifier for Tout {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }
}

/// Un certificat est public : le présenter sans sa clé privée ne suffit pas.
#[tokio::test]
async fn stolen_certificate_without_its_key_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (id(), Identite::ouvrir(d.path()).unwrap());
    let srv = tls::serveur(&a, Liste::avec(&[&a, &b])).unwrap();
    let cert = certificat_de(&std::fs::read(d.path().join("noeud.cle")).unwrap());
    let voleur = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cli = client_avec(cert, voleur.serialize_der());
    assert!(echange(srv, cli).await.is_err());
}

#[tokio::test]
async fn expired_dates_do_not_matter() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (id(), Identite::ouvrir(d.path()).unwrap());
    let srv = tls::serveur(&a, Liste::avec(&[&a, &b])).unwrap();
    let cle = std::fs::read(d.path().join("noeud.cle")).unwrap();
    let cert = certificat_de(&cle);
    assert_eq!(echange(srv, client_avec(cert, cle)).await, Ok(b.cle()));
}

#[tokio::test]
async fn tls12_is_refused() {
    let (a, b) = (id(), id());
    let srv = tls::serveur(&a, Liste::avec(&[&a, &b])).unwrap();
    #[allow(deprecated)]
    let p = Arc::new(rustls::crypto::ring::default_provider());
    let cli = rustls::ClientConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let e = echange(srv, Arc::new(cli)).await.unwrap_err();
    assert!(e.contains("ersion"), "{e}");
}

#[derive(Debug)]
struct Cles(Mutex<Vec<ruche_core::CleAdmin>>);

impl tls::Personnes for Cles {
    fn admise(&self, cle: &ruche_core::CleAdmin) -> bool {
        self.0.lock().unwrap().contains(cle)
    }
}

/// Une clé de personne n'ouvre pas le cluster, une clé de machine n'administre rien.
#[tokio::test]
async fn people_and_machines_never_mix() {
    let (moi, personne, machine) = (id(), id(), id());
    let cles = Arc::new(Cles(Mutex::new(vec![ruche_core::CleAdmin::depuis(
        *personne.cle().octets(),
    )])));
    let admin = tls::serveur_admin(&moi, cles.clone()).unwrap();
    let noeuds = tls::serveur(&moi, Liste::avec(&[&machine])).unwrap();
    let poignee = |srv: Arc<rustls::ServerConfig>, cli: Arc<rustls::ClientConfig>| async {
        let (a, b) = tokio::io::duplex(65536);
        let (s, c) = tokio::join!(
            TlsAcceptor::from(srv).accept(a),
            TlsConnector::from(cli).connect(tls::nom(), b)
        );
        drop(c);
        s.is_ok()
    };
    let cle = moi.cle();
    let ok = tls::client_admin(&personne, cle).unwrap();
    assert!(poignee(admin.clone(), ok.clone()).await);
    // Bonne clé, mauvaise porte.
    assert!(!poignee(noeuds.clone(), ok.clone()).await);
    let c = tls::client(&personne, cle).unwrap();
    assert!(!poignee(noeuds.clone(), c.clone()).await);
    assert!(!poignee(admin.clone(), c).await);
    for c in [tls::client_admin(&machine, cle), tls::client(&machine, cle)] {
        assert!(!poignee(admin.clone(), c.unwrap()).await);
    }
    // Un intermédiaire n'a pas la clé de la machine attendue.
    let faux = tls::serveur_admin(&machine, cles.clone()).unwrap();
    assert!(!poignee(faux, ok.clone()).await);
    // Retirée : refusée dès la connexion suivante.
    cles.0.lock().unwrap().clear();
    assert!(!poignee(admin, ok).await);
}
