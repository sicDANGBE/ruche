//! Ce que les copies et les restaurations demandent à la machine : volumes,
//! exports, arrêts, volumes neufs et instance à part.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_config::{ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath};
use ruche_runtime::spec::UidRange;
use ruche_runtime::{quota, volume};
use ruche_state::{Local, VolumeKey};

use super::Echec;
use super::banc::{Banc, Bancs, Releve};
use crate::alloc::Alloc;
use crate::driver::{RuntimeDriver, VOLUME_LABEL};
use crate::keyring::Keyring;
use crate::operate::NodeOperator;
use crate::pauses::Pause;

/// Temps laissé à un service pour s'arrêter avant sa copie, ou l'échange de ses
/// volumes.
const ARRET: Duration = Duration::from_secs(60);

/// Volumes d'un service, prêts à lire.
#[derive(Debug, Default)]
pub struct Volumes {
    /// Nom et dossier de ceux qui existent.
    pub dossiers: Vec<(String, PathBuf)>,
    /// Début de la plage d'uid du projet.
    pub base_uid: u32,
}

/// Un volume, et le dossier d'à côté d'où la suite d'une restauration le remplit.
#[derive(Debug, Clone)]
pub struct Atelier {
    /// Volume, qui existe.
    pub volume: PathBuf,
    /// Dossier d'à côté.
    pub atelier: PathBuf,
}

/// Fin d'un export : son code, et la fin de sa sortie d'erreur. L'abandonner
/// tue la commande.
pub type Export = BoxFuture<'static, Result<(i32, String), String>>;

/// Tenue tant que le service doit rester arrêté.
pub type Garde = Box<dyn std::fmt::Debug + Send>;

/// La machine, vue par la copie.
pub trait Hote: Send + Sync {
    /// Ouvre les volumes nommés d'un service, même arrêté.
    fn volumes<'a>(
        &'a self,
        s: &'a ServiceSpec,
        noms: Vec<String>,
    ) -> BoxFuture<'a, Result<Volumes, Echec>>;
    /// Une instance prête du service.
    fn prete(&self, ns: &NamespacePath, service: &Name) -> Option<String>;
    /// Vrai si une instance du service tourne, prête ou non, ou l'un de ses
    /// conteneurs ajoutés.
    fn en_marche(&self, ns: &NamespacePath, service: &Name) -> bool;
    /// Lance un export dans une instance, sa sortie vers `sortie`.
    fn exporter(&self, id: &str, commande: &[String], sortie: OwnedFd) -> Result<Export, String>;
    /// Arrête le service jusqu'à ce que la garde soit rendue.
    fn arreter<'a>(&'a self, s: &'a ServiceSpec) -> BoxFuture<'a, Result<Garde, Echec>>;

    /// Dossier des volumes.
    fn racine(&self) -> PathBuf;
    /// Vrai si les services tournent ici : faux avec `--sans-conteneurs`.
    fn lance(&self) -> bool;
    /// Instances du service qui tournent, prêtes ou non.
    fn instances(&self, ns: &NamespacePath, service: &Name) -> Vec<String>;
    /// Tient le service arrêté tant que ses volumes ne sont pas les bons, avec la
    /// raison à montrer ; `None` le laisse repartir.
    fn bloquer(&self, s: &ObjectKey, raison: Option<String>);
    /// Crée ces volumes, vides, avec leur clé et leur taille, dans `vers`.
    fn neufs<'a>(
        &'a self,
        s: &'a ServiceSpec,
        noms: Vec<String>,
        vers: &'a Path,
    ) -> BoxFuture<'a, Result<Volumes, Echec>>;
    /// Ouvre, à côté de chacun de ces volumes, le dossier d'où la suite d'une
    /// restauration y met ses fichiers : même clé, et compté dans la même taille. Créés
    /// s'ils n'y sont pas. Rend le début de la plage d'uid du projet.
    fn ateliers<'a>(
        &'a self,
        s: &'a ServiceSpec,
        volumes: Vec<Atelier>,
    ) -> BoxFuture<'a, Result<u32, Echec>>;
    /// Place libre pour les volumes, en octets.
    fn libre(&self) -> Result<u64, Echec>;
    /// Place libre pour les volumes, et taille de leur disque, en octets ; `None` si on ne le
    /// sait pas.
    fn disque(&self) -> Option<(u64, u64)>;
    /// Mémoire encore disponible, et toute celle de la machine, en octets ; `None` si on ne
    /// le sait pas.
    fn memoire(&self) -> Option<(u64, u64)>;
    /// Place que ces volumes du service occupent.
    fn occupe<'a>(&'a self, s: &'a ServiceSpec, noms: Vec<String>) -> BoxFuture<'a, u64>;
    /// Augmente l'époque de ces volumes : une instance d'avant n'y écrit plus.
    fn epoque(&self, s: &ServiceSpec, noms: &[String]) -> Result<(), Echec>;
    /// Lance le service à part, sans réseau, sur ces volumes, et attend qu'il
    /// soit prêt. `essai` : il laisse le disque aux services.
    fn a_part<'a>(
        &'a self,
        s: &'a ServiceSpec,
        volumes: Volumes,
        essai: bool,
    ) -> BoxFuture<'a, Result<Box<dyn Banc>, Echec>>;
    /// Lance ces services d'un même projet à part, chacun sur ses volumes : ils se joignent
    /// par leurs noms, et rien d'autre. Attend qu'ils soient prêts, puis efface tout.
    fn ensemble<'a>(
        &'a self,
        projet: &'a NamespacePath,
        services: Vec<(ServiceSpec, Volumes)>,
    ) -> BoxFuture<'a, Result<Vec<Releve>, Echec>>;
}

