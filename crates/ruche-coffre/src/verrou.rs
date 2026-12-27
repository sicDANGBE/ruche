//! Verrou au format restic : un fichier de `locks/` qui empêche `restic prune`
//! d'effacer pendant que nous écrivons. Nous n'en posons que de partagés.

use std::fmt;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::chiffre::Cles;
use crate::fichier::{MAX_PETIT, noms, ranger, relire};
use crate::{CoffreError, Empreinte, Support};

const DOSSIER: &str = "locks";
/// Passé cet âge, un verrou ne compte plus, pour restic comme pour nous.
const PERIME: Duration = Duration::from_secs(30 * 60);
/// Nous renouvelons le nôtre à cet âge, comme restic.
const RENOUVELER: Duration = Duration::from_secs(5 * 60);
/// Deux programmes peuvent poser leur verrou ensemble : attendre, puis relire.
const ATTENTE: Duration = Duration::from_millis(200);

#[derive(Serialize, Deserialize)]
struct FichierVerrou {
    time: String,
    #[serde(default)]
    exclusive: bool,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    pid: i64,
}

/// Nom de cette machine, pour l'information.
pub(crate) fn machine() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|n| n.trim().to_owned())
        .unwrap_or_default()
}

/// Date en UTC, comme `2026-12-27T21:22:38.123456789Z`.
pub(crate) fn date_ecrite(date: SystemTime) -> Result<String, CoffreError> {
    jiff::Timestamp::try_from(date)
        .map(|t| t.to_string())
        .map_err(|_| CoffreError::Interne("horloge de la machine hors limites"))
}

/// Lit une date avec son décalage horaire, comme restic l'écrit.
pub(crate) fn date_lue(texte: &str) -> Option<SystemTime> {
    texte.parse::<jiff::Timestamp>().ok().map(SystemTime::from)
}

/// Verrou posé. Le détruire l'enlève du dépôt.
pub(crate) struct Verrou {
    support: Arc<dyn Support>,
    nom: Empreinte,
    pose: SystemTime,
}

impl fmt::Debug for Verrou {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Verrou({})", self.nom)
    }
}

impl Verrou {
    /// Pose un verrou partagé, sauf si un autre programme a pris le dépôt pour
    /// lui seul.
    pub(crate) fn poser(
        support: Arc<dyn Support>,
        cles: &Cles,
        maintenant: SystemTime,
    ) -> Result<Self, CoffreError> {
        refuser_exclusif(&*support, cles, maintenant)?;
        let nom = ecrire(&*support, cles, maintenant)?;
        let verrou = Verrou {
            support,
            nom,
            pose: maintenant,
        };
        std::thread::sleep(ATTENTE);
        refuser_exclusif(&*verrou.support, cles, maintenant)?;
        Ok(verrou)
    }

    /// Renouvelle le verrou s'il vieillit. S'il est périmé, il ne protégeait
    /// plus rien : c'est une erreur.
    pub(crate) fn prolonger(
        &mut self,
        cles: &Cles,
        maintenant: SystemTime,
    ) -> Result<(), CoffreError> {
        match maintenant.duration_since(self.pose) {
            Ok(age) if age > PERIME => return Err(CoffreError::VerrouPerdu),
            Ok(age) if age < RENOUVELER => return Ok(()),
            // Assez vieux, ou horloge reculée : réécrire la date.
            _ => {}
        }
        let ancien = std::mem::replace(&mut self.nom, ecrire(&*self.support, cles, maintenant)?);
        self.pose = maintenant;
        // Au pire l'ancien se périme tout seul.
        let _ = self.support.effacer(&format!("{DOSSIER}/{ancien}"));
        Ok(())
    }

    /// Fait comme si le verrou avait été posé plus tôt.
    #[cfg(test)]
    pub(crate) fn vieillir(&mut self, age: Duration) {
        self.pose -= age;
    }
}

impl Drop for Verrou {
    fn drop(&mut self) {
        // Un verrou qui reste se périme en 30 minutes.
        let _ = self.support.effacer(&format!("{DOSSIER}/{}", self.nom));
    }
}

