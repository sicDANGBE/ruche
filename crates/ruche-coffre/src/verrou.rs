//! Verrou au format restic : un fichier de `locks/` qui empêche `restic prune`
//! d'effacer pendant que nous écrivons. Copies et lectures en posent un partagé ; le
//! ménage, un exclusif.

use std::collections::BTreeSet;
use std::fmt;
use std::io::ErrorKind;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::chiffre::Cles;
use crate::fichier::{MAX_PETIT, noms, ranger, relire, sur};
use crate::{CoffreError, Empreinte, Support};

pub(crate) const DOSSIER: &str = "locks";
/// Verrous datés du futur : quand nous les avons vus pour la première fois. Loin des
/// dossiers que restic lit.
const VUS: &str = "corbeille/.verrous";
/// Passé cet âge, un verrou ne compte plus, pour restic comme pour nous.
const PERIME: Duration = Duration::from_secs(30 * 60);
/// Nous renouvelons le nôtre à cet âge.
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
    /// Le nôtre dit qui l'a posé. restic n'y regarde pas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ruche: Option<Marque>,
}

/// Processus qui a posé un verrou.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Marque {
    installation: String,
    lancement: String,
    numero: u64,
}

/// Ce qui permet de reconnaître un verrou laissé par un des nôtres, tué.
///
/// Un numéro de processus ne le dirait pas : il se répète d'un espace de processus à
/// l'autre, et après un redémarrage. Celui qui lance les processus les numérote donc
/// lui-même, et dit lesquels tournent encore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jeton {
    /// Ce qu'un seul lanceur à la fois peut avoir : qui l'avait avant celui-ci est mort. Une
    /// machine clonée, ou redémarrée, doit en avoir une autre.
    pub installation: String,
    /// Tiré au hasard à chaque lancement de celui qui lance. Aucun processus ne survit
    /// au sien.
    pub lancement: String,
    /// Numéro de ce processus. Ils se suivent.
    pub numero: u64,
    /// Ceux d'avant qui tournaient encore quand celui-ci a été lancé.
    pub vivants: BTreeSet<u64>,
}

impl Jeton {
    fn marque(&self) -> Marque {
        Marque {
            installation: self.installation.clone(),
            lancement: self.lancement.clone(),
            numero: self.numero,
        }
    }

    /// Vrai si ce verrou est d'un des nôtres, qui ne tourne plus.
    fn sait_mort(&self, m: &Marque) -> bool {
        m.installation == self.installation
            && (m.lancement != self.lancement
                || (m.numero < self.numero && !self.vivants.contains(&m.numero)))
    }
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

/// Délais d'un verrou.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rythme {
    /// Entre deux regards du fil. Après un échec, c'est aussi l'attente avant
    /// de réessayer.
    pub(crate) tic: Duration,
    pub(crate) renouveler: Duration,
    pub(crate) perime: Duration,
}

impl Default for Rythme {
    fn default() -> Self {
        Rythme {
            tic: Duration::from_secs(60),
            renouveler: RENOUVELER,
            perime: PERIME,
        }
    }
}

/// Temps depuis le démarrage de la machine. Il compte aussi la veille, et
/// changer l'heure n'y fait rien.
fn horloge() -> Duration {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::try_from(t).unwrap_or_default()
}

/// Ce que partagent le dépôt et le fil qui rafraîchit son verrou.
struct Tenue {
    support: Arc<dyn Support>,
    cles: Arc<Cles>,
    rythme: Rythme,
    exclusif: bool,
    marque: Option<Marque>,
    /// Nom du verrou, et quand il a été posé.
    pose: Mutex<(Empreinte, Duration)>,
}

impl Tenue {
    fn ecrire(&self) -> Result<Empreinte, CoffreError> {
        let (support, marque) = (&*self.support, self.marque.clone());
        ecrire(
            support,
            &self.cles,
            SystemTime::now(),
            self.exclusif,
            marque,
        )
    }

