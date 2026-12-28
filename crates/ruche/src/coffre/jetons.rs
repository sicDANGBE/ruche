//! Numérote les processus qui ouvrent un dépôt. Tué, l'un d'eux laisse un verrou ; le
//! suivant reconnaît à ce numéro que plus personne ne le tient, et l'enlève.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ruche_coffre::Jeton;
use ruche_state::Local;

/// Clé dans l'état local. Elle ne le quitte jamais : aucune autre machine ne l'a.
const CLE: &str = "coffre/installation";

/// Processus lancés par ce démon.
#[derive(Debug)]
pub(super) struct Jetons {
    /// Cette installation et ce démarrage ; rien si le hasard ou le disque manquent :
    /// les verrous se périment alors en 30 minutes, comme ceux de restic.
    noms: Option<(String, String)>,
    /// Le dernier numéro donné, et ceux qui tournent.
    donnes: Mutex<(u64, BTreeSet<u64>)>,
}

/// Le processus de ce numéro tourne, tant qu'on la garde.
#[derive(Debug)]
pub(super) struct Tenu(Arc<Jetons>, u64);

impl Drop for Tenu {
    fn drop(&mut self) {
        self.0.donnes().1.remove(&self.1);
    }
}

fn hasard() -> Result<String, String> {
    let mut o = [0u8; 16];
    let source = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&source, &mut o).map_err(|_| "pas de hasard")?;
    Ok(o.iter().map(|o| format!("{o:02x}")).collect())
}

fn installation(local: &Local) -> Result<String, String> {
    let lu = local.lire(CLE).map_err(|e| e.to_string())?;
    if let Some(connue) = lu.and_then(|b| String::from_utf8(b).ok()) {
        return Ok(connue);
    }
    let neuve = hasard()?;
    let ecrit = local.ecrire(CLE, neuve.as_bytes());
    ecrit.map(|()| neuve).map_err(|e| e.to_string())
}

impl Jetons {
    pub(super) fn ouvrir(local: &Local) -> Arc<Self> {
        let noms = installation(local).and_then(|i| Ok((i, hasard()?)));
        Arc::new(Jetons {
            noms: noms
                .inspect_err(|e| ruche_journal::warn!("verrous de sauvegarde sans nom : {e}"))
                .ok(),
            donnes: Mutex::default(),
        })
    }

    fn donnes(&self) -> MutexGuard<'_, (u64, BTreeSet<u64>)> {
        self.donnes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// De quoi signer les verrous d'un processus de plus. Garder le second jusqu'à ce
    /// que le processus soit sorti.
    pub(super) fn donner(self: &Arc<Self>) -> Option<(Jeton, Tenu)> {
        let (installation, lancement) = self.noms.clone()?;
        let mut donnes = self.donnes();
        let vivants = donnes.1.clone();
        donnes.0 += 1;
        let numero = donnes.0;
        donnes.1.insert(numero);
        let jeton = Jeton {
            installation,
            lancement,
            numero,
            vivants,
        };
        Some((jeton, Tenu(self.clone(), numero)))
    }
}
