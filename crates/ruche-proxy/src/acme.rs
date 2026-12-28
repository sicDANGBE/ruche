//! Certificats ACME (défi TLS-ALPN-01 servi sur 443) conservés chiffrés.
//!
//! Le stockage ne voit que des octets scellés par le coffre (clé du
//! namespace plateforme) ; les clés privées n'existent en clair qu'en mémoire.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::Request;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    HttpClient, Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, CustomExtension, DistinguishedName, KeyPair};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::sign::CertifiedKey;

use tokio::sync::watch;

use crate::certs::{CertSource, Certificat};

/// Renouvellement quand il reste moins de 30 jours.
pub const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Clé du compte dans le stockage.
pub const ACCOUNT_KEY: &str = "acme/compte";
/// Temps laissé à l'entrée pour servir un défi.
const POSE: Duration = Duration::from_secs(10);
/// Réponse de l'autorité à un compte qu'elle n'a pas (RFC 8555, 6.7).
const UNKNOWN_ACCOUNT: &str = "urn:ietf:params:acme:error:accountDoesNotExist";

/// Erreur ACME.
#[derive(Debug, thiserror::Error)]
pub enum AcmeError {
    /// Échange avec l'autorité.
    #[error("autorité ACME : {0}")]
    Protocol(String),
    /// Le défi n'a pas abouti.
    #[error(
        "validation de {host} refusée ({status}) : le port 443 est-il joignable depuis Internet ?"
    )]
    Validation {
        /// Domaine.
        host: String,
        /// État rapporté par l'autorité.
        status: String,
    },
    /// Coffre fermé ou stockage illisible.
    #[error("stockage des certificats : {0}")]
    Storage(String),
}

impl AcmeError {
    /// Code stable.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Protocol(_) => "R0720",
            Self::Validation { .. } => "R0721",
            Self::Storage(_) => "R0722",
        }
    }
}

fn proto(e: impl fmt::Display) -> AcmeError {
    AcmeError::Protocol(e.to_string())
}

/// Chiffre et déchiffre les données sensibles (clé du namespace plateforme).
pub trait Vault: Send + Sync + fmt::Debug {
    /// Scelle `plain` pour l'étiquette `label`.
    fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, String>;
    /// Ouvre une donnée scellée pour la même étiquette.
    fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>, String>;
}

/// Stockage durable (l'état répliqué) des données scellées.
pub trait CertStorage: Send + Sync + fmt::Debug {
    /// Lit une entrée.
    fn load(&self, key: &str) -> Option<Vec<u8>>;
    /// Écrit une entrée.
    fn store(&self, key: &str, value: Vec<u8>) -> Result<(), String>;
    /// Clé du compte auprès de l'autorité.
    fn account(&self) -> String {
        ACCOUNT_KEY.into()
    }
}

/// Paramètres ACME.
#[derive(Debug, Clone, Default)]
pub struct AcmeConfig {
    /// Annuaire (Let's Encrypt, ou son environnement de test pour le banc).
    pub directory_url: String,
    /// Contacts (`mailto:…`).
    pub contact: Vec<String>,
    /// Autorités supplémentaires pour joindre l'annuaire (serveur de test).
    pub extra_roots: Vec<CertificateDer<'static>>,
}

/// Let's Encrypt.
pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// Let's Encrypt, environnement de test.
pub const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

/// Ce qu'a fait [`CertStore::ensure_cert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Certificat présent et loin de l'expiration.
    Fresh,
    /// Certificat obtenu (premier ou renouvellement).
    Issued,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredCert {
    chain_pem: String,
    key_der: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Live {
    key: Arc<CertifiedKey>,
    source: Certificat,
    not_after: SystemTime,
}

/// Certificats du proxy : chargés depuis l'état chiffré, obtenus par ACME.
#[derive(Debug)]
pub struct CertStore {
    storage: Arc<dyn CertStorage>,
    vault: Arc<dyn Vault>,
    live: RwLock<HashMap<String, Live>>,
    challenges: RwLock<HashMap<String, (Arc<CertifiedKey>, Certificat)>>,
    /// Avance à chaque changement de ce qui est servi.
    version: watch::Sender<u64>,
    /// Version que voient les visiteurs, si une entrée à part les sert.
    servie: OnceLock<watch::Receiver<u64>>,
}

/// Certificats et défis en cours, par nom.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copie {
    /// Version, pour [`CertStore::servi_par`].
    pub version: u64,
    /// Certificats.
    pub certs: BTreeMap<String, Certificat>,
    /// Défis ACME.
    pub defis: BTreeMap<String, Certificat>,
}

