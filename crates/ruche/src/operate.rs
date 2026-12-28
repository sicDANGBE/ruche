//! Exploitation vue du nœud : état des services, journaux, relances.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ruche_api::{Live, LogFile, OpenError, Operator, ServiceView};
use ruche_config::ServiceSpec;
use ruche_core::{Name, NamespacePath};
use ruche_debug::trame::Trame;
use ruche_reconcile::{InstanceState, ServiceStatus};
use ruche_runtime::{Input, Program};
use tokio::sync::{mpsc, watch};

use crate::driver::RuntimeDriver;
use crate::edge::Certificats;

/// Partagé entre l'API et la boucle de réconciliation.
#[derive(Debug)]
pub struct NodeOperator {
    driver: RuntimeDriver,
    status: Mutex<BTreeMap<String, ServiceStatus>>,
    restarts: Mutex<BTreeSet<(NamespacePath, Name)>>,
    /// Avertissements sur les volumes, par service.
    volumes: Mutex<BTreeMap<String, Vec<String>>>,
    loads: Loads,
    certificats: Certificats,
    pauses: Mutex<Pauses>,
    /// Services tenus arrêtés à la fin du dernier tour de la boucle.
    tenus: watch::Sender<Arrets>,
}

/// Services tenus arrêtés le temps de leur copie. En mémoire seulement : si
/// Ruche plante, ils repartent avec lui.
type Pauses = BTreeMap<(NamespacePath, Name), usize>;
/// Services, par projet et nom.
pub type Arrets = BTreeSet<(NamespacePath, Name)>;

/// Tient un service arrêté ; la rendre le relance.
#[derive(Debug)]
pub struct Pause {
    operator: Arc<NodeOperator>,
    service: (NamespacePath, Name),
}

impl Drop for Pause {
    fn drop(&mut self) {
        let mut p = self.operator.pauses_mut();
        if let Some(n) = p.get_mut(&self.service) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.service);
            }
        }
    }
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
    pub fn new(driver: RuntimeDriver, certificats: Certificats) -> Self {
        NodeOperator {
            driver,
            status: Mutex::default(),
            restarts: Mutex::default(),
            volumes: Mutex::default(),
            loads: Loads::default(),
            certificats,
            pauses: Mutex::default(),
            tenus: watch::Sender::default(),
        }
    }

    fn pauses_mut(&self) -> std::sync::MutexGuard<'_, Pauses> {
        self.pauses.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Demande l'arrêt d'un service, et attend que la boucle s'en charge : après,
    /// elle ne lui crée plus d'instance.
    pub async fn pause(self: Arc<Self>, ns: &NamespacePath, service: &Name) -> Pause {
        let service = (ns.clone(), service.clone());
        *self.pauses_mut().entry(service.clone()).or_default() += 1;
        let mut tenus = self.tenus.subscribe();
        let pause = Pause {
            operator: self,
            service,
        };
        // L'émetteur vit autant que `pause`.
        let _ = tenus.wait_for(|t| t.contains(&pause.service)).await;
        pause
    }

    /// Services à tenir arrêtés à ce tour.
    pub fn pauses(&self) -> Arrets {
        self.pauses_mut().keys().cloned().collect()
    }

    /// Un tour vient de finir en tenant ceux-ci arrêtés.
    pub fn tenir(&self, tenus: Arrets) {
        self.tenus.send_replace(tenus);
    }

    /// Publie l'état des services.
    pub fn publish(&self, status: BTreeMap<String, ServiceStatus>) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = status;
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
        InstanceState::Unhealthy => "malsaine",
        InstanceState::Stopping => "arrêt en cours",
        InstanceState::Stopped => "arrêtée",
        InstanceState::Unknown => "inconnu",
    }
}

impl Operator for NodeOperator {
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

    fn ready(&self, ns: &NamespacePath, service: &Name) -> Vec<String> {
        let status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = status.get(&format!("{ns}/{service}"));
        s.map(|s| s.ready.clone()).unwrap_or_default()
    }

    fn memory(&self) -> Option<u64> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        crate::debug::meminfo(&text, "MemTotal")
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
