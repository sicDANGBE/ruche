//! Échange des volumes d'une restauration : où ils sont, où en est l'échange, et
//! comment le défaire après une coupure.
//!
//! ```text
//! volumes/<projet_service>/<volume>               en place
//! volumes/_neufs/<projet_service>/<volume>        en préparation
//! volumes/_gardes/<projet_service>/<n>/<volume>   remplacé, gardé 7 jours
//! volumes/_corbeille/<n>                          à effacer
//! ```
//!
//! Un projet ne commence jamais par `_`. L'ancien volume d'un service n'est jamais
//! dans `_neufs`, qu'un démarrage efface sans rien lire d'autre. Tant que rien
//! n'est échangé, il n'y a donc rien à noter ; ensuite, `coffre/reprise/<service>`
//! dit la phase :
//!
//! - [`Phase::Echange`] : coupé là, l'échange est défait, l'ancien volume revient ;
//! - [`Phase::Essai`] : les volumes neufs sont en place, le service redémarre.
//!   Coupé là, ils y restent : l'ancien est gardé, `--annuler` y revient.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::{Duration, SystemTime};

use ruche_config::{Kind, ObjectKey};
use ruche_runtime::{RuntimeError, volume};
use ruche_state::{Command, StateNode, Store};
use serde::{Deserialize, Serialize};

use super::Echec;
use super::etat::secondes;

/// Ce que dure la garde d'un volume remplacé.
pub const GARDE: Duration = Duration::from_secs(7 * 24 * 3600);
pub(super) const PREFIXE: &str = "coffre/reprise/";
/// Attente d'une écriture de l'état au démarrage : un cluster sans majorité ne
/// doit pas empêcher les services de partir.
const ECRITURE: Duration = Duration::from_secs(10);

/// Où en est un échange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Des volumes sont peut-être déjà échangés.
    Echange,
    /// Ils le sont tous ; le service redémarre.
    Essai,
}

/// Un volume à mettre en place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouvement {
    /// Son nom.
    pub volume: String,
    /// Inode du volume neuf ; `None` : aucun, l'actuel est seulement retiré.
    pub numero: Option<u64>,
}

/// Échange en cours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echange {
    /// Où il en est.
    pub phase: Phase,
    /// Dossier de garde des volumes remplacés.
    pub garde: u64,
    /// D'où viennent les neufs : un dossier de garde, ou `_neufs`.
    pub depuis: Option<u64>,
    /// Volumes.
    pub mouvements: Vec<Mouvement>,
}

/// Volumes remplacés, gardés quelques jours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gardee {
    /// Son dossier, et l'heure de l'échange, en secondes.
    pub numero: u64,
    /// Volumes échangés, même ceux qui n'existaient pas avant.
    pub volumes: Vec<String>,
}

/// Ce qui est noté pour un service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reprise {
    /// Machine où sont les volumes.
    pub machine: u64,
    /// Échange en cours.
    pub echange: Option<Echange>,
    /// Du plus ancien au plus récent.
    pub gardes: Vec<Gardee>,
}

fn blob(service: &str) -> String {
    format!("{PREFIXE}{service}")
}

impl Reprise {
    /// Ce qui est noté pour `projet/service` ; vide si ce n'est pas d'ici.
    pub fn lire(state: &Store, service: &str, ici: u64) -> Result<Reprise, Echec> {
        let vide = Reprise {
            machine: ici,
            ..Reprise::default()
        };
        let b = state.blob(&blob(service)).unwrap_or_default();
        if b.is_empty() {
            return Ok(vide);
        }
        let lue: Reprise = serde_json::from_slice(b).map_err(|e| {
            Echec::new(
                "R1728",
                format!("suivi des restaurations de `{service}` illisible : {e}"),
            )
        })?;
        Ok(if lue.machine == ici { lue } else { vide })
    }

    /// L'enregistre.
    pub async fn ecrire(&self, state: &StateNode, service: &str) -> Result<(), Echec> {
        let vide = self.echange.is_none() && self.gardes.is_empty();
        let ordre = Command::PutBlob {
            key: blob(service),
            value: match vide {
                true => vec![],
                false => serde_json::to_vec(self).expect("sérialisation sans échec"),
            },
        };
        let fait = state.write(ordre).await.map(drop);
        fait.map_err(|e| Echec::new("R1728", format!("restauration non enregistrée : {e}")))
    }
}

/// Les dossiers d'un service.
#[derive(Debug, Clone)]
pub struct Lieux {
    racine: PathBuf,
    /// `projet_service`.
    service: PathBuf,
}