    fn lire(&self) -> (Empreinte, Duration) {
        *self.pose.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn verifier(&self) -> Result<(), CoffreError> {
        if horloge().saturating_sub(self.lire().1) > self.rythme.perime {
            return Err(CoffreError::VerrouPerdu);
        }
        Ok(())
    }

    /// Renouvelle le verrou s'il vieillit. Périmé, il ne protégeait plus rien :
    /// ne pas faire comme si.
    fn rafraichir(&self) -> Result<(), CoffreError> {
        self.verifier()?;
        let (ancien, pose) = self.lire();
        let maintenant = horloge();
        if maintenant.saturating_sub(pose) < self.rythme.renouveler {
            return Ok(());
        }
        let nom = self.ecrire()?;
        *self.pose.lock().unwrap_or_else(PoisonError::into_inner) = (nom, maintenant);
        // Au pire l'ancien se périme tout seul.
        let _ = self.support.effacer(&format!("{DOSSIER}/{ancien}"));
        Ok(())
    }
}

/// Verrou posé, tenu par un fil à part. Le détruire l'enlève du dépôt.
pub(crate) struct Verrou {
    tenue: Arc<Tenue>,
    /// Le fermer arrête le fil.
    arret: Option<Sender<()>>,
    fil: Option<JoinHandle<()>>,
}

impl fmt::Debug for Verrou {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Verrou({})", self.tenue.lire().0)
    }
}

impl Verrou {
    /// Pose un verrou partagé, sauf si un autre programme a pris le dépôt pour
    /// lui seul.
    pub(crate) fn poser(
        support: Arc<dyn Support>,
        cles: Arc<Cles>,
        rythme: Rythme,
        jeton: Option<&Jeton>,
    ) -> Result<Self, CoffreError> {
        Self::poser_ainsi(support, cles, rythme, jeton, false)
    }

    /// Pose un verrou exclusif, sauf si un autre programme se sert du dépôt, ne
    /// serait-ce que pour le lire.
    pub(crate) fn poser_exclusif(
        support: Arc<dyn Support>,
        cles: Arc<Cles>,
        rythme: Rythme,
        jeton: Option<&Jeton>,
    ) -> Result<Self, CoffreError> {
        Self::poser_ainsi(support, cles, rythme, jeton, true)
    }

    fn poser_ainsi(
        support: Arc<dyn Support>,
        cles: Arc<Cles>,
        rythme: Rythme,
        jeton: Option<&Jeton>,
        exclusif: bool,
    ) -> Result<Self, CoffreError> {
        let controler = |autres: Vec<Pose>| match exclusif {
            true => refuser_tout(&*support, autres, SystemTime::now()),
            false => refuser_exclusif(&*support, autres, SystemTime::now()),
        };
        controler(enlever_morts(&*support, &cles, jeton)?)?;
        let debut = horloge();
        let marque = jeton.map(Jeton::marque);
        let (maintenant, signe) = (SystemTime::now(), marque.clone());
        let nom = ecrire(&*support, &cles, maintenant, exclusif, signe)?;
        let tenue = Arc::new(Tenue {
            support: support.clone(),
            cles: cles.clone(),
            rythme,
            exclusif,
            marque,
            pose: Mutex::new((nom, debut)),
        });
        // Dès maintenant : une erreur plus bas doit enlever le fichier.
        let mut verrou = Verrou {
            tenue: tenue.clone(),
            arret: None,
            fil: None,
        };
        std::thread::sleep(ATTENTE);
        // Il n'est pas encore renouvelé : il porte toujours ce nom.
        controler(poses(&*support, &cles, Some(nom))?)?;
        let (arret, fin) = mpsc::channel();
        let fil = std::thread::Builder::new()
            .name("verrou".into())
            .spawn(move || {
                while fin.recv_timeout(rythme.tic) == Err(RecvTimeoutError::Timeout) {
                    // Un échec se retente au tic suivant. S'il dure, `verifier`
                    // arrête la copie avant que le verrou ne protège plus.
                    let _ = tenue.rafraichir();
                }
            });
        (verrou.arret, verrou.fil) = (
            Some(arret),
            Some(fil.map_err(|_| CoffreError::Interne("fil du verrou impossible à lancer"))?),
        );
        Ok(verrou)
    }

    /// Erreur si le verrou n'a pas pu être rafraîchi à temps.
    pub(crate) fn verifier(&self) -> Result<(), CoffreError> {
        self.tenue.verifier()
    }
}

impl Drop for Verrou {
    fn drop(&mut self) {
        self.arret = None;
        if let Some(fil) = self.fil.take() {
            // Attendu, sinon il pourrait écrire un verrou après l'effacement.
            let _ = fil.join();
        }
        // Un verrou qui reste se périme en 30 minutes.
        let nom = self.tenue.lire().0;
        let _ = self.tenue.support.effacer(&format!("{DOSSIER}/{nom}"));
    }
}

