//! Exploitation vue du nœud : état des services, journaux, relances.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::future::BoxFuture;
use ruche_api::{
    Historique, Live, LogFile, MesureMachine, MesureService, NoeudError, OpenError, Operator,
    ServiceView,
};
use ruche_config::ServiceSpec;
use ruche_core::{EtatTache, Name, NamespacePath};
use ruche_debug::trame::Trame;
use ruche_reconcile::{InstanceState, ServiceStatus};
use ruche_runtime::{Input, Program};
use ruche_state::VolumeKey;
use ruche_state::restes::nom;
use tokio::sync::{mpsc, watch};

use crate::driver::RuntimeDriver;
use crate::edge::Certificats;
use crate::mesures::{self, Memoire};
use crate::pauses::Pauses;

/// Partagé entre l'API et la boucle de réconciliation.
#[derive(Debug)]
pub struct NodeOperator {
    entree: Option<watch::Receiver<bool>>,
    driver: RuntimeDriver,
    status: Mutex<BTreeMap<String, ServiceStatus>>,
    restarts: Mutex<BTreeSet<(NamespacePath, Name)>>,
    taches: Mutex<BTreeMap<String, EtatTache>>,
    /// Tâches à lancer tout de suite.
    lancements: Mutex<BTreeSet<(NamespacePath, Name)>>,
    /// Avertissements sur les volumes, par service.
    volumes: Mutex<BTreeMap<String, Vec<String>>>,
    /// Volumes de ce disque que l'état ignore, et leur place.
    restes: Mutex<BTreeMap<String, u64>>,
    loads: Loads,
    certificats: Certificats,
    /// Services tenus arrêtés le temps de leur copie.
    pub pauses: Arc<Pauses>,
    mesures: Mutex<Memoire>,
}

/// Instances qui reçoivent des données.
type Loads = Arc<Mutex<BTreeSet<String>>>;

/// Place d'un chargement, rendue à la fin.
struct Busy(Loads, String);