fn ecrire(
    support: &dyn Support,
    cles: &Cles,
    maintenant: SystemTime,
) -> Result<Empreinte, CoffreError> {
    let verrou = FichierVerrou {
        time: date_ecrite(maintenant)?,
        exclusive: false,
        // restic croit mort un verrou de sa propre machine dont il ne trouve
        // pas le processus. Le nôtre peut avoir un numéro qui n'a de sens que
        // dans son espace de processus : le nom de machine ne doit donc pas
        // être le vrai.
        hostname: format!("{} (ruche-coffre)", machine()),
        username: "ruche-coffre".into(),
        pid: std::process::id().into(),
    };
    let json = serde_json::to_vec(&verrou)
        .map_err(|_| CoffreError::Interne("verrou impossible à écrire"))?;
    ranger(support, cles, DOSSIER, &json)
}

/// Erreur s'il y a un verrou exclusif de moins de 30 minutes. Comme restic, un
/// verrou illisible fait refuser : on ne sait pas ce qu'il protège.
fn refuser_exclusif(
    support: &dyn Support,
    cles: &Cles,
    maintenant: SystemTime,
) -> Result<(), CoffreError> {
    for nom in noms(support, DOSSIER)? {
        let json = match relire(support, cles, DOSSIER, &nom, MAX_PETIT) {
            // Enlevé entre la liste et la lecture.
            Err(CoffreError::Support { cause, .. }) if cause.kind() == ErrorKind::NotFound => {
                continue;
            }
            autre => autre?,
        };
        let chemin = format!("{DOSSIER}/{nom}");
        let altere = || CoffreError::Altere(chemin.clone());
        let v: FichierVerrou = serde_json::from_slice(&json).map_err(|_| altere())?;
        let pose = date_lue(&v.time).ok_or_else(altere)?;
        let recent = maintenant
            .duration_since(pose)
            .map_or(true, |age| age <= PERIME);
        if v.exclusive && recent {
            return Err(CoffreError::Verrouille {
                par: format!("{}, processus {}", v.hostname, v.pid),
                depuis: v.time,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::Memoire;

    fn verrous(m: &Memoire) -> Vec<String> {
        m.fichiers.lock().unwrap().keys().cloned().collect()
    }

    #[test]
    fn recent_exclusive_lock_refuses_and_old_one_is_ignored() {
        let cles = Cles::neuves().unwrap();
        let maintenant = date_lue("2026-12-27T12:00:00Z").unwrap();
        // Dates telles que restic les écrit, à l'heure locale.
        for (date, exclusif, refus) in [
            ("2026-12-27T12:59:00.123456789+01:00", true, true),
            ("2026-12-27T12:31:00.123456789+01:00", true, true),
            ("2026-12-27T12:29:00.123456789+01:00", true, false),
            ("2026-12-27T14:00:00.123456789+01:00", true, true),
            ("2026-12-27T12:59:00.123456789+01:00", false, false),
        ] {
            let support = Arc::new(Memoire::default());
            let json = format!(
                r#"{{"time":"{date}","exclusive":{exclusif},"hostname":"pc","username":"root","pid":42}}"#
            );
            ranger(&*support, &cles, DOSSIER, json.as_bytes()).unwrap();
            match Verrou::poser(support.clone(), &cles, maintenant) {
                Err(CoffreError::Verrouille { par, .. }) => {
                    assert!(refus && par == "pc, processus 42", "{date}");
                }
                autre => assert!(!refus && autre.is_ok(), "{date}"),
            }
            assert_eq!(verrous(&support).len(), 1, "{date}");
        }
    }

    #[test]
    fn unreadable_lock_refuses() {
        let support = Arc::new(Memoire::default());
        let nom = format!("{DOSSIER}/{}", Empreinte::de(b""));
        support.ecrire(&nom, b"").unwrap();
        let r = Verrou::poser(support, &Cles::neuves().unwrap(), SystemTime::now());
        assert!(matches!(r, Err(CoffreError::Altere(_))));
    }

    #[test]
    fn lock_is_renewed_then_lost() {
        let (support, cles) = (Arc::new(Memoire::default()), Cles::neuves().unwrap());
        let t0 = SystemTime::now();
        let mut v = Verrou::poser(support.clone(), &cles, t0).unwrap();
        let premier = verrous(&support);
        v.prolonger(&cles, t0 + Duration::from_secs(60)).unwrap();
        assert_eq!(verrous(&support), premier);
        v.prolonger(&cles, t0 + Duration::from_secs(360)).unwrap();
        let second = verrous(&support);
        assert!(second.len() == 1 && second != premier);
        let r = v.prolonger(&cles, t0 + Duration::from_secs(360 + 1801));
        assert!(matches!(r, Err(CoffreError::VerrouPerdu)));
        drop(v);
        assert!(verrous(&support).is_empty());
    }
}
