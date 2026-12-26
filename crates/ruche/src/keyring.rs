//! Trousseau : clé maître (en mémoire après `unlock`), clés de namespace
//! enveloppées dans l'état. Sert l'API (scellement), le réconciliateur
//! (lecture des secrets), le proxy (certificats) et les volumes.

use std::sync::{Arc, RwLock};

use ruche_api::{Locked, Sealer};
use ruche_config::{Kind, Object, ObjectKey, SecretSource};
use ruche_core::{Name, NamespacePath};
use ruche_reconcile::SecretError;
use ruche_secrets::{MasterCheck, MasterKey, Sealed, Share, WrappedKey};
use ruche_state::{Command, StateNode};
use tokio::sync::watch;
use zeroize::Zeroizing;

/// Namespace de la plateforme (certificats, compte ACME).
pub const PLATFORM: &str = "plateforme";

/// Le trousseau.
pub struct Keyring {
    check: MasterCheck,
    master: RwLock<Option<MasterKey>>,
    state: Arc<StateNode>,
    unlocked: watch::Sender<bool>,
}

impl std::fmt::Debug for Keyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keyring")
            .field("verrouille", &self.is_locked())
            .finish_non_exhaustive()
    }
}

fn nskey_blob(ns: &NamespacePath) -> String {
    format!("nskey/{ns}")
}

impl Keyring {
    /// Trousseau verrouillé.
    pub fn new(state: Arc<StateNode>, check: MasterCheck) -> Arc<Self> {
        Arc::new(Keyring {
            check,
            master: RwLock::new(None),
            state,
            unlocked: watch::Sender::new(false),
        })
    }

    /// Passe à vrai au déverrouillage.
    #[allow(dead_code)] // branché avec le proxy (tâche 20c)
    pub fn watch(&self) -> watch::Receiver<bool> {
        self.unlocked.subscribe()
    }

    fn master(&self) -> Option<MasterKey> {
        self.master
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn ns_key(&self, ns: &NamespacePath) -> Option<WrappedKey> {
        WrappedKey::from_bytes(self.state.read().blob(&nskey_blob(ns))?).ok()
    }

    /// Clé du namespace, créée et enregistrée au besoin (déverrouillé seulement).
    pub async fn ensure_ns_key(&self, ns: &NamespacePath) -> Result<WrappedKey, Locked> {
        if let Some(k) = self.ns_key(ns) {
            return Ok(k);
        }
        let master = self.master().ok_or(Locked)?;
        let k = ruche_secrets::new_namespace_key(&master).map_err(|_| Locked)?;
        self.state
            .write(Command::PutBlob {
                key: nskey_blob(ns),
                value: k.to_bytes(),
            })
            .await
            .map_err(|_| Locked)?;
        Ok(k)
    }

    /// Clé de volume (fscrypt, 64 octets) dérivée de la clé du namespace.
    pub async fn volume_key(
        &self,
        ns: &NamespacePath,
        label: &str,
    ) -> Result<Zeroizing<[u8; 64]>, Locked> {
        let k = self.ensure_ns_key(ns).await?;
        let master = self.master().ok_or(Locked)?;
        ruche_secrets::derive_key(&master, &k, label).map_err(|_| Locked)
    }

    #[allow(dead_code)] // branché avec le proxy (tâche 20c)
    fn platform(&self) -> Result<(MasterKey, WrappedKey), String> {
        let master = self.master().ok_or("Ruche est verrouillé")?;
        let ns: NamespacePath = PLATFORM.parse().map_err(|_| "namespace plateforme")?;
        let k = self
            .ns_key(&ns)
            .ok_or("clé du namespace plateforme absente : état incomplet")?;
        Ok((master, k))
    }
}

impl Sealer for Keyring {
    fn seal(&self, key: &ObjectKey, plaintext: &[u8]) -> Result<SecretSource, Locked> {
        let master = self.master().ok_or(Locked)?;
        let ns = self.ns_key(&key.namespace).ok_or(Locked)?;
        let s = ruche_secrets::seal(&master, &ns, plaintext, key).map_err(|_| Locked)?;
        Ok(SecretSource::Sealed {
            nonce: s.nonce.to_vec(),
            ciphertext: s.ciphertext,
        })
    }

