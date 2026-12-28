//! Secrets de Ruche : clé maître partagée en parts de Shamir (2 sur 3) et
//! chiffrement enveloppe par namespace (XChaCha20-Poly1305).
//!
//! La clé maître n'est jamais écrite sur disque. Seul un témoin
//! (`master.check`) permet de vérifier qu'une reconstruction est juste.
#![forbid(unsafe_code)]

use std::fmt;
use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ruche_config::ObjectKey;
use serde::{Deserialize, Serialize};
use vsss_rs::Gf256;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const CHECK_CONTEXT: &[u8] = b"ruche-master-check-v1";
const RESERVE_CONTEXT: &[u8] = b"ruche-reserve-v1";
const WRAP_AAD: &[u8] = b"ruche-namespace-key-v1";
const SHARE_PREFIX: &str = "RUCHE1-";

/// Erreur de secrets.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    /// Pas assez de parts.
    #[error("il faut au moins 2 parts sur 3 pour déverrouiller Ruche")]
    NotEnoughShares,
    /// Les parts ne donnent pas la bonne clé.
    #[error("ces parts ne reconstituent pas la clé maître de ce cluster")]
    WrongShares,
    /// Part mal recopiée.
    #[error("part illisible : faute de frappe probable ({0})")]
    BadShareText(&'static str),
    /// Déchiffrement impossible.
    #[error("déchiffrement impossible : donnée altérée, mauvaise clé ou mauvais objet")]
    Decrypt,
    /// Aléa système indisponible.
    #[error("aléa système indisponible")]
    Random,
    /// Entrée/sortie.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn random<const N: usize>() -> Result<[u8; N], SecretError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| SecretError::Random)?;
    Ok(b)
}

/// Clé maître, en mémoire seulement. Effacée à la destruction.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct MasterKey([u8; 32]);

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(***)")
    }
}

impl MasterKey {
    /// Comparaison en temps constant.
    pub fn same_as(&self, other: &MasterKey) -> bool {
        self.0
            .iter()
            .zip(other.0.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&self.0.into())
    }

    /// Octets de la clé, pour la seule réserve en mémoire de `ruche-reprise`.
    pub fn octets(&self) -> &[u8; 32] {
        &self.0
    }

    /// La clé gardée par [`MasterKey::octets`].
    pub fn depuis(octets: &[u8; 32]) -> Self {
        MasterKey(*octets)
    }

    /// Nom court de la clé, qui n'en révèle rien.
    pub fn empreinte(&self) -> String {
        let h = blake3::keyed_hash(&self.0, RESERVE_CONTEXT);
        data_encoding::HEXLOWER.encode(&h.as_bytes()[..8])
    }

    /// Octets bruts de la clé, pour les tests seulement.
    #[cfg(feature = "test-util")]
    pub fn expose_for_test(&self) -> [u8; 32] {
        self.0
    }
}

/// Témoin écrit sur disque : MAC d'un texte fixe sous la clé maître.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasterCheck {
    tag: [u8; 32],
}

impl MasterCheck {
    /// Témoin de `key`.
    pub fn of(key: &MasterKey) -> Self {
        MasterCheck {
            tag: *blake3::keyed_hash(&key.0, CHECK_CONTEXT).as_bytes(),
        }
    }

    /// Écrit le témoin (mode 0600), d'un bloc : une coupure laisse l'ancien ou
    /// le nouveau, jamais un fichier tronqué.
    pub fn save(&self, path: &Path) -> Result<(), SecretError> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let new = path.with_extension("neuf");
        match std::fs::remove_file(&new) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        f.write_all(data_encoding::HEXLOWER.encode(&self.tag).as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&new, path)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Lit le témoin.
    pub fn load(path: &Path) -> Result<Self, SecretError> {
        let text = std::fs::read_to_string(path)?;
        let bytes = data_encoding::HEXLOWER
            .decode(text.trim().as_bytes())
            .map_err(|_| SecretError::BadShareText("témoin illisible"))?;
        let tag: [u8; 32] = bytes
            .try_into()
            .map_err(|_| SecretError::BadShareText("témoin illisible"))?;
        Ok(MasterCheck { tag })
    }

    /// Vrai si le témoin est celui de `key`.
    pub fn matches(&self, key: &MasterKey) -> bool {
        let other = MasterCheck::of(key);
        self.tag
            .iter()
            .zip(other.tag.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

/// Une part de Shamir (identifiant + 32 octets).
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct Share(Vec<u8>);

impl fmt::Debug for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Share(***)")
    }
}

impl Share {
    /// Forme texte à recopier : `RUCHE1-` + base32 (parts + somme de contrôle), par groupes de 5.
    pub fn to_text(&self) -> String {
        let mut bytes = Zeroizing::new(self.0.clone());
        bytes.extend_from_slice(&blake3::hash(&self.0).as_bytes()[..4]);
        let b32 = Zeroizing::new(data_encoding::BASE32_NOPAD.encode(&bytes));
        let groups: Vec<&str> = b32
            .as_bytes()
            .chunks(5)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect();
        format!("{SHARE_PREFIX}{}", groups.join("-"))
    }