impl Busy {
    fn take(loads: &Loads, instance: &str) -> Option<Busy> {
        let mut l = loads.lock().unwrap_or_else(|e| e.into_inner());
        l.insert(instance.to_owned())
            .then(|| Busy(loads.clone(), instance.to_owned()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut l = self.0.lock().unwrap_or_else(|e| e.into_inner());
        l.remove(&self.1);
    }
}

impl NodeOperator {
    /// Sans état connu : la boucle le publie à son premier tour.
    /// `entree` : contact avec l'entrée à part, s'il y en a une.
    pub fn new(
        driver: RuntimeDriver,
        certificats: Certificats,
        entree: Option<watch::Receiver<bool>>,
    ) -> Self {
        NodeOperator {
            driver,
            entree,
            status: Mutex::default(),
            restarts: Mutex::default(),
            taches: Mutex::default(),
            lancements: Mutex::default(),
            volumes: Mutex::default(),
            restes: Mutex::default(),
            loads: Loads::default(),
            certificats,
            pauses: Arc::default(),
            mesures: Mutex::default(),
        }
    }

    /// Publie l'état des services.
    pub fn publish(&self, status: BTreeMap<String, ServiceStatus>) {
        let mut m = self.mesures.lock().unwrap_or_else(|e| e.into_inner());
        for (k, s) in &status {
            m.echecs(k, s.echecs, Instant::now());
        }
        drop(m);
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// Publie l'état des tâches.
    pub fn publier_taches(&self, etats: BTreeMap<String, EtatTache>) {
        *self.taches.lock().unwrap_or_else(|e| e.into_inner()) = etats;
    }

    /// Tâches à lancer, demandées depuis le dernier tour.
    pub fn take_lancements(&self) -> BTreeSet<(NamespacePath, Name)> {
        std::mem::take(&mut *self.lancements.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Regarde la place des volumes ; renvoie les avertissements nouveaux.
    pub fn check_volumes(&self, specs: &[ServiceSpec]) -> Vec<String> {
        let now: BTreeMap<String, Vec<String>> = specs
            .iter()
            .map(|s| {
                let key = format!("{}/{}", s.namespace, s.name);
                (key, self.driver.volume_warnings(s))
            })
            .collect();
        let mut old = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        // « 9 Gio » puis « 9,1 Gio » : le même avertissement.
        let shape = |w: &String| w.replace(|c: char| c.is_ascii_digit() || c == ',', "");
        let known = |k: &String, w: &String| {
            let before = old.get(k).into_iter().flatten();
            before.map(shape).any(|b| b == shape(w))
        };
        let new = now
            .iter()
            .flat_map(|(k, ws)| ws.iter().map(move |w| (k, w)))
            .filter(|(k, w)| !known(k, w))
            .map(|(k, w)| format!("{k} : {w}"))
            .collect();
        *old = now;
        new
    }

    fn instances(&self, cle: &str) -> Vec<String> {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = status.get(cle);
        s.map(|s| s.instances.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Un point de plus dans la mémoire des mesures.
    pub fn retenir(&self) {
        let noms: Vec<String> = {
            let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
            status.keys().cloned().collect()
        };
        let releve = noms
            .into_iter()
            .map(|k| {
                let ids = self.instances(&k).into_iter();
                let vues = ids.filter_map(|id| Some((self.driver.mesure(&id)?, id)));
                let vues = vues.map(|(m, id)| (id, m)).collect();
                (k, vues)
            })
            .collect();
        let machine = mesures::machine();
        let mut m = self.mesures.lock().unwrap_or_else(|e| e.into_inner());
        m.retenir(releve, &machine, Instant::now());
    }

    /// Retient les volumes trouvés que l'état ignore, pour le dire au maître.
    pub fn noter_restes(&self, trouves: &BTreeMap<VolumeKey, u64>) {
        let dits = trouves.iter().map(|(v, n)| (nom(v), *n));
        *self.restes.lock().unwrap_or_else(|e| e.into_inner()) = dits.collect();
    }

    /// Dossier des volumes.
    pub fn racine_volumes(&self) -> &Path {
        self.driver.racine_volumes()
    }

    /// Relances demandées depuis le dernier tour.
    pub fn take_restarts(&self) -> BTreeSet<(NamespacePath, Name)> {
        std::mem::take(&mut *self.restarts.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn word(s: InstanceState) -> &'static str {
    match s {
        InstanceState::Creating => "création",
        InstanceState::Starting => "démarrage",
        InstanceState::Ready => "prête",
        InstanceState::Cut => "ne répond plus",
        InstanceState::Unhealthy => "malsaine",
        InstanceState::Stopping => "arrêt en cours",
        InstanceState::Stopped => "arrêtée",
        InstanceState::Unknown => "inconnu",
    }
}

impl Operator for NodeOperator {
    fn entree(&self) -> Option<bool> {
        self.entree.as_ref().map(|r| *r.borrow())
    }

    fn services(&self) -> Option<BTreeMap<String, ServiceView>> {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let volumes = self.volumes.lock().unwrap_or_else(|e| e.into_inner());
        let view = |k: &String, s: &ServiceStatus| ServiceView {
            instances: s
                .instances
                .iter()
                .map(|(id, s)| (id.clone(), word(*s).to_owned()))
                .collect(),
            ready: s.ready.len(),
            message: s.message.clone(),
            warnings: volumes.get(k).cloned().unwrap_or_default(),
        };
        Some(
            status
                .iter()
                .map(|(k, s)| (k.clone(), view(k, s)))
                .collect(),
        )
    }

    fn certificats(&self) -> Vec<ruche_api::Certificat> {
        self.certificats.lister()
    }

    fn alertes(&self) -> Option<Arc<dyn ruche_api::Alertes>> {
        let a = crate::sante::alerte::ici()?;
        Some(a)
    }

    fn machine(&self) -> Option<MesureMachine> {
        Some(MesureMachine {
            disque: self.driver.disque(),
            soucis: crate::sante::ronde::soucis(),
            ..mesures::machine()
        })
    }

    fn mesures(&self, s: &ServiceSpec) -> MesureService {
        let cle = format!("{}/{}", s.namespace, s.name);
        let ids = self.instances(&cle).into_iter();
        let instances = ids
            .filter_map(|id| Some((self.driver.mesure(&id)?, id)))
            .map(|(m, id)| (id, m))
            .collect();
        let m = self.mesures.lock().unwrap_or_else(|e| e.into_inner());
        MesureService {
            instances,
            relances: m.relances(&cle, Instant::now()),
            disque: self.driver.place(s),
        }
    }

    fn historique(&self, cle: &str) -> Option<Historique> {
        let m = self.mesures.lock().unwrap_or_else(|e| e.into_inner());
        m.historique(cle)
    }

    fn logs(&self, ns: &NamespacePath, service: &Name) -> Vec<LogFile> {
        self.driver.logs(ns, service)
    }

    fn previous_log(&self, ns: &NamespacePath, service: &Name) -> Option<LogFile> {
        self.driver.previous_log(ns, service)
    }

    fn restart(&self, ns: &NamespacePath, service: &Name) {
        let mut r = self.restarts.lock().unwrap_or_else(|e| e.into_inner());
        r.insert((ns.clone(), service.clone()));
    }

    fn taches(&self) -> BTreeMap<String, EtatTache> {
        let taches = self.taches.lock().unwrap_or_else(|e| e.into_inner());
        taches.clone()
    }

    fn lancer(&self, ns: &NamespacePath, tache: &Name) {
        let mut l = self.lancements.lock().unwrap_or_else(|e| e.into_inner());
        l.insert((ns.clone(), tache.clone()));
    }

    fn ready(&self, ns: &NamespacePath, service: &Name) -> Vec<String> {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = status.get(&format!("{ns}/{service}"));
        s.map(|s| s.ready.clone()).unwrap_or_default()
    }

    fn adresses(&self, ns: &NamespacePath, service: &Name) -> Vec<std::net::Ipv4Addr> {
        let pretes = self.ready(ns, service).into_iter();
        pretes.filter_map(|id| self.driver.addr(&id)).collect()
    }

    fn memory(&self) -> Option<u64> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        crate::debug::meminfo(&text, "MemTotal")
    }

    fn disque(&self) -> Option<u64> {
        let s = rustix::fs::statvfs(self.driver.racine_volumes()).ok()?;
        Some(s.f_blocks * s.f_frsize)
    }

    fn restes(&self) -> BTreeMap<String, u64> {
        self.restes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn places(&self) -> BTreeMap<String, u64> {
        crate::restes::places(self.driver.racine_volumes())
    }

    fn effacer<'a>(&'a self, v: &'a VolumeKey) -> BoxFuture<'a, Result<(), NoeudError>> {
        Box::pin(async move {
            self.driver.effacer(v).await?;
            // Le maître ne le rangera pas de nouveau.
            let mut restes = self.restes.lock().unwrap_or_else(|e| e.into_inner());
            restes.remove(&nom(v));
            Ok(())
        })
    }

    fn load(&self, instance: &str, command: &[String]) -> Result<Live, OpenError> {
        let busy = Busy::take(&self.loads, instance)
            .ok_or_else(|| OpenError(format!("{instance} reçoit déjà des données")))?;
        let (stdin, program) = self.driver.exec(instance, command).map_err(OpenError)?;
        let (input, rx) = mpsc::channel(4);
        let (tx, output) = mpsc::channel(4);
        tokio::spawn(async move {
            let _busy = busy;
            tokio::select! {
                () = serve(stdin, program, rx, &tx) => {}
                // Le poste est parti : détruire l'entrée tue la commande.
                () = tx.closed() => {}
            }
        });
        Ok(Live { input, output })
    }
}

/// Relaie l'entrée et la sortie d'une commande jusqu'à sa fin.
async fn serve(
    mut stdin: Input,
    mut program: Program,
    mut rx: mpsc::Receiver<Trame>,
    tx: &mpsc::Sender<Trame>,
) {
    let feed = async {
        while let Some(t) = rx.recv().await {
            // En échec, la commande est sortie : sa clôture arrive.
            let _ = match t {
                Trame::Donnees(d) => stdin.write(&d).await,
                Trame::Fin => stdin.close().await,
                _ => Ok(()),
            };
        }
        // `stdin` reste ouvert : le fermer tuerait la commande.
        std::future::pending::<()>().await
    };
    let follow = async {
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok(n @ 1..) = program.read(&mut buf).await {
            let _ = tx.send(Trame::Donnees(buf[..n].to_vec())).await;
        }
        let (raison, code) = match program.wait().await {
            Ok(code) => ("terminé".to_owned(), code),
            Err(e) => (e.to_string(), 1),
        };
        let _ = tx.send(Trame::Cloture { raison, code }).await;
    };
    tokio::select! {
        () = feed => {}
        () = follow => {}
    }
}
