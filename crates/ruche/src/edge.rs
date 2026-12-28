//! Bord du nœud : proxy d'entrée (443, 80 sur demande, ports dédiés), proxy
//! de sortie sur la passerelle de chaque projet, certificats ACME.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_config::{Kind, Listen, Object};
use ruche_core::NamespacePath;
use ruche_proxy::acme::{AcmeConfig, CertStorage, CertStore, Outcome};
use ruche_proxy::egress::{EGRESS_PORT, Egress};
use ruche_proxy::{IngressConfig, RouteTable};
use ruche_reprise::Reserve;
use ruche_state::{Command, StateNode, Store};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::sync::{mpsc, watch};

use crate::keyring::{Keyring, PlatformVault};

/// Attente des routes au démarrage, au plus.
const ROUTES_WAIT: Duration = Duration::from_secs(10);
/// Préfixe des blobs du proxy dans l'état (toujours scellés par le coffre).
const BLOB_PREFIX: &str = "proxy/";
/// Rythme de la boucle ACME (aucune requête réseau tant que tout est frais).
const ACME_TICK: Duration = Duration::from_secs(10);
/// Premier délai après un échec ACME ; doublé à chaque échec, plafonné.
const ACME_RETRY: Duration = Duration::from_secs(60);
const ACME_RETRY_MAX: Duration = Duration::from_secs(6 * 3600);

/// Options du bord.
#[derive(Debug, Clone)]
pub struct EdgeOptions {
    /// Adresse HTTPS.
    pub https: SocketAddr,
    /// Adresse HTTP (ouverte seulement si une porte le demande).
    pub http: SocketAddr,
    /// Annuaire ACME.
    pub acme_directory: String,
    /// Contact ACME (`mailto:…`), facultatif.
    pub acme_contact: Option<String>,
    /// Autorités supplémentaires pour joindre l'annuaire (fichier PEM).
    pub acme_roots: Option<PathBuf>,
}

/// Stockage des certificats dans l'état : lecture directe, écriture
/// asynchrone par une tâche, avec une copie en mémoire en attendant.
#[derive(Debug)]
struct StateCerts {
    state: Arc<StateNode>,
    pending: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    tx: mpsc::UnboundedSender<(String, Vec<u8>)>,
}

impl StateCerts {
    fn new(state: Arc<StateNode>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        let pending: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let (st, p) = (state.clone(), pending.clone());
        // Finit de lui-même, une fois le dernier certificat enregistré.
        tokio::spawn(async move {
            while let Some((key, value)) = rx.recv().await {
                let r = st
                    .write(Command::PutBlob {
                        key: format!("{BLOB_PREFIX}{key}"),
                        value: value.clone(),
                    })
                    .await;
                match r {
                    Ok(_) => {
                        let mut p = p.lock().unwrap_or_else(|e| e.into_inner());
                        if p.get(&key) == Some(&value) {
                            p.remove(&key);
                        }
                    }
                    Err(e) => ruche_journal::error!("enregistrement de {key} : {e}"),
                }
            }
        });
        Arc::new(Self { state, pending, tx })
    }
}

impl CertStorage for StateCerts {
    fn load(&self, key: &str) -> Option<Vec<u8>> {
        if let Some(v) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            return Some(v.clone());
        }
        self.state
            .read()
            .blob(&format!("{BLOB_PREFIX}{key}"))
            .map(<[u8]>::to_vec)
    }

    fn store(&self, key: &str, value: Vec<u8>) -> Result<(), String> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), value.clone());
        self.tx
            .send((key.to_string(), value))
            .map_err(|_| "écriture de l'état arrêtée".to_string())
    }
}

/// Noms d'hôte des portes (certificats à obtenir) ; faux si tous les services
/// derrière ce nom sont arrêtés.
pub(crate) fn hosts(state: &Store) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for v in state.list(Kind::Porte, None) {
        if let Object::Porte(p) = &v.value {
            let (Listen::Https { host, .. } | Listen::Tls { host, .. }) = &p.listen;
            let runs = state.stopped(&p.namespace, &p.target.service).is_none();
            *out.entry(host.to_ascii_lowercase()).or_default() |= runs;
        }
    }
    out
}

/// Autorités d'un fichier PEM.
pub(crate) fn racines(p: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let l = CertificateDer::pem_file_iter(p).and_then(Iterator::collect);
    l.map_err(|e| format!("error[R0723]: {} : {e}", p.display()))
}

fn acme_config(o: &EdgeOptions) -> Result<AcmeConfig, String> {
    let extra_roots = match &o.acme_roots {
        Some(p) => racines(p)?,
        None => Vec::new(),
    };
    Ok(AcmeConfig {
        directory_url: o.acme_directory.clone(),
        contact: o.acme_contact.iter().cloned().collect(),
        extra_roots,
    })
}

/// Demandes refusées, par nom : pourquoi, et quand la prochaine part.
type Refus = Arc<Mutex<BTreeMap<String, (String, SystemTime)>>>;

