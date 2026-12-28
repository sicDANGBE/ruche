//! Journal, instantanés et machine d'état d'openraft, dans redb.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use futures::{Stream, TryStreamExt};
use openraft::alias::{EntryOf, LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf, VoteOf};
use openraft::storage::{
    EntryResponder, IOFlushed, LogState, RaftLogReader, RaftLogStorage, RaftSnapshotBuilder,
    RaftStateMachine,
};
use openraft::{BasicNode, EntryPayload, OptionalSend};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};

use crate::niveau;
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
            Command::Lot {
                objets, retires, ..
            } => write!(f, "lot +{} -{}", objets.len(), retires.len()),
            Command::Controle { numero } => write!(f, "controle {numero}"),
            Command::Signee { par, suite, .. } => write!(f, "ordre {suite} de {par}"),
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

pub(crate) const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("log");
pub(crate) const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Niveau en service, dans `meta`.
pub(crate) const META_NIVEAU: &str = "niveau";
/// Version de l'encodage des données sur disque.
const FORMAT: u8 = 2;

pub(crate) fn enc<T: Serialize>(v: &T) -> io::Result<Vec<u8>> {
    let mut out = vec![FORMAT];
    out.extend(postcard::to_stdvec(v).map_err(io::Error::other)?);
    Ok(out)
}

