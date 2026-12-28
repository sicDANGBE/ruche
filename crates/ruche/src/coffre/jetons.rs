//! Numérote les processus qui ouvrent un dépôt. Tué, l'un d'eux laisse un verrou ; le
//! suivant reconnaît à ce numéro que plus personne ne le tient, et l'enlève.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ruche_coffre::Jeton;
use ruche_state::Local;

/// Change à chaque démarrage de la machine.
const BOOT: &str = "/proc/sys/kernel/random/boot_id";

/// Processus lancés par ce démon.
#[derive(Debug)]
pub(super) struct Jetons {
    /// Cette installation et ce lancement ; rien s'ils ne se lisent pas :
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

/// Ce démarrage de cette machine, et cet état local, que seul un démon à la fois peut
/// ouvrir. Un verrou d'un autre démarrage est peut-être celui d'une machine clonée, encore
/// vivante : il attend 30 minutes, comme ceux de restic.
fn installation(boot: &str, local: &Local) -> String {
    let (disque, fichier) = local.fichier();
    format!("{}/{disque}/{fichier}", boot.trim())
}

impl Jetons {
    pub(super) fn ouvrir(local: &Local) -> Arc<Self> {
        let boot = std::fs::read_to_string(BOOT).map_err(|e| e.to_string());
        let noms = boot.and_then(|b| Ok((installation(&b, local), hasard()?)));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Un disque système cloné, ou un état recopié : ce n'est plus la même machine, et
    /// ses verrous ne sont pas les nôtres.
    #[test]
    fn copied_state_is_another_machine() {
        let (ici, ailleurs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let vide = ruche_state::Store::new(ruche_state::Bus::new(1));
        let nom = |d: &std::path::Path| {
            let local = Local::ouvrir(d, &vide).unwrap();
            assert_ne!(installation("a\n", &local), installation("b\n", &local));
            Jetons::ouvrir(&local).donner().unwrap().0.installation
        };
        let avant = nom(ici.path());
        assert_eq!(nom(ici.path()), avant, "relancé");
        for f in std::fs::read_dir(ici.path()).unwrap() {
            let f = f.unwrap();
            std::fs::copy(f.path(), ailleurs.path().join(f.file_name())).unwrap();
        }
        assert_ne!(nom(ailleurs.path()), avant, "recopié");
    }
}
