//! Sous-systèmes du nœud : pare-feu, pilote de conteneurs, réconciliateur,
//! certificats, et ce que l'entrée doit servir.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ruche_config::{ObjectKey, ServiceSpec};
use ruche_core::{Name, NamespacePath, human};
use ruche_journal::Level;
use ruche_net::PortRange;
use ruche_net::nft::{Check, FirewallSpec, Guard};
use ruche_reconcile::{Fencer, InstanceState, Reconciler, ServiceStatus, Taches};
use ruche_state::quota;
use ruche_state::{Local, StateNode, VolumeKey};
use tokio::sync::watch;

use crate::cluster::Cluster;
use crate::daemon::ServerOptions;
use crate::debug::NodeDebugger;
use crate::driver::{Paths, RuntimeDriver};
use crate::edge::{Edge, Entree};
use crate::entree::vue::Projet;
use crate::images::NodeImages;
use crate::keyring::{Keyring, SecretReader};
use crate::operate::NodeOperator;
use crate::passages::Passages;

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
/// Une fois sur tant, cherche aussi les volumes laissés.
const RESTES_TOURS: u64 = 12;
use ruche_proxy::RouteTable;
use ruche_proxy::egress::EGRESS_PORT;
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
fn firewall(
    bridges: Vec<String>,
    reserve: [Option<u16>; 2],
    table: &RouteTable,
    comptes: &[u32],
) -> FirewallSpec {
    let portes = table.tls.iter().map(|r| r.port);
    let range = PortRange::default();
    FirewallSpec {
        bridge_prefix: BRIDGE_PREFIX.into(),
        bridges,
        bridge_tcp_ports: vec![EGRESS_PORT],
        uids: comptes.to_vec(),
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
    comptes: Vec<u32>,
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
        let rules = firewall(bridges, voulu, &table.borrow(), &comptes);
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

/// Projets de cette machine et ce que leur DNS répond.
fn projets(
    driver: &RuntimeDriver,
    reseaux: BTreeMap<NamespacePath, ruche_net::ProjectNet>,
    passages: &Passages,
    state: &StateNode,
    endpoints: &BTreeMap<String, Vec<String>>,
) -> Vec<Projet> {
    let addrs = |ns: &NamespacePath, svc: &ServiceSpec| -> Vec<Ipv4Addr> {
        if let Some(a) = passages.adresse(ns, svc) {
            return vec![a];
        }
        if svc.namespace != *ns {
            // Le pont d'un autre projet ne se joint pas.
            return vec![];
        }
        endpoints
            .get(&format!("{}/{}", svc.namespace, svc.name))
            .map(|ids| ids.iter().filter_map(|id| driver.addr(id)).collect())
            .unwrap_or_default()
    };
    let etat = state.read();
    let projet = |(ns, net): (NamespacePath, ruche_net::ProjectNet)| Projet {
        zone: ruche_dns::zone_for(&ns, &etat, &|s| addrs(&ns, s)),
        nom: ns.to_string(),
        passerelle: net.gateway,
    };
    reseaux.into_iter().map(projet).collect()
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
    for tour in 0u64.. {
        interval.tick().await;
        if tour.is_multiple_of(RESTES_TOURS) {
            chercher_restes(&operator, &state).await;
        }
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

/// Garde un point par minute de ce que chaque service consomme.
async fn retenir_mesures(operator: Arc<NodeOperator>) {
    let mut interval = tokio::time::interval(crate::mesures::PAS);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let o = operator.clone();
        let _ = tokio::task::spawn_blocking(move || o.retenir()).await;
    }
}

/// Cherche les volumes laissés que personne n'a notés.
async fn chercher_restes(operator: &Arc<NodeOperator>, state: &Arc<StateNode>) {
    let (o, s) = (operator.clone(), state.clone());
    let trouver = move || {
        crate::restes::finir(o.racine_volumes());
        crate::restes::trouver(&s, o.racine_volumes())
    };
    // Rien de lisible, ou places inconnues : le prochain tour recommence.
    let Ok(Some(trouves)) = tokio::task::spawn_blocking(trouver).await else {
        return;
    };
    operator.noter_restes(&trouves.mesures);
    crate::restes::ranger(state, &trouves).await;
}

/// Lance les tâches à leur heure, à part de la réconciliation : une image à
/// tirer ne retarde ni les unes ni les autres.
async fn tenir_taches(
    mut taches: Taches<RuntimeDriver, SecretReader, LocalFencer>,
    state: Arc<StateNode>,
    operator: Arc<NodeOperator>,
) {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let (voulues, arretees) = {
            let etat = state.read();
            let Some(v) = state.placement(&etat).taches(&etat) else {
                continue;
            };
            let programmes = v.iter().map(|t| &t.programme);
            let arretees = programmes.filter(|p| etat.stopped(&p.namespace, &p.name).is_some());
            let arretees: BTreeSet<_> = arretees
                .map(|p| (p.namespace.clone(), p.name.clone()))
                .collect();
            (v, arretees)
        };
        if voulues.is_empty() && taches.vide() {
            continue;
        }
        let demandes = operator.take_lancements();
        let t = maintenant();
        taches.tick(&voulues, &arretees, demandes, t).await;
        for (probleme, e) in taches.evenements() {
            match probleme {
                true => ruche_journal::warn!("{e}"),
                false => ruche_journal::info!("{e}"),
            }
        }
        operator.publier_taches(taches.etats(t));
    }
}

/// Secondes depuis 1970.
fn maintenant() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    d.map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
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
    use InstanceState::{Cut, Ready, Starting, Unhealthy};
    let mut etats = s.instances.values();
    etats.any(|e| matches!(e, Starting | Ready | Cut | Unhealthy))
}

/// Ceux qu'une autre machine fait tourner, et que personne n'a arrêtés.
fn partis(state: &StateNode) -> BTreeSet<(NamespacePath, Name)> {
    let etat = state.read();
    let tous = state.placement(&etat).partis(&etat).into_iter();
    tous.filter(|s| etat.stopped(&s.namespace, &s.name).is_none())
        .map(|s| (s.namespace, s.name))
        .collect()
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
/// `<données>/essai/<service>.log`, et une relance s'y écrit. Les volumes sont
/// ceux de `<données>/volumes`.
#[derive(Debug)]
pub struct OperateurEssai(pub std::path::PathBuf, pub String, pub Arc<StateNode>);

/// Ce que dit [`AMONTS`] : où répond chaque service.
fn amonts(liste: &str) -> impl Iterator<Item = (&str, &str)> {
    liste.split(',').filter_map(|a| a.split_once('='))
}

/// Passages ouverts sans conteneurs, `projet>service:port=port d'ici`, séparés
/// par des virgules.
const PASSAGES: &str = "RUCHE_TEST_PASSAGES";

fn passages_essai(cluster: &std::sync::Weak<Cluster>) -> Option<()> {
    for p in std::env::var(PASSAGES).ok()?.split(',') {
        let (pour, reste) = p.split_once('>')?;
        let (service, ports) = reste.split_once(':')?;
        let (ns, nom) = service.rsplit_once('/')?;
        let (port, ici) = ports.split_once('=')?;
        let (port, ici): (u16, u16) = (port.parse().ok()?, ici.parse().ok()?);
        let c = crate::passages::Cible {
            pour: pour.parse().ok()?,
            ns: ns.parse().ok()?,
            nom: nom.parse().ok()?,
        };
        let cluster = cluster.clone();
        tokio::spawn(async move {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", ici)).await?;
            loop {
                let (s, _) = l.accept().await?;
                let (cluster, c) = (cluster.clone(), c.clone());
                tokio::spawn(async move {
                    if let Some(cluster) = cluster.upgrade() {
                        cluster.passer(&c, port, s).await;
                    }
                });
            }
            #[allow(unreachable_code)]
            std::io::Result::Ok(())
        });
    }
    Some(())
}

impl OperateurEssai {
    fn fichier(&self, service: &Name) -> std::path::PathBuf {
        self.0.join("essai").join(format!("{service}.log"))
    }

    fn ecrire(&self, service: &Name, ligne: &[u8]) {
        let mut o = std::fs::OpenOptions::new();
        if let Ok(mut f) = o.append(true).open(self.fichier(service)) {
            let _ = std::io::Write::write_all(&mut f, ligne);
        }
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
    fn alertes(&self) -> Option<Arc<dyn ruche_api::Alertes>> {
        let a = crate::sante::alerte::ici()?;
        Some(a)
    }
    fn adresses(&self, ns: &NamespacePath, service: &Name) -> Vec<Ipv4Addr> {
        let nom = format!("{ns}/{service}");
        let a = amonts(&self.1).filter(|(n, _)| *n == nom);
        a.filter_map(|(_, a)| a.parse().ok()).collect()
    }
    fn certificats(&self) -> Vec<ruche_api::Certificat> {
        let etat = self.2.read();
        let noms = crate::edge::hosts(&etat, &self.2.placement(&etat));
        let actifs = noms.into_iter().filter(|(_, marche)| *marche);
        let sans = |(hote, _)| ruche_api::Certificat {
            hote,
            expire: None,
            erreur: None,
            prochain_essai: None,
        };
        actifs.map(sans).collect()
    }
    fn restart(&self, _: &NamespacePath, service: &Name) {
        self.ecrire(service, b"relance\n");
    }
    fn effacer<'a>(
        &'a self,
        v: &'a ruche_state::VolumeKey,
    ) -> futures::future::BoxFuture<'a, Result<(), ruche_api::NoeudError>> {
        let racine = self.0.join("volumes");
        Box::pin(async move {
            crate::restes::ecarter(&self.2, &racine, v)?;
            crate::restes::finir(&racine);
            Ok(())
        })
    }
    /// Celles qui ont été lancées, comme en cours.
    fn taches(&self) -> BTreeMap<String, ruche_core::EtatTache> {
        let all = std::fs::read_dir(self.0.join("essai"));
        let all = all.into_iter().flatten().flatten().map(|e| e.path());
        let lancee = |p: &std::path::PathBuf| {
            std::fs::read_to_string(p).is_ok_and(|t| t.contains("lancement"))
        };
        let etat = |p: std::path::PathBuf| {
            let en_cours = Some(ruche_core::EnCours {
                instance: "essai".into(),
                debut: 0,
            });
            let etat = ruche_core::EtatTache {
                en_cours,
                ..Default::default()
            };
            Some((format!("maison/{}", p.file_stem()?.to_str()?), etat))
        };
        all.filter(lancee).filter_map(etat).collect()
    }
    fn lancer(&self, _: &NamespacePath, tache: &Name) {
        self.ecrire(tache, b"lancement\n");
    }
}

/// L'entrée et les certificats, vers des services lancés à la main.
pub fn entree_seule(
    o: &ServerOptions,
    amonts: &str,
    state: &Arc<StateNode>,
    keyring: &Arc<Keyring>,
    cluster: &Cluster,
    noeuds: watch::Receiver<Option<ruche_proxy::EntreeNoeuds>>,
    local: &Arc<Local>,
) -> Result<impl Future<Output = ()> + Send + use<>, String> {
    let edge = Arc::new(Edge::start(
        &o.edge,
        state.clone(),
        keyring.clone(),
        cluster,
        noeuds,
        o.reserve.clone(),
    )?);
    let _ = passages_essai(&cluster.faible());
    let ici: BTreeMap<String, Vec<String>> = self::amonts(amonts)
        .map(|(nom, a)| (nom.to_owned(), vec![a.to_owned()]))
        .collect();
    let (state, local) = (state.clone(), local.clone());
    let mut alloc = crate::alloc::Alloc::load(&local).map_err(|e| e.to_string())?;
    Ok(async move {
        let live = crate::routes::Live {
            endpoints: &ici,
            addr: &|a| a.parse().ok(),
            subnets: &[],
            twins: &[],
        };
        loop {
            let avant = alloc.ports.clone();
            let table = {
                let etat = state.read();
                let place = state.placement(&etat);
                crate::routes::table(&etat, &place, &live, &mut alloc.ports).0
            };
            if alloc.ports != avant
                && let Err(e) = alloc.save(&local)
            {
                ruche_journal::error!("ports des portes : {e}");
            }
            edge.publier(table, Vec::new());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
}

/// Par où l'administration à distance arrive.
pub struct Administration {
    /// Port réservé, ouvert dans le pare-feu.
    pub port: watch::Receiver<Option<u16>>,
    /// Entrée par le 443, de l'extérieur, avec celle des autres machines.
    pub noeuds: watch::Receiver<Option<ruche_proxy::EntreeNoeuds>>,
}

/// Démarre les sous-systèmes du nœud. `bloques` : services à ne pas lancer, et
/// pourquoi.
pub async fn start(
    o: &ServerOptions,
    state: Arc<StateNode>,
    local: Arc<Local>,
    keyring: Arc<Keyring>,
    images: NodeImages,
    (cluster, admin): (&Cluster, Administration),
    bloques: Vec<(ObjectKey, String)>,
) -> Result<Node, String> {
    let ports = [cluster.port(), admin.port];
    let driver = RuntimeDriver::new(
        Paths::under(&o.data),
        o.cgroup.clone(),
        images,
        state.clone(),
        local.clone(),
        keyring.clone(),
    )?;
    // `ruche` sonde les services, l'entrée y mène les visiteurs.
    let mut comptes = vec![rustix::process::geteuid().as_raw()];
    if o.edge.entree.is_some() {
        comptes.push(o.edge.compte_entree()?);
    }
    let mut guard = Guard::default();
    let rules = firewall(
        driver.bridges().await,
        ports.each_ref().map(|p| *p.borrow()),
        &RouteTable::default(),
        &comptes,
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
    let taches = Taches::new(
        driver.pour_taches(),
        SecretReader(keyring.clone()),
        LocalFencer(local.clone()),
        local.clone(),
    );
    let state_taches = state.clone();
    let mut rec = Reconciler::new(driver.clone(), SecretReader(keyring), LocalFencer(local));
    let adopted = rec.adopt().await?;
    if adopted > 0 {
        ruche_journal::info!("{adopted} instance(s) reprise(s)");
    }
    let endpoints = rec.endpoints();
    let mut edge = Edge::start(
        &o.edge,
        state.clone(),
        keyring_for_edge,
        cluster,
        admin.noeuds,
        o.reserve.clone(),
    )?;
    let entree = edge.entree();
    let debugger = NodeDebugger::start(
        driver.clone(),
        SecretReader(keyring_for_debug),
        &o.data.join("debug"),
        &o.cgroup,
    )
    .await?;
    let operator = NodeOperator::new(driver.clone(), edge.certificats.clone(), edge.reliee());
    let operator = Arc::new(operator);
    // Avant le premier tour de la boucle.
    for (k, raison) in bloques {
        operator.pauses.bloquer(&k.namespace, &k.name, Some(raison));
    }
    let shared = operator.clone();
    let conteneurs = driver.clone();
    let volumes = tokio::spawn(watch_volumes(operator.clone(), state.clone()));
    let mesures = tokio::spawn(retenir_mesures(operator.clone()));
    let images = tokio::spawn(clean_images(driver.clone()));
    let firewall = tokio::spawn(hold_firewall(
        guard,
        driver.clone(),
        comptes,
        ports,
        edge.table.subscribe(),
    ));
    let faible = cluster.faible();
    let task = tokio::spawn(async move {
        let start = Instant::now();
        let mut passages = Passages::new(driver.clone(), faible).await;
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
            rec.set_partis(&partis(&state));
            rec.set_quotas(quota::libres(&state.read()));
            driver.tenir_groupes();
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
            // Avant le DNS, qui donne leurs adresses.
            // Les mêmes projets pour les deux : dans le DNS d'un projet arrivé
            // entre-temps, les noms seraient sans adresse.
            let reseaux: BTreeMap<_, _> = driver.projects().await.into_iter().collect();
            passages.regler(&state, &reseaux).await;
            let projets = projets(&driver, reseaux, &passages, &state, &eps);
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
            edge.publier(table, projets);
            if tour == 0 {
                interval.reset_immediately();
            }
        }
    });
    let logs = tokio::spawn(trim_logs(debugger.clone()));
    let taches = tokio::spawn(tenir_taches(taches, state_taches, operator.clone()));
    Ok(Node {
        debugger,
        driver: conteneurs,
        operator,
        entree,
        tasks: vec![task, logs, volumes, firewall, images, mesures, taches],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Après une copie, Ruche attend que le service tourne, pas qu'il réponde.
    #[test]
    fn a_silent_instance_still_runs() {
        let avec = |e| ServiceStatus {
            instances: BTreeMap::from([("site-1".to_owned(), e)]),
            ..Default::default()
        };
        assert!(tourne(&avec(InstanceState::Cut)));
        assert!(!tourne(&avec(InstanceState::Stopping)));
    }
}
