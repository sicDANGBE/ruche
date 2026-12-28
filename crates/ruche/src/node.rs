//! Sous-systèmes du nœud : pare-feu, pilote de conteneurs, réconciliateur,
//! DNS des projets, proxy d'entrée et de sortie, certificats.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruche_config::{ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath, human};
use ruche_dns::{DnsServer, Zone};
use ruche_journal::Level;
use ruche_net::PortRange;
use ruche_net::nft::{Check, FirewallSpec, Guard};
use ruche_reconcile::{Fencer, InstanceState, Reconciler, ServiceStatus};
use ruche_reprise::Reserve;
use ruche_state::{Local, StateNode, VolumeKey};
use tokio::sync::watch;

use crate::cluster::Cluster;
use crate::daemon::ServerOptions;
use crate::debug::NodeDebugger;
use crate::driver::{Paths, RuntimeDriver};
use crate::edge::{Edge, Entree};
use crate::images::NodeImages;
use crate::keyring::{Keyring, SecretReader};
use crate::operate::NodeOperator;

/// Rythme de la boucle de réconciliation.
const TICK: Duration = Duration::from_secs(1);
// Une instance retirée du DNS ne s'arrête qu'une fois les réponses périmées.
const _: () = assert!(ruche_reconcile::DRAIN_PAUSE.as_secs() > ruche_dns::TTL as u64);
/// Temps laissé, à l'arrêt de Ruche, pour relancer un service arrêté le temps
/// de sa copie.
const RELANCE: Duration = Duration::from_secs(10);
/// Silence après avoir dit que le pare-feu a été remis.
const FIREWALL_QUIET: Duration = Duration::from_secs(60);
/// Une image qui ne sert plus reste encore ce temps-là.
const IMAGES_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);
/// Rythme du nettoyage des images, et attente du premier : les services
/// démarrent d'abord.
const IMAGES_TICK: Duration = Duration::from_secs(3600);
const IMAGES_FIRST: Duration = Duration::from_secs(600);
/// Rythme du regard sur la place des volumes.
const VOLUMES_TICK: Duration = Duration::from_secs(5);
use ruche_proxy::RouteTable;
use ruche_proxy::egress::EGRESS_PORT;
/// Au tour qui suit, l'entrée a repris ses ports, même après [`Edge::ouvrir`]
/// ou son attente maximale.
const PORTS_REPRIS: u64 = 15;
/// Préfixe des ponts des projets.
const BRIDGE_PREFIX: &str = "rb-";

