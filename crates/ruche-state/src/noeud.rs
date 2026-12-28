//! Nœud d'état : openraft, son journal, et le magasin en mémoire.
//!
//! Une machine seule est un cluster Raft à un membre : même code, sans réseau.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};
use std::time::Duration;

use openraft::alias::{EntryOf, LogIdOf, SnapshotOf, VoteOf};
use openraft::async_runtime::watch::WatchReceiver;
use openraft::raft::AppendEntriesRequest;
use openraft::{
    BasicNode, ChangeMembers, EntryPayload, Instant, Raft, RaftLogReader, ServerState,
    SnapshotPolicy,
};
use redb::{Database, ReadableDatabase, ReadableTableMetadata};
use ruche_lien::{Identite, Machine, Role};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::bus::Bus;
use crate::niveau::{self, Annonce, NIVEAU, PLANCHER, TropTot};
use crate::pairs::{Appel, Pairs, Reponse, Reseau};
use crate::placement::Placement;
use crate::raft::{
    Disk, LOG, LogStore, META, META_NIVEAU, SmMeta, StateMachine, StoredSnapshot, TypeConfig, dec,
    discard, enc, io_err, rewritten,
};
use crate::registre::Registre;
use crate::signe::{self, Refus};
use crate::store::{Applied, Command, Snapshot, Store};

const FILE: &str = "raft.redb";
/// Clé de [`Place`] ; absente : machine seule, comme avant les clusters.
const PLACE: &str = "place";
/// Vrai tant qu'une copie neuve n'a pas tout reçu.
const PARTIELLE: &str = "partielle";
/// Entrées gardées après un instantané, pour rattraper une machine absente.
const GARDEES: u64 = 10_000;

/// Temps laissé à un maître pour s'installer, ou à une élection pour finir.
const INSTALLATION: Duration = Duration::from_secs(2);

/// Écart accepté d'un témoin entre son mandat et l'heure, en secondes.
const ECART_MANDAT: u64 = 100_000;

/// Temps entre deux inscriptions d'audit d'une même machine.
const RYTHME_AUDIT: Duration = Duration::from_millis(200);

/// Façon de tenir l'état.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Forme {
    /// Une machine seule : chef dès le démarrage.
    Seule,
    /// Copie d'un cluster. Un témoin ne se présente jamais de lui-même.
    Cluster {
        /// Témoin.
        temoin: bool,
    },
}

/// Numéro et forme de cette machine, rangés avec son journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
    id: u64,
    forme: Forme,
}

/// Réglages du nœud d'état.
#[derive(Debug, Clone)]
pub struct Options {
    /// Instantané toutes les N entrées (10 000 par défaut).
    pub snapshot_every: u64,
    /// Délai maximal pour devenir chef au démarrage.
    pub leader_timeout: Duration,
    /// Dans un cluster, silence du maître avant une élection.
    pub election: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            snapshot_every: 10_000,
            leader_timeout: Duration::from_secs(10),
            election: Duration::from_secs(15),
        }
    }
}

/// Erreur du nœud d'état.
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    /// Fichier d'état illisible ou corrompu.
    #[error(
        "fichier d'état {path} illisible : {source}. Restaurez la dernière sauvegarde de /var/lib/ruche/state"
    )]
    Storage {
        /// Chemin.
        path: PathBuf,
        /// Cause.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Erreur Raft.
    #[error("consensus : {0}")]
    Raft(String),
    /// Pas de maître joignable, ou trop peu de machines pour écrire.
    #[error("les autres machines ne répondent pas : rien n'a changé")]
    SansMajorite,
    /// Envoyée, mais la réponse n'est pas arrivée.
    #[error("envoyé, mais sans réponse : on ne sait pas si le changement a eu lieu")]
    ResultatInconnu,
    /// Cette machine ne donne pas d'ordre.
    #[error("cette machine est témoin : elle ne peut rien changer")]
    Temoin,
    /// Contient une nouveauté qu'une autre machine ne sait pas lire.
    #[error(transparent)]
    TropTot(#[from] TropTot),
    /// Écrit par une version plus récente, qu'il faut réinstaller.
    #[error(
        "cet état est au niveau {0}, et ce Ruche lit de {PLANCHER} à {NIVEAU} : remettez une version plus récente ; rien n'a été modifié"
    )]
    TropRecent(u32),
    /// Ordre refusé par le cluster : rien n'a changé.
    #[error("{0}")]
    Refusee(Refus),
    /// État exporté incomplet, abîmé ou qui se contredit.
    #[error("état sauvegardé illisible : {0} ; rien n'a été repris")]
    Export(String),
    /// État exporté par une version plus récente.
    #[error(
        "état sauvegardé au format {0}, plus récent que ce Ruche : prenez la dernière version ; rien n'a été repris"
    )]
    FormatRecent(u32),
    /// Voir [`StateNode::geler`].
    #[error("les services de cette machine passent au cluster : rien n'a changé")]
    Gelee,
}

/// Têtes des journaux d'audit, par machine.
pub(crate) const AUDIT: &str = "cluster/audit/";
/// Dernière [`StateNode::barriere`] de chaque machine.
pub(crate) const BARRIERE: &str = "cluster/barriere/";
/// L'état, en lecture. À lâcher avant tout appel qui pourrait le relire.
#[derive(Debug)]
pub struct Lecture<'a> {
    garde: RwLockReadGuard<'a, Store>,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    store: usize,
}

#[cfg(debug_assertions)]
thread_local! {
    /// États que ce fil est en train de lire.
    static LUS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl std::ops::Deref for Lecture<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        &self.garde
    }
}

#[cfg(debug_assertions)]
impl Drop for Lecture<'_> {
    fn drop(&mut self) {
        LUS.with_borrow_mut(|lus| lus.retain(|s| *s != self.store));
    }
}

/// Dernière entrée du journal d'audit d'une machine du cluster.
pub(crate) fn cle_audit(id: u64) -> String {
    format!("{AUDIT}{id}")
}

fn lire_tete(etat: &Store, id: u64) -> Option<(u64, [u8; 32])> {
    postcard::from_bytes(etat.blob(&cle_audit(id))?).ok()
}

fn ecrire_tete(id: u64, seq: u64, hash: [u8; 32]) -> Command {
    Command::PutBlob {
        key: cle_audit(id),
        value: postcard::to_stdvec(&(seq, hash)).unwrap_or_default(),
    }
}

/// Statistiques disque (tests et supervision).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskStats {
    /// Entrées présentes dans le journal.
    pub log_entries: u64,
    /// Un instantané est enregistré.
    pub snapshot_present: bool,
    /// Transactions redb validées depuis l'ouverture.
    pub commits: u64,
}

/// Ce que cette machine sait du consensus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vue {
    /// Numéro de cette machine.
    pub id: u64,
    /// Forme de l'état.
    pub forme: Forme,
    /// Maître du moment, à sa connaissance. Une machine isolée peut se croire
    /// maître : voir `accord`.
    pub chef: Option<u64>,
    /// Machines qui votent.
    pub votants: BTreeSet<u64>,
    /// Machines qui copient sans voter.
    pub copies: BTreeSet<u64>,
    /// Dernière entrée du journal.
    pub derniere: u64,
    /// Dernière entrée appliquée.
    pub appliquee: u64,
    /// Chez le maître : temps écoulé depuis que la majorité lui a répondu.
    pub accord: Option<Duration>,
    /// Chez les autres : temps écoulé depuis le dernier signe du maître.
    pub silence: Option<Duration>,
    /// Chez le maître : dernière entrée connue de chaque autre machine.
    pub suivis: BTreeMap<u64, u64>,
}

#[derive(Debug, Clone)]
struct Moteur {
    raft: Raft<TypeConfig, StateMachine>,
    sm: StateMachine,
    place: Place,
}