/// Clé d'un certificat dans le stockage.
pub fn cert_key(host: &str) -> String {
    format!("acme/cert/{host}")
}

impl CertStore {
    /// Magasin vide.
    pub fn new(storage: Arc<dyn CertStorage>, vault: Arc<dyn Vault>) -> Arc<Self> {
        Arc::new(CertStore {
            storage,
            vault,
            live: RwLock::new(HashMap::new()),
            challenges: RwLock::new(HashMap::new()),
            version: watch::Sender::new(0),
            servie: OnceLock::new(),
        })
    }

    /// Avertit à chaque changement.
    pub fn suivre(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    /// Les visiteurs sont servis d'après une [`Copie`] : `servie` dit laquelle.
    /// Un défi n'est annoncé prêt qu'une fois visible.
    pub fn servi_par(&self, servie: watch::Receiver<u64>) {
        let _ = self.servie.set(servie);
    }

    /// Ce qu'il faut pour servir à la place de ce magasin.
    pub fn copie(&self) -> Copie {
        // Lue d'abord : un changement en cours se verra à la suivante.
        let version = *self.version.borrow();
        let live = self.live.read().unwrap_or_else(|e| e.into_inner());
        let defis = self.challenges.read().unwrap_or_else(|e| e.into_inner());
        Copie {
            version,
            certs: (live.iter().map(|(h, l)| (h.clone(), l.source.clone()))).collect(),
            defis: (defis.iter().map(|(h, (_, c))| (h.clone(), c.clone()))).collect(),
        }
    }

    fn poser(&self, host: &str, live: Live) {
        let mut l = self.live.write().unwrap_or_else(|e| e.into_inner());
        l.insert(host.to_string(), live);
        drop(l);
        self.version.send_modify(|v| *v += 1);
    }

    async fn attendre_les_visiteurs(&self) -> Result<(), AcmeError> {
        let Some(servie) = self.servie.get() else {
            return Ok(());
        };
        let voulue = *self.version.borrow();
        let mut servie = servie.clone();
        match tokio::time::timeout(POSE, servie.wait_for(|v| *v >= voulue)).await {
            Ok(Ok(_)) => Ok(()),
            _ => Err(AcmeError::Protocol(
                "le défi n'est pas servi : `ruche-entree` ne répond pas".into(),
            )),
        }
    }

    /// Clé du compte dans le stockage.
    pub fn account_key(&self) -> String {
        self.storage.account()
    }

    /// Adresse du compte chez l'autorité ; `None` : pas encore ouvert, ou
    /// illisible pour l'instant.
    pub fn account_uri(&self) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct Compte {
            id: String,
        }
        let cle = self.storage.account();
        let clair = self.vault.open(&cle, &self.storage.load(&cle)?).ok()?;
        Some(serde_json::from_slice::<Compte>(&clair).ok()?.id)
    }

    /// Charge en mémoire le certificat stocké de `host`. Faux s'il n'y en a pas.
    pub fn load(&self, host: &str) -> Result<bool, AcmeError> {
        let key = cert_key(host);
        let Some(sealed) = self.storage.load(&key) else {
            return Ok(false);
        };
        let plain = self.vault.open(&key, &sealed).map_err(AcmeError::Storage)?;
        let stored: StoredCert =
            serde_json::from_slice(&plain).map_err(|e| AcmeError::Storage(e.to_string()))?;
        self.poser(host, to_live(&stored.chain_pem, stored.key_der)?);
        Ok(true)
    }

    /// Enregistre (scellé) et sert un certificat fourni à la main.
    pub fn import(&self, host: &str, chain_pem: &str, key_der: Vec<u8>) -> Result<(), AcmeError> {
        let live = to_live(chain_pem, key_der.clone())?;
        self.persist(
            host,
            &StoredCert {
                chain_pem: chain_pem.to_string(),
                key_der,
            },
        )?;
        self.poser(host, live);
        Ok(())
    }

