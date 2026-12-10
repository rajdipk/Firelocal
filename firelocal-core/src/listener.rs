use crate::model::Document;
use crate::query::StructuredQuery;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub type SnapshotCallback = Arc<dyn Fn(Vec<Document>) + Send + Sync>;

struct ListenerEntry {
    query: StructuredQuery,
    callback: SnapshotCallback,
    /// Last result delivered; callbacks fire only when it changes.
    last: Option<Vec<Document>>,
}

pub struct ListenerManager {
    listeners: Arc<Mutex<HashMap<u64, ListenerEntry>>>,
    next_id: AtomicU64,
}

impl Default for ListenerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ListenerManager {
    pub fn new() -> Self {
        Self {
            listeners: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(0),
        }
    }

    pub fn register(&self, query: StructuredQuery, callback: SnapshotCallback) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);

        let mut listeners = match self.listeners.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        listeners.insert(
            id,
            ListenerEntry {
                query,
                callback,
                last: None,
            },
        );
        id
    }

    pub fn unregister(&self, id: u64) {
        let mut listeners = match self.listeners.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        listeners.remove(&id);
    }

    /// Snapshot of registered listeners (id + query) taken under the lock.
    pub fn get_listener_snapshots(&self) -> Vec<(u64, StructuredQuery)> {
        let listeners = match self.listeners.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        listeners
            .iter()
            .map(|(id, entry)| (*id, entry.query.clone()))
            .collect()
    }

    /// Invoke a listener's callback if its result changed since the last
    /// delivery. The callback is cloned out under the lock and invoked after
    /// releasing it, so a callback may safely register or unregister
    /// listeners without deadlocking.
    pub fn notify(&self, id: u64, docs: Vec<Document>) {
        let callback = {
            let mut listeners = match self.listeners.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            match listeners.get_mut(&id) {
                Some(entry) if entry.last.as_ref() != Some(&docs) => {
                    entry.last = Some(docs.clone());
                    Some(entry.callback.clone())
                }
                _ => None,
            }
        };

        if let Some(callback) = callback {
            callback(docs);
        }
    }
}
