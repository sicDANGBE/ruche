//! Bord du nœud, côté ordres : certificats ACME, et tout ce que l'entrée doit
//! savoir pour servir les visiteurs, à part ou dans `ruche`.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ruche_api::{CaaVu, Sealer};
use ruche_config::{Kind, Object};
use ruche_dns::caa::{Verdict, ligne, verifier};
use ruche_lien::Fil;
use ruche_proxy::acme::{AcmeConfig, CertStorage, CertStore, Copie, Outcome};
use ruche_proxy::{Arrivee, Entree as Exposition, EntreeNoeuds, Relais, RouteTable};
use ruche_reprise::Reserve;
use ruche_state::{Command, Placement, StateNode, Store};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

use crate::cluster::Cluster;
use crate::entree::moteur::{self, OUVERT, Passage, Retours};
use crate::entree::vue::{Projet, Vue};
use crate::entree::{COMPTE, FILE, canal, moment};
use crate::keyring::{Keyring, PlatformVault};
use crate::remise::{self, PROXY};

/// Rythme de la boucle ACME (aucune requête réseau tant que tout est frais).
const ACME_TICK: Duration = Duration::from_secs(10);
/// Temps laissé aux autres machines pour connaître une nouvelle porte.
const CONNUE: Duration = Duration::from_secs(3);
/// Entre deux lectures des enregistrements CAA d'un site.
const CAA_RELU: Duration = Duration::from_secs(600);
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
    keyring: Arc<Keyring>,
    pending: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    tx: mpsc::UnboundedSender<(String, Vec<u8>)>,
}