fn ecrire(
    support: &dyn Support,
    cles: &Cles,
    maintenant: SystemTime,
    exclusif: bool,
    ruche: Option<Marque>,
) -> Result<Empreinte, CoffreError> {
    let verrou = FichierVerrou {
        time: date_ecrite(maintenant)?,
        exclusive: exclusif,
        // restic croit mort un verrou de sa propre machine dont il ne trouve
        // pas le processus. Le nôtre peut avoir un numéro qui n'a de sens que
        // dans son espace de processus : le nom de machine ne doit donc pas
        // être le vrai.
        hostname: format!("{} (ruche-coffre)", machine()),
        username: "ruche-coffre".into(),
        pid: std::process::id().into(),
        ruche,
    };
    let json = serde_json::to_vec(&verrou)
        .map_err(|_| CoffreError::Interne("verrou impossible à écrire"))?;
    ranger(support, cles, DOSSIER, &json)
}

/// Un verrou du dépôt, tel qu'on peut le lire.
struct Pose {
    chemin: String,
    nom: Empreinte,
    /// Vide : restic n'en laisse que quand il est tué en l'écrivant.
    vide: bool,
    /// Sa date et son contenu ; rien s'il est illisible.
    lu: Option<(SystemTime, FichierVerrou)>,
}

/// Tous les verrous, sauf `notre`.
fn poses(
    support: &dyn Support,
    cles: &Cles,
    notre: Option<Empreinte>,
) -> Result<Vec<Pose>, CoffreError> {
    let mut poses = Vec::new();
    for (nom, taille) in support.lister(DOSSIER).map_err(sur(DOSSIER))? {
        let Some(nom) = Empreinte::lire(&nom).filter(|n| Some(*n) != notre) else {
            continue;
        };
        let lu = match relire(support, cles, DOSSIER, &nom, MAX_PETIT) {
            // Enlevé entre la liste et la lecture.
            Err(CoffreError::Support { cause, .. }) if cause.kind() == ErrorKind::NotFound => {
                continue;
            }
            Err(_) => None,
            Ok(json) => serde_json::from_slice::<FichierVerrou>(&json)
                .ok()
                .and_then(|v| Some((date_lue(&v.time)?, v))),
        };
        poses.push(Pose {
            chemin: format!("{DOSSIER}/{nom}"),
            nom,
            vide: taille == 0,
            lu,
        });
    }
    Ok(poses)
}

/// Enlève les verrous laissés par nos processus morts, et oublie ceux du futur qui sont
/// partis. Rend les autres. Ne pas y arriver n'arrête rien : ils comptent alors aussi.
fn enlever_morts(
    support: &dyn Support,
    cles: &Cles,
    jeton: Option<&Jeton>,
) -> Result<Vec<Pose>, CoffreError> {
    let mut restent = Vec::new();
    for p in poses(support, cles, None)? {
        let marque = p.lu.as_ref().and_then(|(_, v)| v.ruche.as_ref());
        let mort = jeton
            .zip(marque)
            .is_some_and(|(jeton, m)| jeton.sait_mort(m));
        if !mort || support.effacer(&p.chemin).is_err() {
            restent.push(p);
        }
    }
    for nom in noms(support, VUS).unwrap_or_default() {
        if !restent.iter().any(|p| p.nom == nom) {
            let _ = support.effacer(&format!("{VUS}/{nom}"));
        }
    }
    Ok(restent)
}

fn age_compte(pose: SystemTime, maintenant: SystemTime) -> Option<bool> {
    let age = maintenant.duration_since(pose).ok()?;
    Some(age <= PERIME)
}

/// Vrai si le fichier de ce verrou a moins de 30 minutes. S'il est du futur lui aussi,
/// l'horloge a reculé : il compte 30 minutes à partir du moment où nous le voyons.
/// Celui d'un programme vivant change de nom toutes les 5 minutes.
fn fichier_recent(
    support: &dyn Support,
    p: &Pose,
    maintenant: SystemTime,
) -> std::io::Result<bool> {
    if let Some(compte) = age_compte(support.date(&p.chemin)?, maintenant) {
        return Ok(compte);
    }
    let vu = format!("{VUS}/{}", p.nom);
    let depuis = support.date(&vu).ok();
    if let Some(compte) = depuis.and_then(|d| age_compte(d, maintenant)) {
        return Ok(compte);
    }
    let _ = support.ecrire(&vu, b"");
    Ok(true)
}

