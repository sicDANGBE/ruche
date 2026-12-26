//! Clés de traçage : une par session, 15 minutes, une seule instance.
//!
//! La clé est signée par l'autorité du namespace (Ed25519) : au jalon
//! multi-nœud, le nœud de l'instance pourra la vérifier seul. Le registre, lui,
//! assure l'usage unique et la révocation ; il vit en mémoire, donc une clé
//! émise avant un redémarrage du démon est refusée.

use std::collections::BTreeMap;

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use ring::digest;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use ruche_core::{Name, NamespacePath};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Durée de vie d'une clé, en secondes.
pub const KEY_TTL: u64 = 15 * 60;
const PREFIX: &str = "RUCHET1";

/// Clé refusée.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    /// Illisible, altérée ou signée par une autre autorité.
    #[error("clé de traçage invalide")]
    Invalid,
    /// Pas encore valable (horloge reculée).
    #[error("clé de traçage pas encore valable : vérifiez l'heure du nœud")]
    NotYet,
    /// Plus de 15 minutes.
    #[error("clé de traçage expirée")]
    Expired,
    /// Émise pour une autre instance.
    #[error("clé de traçage émise pour une autre instance")]
    OtherInstance,
    /// Absente du registre.
    #[error("clé de traçage inconnue : le démon a redémarré depuis son émission")]
    Unknown,
    /// Déjà utilisée.
    #[error("clé de traçage déjà utilisée")]
    Used,
    /// Révoquée.
    #[error("clé de traçage révoquée")]
    Revoked,
    /// Aléa système indisponible.
    #[error("aléa système indisponible")]
    Random,
}

/// Contenu signé d'une clé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// Identifiant aléatoire.
    pub id: [u8; 16],
    /// Porteur.
    pub person: Name,
    /// Namespace.
    pub namespace: NamespacePath,
    /// Service.
    pub service: Name,
    /// Seule instance concernée.
    pub instance: String,
    /// Valable à partir de (secondes Unix).
    pub not_before: u64,
    /// Refusée à partir de (secondes Unix).
    pub expires: u64,
    /// Qui a donné le droit de tracer.
    pub granted_by: String,
}

impl Claims {
    /// Clé neuve, valable [`KEY_TTL`] secondes à partir de `now`.
    pub fn new(
        person: Name,
        namespace: NamespacePath,
        service: Name,
        instance: String,
        granted_by: String,
        now: u64,
    ) -> Result<Self, KeyError> {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|_| KeyError::Random)?;
        Ok(Claims {
            id,
            person,
            namespace,
            service,
            instance,
            not_before: now,
            expires: now + KEY_TTL,
            granted_by,
        })
    }
}

/// Autorité de traçage d'un namespace.
pub struct Authority(Ed25519KeyPair);

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authority(***)")
    }
}

impl Authority {
    /// Graine neuve, à sceller avant de la ranger.
    pub fn new_seed() -> Result<Zeroizing<[u8; 32]>, KeyError> {
        let mut s = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *s).map_err(|_| KeyError::Random)?;
        Ok(s)
    }

    /// Autorité tirée de sa graine.
    pub fn from_seed(seed: &[u8]) -> Result<Self, KeyError> {
        Ed25519KeyPair::from_seed_unchecked(seed)
            .map(Authority)
            .map_err(|_| KeyError::Invalid)
    }

    /// Clé publique.
    pub fn public(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(self.0.public_key().as_ref());
        out
    }
}

/// Texte de la clé : `RUCHET1.<contenu>.<signature>` (base64url).
pub fn sign(authority: &Authority, claims: &Claims) -> String {
    let body = serde_json::to_vec(claims).expect("sérialisable");
    let signed = format!("{PREFIX}.{}", BASE64URL_NOPAD.encode(&body));
    let sig = authority.0.sign(signed.as_bytes());
    format!("{signed}.{}", BASE64URL_NOPAD.encode(sig.as_ref()))
}

/// Vérifie signature, instance et durée. L'usage unique relève du registre.
pub fn verify(public: &[u8; 32], text: &str, instance: &str, now: u64) -> Result<Claims, KeyError> {
    let (signed, sig) = text.rsplit_once('.').ok_or(KeyError::Invalid)?;
    let sig = BASE64URL_NOPAD
        .decode(sig.as_bytes())
        .map_err(|_| KeyError::Invalid)?;
    UnparsedPublicKey::new(&ED25519, public)
        .verify(signed.as_bytes(), &sig)
        .map_err(|_| KeyError::Invalid)?;
    let claims: Claims = signed
        .strip_prefix(PREFIX)
        .and_then(|s| s.strip_prefix('.'))
        .and_then(|b| BASE64URL_NOPAD.decode(b.as_bytes()).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(KeyError::Invalid)?;
    if claims.instance != instance {
        return Err(KeyError::OtherInstance);
    }
    if now < claims.not_before {
        return Err(KeyError::NotYet);
    }
    if now >= claims.expires {
        return Err(KeyError::Expired);
    }
    Ok(claims)
}

/// Empreinte d'une clé, pour l'audit : la clé elle-même n'y entre jamais.
pub fn fingerprint(text: &str) -> String {
    HEXLOWER.encode(&digest::digest(&digest::SHA256, text.as_bytes()).as_ref()[..16])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Issued,
    Used,
    Revoked,
}

/// Clés émises et encore dans leurs 15 minutes.
#[derive(Debug, Default)]
pub struct KeyRegistry(BTreeMap<[u8; 16], (Claims, Status)>);

impl KeyRegistry {
    /// Inscrit une clé émise.
    pub fn issued(&mut self, c: &Claims, now: u64) {
        self.0.retain(|_, (c, _)| now < c.expires);
        self.0.insert(c.id, (c.clone(), Status::Issued));
    }

    /// Consomme une clé déjà vérifiée par [`verify`].
    pub fn redeem(&mut self, c: &Claims, now: u64) -> Result<(), KeyError> {
        if now >= c.expires {
            return Err(KeyError::Expired);
        }
        let (_, status) = self.0.get_mut(&c.id).ok_or(KeyError::Unknown)?;
        match status {
            Status::Issued => {
                *status = Status::Used;
                Ok(())
            }
            Status::Used => Err(KeyError::Used),
            Status::Revoked => Err(KeyError::Revoked),
        }
    }

    /// Révoque les clés pas encore utilisées que `which` désigne.
    pub fn revoke(&mut self, which: impl Fn(&Claims) -> bool) -> usize {
        let mut n = 0;
        for (c, status) in self.0.values_mut() {
            if *status == Status::Issued && which(c) {
                *status = Status::Revoked;
                n += 1;
            }
        }
        n
    }

    /// Nombre de clés suivies.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Vrai si aucune clé n'est suivie.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