    fn persist(&self, host: &str, stored: &StoredCert) -> Result<(), AcmeError> {
        let label = cert_key(host);
        let plain = serde_json::to_vec(stored).map_err(|e| AcmeError::Storage(e.to_string()))?;
        let sealed = self
            .vault
            .seal(&label, &plain)
            .map_err(AcmeError::Storage)?;
        self.storage
            .store(&label, sealed)
            .map_err(AcmeError::Storage)
    }

    /// Fin de validité du certificat en mémoire.
    pub fn not_after(&self, host: &str) -> Option<SystemTime> {
        self.live
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .map(|l| l.not_after)
    }

    /// Vrai si le certificat manque ou expire dans moins de 30 jours.
    pub fn needs_renewal(&self, host: &str, now: SystemTime) -> bool {
        self.not_after(host)
            .is_none_or(|t| t.duration_since(now).unwrap_or_default() < RENEW_BEFORE)
    }

    /// Garantit un certificat valide pour `host` : charge l'état, sinon
    /// (ou à J-30) le demande par TLS-ALPN-01. Le proxy doit écouter sur 443
    /// avec ce magasin comme source de certificats.
    pub async fn ensure_cert(
        &self,
        host: &str,
        cfg: &AcmeConfig,
        now: SystemTime,
    ) -> Result<Outcome, AcmeError> {
        if self.not_after(host).is_none() {
            self.load(host)?;
        }
        if !self.needs_renewal(host, now) {
            return Ok(Outcome::Fresh);
        }
        self.issue(host, cfg).await?;
        Ok(Outcome::Issued)
    }

    /// Passe de renouvellement (à lancer toutes les 12 h) : chaque domaine
    /// sans certificat ou à moins de 30 jours de l'expiration est (re)demandé.
    pub async fn renew_due(
        &self,
        hosts: &[String],
        cfg: &AcmeConfig,
        now: SystemTime,
    ) -> Vec<(String, Result<Outcome, AcmeError>)> {
        let mut out = Vec::with_capacity(hosts.len());
        for h in hosts {
            out.push((h.clone(), self.ensure_cert(h, cfg, now).await));
        }
        out
    }

    async fn account(&self, cfg: &AcmeConfig) -> Result<Account, AcmeError> {
        let cle = self.storage.account();
        let Some(sealed) = self.storage.load(&cle) else {
            return self.register(cfg).await;
        };
        let http = directory_client(cfg)?;
        let plain = self.vault.open(&cle, &sealed).map_err(AcmeError::Storage)?;
        let creds: AccountCredentials =
            serde_json::from_slice(&plain).map_err(|e| AcmeError::Storage(e.to_string()))?;
        Account::builder_with_http(http)
            .from_credentials(creds)
            .await
            .map_err(proto)
    }

    /// Crée un compte et le garde, à la place du précédent s'il y en a un.
    async fn register(&self, cfg: &AcmeConfig) -> Result<Account, AcmeError> {
        let http = directory_client(cfg)?;
        let contact: Vec<&str> = cfg.contact.iter().map(String::as_str).collect();
        let new = NewAccount {
            contact: &contact,
            terms_of_service_agreed: true,
            only_return_existing: false,
        };
        let (account, creds) = Account::builder_with_http(http)
            .create(&new, cfg.directory_url.clone(), None)
            .await
            .map_err(proto)?;
        let cle = self.storage.account();
        let plain = serde_json::to_vec(&creds).map_err(|e| AcmeError::Storage(e.to_string()))?;
        let sealed = self.vault.seal(&cle, &plain).map_err(AcmeError::Storage)?;
        self.storage
            .store(&cle, sealed)
            .map_err(AcmeError::Storage)?;
        Ok(account)
    }