/// Erreur s'il y a un verrou exclusif de moins de 30 minutes. Un verrou
/// illisible fait refuser aussi, on ne sait pas ce qu'il protège, mais pas plus
/// longtemps : restic récrit le sien toutes les 5 minutes. Vide, il ne compte
/// pas.
fn refuser_exclusif(
    support: &dyn Support,
    poses: Vec<Pose>,
    maintenant: SystemTime,
) -> Result<(), CoffreError> {
    for p in poses.into_iter().filter(|p| !p.vide) {
        let ecrite = match &p.lu {
            Some((_, v)) if !v.exclusive => continue,
            Some((pose, _)) => age_compte(*pose, maintenant),
            None => None,
        };
        // Enlevé entre-temps, il ne compte plus ; sans date, il compte.
        let compte = ecrite.unwrap_or_else(|| match fichier_recent(support, &p, maintenant) {
            Err(e) => e.kind() != ErrorKind::NotFound,
            Ok(recent) => recent,
        });
        match p.lu {
            _ if !compte => {}
            Some((_, v)) => {
                return Err(CoffreError::Verrouille {
                    par: v.qui(),
                    depuis: v.time,
                });
            }
            None => return Err(CoffreError::VerrouAbime(p.chemin)),
        }
    }
    Ok(())
}

/// Erreur si quelqu'un d'autre se sert du dépôt. Plus prudent que
/// `refuser_exclusif`, car ce qui suit efface : un verrou compte tant que sa date
/// **ou** celle de son fichier est récente (l'horloge de l'autre machine peut
/// retarder), et même vide.
fn refuser_tout(
    support: &dyn Support,
    poses: Vec<Pose>,
    maintenant: SystemTime,
) -> Result<(), CoffreError> {
    for p in poses {
        let vivant = match fichier_recent(support, &p, maintenant) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => true,
            Ok(recent) => recent,
        };
        match p.lu {
            Some((pose, v)) if vivant || age_compte(pose, maintenant) == Some(true) => {
                return Err(CoffreError::Occupe {
                    par: v.qui(),
                    depuis: v.time,
                });
            }
            None if vivant => return Err(CoffreError::VerrouAbime(p.chemin)),
            _ => {}
        }
    }
    Ok(())
}

