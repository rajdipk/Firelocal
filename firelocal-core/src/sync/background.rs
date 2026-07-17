//! Background sync: a worker thread that periodically pushes locally
//! modified documents to the configured remote store.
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
//! - The dirty-document set is in-memory: documents modified before a crash
//!   are pushed again only when they are next written.
//! - Deletions are not propagated (RemoteStore has no delete operation).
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
    /// Spawn the worker. Every `interval` it pushes all dirty documents via
    /// [`FireLocal::sync_dirty`]. The database lock is held only while a
    /// sync pass runs.
    pub fn start<S: Storage>(db: Arc<Mutex<FireLocal<S>>>, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        let handle = std::thread::Builder::new()
            .name("firelocal-sync".to_string())
            .spawn(move || {
                // Sleep in short ticks so stop() is responsive even with
                // long intervals.
                let tick = Duration::from_millis(100).min(interval.max(Duration::from_millis(1)));
                let mut elapsed = Duration::ZERO;

                while !stop_flag.load(Ordering::Relaxed) {
                    std::thread::sleep(tick);
                    elapsed += tick;
                    if elapsed < interval {
                        continue;
                    }
                    elapsed = Duration::ZERO;

                    let mut db = match db.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match db.sync_dirty() {
                        Ok(0) => {}
                        Ok(n) => log::info!("background sync pushed {n} document(s)"),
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
    use crate::sync::RemoteStore;

    struct RecordingRemote {
        pushed: Arc<Mutex<Vec<String>>>,
    }

    impl RemoteStore for RecordingRemote {
        fn push(&self, doc: &Document) -> Result<(), String> {
            self.pushed.lock().unwrap().push(doc.path.clone());
            Ok(())
        }
        fn pull(&self, _path: &str) -> Result<Option<Document>, String> {
            Ok(None)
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
        assert_eq!(db.lock().unwrap().dirty_count(), 0);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