    async fn issue(&self, host: &str, cfg: &AcmeConfig) -> Result<(), AcmeError> {
        let account = self.account(cfg).await?;
        let ids = [Identifier::Dns(host.to_string())];
        let new = NewOrder::new(&ids);
        let mut order = match account.new_order(&new).await {
            // L'ancien compte ne reviendra pas : réessayer avec lui échouerait
            // jusqu'à l'expiration des certificats.
            Err(instant_acme::Error::Api(p)) if p.r#type.as_deref() == Some(UNKNOWN_ACCOUNT) => {
                ruche_journal::warn!(
                    "l'autorité ACME ne connaît plus notre compte : nouveau compte"
                );
                self.register(cfg).await?.new_order(&new).await
            }
            r => r,
        }
        .map_err(proto)?;
        let result = self.validate(host, &mut order).await;
        self.set_challenge(host, None);
        result?;
        let key = KeyPair::generate().map_err(proto)?;
        let csr = csr_der(host, &key)?;
        order.finalize_csr(&csr).await.map_err(proto)?;
        let chain_pem = order.poll_certificate(&retry()).await.map_err(proto)?;
        self.import(host, &chain_pem, key.serialize_der())
    }

    async fn validate(&self, host: &str, order: &mut instant_acme::Order) -> Result<(), AcmeError> {
        let mut auths = order.authorizations();
        while let Some(auth) = auths.next().await {
            let mut auth = auth.map_err(proto)?;
            match auth.status {
                AuthorizationStatus::Valid => continue,
                AuthorizationStatus::Pending => {}
                other => {
                    return Err(AcmeError::Validation {
                        host: host.into(),
                        status: format!("{other:?}"),
                    });
                }
            }
            let mut ch = auth.challenge(ChallengeType::TlsAlpn01).ok_or_else(|| {
                AcmeError::Protocol("l'autorité ne propose pas TLS-ALPN-01".into())
            })?;
            let digest = ch.key_authorization().digest();
            self.set_challenge(host, Some(challenge_cert(host, digest.as_ref())?));
            self.attendre_les_visiteurs().await?;
            ch.set_ready().await.map_err(proto)?;
        }
        match order.poll_ready(&retry()).await.map_err(proto)? {
            OrderStatus::Ready => Ok(()),
            other => Err(AcmeError::Validation {
                host: host.into(),
                status: format!("{other:?}"),
            }),
        }
    }

    fn set_challenge(&self, host: &str, key: Option<(Arc<CertifiedKey>, Certificat)>) {
        let mut g = self.challenges.write().unwrap_or_else(|e| e.into_inner());
        match key {
            Some(k) => g.insert(host.to_string(), k),
            None => g.remove(host),
        };
        drop(g);
        self.version.send_modify(|v| *v += 1);
    }
}

impl CertSource for CertStore {
    fn server_cert(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        self.live
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .map(|l| l.key.clone())
    }

    fn acme_challenge(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        self.challenges
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .map(|(k, _)| k.clone())
    }
}

/// Client de l'annuaire, adresse vérifiée : instant-acme panique si elle est vide.
fn directory_client(cfg: &AcmeConfig) -> Result<Box<AcmeHttp>, AcmeError> {
    let uri: http::Uri = cfg.directory_url.parse().map_err(|_| bad_directory(cfg))?;
    if uri.scheme_str() != Some("https") || uri.host().is_none() {
        return Err(bad_directory(cfg));
    }
    Ok(Box::new(AcmeHttp::new(&cfg.extra_roots)?))
}

fn bad_directory(cfg: &AcmeConfig) -> AcmeError {
    AcmeError::Protocol(format!(
        "adresse d'annuaire invalide « {} » (https://… attendu)",
        cfg.directory_url
    ))
}

fn retry() -> RetryPolicy {
    RetryPolicy::new()
        .initial_delay(Duration::from_millis(250))
        .backoff(1.5)
        .timeout(Duration::from_secs(90))
}

/// Demande de certificat (CSR, DER) pour `host`. Sujet vide : rcgen y met
/// sinon « rcgen self signed cert », que Let's Encrypt prend pour un domaine.
fn csr_der(host: &str, key: &KeyPair) -> Result<Vec<u8>, AcmeError> {
    let mut params = CertificateParams::new(vec![host.to_string()]).map_err(proto)?;
    params.distinguished_name = DistinguishedName::new();
    let csr = params.serialize_request(key).map_err(proto)?;
    Ok(csr.der().to_vec())
}

/// Certificat de défi TLS-ALPN-01 (RFC 8737) : auto-signé, nom du domaine,
/// extension `acmeIdentifier` portant l'empreinte de l'autorisation.
fn challenge_cert(host: &str, digest: &[u8]) -> Result<(Arc<CertifiedKey>, Certificat), AcmeError> {
    let key = KeyPair::generate().map_err(proto)?;
    let mut params = CertificateParams::new(vec![host.to_string()]).map_err(proto)?;
    params.custom_extensions = vec![CustomExtension::new_acme_identifier(digest)];
    let cert = params.self_signed(&key).map_err(proto)?;
    certified(vec![cert.der().clone()], key.serialize_der())
}