impl FichierVerrou {
    fn qui(&self) -> String {
        format!("{}, processus {}", self.hostname, self.pid)
    }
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
            match refuser_exclusif(
                &*support,
                poses(&*support, &cles, None).unwrap(),
                maintenant,
            ) {
                Err(CoffreError::Verrouille { par, .. }) => {
                    assert!(refus && par == "pc, processus 42", "{date}");
                }
                autre => assert!(!refus && autre.is_ok(), "{date}"),
            }
            assert_eq!(noms(&*support, DOSSIER).unwrap().len(), 1, "{date}");
        }
    }

    /// Illisible, il compte tant qu'il est récent ; vide, jamais, comme pour restic.
    #[test]
    fn unreadable_lock_refuses_for_30_minutes_only() {
        let (support, cles) = (Memoire::default(), Cles::neuves().unwrap());
        let nom = format!("{DOSSIER}/{}", Empreinte::de(b""));
        support.ecrire(&nom, b"").unwrap();
        let maintenant = SystemTime::now();
        refuser_exclusif(&support, poses(&support, &cles, None).unwrap(), maintenant).unwrap();
        support.ecrire(&nom, b"abime").unwrap();
        let r = refuser_exclusif(&support, poses(&support, &cles, None).unwrap(), maintenant);
        let dit = r.unwrap_err().to_string();
        assert!(dit.contains("restic unlock --remove-all"), "{dit}");
        let plus_tard = maintenant + PERIME + Duration::from_secs(5);
        refuser_exclusif(&support, poses(&support, &cles, None).unwrap(), plus_tard).unwrap();
    }

    #[test]
    fn lock_is_renewed_then_lost() {
        let (support, cles) = (Arc::new(Memoire::default()), Cles::neuves().unwrap());
        let rythme = Rythme {
            tic: Duration::from_millis(20),
            renouveler: Duration::from_millis(100),
            perime: Duration::from_millis(500),
        };
        let v = Verrou::poser(support.clone(), Arc::new(cles), rythme, None).unwrap();
        let premier = verrous(&support);
        std::thread::sleep(Duration::from_millis(700));
        v.verifier().unwrap();
        let second = verrous(&support);
        assert!(second != premier);
        // Plus aucune écriture ne passe : le verrou finit par ne plus valoir.
        *support.reste.lock().unwrap() = Some(0);
        std::thread::sleep(Duration::from_millis(700));
        assert!(matches!(v.verifier(), Err(CoffreError::VerrouPerdu)));
        // Et le rafraîchir trop tard ne le ranime pas.
        *support.reste.lock().unwrap() = None;
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(v.verifier(), Err(CoffreError::VerrouPerdu)));
        drop(v);
        assert!(verrous(&support).is_empty());
    }

    fn jeton(lancement: &str, numero: u64, vivants: &[u64]) -> Jeton {
        Jeton {
            installation: "ici".into(),
            lancement: lancement.into(),
            numero,
            vivants: vivants.iter().copied().collect(),
        }
    }

    /// Un des nôtres, tué, ne bloque personne ; tout autre verrou reste.
    #[test]
    fn lock_of_our_dead_process_is_removed_at_once() {
        let nous = jeton("b", 5, &[3]);
        let ailleurs = Jeton {
            installation: "ailleurs".into(),
            ..jeton("a", 1, &[])
        };
        for (qui, part) in [
            (Some(jeton("a", 9, &[])), true),
            (Some(jeton("b", 4, &[])), true),
            // Encore en cours, ou lancé après nous.
            (Some(jeton("b", 3, &[])), false),
            (Some(jeton("b", 6, &[])), false),
            (Some(ailleurs), false),
            (None, false),
        ] {
            for exclusif in [true, false] {
                let (support, cles) = (Arc::new(Memoire::default()), Cles::neuves().unwrap());
                let marque = qui.as_ref().map(Jeton::marque);
                ecrire(&*support, &cles, SystemTime::now(), exclusif, marque).unwrap();
                let cles = Arc::new(cles);
                let r = Verrou::poser_exclusif(
                    support.clone(),
                    cles.clone(),
                    Rythme::default(),
                    Some(&nous),
                );
                assert_eq!(r.is_ok(), part, "{qui:?} {exclusif}");
                drop(r);
                assert_eq!(verrous(&support).is_empty(), part, "{qui:?} {exclusif}");
                // Sans jeton, personne n'y touche.
                let r = Verrou::poser(support.clone(), cles, Rythme::default(), None);
                assert_eq!(r.is_ok(), part || !exclusif);
            }
        }
    }

    /// Du futur, il compte 30 minutes à partir du moment où il est vu ; renouvelé, il
    /// compte toujours.
    #[test]
    fn future_lock_counts_for_30_minutes_only() {
        let (support, cles) = (Memoire::default(), Cles::neuves().unwrap());
        // Pour ce support, tout vient d'être écrit : posé dans un an, vu depuis hier.
        let hier = SystemTime::now() - Duration::from_secs(24 * 3600);
        let an = Duration::from_secs(365 * 24 * 3600);
        let premier = ecrire(&support, &cles, hier + an, true, None).unwrap();
        for prudent in [false, true] {
            let refuse = |maintenant| match prudent {
                true => refuser_tout(&support, poses(&support, &cles, None).unwrap(), maintenant)
                    .is_err(),
                false => {
                    refuser_exclusif(&support, poses(&support, &cles, None).unwrap(), maintenant)
                        .is_err()
                }
            };
            assert!(refuse(hier), "horloge revenue en arrière");
            assert!(support.date("").unwrap() > hier);
            assert_eq!(noms(&support, VUS).unwrap(), [premier]);
            // Son fichier, ou la note, a plus de 30 minutes.
            let plus_tard = SystemTime::now() + PERIME + Duration::from_secs(5);
            assert!(!refuse(plus_tard));
        }
        support.effacer(&format!("{DOSSIER}/{premier}")).unwrap();
        ecrire(&support, &cles, hier + an, true, None).unwrap();
        enlever_morts(&support, &cles, None).unwrap();
        assert!(noms(&support, VUS).unwrap().is_empty());
        assert!(refuser_exclusif(&support, poses(&support, &cles, None).unwrap(), hier).is_err());
    }
}
