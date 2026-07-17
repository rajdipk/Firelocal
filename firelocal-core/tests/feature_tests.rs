//! Tests for the production-hardening features: indexed SST lookups,
//! durability modes, and dirty-document sync tracking.

use firelocal_core::{Durability, FireLocal};
use std::fs;

struct TestDir(&'static str);

impl TestDir {
    fn new(name: &'static str) -> Self {
        let _ = fs::remove_dir_all(name);
        Self(name)
    }
    fn path(&self) -> &str {
        self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

/// SST v2: indexed point lookups must stay correct across many keys,
/// multiple SST files, restarts, and compaction.
#[test]
fn indexed_sst_lookups_are_correct() {
    let dir = TestDir::new("feat_sst_index");

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        for i in 0..500 {
            db.put(
                format!("users/{i:04}"),
                format!(r#"{{"v":{i}}}"#).into_bytes(),
            )
            .unwrap();
            if i % 100 == 99 {
                db.flush().unwrap(); // several v2 SST files
            }
        }
    }

    let mut db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(db.stats().sst_files, 5);

    for i in [0, 1, 99, 100, 250, 499] {
        assert_eq!(
            db.get(&format!("users/{i:04}")).unwrap(),
            Some(format!(r#"{{"v":{i}}}"#).into_bytes()),
            "users/{i:04} must be found via the SST index"
        );
    }
    // Absent keys: rejected by the bloom filter / sorted-scan cutoff.
    assert_eq!(db.get("users/9999").unwrap(), None);
    assert_eq!(db.get("aaaa/0").unwrap(), None);
    assert_eq!(db.get("zzzz/0").unwrap(), None);

    // Still correct after merging everything into one v2 file.
    db.compact().unwrap();
    assert_eq!(
        db.get("users/0250").unwrap(),
        Some(br#"{"v":250}"#.to_vec())
    );
    assert_eq!(db.get("users/9999").unwrap(), None);
}

/// Relaxed durability: writes are acknowledged without per-commit fsync but
/// must survive an explicit sync() + reopen, and a clean drop must flush
/// pending WAL appends.
#[test]
fn relaxed_durability_persists_after_sync_and_close() {
    let dir = TestDir::new("feat_relaxed_sync");

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        db.set_durability(Durability::Relaxed);
        for i in 0..50 {
            db.put(format!("k/{i}"), br#"{"v":1}"#.to_vec()).unwrap();
        }
        db.sync().unwrap();
    }
    {
        let db = FireLocal::new(dir.path()).unwrap();
        assert_eq!(db.get("k/49").unwrap(), Some(br#"{"v":1}"#.to_vec()));
    }

    // Without an explicit sync, Drop must flush buffered appends.
    let dir2 = TestDir::new("feat_relaxed_drop");
    {
        let mut db = FireLocal::new(dir2.path()).unwrap();
        db.set_durability(Durability::Relaxed);
        db.put("k/only".to_string(), br#"{"v":2}"#.to_vec())
            .unwrap();
    } // drop
    {
        let db = FireLocal::new(dir2.path()).unwrap();
        assert_eq!(db.get("k/only").unwrap(), Some(br#"{"v":2}"#.to_vec()));
    }
}

/// Relaxed durability must not weaken flush(): once flush() returns, data
/// lives in a durable SST and the WAL is truncated.
#[test]
fn relaxed_durability_flush_is_still_durable() {
    let dir = TestDir::new("feat_relaxed_flush");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_durability(Durability::Relaxed);
    db.put("k/1".to_string(), br#"{"v":1}"#.to_vec()).unwrap();
    db.flush().unwrap();

    let stats = db.stats();
    assert_eq!(stats.wal_bytes, 0);
    assert_eq!(stats.sst_files, 1);
    assert_eq!(db.get("k/1").unwrap(), Some(br#"{"v":1}"#.to_vec()));
}

/// Dirty tracking feeds sync_dirty: writes mark documents, pushes clear
/// them, failures keep them marked.
#[cfg(feature = "sync")]
#[test]
fn sync_dirty_pushes_and_clears() {
    use firelocal_core::model::Document;
    use firelocal_core::sync::RemoteStore;
    use std::sync::{Arc, Mutex};

    struct Recording(Arc<Mutex<Vec<String>>>);
    impl RemoteStore for Recording {
        fn push(&self, doc: &Document) -> Result<(), String> {
            self.0.lock().unwrap().push(doc.path.clone());
            Ok(())
        }
        fn pull(&self, _: &str) -> Result<Option<Document>, String> {
            Ok(None)
        }
    }

    let dir = TestDir::new("feat_sync_dirty");
    let pushed = Arc::new(Mutex::new(Vec::new()));

    let mut db = FireLocal::new(dir.path()).unwrap();

    // Without a remote configured, sync_dirty must fail loudly, not silently.
    db.put("users/a".to_string(), br#"{"v":1}"#.to_vec())
        .unwrap();
    assert_eq!(db.dirty_count(), 1);
    assert!(db.sync_dirty().is_err());

    db.set_remote_store(Box::new(Recording(pushed.clone())));
    db.put("users/b".to_string(), br#"{"v":2}"#.to_vec())
        .unwrap();

    let n = db.sync_dirty().unwrap();
    assert_eq!(n, 2);
    assert_eq!(db.dirty_count(), 0);

    let mut got = pushed.lock().unwrap().clone();
    got.sort();
    assert_eq!(got, ["users/a", "users/b"]);

    // No new writes: nothing to push.
    assert_eq!(db.sync_dirty().unwrap(), 0);
}
