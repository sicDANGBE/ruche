//! Nœud d'état : openraft + journal et instantanés redb + magasin en mémoire.
//!
//! Le mode « une VM » est un cluster Raft à un seul membre : même code qu'en
//! multi-nœud, seul le réseau est vide.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::Duration;

use futures::{Stream, TryStreamExt};
use openraft::alias::{EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf};
use openraft::error::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::RPCOption;
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft::storage::{
    EntryResponder, IOFlushed, LogState, RaftLogReader, RaftLogStorage, RaftSnapshotBuilder,
    RaftStateMachine,
};
use openraft::{
    AnyError, BasicNode, EntryPayload, OptionalSend, Raft, RaftNetworkFactory, RaftNetworkV2,
    ServerState, SnapshotPolicy,
};
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::bus::Bus;
use crate::store::{Applied, Command, Snapshot, Store};

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Put(o) => write!(f, "put {}", o.key()),
            Command::Delete(k) => write!(f, "delete {k}"),
            Command::BumpFence { volume } => {
                write!(
                    f,
                    "fence {}/{}/{}",
                    volume.namespace, volume.service, volume.volume
                )
            }
            Command::AuditHead { seq, .. } => write!(f, "audit-head {seq}"),
            Command::PutBlob { key, .. } => write!(f, "blob {key}"),
            Command::PutBlobs(all) => write!(f, "blobs {}", all.len()),
        }
    }
}

openraft::declare_raft_types!(
    /// Types Raft de Ruche.
    pub TypeConfig:
        D = Command,
        R = Applied,
        Node = BasicNode,
);

const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("log");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const FILE: &str = "raft.redb";
/// Version de l'encodage des données sur disque.
const FORMAT: u8 = 2;

/// Réglages du nœud d'état.
#[derive(Debug, Clone)]
pub struct Options {
    /// Instantané toutes les N entrées (10 000 par défaut).
    pub snapshot_every: u64,
    /// Délai maximal pour devenir chef au démarrage.
    pub leader_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            snapshot_every: 10_000,
            leader_timeout: Duration::from_secs(10),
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

fn enc<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    let mut out = vec![FORMAT];
    out.extend(postcard::to_stdvec(v).map_err(io::Error::other)?);
    Ok(out)
}

fn dec<T: for<'de> Deserialize<'de>>(b: &[u8]) -> io::Result<T> {
    match b.split_first() {
        Some((&FORMAT, rest)) => {
            postcard::from_bytes(rest).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "version d'encodage inconnue",
        )),
    }
}

/// Fichier en cours de réécriture, à côté de `path`.
fn rewritten(path: &Path) -> PathBuf {
    path.with_extension("neuf")
}