/// Sous-systèmes en marche.
#[derive(Debug)]
pub struct Node {
    /// Débogage des instances.
    pub debugger: Arc<NodeDebugger>,
    /// Conteneurs.
    pub driver: RuntimeDriver,
    /// État, journaux et relances des services.
    pub operator: Arc<NodeOperator>,
    entree: Option<Entree>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Node {
    /// Arrête l'entrée, puis les boucles (les conteneurs restent en marche). Un
    /// service arrêté le temps d'une copie est d'abord relancé.
    pub async fn stop(self) {
        let pauses = &self.operator.pauses;
        if tokio::time::timeout(RELANCE, pauses.relances())
            .await
            .is_err()
        {
            ruche_journal::warn!(
                "{} : arrêté pour sa copie, pas relancé en {} s ; après `systemctl stop ruche`, il reste arrêté jusqu'à `ruche unlock`, sinon il repart avec Ruche",
                pauses.a_relancer().join(", "),
                RELANCE.as_secs()
            );
        }
        if let Some(e) = self.entree {
            e.arreter().await;
        }
        for t in &self.tasks {
            t.abort();
        }
        // Une tâche abandonnée ne rend l'état qu'à son prochain arrêt.
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

/// Jetons d'isolement pris dans l'état local.
#[derive(Debug, Clone)]
struct LocalFencer(Arc<Local>);

impl Fencer for LocalFencer {
    async fn acquire(&self, spec: &ServiceSpec) -> Result<u64, String> {
        // Une époque par volume ; on garde la plus grande (monotone pour le service).
        let mut epoch = 0;
        for name in spec.volumes.keys() {
            let vol = VolumeKey {
                namespace: spec.namespace.clone(),
                service: spec.name.clone(),
                volume: name.clone(),
            };
            let e = ruche_reconcile::fencing::acquire(&self.0, &vol, true)
                .map_err(|e| format!("error[{}]: {e}", e.code()))?;
            epoch = epoch.max(e);
        }
        Ok(epoch)
    }
}

/// Règles voulues : ponts des projets, ports réservés au cluster et à
/// l'administration, et ports des portes `tls`, dont le proxy filtre les
/// sources.
fn firewall(bridges: Vec<String>, reserve: [Option<u16>; 2], table: &RouteTable) -> FirewallSpec {
    let portes = table.tls.iter().map(|r| r.port);
    let range = PortRange::default();
    FirewallSpec {
        bridge_prefix: BRIDGE_PREFIX.into(),
        bridges,
        bridge_tcp_ports: vec![EGRESS_PORT],
        daemon_uid: rustix::process::geteuid().as_raw(),
        range: (range.start, range.end()),
        open_ports: reserve.into_iter().flatten().chain(portes).collect(),
    }
}

fn firewall_err(e: ruche_net::NetError) -> String {
    format!("error[{}]: pare-feu : {e}", e.code())
}

/// Tient le pare-feu à jour, et le remet si un autre programme y touche. À part
/// de la réconciliation : tirer une image peut la retenir plusieurs minutes.
async fn hold_firewall(
    mut guard: Guard,
    driver: RuntimeDriver,
    ports: [watch::Receiver<Option<u16>>; 2],
    table: watch::Receiver<Arc<RouteTable>>,
) {
    let mut failed: Option<String> = None;
    let mut told: Option<Instant> = None;
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let bridges = driver.bridges().await;
        let voulu = ports.each_ref().map(|p| *p.borrow());
        let rules = firewall(bridges, voulu, &table.borrow());
        match guard.ensure(&rules) {
            Ok(done) => {
                failed = None;
                // Un programme qui insiste ne doit pas remplir le journal.
                if done == Check::Restored && told.is_none_or(|t| t.elapsed() >= FIREWALL_QUIET) {
                    ruche_journal::warn!(
                        "pare-feu : un autre programme a effacé ou modifié les règles de Ruche, elles sont remises"
                    );
                    told = Some(Instant::now());
                }
            }
            Err(e) => {
                let e = firewall_err(e);
                if failed.as_ref() != Some(&e) {
                    ruche_journal::error!("{e}");
                    failed = Some(e);
                }
            }
        }
    }
}

/// Retire la plage du cluster des ports que le noyau distribue.
fn reserve_ports() {
    let range = PortRange::default();
    let sysctl = "/proc/sys/net/ipv4/ip_local_reserved_ports";
    let existing = std::fs::read_to_string(sysctl).unwrap_or_default();
    if let Err(e) = std::fs::write(sysctl, ruche_net::reserved_ports_sysctl(&existing, &range)) {
        ruche_journal::warn!("{sysctl} : {e}");
    }
}

/// Premier serveur DNS de l'hôte (relais des domaines permis par une `envol`).
pub(crate) fn upstream_dns() -> SocketAddr {
    std::fs::read_to_string("/etc/resolv.conf")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                let mut w = l.split_whitespace();
                (w.next() == Some("nameserver"))
                    .then(|| w.next()?.parse::<std::net::IpAddr>().ok())
                    .flatten()
            })
        })
        .map(|ip| SocketAddr::new(ip, 53))
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 53], 53)))
}