/// Nœud d'état : point d'entrée des écritures (via Raft) et des lectures (en mémoire).
#[derive(Debug)]
pub struct StateNode {
    dossier: PathBuf,
    opts: Options,
    store: Arc<RwLock<Store>>,
    /// Vide seulement pendant un changement de forme, ou après un échec.
    moteur: RwLock<Option<Moteur>>,
    reseau: Reseau,
    /// Tenu en lecture par les écritures en cours, en écriture par un
    /// changement de forme.
    bascule: tokio::sync::RwLock<()>,
    /// Le maître a perdu ce que cette copie a déjà appliqué.
    perimee: watch::Sender<bool>,
    /// Le maître écrit ce que cette version ne sait pas lire.
    incompris: AtomicBool,
    /// Copie neuve qui n'a pas encore tout reçu.
    partielle: AtomicBool,
    /// Voir [`StateNode::placement_change`].
    placements: watch::Sender<()>,
    /// Clé qui signe les ordres de cette machine.
    identite: RwLock<Option<Arc<Identite>>>,
    /// Dernier numéro d'ordre donné. Tenu jusqu'à la réponse : un ordre arrivé
    /// après le suivant serait refusé.
    suite: tokio::sync::Mutex<u64>,
    /// Tenu d'un bout à l'autre d'une [`StateNode::barriere`].
    barriere: tokio::sync::Mutex<()>,
    /// Voir [`StateNode::geler`].
    gele: AtomicBool,
    /// Dernière inscription d'audit demandée par chaque autre machine.
    inscriptions: Mutex<BTreeMap<u64, std::time::Instant>>,
}

fn raft_err(e: impl fmt::Display) -> StateError {
    StateError::Raft(e.to_string())
}