    fn is_locked(&self) -> bool {
        self.master
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    fn prepare<'a>(
        &'a self,
        ns: &'a NamespacePath,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Locked>> + Send + 'a>> {
        Box::pin(async move { self.ensure_ns_key(ns).await.map(|_| ()) })
    }

    fn seal_label(&self, ns: &NamespacePath, label: &str, plain: &[u8]) -> Result<Vec<u8>, Locked> {
        let master = self.master().ok_or(Locked)?;
        let k = self.ns_key(ns).ok_or(Locked)?;
        ruche_secrets::seal_labeled(&master, &k, plain, label).map_err(|_| Locked)
    }

    fn open_label(
        &self,
        ns: &NamespacePath,
        label: &str,
        sealed: &[u8],
    ) -> Result<Vec<u8>, Locked> {
        let master = self.master().ok_or(Locked)?;
        let k = self.ns_key(ns).ok_or(Locked)?;
        ruche_secrets::open_labeled(&master, &k, sealed, label)
            .map(|z| z.to_vec())
            .map_err(|_| Locked)
    }

    fn unlock(&self, shares: &[String]) -> Result<(), String> {
        let parsed: Vec<Share> = shares
            .iter()
            .map(|s| Share::from_text(s))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let master = ruche_secrets::unlock(&parsed, &self.check).map_err(|e| e.to_string())?;
        *self.master.write().unwrap_or_else(|e| e.into_inner()) = Some(master);
        self.unlocked.send_replace(true);
        Ok(())
    }
}

/// Lecture des secrets par le réconciliateur.
#[derive(Debug, Clone)]
pub struct SecretReader(pub Arc<Keyring>);

impl ruche_reconcile::Secrets for SecretReader {
    fn resolve(&self, ns: &NamespacePath, name: &Name) -> Result<String, SecretError> {
        let key = ObjectKey {
            kind: Kind::Secret,
            namespace: ns.clone(),
            name: name.clone(),
        };
        let source = match self.0.state.read().get(&key).map(|v| &v.value) {
            Some(Object::Secret(s)) => s.source.clone(),
            _ => return Err(SecretError::Missing),
        };
        let SecretSource::Sealed { nonce, ciphertext } = source else {
            return Err(SecretError::Missing);
        };
        let master = self.0.master().ok_or(SecretError::Locked)?;
        let nsk = self.0.ns_key(ns).ok_or(SecretError::Locked)?;
        let nonce: [u8; 24] = nonce.try_into().map_err(|_| SecretError::Missing)?;
        let plain = ruche_secrets::open(&master, &nsk, &Sealed { nonce, ciphertext }, &key)
            .map_err(|_| SecretError::Missing)?;
        String::from_utf8(plain.to_vec()).map_err(|_| SecretError::Missing)
    }
}

/// Coffre des certificats (clé du namespace plateforme).
#[allow(dead_code)] // branché avec le proxy (tâche 20c)
#[derive(Debug, Clone)]
pub struct PlatformVault(pub Arc<Keyring>);

impl ruche_proxy::acme::Vault for PlatformVault {
    fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
        let (m, k) = self.0.platform()?;
        ruche_secrets::seal_labeled(&m, &k, plain, label).map_err(|e| e.to_string())
    }

    fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>, String> {
        let (m, k) = self.0.platform()?;
        ruche_secrets::open_labeled(&m, &k, sealed, label)
            .map(|z| z.to_vec())
            .map_err(|e| e.to_string())
    }
}

/// Initialise la clé maître et la clé du namespace plateforme ; renvoie les parts.
pub async fn init_keys(state: &StateNode) -> Result<([Share; 3], MasterCheck), String> {
    let (master, shares, check) = ruche_secrets::init_master().map_err(|e| e.to_string())?;
    let ns: NamespacePath = PLATFORM.parse().map_err(|_| "namespace plateforme")?;
    let k = ruche_secrets::new_namespace_key(&master).map_err(|e| e.to_string())?;
    state
        .write(Command::PutBlob {
            key: nskey_blob(&ns),
            value: k.to_bytes(),
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok((shares, check))
}
