//! TLS 1.3 entre machines : chaque côté présente un certificat auto-signé,
//! dont seule la clé compte. Ni autorité, ni nom, ni date.

use std::sync::Arc;

use ruche_core::CleAdmin;
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{NoServerSessionStorage, ParsedCertificate};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig,
    SignatureScheme,
};

use crate::{Annuaire, ClePublique, Identite, LienError};

/// Protocole annoncé par les machines (ALPN).
pub const ALPN: &[u8] = b"ruche-noeud/1";

/// Protocole annoncé pour administrer à distance.
pub const ALPN_ADMIN: &[u8] = b"ruche-admin/1";

/// Nom présenté dans le certificat ; il n'est jamais vérifié.
const NOM: &str = "noeud.ruche.internal";
/// En-tête d'une clé publique Ed25519 dans un certificat (RFC 8410).
const SPKI_ED25519: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

fn fournisseur() -> Arc<CryptoProvider> {
    // Même choix que ruche-proxy : aws-lc-rs est écarté pour sa licence.
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Clé Ed25519 d'un certificat présenté.
fn cle_de(cert: &CertificateDer<'_>) -> Result<ClePublique, Error> {
    let c = ParsedCertificate::try_from(cert)?;
    let spki = c.subject_public_key_info();
    spki.as_ref()
        .strip_prefix(&SPKI_ED25519)
        .and_then(|k| k.try_into().ok())
        .map(ClePublique::depuis)
        .ok_or(Error::InvalidCertificate(CertificateError::BadEncoding))
}

/// Clé de l'autre côté, une fois la poignée de main finie.
pub fn cle_du_pair(certs: Option<&[CertificateDer<'_>]>) -> Option<ClePublique> {
    cle_de(certs?.first()?).ok()
}

fn refus() -> Error {
    Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

/// Clés des personnes admises. Relu à chaque connexion.
pub trait Personnes: Send + Sync + std::fmt::Debug {
    /// Vrai si une personne déclarée a cette clé.
    fn admise(&self, cle: &CleAdmin) -> bool;
}

/// Qui est admis de l'autre côté.
#[derive(Debug)]
enum Admis {
    /// Les machines du registre.
    Registre(Arc<dyn Annuaire>),
    /// Les personnes déclarées.
    Personnes(Arc<dyn Personnes>),
    /// Une machine précise.
    Seule(ClePublique),
}

#[derive(Debug)]
struct Verificateur {
    admis: Admis,
    crypto: Arc<CryptoProvider>,
}

impl Verificateur {
    fn nouveau(admis: Admis) -> Arc<Self> {
        Arc::new(Self {
            admis,
            crypto: fournisseur(),
        })
    }

    fn admettre(&self, cert: &CertificateDer<'_>) -> Result<(), Error> {
        let cle = cle_de(cert)?;
        let ok = match &self.admis {
            Admis::Registre(a) => a.par_cle(&cle).is_some(),
            Admis::Personnes(p) => p.admise(&CleAdmin::depuis(*cle.octets())),
            Admis::Seule(attendue) => *attendue == cle,
        };
        if ok { Ok(()) } else { Err(refus()) }
    }

    /// Preuve que l'autre côté détient la clé privée du certificat.
    fn preuve(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        let algos = &self.crypto.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algos)
    }
}

impl ServerCertVerifier for Verificateur {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.admettre(cert)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(refus())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.preuve(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for Verificateur {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.admettre(cert)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(refus())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.preuve(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Certificat auto-signé de la machine et sa clé.
fn certificat(
    moi: &Identite,
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), LienError> {
    let err = |e: &dyn std::fmt::Display| LienError::Tls(e.to_string());
    let cle = PrivateKeyDer::try_from(moi.pkcs8().to_vec()).map_err(|e| err(&e))?;
    let paire = rcgen::KeyPair::try_from(moi.pkcs8()).map_err(|e| err(&e))?;
    let cert = rcgen::CertificateParams::new(vec![NOM.to_string()])
        .and_then(|p| p.self_signed(&paire))
        .map_err(|e| err(&e))?;
    Ok((cert.der().clone(), cle))
}

/// Côté qui reçoit : seules les machines du registre passent.
pub fn serveur(
    moi: &Identite,
    annuaire: Arc<dyn Annuaire>,
) -> Result<Arc<ServerConfig>, LienError> {
    recevoir(moi, Admis::Registre(annuaire), ALPN)
}

/// Côté qui reçoit : seules les personnes déclarées passent.
pub fn serveur_admin(
    moi: &Identite,
    personnes: Arc<dyn Personnes>,
) -> Result<Arc<ServerConfig>, LienError> {
    recevoir(moi, Admis::Personnes(personnes), ALPN_ADMIN)
}

fn recevoir(moi: &Identite, admis: Admis, alpn: &[u8]) -> Result<Arc<ServerConfig>, LienError> {
    let (cert, cle) = certificat(moi)?;
    let mut cfg = ServerConfig::builder_with_provider(fournisseur())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .and_then(|b| {
            b.with_client_cert_verifier(Verificateur::nouveau(admis))
                .with_single_cert(vec![cert], cle)
        })
        .map_err(|e| LienError::Tls(e.to_string()))?;
    cfg.alpn_protocols = vec![alpn.to_vec()];
    // Reprendre une session sauterait la lecture du registre : une machine
    // exclue pourrait revenir.
    cfg.session_storage = Arc::new(NoServerSessionStorage {});
    cfg.send_tls13_tickets = 0;
    Ok(Arc::new(cfg))
}

/// Côté qui appelle : l'autre doit avoir la clé `attendue`.
pub fn client(moi: &Identite, attendue: ClePublique) -> Result<Arc<ClientConfig>, LienError> {
    appeler(moi, attendue, ALPN)
}

/// Une personne qui appelle la machine `attendue`.
pub fn client_admin(moi: &Identite, attendue: ClePublique) -> Result<Arc<ClientConfig>, LienError> {
    appeler(moi, attendue, ALPN_ADMIN)
}

fn appeler(
    moi: &Identite,
    attendue: ClePublique,
    alpn: &[u8],
) -> Result<Arc<ClientConfig>, LienError> {
    let (cert, cle) = certificat(moi)?;
    let mut cfg = ClientConfig::builder_with_provider(fournisseur())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .and_then(|b| {
            b.dangerous()
                .with_custom_certificate_verifier(Verificateur::nouveau(Admis::Seule(attendue)))
                .with_client_auth_cert(vec![cert], cle)
        })
        .map_err(|e| LienError::Tls(e.to_string()))?;
    cfg.alpn_protocols = vec![alpn.to_vec()];
    cfg.resumption = Resumption::disabled();
    // Le nom est ignoré par l'autre côté ; inutile de le montrer en clair.
    cfg.enable_sni = false;
    Ok(Arc::new(cfg))
}

/// Nom à passer au connecteur TLS (jamais vérifié ni envoyé).
pub fn nom() -> ServerName<'static> {
    ServerName::try_from(NOM).expect("nom valide")
}