fn storage(path: &Path, e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> StateError {
    StateError::Storage {
        path: path.to_path_buf(),
        source: e.into(),
    }
}

fn voisin(dossier: &Path, suffixe: &str) -> PathBuf {
    let mut nom = dossier.file_name().unwrap_or_default().to_os_string();
    nom.push(suffixe);
    dossier.with_file_name(nom)
}

/// État d'avant le cluster, repris si la machine en sort.
fn avant(dossier: &Path) -> PathBuf {
    voisin(dossier, ".avant")
}

/// Copie neuve en préparation : complète dès que `dossier` n'existe plus.
fn neuf(dossier: &Path) -> PathBuf {
    voisin(dossier, ".neuf")
}

/// État remplacé, à supprimer.
fn vieux(dossier: &Path) -> PathBuf {
    voisin(dossier, ".vieux")
}

fn supprimer(dossier: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dossier) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Renomme, et attend que le disque l'ait noté.
fn deplacer(de: &Path, vers: &Path) -> io::Result<()> {
    std::fs::rename(de, vers)?;
    match vers.parent() {
        Some(p) => std::fs::File::open(p)?.sync_all(),
        None => Ok(()),
    }
}

/// Finit un remplacement de dossier coupé en route.
fn reparer(dossier: &Path) -> io::Result<()> {
    if !dossier.exists() {
        for source in [neuf(dossier), avant(dossier)] {
            if source.exists() {
                deplacer(&source, dossier)?;
                break;
            }
        }
    }
    supprimer(&neuf(dossier))?;
    supprimer(&vieux(dossier))
}

fn ouvrir_disque(dossier: &Path) -> Result<Arc<Disk>, StateError> {
    let path = dossier.join(FILE);
    let creer = || -> Result<Database, Box<dyn std::error::Error + Send + Sync>> {
        std::fs::create_dir_all(dossier)?;
        let db = Database::create(&path)?;
        let tx = db.begin_write()?;
        tx.open_table(LOG)?;
        tx.open_table(META)?;
        tx.commit()?;
        // Reste d'une réécriture coupée : l'ancien fichier fait foi.
        discard(&rewritten(&path))?;
        Ok(db)
    };
    let db = creer().map_err(|e| storage(&path, e))?;
    Ok(Arc::new(Disk {
        db: RwLock::new(db),
        path,
        commits: AtomicU64::new(0),
    }))
}

/// Relit le dernier instantané de `disk` dans `store`.
fn charger(disk: Arc<Disk>, store: Arc<RwLock<Store>>) -> Result<StateMachine, StateError> {
    let lire = || -> io::Result<_> {
        Ok(match disk.get_meta::<StoredSnapshot>("snapshot")? {
            Some(s) => (
                dec::<Snapshot>(&s.data)?,
                SmMeta {
                    last_applied: s.meta.last_log_id,
                    membership: s.meta.last_membership,
                },
            ),
            None => (Snapshot::default(), SmMeta::default()),
        })
    };
    let (contenu, meta) = lire().map_err(|e| storage(&disk.path, e))?;
    store
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .restore(contenu);
    Ok(StateMachine {
        store,
        meta: Arc::new(RwLock::new(meta)),
        disk,
    })
}

fn reglages(opts: &Options, forme: Forme) -> openraft::Config {
    let base = openraft::Config {
        cluster_name: "ruche".into(),
        snapshot_policy: SnapshotPolicy::LogsSinceLast(opts.snapshot_every),
        max_in_snapshot_log_to_keep: 0,
        heartbeat_interval: 250,
        election_timeout_min: 300,
        election_timeout_max: 600,
        ..Default::default()
    };
    let Forme::Cluster { temoin } = forme else {
        return base;
    };
    let delai = u64::try_from(opts.election.as_millis()).unwrap_or(u64::MAX);
    openraft::Config {
        max_in_snapshot_log_to_keep: GARDEES,
        heartbeat_interval: delai / 15,
        election_timeout_min: delai,
        election_timeout_max: delai + delai / 15,
        enable_pre_vote: Some(true),
        enable_elect: !temoin,
        // Rétablie d'une sauvegarde, elle redonnerait à d'autres entrées des
        // numéros que les autres ont déjà : une élection la départage.
        enable_leader_restore: Some(false),
        // Une machine rétablie d'une sauvegarde a un journal plus court que ce
        // qu'elle avait confirmé : la recopier vaut mieux qu'arrêter le maître.
        allow_log_reversion: Some(true),
        ..base
    }
}

fn maintenant() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Faux si un témoin annonce un mandat qu'aucune élection n'a pu donner : le
/// suivre jusqu'au dernier numéro possible empêcherait toute autre élection.
pub(crate) fn mandat_tenable(annonce: u64, connu: u64) -> bool {
    annonce <= connu.max(maintenant()).saturating_add(ECART_MANDAT)
}

/// Seul votant : fait repartir le numéro de mandat de l'heure actuelle. Rétabli
/// d'une sauvegarde, il rendrait sinon à de nouvelles entrées des numéros déjà
/// donnés à d'autres, que les copies croiraient avoir.
fn rajeunir(sm: &StateMachine, id: u64) -> io::Result<()> {
    if !sm.votants()?.eq(&BTreeSet::from([id])) {
        return Ok(());
    }
    let ancien = sm.disk.get_meta::<VoteOf<TypeConfig>>("vote")?;
    let mandat = ancien.map_or(0, |v| v.leader_id.term).max(maintenant());
    sm.disk
        .put_meta("vote", &VoteOf::<TypeConfig>::new(mandat, id))
}

/// Vrai si les entrées se suivent sans trou, d'un mandat qui a pu exister.
fn suivies(a: &AppendEntriesRequest<TypeConfig>) -> bool {
    let mut attendue = a.prev_log_id.map_or(0, |l| l.index.saturating_add(1));
    let mandat = |l: &LogIdOf<TypeConfig>| l.leader_id.term <= a.vote.leader_id.term;
    a.prev_log_id.as_ref().is_none_or(mandat)
        && a.entries.iter().all(|e| {
            let suivante = e.log_id.index == attendue && mandat(&e.log_id);
            attendue = attendue.saturating_add(1);
            suivante
        })
}

/// Attend que les tâches Raft aient lâché le fichier d'état.
async fn liberer(m: Moteur) -> Arc<Disk> {
    let _ = m.raft.shutdown().await;
    let disk = m.sm.disk.clone();
    drop(m);
    for _ in 0..500 {
        if Arc::strong_count(&disk) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    disk
}

impl StateNode {
    /// Ouvre (ou crée) l'état dans `dir`. Un état vide devient un cluster à un
    /// membre, de numéro `node_id` ; un état déjà placé garde sa place.
    pub async fn open(dir: &Path, node_id: u64, opts: Options) -> Result<Self, StateError> {
        reparer(dir).map_err(|e| storage(dir, e))?;
        let store = Arc::new(RwLock::new(Store::new(Bus::new(1024))));
        let noeud = StateNode {
            dossier: dir.to_path_buf(),
            reseau: Reseau {
                pairs: Arc::default(),
                store: store.clone(),
                delai: opts.election / 3,
            },
            opts,
            store,
            moteur: RwLock::new(None),
            bascule: tokio::sync::RwLock::default(),
            perimee: watch::Sender::new(false),
            incompris: AtomicBool::new(false),
            partielle: AtomicBool::new(false),
            placements: watch::Sender::new(()),
            gele: AtomicBool::new(false),
            identite: RwLock::default(),
            suite: tokio::sync::Mutex::default(),
            barriere: tokio::sync::Mutex::default(),
            inscriptions: Mutex::default(),
        };
        noeud.ouvrir(node_id).await?;
        Ok(noeud)
    }

    /// Relit l'état de `dossier` et démarre.
    async fn ouvrir(&self, id: u64) -> Result<(), StateError> {
        let disk = ouvrir_disque(&self.dossier)?;
        let niveau = disk.get_meta::<u32>(META_NIVEAU);
        let niveau = niveau.map_err(|e| storage(&disk.path, e))?.unwrap_or(1);
        if !Annonce::ici().lit(niveau) {
            return Err(StateError::TropRecent(niveau));
        }
        let place = disk.get_meta::<Place>(PLACE);
        let place = place.map_err(|e| storage(&disk.path, e))?.unwrap_or(Place {
            id,
            forme: Forme::Seule,
        });
        let partielle = disk.get_meta::<bool>(PARTIELLE);
        let partielle = partielle.map_err(|e| storage(&disk.path, e))?;
        // Avant que son contenu ne devienne visible.
        self.partielle
            .store(partielle == Some(true), Ordering::SeqCst);
        let sm = charger(disk, self.store.clone())?;
        self.monter(sm, place).await
    }

    async fn monter(&self, sm: StateMachine, place: Place) -> Result<(), StateError> {
        if place.forme != Forme::Seule {
            rajeunir(&sm, place.id).map_err(|e| storage(&sm.disk.path, e))?;
        }
        let config = reglages(&self.opts, place.forme)
            .validate()
            .map_err(raft_err)?;
        let log = LogStore {
            disk: sm.disk.clone(),
        };
        let reseau = self.reseau.clone();
        let raft = Raft::new(place.id, Arc::new(config), reseau, log, sm.clone())
            .await
            .map_err(raft_err)?;
        let m = Moteur {
            raft: raft.clone(),
            sm,
            place,
        };
        *self.moteur.write().unwrap_or_else(PoisonError::into_inner) = Some(m);
        self.placements.send_replace(());
        let chef = |delai| async move {
            let r = raft.wait(Some(delai));
            r.state(ServerState::Leader, "devenir chef").await
        };
        match place.forme {
            Forme::Seule => {
                let raft = &self.moteur()?.raft;
                if !raft.is_initialized().await.map_err(raft_err)? {
                    let moi = BasicNode {
                        addr: String::new(),
                    };
                    raft.initialize(BTreeMap::from([(place.id, moi)]))
                        .await
                        .map_err(raft_err)?;
                }
                chef(self.opts.leader_timeout).await.map_err(raft_err)?;
            }
            // Seul votant : personne d'autre à attendre.
            Forme::Cluster { .. } if self.seul_votant()? => {
                let raft = &self.moteur()?.raft;
                raft.trigger().elect(false).await.map_err(raft_err)?;
                chef(self.opts.leader_timeout).await.map_err(raft_err)?;
            }
            Forme::Cluster { .. } => {}
        }
        Ok(())
    }

    fn moteur(&self) -> Result<Moteur, StateError> {
        self.moteur
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| raft_err("état en cours de remplacement"))
    }

    fn seul_votant(&self) -> Result<bool, StateError> {
        let m = self.moteur()?;
        // Pas dans Raft, qui ne le sait pas encore juste après son démarrage.
        let votants = m.sm.votants().map_err(raft_err)?;
        Ok(votants.iter().eq([&m.place.id]))
    }

    /// Donne de quoi joindre les autres machines.
    pub fn relier(&self, pairs: Option<Arc<dyn Pairs>>) {
        *self
            .reseau
            .pairs
            .write()
            .unwrap_or_else(PoisonError::into_inner) = pairs;
    }

    /// Donne la clé qui signe les ordres de cette machine dans un cluster.
    pub fn signer_avec(&self, identite: Arc<Identite>) {
        *self
            .identite
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(identite);
    }

    async fn arreter(&self) -> Result<Arc<Disk>, StateError> {
        let m = self
            .moteur
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| raft_err("état arrêté"))?;
        Ok(liberer(m).await)
    }

    /// Change de réglages sans rien perdre ni relire : l'état en mémoire reste
    /// visible pendant ce temps.
    pub async fn changer_forme(&self, forme: Forme) -> Result<(), StateError> {
        let _seul = self.bascule.write().await;
        let m = self.moteur()?;
        if m.place.forme == forme {
            return Ok(());
        }
        let place = Place { forme, ..m.place };
        let sm = m.sm.clone();
        sm.disk.put_meta(PLACE, &place).map_err(raft_err)?;
        drop(m);
        let m = self
            .moteur
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(m) = m {
            // Rien de l'ancien moteur ne doit plus écrire : ses tâches
            // tiennent le magasin par `meta`.
            let _ = m.raft.shutdown().await;
            drop(m);
            for _ in 0..500 {
                if Arc::strong_count(&sm.meta) == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        self.monter(sm, place).await
    }

    /// Devient une copie vierge, de numéro `id`, à remplir par le maître. L'état
    /// d'une machine seule est mis de côté pour [`StateNode::revenir_seule`] ;
    /// une ancienne copie est supprimée.
    pub async fn copie_neuve(&self, id: u64, temoin: bool) -> Result<(), StateError> {
        let _seul = self.bascule.write().await;
        let seule = self.moteur()?.place.forme == Forme::Seule;
        let preparer = || -> Result<(), StateError> {
            let neuf = neuf(&self.dossier);
            supprimer(&neuf).map_err(|e| storage(&neuf, e))?;
            let place = Place {
                id,
                forme: Forme::Cluster { temoin },
            };
            let disk = ouvrir_disque(&neuf)?;
            disk.put_meta(PLACE, &place)
                .and_then(|()| disk.put_meta(PARTIELLE, &true))
                .map_err(|e| storage(&neuf, e))
        };
        preparer()?;
        drop(self.arreter().await?);
        let ancien = if seule { avant } else { vieux }(&self.dossier);
        let remplacer = || {
            supprimer(&ancien)?;
            deplacer(&self.dossier, &ancien)?;
            deplacer(&neuf(&self.dossier), &self.dossier)?;
            supprimer(&vieux(&self.dossier))
        };
        let fait = remplacer().map_err(|e| storage(&self.dossier, e));
        self.rouvrir(id, fait).await
    }

    /// Cette copie est entière si elle a appliqué l'entrée `derniere`, la
    /// dernière du maître. Avant, ce qu'elle dit des services est ancien ou
    /// incomplet : voir [`StateNode::placement`].
    pub fn completer(&self, derniere: u64) -> Result<(), StateError> {
        let m = self.moteur()?;
        if !self.partielle.load(Ordering::SeqCst) || self.vue()?.appliquee < derniere {
            return Ok(());
        }
        m.sm.disk.put_meta(PARTIELLE, &false).map_err(raft_err)?;
        self.partielle.store(false, Ordering::SeqCst);
        self.placements.send_replace(());
        Ok(())
    }

    /// Vrai tant qu'une copie neuve n'a pas tout reçu.
    pub fn partielle(&self) -> bool {
        self.partielle.load(Ordering::SeqCst)
    }

    /// Reprend l'état d'avant le cluster ; faux s'il n'y en a pas, et alors
    /// rien ne change.
    pub async fn revenir_seule(&self) -> Result<bool, StateError> {
        let _seul = self.bascule.write().await;
        let source = avant(&self.dossier);
        if !source.exists() {
            return Ok(false);
        }
        drop(self.arreter().await?);
        let remplacer = || {
            supprimer(&neuf(&self.dossier))?;
            supprimer(&vieux(&self.dossier))?;
            deplacer(&self.dossier, &vieux(&self.dossier))?;
            deplacer(&source, &self.dossier)?;
            supprimer(&vieux(&self.dossier))
        };
        let fait = remplacer().map_err(|e| storage(&self.dossier, e));
        self.rouvrir(1, fait).await.map(|()| true)
    }

    /// Repart de cette copie avec cette machine pour seul votant, quand la
    /// majorité est perdue pour de bon. `r`, le registre du nouveau cluster, et
    /// `cmds` y sont écrits d'un même geste.
    ///
    /// Les anciennes machines ne doivent plus pouvoir joindre celle-ci : elles
    /// lui rendraient leur journal.
    pub async fn repartir(&self, r: &Registre, cmds: Vec<Command>) -> Result<(), StateError> {
        let _seul = self.bascule.write().await;
        let place = self.moteur()?.place;
        drop(self.arreter().await?);
        let fait = {
            // À part : l'état en mémoire reste visible pendant ce temps.
            let vide = Arc::new(RwLock::new(Store::new(Bus::new(1))));
            let cmds = std::iter::once(r.ecriture()).chain(cmds).collect();
            ouvrir_disque(&self.dossier)
                .and_then(|disk| charger(disk, vide))
                .and_then(|sm| {
                    let ecrire = sm.repartir(place.id, cmds);
                    ecrire.map_err(|e| storage(&self.dossier, e))
                })
        };
        if fait.is_ok() {
            // Celui d'avant le cluster ne doit plus pouvoir remplacer celui-ci.
            let _ = supprimer(&avant(&self.dossier));
        }
        self.rouvrir(place.id, fait).await
    }

    /// Remplace tout l'état de cette machine seule par `etat`, lu dans une copie,
    /// d'un seul geste : une coupure laisse l'ancien ou le neuf. Révisions et
    /// jetons sont repris tels quels. La machine prend le numéro `id` et la forme
    /// de celle qui a fait la copie ; dans un cluster, elle y vote seule, et
    /// [`StateNode::repartir`] retire ensuite les machines perdues.
    ///
    /// Les jetons propres à la machine sont à part : [`crate::Local::relever_epoques`].
    pub async fn installer(&self, id: u64, forme: Forme, etat: Snapshot) -> Result<(), StateError> {
        let _seul = self.bascule.write().await;
        let avant = self.moteur()?.place;
        if avant.forme != Forme::Seule {
            return Err(raft_err(
                "cette machine est dans un cluster : elle garde son état",
            ));
        }
        drop(self.arreter().await?);
        let fait = {
            // À part : l'état en mémoire reste visible pendant ce temps.
            let vide = Arc::new(RwLock::new(Store::new(Bus::new(1))));
            ouvrir_disque(&self.dossier)
                .and_then(|disk| charger(disk, vide))
                .and_then(|sm| {
                    let ecrire = enc(&Place { id, forme })
                        .and_then(|p| sm.installer(id, &[(PLACE, p)], &etat));
                    ecrire.map_err(|e| storage(&self.dossier, e))
                })
        };
        self.rouvrir(avant.id, fait).await
    }

    /// Redémarre sur le dossier en place, même si le remplacer a échoué.
    async fn rouvrir(&self, id: u64, fait: Result<(), StateError>) -> Result<(), StateError> {
        if fait.is_err() {
            reparer(&self.dossier).map_err(|e| storage(&self.dossier, e))?;
        }
        self.ouvrir(id).await?;
        self.perimee.send_replace(false);
        fait
    }

    /// Vrai quand cette copie est à refaire : [`StateNode::copie_neuve`].
    pub fn perimee(&self) -> watch::Receiver<bool> {
        self.perimee.subscribe()
    }

    /// Vrai si le maître envoie ce que cette version ne sait pas lire : la
    /// copie n'avance plus.
    pub fn incompris(&self) -> bool {
        self.incompris.load(Ordering::Relaxed)
    }

    /// Refuse, ou admet à nouveau, tout changement de l'état. Celui d'une
    /// machine qui rattache ses services ne doit plus différer de ce qu'elle a
    /// envoyé au cluster.
    pub async fn geler(&self, oui: bool) {
        // Une écriture commencée finit d'abord.
        let _seul = self.bascule.write().await;
        self.gele.store(oui, Ordering::SeqCst);
    }

    /// Où est gardé l'état d'avant le cluster.
    pub fn ancien(&self) -> PathBuf {
        avant(&self.dossier)
    }

    /// Voir [`Store::arrets_ici`].
    pub fn arrets_ici(&self, arrets: BTreeMap<String, String>) {
        let s = self.store.write();
        s.unwrap_or_else(PoisonError::into_inner).arrets_ici(arrets);
    }

    /// Répond au message d'une autre machine, transporté par [`Pairs`].
    pub async fn recevoir(&self, de: &Machine, corps: &[u8]) -> Result<Vec<u8>, String> {
        let m = self.moteur().map_err(|e| e.to_string())?;
        if m.place.forme == Forme::Seule {
            return Err("cette machine n'a pas encore de copie de l'état".into());
        }
        let appel = dec(corps)
            .ok()
            .filter(|a| match a {
                Appel::Ajout(a) => a.entries.iter().all(|e| match &e.payload {
                    EntryPayload::Normal(c) => signe::lisible(c),
                    _ => true,
                }),
                Appel::Ecrire(c) => signe::lisible(c),
                _ => true,
            })
            .ok_or("message que cette version de Ruche ne comprend pas");
        // Rien de ce qu'elle ne comprend n'entre dans son journal.
        let suivi = match &appel {
            Ok(Appel::Ajout(a)) => !a.entries.is_empty(),
            Ok(Appel::Instantane { .. }) => true,
            Ok(_) => false,
            Err(_) => true,
        };
        if suivi && de.role == Role::Confiance {
            self.incompris.store(appel.is_err(), Ordering::Relaxed);
        }
        let appel: Appel = appel?;
        if let Appel::Ecrire(c) = appel {
            let r = self.ecrire_pour(&m, de, c).await?;
            return enc(&r).map_err(|e| e.to_string());
        }
        let vote = match &appel {
            Appel::Ecrire(_) => return Err("ordre".into()),
            Appel::Ajout(a) => &a.vote,
            Appel::Vote(v) | Appel::PreVote(v) => &v.vote,
            Appel::Transfert(t) => t.from_leader(),
            Appel::Instantane { vote, .. } => vote,
        };
        if vote.leader_id.node_id != de.id {
            return Err("message au nom d'une autre machine".into());
        }
        let ancien = LogStore {
            disk: m.sm.disk.clone(),
        }
        .read_vote()
        .await
        .map_err(|e| e.to_string())?;
        if de.role == Role::Temoin {
            if !signe::actif(&self.read()) {
                return Err("un témoin ne remplit pas une copie vide".into());
            }
            let connu = ancien.map_or(0, |v| v.leader_id.term);
            if !mandat_tenable(vote.leader_id.term, connu) {
                return Err("message impossible".into());
            }
        }
        if let Appel::Ajout(a) = &appel
            && !suivies(a)
        {
            return Err("message impossible".into());
        }
        // Un maître dépassé contredit forcément la suite : Raft le lui dit.
        if ancien.is_none_or(|a| *vote >= a) {
            self.confronter(&m, de, &appel).await?;
        }
        let raft = &m.raft;
        let r = match appel {
            Appel::Ecrire(_) => return Err("ordre".into()),
            Appel::Ajout(a) => Reponse::Ajout(
                raft.append_entries(a)
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(Into::into),
            ),
            Appel::Vote(v) => Reponse::Vote(raft.vote(v).await.map_err(|e| e.to_string())?),
            Appel::PreVote(v) => Reponse::Vote(raft.pre_vote(v).await.map_err(|e| e.to_string())?),
            Appel::Transfert(t) => Reponse::Transfert(
                raft.handle_transfer_leader(t)
                    .await
                    .map_err(|e| e.to_string())?,
            ),
            Appel::Instantane {
                vote,
                meta,
                donnees,
            } => {
                let s = SnapshotOf::<TypeConfig, io::Cursor<Vec<u8>>> {
                    meta,
                    snapshot: io::Cursor::new(donnees),
                };
                let r = raft.install_full_snapshot(vote, s).await;
                Reponse::Instantane(r.map_err(|e| e.to_string())?)
            }
        };
        enc(&r).map_err(|e| e.to_string())
    }

    /// Refuse ce qu'un témoin n'a pas à envoyer, et un maître dont le journal
    /// contredit ce qui est déjà appliqué ici : il a été rétabli d'une
    /// sauvegarde. Cette copie est alors à refaire.
    async fn confronter(&self, m: &Moteur, de: &Machine, appel: &Appel) -> Result<(), String> {
        let temoin = de.role == Role::Temoin;
        let (dernier, entrees): (Option<LogIdOf<TypeConfig>>, &[EntryOf<TypeConfig>]) = match appel
        {
            Appel::Ajout(a) => (a.prev_log_id, &a.entries),
            Appel::Instantane { .. } if temoin => {
                return Err("un témoin ne remplace pas l'état d'une autre machine".into());
            }
            Appel::Instantane { meta, .. } => (meta.last_log_id, &[]),
            _ => return Ok(()),
        };
        let applique = {
            let meta = m.sm.meta.read().unwrap_or_else(PoisonError::into_inner);
            meta.last_applied.map_or(0, |l| l.index)
        };
        let premiere = dernier.map(|l| l.index);
        let Some(debut) = premiere.or(entrees.first().map(|e| e.log_id.index)) else {
            return Ok(());
        };
        let fin = entrees.last().map_or(debut, |e| e.log_id.index);
        let mut log = LogStore {
            disk: m.sm.disk.clone(),
        };
        let connues = log
            .try_get_log_entries(debut..=fin)
            .await
            .map_err(|e| e.to_string())?;
        let connue = |l: u64| connues.iter().find(|c| c.log_id.index == l);
        if temoin {
            let signes = signe::actif(&self.read());
            let interdite = |e: &&EntryOf<TypeConfig>| match &e.payload {
                EntryPayload::Blank | EntryPayload::Normal(Command::Signee { .. }) => false,
                EntryPayload::Normal(_) => signes,
                EntryPayload::Membership(_) => true,
            };
            let nouvelle = |e: &&EntryOf<TypeConfig>| connue(e.log_id.index) != Some(e);
            if entrees.iter().filter(interdite).any(|e| nouvelle(&e)) {
                return Err("un témoin ne donne pas d'ordre et ne change pas les membres".into());
            }
        }
        let contredit = dernier
            .filter(|l| l.index <= applique)
            .is_some_and(|l| connue(l.index).is_some_and(|c| c.log_id != l))
            || entrees
                .iter()
                .filter(|e| e.log_id.index <= applique)
                .any(|e| connue(e.log_id.index).is_some_and(|c| c != e));
        if !contredit {
            return Ok(());
        }
        if !temoin {
            self.perimee.send_replace(true);
        }
        Err("le journal du maître contredit cette copie".into())
    }

    /// Ce que cette machine sait du consensus.
    pub fn vue(&self) -> Result<Vue, StateError> {
        let m = self.moteur()?;
        let r = m.raft.metrics();
        let r = r.borrow_watched();
        let membres = r.membership_config.membership();
        let index = |l: &Option<LogIdOf<TypeConfig>>| l.map_or(0, |l| l.index);
        Ok(Vue {
            id: m.place.id,
            forme: m.place.forme,
            chef: r.current_leader,
            votants: membres.voter_ids().collect(),
            copies: membres.non_write_voter_ids().collect(),
            derniere: r.last_log_index.unwrap_or(0),
            appliquee: index(&r.last_applied),
            // Seule à voter, une machine est toujours d'accord avec elle-même.
            accord: match membres.voter_ids().eq([m.place.id]) {
                true => Some(Duration::ZERO),
                false => r.last_quorum_acked.map(|t| t.elapsed()),
            },
            silence: r.last_leader_contact.map(|t| t.elapsed()),
            suivis: r
                .replication
                .iter()
                .flatten()
                .map(|(id, l)| (*id, index(l)))
                .collect(),
        })
    }

    /// Chez le maître : change les machines qui votent et celles qui copient.
    /// Un votant doit déjà copier. Les autres machines sont oubliées.
    pub async fn membres(
        &self,
        votants: &BTreeSet<u64>,
        copies: &BTreeSet<u64>,
    ) -> Result<(), StateError> {
        let raft = self.moteur()?.raft;
        let vue = self.vue()?;
        let presents: BTreeSet<u64> = vue.votants.union(&vue.copies).copied().collect();
        for id in copies.union(votants).filter(|i| !presents.contains(i)) {
            let n = BasicNode {
                addr: String::new(),
            };
            raft.add_learner(*id, n, false).await.map_err(raft_err)?;
        }
        if vue.votants != *votants {
            raft.change_membership(votants.clone(), true)
                .await
                .map_err(raft_err)?;
        }
        let partis: BTreeSet<u64> = presents
            .into_iter()
            .filter(|i| !votants.contains(i) && !copies.contains(i))
            .collect();
        if !partis.is_empty() {
            raft.change_membership(ChangeMembers::RemoveNodes(partis), false)
                .await
                .map_err(raft_err)?;
        }
        Ok(())
    }

    /// Chez le maître : passe le rôle à `id`. Le résultat se lit dans [`Vue`].
    pub async fn ceder(&self, id: u64) -> Result<(), StateError> {
        let raft = self.moteur()?.raft;
        raft.trigger().transfer_leader(id).await.map_err(raft_err)
    }

    /// Demande une élection ; les autres refusent s'ils voient un maître.
    pub async fn se_presenter(&self) -> Result<(), StateError> {
        let raft = self.moteur()?.raft;
        raft.trigger().elect(true).await.map_err(raft_err)
    }

    /// Vrai si toutes les machines savent lire cette commande ; ne l'écrit pas.
    pub fn admet(&self, cmd: &Command) -> Result<(), StateError> {
        let moi = self.moteur()?.place.id;
        niveau::preparer(&self.read(), moi, cmd)?;
        Ok(())
    }

    /// Écrit une commande : validée par Raft, écrite sur disque, puis appliquée.
    ///
    /// Une nouveauté que toutes les machines savent lire monte d'abord le
    /// niveau en service ; sinon, rien n'est écrit.
    pub async fn write(&self, cmd: Command) -> Result<Applied, StateError> {
        let _en_place = self.bascule.read().await;
        if self.gele.load(Ordering::SeqCst)
            && !matches!(cmd, Command::AuditHead { .. } | Command::BumpFence { .. })
        {
            return Err(StateError::Gelee);
        }
        let moi = self.moteur()?.place.id;
        let monter = niveau::preparer(&self.read(), moi, &cmd)?;
        if let Some(m) = monter {
            self.ecrire(m).await?;
        }
        self.ecrire(cmd).await
    }

    /// Attend que tout ce que le cluster a écrit avant cet appel se lise ici.
    /// À faire avant de conclure qu'une chose absente n'a jamais existé : une
    /// copie en retard ne le sait pas. Sans effet sur une machine seule.
    pub async fn barriere(&self) -> Result<(), StateError> {
        if !self.en_cluster() {
            return Ok(());
        }
        let _seule = self.barriere.lock().await;
        let cle = format!("{BARRIERE}{}", self.vue()?.id);
        let maintenant = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // Jamais la valeur d'avant, même si l'heure a reculé.
        let avant = self.read().blob(&cle).map(<[u8]>::to_vec);
        let valeur = [maintenant, maintenant + 1]
            .map(|n| n.to_be_bytes().to_vec())
            .into_iter()
            .find(|v| avant.as_ref() != Some(v))
            .unwrap_or_default();
        let ordre = Command::PutBlob {
            key: cle.clone(),
            value: valeur.clone(),
        };
        self.write(ordre).await?;
        // Écrit ne veut pas dire lu ici : seule cette valeur le prouve.
        let limite = tokio::time::Instant::now() + self.opts.election / 3;
        while self.read().blob(&cle) != Some(&valeur[..]) {
            if tokio::time::Instant::now() > limite {
                return Err(raft_err("la copie de cette machine est en retard"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    async fn ecrire(&self, cmd: Command) -> Result<Applied, StateError> {
        if !signe::actif(&self.read()) {
            match self.proposer(cmd.clone()).await? {
                // Le cluster vient de naître : à signer.
                Applied::Refusee(Refus::NonSigne) => {}
                r => return Ok(r),
            }
        }
        if self.temoin()? {
            return Err(StateError::Temoin);
        }
        let mut suite = self.suite.lock().await;
        loop {
            let signee = {
                let identite = self
                    .identite
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
                    .ok_or_else(|| raft_err("clé de cette machine absente"))?;
                let id = self.moteur()?.place.id;
                let store = self.read();
                *suite = signe::derniere_suite(&store, id).max(*suite) + 1;
                signe::signer(&store, &identite, id, *suite, &cmd).map_err(raft_err)?
            };
            match self.transmettre(signee).await? {
                // Numéro pris par un ordre d'avant un redémarrage.
                Applied::Refusee(Refus::Suite) => {}
                Applied::Refusee(r) => return Err(StateError::Refusee(r)),
                r => return Ok(r),
            }
        }
    }

    /// Ce que cette machine fait tourner. `etat` : le sien.
    pub fn placement(&self, etat: &Store) -> Placement {
        let Ok(place) = self.moteur().map(|m| m.place) else {
            return Placement::Inconnu;
        };
        match (place.forme, Registre::lire(etat)) {
            (Forme::Seule, _) => Placement::Seule,
            (_, Some(registre)) if !self.partielle() => Placement::Cluster {
                moi: place.id,
                registre,
            },
            _ => Placement::Inconnu,
        }
    }

    /// Annonce que le placement a pu devenir connu, ou changer avec la forme de cette
    /// machine. Un registre qui change n'est pas annoncé.
    pub fn placement_change(&self) -> watch::Receiver<()> {
        self.placements.subscribe()
    }

    /// Vrai si l'état est copié entre plusieurs machines.
    pub fn en_cluster(&self) -> bool {
        (self.moteur()).is_ok_and(|m| m.place.forme != Forme::Seule)
    }

    /// Dernière entrée du journal d'audit de cette machine que l'état connaît.
    pub fn tete_audit(&self) -> Option<(u64, [u8; 32])> {
        let id = self.moteur().ok()?.place.id;
        let etat = self.read();
        let ici = (self.en_cluster()).then(|| lire_tete(&etat, id)).flatten();
        // Celle d'avant le cluster appartient à la machine qui l'a créé.
        ici.or_else(|| {
            etat.audit_head()
                .filter(|_| self.placement(&etat).ici(None))
        })
    }

    /// Celle du journal d'une autre machine du cluster.
    pub fn tete_audit_de(&self, id: u64) -> Option<(u64, [u8; 32])> {
        lire_tete(&self.read(), id)
    }

    /// Inscrit la dernière entrée du journal d'audit de cette machine. Un
    /// témoin ne donne pas d'ordre : le maître l'inscrit pour lui.
    pub async fn inscrire_audit(&self, seq: u64, hash: [u8; 32]) -> Result<(), StateError> {
        let tete = Command::AuditHead { seq, hash };
        if !self.en_cluster() {
            return self.write(tete).await.map(drop);
        }
        let v = self.vue()?;
        if !self.temoin()? {
            return self.write(ecrire_tete(v.id, seq, hash)).await.map(drop);
        }
        let chef = v.chef.ok_or(StateError::SansMajorite)?;
        if chef == v.id {
            return Err(StateError::Temoin);
        }
        let a = Appel::Ecrire(tete);
        let r = self.reseau.appeler(chef, &a, self.opts.election / 3).await;
        r.map(drop).map_err(raft_err)
    }

    /// Vrai si cette machine n'a ni clé maître ni ordre à donner.
    pub fn est_temoin(&self) -> bool {
        self.temoin().unwrap_or(false)
    }

    fn temoin(&self) -> Result<bool, StateError> {
        Ok(self.moteur()?.place.forme == Forme::Cluster { temoin: true })
    }

    /// Fait écrire un ordre signé par le maître, quel qu'il soit, puis attend
    /// de le voir appliqué ici. Le renvoyer ne l'applique pas deux fois.
    async fn transmettre(&self, ordre: Command) -> Result<Applied, StateError> {
        let limite = tokio::time::Instant::now() + self.opts.election / 3;
        let mut envoye = false;
        loop {
            let v = self.vue()?;
            let essai = async {
                match v.chef {
                    Some(c) if c == v.id => {
                        envoye |= v.accord.is_some_and(|a| a < self.opts.election / 5);
                        if !envoye {
                            return None;
                        }
                        let r = self.moteur().ok()?.raft.client_write(ordre.clone()).await;
                        r.ok().map(|r| (r.log_id.index, r.data))
                    }
                    Some(c) => {
                        envoye = true;
                        let a = Appel::Ecrire(ordre.clone());
                        match self.reseau.appeler(c, &a, self.reseau.delai).await {
                            Ok(Reponse::Ecrite(i, r)) => Some((i, r)),
                            _ => None,
                        }
                    }
                    None => None,
                }
            };
            match tokio::time::timeout_at(limite, essai).await {
                Ok(Some((entree, r))) => {
                    // Écrit : ne pas le lire encore ici n'est pas un échec.
                    let raft = self.moteur()?.raft;
                    let _ = raft
                        .wait(Some(self.opts.election / 3))
                        .applied_index_at_least(Some(entree), "écriture lue ici")
                        .await;
                    return Ok(r);
                }
                Ok(None) if tokio::time::Instant::now() < limite => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                _ if envoye => return Err(StateError::ResultatInconnu),
                _ => return Err(StateError::SansMajorite),
            }
        }
    }

    /// Écrit, si cette machine est le maître, l'ordre signé d'une autre.
    async fn ecrire_pour(&self, m: &Moteur, de: &Machine, c: Command) -> Result<Reponse, String> {
        match &c {
            Command::AuditHead { seq, hash } => {
                {
                    let faites = self.inscriptions.lock();
                    let mut faites = faites.unwrap_or_else(PoisonError::into_inner);
                    let avant = faites.get(&de.id);
                    if avant.is_some_and(|t| t.elapsed() < RYTHME_AUDIT) {
                        return Err("trop d'inscriptions à la fois".into());
                    }
                    faites.insert(de.id, std::time::Instant::now());
                }
                let connue = lire_tete(&self.read(), de.id);
                if connue.is_some_and(|(s, h)| s > *seq || s == *seq && h != *hash) {
                    return Err("journal d'audit plus court ou autre qu'avant".into());
                }
                let r = self.write(ecrire_tete(de.id, *seq, *hash)).await;
                return r.map(|r| Reponse::Ecrite(0, r)).map_err(|e| e.to_string());
            }
            Command::Signee { par, .. } if *par == de.id && de.role == Role::Confiance => {}
            _ => return Err("ordre qui ne vient pas de son auteur".into()),
        }
        let r = tokio::time::timeout(self.reseau.delai, m.raft.client_write(c))
            .await
            .map_err(|_| "pas d'accord de la majorité")?
            .map_err(|e| e.to_string())?;
        Ok(Reponse::Ecrite(r.log_id.index, r.data))
    }

    async fn proposer(&self, cmd: Command) -> Result<Applied, StateError> {
        let debut = tokio::time::Instant::now();
        loop {
            let m = self.moteur()?;
            let e = match m.raft.client_write(cmd.clone()).await {
                Ok(r) => return Ok(r.data),
                Err(e) => e,
            };
            // À peine élu, un maître refuse le temps de s'installer.
            let installation = e
                .forward_to_leader()
                .is_some_and(|f| f.leader_id.is_none_or(|l| l == m.place.id));
            if !installation || debut.elapsed() > INSTALLATION {
                return Err(raft_err(e));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Lecture en mémoire.
    ///
    /// # Panics
    /// Si une écriture a paniqué en tenant le verrou (bogue interne).
    ///
    /// Dans les essais, relire pendant une lecture panique aussi : si une
    /// écriture attend entre les deux, Ruche se fige.
    pub fn read(&self) -> Lecture<'_> {
        let store = Arc::as_ptr(&self.store) as usize;
        #[cfg(debug_assertions)]
        LUS.with_borrow_mut(|lus| {
            assert!(!lus.contains(&store), "état relu pendant qu'il est lu");
            lus.push(store);
        });
        Lecture {
            garde: self.store.read().expect("verrou de l'état empoisonné"),
            store,
        }
    }

    /// Le bus des abonnés.
    pub fn bus(&self) -> Bus {
        self.read().bus().clone()
    }

    /// Attend que tout le journal soit appliqué (utile juste après l'ouverture).
    pub async fn wait_applied(&self, timeout: Duration) -> Result<(), StateError> {
        let m = self.moteur()?;
        if m.place.forme != Forme::Seule && !self.seul_votant()? {
            // Le reste du journal attend l'accord des autres machines.
            return Ok(());
        }
        let last = m.raft.metrics().borrow_watched().last_log_index;
        m.raft
            .wait(Some(timeout))
            .applied_index_at_least(last, "journal appliqué")
            .await
            .map(|_| ())
            .map_err(|e| StateError::Raft(e.to_string()))
    }

    /// Ne garde sur disque que l'état courant : les valeurs remplacées
    /// quittent le journal, l'instantané et les pages libres du fichier.
    pub async fn forget_past(&self) -> Result<(), StateError> {
        let _en_place = self.bascule.read().await;
        let moteur = self.moteur()?;
        let raft = |e: &dyn fmt::Display| StateError::Raft(e.to_string());
        let target = {
            let m = moteur.raft.metrics();
            let m = m.borrow_watched();
            m.last_applied.as_ref().map_or(0, |l| l.index)
        };
        let mut tries = 0;
        loop {
            // Ignorée si un instantané plus ancien est en cours : on redemande.
            let asked = moteur.raft.trigger().snapshot().await;
            asked.map_err(|e| raft(&e))?;
            let done = moteur
                .raft
                .wait(Some(Duration::from_secs(5)))
                .metrics(
                    |m| m.snapshot.as_ref().is_some_and(|l| l.index >= target),
                    "instantané",
                )
                .await;
            tries += 1;
            match done {
                Ok(_) => break,
                Err(e) if tries == 3 => return Err(raft(&e)),
                Err(_) => {}
            }
        }
        let purge = moteur.raft.trigger().purge_log(target).await;
        purge.map_err(|e| raft(&e))?;
        moteur
            .raft
            .wait(Some(Duration::from_secs(10)))
            .metrics(
                |m| m.purged.as_ref().is_some_and(|l| l.index >= target),
                "journal purgé",
            )
            .await
            .map_err(|e| raft(&e))?;
        moteur
            .sm
            .disk
            .rewrite()
            .map_err(|e| raft(&format!("réécriture du fichier d'état : {e}")))
    }

    /// Statistiques disque.
    pub fn disk_stats(&self) -> Result<DiskStats, StateError> {
        let wrap = |e: io::Error| StateError::Raft(e.to_string());
        let disk = self.moteur()?.sm.disk;
        let snapshot_present = disk
            .get_meta::<StoredSnapshot>("snapshot")
            .map_err(wrap)?
            .is_some();
        let db = disk.db();
        let tx = db.begin_read().map_err(|e| wrap(io_err(e)))?;
        let t = tx.open_table(LOG).map_err(|e| wrap(io_err(e)))?;
        let log_entries = t.len().map_err(|e| wrap(io_err(e)))?;
        Ok(DiskStats {
            log_entries,
            snapshot_present,
            commits: disk.commits.load(Ordering::Relaxed),
        })
    }

    /// Arrêt propre : attend que les tâches Raft aient relâché le fichier d'état.
    pub async fn shutdown(self) {
        let _ = self.arreter().await;
    }
}

#[cfg(test)]
mod tests {
    use openraft::entry::RaftEntry;
    use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
    use openraft::raft::{AppendEntriesRequest, StreamAppendError};
    use ruche_lien::ClePublique;

    use super::*;

    fn machine(id: u64, role: Role) -> Machine {
        Machine {
            id,
            nom: format!("m{id}").parse().unwrap(),
            cle: ClePublique::depuis([id as u8; 32]),
            role,
            adresses: vec![],
        }
    }

    async fn noeud(d: &tempfile::TempDir) -> StateNode {
        let o = Options {
            election: Duration::from_secs(15),
            ..Options::default()
        };
        StateNode::open(&d.path().join("state"), 1, o)
            .await
            .unwrap()
    }

    fn entree(mandat: u64, de: u64, i: u64, c: Option<&str>) -> EntryOf<TypeConfig> {
        let v = VoteOf::<TypeConfig>::new_committed(mandat, de);
        let mut e = EntryOf::<TypeConfig>::new_blank(openraft::LogId::new(v.leader_id, i));
        if let Some(cle) = c {
            e.payload = EntryPayload::Normal(Command::PutBlob {
                key: cle.into(),
                value: vec![1],
            });
        }
        e
    }

    /// Message d'un maître : tout ce qu'il envoie est confirmé.
    fn ajout(
        mandat: u64,
        de: u64,
        avant: Option<EntryOf<TypeConfig>>,
        entrees: Vec<EntryOf<TypeConfig>>,
    ) -> Vec<u8> {
        let avant = avant.map(|e| e.log_id);
        let r = AppendEntriesRequest {
            vote: VoteOf::<TypeConfig>::new_committed(mandat, de),
            prev_log_id: avant,
            leader_commit: entrees.last().map(|e| e.log_id).or(avant),
            entries: entrees,
        };
        enc(&Appel::Ajout(r)).unwrap()
    }

    async fn applique(n: &StateNode, i: u64) {
        let raft = n.moteur().unwrap().raft;
        raft.wait(Some(Duration::from_secs(5)))
            .applied_index_at_least(Some(i), "essai")
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_message_of_the_old_master_erases_nothing() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        n.copie_neuve(2, false).await.unwrap();
        let (m1, m3) = (machine(1, Role::Confiance), machine(3, Role::Confiance));
        let debut = vec![entree(5, 1, 0, None), entree(5, 1, 1, Some("debut"))];
        n.recevoir(&m1, &ajout(5, 1, None, debut)).await.unwrap();
        let avant = || Some(entree(5, 1, 1, None));
        let gardee = vec![entree(6, 3, 2, Some("gardee"))];
        n.recevoir(&m3, &ajout(6, 3, avant(), gardee))
            .await
            .unwrap();
        applique(&n, 2).await;
        let perdue = vec![entree(5, 1, 2, Some("perdue"))];
        let r = n.recevoir(&m1, &ajout(5, 1, avant(), perdue)).await;
        assert!(!*n.perimee().borrow(), "copie à refaire");
        let r: Reponse = dec(&r.unwrap()).unwrap();
        assert!(matches!(
            r,
            Reponse::Ajout(Err(StreamAppendError::HigherVote(_)))
        ));
        assert!(n.read().blob("gardee").is_some());
        // Un maître d'aujourd'hui qui contredit la copie a, lui, été rétabli.
        let autre = vec![entree(7, 1, 2, Some("autre"))];
        let r = n.recevoir(&m1, &ajout(7, 1, avant(), autre)).await;
        assert!(r.is_err() && *n.perimee().borrow());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_witness_never_fills_an_empty_copy() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        n.copie_neuve(2, false).await.unwrap();
        let mut r = Registre::nouveau(
            "pirate".parse().unwrap(),
            ClePublique::depuis([9; 32]),
            vec![],
        );
        r.ajouter(
            "m2".parse().unwrap(),
            ClePublique::depuis([2; 32]),
            Role::Confiance,
            vec![],
        );
        let mut fausse = entree(1, 3, 1, None);
        fausse.payload = EntryPayload::Normal(r.fondation());
        for e in [
            vec![entree(1, 3, 0, None), fausse],
            vec![entree(1, 3, 0, None)],
        ] {
            let r = n
                .recevoir(&machine(3, Role::Temoin), &ajout(1, 3, None, e))
                .await;
            assert_eq!(r.unwrap_err(), "un témoin ne remplit pas une copie vide");
        }
        assert_eq!(n.vue().unwrap().derniere, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn absurd_messages_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        let r = Registre::nouveau("m1".parse().unwrap(), ClePublique::depuis([1; 32]), vec![]);
        n.write(r.fondation()).await.unwrap();
        n.changer_forme(Forme::Cluster { temoin: false })
            .await
            .unwrap();
        // La vue de départ tient compte de la dernière entrée.
        n.wait_applied(Duration::from_secs(5)).await.unwrap();
        let v = n.vue().unwrap();
        let heure = maintenant();
        let t = heure + 10;
        let fin = Some(entree(t, 3, v.derniere, None));
        let suite = v.derniere + 1;
        let temoin = machine(3, Role::Temoin);
        for (quoi, m) in [
            ("mandat", ajout(u64::MAX, 3, None, vec![])),
            (
                "trou",
                ajout(t, 3, None, vec![entree(t, 3, 1_000_000, None)]),
            ),
            (
                "trou",
                ajout(t, 3, fin.clone(), vec![entree(t, 3, suite + 1, None)]),
            ),
            (
                "mandat d'une entrée",
                ajout(t, 3, fin, vec![entree(u64::MAX, 3, suite, None)]),
            ),
        ] {
            let r = n.recevoir(&temoin, &m).await;
            assert_eq!(r.unwrap_err(), "message impossible", "{quoi}");
        }
        assert_eq!(
            n.vue().unwrap(),
            Vue {
                accord: Some(Duration::ZERO),
                ..v
            }
        );
    }

    #[derive(Debug)]
    struct Repond(Vec<u8>);
    impl Pairs for Repond {
        fn appeler(
            &self,
            _: u64,
            _: Vec<u8>,
            _: Duration,
        ) -> futures::future::BoxFuture<'_, Result<Vec<u8>, String>> {
            Box::pin(async { Ok(self.0.clone()) })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn absurd_answers_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        let mut r = Registre::nouveau("m1".parse().unwrap(), ClePublique::depuis([1; 32]), vec![]);
        r.ajouter(
            "m2".parse().unwrap(),
            ClePublique::depuis([2; 32]),
            Role::Temoin,
            vec![],
        );
        n.write(r.fondation()).await.unwrap();
        let envoi = AppendEntriesRequest {
            vote: VoteOf::<TypeConfig>::new_committed(5, 1),
            prev_log_id: Some(entree(5, 1, 3, None).log_id),
            entries: vec![entree(5, 1, 4, None)],
            leader_commit: None,
        };
        let rendu = async |r| {
            n.relier(Some(Arc::new(Repond(enc(&Reponse::Ajout(r)).unwrap()))));
            let mut vers = n.reseau.clone().new_client(2, &BasicNode::default()).await;
            let o = RPCOption::new(Duration::from_secs(1));
            vers.append_entries(envoi.clone(), o).await
        };
        let id = |i| entree(5, 1, i, None).log_id;
        let vote = |t| StreamAppendError::HigherVote(VoteOf::<TypeConfig>::new(t, 2));
        assert!(rendu(Ok(Some(id(4)))).await.is_ok());
        assert!(rendu(Err(vote(6))).await.is_ok());
        assert!(rendu(Err(StreamAppendError::Conflict(id(3)))).await.is_ok());
        assert!(rendu(Ok(Some(id(5)))).await.is_err());
        assert!(rendu(Err(vote(u64::MAX))).await.is_err());
        assert!(
            rendu(Err(StreamAppendError::Conflict(id(9))))
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rescued_state_is_the_only_one_left() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        n.copie_neuve(2, false).await.unwrap();
        let m1 = machine(1, Role::Confiance);
        let debut = vec![entree(5, 1, 0, None), entree(5, 1, 1, Some("cluster"))];
        n.recevoir(&m1, &ajout(5, 1, None, debut)).await.unwrap();
        applique(&n, 1).await;
        let r = Registre::nouveau("m2".parse().unwrap(), ClePublique::depuis([2; 32]), vec![]);
        n.repartir(&r, vec![]).await.unwrap();
        assert!(!n.revenir_seule().await.unwrap());
        assert!(n.read().blob("cluster").is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lone_voter_waits_for_its_journal() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        n.write(Command::Controle { numero: 1 }).await.unwrap();
        n.changer_forme(Forme::Cluster { temoin: false })
            .await
            .unwrap();
        n.shutdown().await;
        let n = noeud(&d).await;
        assert_eq!(n.vue().unwrap().chef, Some(1));
        assert!(n.seul_votant().unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_witness_cannot_flood_the_audit_heads() {
        let d = tempfile::tempdir().unwrap();
        let n = noeud(&d).await;
        n.changer_forme(Forme::Cluster { temoin: false })
            .await
            .unwrap();
        let temoin = machine(3, Role::Temoin);
        let tete = |seq| enc(&Appel::Ecrire(Command::AuditHead { seq, hash: [0; 32] })).unwrap();
        // En même temps : sur un disque lent, la première dure plus que l'attente.
        let (un, deux) = (tete(1), tete(2));
        let (un, deux) = tokio::join!(n.recevoir(&temoin, &un), n.recevoir(&temoin, &deux));
        un.unwrap();
        assert_eq!(deux.unwrap_err(), "trop d'inscriptions à la fois");
        tokio::time::sleep(RYTHME_AUDIT).await;
        n.recevoir(&temoin, &tete(2)).await.unwrap();
    }
}
