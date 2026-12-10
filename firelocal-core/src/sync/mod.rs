//! Sync between the local database and a remote document store.
//!
//! The model is a persistent **outbox**: while a remote store is configured,
//! every local write also records a small "pending change" marker in the
//! same atomic WAL record as the write itself. Pending changes therefore
//! survive crashes and restarts, and include deletions.
//!
//! - **Push** ([`crate::FireLocal::sync_push_pending`]) sends each pending
//!   change (set or delete) to the remote and clears its marker on success.
//! - **Pull** ([`crate::FireLocal::sync_pull`] for one document,
//!   [`crate::FireLocal::sync_pull_collection`] for a whole collection)
//!   applies remote state locally *without* marking it pending, and
//!   propagates remote deletions. When a document has a pending local change
//!   and the remote also has a version, the configured
//!   [`ConflictResolution`] decides which one survives.

#[cfg(not(target_arch = "wasm32"))]
pub mod background;
pub mod firebase;
pub(crate) mod time;

use crate::model::Document;
use serde::{Deserialize, Serialize};

/// A document as returned by a remote store.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteDocument {
    pub doc: Document,
    /// Server-side last-modified time in Unix milliseconds, when the remote
    /// reports one. Used by [`ConflictResolution::LastWriteWins`].
    pub update_time_ms: Option<u64>,
}

impl RemoteDocument {
    pub fn new(doc: Document) -> Self {
        Self {
            doc,
            update_time_ms: None,
        }
    }
}

/// A remote document store that local data is synchronized with.
pub trait RemoteStore: Send + Sync {
    /// Create or overwrite a document.
    fn push(&self, doc: &Document) -> Result<(), String>;
    /// Delete a document. Deleting a missing document must succeed.
    fn delete(&self, path: &str) -> Result<(), String>;
    /// Fetch one document; `Ok(None)` when it does not exist.
    fn pull(&self, path: &str) -> Result<Option<RemoteDocument>, String>;
    /// List every document directly inside `collection`
    /// (e.g. `"users"` or `"users/alice/posts"`).
    fn list(&self, collection: &str) -> Result<Vec<RemoteDocument>, String>;
}

/// Which side wins when a document has an unpushed local change *and* the
/// remote holds a version of it at pull time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictResolution {
    /// Compare the local write time with the remote's update time; the newer
    /// write wins. A remote without timestamps never beats a pending local
    /// change. Relies on reasonably synchronized clocks.
    #[default]
    LastWriteWins,
    /// Pending local changes always win; they are pushed on the next sync.
    ClientWins,
    /// The remote always wins; the pending local change is discarded.
    ServerWins,
}

/// Kind of a pending local change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingOp {
    Set,
    Delete,
}

/// A local change that has not been pushed to the remote yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChange {
    pub op: PendingOp,
    /// Local wall-clock time of the write, Unix milliseconds.
    pub ts: u64,
}

/// Outcome of a pull.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullStats {
    /// Documents created or overwritten locally from the remote.
    pub updated: usize,
    /// Local documents deleted because the remote no longer has them.
    pub deleted: usize,
    /// Documents where a pending local change won over the remote.
    pub kept_local: usize,
}

/// Outcome of a full sync pass (push, then pull).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: PullStats,
}

impl ConflictResolution {
    /// Decide whether the remote state should replace a pending local change.
    pub(crate) fn remote_wins(
        self,
        pending: &PendingChange,
        remote: Option<&RemoteDocument>,
    ) -> bool {
        match self {
            ConflictResolution::ClientWins => false,
            ConflictResolution::ServerWins => true,
            ConflictResolution::LastWriteWins => match remote.and_then(|r| r.update_time_ms) {
                Some(remote_ts) => remote_ts > pending.ts,
                // Remote missing (or untimed): the local change is the only
                // evidence of intent; keep it and push it.
                None => false,
            },
        }
    }
}

/// A remote store that accepts every write and holds nothing.
/// Only useful in tests; a real deployment configures e.g.
/// [`firebase::FirebaseClient`] via `FireLocal::set_remote_store`.
pub struct MockRemoteStore;

impl RemoteStore for MockRemoteStore {
    fn push(&self, _doc: &Document) -> Result<(), String> {
        Ok(())
    }
    fn delete(&self, _path: &str) -> Result<(), String> {
        Ok(())
    }
    fn pull(&self, _path: &str) -> Result<Option<RemoteDocument>, String> {
        Ok(None)
    }
    fn list(&self, _collection: &str) -> Result<Vec<RemoteDocument>, String> {
        Ok(Vec::new())
    }
}

/// An in-process remote store backed by a map. Useful for tests, demos, and
/// as a reference implementation of [`RemoteStore`]. Clones share state, so
/// two databases given clones of the same store sync with each other.
#[derive(Clone, Default)]
pub struct MemoryRemoteStore {
    docs: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, RemoteDocument>>>,
}

impl MemoryRemoteStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of the stored documents, for assertions.
    pub fn documents(&self) -> Vec<RemoteDocument> {
        self.docs.lock().unwrap().values().cloned().collect()
    }

    /// Write a document as if another client had (server time = now).
    pub fn put_remote(&self, doc: Document) {
        let rd = RemoteDocument {
            doc,
            update_time_ms: Some(time::now_ms()),
        };
        self.docs.lock().unwrap().insert(rd.doc.path.clone(), rd);
    }

    /// Delete a document as if another client had.
    pub fn delete_remote(&self, path: &str) {
        self.docs.lock().unwrap().remove(path);
    }
}

impl RemoteStore for MemoryRemoteStore {
    fn push(&self, doc: &Document) -> Result<(), String> {
        self.put_remote(doc.clone());
        Ok(())
    }
    fn delete(&self, path: &str) -> Result<(), String> {
        self.delete_remote(path);
        Ok(())
    }
    fn pull(&self, path: &str) -> Result<Option<RemoteDocument>, String> {
        Ok(self.docs.lock().unwrap().get(path).cloned())
    }
    fn list(&self, collection: &str) -> Result<Vec<RemoteDocument>, String> {
        let prefix = format!("{collection}/");
        Ok(self
            .docs
            .lock()
            .unwrap()
            .values()
            .filter(|d| {
                d.doc
                    .path
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/'))
            })
            .cloned()
            .collect())
    }
}
