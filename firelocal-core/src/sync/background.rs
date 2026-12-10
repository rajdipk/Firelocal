//! Background sync: a worker thread that periodically pushes pending local
//! changes to the configured remote store and, optionally, pulls a set of
//! collections back.
//!
//! ```no_run
//! use firelocal_core::sync::background::BackgroundSync;
//! use firelocal_core::sync::MockRemoteStore;
//! use firelocal_core::FireLocal;
//! use std::sync::{Arc, Mutex};
//! use std::time::Duration;
//!
//! let mut db = FireLocal::new("./data").unwrap();
//! db.set_remote_store(Box::new(MockRemoteStore));
//! let db = Arc::new(Mutex::new(db));
//!
//! let worker = BackgroundSync::start(db.clone(), Duration::from_secs(30));
//! // ... application writes through `db` as usual ...
//! worker.stop(); // or just drop it
//! ```
//!
//! Notes:
//! - Pending changes are persisted (see [`crate::sync`]), so nothing is lost
//!   if the app exits before a pass runs; the next pass pushes it.
//! - The database mutex is held for the whole pass, including network I/O.
//!   Keep the interval reasonable and the remote reachable-or-failing-fast.
//! - If no remote store is configured, the worker logs an error and stops.

use crate::store::io::Storage;
use crate::FireLocal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub struct BackgroundSync {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundSync {
    /// Spawn a push-only worker: every `interval` it pushes all pending
    /// changes via [`FireLocal::sync_push_pending`].
    pub fn start<S: Storage>(db: Arc<Mutex<FireLocal<S>>>, interval: Duration) -> Self {
        Self::start_with_collections(db, interval, Vec::new())
    }

    /// Spawn a two-way worker: every `interval` it pushes pending changes,
    /// then pulls each of `collections` (see
    /// [`FireLocal::sync_collections`]). The first pass runs immediately.
    pub fn start_with_collections<S: Storage>(
        db: Arc<Mutex<FireLocal<S>>>,
        interval: Duration,
        collections: Vec<String>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        let handle = std::thread::Builder::new()
            .name("firelocal-sync".to_string())
            .spawn(move || {
                // Sleep in short ticks so stop() is responsive even with
                // long intervals.
                let tick = Duration::from_millis(100).min(interval.max(Duration::from_millis(1)));
                // Two-way workers sync right away so the app starts fresh.
                let mut elapsed = if collections.is_empty() {
                    Duration::ZERO
                } else {
                    interval
                };

                while !stop_flag.load(Ordering::Relaxed) {
                    if elapsed < interval {
                        std::thread::sleep(tick);
                        elapsed += tick;
                        continue;
                    }
                    elapsed = Duration::ZERO;

                    let mut db = match db.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    let refs: Vec<&str> = collections.iter().map(String::as_str).collect();
                    match db.sync_collections(&refs) {
                        Ok(report) if report == Default::default() => {}
                        Ok(report) => log::info!("background sync: {report:?}"),
                        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                            log::error!("background sync stopping: {e}");
                            break;
                        }
                        Err(e) => log::warn!("background sync error (will retry): {e}"),
                    }
                }
            })
            .expect("failed to spawn firelocal-sync thread");

        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Signal the worker to stop and wait for it to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// True while the worker thread is alive.
    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BackgroundSync {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Document;
    use crate::sync::{RemoteDocument, RemoteStore};

    struct RecordingRemote {
        pushed: Arc<Mutex<Vec<String>>>,
    }

    impl RemoteStore for RecordingRemote {
        fn push(&self, doc: &Document) -> Result<(), String> {
            self.pushed.lock().unwrap().push(doc.path.clone());
            Ok(())
        }
        fn delete(&self, path: &str) -> Result<(), String> {
            self.pushed.lock().unwrap().push(format!("-{path}"));
            Ok(())
        }
        fn pull(&self, _path: &str) -> Result<Option<RemoteDocument>, String> {
            Ok(None)
        }
        fn list(&self, _collection: &str) -> Result<Vec<RemoteDocument>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn background_worker_pushes_dirty_documents() {
        let dir = std::env::temp_dir().join("firelocal_bg_sync_test");
        let _ = std::fs::remove_dir_all(&dir);

        let pushed = Arc::new(Mutex::new(Vec::new()));
        let mut db = FireLocal::new(&dir).unwrap();
        db.set_remote_store(Box::new(RecordingRemote {
            pushed: pushed.clone(),
        }));
        let db = Arc::new(Mutex::new(db));

        let worker = BackgroundSync::start(db.clone(), Duration::from_millis(50));

        db.lock()
            .unwrap()
            .put("users/alice".to_string(), br#"{"name":"Alice"}"#.to_vec())
            .unwrap();

        // Wait (bounded) for the worker to run a pass.
        for _ in 0..100 {
            if !pushed.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        worker.stop();
        assert_eq!(pushed.lock().unwrap().as_slice(), ["users/alice"]);
        assert_eq!(db.lock().unwrap().pending_count(), 0);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