/// DNS d'un projet en marche.
struct ProjectDns {
    addr: SocketAddr,
    zone: watch::Sender<Arc<Zone>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ProjectDns {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Met les zones à jour ; démarre le DNS des nouveaux projets et arrête celui
/// des projets qui n'existent plus.
async fn sync_dns(
    driver: &RuntimeDriver,
    state: &StateNode,
    endpoints: &BTreeMap<String, Vec<String>>,
    dns: &mut BTreeMap<NamespacePath, ProjectDns>,
    failed: &mut BTreeMap<NamespacePath, String>,
    upstream: SocketAddr,
    reserve: &Reserve,
) {
    let addrs = |svc: &ServiceSpec| -> Vec<Ipv4Addr> {
        endpoints
            .get(&format!("{}/{}", svc.namespace, svc.name))
            .map(|ids| ids.iter().filter_map(|id| driver.addr(id)).collect())
            .unwrap_or_default()
    };
    let projects = driver.projects().await;
    dns.retain(|ns, d| {
        let garde = projects
            .iter()
            .any(|(n, net)| n == ns && net.gateway == d.addr.ip());
        if !garde {
            reserve.fermer_udp(d.addr);
            reserve.fermer_tcp(d.addr);
        }
        garde
    });
    for (ns, net) in projects {
        let zone = Arc::new(ruche_dns::zone_for(&ns, &state.read(), &addrs));
        if let Some(p) = dns.get(&ns) {
            p.zone.send_if_modified(|z| {
                let changed = **z != *zone;
                if changed {
                    *z = zone.clone();
                }
                changed
            });
            continue;
        }
        let (tx, rx) = watch::channel(zone);
        let addr = SocketAddr::from((net.gateway, 53));
        match DnsServer::bind(addr, rx, upstream, reserve).await {
            Ok(server) => {
                failed.remove(&ns);
                dns.insert(
                    ns,
                    ProjectDns {
                        addr,
                        zone: tx,
                        task: tokio::spawn(server.run()),
                    },
                );
            }
            Err(e) => {
                let msg = e.to_string();
                if failed.get(&ns) != Some(&msg) {
                    ruche_journal::error!("DNS du projet {ns} : {msg}");
                    failed.insert(ns, msg);
                }
            }
        }
    }
}

/// Journalise les changements d'état des services.
fn log_changes(
    before: &BTreeMap<String, ruche_reconcile::ServiceStatus>,
    now: &BTreeMap<String, ruche_reconcile::ServiceStatus>,
) {
    // Les comptes à rebours (« dans 12 s ») ne sont pas des changements.
    let shape = |s: &ruche_reconcile::ServiceStatus| {
        let m: String = s
            .message
            .as_deref()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .collect();
        (s.ready.clone(), m)
    };
    for (name, s) in now {
        if before.get(name).map(shape) != Some(shape(s)) {
            let level = match s.problem {
                true => Level::Error,
                false => Level::Info,
            };
            let ready = match s.ready.len() {
                0 => "aucune instance prête".to_owned(),
                1 => "1 instance prête".to_owned(),
                n => format!("{n} instances prêtes"),
            };
            let why = s.message.iter().map(|m| format!(", {m}"));
            let text = format!("{name} : {ready}{}", why.collect::<String>());
            ruche_journal::emit(level, &text);
        }
    }
}

/// Borne les journaux des instances, à part de la réconciliation : tirer une
/// image peut la retenir plusieurs minutes.
async fn trim_logs(debugger: Arc<NodeDebugger>) {
    let mut told: Vec<String> = Vec::new();
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let d = debugger.clone();
        let Ok(failed) = tokio::task::spawn_blocking(move || d.trim_logs()).await else {
            continue;
        };
        for e in failed.iter().filter(|e| !told.contains(e)) {
            ruche_journal::error!("journal d'instance non borné : {e}");
        }
        told = failed;
    }
}

/// Surveille la place des volumes, à part de la réconciliation.
async fn watch_volumes(operator: Arc<NodeOperator>, state: Arc<StateNode>) {
    let mut interval = tokio::time::interval(VOLUMES_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(specs) = services(&state) else {
            continue;
        };
        let o = operator.clone();
        let new = tokio::task::spawn_blocking(move || o.check_volumes(&specs)).await;
        for w in new.unwrap_or_default() {
            ruche_journal::warn!("{w}");
        }
    }
}

/// Efface les images inutilisées, à part de la réconciliation.
async fn clean_images(driver: RuntimeDriver) {
    let start = tokio::time::Instant::now() + IMAGES_FIRST;
    let mut interval = tokio::time::interval_at(start, IMAGES_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failed: Option<String> = None;
    loop {
        interval.tick().await;
        match driver.clean_images(IMAGES_KEPT).await {
            Ok(done) => {
                failed = None;
                if let Some(s) = done.filter(|s| *s != Default::default()) {
                    ruche_journal::info!(
                        "nettoyage : {} image(s) inutilisée(s) et {} couche(s) effacées, {} rendus",
                        s.images,
                        s.layers,
                        human(s.bytes)
                    );
                }
            }
            Err(e) => {
                if failed.as_ref() != Some(&e) {
                    ruche_journal::error!("images non nettoyées : {e}");
                    failed = Some(e);
                }
            }
        }
    }
}

/// Services de cette machine ; `None` : son état ne le dit pas encore, et ceux
/// qui tournent continuent.
fn services(state: &StateNode) -> Option<Vec<ServiceSpec>> {
    let etat = state.read();
    state.placement(&etat).services(&etat)
}

/// Vrai si une instance tourne et n'est pas en train de s'arrêter.
fn tourne(s: &ServiceStatus) -> bool {
    use InstanceState::{Ready, Starting, Unhealthy};
    let mut etats = s.instances.values();
    etats.any(|e| matches!(e, Starting | Ready | Unhealthy))
}

/// Ceux que quelqu'un a arrêtés.
fn stopped(state: &StateNode, specs: &[ServiceSpec]) -> BTreeSet<(NamespacePath, Name)> {
    let state = state.read();
    let all = specs.iter();
    all.filter(|s| state.stopped(&s.namespace, &s.name).is_some())
        .map(|s| (s.namespace.clone(), s.name.clone()))
        .collect()
}

/// Dans les essais, sans conteneurs : où répond chaque service, sous la forme
/// `namespace/service=adresse`, séparés par des virgules. Le port est celui de
/// la porte.
pub const AMONTS: &str = "RUCHE_TEST_AMONTS";

/// Dans les essais, sans conteneurs : le journal d'un service est le fichier
/// `<données>/essai/<service>.log`, et une relance s'y écrit.
#[derive(Debug)]
pub struct OperateurEssai(pub std::path::PathBuf);

impl OperateurEssai {
    fn fichier(&self, service: &Name) -> std::path::PathBuf {
        self.0.join("essai").join(format!("{service}.log"))
    }
}

impl ruche_api::Operator for OperateurEssai {
    fn services(&self) -> Option<BTreeMap<String, ruche_api::ServiceView>> {
        None
    }
    fn logs(&self, _: &NamespacePath, service: &Name) -> Vec<ruche_api::LogFile> {
        let path = self.fichier(service);
        let l = ruche_api::LogFile {
            instance: format!("{service}-essai"),
            path,
        };
        l.path.exists().then_some(l).into_iter().collect()
    }
    fn previous_log(&self, _: &NamespacePath, _: &Name) -> Option<ruche_api::LogFile> {
        None
    }
    fn restart(&self, _: &NamespacePath, service: &Name) {
        let f = std::fs::OpenOptions::new()
            .append(true)
            .open(self.fichier(service));
        if let Ok(mut f) = f {
            let _ = std::io::Write::write_all(&mut f, b"relance\n");
        }
    }
}

/// L'entrée et les certificats, vers des services lancés à la main.
pub fn entree_seule(
    o: &crate::edge::EdgeOptions,
    amonts: &str,
    state: &Arc<StateNode>,
    keyring: &Arc<Keyring>,
    cluster: &Cluster,
    reserve: Arc<Reserve>,
) -> Result<impl Future<Output = ()> + Send + use<>, String> {
    let edge = Arc::new(Edge::start(
        o,
        state.clone(),
        keyring.clone(),
        cluster,
        reserve,
    )?);
    let ici: BTreeMap<String, Vec<String>> = amonts
        .split(',')
        .filter_map(|a| a.split_once('='))
        .map(|(nom, a)| (nom.to_owned(), vec![a.to_owned()]))
        .collect();
    let state = state.clone();
    Ok(async move {
        let mut ports = ruche_net::PortRange::default();
        let live = crate::routes::Live {
            endpoints: &ici,
            addr: &|a| a.parse().ok(),
            subnets: &[],
            twins: &[],
        };
        loop {
            let table = {
                let etat = state.read();
                let place = state.placement(&etat);
                Arc::new(crate::routes::table(&etat, &place, &live, &mut ports).0)
            };
            edge.table.send_replace(table);
            edge.ouvrir();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
}

/// Démarre les sous-systèmes du nœud. `bloques` : services à ne pas lancer, et
/// pourquoi.
pub async fn start(
    o: &ServerOptions,
    state: Arc<StateNode>,
    local: Arc<Local>,
    keyring: Arc<Keyring>,
    images: NodeImages,
    (cluster, port_admin): (&Cluster, watch::Receiver<Option<u16>>),
    bloques: Vec<(ObjectKey, String)>,
) -> Result<Node, String> {
    let ports = [cluster.port(), port_admin];
    let driver = RuntimeDriver::new(
        Paths::under(&o.data),
        o.cgroup.clone(),
        images,
        state.clone(),
        local.clone(),
        keyring.clone(),
    )?;
    let mut guard = Guard::default();
    let rules = firewall(
        driver.bridges().await,
        ports.each_ref().map(|p| *p.borrow()),
        &RouteTable::default(),
    );
    guard.ensure(&rules).map_err(firewall_err)?;
    reserve_ports();
    let purged = driver.purger_specs();
    if purged > 0 {
        ruche_journal::warn!(
            "secrets retirés de {purged} fichier(s) écrits par une version antérieure ; \
             si d'autres comptes existent sur cette machine, changez ces secrets"
        );
    }
    let keyring_for_edge = keyring.clone();
    let keyring_for_debug = keyring.clone();
    let mut rec = Reconciler::new(driver.clone(), SecretReader(keyring), LocalFencer(local));
    let adopted = rec.adopt().await?;
    if adopted > 0 {
        ruche_journal::info!("{adopted} instance(s) reprise(s)");
    }
    let endpoints = rec.endpoints();
    let upstream = upstream_dns();
    let reserve = o.reserve.clone();
    let mut edge = Edge::start(
        &o.edge,
        state.clone(),
        keyring_for_edge,
        cluster,
        reserve.clone(),
    )?;
    let entree = edge.entree();
    let debugger = NodeDebugger::start(
        driver.clone(),
        SecretReader(keyring_for_debug),
        &o.data.join("debug"),
        &o.cgroup,
    )
    .await?;
    let operator = Arc::new(NodeOperator::new(driver.clone(), edge.certificats.clone()));
    // Avant le premier tour de la boucle.
    for (k, raison) in bloques {
        operator.pauses.bloquer(&k.namespace, &k.name, Some(raison));
    }
    let shared = operator.clone();
    let conteneurs = driver.clone();
    let volumes = tokio::spawn(watch_volumes(operator.clone(), state.clone()));
    let images = tokio::spawn(clean_images(driver.clone()));
    let firewall = tokio::spawn(hold_firewall(
        guard,
        driver.clone(),
        ports,
        edge.table.subscribe(),
    ));
    let task = tokio::spawn(async move {
        let start = Instant::now();
        let mut dns = BTreeMap::new();
        let mut failed = BTreeMap::new();
        let mut last = BTreeMap::new();
        let mut told: Vec<String> = Vec::new();
        let mut names = None;
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        for tour in 0u64.. {
            interval.tick().await;
            let Some(specs) = services(&state) else {
                continue;
            };
            for (ns, name) in shared.take_restarts() {
                rec.restart(&ns, &name);
            }
            let (numero, pauses) = shared.pauses.commencer();
            let mut arrets = stopped(&state, &specs);
            arrets.extend(pauses.iter().cloned());
            rec.set_stopped(&arrets);
            if tour == 0 {
                // Les visiteurs attendent : d'abord ce qui marche déjà.
                rec.retrouver(&specs, start.elapsed()).await;
            } else {
                rec.tick(&specs, start.elapsed()).await;
                for e in rec.take_events() {
                    ruche_journal::warn!("{e}");
                }
                let mut status = rec.status();
                for (ns, name) in &pauses {
                    if let Some(s) = status.get_mut(&format!("{ns}/{name}")) {
                        if let Some(r) = shared.pauses.raison(ns, name) {
                            s.message = Some(r);
                            continue;
                        }
                        let texte = || "arrêté le temps de sa copie, ou de sa restauration".into();
                        s.message.get_or_insert_with(texte);
                    }
                }
                shared.publish(status.clone());
                shared.pauses.finir(numero, pauses, |(ns, name)| {
                    let voulu = specs.iter().any(|s| s.namespace == *ns && s.name == *name)
                        && !arrets.contains(&(ns.clone(), name.clone()));
                    let instances = status.get(&format!("{ns}/{name}"));
                    !voulu || instances.is_some_and(tourne) && !driver.running(ns, name).is_empty()
                });
                // Un service supprimé puis recréé ne montre pas les anciens journaux.
                let now: Vec<String> = status.keys().cloned().collect();
                if names.as_ref() != Some(&now) {
                    driver.prune_logs();
                    names = Some(now);
                }
                log_changes(&last, &status);
                last = status;
            }
            let eps = endpoints.borrow().clone();
            sync_dns(
                &driver,
                &state,
                &eps,
                &mut dns,
                &mut failed,
                upstream,
                &reserve,
            )
            .await;
            let (table, log) = driver.route_table(&eps).await;
            // La table est refaite à chaque tour : ne dire que le nouveau.
            for l in log.iter().filter(|l| !told.contains(l)) {
                let level = match l.contains("error[") {
                    true => Level::Error,
                    false => Level::Info,
                };
                ruche_journal::emit(level, l);
            }
            told = log;
            let table = Arc::new(table);
            edge.table.send_if_modified(|t| {
                let changed = **t != *table;
                if changed {
                    *t = table.clone();
                }
                changed
            });
            let gws: Vec<(NamespacePath, Ipv4Addr)> = driver
                .projects()
                .await
                .into_iter()
                .map(|(ns, net)| (ns, net.gateway))
                .collect();
            edge.sync_egress(&gws).await;
            match tour {
                0 => {
                    edge.ouvrir();
                    interval.reset_immediately();
                }
                // Chacun a repris ses ports : les autres ne servent plus.
                PORTS_REPRIS => reserve.fermer_le_reste(),
                _ => {}
            }
        }
    });
    let logs = tokio::spawn(trim_logs(debugger.clone()));
    Ok(Node {
        debugger,
        driver: conteneurs,
        operator,
        entree,
        tasks: vec![task, logs, volumes, firewall, images],
    })
}