impl Lieux {
    /// Ceux de `projet/service`, sous le dossier des volumes.
    pub fn new(racine: &Path, service: &str) -> Self {
        let dossier = volume::volume_dir(Path::new(""), service, "");
        Lieux {
            racine: racine.to_owned(),
            service: dossier.components().collect(),
        }
    }

    /// Dossier des volumes neufs, tous services confondus.
    pub fn neufs(racine: &Path) -> PathBuf {
        racine.join("_neufs")
    }

    /// Ceux de ce service.
    pub fn neuf(&self) -> PathBuf {
        Self::neufs(&self.racine).join(&self.service)
    }

    /// Ses volumes remplacés, échange `n`.
    pub fn garde(&self, n: u64) -> PathBuf {
        let gardes = self.racine.join("_gardes").join(&self.service);
        gardes.join(n.to_string())
    }

    fn trois(&self, e: &Echange, m: &Mouvement) -> [PathBuf; 3] {
        let depuis = e.depuis.map_or_else(|| self.neuf(), |n| self.garde(n));
        [
            self.racine.join(&self.service).join(&m.volume),
            depuis.join(&m.volume),
            self.garde(e.garde).join(&m.volume),
        ]
    }

    /// Prépare l'échange de ces volumes, qui iront dans la garde `garde`.
    pub fn prevoir(
        &self,
        volumes: &[String],
        depuis: Option<u64>,
        garde: u64,
    ) -> Result<Echange, RuntimeError> {
        let mut e = Echange {
            phase: Phase::Echange,
            garde,
            depuis,
            mouvements: vec![],
        };
        for v in volumes {
            let mut m = Mouvement {
                volume: v.clone(),
                numero: None,
            };
            m.numero = volume::numero(&self.trois(&e, &m)[1])?;
            e.mouvements.push(m);
        }
        Ok(e)
    }

    /// Met les volumes neufs en place.
    pub fn echanger(&self, e: &Echange) -> Result<(), RuntimeError> {
        for m in &e.mouvements {
            let [actuel, neuf, garde] = self.trois(e, m);
            volume::echanger(&actuel, &neuf, &garde)?;
        }
        if let Some(n) = e.depuis {
            self.enlever_vide(n);
        }
        Ok(())
    }

    /// Remet les anciens, où que l'échange se soit arrêté.
    pub fn defaire(&self, e: &Echange) -> Result<(), RuntimeError> {
        for m in &e.mouvements {
            let [actuel, neuf, garde] = self.trois(e, m);
            volume::defaire(&actuel, &neuf, &garde, m.numero)?;
        }
        self.enlever_vide(e.garde);
        Ok(())
    }

    /// Enlève un dossier de garde où il ne reste rien.
    fn enlever_vide(&self, n: u64) {
        let d = self.garde(n);
        // Refusé s'il n'est pas vide, et c'est voulu.
        let _ = std::fs::remove_dir(&d);
        let _ = d.parent().map(std::fs::remove_dir);
    }
}

/// Met un dossier de côté tout de suite, et l'efface en arrière-plan. Absent, il
/// n'y a rien à faire.
pub fn jeter(racine: &Path, dossier: &Path) -> io::Result<()> {
    static SUITE: AtomicU64 = AtomicU64::new(0);
    let corbeille = racine.join("_corbeille");
    std::fs::create_dir_all(&corbeille)?;
    let heure = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let nanos = heure.map_or(0, |d| d.as_nanos());
    let vers = corbeille.join(format!("{nanos}-{}", SUITE.fetch_add(1, SeqCst)));
    match std::fs::rename(dossier, &vers) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    std::thread::spawn(move || {
        if let Err(e) = std::fs::remove_dir_all(&vers) {
            ruche_journal::warn!("{} non effacé : {e}", vers.display());
        }
    });
    Ok(())
}

/// Services notés sur cette machine.
fn notes(state: &StateNode, ici: u64) -> Vec<(String, Reprise)> {
    let state = state.read();
    let noms: Vec<String> = state.blob_keys(PREFIXE).map(str::to_owned).collect();
    let noms = noms
        .iter()
        .map(|k| k.trim_start_matches(PREFIXE).to_owned());
    noms.filter_map(|n| match Reprise::lire(&state, &n, ici) {
        Ok(r) => Some((n, r)),
        Err(e) => {
            ruche_journal::error!("{e} ; ses volumes ne sont pas touchés");
            None
        }
    })
    .collect()
}