fn discard(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn io_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

#[derive(Debug)]
struct Disk {
    /// Tenir la garde jusqu'à la fin de la transaction : [`Disk::rewrite`]
    /// change de fichier.
    db: RwLock<Database>,
    path: PathBuf,
    commits: AtomicU64,
}

impl Disk {
    fn db(&self) -> RwLockReadGuard<'_, Database> {
        self.db.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Recopie les données vivantes dans un fichier neuf, qui remplace
    /// l'ancien. redb ne met pas à zéro les pages qu'il libère : sans cela, une
    /// valeur remplacée resterait lisible dans le fichier et ses copies.
    fn rewrite(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let mut db = self.db.write().unwrap_or_else(|e| e.into_inner());
        let new_path = rewritten(&self.path);
        discard(&new_path)?;
        let new = Database::create(&new_path).map_err(io_err)?;
        {
            let from = db.begin_read().map_err(io_err)?;
            let to = new.begin_write().map_err(io_err)?;
            {
                let mut t = to.open_table(LOG).map_err(io_err)?;
                for row in from
                    .open_table(LOG)
                    .map_err(io_err)?
                    .iter()
                    .map_err(io_err)?
                {
                    let (k, v) = row.map_err(io_err)?;
                    t.insert(k.value(), v.value()).map_err(io_err)?;
                }
                let mut t = to.open_table(META).map_err(io_err)?;
                for row in from
                    .open_table(META)
                    .map_err(io_err)?
                    .iter()
                    .map_err(io_err)?
                {
                    let (k, v) = row.map_err(io_err)?;
                    t.insert(k.value(), v.value()).map_err(io_err)?;
                }
            }
            to.commit().map_err(io_err)?;
        }
        let mut old = std::fs::OpenOptions::new().write(true).open(&self.path)?;
        std::fs::rename(&new_path, &self.path)?;
        *db = new;
        drop(db);
        if let Some(dir) = self.path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        // Au mieux : un SSD peut garder l'ancien contenu ailleurs. Un fichier
        // encore nommé (copie par lien) n'est pas à nous.
        let m = old.metadata()?;
        if m.nlink() == 0 {
            io::copy(&mut io::Read::take(io::repeat(0), m.len()), &mut old)?;
            old.sync_all()?;
        }
        Ok(())
    }

    fn put_meta<T: Serialize>(&self, key: &str, v: &T) -> io::Result<()> {
        let db = self.db();
        let tx = db.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(META).map_err(io_err)?;
            t.insert(key, enc(v)?.as_slice()).map_err(io_err)?;
        }
        tx.commit().map_err(io_err)?;
        self.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn get_meta<T: for<'de> Deserialize<'de>>(&self, key: &str) -> io::Result<Option<T>> {
        let db = self.db();
        let tx = db.begin_read().map_err(io_err)?;
        let t = tx.open_table(META).map_err(io_err)?;
        match t.get(key).map_err(io_err)? {
            Some(v) => dec(v.value()).map(Some),
            None => Ok(None),
        }
    }
}

/// Journal Raft dans redb.
#[derive(Debug, Clone)]
pub struct LogStore {
    disk: Arc<Disk>,
}

impl RaftLogReader<TypeConfig> for LogStore {
    async fn try_get_log_entries<
        RB: std::ops::RangeBounds<u64> + Clone + fmt::Debug + OptionalSend,
    >(
        &mut self,
        range: RB,
    ) -> Result<Vec<EntryOf<TypeConfig>>, io::Error> {
        let db = self.disk.db();
        let tx = db.begin_read().map_err(io_err)?;
        let t = tx.open_table(LOG).map_err(io_err)?;
        let mut out = Vec::new();
        use std::ops::Bound;
        let start = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s.saturating_add(1),
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(&e) => e,
            Bound::Excluded(&0) => return Ok(Vec::new()),
            Bound::Excluded(&e) => e - 1,
            Bound::Unbounded => u64::MAX,
        };
        if start > end {
            return Ok(Vec::new());
        }
        for row in t.range(start..=end).map_err(io_err)? {
            let (_, v) = row.map_err(io_err)?;
            out.push(dec(v.value())?);
        }
        Ok(out)
    }

    async fn read_vote(&mut self) -> Result<Option<VoteOf<TypeConfig>>, io::Error> {
        self.disk.get_meta("vote")
    }
}

impl RaftLogStorage<TypeConfig> for LogStore {
    type LogReader = Self;

    async fn get_log_state(&mut self) -> Result<LogState<TypeConfig>, io::Error> {
        let last_purged: Option<LogIdOf<TypeConfig>> = self.disk.get_meta("last_purged")?;
        let db = self.disk.db();
        let tx = db.begin_read().map_err(io_err)?;
        let t = tx.open_table(LOG).map_err(io_err)?;
        let last = match t.last().map_err(io_err)? {
            Some((_, v)) => {
                let e: EntryOf<TypeConfig> = dec(v.value())?;
                Some(e.log_id)
            }
            None => last_purged,
        };
        Ok(LogState {
            last_purged_log_id: last_purged,
            last_log_id: last,
        })
    }