fn certified(
    chain: Vec<CertificateDer<'static>>,
    key_der: Vec<u8>,
) -> Result<(Arc<CertifiedKey>, Certificat), AcmeError> {
    let source = Certificat {
        chaine: chain.iter().map(|c| c.to_vec()).collect(),
        cle: key_der,
    };
    Ok((source.ouvrir().map_err(AcmeError::Storage)?, source))
}

fn to_live(chain_pem: &str, key_der: Vec<u8>) -> Result<Live, AcmeError> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| AcmeError::Storage(e.to_string()))?;
    let leaf = chain
        .first()
        .ok_or_else(|| AcmeError::Storage("chaîne vide".into()))?;
    let not_after =
        not_after(leaf).ok_or_else(|| AcmeError::Storage("date d'expiration illisible".into()))?;
    let (key, source) = certified(chain, key_der)?;
    Ok(Live {
        key,
        source,
        not_after,
    })
}

/// Lit `notAfter` dans un certificat X.509 DER.
pub fn not_after(cert: &[u8]) -> Option<SystemTime> {
    let (cert_body, _) = der_tlv(cert, 0x30)?;
    let (tbs, _) = der_tlv(cert_body, 0x30)?;
    let mut rest = tbs;
    if rest.first() == Some(&0xa0) {
        rest = der_any(rest)?.1;
    }
    for _ in 0..3 {
        rest = der_any(rest)?.1; // numéro de série, algorithme, émetteur
    }
    let (validity, _) = der_tlv(rest, 0x30)?;
    let (_, after) = der_any(validity)?;
    let tag = *after.first()?;
    let (t, _) = der_any(after)?;
    parse_time(std::str::from_utf8(t).ok()?, tag)
}

fn der_any(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let first = *b.get(1)?;
    let (len, hdr) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 {
            return None;
        }
        let len = b
            .get(2..2 + n)?
            .iter()
            .fold(0usize, |a, &x| (a << 8) | usize::from(x));
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    Some((b.get(hdr..end)?, b.get(end..)?))
}

fn der_tlv(b: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    (*b.first()? == tag).then_some(())?;
    der_any(b)
}

fn parse_time(s: &str, tag: u8) -> Option<SystemTime> {
    let s = s.strip_suffix('Z')?;
    let (year, rest) = match tag {
        0x17 => {
            let y: i64 = s.get(0..2)?.parse().ok()?;
            (if y < 50 { 2000 + y } else { 1900 + y }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    let (mo, d, h, mi, se) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8)?);
    // Jours depuis 1970 (algorithme de H. Hinnant).
    let y = if mo <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + se;
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// Client HTTPS de l'annuaire ACME (rustls + ring, autorités du système).
struct AcmeHttp(Client<HttpsConnector<HttpConnector>, BodyWrapper<Bytes>>);

impl AcmeHttp {
    fn new(extra: &[CertificateDer<'static>]) -> Result<Self, AcmeError> {
        let tls = crate::certs::client_tls(extra).map_err(AcmeError::Protocol)?;
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .build();
        Ok(AcmeHttp(Client::builder(TokioExecutor::new()).build(https)))
    }
}

impl HttpClient for AcmeHttp {
    fn request(
        &self,
        req: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let fut = self.0.request(req);
        Box::pin(async move {
            fut.await
                .map(BytesResponse::from)
                .map_err(|e| instant_acme::Error::Other(Box::new(e)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Let's Encrypt compte le nom commun (CN) du sujet parmi les noms demandés
    /// et refuse la demande s'il n'est pas dans la commande. Pebble l'ignore :
    /// les essais contre Pebble ne voient pas cette erreur.
    #[test]
    fn csr_names_only_the_host() {
        let key = KeyPair::generate().unwrap();
        let csr = csr_der("a.test", &key).unwrap();
        let (body, _) = der_tlv(&csr, 0x30).unwrap();
        let (info, _) = der_tlv(body, 0x30).unwrap();
        let (_version, rest) = der_tlv(info, 0x02).unwrap();
        let (subject, _) = der_tlv(rest, 0x30).unwrap();
        assert!(
            subject.is_empty(),
            "sujet non vide : {}",
            String::from_utf8_lossy(subject)
        );
        assert!(csr.windows(6).any(|w| w == b"a.test"), "domaine absent");
    }
}