/// Finit ou défait ce qu'une coupure a laissé. Avant de lancer un service : chacun
/// doit trouver un volume entier.
pub async fn reprendre(state: &StateNode, racine: &Path, ici: u64) {
    for (nom, mut r) in notes(state, ici) {
        let Some(e) = r.echange.take() else { continue };
        match e.phase {
            Phase::Echange => match Lieux::new(racine, &nom).defaire(&e) {
                Ok(()) => ruche_journal::warn!(
                    "{nom} : restauration coupée pendant l'échange des volumes, l'ancien est remis"
                ),
                Err(e) => {
                    ruche_journal::error!(
                        "{nom} : restauration coupée, volume d'avant non remis : {e}"
                    );
                    continue;
                }
            },
            Phase::Essai => {
                r.finir(&e);
                ruche_journal::warn!(
                    "{nom} : restauration coupée après l'échange des volumes, les volumes restaurés restent ; `ruche restaurer --annuler` remet l'ancien"
                );
            }
        }
        // Refaire tout cela ne change rien : une écriture manquée n'est pas grave.
        let ecrit = tokio::time::timeout(ECRITURE, r.ecrire(state, &nom)).await;
        match ecrit {
            Ok(Ok(())) => {}
            Ok(Err(e)) => ruche_journal::warn!("{nom} : {e}"),
            Err(_) => ruche_journal::warn!("{nom} : fin de restauration non enregistrée"),
        }
    }
    // Ce qui y reste n'a jamais servi.
    if let Err(e) = jeter_restes(racine) {
        ruche_journal::warn!("volumes d'une restauration coupée non effacés : {e}");
    }
}

fn jeter_restes(racine: &Path) -> io::Result<()> {
    // Un effacement coupé : son contenu, repris un par un.
    let restes = std::fs::read_dir(racine.join("_corbeille"));
    let restes: Vec<_> = restes.into_iter().flatten().flatten().collect();
    for e in restes {
        jeter(racine, &e.path())?;
    }
    let neufs = Lieux::neufs(racine);
    match neufs.exists() {
        true => jeter(racine, &neufs),
        false => Ok(()),
    }
}

impl Reprise {
    /// L'échange a réussi : ce qu'il a remplacé est gardé, et ce qu'il a remis en
    /// place ne l'est plus.
    pub fn finir(&mut self, e: &Echange) {
        self.echange = None;
        self.gardes.retain(|g| Some(g.numero) != e.depuis);
        self.gardes.push(Gardee {
            numero: e.garde,
            volumes: e.mouvements.iter().map(|m| m.volume.clone()).collect(),
        });
    }

    /// Retire et rend les gardes finies à cette heure.
    fn perimees(&mut self, maintenant: SystemTime) -> Vec<Gardee> {
        let limite = secondes(maintenant).saturating_sub(GARDE.as_secs());
        let (finies, reste) = self.gardes.drain(..).partition(|g| g.numero <= limite);
        self.gardes = reste;
        finies
    }
}

/// Efface les volumes gardés depuis plus de 7 jours, sauf ceux des services
/// `occupes`.
pub async fn balayer(
    state: &StateNode,
    racine: &Path,
    ici: u64,
    maintenant: SystemTime,
    occupes: impl Fn(&str) -> bool,
) {
    for (nom, mut r) in notes(state, ici) {
        if r.echange.is_some() || occupes(&nom) {
            continue;
        }
        let finies = r.perimees(maintenant);
        if finies.is_empty() {
            continue;
        }
        // D'abord l'état : `--annuler` ne doit pas proposer un volume effacé.
        if let Err(e) = r.ecrire(state, &nom).await {
            ruche_journal::warn!("{nom} : {e}");
            continue;
        }
        for g in finies {
            match jeter(racine, &Lieux::new(racine, &nom).garde(g.numero)) {
                Ok(()) => {
                    ruche_journal::info!("{nom} : volume d'avant la restauration effacé (7 jours)");
                }
                Err(e) => ruche_journal::warn!("{nom} : volume gardé non effacé : {e}"),
            }
        }
    }
}