    async fn get_log_reader(&mut self) -> Self::LogReader {
        self.clone()
    }

    async fn save_vote(&mut self, vote: &VoteOf<TypeConfig>) -> Result<(), io::Error> {
        self.disk.put_meta("vote", vote)
    }

    async fn save_committed(
        &mut self,
        committed: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        self.disk.put_meta("committed", &committed)
    }

    async fn read_committed(&mut self) -> Result<Option<LogIdOf<TypeConfig>>, io::Error> {
        Ok(self
            .disk
            .get_meta::<Option<LogIdOf<TypeConfig>>>("committed")?
            .flatten())
    }

    async fn append<I>(
        &mut self,
        entries: I,
        callback: IOFlushed<TypeConfig>,
    ) -> Result<(), io::Error>
    where
        I: IntoIterator<Item = EntryOf<TypeConfig>> + OptionalSend,
    {
        // Un seul fsync pour tout le lot que openraft nous confie.
        let res = (|| {
            let db = self.disk.db();
            let tx = db.begin_write().map_err(io_err)?;
            {
                let mut t = tx.open_table(LOG).map_err(io_err)?;
                for e in entries {
                    t.insert(e.log_id.index, enc(&e)?.as_slice())
                        .map_err(io_err)?;
                }
            }
            tx.commit().map_err(io_err)?;
            self.disk.commits.fetch_add(1, Ordering::Relaxed);
            Ok::<_, io::Error>(())
        })();
        match res {
            Ok(()) => {
                callback.io_completed(Ok(()));
                Ok(())
            }
            Err(e) => {
                callback.io_completed(Err(io::Error::new(e.kind(), e.to_string())));
                Err(e)
            }
        }
    }