/// Ce que l'on sait du certificat de chaque porte.
#[derive(Debug, Clone)]
pub struct Certificats {
    certs: Arc<CertStore>,
    refus: Refus,
    state: Arc<StateNode>,
}

impl Certificats {
    /// Ceux des services en marche.
    pub fn lister(&self) -> Vec<ruche_api::Certificat> {
        let secondes = |t: SystemTime| {
            let d = t.duration_since(SystemTime::UNIX_EPOCH);
            d.map_or(0, |d| d.as_secs())
        };
        let noms = hosts(&self.state.read());
        let refus = self.refus.lock().unwrap_or_else(|e| e.into_inner());
        let actifs = noms.into_iter().filter(|(_, marche)| *marche);
        actifs
            .map(|(hote, _)| {
                let r = refus.get(&hote);
                ruche_api::Certificat {
                    expire: self.certs.not_after(&hote).map(secondes),
                    erreur: r.map(|(e, _)| e.clone()),
                    prochain_essai: r.map(|(_, t)| secondes(*t)),
                    hote,
                }
            })
            .collect()
    }
}

/// Obtient et renouvelle les certificats des portes, une fois Ruche déverrouillé.
async fn acme_loop(
    certs: Arc<CertStore>,
    refus: Refus,
    cfg: AcmeConfig,
    state: Arc<StateNode>,
    mut unlocked: watch::Receiver<bool>,
) {
    let mut retry: BTreeMap<String, (Instant, Duration)> = BTreeMap::new();
    loop {
        if !*unlocked.borrow_and_update() {
            if unlocked.changed().await.is_err() {
                return;
            }
            continue;
        }
        let hosts = match state.sert() {
            true => hosts(&state.read()),
            false => BTreeMap::new(),
        };
        for (host, runs) in hosts {
            // Service arrêté : son certificat reste servi et renouvelé, mais un
            // premier attend la relance, où il est demandé tout de suite.
            if !runs && certs.not_after(&host).is_none() && matches!(certs.load(&host), Ok(false)) {
                retry.remove(&host);
                continue;
            }
            if retry.get(&host).is_some_and(|(at, _)| Instant::now() < *at) {
                continue;
            }
            let r = certs.ensure_cert(&host, &cfg, SystemTime::now()).await;
            if r.is_ok() {
                refus
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&host);
            }
            match r {
                Ok(Outcome::Fresh) => {
                    retry.remove(&host);
                }
                Ok(Outcome::Issued) => {
                    retry.remove(&host);
                    ruche_journal::info!("certificat obtenu pour {host}");
                }
                Err(e) => {
                    let wait = retry
                        .get(&host)
                        .map_or(ACME_RETRY, |(_, d)| (*d * 2).min(ACME_RETRY_MAX));
                    ruche_journal::error!(
                        "certificat pour {host} : error[{}]: {e} (nouvel essai dans {} s)",
                        e.code(),
                        wait.as_secs()
                    );
                    refus.lock().unwrap_or_else(|e| e.into_inner()).insert(
                        host.clone(),
                        (
                            format!("error[{}]: {e}", e.code()),
                            SystemTime::now() + wait,
                        ),
                    );
                    retry.insert(host, (Instant::now() + wait, wait));
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(ACME_TICK) => {}
            _ = unlocked.changed() => {}
        }
    }
}

/// Bord en marche.
pub struct Edge {
    /// Table de routage publiée (mise à jour par la boucle du nœud).
    pub table: watch::Sender<Arc<RouteTable>>,
    /// Certificats des portes.
    pub certificats: Certificats,
    egress: Arc<Egress>,
    egress_listeners: BTreeMap<NamespacePath, (SocketAddr, tokio::task::JoinHandle<()>)>,
    egress_failed: BTreeMap<NamespacePath, String>,
    reserve: Arc<Reserve>,
    ouverte: watch::Sender<bool>,
    entree: Option<Entree>,
    acme: tokio::task::JoinHandle<()>,
}

/// De quoi arrêter l'entrée sans couper une réponse en cours.
#[derive(Debug)]
pub struct Entree {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Entree {
    /// N'accepte plus de visiteurs et laisse finir les réponses, une seconde au
    /// plus. Les suivants patientent dans le port, que systemd garde.
    pub async fn arreter(self) {
        self.shutdown.send_replace(true);
        let _ = self.task.await;
    }
}

impl Drop for Edge {
    fn drop(&mut self) {
        self.acme.abort();
        for (_, t) in self.egress_listeners.values() {
            t.abort();
        }
    }
}

impl Edge {
    /// Démarre l'entrée, la boucle ACME et le stockage des certificats.
    pub fn start(
        o: &EdgeOptions,
        state: Arc<StateNode>,
        keyring: Arc<Keyring>,
        noeuds: watch::Receiver<Option<ruche_proxy::EntreeNoeuds>>,
        reserve: Arc<Reserve>,
    ) -> Result<Self, String> {
        let cfg = acme_config(o)?;
        let storage = StateCerts::new(state.clone());
        let certs = CertStore::new(storage, Arc::new(PlatformVault(keyring.clone())));
        let (table, rx) = watch::channel(Arc::new(RouteTable::default()));
        let (shutdown, srx) = watch::channel(false);
        let ingress = IngressConfig {
            https: o.https,
            http: o.http,
            tls_bind: IpAddr::from([0, 0, 0, 0]),
        };
        let (rx2, certs2, ports) = (rx.clone(), certs.clone(), reserve.clone());
        let (ouverte, mut ouvrir) = watch::channel(false);
        let ingress_task = tokio::spawn(async move {
            // Accueillis avant que les routes soient connues, les visiteurs
            // recevraient une erreur : ils patientent dans le port.
            let _ = tokio::time::timeout(ROUTES_WAIT, ouvrir.wait_for(|o| *o)).await;
            let servir = ruche_proxy::run_ingress(ingress, rx2, certs2, noeuds, srx, ports);
            if let Err(e) = servir.await {
                ruche_journal::error!("error[R0706]: entrée {} indisponible : {e}", ingress.https);
            }
        });
        let certificats = Certificats {
            certs: certs.clone(),
            refus: Refus::default(),
            state: state.clone(),
        };
        let refus = certificats.refus.clone();
        let acme = tokio::spawn(acme_loop(certs, refus, cfg, state, keyring.watch()));
        Ok(Self {
            table,
            certificats,
            egress: Egress::new(rx),
            egress_listeners: BTreeMap::new(),
            egress_failed: BTreeMap::new(),
            reserve,
            ouverte,
            entree: Some(Entree {
                shutdown,
                task: ingress_task,
            }),
            acme,
        })
    }

    /// Les routes sont connues : les visiteurs peuvent entrer.
    pub fn ouvrir(&self) {
        self.ouverte.send_replace(true);
    }

    /// L'entrée, à arrêter avant le reste.
    pub fn entree(&mut self) -> Option<Entree> {
        self.entree.take()
    }

    /// Ouvre le proxy de sortie sur la passerelle des nouveaux projets, et le
    /// ferme pour ceux qui n'existent plus.
    pub async fn sync_egress(&mut self, projects: &[(NamespacePath, std::net::Ipv4Addr)]) {
        self.egress_listeners.retain(|ns, (addr, task)| {
            let garde = projects.iter().any(|(n, gw)| n == ns && *gw == addr.ip());
            if !garde {
                task.abort();
                self.reserve.fermer_tcp(*addr);
            }
            garde
        });
        for (ns, gw) in projects {
            if self.egress_listeners.contains_key(ns) {
                continue;
            }
            let addr = SocketAddr::from((*gw, EGRESS_PORT));
            let l = self.reserve.tcp(addr);
            match l.and_then(tokio::net::TcpListener::from_std) {
                Ok(l) => {
                    self.egress_failed.remove(ns);
                    let e = self.egress.clone();
                    self.egress_listeners.insert(
                        ns.clone(),
                        (
                            addr,
                            tokio::spawn(async move {
                                if let Err(err) = e.serve(l).await {
                                    ruche_journal::error!("sortie {addr} : {err}");
                                }
                            }),
                        ),
                    );
                }
                Err(e) => {
                    let msg = e.to_string();
                    if self.egress_failed.get(ns) != Some(&msg) {
                        ruche_journal::error!("sortie du projet {ns} ({addr}) : {msg}");
                        self.egress_failed.insert(ns.clone(), msg);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(s: &mut Store, src: &str) {
        let o = ruche_config::load(std::path::Path::new("t.toml"), src);
        s.apply(Command::Put(Box::new(o.unwrap().object)));
    }

    /// Un nom compte comme arrêté quand plus aucun service n'y répond.
    #[test]
    fn a_host_runs_while_one_of_its_services_does() {
        let mut s = Store::new(ruche_state::Bus::new(16));
        for (name, host, path, service) in [
            ("a", "un.test", "/", "web"),
            ("b", "un.test", "/api", "api"),
            ("c", "Deux.test", "/", "web"),
        ] {
            put(
                &mut s,
                &format!(
                    "api = \"ruche/v1\"\nkind = \"porte\"\nname = \"{name}\"\nnamespace = \"a/x\"\n[ecoute]\ntype = \"https\"\nhote = \"{host}\"\nchemin = \"{path}\"\n[vers]\nservice = \"{service}\"\nport = 80\n"
                ),
            );
        }
        let ns = "a/x".parse().unwrap();
        let shown = |s: &Store| hosts(s).into_iter().collect::<Vec<_>>();
        let (un, deux) = ("un.test".to_owned(), "deux.test".to_owned());
        s.apply(Command::stop(&ns, &"web".parse().unwrap(), "alice"));
        assert_eq!(shown(&s), [(deux.clone(), false), (un.clone(), true)]);
        s.apply(Command::stop(&ns, &"api".parse().unwrap(), "alice"));
        assert_eq!(shown(&s), [(deux.clone(), false), (un.clone(), false)]);
        s.apply(Command::start(&ns, &"web".parse().unwrap()));
        assert_eq!(shown(&s), [(deux, true), (un, true)]);
    }
}