impl StateCerts {
    fn new(state: Arc<StateNode>, keyring: Arc<Keyring>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        let pending: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let (st, p) = (state.clone(), pending.clone());
        // Finit de lui-même, une fois le dernier certificat enregistré.
        tokio::spawn(async move {
            while let Some((key, value)) = rx.recv().await {
                let r = st
                    .write(Command::PutBlob {
                        key: format!("{PROXY}{key}"),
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
                    Err(e) => {
                        ruche_journal::error!("enregistrement de {key} : {e}");
                        // Scellé par une clé qui ne servira plus dans le
                        // cluster : celui de l'état compte.
                        if matches!(e, ruche_state::StateError::Gelee) {
                            p.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                        }
                    }
                }
            }
        });
        Arc::new(Self {
            state,
            keyring,
            pending,
            tx,
        })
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
        // Le coffre l'a en mémoire.
        if self.keyring.confie(key) {
            return Some(Vec::new());
        }
        self.state
            .read()
            .blob(&format!("{PROXY}{key}"))
            .filter(|b| !b.is_empty())
            .map(<[u8]>::to_vec)
    }

    fn account(&self) -> String {
        let etat = self.state.read();
        remise::compte(&self.state.placement(&etat))
    }

    fn store(&self, key: &str, value: Vec<u8>) -> Result<(), String> {
        // Gardé par le coffre, qui n'a pas pu le sceller.
        if value.is_empty() {
            return Ok(());
        }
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
/// derrière ce nom sont arrêtés, ou servis pour l'instant par la machine
/// qu'ils quittent.
pub(crate) fn hosts(state: &Store, place: &Placement) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for v in state.list(Kind::Porte, None) {
        if let Object::Porte(p) = &v.value
            && let Some(repond) = crate::routes::porte_ici(state, place, p)
        {
            let runs = repond && state.stopped(&p.namespace, &p.target.service).is_none();
            *out.entry(p.listen.host().to_ascii_lowercase()).or_default() |= runs;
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
        let noms = {
            let etat = self.state.read();
            hosts(&etat, &self.state.placement(&etat))
        };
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
    keyring: Arc<Keyring>,
    charges: watch::Sender<bool>,
) {
    let mut retry: BTreeMap<String, (Instant, Duration)> = BTreeMap::new();
    let mut vus: BTreeMap<String, Instant> = BTreeMap::new();
    let mut unlocked = keyring.watch();
    loop {
        unlocked.borrow_and_update();
        let (verrouille, temoin) = (keyring.is_locked(), keyring.temoin());
        if verrouille && !state.en_cluster() {
            // Elle peut aussi entrer dans un cluster, sans être déverrouillée.
            tokio::select! {
                _ = tokio::time::sleep(ACME_TICK) => {}
                r = unlocked.changed() => if r.is_err() { return },
            }
            continue;
        }
        // Sans la clé maître : ce que les autres machines ont remis.
        let manque = keyring.manque();
        let attendu = |label: String| manque.contains(&format!("{PROXY}{label}"));
        let hosts = {
            let etat = state.read();
            hosts(&etat, &state.placement(&etat))
        };
        let compte = attendu(certs.account_key());
        vus.retain(|h, _| hosts.contains_key(h));
        // Tous d'abord : une demande peut durer une minute et demie, et les
        // autres sites l'attendraient.
        let a_charger =
            |h: &&String| certs.not_after(h).is_none() && !attendu(ruche_proxy::acme::cert_key(h));
        for host in hosts.keys().filter(a_charger) {
            if let Err(e) = certs.load(host)
                && !verrouille
            {
                ruche_journal::error!("certificat gardé de {host} : error[{}]: {e}", e.code());
            }
        }
        let complets = !verrouille || (temoin && manque.is_empty());
        charges.send_if_modified(|c| std::mem::replace(c, complets) != complets);
        let mut rythme = ACME_TICK;
        for (host, runs) in hosts {
            // Le visiteur de l'autorité peut entrer par une autre machine, qui
            // doit déjà connaître la porte.
            let vu = vus.entry(host.clone()).or_insert_with(Instant::now);
            if state.en_cluster() && vu.elapsed() < CONNUE {
                rythme = CONNUE;
                continue;
            }
            if attendu(ruche_proxy::acme::cert_key(&host)) {
                continue;
            }
            if verrouille && (!temoin || compte) {
                // Elle ne peut rien demander à l'autorité : elle sert ce qu'elle a.
                let _ = certs.load(&host);
                continue;
            }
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
            _ = tokio::time::sleep(rythme) => {}
            _ = unlocked.changed() => {}
        }
    }
}

/// Nom sous lequel l'autorité de cet annuaire se lit dans un CAA.
fn autorite(annuaire: &str) -> Option<&'static str> {
    let hote = annuaire.strip_prefix("https://")?.split('/').next()?;
    (hote.ends_with(".letsencrypt.org")).then_some("letsencrypt.org")
}

/// En cluster, la machine que le DNS désigne n'est pas forcément celle du site :
/// piratée, elle pourrait se faire certifier à sa place. Un enregistrement CAA
/// l'empêche ; ceux qui manquent s'affichent dans `ruche node`.
async fn caa_loop(
    certs: Arc<CertStore>,
    annuaire: String,
    state: Arc<StateNode>,
    cluster: std::sync::Weak<Cluster>,
) {
    let Some(autorite) = autorite(&annuaire) else {
        return;
    };
    let mut vus: BTreeMap<String, (Instant, String, Verdict)> = BTreeMap::new();
    loop {
        tokio::time::sleep(ACME_TICK).await;
        let compte = certs.account_uri().filter(|_| state.en_cluster());
        let noms: Vec<String> = {
            let etat = state.read();
            let tous = hosts(&etat, &state.placement(&etat)).into_keys();
            tous.filter(|h| compte.is_some() && !h.starts_with("*."))
                .collect()
        };
        vus.retain(|h, (_, c, _)| noms.contains(h) && compte.as_ref() == Some(c));
        for h in noms {
            let Some(compte) = &compte else { break };
            if vus.get(&h).is_some_and(|v| v.0.elapsed() < CAA_RELU) {
                continue;
            }
            match verifier(&h, autorite, compte, moteur::upstream_dns()).await {
                Ok(v) => {
                    if v == Verdict::Bloque && vus.get(&h).is_none_or(|a| a.2 != v) {
                        ruche_journal::warn!(
                            "le DNS de {h} (CAA) interdit à Ruche d'obtenir son certificat : `ruche node`"
                        );
                    }
                    vus.insert(h, (Instant::now(), compte.clone(), v));
                }
                Err(e) => {
                    ruche_journal::detail!("CAA de {e}");
                    // Pas d'avis nouveau : l'ancien tient.
                    if let Some(v) = vus.get_mut(&h) {
                        v.0 = Instant::now();
                    }
                }
            }
        }
        let Some(c) = cluster.upgrade() else { return };
        let faibles = vus.iter().filter(|(_, v)| v.2 != Verdict::Protege);
        c.noter_caa(
            faibles
                .map(|(h, (_, compte, v))| {
                    let vu = CaaVu {
                        ligne: ligne(h, autorite, compte),
                        remplace: *v != Verdict::Absent,
                        bloque: *v == Verdict::Bloque,
                    };
                    (h.clone(), vu)
                })
                .collect(),
        );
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
#[derive(Debug)]
struct Machines {
    /// Où vont les connexions des autres machines.
    noeuds: watch::Receiver<Option<EntreeNoeuds>>,
    /// Port qui leur est réservé, en plus du 443.
    port: watch::Receiver<Option<u16>>,
    /// Ce que cette machine accepte de l'extérieur.
    exposition: watch::Receiver<Exposition>,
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
        let hotes = {
            let etat = self.state.read();
            hosts(&etat, &self.state.placement(&etat))
        };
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
            exposition: self.machines.exposition.borrow().clone(),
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
                Ok(()) = self.machines.exposition.changed() => {}
                Ok(()) = servie.changed() => {}
                else => return,
            }
        }
    }
}

/// Passe à Ruche les machines, et les personnes qui administrent, arrivées par
/// l'entrée.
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

/// Passe aux autres machines les visiteurs de l'entrée dont le site est ailleurs.
async fn passer(mut passages: mpsc::Receiver<Passage>, relais: Arc<dyn Relais>) {
    while let Some(p) = passages.recv().await {
        let relais = relais.clone();
        tokio::spawn(async move {
            if let Err(e) = passer_un(p, &*relais).await {
                ruche_journal::detail!("visiteur non transmis : {e}");
            }
        });
    }
}

async fn passer_un(p: Passage, relais: &dyn Relais) -> std::io::Result<()> {
    // `Fil` ne se laisse pas bloquer par l'entrée, qui partage ce descripteur.
    let mut fil = Fil::nouveau(OwnedFd::into(p.fil), Vec::new())?;
    let mut vers = relais.ouvrir(p.machine, p.tete).await?;
    fil.write_all(&[OUVERT]).await?;
    tokio::io::copy_bidirectional(&mut fil, &mut vers).await?;
    Ok(())
}

impl Edge {
    /// Démarre l'entrée, ou le contact avec celle qui tourne à part, la boucle
    /// ACME et le stockage des certificats.
    pub fn start(
        o: &EdgeOptions,
        state: Arc<StateNode>,
        keyring: Arc<Keyring>,
        cluster: &Cluster,
        noeuds: watch::Receiver<Option<EntreeNoeuds>>,
        reserve: Arc<Reserve>,
    ) -> Result<Self, String> {
        let cfg = acme_config(o)?;
        let storage = StateCerts::new(state.clone(), keyring.clone());
        let certs = CertStore::new(storage, Arc::new(PlatformVault(keyring.clone())));
        let table = watch::Sender::new(Arc::new(RouteTable::default()));
        let projets = watch::Sender::new(None);
        let vues = watch::Sender::new(None);
        let charges = watch::Sender::new(false);
        let machines = Machines {
            noeuds,
            port: cluster.port(),
            exposition: cluster.exposition(),
        };
        let (tx, arrivees) = mpsc::channel(64);
        let (passages, a_passer) = mpsc::channel(FILE);
        let (relayer, relayees) = mpsc::channel(FILE);
        cluster.accueillir(relayer);
        let retours = Retours {
            servie: watch::Sender::new(0),
            machines: tx,
            passages,
        };
        let servie = retours.servie.subscribe();
        let mut taches = vec![
            tokio::spawn(aiguiller(arrivees, machines.noeuds.clone())),
            tokio::spawn(passer(a_passer, cluster.relais())),
        ];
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
                    relayees,
                    retours,
                    oui,
                )));
                // Ports d'une version qui servait elle-même : l'entrée les attend.
                reserve.fermer_le_reste();
            }
            None => {
                let (shutdown, srx) = watch::channel(false);
                let servir = moteur::servir(vues.subscribe(), relayees, retours, reserve, srx);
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
        taches.push(tokio::spawn(caa_loop(
            certs.clone(),
            cfg.directory_url.clone(),
            state.clone(),
            cluster.faible(),
        )));
        let acme = acme_loop(certs, refus, cfg, state, keyring, charges);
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

    #[test]
    fn only_lets_encrypt_is_known_in_caa_records() {
        use ruche_proxy::acme::{LETS_ENCRYPT, LETS_ENCRYPT_STAGING};
        assert_eq!(autorite(LETS_ENCRYPT), Some("letsencrypt.org"));
        assert_eq!(autorite(LETS_ENCRYPT_STAGING), Some("letsencrypt.org"));
        assert_eq!(autorite("https://127.0.0.1:9/dir"), None);
        assert_eq!(autorite("https://x.test/.letsencrypt.org"), None);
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
        let shown = |s: &Store| hosts(s, &Placement::Seule).into_iter().collect::<Vec<_>>();
        let (un, deux) = ("un.test".to_owned(), "deux.test".to_owned());
        s.apply(Command::stop(&ns, &"web".parse().unwrap(), "alice"));
        assert_eq!(shown(&s), [(deux.clone(), false), (un.clone(), true)]);
        s.apply(Command::stop(&ns, &"api".parse().unwrap(), "alice"));
        assert_eq!(shown(&s), [(deux.clone(), false), (un.clone(), false)]);
        s.apply(Command::start(&ns, &"web".parse().unwrap()));
        assert_eq!(shown(&s), [(deux, true), (un, true)]);
    }
}