/// Cette machine.
#[derive(Debug)]
pub struct Machine {
    /// Dossier des volumes.
    pub volumes: PathBuf,
    /// Clés des volumes.
    pub keyring: Arc<Keyring>,
    /// Attributions des plages d'uid.
    pub local: Arc<Local>,
    /// Conteneurs ; absents avec `--sans-conteneurs`.
    pub conteneurs: Option<(RuntimeDriver, Arc<NodeOperator>)>,
    /// Où lancer un service à part.
    pub bancs: Bancs,
}

impl Machine {
    /// Plage d'uid du projet, enregistrée si elle est neuve.
    async fn plage(&self, ns: &NamespacePath) -> Result<UidRange, String> {
        if let Some((driver, _)) = &self.conteneurs {
            return driver.project_range(ns).await;
        }
        let mut alloc = Alloc::load(&self.local).map_err(|e| e.to_string())?;
        let avant = alloc.clone();
        let plage = alloc.uid_range(ns);
        if alloc != avant {
            alloc.save(&self.local).map_err(|e| e.to_string())?;
        }
        Ok(plage)
    }
}

/// Octets sur le disque de ce que contient un dossier.
fn poids(dossier: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut reste = vec![dossier.to_owned()];
    while let Some(d) = reste.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            total += m.blocks() * 512;
            if m.is_dir() {
                reste.push(e.path());
            }
        }
    }
    total
}