    async fn truncate_after(
        &mut self,
        last_log_id: Option<LogIdOf<TypeConfig>>,
    ) -> Result<(), io::Error> {
        let start = last_log_id.map_or(0, |l| l.index + 1);
        let db = self.disk.db();
        let tx = db.begin_write().map_err(io_err)?;
        {
            let mut t = tx.open_table(LOG).map_err(io_err)?;
            t.retain_in(start.., |_, _| false).map_err(io_err)?;
        }
        tx.commit().map_err(io_err)?;
        self.disk.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn purge(&mut self, log_id: LogIdOf<TypeConfig>) -> Result<(), io::Error> {
        let db = self.disk.db();
        let tx = db.begin_write().map_err(io_err)?;
        {
            let mut m = tx.open_table(META).map_err(io_err)?;
            m.insert("last_purged", enc(&log_id)?.as_slice())
                .map_err(io_err)?;
            let mut t = tx.open_table(LOG).map_err(io_err)?;
            t.retain_in(..=log_id.index, |_, _| false).map_err(io_err)?;
        }
        tx.commit().map_err(io_err)?;
        self.disk.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SmMeta {
    last_applied: Option<LogIdOf<TypeConfig>>,
    membership: StoredMembershipOf<TypeConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredSnapshot {
    meta: SnapshotMetaOf<TypeConfig>,
    data: Vec<u8>,
}

/// Machine d'état : applique les commandes au magasin en mémoire.
#[derive(Debug, Clone)]
pub struct StateMachine {
    store: Arc<RwLock<Store>>,
    meta: Arc<RwLock<SmMeta>>,
    disk: Arc<Disk>,
}

impl StateMachine {
    fn data_bytes(&self) -> io::Result<(SnapshotMetaOf<TypeConfig>, Vec<u8>)> {
        let snap: Snapshot = self
            .store
            .read()
            .map_err(|_| io::Error::other("verrou empoisonné"))?
            .snapshot();
        let m = self
            .meta
            .read()
            .map_err(|_| io::Error::other("verrou empoisonné"))?;
        let meta = SnapshotMetaOf::<TypeConfig> {
            last_log_id: m.last_applied,
            last_membership: m.membership.clone(),
        };
        Ok((meta, enc(&snap)?))
    }
}

impl RaftSnapshotBuilder<TypeConfig> for StateMachine {
    type SnapshotData = Cursor<Vec<u8>>;

    async fn build_snapshot(
        &mut self,
    ) -> Result<SnapshotOf<TypeConfig, Cursor<Vec<u8>>>, io::Error> {
        let (meta, data) = self.data_bytes()?;
        self.disk.put_meta(
            "snapshot",
            &StoredSnapshot {
                meta: meta.clone(),
                data: data.clone(),
            },
        )?;
        Ok(SnapshotOf::<TypeConfig, Cursor<Vec<u8>>> {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

impl RaftStateMachine<TypeConfig> for StateMachine {
    type SnapshotData = Cursor<Vec<u8>>;
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<TypeConfig>>, StoredMembershipOf<TypeConfig>), io::Error> {
        let m = self
            .meta
            .read()
            .map_err(|_| io::Error::other("verrou empoisonné"))?;
        Ok((m.last_applied, m.membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<TypeConfig>, io::Error>> + Unpin + OptionalSend,
    {
        while let Some((entry, responder)) = entries.try_next().await? {
            let response = {
                let mut m = self
                    .meta
                    .write()
                    .map_err(|_| io::Error::other("verrou empoisonné"))?;
                m.last_applied = Some(entry.log_id);
                match entry.payload {
                    EntryPayload::Blank => Applied::NotFound,
                    EntryPayload::Normal(cmd) => self
                        .store
                        .write()
                        .map_err(|_| io::Error::other("verrou empoisonné"))?
                        .apply(cmd),
                    EntryPayload::Membership(mem) => {
                        m.membership =
                            StoredMembershipOf::<TypeConfig>::new(Some(entry.log_id), mem);
                        Applied::NotFound
                    }
                }
            };
            if let Some(r) = responder {
                r.send(response);
            }
        }
        Ok(())
    }

    async fn try_create_snapshot_builder(&mut self, _force: bool) -> Option<Self::SnapshotBuilder> {
        Some(self.clone())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<TypeConfig>,
        snapshot: Self::SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let snap: Snapshot = dec(&data)?;
        self.store
            .write()
            .map_err(|_| io::Error::other("verrou empoisonné"))?
            .restore(snap);
        {
            let mut m = self
                .meta
                .write()
                .map_err(|_| io::Error::other("verrou empoisonné"))?;
            m.last_applied = meta.last_log_id;
            m.membership = meta.last_membership.clone();
        }
        self.disk.put_meta(
            "snapshot",
            &StoredSnapshot {
                meta: meta.clone(),
                data,
            },
        )
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<SnapshotOf<TypeConfig, Self::SnapshotData>>, io::Error> {
        Ok(self
            .disk
            .get_meta::<StoredSnapshot>("snapshot")?
            .map(|s| SnapshotOf::<TypeConfig, Cursor<Vec<u8>>> {
                meta: s.meta,
                snapshot: Cursor::new(s.data),
            }))
    }
}

/// Réseau Raft. Au jalon 1, il n'y a qu'un membre : tout appel sortant est une erreur.
#[derive(Debug, Clone, Default)]
pub struct NoNetwork;

impl RaftNetworkFactory<TypeConfig> for NoNetwork {
    type Network = NoNetwork;

    async fn new_client(&mut self, _target: u64, _node: &BasicNode) -> Self::Network {
        NoNetwork
    }
}

fn unreachable() -> RPCError<TypeConfig> {
    RPCError::Unreachable(Unreachable::new(&AnyError::error(
        "multi-nœud non disponible au jalon 1",
    )))
}

impl RaftNetworkV2<TypeConfig> for NoNetwork {
    type SnapshotData = Cursor<Vec<u8>>;

    async fn append_entries(
        &mut self,
        _rpc: AppendEntriesRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        Err(unreachable())
    }

    async fn vote(
        &mut self,
        _rpc: VoteRequest<TypeConfig>,
        _option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        Err(unreachable())
    }

    async fn full_snapshot(
        &mut self,
        _vote: VoteOf<TypeConfig>,
        _snapshot: SnapshotOf<TypeConfig, Self::SnapshotData>,
        _cancel: impl std::future::Future<Output = ReplicationClosed> + OptionalSend + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        Err(StreamingError::Unreachable(Unreachable::new(
            &AnyError::error("multi-nœud non disponible au jalon 1"),
        )))
    }
}

/// Nœud d'état : point d'entrée des écritures (via Raft) et des lectures (en mémoire).
#[derive(Debug)]
pub struct StateNode {
    raft: Raft<TypeConfig, StateMachine>,
    store: Arc<RwLock<Store>>,
    disk: Arc<Disk>,
}

impl StateNode {
    /// Ouvre (ou crée) l'état dans `dir`. Un état vide devient un cluster à un membre.
    pub async fn open(dir: &Path, node_id: u64, opts: Options) -> Result<Self, StateError> {
        let path = dir.join(FILE);
        let storage = |e: Box<dyn std::error::Error + Send + Sync>| StateError::Storage {
            path: path.clone(),
            source: e,
        };
        std::fs::create_dir_all(dir).map_err(|e| storage(e.into()))?;
        let db = Database::create(&path).map_err(|e| storage(e.into()))?;
        {
            let tx = db.begin_write().map_err(|e| storage(e.into()))?;
            tx.open_table(LOG).map_err(|e| storage(e.into()))?;
            tx.open_table(META).map_err(|e| storage(e.into()))?;
            tx.commit().map_err(|e| storage(e.into()))?;
        }
        // Reste d'une réécriture coupée : l'ancien fichier fait foi.
        discard(&rewritten(&path)).map_err(|e| storage(e.into()))?;
        let disk = Arc::new(Disk {
            db: RwLock::new(db),
            path: path.clone(),
            commits: AtomicU64::new(0),
        });

        let store = Arc::new(RwLock::new(Store::new(Bus::new(1024))));
        let meta = Arc::new(RwLock::new(SmMeta::default()));
        if let Some(s) = disk
            .get_meta::<StoredSnapshot>("snapshot")
            .map_err(|e| storage(e.into()))?
        {
            let snap: Snapshot = dec(&s.data).map_err(|e| storage(e.into()))?;
            store
                .write()
                .map_err(|_| StateError::Raft("verrou empoisonné".into()))?
                .restore(snap);
            let mut m = meta
                .write()
                .map_err(|_| StateError::Raft("verrou empoisonné".into()))?;
            m.last_applied = s.meta.last_log_id;
            m.membership = s.meta.last_membership;
        }
        let sm = StateMachine {
            store: store.clone(),
            meta,
            disk: disk.clone(),
        };
        let log = LogStore { disk: disk.clone() };

        let config = openraft::Config {
            cluster_name: "ruche".into(),
            snapshot_policy: SnapshotPolicy::LogsSinceLast(opts.snapshot_every),
            max_in_snapshot_log_to_keep: 0,
            heartbeat_interval: 250,
            election_timeout_min: 300,
            election_timeout_max: 600,
            ..Default::default()
        }
        .validate()
        .map_err(|e| StateError::Raft(e.to_string()))?;

        let raft = Raft::new(node_id, Arc::new(config), NoNetwork, log, sm)
            .await
            .map_err(|e| StateError::Raft(e.to_string()))?;
        if !raft
            .is_initialized()
            .await
            .map_err(|e| StateError::Raft(e.to_string()))?
        {
            let mut members = BTreeMap::new();
            members.insert(
                node_id,
                BasicNode {
                    addr: String::new(),
                },
            );
            raft.initialize(members)
                .await
                .map_err(|e| StateError::Raft(e.to_string()))?;
        }
        raft.wait(Some(opts.leader_timeout))
            .state(ServerState::Leader, "devenir chef")
            .await
            .map_err(|e| StateError::Raft(e.to_string()))?;
        Ok(StateNode { raft, store, disk })
    }

    /// Écrit une commande : validée par Raft, écrite sur disque, puis appliquée.
    pub async fn write(&self, cmd: Command) -> Result<Applied, StateError> {
        self.raft
            .client_write(cmd)
            .await
            .map(|r| r.data)
            .map_err(|e| StateError::Raft(e.to_string()))
    }

    /// Lecture en mémoire.
    ///
    /// # Panics
    /// Si une écriture a paniqué en tenant le verrou (bogue interne).
    pub fn read(&self) -> RwLockReadGuard<'_, Store> {
        self.store.read().expect("verrou de l'état empoisonné")
    }

    /// Le bus des abonnés.
    pub fn bus(&self) -> Bus {
        self.read().bus().clone()
    }

    /// Attend que tout le journal soit appliqué (utile juste après l'ouverture).
    pub async fn wait_applied(&self, timeout: Duration) -> Result<(), StateError> {
        let last = {
            use openraft::async_runtime::watch::WatchReceiver;
            self.raft.metrics().borrow_watched().last_log_index
        };
        self.raft
            .wait(Some(timeout))
            .applied_index_at_least(last, "journal appliqué")
            .await
            .map(|_| ())
            .map_err(|e| StateError::Raft(e.to_string()))
    }

    /// Ne garde sur disque que l'état courant : les valeurs remplacées
    /// quittent le journal, l'instantané et les pages libres du fichier.
    pub async fn forget_past(&self) -> Result<(), StateError> {
        let raft = |e: &dyn fmt::Display| StateError::Raft(e.to_string());
        let target = {
            use openraft::async_runtime::watch::WatchReceiver;
            let m = self.raft.metrics();
            let m = m.borrow_watched();
            m.last_applied.as_ref().map_or(0, |l| l.index)
        };
        let mut tries = 0;
        loop {
            // Ignorée si un instantané plus ancien est en cours : on redemande.
            let asked = self.raft.trigger().snapshot().await;
            asked.map_err(|e| raft(&e))?;
            let done = self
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
        let purge = self.raft.trigger().purge_log(target).await;
        purge.map_err(|e| raft(&e))?;
        self.raft
            .wait(Some(Duration::from_secs(10)))
            .metrics(
                |m| m.purged.as_ref().is_some_and(|l| l.index >= target),
                "journal purgé",
            )
            .await
            .map_err(|e| raft(&e))?;
        self.disk
            .rewrite()
            .map_err(|e| raft(&format!("réécriture du fichier d'état : {e}")))
    }

    /// Statistiques disque.
    pub fn disk_stats(&self) -> Result<DiskStats, StateError> {
        let wrap = |e: io::Error| StateError::Raft(e.to_string());
        let snapshot_present = self
            .disk
            .get_meta::<StoredSnapshot>("snapshot")
            .map_err(wrap)?
            .is_some();
        let db = self.disk.db();
        let tx = db.begin_read().map_err(|e| wrap(io_err(e)))?;
        let t = tx.open_table(LOG).map_err(|e| wrap(io_err(e)))?;
        let log_entries = t.len().map_err(|e| wrap(io_err(e)))?;
        Ok(DiskStats {
            log_entries,
            snapshot_present,
            commits: self.disk.commits.load(Ordering::Relaxed),
        })
    }

    /// Arrêt propre : attend que les tâches Raft aient relâché le fichier d'état.
    pub async fn shutdown(self) {
        let _ = self.raft.shutdown().await;
        drop(self.raft);
        for _ in 0..500 {
            if Arc::strong_count(&self.disk) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
