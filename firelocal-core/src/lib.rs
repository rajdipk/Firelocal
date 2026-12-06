pub mod api;
pub mod config;
pub mod error;
#[cfg(not(target_arch = "wasm32"))]
pub mod ffi;
pub mod field_value;
pub mod index;
pub mod listener;
pub mod model;
pub mod query;
pub mod reader;
pub mod rules;
pub mod store;
#[cfg(feature = "sync")]
pub mod sync;
pub mod transaction;
pub mod validation;

use crate::config::FireLocalConfig;
use crate::field_value::process_field_values;
use crate::index::basic_index::BasicIndexProvider;
use crate::index::{IndexProvider, QueryAst};
use crate::listener::{ListenerManager, SnapshotCallback};
use crate::model::Document;
use crate::query::StructuredQuery;
use crate::rules::ast::RequestContext;
use crate::rules::RulesEngine;
use crate::store::compaction::CompactionStats;
use crate::store::io::{FileLock, StdStorage, Storage};
use crate::store::memtable::{Entry, LookupResult, Memtable};
use crate::store::sst::{SstBuilder, SstReader, SstSearchResult};
use crate::store::wal::{WalOp, WalRecord, WriteAheadLog};
#[cfg(feature = "sync")]
use crate::sync::{
    ConflictResolution, PendingChange, PendingOp, PullStats, RemoteDocument, RemoteStore,
    SyncReport,
};
use crate::transaction::{BatchOperation, Transaction, WriteBatch};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Flush the memtable to an SST once it grows past this many bytes.
pub const DEFAULT_MEMTABLE_FLUSH_BYTES: usize = 4 * 1024 * 1024;

/// Key prefix reserved for engine-internal records (e.g. the sync outbox).
/// User document paths can never start with it: Firestore reserves ids of
/// the form `__.*__`, and so does FireLocal's path validation.
pub const INTERNAL_PREFIX: &str = "__firelocal__/";

/// Prefix of the persistent sync outbox: `__firelocal__/outbox/<doc path>`.
#[cfg(feature = "sync")]
const OUTBOX_PREFIX: &str = "__firelocal__/outbox/";

/// True for keys the engine stores for itself rather than user documents.
pub fn is_internal_key(key: &str) -> bool {
    key.starts_with(INTERNAL_PREFIX)
}

#[cfg(feature = "sync")]
fn outbox_key(path: &str) -> String {
    format!("{OUTBOX_PREFIX}{path}")
}

/// Apply one stored entry for an outbox key to the in-memory outbox mirror.
#[cfg(feature = "sync")]
fn apply_outbox_entry(outbox: &mut BTreeMap<String, PendingChange>, key: &str, entry: &Entry) {
    let Some(path) = key.strip_prefix(OUTBOX_PREFIX) else {
        return;
    };
    match entry {
        Entry::Put(bytes) => match serde_json::from_slice::<PendingChange>(bytes) {
            Ok(change) => {
                outbox.insert(path.to_string(), change);
            }
            Err(e) => log::warn!("ignoring unreadable outbox entry for '{path}': {e}"),
        },
        Entry::Delete => {
            outbox.remove(path);
        }
    }
}

fn wal_op_key(op: &WalOp) -> &str {
    match op {
        WalOp::Put { key, .. } | WalOp::Delete { key } => key,
    }
}

fn invalid_input(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
}

/// Maximum operations per write batch.
pub const MAX_BATCH_OPERATIONS: usize = 1000;
/// Maximum total payload bytes per write batch.
pub const MAX_BATCH_DATA_BYTES: usize = 100 * 1024 * 1024;

struct SstHandle<F: io::Read + io::Seek> {
    path: PathBuf,
    reader: Arc<Mutex<SstReader<F>>>,
}

/// Runtime statistics for monitoring.
#[derive(Debug, Clone, Default)]
pub struct DbStats {
    pub memtable_entries: usize,
    pub memtable_bytes: usize,
    pub sst_files: usize,
    pub wal_bytes: u64,
}

/// How aggressively writes are made durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// fsync the WAL on every commit. A crash loses nothing that was
    /// acknowledged. This is the default.
    #[default]
    Strict,
    /// Group commits: WAL appends go to the OS page cache immediately but
    /// fsync is deferred to `sync()`, `flush()`, drop, or every ~1MB of
    /// writes. Raises write throughput by orders of magnitude at the cost
    /// of possibly losing the most recent writes in a crash — the database
    /// itself can never be corrupted (CRC-framed records; replay stops at
    /// the torn tail).
    Relaxed,
}

pub struct FireLocal<S: Storage = StdStorage> {
    path: PathBuf,
    storage: Arc<S>,
    wal: WriteAheadLog<S>,
    memtable: Memtable,
    ssts: Vec<SstHandle<S::File>>, // newest first
    next_sst_seq: u64,
    index: Arc<dyn IndexProvider>,
    listeners: ListenerManager,
    rules: RulesEngine,
    auth_uid: Option<String>,
    versions: HashMap<String, u64>,
    version_counter: u64,
    memtable_flush_bytes: usize,
    durability: Durability,
    #[cfg(feature = "sync")]
    remote: Option<Box<dyn RemoteStore>>,
    #[cfg(feature = "sync")]
    conflict_resolution: ConflictResolution,
    /// In-memory mirror of the persisted outbox: doc path -> pending change.
    #[cfg(feature = "sync")]
    outbox: BTreeMap<String, PendingChange>,
    config: Option<FireLocalConfig>,
    // Held for the lifetime of this instance so a second process cannot
    // open the same database directory and corrupt the WAL.
    _db_lock: FileLock,
}