impl Hote for Machine {
    fn volumes<'a>(
        &'a self,
        s: &'a ServiceSpec,
        noms: Vec<String>,
    ) -> BoxFuture<'a, Result<Volumes, Echec>> {
        Box::pin(async move {
            let rate = |e: String| Echec::new("R1723", format!("volumes illisibles : {e}"));
            let cle = self.keyring.volume_key(&s.namespace, VOLUME_LABEL);
            let cle = cle.await;
            let cle = cle.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
            // La plage est enregistrée avant la création d'un volume : sans elle,
            // il n'y en a aucun.
            let alloc = Alloc::load(&self.local).map_err(|e| rate(e.to_string()))?;
            let base_uid = alloc.clone().uid_range(&s.namespace).start;
            let (racine, qui) = (self.volumes.clone(), format!("{}/{}", s.namespace, s.name));
            let ouvrir = tokio::task::spawn_blocking(move || {
                let dossiers: Vec<_> = noms
                    .into_iter()
                    .map(|n| (volume::volume_dir(&racine, &qui, &n), n))
                    .filter(|(p, _)| p.is_dir())
                    .map(|(p, n)| (n, p))
                    .collect();
                if !dossiers.is_empty() {
                    volume::add_key(&racine, &cle).map_err(|e| e.to_string())?;
                }
                Ok(dossiers)
            });
            let ouverts = ouvrir.await.map_err(|e| rate(e.to_string()))?;
            Ok(Volumes {
                dossiers: ouverts.map_err(rate)?,
                base_uid,
            })
        })
    }

    fn prete(&self, ns: &NamespacePath, service: &Name) -> Option<String> {
        use ruche_api::Operator;
        let (_, operator) = self.conteneurs.as_ref()?;
        operator.ready(ns, service).into_iter().next()
    }

    fn en_marche(&self, ns: &NamespacePath, service: &Name) -> bool {
        let c = self.conteneurs.as_ref();
        c.is_some_and(|(d, _)| d.occupe(ns, service))
    }

    fn exporter(&self, id: &str, commande: &[String], sortie: OwnedFd) -> Result<Export, String> {
        let (driver, _) = self.conteneurs.as_ref().ok_or("aucun conteneur ici")?;
        let export = driver.exporter(id, commande, sortie)?;
        Ok(Box::pin(async move {
            export.fin().await.map_err(|e| e.to_string())
        }))
    }

    fn arreter<'a>(&'a self, s: &'a ServiceSpec) -> BoxFuture<'a, Result<Garde, Echec>> {
        Box::pin(async move {
            let Some((_, operator)) = &self.conteneurs else {
                return Ok(Box::new(()) as Garde);
            };
            let attendre = async {
                let pauses = operator.pauses.clone();
                let pause: Pause = pauses.demander(&s.namespace, &s.name).await;
                while self.en_marche(&s.namespace, &s.name) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                pause
            };
            match tokio::time::timeout(ARRET, attendre).await {
                Ok(p) => Ok(Box::new(p) as Garde),
                Err(_) => Err(Echec::new(
                    "R1723",
                    format!(
                        "le service ne s'est pas arrêté en {} s, rien n'a été fait",
                        ARRET.as_secs()
                    ),
                )),
            }
        })
    }

    fn racine(&self) -> PathBuf {
        self.volumes.clone()
    }

    fn lance(&self) -> bool {
        self.conteneurs.is_some()
    }

    fn instances(&self, ns: &NamespacePath, service: &Name) -> Vec<String> {
        let c = self.conteneurs.as_ref();
        let tournent = c.map(|(d, _)| d.running(ns, service));
        let ids = tournent.into_iter().flatten().map(|r| r.id);
        ids.collect()
    }

    fn bloquer(&self, s: &ObjectKey, raison: Option<String>) {
        if let Some((_, operator)) = &self.conteneurs {
            operator.pauses.bloquer(&s.namespace, &s.name, raison);
        }
    }

    fn neufs<'a>(
        &'a self,
        s: &'a ServiceSpec,
        noms: Vec<String>,
        vers: &'a Path,
    ) -> BoxFuture<'a, Result<Volumes, Echec>> {
        Box::pin(async move {
            let rate = |e: String| Echec::new("R1728", format!("volume neuf : {e}"));
            let cle = self.keyring.volume_key(&s.namespace, VOLUME_LABEL).await;
            let cle = cle.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
            let plage = self.plage(&s.namespace).await.map_err(rate)?;
            let (racine, vers) = (self.volumes.clone(), vers.to_owned());
            let voulus: Vec<_> = noms
                .into_iter()
                .map(|n| {
                    let v = s.volumes.iter().find(|(k, _)| k.as_str() == n);
                    let taille = v.and_then(|(_, v)| v.size).map(|t| t.0);
                    (n, taille)
                })
                .collect();
            let creer = tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&racine).map_err(|e| e.to_string())?;
                let id = volume::add_key(&racine, &cle).map_err(|e| e.to_string())?;
                let quotas = quota::enable(&racine).is_ok();
                let (parent, essai) = (vers.parent(), vers.file_name());
                let (Some(parent), Some(essai)) = (parent, essai.and_then(|e| e.to_str())) else {
                    return Err("dossier impossible".to_owned());
                };
                let mut dossiers = vec![];
                for (n, taille) in voulus {
                    let d = volume::ensure_volume(parent, essai, &n, &id, plage);
                    let d = d.map_err(|e| e.to_string())?;
                    if quotas {
                        quota::prepare_remise(&d, taille).map_err(|e| e.to_string())?;
                    }
                    dossiers.push((n, d));
                }
                Ok(dossiers)
            });
            let dossiers = creer.await.map_err(|e| rate(e.to_string()))?;
            Ok(Volumes {
                dossiers: dossiers.map_err(rate)?,
                base_uid: plage.start,
            })
        })
    }

    fn ateliers<'a>(
        &'a self,
        s: &'a ServiceSpec,
        volumes: Vec<Atelier>,
    ) -> BoxFuture<'a, Result<u32, Echec>> {
        Box::pin(async move {
            let rate = |e: String| Echec::new("R1728", format!("suite d'une restauration : {e}"));
            let cle = self.keyring.volume_key(&s.namespace, VOLUME_LABEL).await;
            let cle = cle.map_err(|_| Echec::new("R1400", "Ruche est verrouillé"))?;
            let plage = self.plage(&s.namespace).await.map_err(rate)?;
            let racine = self.volumes.clone();
            let ouvrir = tokio::task::spawn_blocking(move || {
                let id = volume::add_key(&racine, &cle).map_err(|e| e.to_string())?;
                let quotas = quota::enable(&racine).is_ok();
                for a in volumes {
                    let (parent, nom) = (a.atelier.parent(), a.atelier.file_name());
                    let grand = parent.and_then(Path::parent);
                    let dossier = parent.and_then(Path::file_name).and_then(|d| d.to_str());
                    let nom = nom.and_then(|n| n.to_str());
                    let (Some(grand), Some(dossier), Some(nom)) = (grand, dossier, nom) else {
                        return Err("dossier impossible".to_owned());
                    };
                    volume::ensure_volume(grand, dossier, nom, &id, plage)
                        .map_err(|e| e.to_string())?;
                    if quotas {
                        quota::joindre(&a.volume, &a.atelier).map_err(|e| e.to_string())?;
                    }
                }
                Ok(())
            });
            ouvrir
                .await
                .map_err(|e| rate(e.to_string()))?
                .map_err(rate)?;
            Ok(plage.start)
        })
    }

    fn libre(&self) -> Result<u64, Echec> {
        let inconnue = |e| Echec::new("R1728", format!("place libre inconnue : {e}"));
        // Absent tant que cette machine n'a lancé aucun service.
        std::fs::create_dir_all(&self.volumes).map_err(inconnue)?;
        let s = rustix::fs::statvfs(&self.volumes).map_err(|e| inconnue(e.into()))?;
        Ok(s.f_bavail * s.f_frsize)
    }

    fn disque(&self) -> Option<(u64, u64)> {
        let s = rustix::fs::statvfs(&self.volumes).ok()?;
        Some((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
    }

    fn memoire(&self) -> Option<(u64, u64)> {
        let lu = std::fs::read_to_string("/proc/meminfo").ok()?;
        let de = |n| crate::debug::meminfo(&lu, n);
        Some((de("MemAvailable")?, de("MemTotal")?))
    }

    fn occupe<'a>(&'a self, s: &'a ServiceSpec, noms: Vec<String>) -> BoxFuture<'a, u64> {
        let (racine, qui) = (self.volumes.clone(), format!("{}/{}", s.namespace, s.name));
        Box::pin(async move {
            let compter = tokio::task::spawn_blocking(move || {
                let dossiers = noms.iter().map(|n| volume::volume_dir(&racine, &qui, n));
                let place = |d: PathBuf| match quota::usage(&d) {
                    Ok(Some(u)) => u.used,
                    _ => poids(&d),
                };
                dossiers.map(place).sum()
            });
            compter.await.unwrap_or_default()
        })
    }

    fn epoque(&self, s: &ServiceSpec, noms: &[String]) -> Result<(), Echec> {
        let qui = format!("{}/{}", s.namespace, s.name);
        for (nom, _) in s
            .volumes
            .iter()
            .filter(|(n, _)| noms.contains(&n.to_string()))
        {
            let cle = VolumeKey {
                namespace: s.namespace.clone(),
                service: s.name.clone(),
                volume: nom.clone(),
            };
            let rate = |e: String| Echec::new("R1728", format!("époque du volume `{nom}` : {e}"));
            let e = ruche_reconcile::fencing::acquire(&self.local, &cle, true);
            let e = e.map_err(|e| rate(e.to_string()))?;
            let dossier = volume::volume_dir(&self.volumes, &qui, nom.as_str());
            if dossier.parent().is_some_and(Path::is_dir) {
                volume::write_fence(&dossier, e).map_err(|e| rate(e.to_string()))?;
            }
        }
        Ok(())
    }

    fn a_part<'a>(
        &'a self,
        s: &'a ServiceSpec,
        volumes: Volumes,
        essai: bool,
    ) -> BoxFuture<'a, Result<Box<dyn Banc>, Echec>> {
        Box::pin(async move {
            let Some((driver, _)) = &self.conteneurs else {
                return Err(Echec::new(
                    "R1729",
                    "cette base se recharge dans une instance à part, et ce démon ne lance aucun conteneur",
                ));
            };
            let plage = self.plage(&s.namespace).await;
            let plage = plage.map_err(|e| Echec::new("R1728", e))?;
            let base = self
                .bancs
                .lancer(driver, s, volumes.dossiers, plage, essai)
                .await?;
            Ok(Box::new(base) as Box<dyn Banc>)
        })
    }

    fn ensemble<'a>(
        &'a self,
        projet: &'a NamespacePath,
        services: Vec<(ServiceSpec, Volumes)>,
    ) -> BoxFuture<'a, Result<Vec<Releve>, Echec>> {
        Box::pin(async move {
            let Some((driver, _)) = &self.conteneurs else {
                return Err(Echec::new("R1729", "ce démon ne lance aucun conteneur"));
            };
            let plage = self.plage(projet).await;
            let plage = plage.map_err(|e| Echec::new("R1728", e))?;
            let services = services.into_iter().map(|(s, v)| (s, v.dossiers));
            let services = services.collect();
            self.bancs.ensemble(driver, projet, services, plage).await
        })
    }
}