    /// Lit une part recopiée (casse, espaces et tirets ignorés).
    pub fn from_text(text: &str) -> Result<Share, SecretError> {
        let upper = text.trim().to_ascii_uppercase();
        let body = upper
            .strip_prefix("RUCHE1")
            .ok_or(SecretError::BadShareText("préfixe RUCHE1 absent"))?;
        let clean: String = body.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let bytes = Zeroizing::new(
            data_encoding::BASE32_NOPAD
                .decode(clean.as_bytes())
                .map_err(|_| SecretError::BadShareText("caractère invalide"))?,
        );
        if bytes.len() < 5 {
            return Err(SecretError::BadShareText("part trop courte"));
        }
        let (share, sum) = bytes.split_at(bytes.len() - 4);
        if &blake3::hash(share).as_bytes()[..4] != sum {
            return Err(SecretError::BadShareText("somme de contrôle fausse"));
        }
        Ok(Share(share.to_vec()))
    }
}

/// Crée une clé maître, ses 3 parts (2 suffisent) et son témoin.
pub fn init_master() -> Result<(MasterKey, [Share; 3], MasterCheck), SecretError> {
    let key = MasterKey(random::<32>()?);
    let rng = rand_core::UnwrapErr(getrandom::SysRng);
    let parts = Gf256::split_array(2, 3, key.0, rng).map_err(|_| SecretError::Random)?;
    let mut it = parts.into_iter().map(Share);
    let shares = [
        it.next().ok_or(SecretError::Random)?,
        it.next().ok_or(SecretError::Random)?,
        it.next().ok_or(SecretError::Random)?,
    ];
    let check = MasterCheck::of(&key);
    Ok((key, shares, check))
}

/// Reconstitue la clé maître à partir d'au moins 2 parts, vérifiée par le témoin.
pub fn unlock(shares: &[Share], check: &MasterCheck) -> Result<MasterKey, SecretError> {
    let key = combine(shares)?;
    if !check.matches(&key) {
        return Err(SecretError::WrongShares);
    }
    Ok(key)
}

/// Comme [`unlock`], mais la preuve est une clé de namespace de l'état : la
/// clé maître est la bonne si elle l'ouvre.
pub fn unlock_wrapped(shares: &[Share], proof: &WrappedKey) -> Result<MasterKey, SecretError> {
    let key = combine(shares)?;
    if !opens(&key, proof) {
        return Err(SecretError::WrongShares);
    }
    Ok(key)
}

fn combine(shares: &[Share]) -> Result<MasterKey, SecretError> {
    if shares.len() < 2 {
        return Err(SecretError::NotEnoughShares);
    }
    let raw: Vec<Vec<u8>> = shares.iter().map(|s| s.0.clone()).collect();
    let secret = Zeroizing::new(Gf256::combine_array(&raw).map_err(|_| SecretError::WrongShares)?);
    let mut raw = raw;
    raw.iter_mut().for_each(|r| r.zeroize());
    let bytes: [u8; 32] = secret
        .as_slice()
        .try_into()
        .map_err(|_| SecretError::WrongShares)?;
    Ok(MasterKey(bytes))
}

/// Clé de namespace chiffrée par la clé maître (stockable dans l'état).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedKey {
    nonce: [u8; 24],
    ciphertext: Vec<u8>,
}

impl WrappedKey {
    /// Relit la forme binaire produite par [`WrappedKey::to_bytes`].
    pub fn from_bytes(b: &[u8]) -> Result<Self, SecretError> {
        if b.len() <= 24 {
            return Err(SecretError::Decrypt);
        }
        let (n, c) = b.split_at(24);
        Ok(WrappedKey {
            nonce: n.try_into().map_err(|_| SecretError::Decrypt)?,
            ciphertext: c.to_vec(),
        })
    }

    /// Forme binaire (nonce + chiffré).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = self.nonce.to_vec();
        v.extend_from_slice(&self.ciphertext);
        v
    }
}

/// Donnée chiffrée par une clé de namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sealed {
    /// Nonce aléatoire de 24 octets.
    pub nonce: [u8; 24],
    /// Chiffré + étiquette.
    pub ciphertext: Vec<u8>,
}

/// Crée une nouvelle clé de namespace, déjà enveloppée par la clé maître.
pub fn new_namespace_key(master: &MasterKey) -> Result<WrappedKey, SecretError> {
    wrap(master, &Zeroizing::new(random::<32>()?))
}

/// Vrai si `master` ouvre `wrapped`.
pub fn opens(master: &MasterKey, wrapped: &WrappedKey) -> bool {
    unwrap_raw(master, wrapped).is_ok()
}

/// La même clé de namespace, enveloppée par `new` au lieu de `old`. Ce qu'elle
/// chiffre (secrets, certificats, volumes) reste lisible sans être réécrit.
pub fn rewrap(
    old: &MasterKey,
    new: &MasterKey,
    wrapped: &WrappedKey,
) -> Result<WrappedKey, SecretError> {
    wrap(new, &unwrap_raw(old, wrapped)?)
}

/// Ce que la clé d'une copie protège : les clés de projet qu'elle contient.
const COPIE: &str = "coffre/cles";