impl FireLocal<StdStorage> {
    pub fn new(path: impl Into<PathBuf>) -> io::Result<Self> {
        Self::new_with_storage(path, StdStorage)
    }

    /// Create a new FireLocal instance with configuration
    pub fn new_with_config(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path_buf = path.into();
        let config = FireLocalConfig::load_or_create(Some(&path_buf)).map_err(io::Error::other)?;

        let mut instance = Self::new(&path_buf)?;
        instance.config = Some(config);
        Ok(instance)
    }
}

impl<S: Storage> FireLocal<S> {
    pub fn new_with_storage(path: impl Into<PathBuf>, storage: S) -> io::Result<Self> {
        let path = path.into();
        let storage = Arc::new(storage);

        storage.create_dir_all(&path)?;

        // Exclusive process lock, held until this instance is dropped.
        let db_lock = storage
            .try_lock_exclusive(&path.join("db"))?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "database at '{}' is locked by another process",
                        path.display()
                    ),
                )
            })?;

        let wal_path = path.join("wal.log");
        let wal = WriteAheadLog::open(storage.clone(), &wal_path)?;

        // Replay the WAL into the memtable. Framing errors (CRC mismatch,
        // truncated tail) end replay: everything after a torn write is
        // unreliable.
        let mut memtable = Memtable::new();
        for entry in wal.iter()? {
            let data = match entry {
                Ok(data) => data,
                Err(e) => {
                    log::warn!("WAL replay stopped at corrupt record: {e}");
                    break;
                }
            };
            match WalRecord::decode(&data) {
                Ok(record) => Self::apply_record_to_memtable(&mut memtable, record),
                Err(e) => log::warn!("skipping undecodable WAL record: {e}"),
            }
        }

        // Load SSTs. Files are named by monotonically increasing sequence
        // number; unparseable (legacy) names sort oldest by mtime.
        let mut sst_files: Vec<(u64, std::time::SystemTime, PathBuf)> = Vec::new();
        if let Ok(entries) = storage.read_dir(&path) {
            for (p, mtime) in entries {
                match p.extension().and_then(|e| e.to_str()) {
                    Some("sst") => {
                        let seq = p
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0);
                        sst_files.push((seq, mtime, p));
                    }
                    Some("tmp") => {
                        // Leftover from an interrupted flush/compaction.
                        let _ = storage.remove_file(&p);
                    }
                    _ => {}
                }
            }
        }
        // Oldest first for the index/version rebuild below.
        sst_files.sort_by_key(|(seq, mtime, _)| (*seq, *mtime));
        let next_sst_seq = sst_files.iter().map(|(s, _, _)| *s).max().unwrap_or(0) + 1;

        let mut ssts_oldest_first = Vec::new();
        for (_seq, _, p) in sst_files {
            match SstReader::open(&*storage, &p) {
                Ok(reader) => ssts_oldest_first.push(SstHandle {
                    path: p,
                    reader: Arc::new(Mutex::new(reader)),
                }),
                Err(e) => log::warn!("failed to open SST {}: {e}", p.display()),
            }
        }

        // Rebuild the in-memory index and version map from all persisted
        // state: SSTs oldest to newest, then the memtable (newest).
        let index: Arc<dyn IndexProvider> = Arc::new(BasicIndexProvider::new());
        let mut versions = HashMap::new();
        let mut version_counter = 0u64;
        #[cfg(feature = "sync")]
        let mut outbox = BTreeMap::new();

        for handle in &ssts_oldest_first {
            let entries = match handle.reader.lock() {
                Ok(mut reader) => reader.scan(),
                Err(_) => continue,
            };
            match entries {
                Ok(entries) => {
                    for (key, entry) in entries {
                        if is_internal_key(&key) {
                            #[cfg(feature = "sync")]
                            apply_outbox_entry(&mut outbox, &key, &entry);
                            continue;
                        }
                        version_counter += 1;
                        versions.insert(key.clone(), version_counter);
                        Self::apply_entry_to_index(&*index, &key, &entry);
                    }
                }
                Err(e) => log::warn!("failed to scan SST {}: {e}", handle.path.display()),
            }
        }
        for (key, entry) in memtable.iter() {
            if is_internal_key(key) {
                #[cfg(feature = "sync")]
                apply_outbox_entry(&mut outbox, key, entry);
                continue;
            }
            version_counter += 1;
            versions.insert(key.clone(), version_counter);
            Self::apply_entry_to_index(&*index, key, entry);
        }

        let mut ssts = ssts_oldest_first;
        ssts.reverse(); // newest first for reads

        Ok(Self {
            path,
            storage,
            wal,
            memtable,
            ssts,
            next_sst_seq,
            index,
            listeners: ListenerManager::new(),
            rules: RulesEngine::new(),
            auth_uid: None,
            versions,
            version_counter,
            memtable_flush_bytes: DEFAULT_MEMTABLE_FLUSH_BYTES,
            durability: Durability::default(),
            #[cfg(feature = "sync")]
            remote: None,
            #[cfg(feature = "sync")]
            conflict_resolution: ConflictResolution::default(),
            #[cfg(feature = "sync")]
            outbox,
            config: None,
            _db_lock: db_lock,
        })
    }

    fn apply_record_to_memtable(memtable: &mut Memtable, record: WalRecord) {
        match record {
            WalRecord::Put { key, value } => memtable.put(key, value),
            WalRecord::Delete { key } => memtable.delete(key),
            WalRecord::Batch { ops } => {
                for op in ops {
                    match op {
                        WalOp::Put { key, value } => memtable.put(key, value),
                        WalOp::Delete { key } => memtable.delete(key),
                    }
                }
            }
        }
    }

    fn apply_entry_to_index(index: &dyn IndexProvider, key: &str, entry: &Entry) {
        match entry {
            Entry::Put(value) => match parse_doc(key, value) {
                Some(doc) => {
                    let _ = index.on_put(key, &doc);
                }
                None => {
                    let _ = index.on_delete(key);
                }
            },
            Entry::Delete => {
                let _ = index.on_delete(key);
            }
        }
    }

    /// Configure a remote store and start tracking local changes for sync.
    ///
    /// From this call on, every write also records a pending-change marker
    /// in the same atomic WAL record, so unpushed changes (including
    /// deletes) survive crashes and restarts. Call it at startup, before the
    /// app writes: it does no network I/O. Writes made while no remote is
    /// configured are not tracked; use [`Self::mark_collection_pending`] to
    /// enqueue pre-existing data.
    #[cfg(feature = "sync")]
    pub fn set_remote_store(&mut self, remote: Box<dyn RemoteStore>) {
        self.remote = Some(remote);
    }

    /// Choose how pulls resolve documents that have unpushed local changes.
    #[cfg(feature = "sync")]
    pub fn set_conflict_resolution(&mut self, strategy: ConflictResolution) {
        self.conflict_resolution = strategy;
    }

    /// Set the authenticated user for security-rules evaluation
    /// (`request.auth.uid`). `None` means unauthenticated.
    pub fn set_auth_uid(&mut self, uid: Option<String>) {
        self.auth_uid = uid;
    }

    /// Change the memtable size threshold that triggers an automatic flush.
    pub fn set_memtable_flush_bytes(&mut self, bytes: usize) {
        self.memtable_flush_bytes = bytes.max(1);
    }

    /// Choose between per-commit fsync (`Strict`, default) and group commit
    /// (`Relaxed`). See [`Durability`] for the trade-off.
    pub fn set_durability(&mut self, durability: Durability) {
        self.durability = durability;
    }

    /// Force all buffered WAL writes to stable storage. A no-op under
    /// strict durability.
    pub fn sync(&mut self) -> io::Result<()> {
        self.wal.sync_all()
    }

    pub fn load_rules(&mut self, rules_str: &str) -> io::Result<()> {
        validation::validate_rules(rules_str)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        self.rules
            .load_rules(rules_str)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn check_rules(&self, path: &str, operation: &str) -> io::Result<()> {
        if self.rules.is_empty() {
            return Ok(());
        }

        let full_path = format!("/databases/(default)/documents/{}", path);
        let ctx = RequestContext {
            auth_uid: self.auth_uid.clone(),
        };
        if self.rules.evaluate(&full_path, operation, &ctx) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "Security rules check failed for path '{}' with operation '{}'. \
                     Ensure your security rules allow this operation.",
                    path, operation
                ),
            ))
        }
    }

    fn bump_version(&mut self, key: &str) {
        self.version_counter += 1;
        self.versions.insert(key.to_string(), self.version_counter);
    }

    pub(crate) fn version_of(&self, key: &str) -> Option<u64> {
        self.versions.get(key).copied()
    }

    /// Read without a rules check. Used internally (rules transforms,
    /// existence checks) — never exposed.
    fn raw_get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        match self.memtable.lookup(key) {
            LookupResult::Value(val) => return Ok(Some(val.to_vec())),
            // A tombstone shadows any older value in the SSTs.
            LookupResult::Tombstone => return Ok(None),
            LookupResult::Missing => {}
        }

        // SST check (newest first)
        for handle in &self.ssts {
            let mut sst = match handle.reader.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    log::warn!("SST mutex poisoned, validating integrity before reuse");
                    let mut guard = poisoned.into_inner();
                    if let Err(e) = guard.validate_integrity() {
                        log::error!("SST {} failed validation: {e}", handle.path.display());
                        continue;
                    }
                    guard
                }
            };
            match sst.get(key)? {
                SstSearchResult::Found(val) => return Ok(Some(val)),
                SstSearchResult::Deleted => return Ok(None),
                SstSearchResult::NotFound => continue,
            }
        }

        Ok(None)
    }

    fn raw_exists(&self, key: &str) -> bool {
        matches!(self.raw_get(key), Ok(Some(_)))
    }

    pub fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        self.check_rules(key, "get")?;
        self.raw_get(key)
    }

    pub fn put(&mut self, key: String, value: Vec<u8>) -> io::Result<()> {
        validation::validate_path(&key).map_err(invalid_input)?;
        validation::validate_data_size(&value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        validation::validate_json(&value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

        let operation = if self.raw_exists(&key) {
            "update"
        } else {
            "create"
        };
        self.check_rules(&key, operation)?;
        self.commit_ops(vec![WalOp::Put { key, value }], true)
    }

    pub fn delete(&mut self, key: String) -> io::Result<()> {
        validation::validate_path(&key).map_err(invalid_input)?;
        self.check_rules(&key, "delete")?;
        self.commit_ops(vec![WalOp::Delete { key }], true)
    }

    /// Write `ops` as one atomic WAL record, then apply them in memory.
    ///
    /// Callers validate and rules-check first. With `track` set and a remote
    /// configured, a pending-sync marker for every user document touched is
    /// appended to the same record, so the write and its marker are durable
    /// together or not at all.
    #[cfg_attr(not(feature = "sync"), allow(unused_mut))]
    fn commit_ops(&mut self, mut ops: Vec<WalOp>, track: bool) -> io::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }

        #[cfg(feature = "sync")]
        if track && self.remote.is_some() {
            let ts = sync::time::now_ms();
            let markers: Vec<WalOp> = ops
                .iter()
                .filter(|op| !is_internal_key(wal_op_key(op)))
                .map(|op| {
                    let (path, kind) = match op {
                        WalOp::Put { key, .. } => (key, PendingOp::Set),
                        WalOp::Delete { key } => (key, PendingOp::Delete),
                    };
                    let change = PendingChange { op: kind, ts };
                    WalOp::Put {
                        key: outbox_key(path),
                        value: serde_json::to_vec(&change).expect("serializable"),
                    }
                })
                .collect();
            ops.extend(markers);
        }
        #[cfg(not(feature = "sync"))]
        let _ = track;

        // Durability first: index/memtable are only updated after the WAL
        // append succeeds.
        let strict = self.durability == Durability::Strict;
        let record = if ops.len() == 1 {
            match &ops[0] {
                WalOp::Put { key, value } => WalRecord::Put {
                    key: key.clone(),
                    value: value.clone(),
                },
                WalOp::Delete { key } => WalRecord::Delete { key: key.clone() },
            }
        } else {
            WalRecord::Batch { ops: ops.clone() }
        };
        self.wal.append_record(&record, strict)?;

        let mut user_visible = false;
        for op in ops {
            let internal = is_internal_key(wal_op_key(&op));
            user_visible |= !internal;
            match op {
                WalOp::Put { key, value } => {
                    if internal {
                        #[cfg(feature = "sync")]
                        apply_outbox_entry(&mut self.outbox, &key, &Entry::Put(value.clone()));
                    } else {
                        Self::apply_entry_to_index(&*self.index, &key, &Entry::Put(value.clone()));
                        self.bump_version(&key);
                    }
                    self.memtable.put(key, value);
                }
                WalOp::Delete { key } => {
                    if internal {
                        #[cfg(feature = "sync")]
                        apply_outbox_entry(&mut self.outbox, &key, &Entry::Delete);
                    } else {
                        let _ = self.index.on_delete(&key);
                        self.bump_version(&key);
                    }
                    self.memtable.delete(key);
                }
            }
        }

        if user_visible {
            self.notify_listeners();
        }
        self.maybe_auto_flush()
    }

    pub fn query(&self, q: &QueryAst) -> io::Result<Vec<Document>> {
        let paths = self
            .index
            .query(q)
            .map_err(|e| io::Error::other(e.to_string()))?;

        let mut docs = Vec::new();
        for path in paths {
            // Per-document rules check with the `list` operation; documents
            // the caller may not list are filtered out, not errors.
            if self.check_rules(&path, "list").is_err() {
                continue;
            }
            let bytes = match self.raw_get(&path) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("error reading document '{path}' during query: {e}");
                    continue;
                }
            };
            if let Some(doc) = parse_doc(&path, &bytes) {
                // Post-filter with the actual predicate: the index may
                // over-approximate for non-Equal operators, and this also
                // protects correctness if the index ever lags a write.
                if doc
                    .fields
                    .get(&q.field)
                    .is_some_and(|v| q.operator.matches(v))
                {
                    docs.push(doc);
                }
            }
        }
        Ok(docs)
    }

    /// Every document directly inside `collection` (e.g. `"users"` or
    /// `"users/alice/posts"`), sorted by path. Documents the caller may not
    /// `list` under the security rules are omitted.
    pub fn list_documents(&self, collection: &str) -> io::Result<Vec<Document>> {
        let mut paths = self
            .index
            .list(collection)
            .map_err(|e| io::Error::other(e.to_string()))?;
        paths.sort();
        let mut docs = Vec::with_capacity(paths.len());
        for path in paths {
            if self.check_rules(&path, "list").is_err() {
                continue;
            }
            if let Some(doc) = self.raw_get(&path)?.and_then(|b| parse_doc(&path, &b)) {
                docs.push(doc);
            }
        }
        Ok(docs)
    }

    /// Run a structured query (several filters, ordering, limit/offset).
    pub fn run_query(&self, q: &StructuredQuery) -> io::Result<Vec<Document>> {
        let candidates = match q.indexed_equality() {
            Some(ast) => self.query(&ast)?,
            None => self.list_documents(&q.collection)?,
        };
        Ok(q.apply(candidates))
    }

    /// Register a callback that receives the query's full result now and
    /// again whenever a write changes it. The callback runs synchronously
    /// inside the write that triggered it: it must not call back into this
    /// database (through a shared mutex that would deadlock).
    pub fn listen(&mut self, q: impl Into<StructuredQuery>, callback: SnapshotCallback) -> u64 {
        let q = q.into();
        let id = self.listeners.register(q.clone(), callback);
        if let Ok(docs) = self.run_query(&q) {
            self.listeners.notify(id, docs);
        }
        id
    }

    pub fn unlisten(&mut self, id: u64) {
        self.listeners.unregister(id);
    }

    fn notify_listeners(&self) {
        let listener_snapshots = self.listeners.get_listener_snapshots();
        for (id, query) in listener_snapshots {
            if let Ok(docs) = self.run_query(&query) {
                self.listeners.notify(id, docs);
            }
        }
    }

    // ---------------------------------------------------------------
    // Sync
    // ---------------------------------------------------------------

    #[cfg(feature = "sync")]
    fn remote(&self) -> io::Result<&dyn RemoteStore> {
        self.remote.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "no remote store configured; call set_remote_store() before syncing",
            )
        })
    }

    /// Push one document's current local state to the remote immediately,
    /// regardless of whether it is pending.
    #[cfg(feature = "sync")]
    pub fn sync_push(&mut self, key: &str) -> io::Result<()> {
        let doc = self
            .get(key)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Document '{key}' not found"),
                )
            })
            .and_then(|bytes| {
                parse_doc(key, &bytes).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Document '{key}' is not a JSON object"),
                    )
                })
            })?;
        self.remote()?.push(&doc).map_err(io::Error::other)?;
        if self.outbox.contains_key(key) {
            self.commit_ops(
                vec![WalOp::Delete {
                    key: outbox_key(key),
                }],
                false,
            )?;
        }
        Ok(())
    }

    /// Push every pending local change (sets and deletes) to the remote, in
    /// path order. Each change's marker is cleared only after the remote
    /// accepted it. Stops at the first failure (typically: offline), leaving
    /// the rest pending for the next attempt. Returns how many were pushed.
    #[cfg(feature = "sync")]
    pub fn sync_push_pending(&mut self) -> io::Result<usize> {
        self.remote()?;
        if self.outbox.is_empty() {
            return Ok(0);
        }

        let pending: Vec<(String, PendingChange)> =
            self.outbox.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let mut cleared = Vec::new();
        let mut pushed = 0usize;

        for (path, change) in pending {
            // System-level replication: read without a rules check.
            let current = self.raw_get(&path)?;
            let result = match (change.op, current) {
                (PendingOp::Set, Some(bytes)) => match parse_doc(&path, &bytes) {
                    Some(doc) => self.remote()?.push(&doc),
                    None => {
                        log::warn!("not syncing '{path}': only JSON objects can be synced");
                        cleared.push(WalOp::Delete {
                            key: outbox_key(&path),
                        });
                        continue;
                    }
                },
                // Deleted locally after being set (or a pending delete).
                (_, None) | (PendingOp::Delete, Some(_)) => self.remote()?.delete(&path),
            };
            match result {
                Ok(()) => {
                    pushed += 1;
                    cleared.push(WalOp::Delete {
                        key: outbox_key(&path),
                    });
                }
                Err(e) => {
                    log::warn!("sync push of '{path}' failed, will retry: {e}");
                    break;
                }
            }
        }

        self.commit_ops(cleared, false)?;
        Ok(pushed)
    }

    /// Deprecated name for [`Self::sync_push_pending`].
    #[cfg(feature = "sync")]
    pub fn sync_dirty(&mut self) -> io::Result<usize> {
        self.sync_push_pending()
    }

    /// Number of local changes waiting to be pushed.
    #[cfg(feature = "sync")]
    pub fn pending_count(&self) -> usize {
        self.outbox.len()
    }

    /// Deprecated name for [`Self::pending_count`].
    #[cfg(feature = "sync")]
    pub fn dirty_count(&self) -> usize {
        self.pending_count()
    }

    /// The pending local changes, by document path.
    #[cfg(feature = "sync")]
    pub fn pending_changes(&self) -> Vec<(String, PendingChange)> {
        self.outbox.iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    /// Mark every existing document in `collection` as pending, so the next
    /// push uploads it. Use once after enabling sync on a database that
    /// already holds data — otherwise a collection pull treats those
    /// never-synced documents as deleted remotely. Returns how many were
    /// marked.
    #[cfg(feature = "sync")]
    pub fn mark_collection_pending(&mut self, collection: &str) -> io::Result<usize> {
        self.remote()?;
        let ts = sync::time::now_ms();
        let paths = self
            .index
            .list(collection)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let ops: Vec<WalOp> = paths
            .iter()
            .filter(|p| !self.outbox.contains_key(*p))
            .map(|p| WalOp::Put {
                key: outbox_key(p),
                value: serde_json::to_vec(&PendingChange {
                    op: PendingOp::Set,
                    ts,
                })
                .expect("serializable"),
            })
            .collect();
        let n = ops.len();
        self.commit_ops(ops, false)?;
        Ok(n)
    }

    /// Pull one document from the remote and reconcile it locally: remote
    /// state is applied without being marked pending, a document missing
    /// remotely is deleted locally, and a pending local change is resolved
    /// by the configured [`ConflictResolution`].
    #[cfg(feature = "sync")]
    pub fn sync_pull(&mut self, key: &str) -> io::Result<PullStats> {
        let remote = self.remote()?.pull(key).map_err(io::Error::other)?;
        let mut stats = PullStats::default();
        self.reconcile(key, remote.as_ref(), &mut stats)?;
        Ok(stats)
    }

    /// Pull a whole collection: create/update every remote document locally
    /// and delete local documents the remote no longer has (unless they hold
    /// a pending local change that wins).
    #[cfg(feature = "sync")]
    pub fn sync_pull_collection(&mut self, collection: &str) -> io::Result<PullStats> {
        let remote_docs = self.remote()?.list(collection).map_err(io::Error::other)?;
        let mut stats = PullStats::default();
        let mut seen = std::collections::HashSet::new();
        for remote in &remote_docs {
            seen.insert(remote.doc.path.clone());
            self.reconcile(&remote.doc.path.clone(), Some(remote), &mut stats)?;
        }

        let mut local: Vec<String> = self
            .index
            .list(collection)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let prefix = format!("{collection}/");
        local.extend(
            self.outbox
                .keys()
                .filter(|p| p.strip_prefix(&prefix).is_some_and(|r| !r.contains('/')))
                .cloned(),
        );
        local.sort();
        local.dedup();
        for path in local {
            if !seen.contains(&path) {
                self.reconcile(&path, None, &mut stats)?;
            }
        }
        Ok(stats)
    }

    /// One full sync pass: push pending changes, then pull each collection.
    #[cfg(feature = "sync")]
    pub fn sync_collections(&mut self, collections: &[&str]) -> io::Result<SyncReport> {
        let pushed = self.sync_push_pending()?;
        let mut pulled = PullStats::default();
        for c in collections {
            let s = self.sync_pull_collection(c)?;
            pulled.updated += s.updated;
            pulled.deleted += s.deleted;
            pulled.kept_local += s.kept_local;
        }
        Ok(SyncReport { pushed, pulled })
    }

    #[cfg(feature = "sync")]
    fn reconcile(
        &mut self,
        path: &str,
        remote: Option<&RemoteDocument>,
        stats: &mut PullStats,
    ) -> io::Result<()> {
        if validation::validate_path(path).is_err() {
            log::warn!("skipping remote document with unsupported path '{path}'");
            return Ok(());
        }
        let pending = self.outbox.get(path).copied();
        if let Some(change) = pending {
            if !self.conflict_resolution.remote_wins(&change, remote) {
                stats.kept_local += 1;
                return Ok(());
            }
        }

        let mut ops = Vec::new();
        let current = self.raw_get(path)?;
        match remote {
            Some(r) => {
                let unchanged = current
                    .as_deref()
                    .and_then(|b| parse_doc(path, b))
                    .is_some_and(|d| d.fields == r.doc.fields);
                if !unchanged {
                    let bytes = serde_json::to_vec(&r.doc.fields)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    ops.push(WalOp::Put {
                        key: path.to_string(),
                        value: bytes,
                    });
                    stats.updated += 1;
                }
            }
            None => {
                if current.is_some() {
                    ops.push(WalOp::Delete {
                        key: path.to_string(),
                    });
                    stats.deleted += 1;
                }
            }
        }
        if pending.is_some() {
            ops.push(WalOp::Delete {
                key: outbox_key(path),
            });
        }
        self.commit_ops(ops, false)
    }

    /// Flush the memtable to a new SST file, then truncate the WAL and clear
    /// the memtable. No-op when the memtable is empty.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.memtable.is_empty() {
            return Ok(());
        }
        // Under relaxed durability, make the WAL durable before building
        // the SST so a crash mid-flush cannot lose acknowledged writes.
        self.wal.sync_all()?;

        let seq = self.next_sst_seq;
        let tmp_path = self.path.join(format!("{seq:020}.sst.tmp"));
        let final_path = self.path.join(format!("{seq:020}.sst"));

        let builder = SstBuilder::new(&*self.storage, &tmp_path)?;
        builder.build(&self.memtable)?; // flushes + fsyncs
        self.storage.rename(&tmp_path, &final_path)?;

        let reader = SstReader::open(&*self.storage, &final_path)?;
        self.ssts.insert(
            0,
            SstHandle {
                path: final_path,
                reader: Arc::new(Mutex::new(reader)),
            },
        );
        self.next_sst_seq = seq + 1;

        // The memtable is durable in the SST now; the WAL can be discarded.
        self.wal.truncate()?;
        self.memtable.clear();
        Ok(())
    }

    fn maybe_auto_flush(&mut self) -> io::Result<()> {
        if self.memtable.size_approx() >= self.memtable_flush_bytes {
            self.flush()?;
        }
        Ok(())
    }

    /// Create a new write batch
    pub fn batch(&self) -> WriteBatch {
        WriteBatch::new()
    }

    /// Commit a write batch atomically: all operations are written as a
    /// single CRC-framed WAL record, so after a crash either every operation
    /// is replayed or none is.
    pub fn commit_batch(&mut self, batch: &WriteBatch) -> io::Result<()> {
        if batch.len() > MAX_BATCH_OPERATIONS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Batch size {} exceeds maximum {}",
                    batch.len(),
                    MAX_BATCH_OPERATIONS
                ),
            ));
        }

        let total_data_size: usize = batch.operations().iter().map(|op| op.data_len()).sum();
        if total_data_size > MAX_BATCH_DATA_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Batch data size {}MB exceeds maximum {}MB",
                    total_data_size / (1024 * 1024),
                    MAX_BATCH_DATA_BYTES / (1024 * 1024)
                ),
            ));
        }

        self.apply_write_ops(batch.operations())
    }

    /// Validate and atomically apply a set of write operations.
    fn apply_write_ops(&mut self, ops: &[BatchOperation]) -> io::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }

        // Validate everything before writing anything.
        for op in ops {
            let path = op.path();
            validation::validate_path(path)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

            match op {
                BatchOperation::Set { data, .. } => {
                    validation::validate_data_size(data)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
                    validation::validate_json(data)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    let operation = if self.raw_exists(path) {
                        "update"
                    } else {
                        "create"
                    };
                    self.check_rules(path, operation)?;
                }
                BatchOperation::Update { data, .. } => {
                    validation::validate_data_size(data)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
                    validation::validate_json(data)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    self.check_rules(path, "update")?;
                }
                BatchOperation::Delete { .. } => {
                    self.check_rules(path, "delete")?;
                }
            }
        }

        // One WAL record for the whole batch: atomic on replay.
        let wal_ops: Vec<WalOp> = ops.iter().map(|op| op.to_wal_op()).collect();
        self.commit_ops(wal_ops, true)
    }

    /// Run a read-write transaction with optimistic concurrency control.
    /// The closure may be executed multiple times: if any document read
    /// inside the transaction changes before commit, the transaction retries
    /// (up to `max_attempts`). All writes commit atomically.
    pub fn run_transaction<T, F>(&mut self, max_attempts: u32, f: F) -> io::Result<T>
    where
        F: Fn(&mut Transaction<'_, S>) -> io::Result<T>,
    {
        let attempts = max_attempts.max(1);
        for _ in 0..attempts {
            let (result, reads, writes) = {
                let mut txn = Transaction::new(&*self);
                let result = f(&mut txn)?;
                let (reads, writes) = txn.into_parts();
                (result, reads, writes)
            };

            let unchanged = reads
                .iter()
                .all(|(path, version)| self.version_of(path) == *version);
            if !unchanged {
                continue;
            }

            self.apply_write_ops(&writes)?;
            return Ok(result);
        }

        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("transaction aborted after {attempts} attempts due to write conflicts"),
        ))
    }

    /// Merge all SST files into one, dropping tombstones and superseded
    /// versions. The memtable is flushed first so the result reflects all
    /// writes.
    pub fn compact(&mut self) -> io::Result<CompactionStats> {
        self.flush()?;

        let mut stats = CompactionStats {
            files_before: self.ssts.len(),
            ..Default::default()
        };

        if self.ssts.is_empty() {
            return Ok(stats);
        }

        for handle in &self.ssts {
            stats.size_before += self.file_size(&handle.path)?;
        }

        // Merge oldest -> newest so newer entries win.
        let mut merged: BTreeMap<String, Entry> = BTreeMap::new();
        for handle in self.ssts.iter().rev() {
            let mut reader = handle
                .reader
                .lock()
                .map_err(|_| io::Error::other("SST lock poisoned during compaction"))?;
            for (key, entry) in reader.scan()? {
                stats.entries_before += 1;
                merged.insert(key, entry);
            }
        }

        // After a full merge no older layer remains, so tombstones and the
        // history they shadow can be dropped.
        let before_retain = merged.len();
        merged.retain(|_, entry| matches!(entry, Entry::Put(_)));
        stats.tombstones_removed = before_retain - merged.len();
        stats.entries_after = merged.len();

        let old_files: Vec<PathBuf> = self.ssts.iter().map(|h| h.path.clone()).collect();

        if merged.is_empty() {
            self.ssts.clear();
            for path in &old_files {
                if let Err(e) = self.storage.remove_file(path) {
                    log::warn!("failed to remove compacted SST {}: {e}", path.display());
                }
            }
            return Ok(stats);
        }

        let seq = self.next_sst_seq;
        let tmp_path = self.path.join(format!("{seq:020}.sst.tmp"));
        let final_path = self.path.join(format!("{seq:020}.sst"));

        let builder = SstBuilder::new(&*self.storage, &tmp_path)?;
        builder.build_from_iter(merged.iter())?;
        self.storage.rename(&tmp_path, &final_path)?;
        self.next_sst_seq = seq + 1;

        let reader = SstReader::open(&*self.storage, &final_path)?;
        stats.size_after = self.file_size(&final_path)?;
        stats.files_after = 1;

        self.ssts = vec![SstHandle {
            path: final_path,
            reader: Arc::new(Mutex::new(reader)),
        }];

        // New file is durable; old files can go.
        for path in &old_files {
            if let Err(e) = self.storage.remove_file(path) {
                log::warn!("failed to remove compacted SST {}: {e}", path.display());
            }
        }

        Ok(stats)
    }

    fn file_size(&self, path: &std::path::Path) -> io::Result<u64> {
        let mut file = self.storage.open(path)?;
        file.seek(io::SeekFrom::End(0))
    }

    /// Runtime statistics: real numbers, not placeholders.
    pub fn stats(&self) -> DbStats {
        DbStats {
            memtable_entries: self.memtable.len(),
            memtable_bytes: self.memtable.size_approx(),
            sst_files: self.ssts.len(),
            wal_bytes: self.file_size(&self.path.join("wal.log")).unwrap_or(0),
        }
    }

    /// Put with FieldValue support
    pub fn put_with_field_values(
        &mut self,
        key: String,
        mut data: serde_json::Map<String, serde_json::Value>,
    ) -> io::Result<()> {
        // FieldValue transforms are a server-side concern: read the current
        // document without a rules check; the write itself is rules-checked
        // by `put`.
        let existing_data = self.raw_get(&key)?.and_then(|bytes| {
            std::str::from_utf8(&bytes).ok().and_then(|s| {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(s).ok()
            })
        });

        process_field_values(&mut data, existing_data.as_ref());

        let json_str = serde_json::to_string(&data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        self.put(key, json_str.into_bytes())
    }

    /// Merge `patch`'s top-level fields into an existing document
    /// (Firestore `update`). Fails with `NotFound` if the document does not
    /// exist. `FieldValue` sentinels are applied, including
    /// `FieldValue::delete()` to remove a field.
    pub fn update_fields(
        &mut self,
        key: &str,
        mut patch: serde_json::Map<String, serde_json::Value>,
    ) -> io::Result<()> {
        let existing = self
            .get(key)?
            .and_then(|b| parse_doc(key, &b))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("cannot update missing document '{key}'"),
                )
            })?;
        // `process_field_values` drops keys whose sentinel is a delete;
        // remember them so they are removed from the merged result too.
        let deleted: Vec<String> = patch
            .iter()
            .filter(|(_, v)| {
                matches!(
                    serde_json::from_value::<field_value::FieldValue>((*v).clone()),
                    Ok(field_value::FieldValue::Delete)
                )
            })
            .map(|(k, _)| k.clone())
            .collect();
        process_field_values(&mut patch, Some(&existing.fields));
        let mut merged = existing.fields;
        merged.extend(patch);
        for k in deleted {
            merged.remove(&k);
        }
        let bytes = serde_json::to_vec(&merged)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.put(key.to_string(), bytes)
    }

    /// Get the current configuration
    pub fn config(&self) -> Option<&FireLocalConfig> {
        self.config.as_ref()
    }
}

