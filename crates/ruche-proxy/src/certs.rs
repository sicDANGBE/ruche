//! Certificats : source abstraite (l'état chiffré, ACME), choix par SNI,
//! configurations rustls des écoutes.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use ruche_config::TlsVersion;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{RootCertStore, ServerConfig, SupportedProtocolVersion};
use serde::{Deserialize, Serialize};

/// ALPN du défi ACME TLS-ALPN-01 (RFC 8737).
pub const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";

/// Fournit les certificats, sans jamais les écrire sur disque.
pub trait CertSource: Send + Sync + std::fmt::Debug {
    /// Certificat servi pour `host`.
    fn server_cert(&self, host: &str) -> Option<Arc<CertifiedKey>>;
    /// Certificat de défi ACME en cours pour `host`.
    fn acme_challenge(&self, _host: &str) -> Option<Arc<CertifiedKey>> {
        None
    }
    /// Autorités acceptées pour les certificats clients d'un namespace.
    fn client_roots(&self, _namespace: &str) -> Option<Arc<RootCertStore>> {
        None
    }
}

/// Certificat et clé privée, tels qu'ils voyagent.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Certificat {
    /// Chaîne, en DER.
    pub chaine: Vec<Vec<u8>>,
    /// Clé privée, en DER.
    pub cle: Vec<u8>,
}

impl std::fmt::Debug for Certificat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Certificat")
    }
}

impl Certificat {
    /// Forme servie aux visiteurs.
    pub fn ouvrir(&self) -> Result<Arc<CertifiedKey>, String> {
        let cle = PrivateKeyDer::try_from(self.cle.clone())?;
        let cle = provider().key_provider.load_private_key(cle);
        let chaine = self.chaine.iter().cloned().map(CertificateDer::from);
        Ok(Arc::new(CertifiedKey::new(
            chaine.collect(),
            cle.map_err(|e| e.to_string())?,
        )))
    }
}

/// Source en mémoire : tout est remplacé d'un coup, ou posé un par un (tests).
#[derive(Debug, Default)]
pub struct StaticCerts {
    certs: RwLock<HashMap<String, Arc<CertifiedKey>>>,
    challenges: RwLock<HashMap<String, Arc<CertifiedKey>>>,
    roots: RwLock<HashMap<String, Arc<RootCertStore>>>,
}

fn read<T: Clone>(m: &RwLock<HashMap<String, T>>, k: &str) -> Option<T> {
    m.read().unwrap_or_else(|e| e.into_inner()).get(k).cloned()
}

fn write<T>(m: &RwLock<HashMap<String, T>>, k: &str, v: Option<T>) {
    let mut g = m.write().unwrap_or_else(|e| e.into_inner());
    match v {
        Some(v) => g.insert(k.to_string(), v),
        None => g.remove(k),
    };
}

impl StaticCerts {
    /// Remplace les certificats et les défis ACME en cours.
    pub fn remplacer(
        &self,
        certs: HashMap<String, Arc<CertifiedKey>>,
        defis: HashMap<String, Arc<CertifiedKey>>,
    ) {
        *self.certs.write().unwrap_or_else(|e| e.into_inner()) = certs;
        *self.challenges.write().unwrap_or_else(|e| e.into_inner()) = defis;
    }

    /// Ajoute ou remplace le certificat de `host` (`*.exemple.org` accepté).
    pub fn insert(&self, host: &str, key: Arc<CertifiedKey>) {
        write(&self.certs, host, Some(key));
    }

    /// Pose ou retire le certificat de défi ACME de `host`.
    pub fn set_challenge(&self, host: &str, key: Option<Arc<CertifiedKey>>) {
        write(&self.challenges, host, key);
    }

    /// Autorités clientes d'un namespace.
    pub fn set_client_roots(&self, namespace: &str, roots: RootCertStore) {
        write(&self.roots, namespace, Some(Arc::new(roots)));
    }
}

impl CertSource for StaticCerts {
    fn server_cert(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        read(&self.certs, host).or_else(|| {
            let (_, parent) = host.split_once('.')?;
            read(&self.certs, &format!("*.{parent}"))
        })
    }

    fn acme_challenge(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        read(&self.challenges, host)
    }

    fn client_roots(&self, namespace: &str) -> Option<Arc<RootCertStore>> {
        read(&self.roots, namespace)
    }
}

#[derive(Debug)]
struct SniResolver {
    certs: Arc<dyn CertSource>,
    /// Port dédié : un seul nom, quel que soit le SNI.
    fixed_host: Option<String>,
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let sni = hello.server_name().map(str::to_ascii_lowercase);
        let acme = hello
            .alpn()
            .is_some_and(|mut protos| protos.any(|p| p == ACME_TLS_ALPN));
        if acme {
            return self.certs.acme_challenge(&sni?);
        }
        match &self.fixed_host {
            Some(h) => self.certs.server_cert(h),
            None => self.certs.server_cert(&sni?),
        }
    }
}

/// Client TLS : autorités du système, plus `extra`.
pub fn client_tls(extra: &[CertificateDer<'static>]) -> Result<rustls::ClientConfig, String> {
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(c);
    }
    for c in extra {
        roots.add(c.clone()).map_err(|e| e.to_string())?;
    }
    if roots.is_empty() {
        return Err("aucune autorité de certification système : installez ca-certificates".into());
    }
    Ok(rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Fournisseur cryptographique `ring`.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    // `ring::default_provider` est marqué obsolète faute d'échange de clés
    // post-quantique ; aws-lc-rs est écarté pour sa licence (OpenSSL).
    // À revoir avec rustls 0.24.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

fn versions(min: TlsVersion) -> &'static [&'static SupportedProtocolVersion] {
    static BOTH: [&SupportedProtocolVersion; 2] =
        [&rustls::version::TLS13, &rustls::version::TLS12];
    static ONLY_13: [&SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    match min {
        TlsVersion::V1_2 => &BOTH,
        TlsVersion::V1_3 => &ONLY_13,
    }
}

/// Configuration de l'écoute HTTPS : certificat par SNI, ALPN HTTP/1.1 et ACME.
pub(crate) fn https_config(
    certs: Arc<dyn CertSource>,
    min: TlsVersion,
) -> Result<Arc<ServerConfig>, rustls::Error> {
    let mut cfg = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(versions(min))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SniResolver {
            certs,
            fixed_host: None,
        }));
    cfg.alpn_protocols = vec![b"http/1.1".to_vec(), ACME_TLS_ALPN.to_vec()];
    Ok(Arc::new(cfg))
}

/// Configuration d'une porte TLS sur port dédié. Avec `client_roots`, un
/// certificat client signé par ces autorités est exigé.
pub(crate) fn tls_port_config(
    certs: Arc<dyn CertSource>,
    min: TlsVersion,
    host: &str,
    client_roots: Option<Arc<RootCertStore>>,
) -> Result<Arc<ServerConfig>, rustls::Error> {
    let builder =
        ServerConfig::builder_with_provider(provider()).with_protocol_versions(versions(min))?;
    let builder = match client_roots {
        Some(roots) => {
            let verifier = WebPkiClientVerifier::builder_with_provider(roots, provider())
                .build()
                .map_err(|e| rustls::Error::General(e.to_string()))?;
            builder.with_client_cert_verifier(verifier)
        }
        None => builder.with_no_client_auth(),
    };
    let resolver = SniResolver {
        certs,
        fixed_host: Some(host.to_string()),
    };
    Ok(Arc::new(builder.with_cert_resolver(Arc::new(resolver))))
}
