//! Ce que la copie demande à la machine : volumes, exports, arrêts.

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use ruche_config::ServiceSpec;
use ruche_core::{Name, NamespacePath};
use ruche_runtime::volume;
use ruche_state::Local;

use super::Echec;
use crate::alloc::Alloc;
use crate::driver::{RuntimeDriver, VOLUME_LABEL};
use crate::keyring::Keyring;
use crate::operate::NodeOperator;
use crate::pauses::Pause;

/// Temps laissé à un service pour s'arrêter avant sa copie.
const ARRET: Duration = Duration::from_secs(60);

/// Volumes d'un service, prêts à lire.
#[derive(Debug, Default)]
pub struct Volumes {
    /// Nom et dossier de ceux qui existent.
    pub dossiers: Vec<(String, PathBuf)>,
    /// Début de la plage d'uid du projet.
    pub base_uid: u32,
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
    /// Vrai si une instance du service tourne, prête ou non.
    fn en_marche(&self, ns: &NamespacePath, service: &Name) -> bool;
    /// Lance un export dans une instance, sa sortie vers `sortie`.
    fn exporter(&self, id: &str, commande: &[String], sortie: OwnedFd) -> Result<Export, String>;
    /// Arrête le service jusqu'à ce que la garde soit rendue.
    fn arreter<'a>(&'a self, s: &'a ServiceSpec) -> BoxFuture<'a, Result<Garde, Echec>>;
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
        c.is_some_and(|(d, _)| !d.running(ns, service).is_empty())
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
                        "le service ne s'est pas arrêté en {} s, il n'a pas été copié",
                        ARRET.as_secs()
                    ),
                )),
            }
        })
    }
}