impl<S: Storage> Drop for FireLocal<S> {
    fn drop(&mut self) {
        // Best-effort: under relaxed durability, persist any WAL appends
        // that have not been fsynced yet.
        if let Err(e) = self.wal.sync_all() {
            log::warn!("failed to sync WAL on close: {e}");
        }
    }
}

/// Interpret stored bytes as a queryable document.
///
/// Two layouts are supported:
/// - the envelope form `{"path": <path>, "fields": {...}}` (matching `path`)
/// - any plain JSON object, whose top-level keys become the fields
///
/// Non-object JSON (arrays, scalars) is stored fine but is not queryable.
pub fn parse_doc(path: &str, bytes: &[u8]) -> Option<Document> {
    let s = std::str::from_utf8(bytes).ok()?;
    let value: serde_json::Value = serde_json::from_str(s).ok()?;
    let obj = value.as_object()?;

    if let (Some(serde_json::Value::String(p)), Some(serde_json::Value::Object(fields))) =
        (obj.get("path"), obj.get("fields"))
    {
        if p == path {
            return Some(Document {
                path: path.to_string(),
                fields: fields.clone(),
                version: obj.get("version").and_then(|v| v.as_u64()).unwrap_or(0),
            });
        }
    }

    Some(Document {
        path: path.to_string(),
        fields: obj.clone(),
        version: 0,
    })
}

use std::io::Seek as _;