/// La clé sous laquelle mettre (`rewrap`) les clés de projet d'une copie. Elle
/// vient de `copie`, la clé de copie d'une machine : un `ruche rekey` ne la
/// change donc pas, et les parts en vigueur rouvrent les copies d'avant.
pub fn cle_de_copie(master: &MasterKey, copie: &WrappedKey) -> Result<MasterKey, SecretError> {
    let longue = derive_key(master, copie, COPIE)?;
    let mut cle = MasterKey([0; 32]);
    cle.0.copy_from_slice(&longue[..32]);
    Ok(cle)
}

fn wrap(master: &MasterKey, ns: &Zeroizing<[u8; 32]>) -> Result<WrappedKey, SecretError> {
    let nonce = random::<24>()?;
    let ciphertext = master
        .cipher()
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: ns.as_slice(),
                aad: WRAP_AAD,
            },
        )
        .map_err(|_| SecretError::Decrypt)?;
    Ok(WrappedKey { nonce, ciphertext })
}

fn unwrap_raw(
    master: &MasterKey,
    wrapped: &WrappedKey,
) -> Result<Zeroizing<[u8; 32]>, SecretError> {
    let raw = Zeroizing::new(
        master
            .cipher()
            .decrypt(
                &XNonce::from(wrapped.nonce),
                Payload {
                    msg: &wrapped.ciphertext,
                    aad: WRAP_AAD,
                },
            )
            .map_err(|_| SecretError::Decrypt)?,
    );
    let key: [u8; 32] = raw
        .as_slice()
        .try_into()
        .map_err(|_| SecretError::Decrypt)?;
    Ok(Zeroizing::new(key))
}

fn unwrap_ns(master: &MasterKey, wrapped: &WrappedKey) -> Result<XChaCha20Poly1305, SecretError> {
    let key = unwrap_raw(master, wrapped)?;
    Ok(XChaCha20Poly1305::new(&(*key).into()))
}

/// Chiffre `plaintext` sous une étiquette libre (certificats, comptes) :
/// résultat = nonce (24 octets) + chiffré. Ne s'ouvre qu'avec la même étiquette.
pub fn seal_labeled(
    master: &MasterKey,
    ns: &WrappedKey,
    plaintext: &[u8],
    label: &str,
) -> Result<Vec<u8>, SecretError> {
    let cipher = unwrap_ns(master, ns)?;
    let nonce = random::<24>()?;
    let ct = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: label.as_bytes(),
            },
        )
        .map_err(|_| SecretError::Decrypt)?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Ouvre une donnée produite par [`seal_labeled`].
pub fn open_labeled(
    master: &MasterKey,
    ns: &WrappedKey,
    sealed: &[u8],
    label: &str,
) -> Result<Zeroizing<Vec<u8>>, SecretError> {
    if sealed.len() < 24 {
        return Err(SecretError::Decrypt);
    }
    let (nonce, ct) = sealed.split_at(24);
    let nonce: [u8; 24] = nonce.try_into().map_err(|_| SecretError::Decrypt)?;
    unwrap_ns(master, ns)?
        .decrypt(
            &XNonce::from(nonce),
            Payload {
                msg: ct,
                aad: label.as_bytes(),
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SecretError::Decrypt)
}

/// Clé de 64 octets dérivée de la clé du namespace pour `label` (clés de
/// volume fscrypt) : stable, jamais stockée.
pub fn derive_key(
    master: &MasterKey,
    ns: &WrappedKey,
    label: &str,
) -> Result<Zeroizing<[u8; 64]>, SecretError> {
    let raw = unwrap_raw(master, ns)?;
    let mut h = blake3::Hasher::new_derive_key("ruche 2026 cle de volume v1");
    h.update(&*raw);
    h.update(label.as_bytes());
    let mut out = Zeroizing::new([0u8; 64]);
    h.finalize_xof().fill(&mut *out);
    Ok(out)
}

/// Chiffre `plaintext` pour l'objet `aad` : le chiffré ne s'ouvre que pour ce même objet.
pub fn seal(
    master: &MasterKey,
    ns: &WrappedKey,
    plaintext: &[u8],
    aad: &ObjectKey,
) -> Result<Sealed, SecretError> {
    let cipher = unwrap_ns(master, ns)?;
    let nonce = random::<24>()?;
    let label = aad.to_string();
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: label.as_bytes(),
            },
        )
        .map_err(|_| SecretError::Decrypt)?;
    Ok(Sealed { nonce, ciphertext })
}

/// Déchiffre une donnée scellée pour l'objet `aad`. Le résultat s'efface à la destruction.
pub fn open(
    master: &MasterKey,
    ns: &WrappedKey,
    sealed: &Sealed,
    aad: &ObjectKey,
) -> Result<Zeroizing<Vec<u8>>, SecretError> {
    let cipher = unwrap_ns(master, ns)?;
    let label = aad.to_string();
    cipher
        .decrypt(
            &XNonce::from(sealed.nonce),
            Payload {
                msg: &sealed.ciphertext,
                aad: label.as_bytes(),
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| SecretError::Decrypt)
}
