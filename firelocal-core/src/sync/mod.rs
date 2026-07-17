#[cfg(not(target_arch = "wasm32"))]
pub mod background;
pub mod firebase;

use crate::model::Document;

/// A remote document store that local data can be pushed to / pulled from.
pub trait RemoteStore: Send + Sync {
    fn push(&self, doc: &Document) -> Result<(), String>;
    fn pull(&self, path: &str) -> Result<Option<Document>, String>;
}

/// Conflict resolution strategy for divergent local/remote documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictResolution {
    /// Higher version wins
    #[default]
    LastWriteWins,
    /// Client always wins
    ClientWins,
    /// Server always wins
    ServerWins,
}

pub struct SyncManager {
    remote: Box<dyn RemoteStore>,
    conflict_resolution: ConflictResolution,
}

impl SyncManager {
    pub fn new(remote: Box<dyn RemoteStore>) -> Self {
        Self {
            remote,
            conflict_resolution: ConflictResolution::default(),
        }
    }

    pub fn set_conflict_resolution(&mut self, strategy: ConflictResolution) {
        self.conflict_resolution = strategy;
    }

    pub fn push(&self, doc: &Document) -> Result<(), String> {
        self.remote.push(doc)
    }

    pub fn pull(&self, path: &str) -> Result<Option<Document>, String> {
        self.remote.pull(path)
    }

    /// Resolve a conflict between a local and a remote version of the same
    /// document according to the configured strategy.
    pub fn resolve_conflict<'a>(&self, local: &'a Document, remote: &'a Document) -> &'a Document {
        match self.conflict_resolution {
            ConflictResolution::LastWriteWins => {
                if local.version >= remote.version {
                    local
                } else {
                    remote
                }
            }
            ConflictResolution::ClientWins => local,
            ConflictResolution::ServerWins => remote,
        }
    }
}

/// A remote store that accepts pushes and returns nothing on pull.
/// Only useful in tests; a real deployment configures e.g.
/// [`firebase::FirebaseClient`] via `FireLocal::set_remote_store`.
pub struct MockRemoteStore;

impl RemoteStore for MockRemoteStore {
    fn push(&self, _doc: &Document) -> Result<(), String> {
        Ok(())
    }

    fn pull(&self, _path: &str) -> Result<Option<Document>, String> {
        Ok(None)
    }
}
