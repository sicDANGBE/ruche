//! Bord du nœud, côté ordres : certificats ACME, et tout ce que l'entrée doit
//! savoir pour servir les visiteurs, à part ou dans `ruche`.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_config::{Kind, Listen, Object};
use ruche_proxy::acme::{AcmeConfig, CertStorage, CertStore, Copie, Outcome};
use ruche_proxy::{Arrivee, EntreeNoeuds, RouteTable};
use ruche_reprise::Reserve;
use ruche_state::{Command, StateNode, Store};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::sync::{mpsc, watch};

use crate::entree::moteur::{self, Retours};
use crate::entree::vue::{Projet, Vue};
use crate::entree::{COMPTE, canal, moment};
use crate::keyring::{Keyring, PlatformVault};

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
    /// Socket de `ruche-entree` ; sans lui, `ruche` sert lui-même les visiteurs.
    pub entree: Option<PathBuf>,
}

impl EdgeOptions {
    /// Compte de l'entrée à part.
    pub fn compte_entree(&self) -> Result<u32, String> {
        let u = nix::unistd::User::from_name(COMPTE).map_err(|e| e.to_string())?;
        let u = u.ok_or_else(|| {
            format!("compte `{COMPTE}` absent : relancez `sudo ruche install`, qui le crée")
        })?;
        Ok(u.uid.as_raw())
    }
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

fn acme_config(o: &EdgeOptions) -> Result<AcmeConfig, String> {
    let mut extra_roots = Vec::new();
    if let Some(path) = &o.acme_roots {
        for c in CertificateDer::pem_file_iter(path)
            .map_err(|e| format!("error[R0723]: {} : {e}", path.display()))?
        {
            extra_roots.push(c.map_err(|e| format!("error[R0723]: {} : {e}", path.display()))?);
        }
    }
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
    charges: watch::Sender<bool>,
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
        // Tous d'abord : une demande peut durer une minute et demie, et les
        // autres sites l'attendraient.
        for host in hosts.keys().filter(|h| certs.not_after(h).is_none()) {
            if let Err(e) = certs.load(host) {
                ruche_journal::error!("certificat gardé de {host} : error[{}]: {e}", e.code());
            }
        }
        charges.send_if_modified(|c| !std::mem::replace(c, true));
        for (host, runs) in hosts {
            // Service arrêté : son certificat reste servi et renouvelé, mais un
            // premier attend la relance, où il est demandé tout de suite.
            if !runs && certs.not_after(&host).is_none() {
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
    projets: watch::Sender<Option<Vec<Projet>>>,
    /// Certificats des portes.
    pub certificats: Certificats,
    entree: Option<Entree>,
    /// Entrée à part : reliée ou non. `None` si `ruche` sert lui-même.
    reliee: Option<watch::Receiver<bool>>,
    taches: Vec<tokio::task::JoinHandle<()>>,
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
        for t in &self.taches {
            t.abort();
        }
    }
}

/// Ce que le cluster demande à l'entrée.
#[derive(Debug, Clone)]
pub struct Machines {
    /// Où vont les connexions des autres machines.
    pub noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    /// Port qui leur est réservé, en plus du 443.
    pub port: watch::Receiver<Option<u16>>,
}

/// Réunit tout ce que l'entrée doit savoir, et le lui envoie quand cela change.
struct Compositeur {
    https: SocketAddr,
    http: SocketAddr,
    state: Arc<StateNode>,
    certs: Arc<CertStore>,
    charges: watch::Receiver<bool>,
    machines: Machines,
    table: watch::Receiver<Arc<RouteTable>>,
    projets: watch::Receiver<Option<Vec<Projet>>>,
}

impl Compositeur {
    fn vue(&self, projets: Vec<Projet>, copie: Copie) -> Vue {
        let hotes = hosts(&self.state.read());
        let mut certs = copie.certs;
        certs.retain(|h, _| hotes.contains_key(h));
        let noeuds = self.machines.noeuds.borrow();
        Vue {
            numero: 0,
            https: self.https,
            http: self.http,
            table: RouteTable::clone(&self.table.borrow()),
            projets,
            certs,
            certs_complets: *self.charges.borrow(),
            defis: copie.defis,
            machines: noeuds.as_ref().map(|n| n.alpn.clone()).unwrap_or_default(),
            port_machines: *self.machines.port.borrow(),
        }
    }

    /// `servie` : dernière vue servie. Dit au magasin quels certificats le sont.
    async fn tenir(
        mut self,
        vues: watch::Sender<Option<Arc<Vue>>>,
        mut servie: watch::Receiver<u64>,
    ) {
        let certs_servis = watch::Sender::new(0);
        self.certs.servi_par(certs_servis.subscribe());
        let mut certs = self.certs.suivre();
        let mut numero = moment();
        loop {
            // Rien n'est envoyé avant que les routes soient connues : les
            // visiteurs recevraient une erreur.
            let projets = self.projets.borrow_and_update().clone();
            if let Some(projets) = projets {
                self.table.mark_unchanged();
                let copie = self.certs.copie();
                let version = copie.version;
                let mut vue = self.vue(projets, copie);
                if !vues.borrow().as_ref().is_some_and(|v| v.pareille(&vue)) {
                    numero += 1;
                    vue.numero = numero;
                    vues.send_replace(Some(Arc::new(vue)));
                }
                if *servie.borrow_and_update() == numero {
                    certs_servis.send_replace(version);
                }
            }
            tokio::select! {
                Ok(()) = self.projets.changed() => {}
                Ok(()) = self.table.changed() => {}
                Ok(()) = certs.changed() => {}
                Ok(()) = self.charges.changed() => {}
                Ok(()) = self.machines.noeuds.changed() => {}
                Ok(()) = self.machines.port.changed() => {}
                Ok(()) = servie.changed() => {}
                else => return,
            }
        }
    }
}

/// Passe au cluster les machines arrivées par l'entrée.
async fn aiguiller(
    mut arrivees: mpsc::Receiver<Arrivee>,
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
) {
    while let Some(a) = arrivees.recv().await {
        if let Some(n) = &*noeuds.borrow() {
            let _ = n.tx.try_send(a);
        }
    }
}

impl Edge {
    /// Démarre l'entrée, ou le contact avec celle qui tourne à part, la boucle
    /// ACME et le stockage des certificats.
    pub fn start(
        o: &EdgeOptions,
        state: Arc<StateNode>,
        keyring: Arc<Keyring>,
        machines: Machines,
        reserve: Arc<Reserve>,
    ) -> Result<Self, String> {
        let cfg = acme_config(o)?;
        let storage = StateCerts::new(state.clone());
        let certs = CertStore::new(storage, Arc::new(PlatformVault(keyring.clone())));
        let table = watch::Sender::new(Arc::new(RouteTable::default()));
        let projets = watch::Sender::new(None);
        let vues = watch::Sender::new(None);
        let charges = watch::Sender::new(false);
        let (tx, arrivees) = mpsc::channel(64);
        let retours = Retours {
            servie: watch::Sender::new(0),
            machines: tx,
        };
        let servie = retours.servie.subscribe();
        let mut taches = vec![tokio::spawn(aiguiller(arrivees, machines.noeuds.clone()))];
        let (mut entree, mut reliee) = (None, None);
        match &o.entree {
            Some(chemin) => {
                let uid = o.compte_entree()?;
                let l = crate::entree::ouvrir_socket(chemin, uid)?;
                let oui = watch::Sender::new(false);
                reliee = Some(oui.subscribe());
                taches.push(tokio::spawn(canal::tenir(
                    l,
                    uid,
                    vues.subscribe(),
                    retours,
                    oui,
                )));
                // Ports d'une version qui servait elle-même : l'entrée les attend.
                reserve.fermer_le_reste();
            }
            None => {
                let (shutdown, srx) = watch::channel(false);
                let servir = moteur::servir(vues.subscribe(), retours, reserve, srx);
                entree = Some(Entree {
                    shutdown,
                    task: tokio::spawn(servir),
                });
            }
        }
        let compositeur = Compositeur {
            https: o.https,
            http: o.http,
            state: state.clone(),
            certs: certs.clone(),
            charges: charges.subscribe(),
            machines,
            table: table.subscribe(),
            projets: projets.subscribe(),
        };
        taches.push(tokio::spawn(compositeur.tenir(vues, servie)));
        let certificats = Certificats {
            certs: certs.clone(),
            refus: Refus::default(),
            state: state.clone(),
        };
        let refus = certificats.refus.clone();
        let acme = acme_loop(certs, refus, cfg, state, keyring.watch(), charges);
        taches.push(tokio::spawn(acme));
        Ok(Self {
            table,
            certificats,
            projets,
            entree,
            reliee,
            taches,
        })
    }

    /// Routes et projets de cette machine. Le premier appel ouvre les sites.
    pub fn publier(&self, table: RouteTable, projets: Vec<Projet>) {
        self.table.send_if_modified(|t| {
            let change = **t != table;
            if change {
                *t = Arc::new(table);
            }
            change
        });
        self.projets.send_if_modified(|p| {
            let change = p.as_ref() != Some(&projets);
            if change {
                *p = Some(projets);
            }
            change
        });
    }

    /// L'entrée, à arrêter avant le reste, si `ruche` sert lui-même.
    pub fn entree(&mut self) -> Option<Entree> {
        self.entree.take()
    }

    /// Contact avec l'entrée à part, s'il y en a une.
    pub fn reliee(&self) -> Option<watch::Receiver<bool>> {
        self.reliee.clone()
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