/// `projet/service`.
pub fn nom(k: &ObjectKey) -> String {
    debug_assert_eq!(k.kind, Kind::Service);
    format!("{}/{}", k.namespace, k.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyring::tests::Env;

    fn poser(d: &Path, texte: &str) {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("quoi"), texte).unwrap();
    }

    fn lu(d: &Path) -> Option<String> {
        std::fs::read_to_string(d.join("quoi")).ok()
    }

    /// Deux volumes en place, deux neufs, et l'échange prévu.
    fn prets(racine: &Path) -> (Lieux, Echange) {
        let l = Lieux::new(racine, "m/base");
        for v in ["a", "b"] {
            poser(&racine.join("m_base").join(v), "ancien");
            poser(&l.neuf().join(v), "neuf");
        }
        let e = l.prevoir(&["a".into(), "b".into()], None, 5).unwrap();
        (l, e)
    }

    /// Le démon meurt après chacune des étapes : au redémarrage, le service a ses
    /// deux volumes, tous deux d'avant ou tous deux d'après.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cut_at_any_step_ends_on_whole_volumes() {
        let env = Env::new().await;
        for etapes in 0..=4 {
            let d = tempfile::tempdir().unwrap();
            let (l, mut e) = prets(d.path());
            if etapes == 4 {
                l.echanger(&e).unwrap();
                e.phase = Phase::Essai;
            } else {
                // 1 : le premier est au milieu de son échange ; 2 : il est fini ;
                // 3 : le second est au milieu du sien.
                let [_, neuf, garde] = l.trois(&e, &e.mouvements[0]);
                if etapes == 1 {
                    std::fs::create_dir_all(garde.parent().unwrap()).unwrap();
                    std::fs::rename(neuf, garde).unwrap();
                } else if etapes >= 2 {
                    let [a, n, g] = l.trois(&e, &e.mouvements[0]);
                    volume::echanger(&a, &n, &g).unwrap();
                }
                if etapes == 3 {
                    let [_, n, g] = l.trois(&e, &e.mouvements[1]);
                    std::fs::rename(n, g).unwrap();
                }
            }
            let r = Reprise {
                machine: 1,
                echange: Some(e),
                gardes: vec![],
            };
            r.ecrire(&env.state, "m/base").await.unwrap();
            // Deux fois : la première a pu ne pas s'enregistrer.
            for _ in 0..2 {
                reprendre(&env.state, d.path(), 1).await;
                let voulu = if etapes == 4 { "neuf" } else { "ancien" };
                for v in ["a", "b"] {
                    let en_place = lu(&d.path().join("m_base").join(v));
                    assert_eq!(en_place.as_deref(), Some(voulu), "étape {etapes}, {v}");
                }
                assert!(!Lieux::neufs(d.path()).exists());
            }
            let r = Reprise::lire(&env.state.read(), "m/base", 1).unwrap();
            assert_eq!(r.echange, None);
            assert_eq!(r.gardes.len(), usize::from(etapes == 4));
            if etapes == 4 {
                assert_eq!(lu(&l.garde(5).join("a")).as_deref(), Some("ancien"));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn old_volume_is_removed_after_7_days() {
        let env = Env::new().await;
        let d = tempfile::tempdir().unwrap();
        let l = Lieux::new(d.path(), "m/base");
        let mut r = Reprise {
            machine: 1,
            ..Reprise::default()
        };
        for n in [1_000_000, 1_000_100] {
            poser(&l.garde(n).join("a"), "ancien");
            r.gardes.push(Gardee {
                numero: n,
                volumes: vec!["a".into()],
            });
        }
        r.ecrire(&env.state, "m/base").await.unwrap();
        let a = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + s);
        let gardes = || {
            let r = Reprise::lire(&env.state.read(), "m/base", 1).unwrap();
            r.gardes.iter().map(|g| g.numero).collect::<Vec<_>>()
        };
        let jour = 24 * 3600;
        balayer(&env.state, d.path(), 1, a(7 * jour - 1), |_| false).await;
        assert_eq!(gardes(), [1_000_000, 1_000_100]);
        balayer(&env.state, d.path(), 1, a(7 * jour), |_| true).await;
        assert_eq!(gardes().len(), 2, "une restauration est en cours");
        balayer(&env.state, d.path(), 1, a(7 * jour), |_| false).await;
        assert_eq!(gardes(), [1_000_100]);
        assert!(!l.garde(1_000_000).exists() && l.garde(1_000_100).exists());
        balayer(&env.state, d.path(), 1, a(8 * jour), |_| false).await;
        assert!(gardes().is_empty() && !l.garde(1_000_100).exists());
    }

    /// Un état repris sur une autre machine : ses volumes ne sont pas ici.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn notes_of_another_machine_change_nothing() {
        let env = Env::new().await;
        let d = tempfile::tempdir().unwrap();
        let (l, e) = prets(d.path());
        l.echanger(&e).unwrap();
        let r = Reprise {
            machine: 2,
            echange: Some(e),
            gardes: vec![],
        };
        r.ecrire(&env.state, "m/base").await.unwrap();
        reprendre(&env.state, d.path(), 1).await;
        assert_eq!(lu(&d.path().join("m_base/a")).as_deref(), Some("neuf"));
    }
}