pub(crate) fn dec<T: for<'de> Deserialize<'de>>(b: &[u8]) -> io::Result<T> {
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
pub(crate) fn rewritten(path: &Path) -> PathBuf {
    path.with_extension("neuf")
}

pub(crate) fn discard(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn io_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

#[derive(Debug)]
pub(crate) struct Disk {
    /// Tenir la garde jusqu'à la fin de la transaction : [`Disk::rewrite`]
    /// change de fichier.
    pub(crate) db: RwLock<Database>,
    pub(crate) path: PathBuf,
    pub(crate) commits: AtomicU64,
}

impl Disk {
    pub(crate) fn db(&self) -> RwLockReadGuard<'_, Database> {
        self.db.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Recopie les données vivantes dans un fichier neuf, qui remplace
    /// l'ancien. redb ne met pas à zéro les pages qu'il libère : sans cela, une
    /// valeur remplacée resterait lisible dans le fichier et ses copies.
    pub(crate) fn rewrite(&self) -> io::Result<()> {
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

    pub(crate) fn put_meta<T: Serialize>(&self, key: &str, v: &T) -> io::Result<()> {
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

    pub(crate) fn get_meta<T: for<'de> Deserialize<'de>>(
        &self,
        key: &str,
    ) -> io::Result<Option<T>> {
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
    pub(crate) disk: Arc<Disk>,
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
pub(crate) struct SmMeta {
    pub(crate) last_applied: Option<LogIdOf<TypeConfig>>,
    pub(crate) membership: StoredMembershipOf<TypeConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoredSnapshot {
    pub(crate) meta: SnapshotMetaOf<TypeConfig>,
    pub(crate) data: Vec<u8>,
}

/// Machine d'état : applique les commandes au magasin en mémoire.
#[derive(Debug, Clone)]
pub struct StateMachine {
    pub(crate) store: Arc<RwLock<Store>>,
    pub(crate) meta: Arc<RwLock<SmMeta>>,
    pub(crate) disk: Arc<Disk>,
}

/// Vide le journal et met `contenu` à sa place, comme un instantané pris à
/// `dernier` dans un cluster dont `id` est le seul votant.
fn remplacer(
    tx: &WriteTransaction,
    id: u64,
    dernier: LogIdOf<TypeConfig>,
    contenu: &Snapshot,
    plus: &[(&str, Vec<u8>)],
) -> io::Result<()> {
    let moi = BTreeMap::from([(id, BasicNode::default())]);
    let seul = openraft::Membership::new(vec![BTreeSet::from([id])], moi);
    let seul = seul.map_err(io_err)?;
    let meta = SnapshotMetaOf::<TypeConfig> {
        last_log_id: Some(dernier),
        last_membership: StoredMembershipOf::<TypeConfig>::new(Some(dernier), seul),
    };
    let instantane = StoredSnapshot {
        meta,
        data: enc(contenu)?,
    };
    let mut log = tx.open_table(LOG).map_err(io_err)?;
    log.retain(|_, _| false).map_err(io_err)?;
    let mut t = tx.open_table(META).map_err(io_err)?;
    let niveau = niveau::lire(contenu.blob(niveau::BLOB));
    // Celui d'avant a pu être poussé au plus haut.
    let mandat = VoteOf::<TypeConfig>::new(dernier.leader_id.term, id);
    let ecrits = [
        ("snapshot", enc(&instantane)?),
        ("last_purged", enc(&dernier)?),
        ("committed", enc(&Some(dernier))?),
        (META_NIVEAU, enc(&niveau)?),
        ("vote", enc(&mandat)?),
    ];
    for (cle, v) in ecrits.iter().chain(plus) {
        t.insert(*cle, v.as_slice()).map_err(io_err)?;
    }
    Ok(())
}

impl StateMachine {
    fn niveau(&self) -> io::Result<u32> {
        let s = self.store.read();
        Ok(s.map_err(|_| io::Error::other("verrou empoisonné"))?
            .niveau())
    }

    /// Écrit le niveau en service à part, s'il a changé : une version trop
    /// ancienne le lit avant le reste, qu'elle ne comprendrait pas.
    fn noter_niveau(&self, avant: u32) -> io::Result<()> {
        let n = self.niveau()?;
        if n != avant {
            self.disk.put_meta(META_NIVEAU, &n)?;
        }
        Ok(())
    }

    /// Votants du dernier changement de membres, appliqué ou non.
    pub(crate) fn votants(&self) -> io::Result<BTreeSet<u64>> {
        let db = self.disk.db();
        let tx = db.begin_read().map_err(io_err)?;
        let t = tx.open_table(LOG).map_err(io_err)?;
        for row in t.iter().map_err(io_err)?.rev() {
            let (_, v) = row.map_err(io_err)?;
            let e: EntryOf<TypeConfig> = dec(v.value())?;
            if let EntryPayload::Membership(m) = e.payload {
                return Ok(m.voter_ids().collect());
            }
        }
        let m = self
            .meta
            .read()
            .map_err(|_| io::Error::other("verrou empoisonné"))?;
        Ok(m.membership.membership().voter_ids().collect())
    }

    /// Fait de l'état sur disque celui d'un cluster dont `id` est le seul votant,
    /// après `cmds`. Tout le journal reçu compte, même ce que la majorité n'a
    /// pas eu le temps de confirmer ici : elle l'a peut-être accepté.
    ///
    /// Une seule transaction : une coupure laisse l'ancien état ou le neuf.
    pub(crate) fn repartir(&self, id: u64, cmds: Vec<Command>) -> io::Result<()> {
        let empoisonne = || io::Error::other("verrou empoisonné");
        let vide = || io::Error::other("cette copie est vide");
        let avant = self.meta.read().map_err(|_| empoisonne())?.last_applied;
        let mut contenu = Store::new(crate::bus::Bus::new(1));
        contenu.restore(self.store.read().map_err(|_| empoisonne())?.snapshot());
        let mut dernier = avant;
        let db = self.disk.db();
        let tx = db.begin_write().map_err(io_err)?;
        {
            let log = tx.open_table(LOG).map_err(io_err)?;
            let suite = avant.map_or(0, |l| l.index + 1);
            for row in log.range(suite..).map_err(io_err)? {
                let (_, v) = row.map_err(io_err)?;
                let e: EntryOf<TypeConfig> = dec(v.value())?;
                dernier = Some(e.log_id);
                if let EntryPayload::Normal(c) = e.payload {
                    contenu.apply(c);
                }
            }
            for c in cmds {
                contenu.appliquer(c);
            }
        }
        remplacer(&tx, id, dernier.ok_or_else(vide)?, &contenu.snapshot(), &[])?;
        tx.commit().map_err(io_err)?;
        self.disk.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Remplace l'état sur disque par `contenu`, avec `id` pour seul votant ;
    /// `plus` va dans `meta`. Une seule transaction, comme [`StateMachine::repartir`].
    pub(crate) fn installer(
        &self,
        id: u64,
        plus: &[(&str, Vec<u8>)],
        contenu: &Snapshot,
    ) -> io::Result<()> {
        let meta = self.meta.read();
        let mut dernier = meta
            .map_err(|_| io::Error::other("verrou empoisonné"))?
            .last_applied;
        let db = self.disk.db();
        let tx = db.begin_write().map_err(io_err)?;
        {
            let log = tx.open_table(LOG).map_err(io_err)?;
            if let Some((_, v)) = log.last().map_err(io_err)? {
                dernier = Some(dec::<EntryOf<TypeConfig>>(v.value())?.log_id);
            }
        }
        let dernier = dernier.ok_or_else(|| io::Error::other("ce nœud n'a jamais démarré"))?;
        remplacer(&tx, id, dernier, contenu, plus)?;
        tx.commit().map_err(io_err)?;
        self.disk.commits.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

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
                let niveau = self.niveau()?;
                let r = match entry.payload {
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
                };
                self.noter_niveau(niveau)?;
                r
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
        self.noter_niveau(0)?;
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
