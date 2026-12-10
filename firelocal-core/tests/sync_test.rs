#![cfg(feature = "sync")]
//! Sync: persistent outbox, delete propagation, collection pull, conflicts.

use firelocal_core::model::Document;
use firelocal_core::sync::{
    ConflictResolution, MemoryRemoteStore, PendingOp, RemoteDocument, RemoteStore,
};
use firelocal_core::FireLocal;
use serde_json::json;
use std::fs;
use std::sync::{Arc, Mutex};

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

fn doc(path: &str, fields: serde_json::Value) -> Document {
    Document {
        path: path.to_string(),
        fields: fields.as_object().unwrap().clone(),
        version: 0,
    }
}

fn get_json(db: &FireLocal, path: &str) -> Option<serde_json::Value> {
    db.get(path)
        .unwrap()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

#[test]
fn pending_changes_survive_restart_including_deletes() {
    let dir = TestDir::new("sync_outbox_restart");
    let remote = MemoryRemoteStore::new();

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        db.set_remote_store(Box::new(remote.clone()));
        db.put("users/a".into(), br#"{"n":1}"#.to_vec()).unwrap();
        db.put("users/b".into(), br#"{"n":2}"#.to_vec()).unwrap();
        db.delete("users/gone".into()).unwrap();
        assert_eq!(db.pending_count(), 3);
        // "Crash" before any sync.
    }

    // Survives a WAL replay...
    let mut db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(db.pending_count(), 3);
    // ...and a flush to SST + reopen.
    db.flush().unwrap();
    drop(db);
    let mut db = FireLocal::new(dir.path()).unwrap();
    let pending = db.pending_changes();
    assert_eq!(pending.len(), 3);
    assert_eq!(
        pending
            .iter()
            .find(|(p, _)| p == "users/gone")
            .unwrap()
            .1
            .op,
        PendingOp::Delete
    );

    // Outbox markers never leak into user-visible reads.
    assert!(db.list_documents("__firelocal__").unwrap().is_empty());
    assert_eq!(db.list_documents("users").unwrap().len(), 2);

    remote.put_remote(doc("users/gone", json!({"old": true})));
    db.set_remote_store(Box::new(remote.clone()));
    assert_eq!(db.sync_push_pending().unwrap(), 3);
    assert_eq!(db.pending_count(), 0);

    let paths: Vec<String> = remote.documents().into_iter().map(|d| d.doc.path).collect();
    assert_eq!(paths, ["users/a", "users/b"], "the delete propagated");

    // Cleared markers stay cleared across restart.
    drop(db);
    let db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(db.pending_count(), 0);
}

#[test]
fn writes_without_a_remote_are_not_tracked() {
    let dir = TestDir::new("sync_untracked");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.put("users/a".into(), br#"{"n":1}"#.to_vec()).unwrap();
    assert_eq!(db.pending_count(), 0);
    // Without a remote, pushing fails loudly rather than silently.
    assert!(db.sync_push_pending().is_err());

    // Existing data can be enqueued explicitly once sync is enabled.
    let remote = MemoryRemoteStore::new();
    db.set_remote_store(Box::new(remote.clone()));
    assert_eq!(db.mark_collection_pending("users").unwrap(), 1);
    assert_eq!(db.sync_push_pending().unwrap(), 1);
    assert_eq!(remote.documents().len(), 1);
}

#[test]
fn batches_and_transactions_are_tracked() {
    let dir = TestDir::new("sync_batches");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_remote_store(Box::new(MemoryRemoteStore::new()));

    let mut batch = db.batch();
    batch.set("users/a".into(), br#"{"n":1}"#.to_vec());
    batch.set("users/b".into(), br#"{"n":2}"#.to_vec());
    db.commit_batch(&batch).unwrap();
    db.run_transaction(1, |txn| {
        txn.set("counters/c".into(), br#"{"n":3}"#.to_vec());
        Ok(())
    })
    .unwrap();
    assert_eq!(db.pending_count(), 3);
}

#[test]
fn pull_collection_applies_remote_state_and_deletions() {
    let dir = TestDir::new("sync_pull_collection");
    let remote = MemoryRemoteStore::new();
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_remote_store(Box::new(remote.clone()));

    // Local state, pushed.
    db.put("todos/1".into(), br#"{"t":"one"}"#.to_vec())
        .unwrap();
    db.put("todos/2".into(), br#"{"t":"two"}"#.to_vec())
        .unwrap();
    db.sync_push_pending().unwrap();

    // Another client edits 1, deletes 2, adds 3 (and touches another
    // collection, which must not be pulled).
    remote.put_remote(doc("todos/1", json!({"t": "ONE"})));
    remote.delete_remote("todos/2");
    remote.put_remote(doc("todos/3", json!({"t": "three"})));
    remote.put_remote(doc("other/x", json!({})));

    let stats = db.sync_pull_collection("todos").unwrap();
    assert_eq!(stats.updated, 2);
    assert_eq!(stats.deleted, 1);
    assert_eq!(get_json(&db, "todos/1"), Some(json!({"t": "ONE"})));
    assert_eq!(get_json(&db, "todos/2"), None);
    assert_eq!(get_json(&db, "todos/3"), Some(json!({"t": "three"})));
    assert_eq!(get_json(&db, "other/x"), None);

    // Pulled state is not echoed back as pending.
    assert_eq!(db.pending_count(), 0);

    // A second pull is a no-op.
    assert_eq!(
        db.sync_pull_collection("todos").unwrap(),
        Default::default()
    );
}

#[test]
fn pending_local_changes_survive_a_pull() {
    let dir = TestDir::new("sync_pull_keeps_local");
    let remote = MemoryRemoteStore::new();
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_remote_store(Box::new(remote.clone()));

    // Created offline; not on the remote yet. A pull must not delete it.
    db.put("notes/new".into(), br#"{"t":"draft"}"#.to_vec())
        .unwrap();
    let stats = db.sync_pull_collection("notes").unwrap();
    assert_eq!(stats.kept_local, 1);
    assert!(db.get("notes/new").unwrap().is_some());

    // Deleted offline while the remote still has it: a pull must not
    // resurrect it; the next push deletes it remotely.
    remote.put_remote(doc("notes/old", json!({"t": "old"})));
    db.sync_pull_collection("notes").unwrap();
    // Make sure the remote's timestamp is older than the local delete.
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.delete("notes/old".into()).unwrap();
    db.sync_pull_collection("notes").unwrap();
    assert!(db.get("notes/old").unwrap().is_none());

    db.sync_push_pending().unwrap();
    let paths: Vec<String> = remote.documents().into_iter().map(|d| d.doc.path).collect();
    assert_eq!(paths, ["notes/new"]);
}

#[test]
fn conflict_resolution_strategies() {
    let dir = TestDir::new("sync_conflicts");
    let remote = MemoryRemoteStore::new();
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_remote_store(Box::new(remote.clone()));

    // Last write wins: remote edit made *after* the local edit wins.
    db.put("docs/a".into(), br#"{"v":"local"}"#.to_vec())
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    remote.put_remote(doc("docs/a", json!({"v": "remote"})));
    db.sync_pull("docs/a").unwrap();
    assert_eq!(get_json(&db, "docs/a"), Some(json!({"v": "remote"})));
    assert_eq!(db.pending_count(), 0, "losing local change is discarded");

    // ...and a local edit made after the remote edit wins.
    remote.put_remote(doc("docs/b", json!({"v": "remote"})));
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.put("docs/b".into(), br#"{"v":"local"}"#.to_vec())
        .unwrap();
    let stats = db.sync_pull("docs/b").unwrap();
    assert_eq!(stats.kept_local, 1);
    assert_eq!(get_json(&db, "docs/b"), Some(json!({"v": "local"})));

    // Client wins: even an older local change beats the remote.
    db.set_conflict_resolution(ConflictResolution::ClientWins);
    db.put("docs/c".into(), br#"{"v":"local"}"#.to_vec())
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    remote.put_remote(doc("docs/c", json!({"v": "remote"})));
    db.sync_pull("docs/c").unwrap();
    assert_eq!(get_json(&db, "docs/c"), Some(json!({"v": "local"})));

    // Server wins: the remote always replaces a pending change.
    db.set_conflict_resolution(ConflictResolution::ServerWins);
    remote.put_remote(doc("docs/d", json!({"v": "remote"})));
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.put("docs/d".into(), br#"{"v":"local"}"#.to_vec())
        .unwrap();
    db.sync_pull("docs/d").unwrap();
    assert_eq!(get_json(&db, "docs/d"), Some(json!({"v": "remote"})));
}

#[test]
fn two_devices_converge_through_a_shared_remote() {
    let dir_a = TestDir::new("sync_device_a");
    let dir_b = TestDir::new("sync_device_b");
    let cloud = MemoryRemoteStore::new();

    let mut phone = FireLocal::new(dir_a.path()).unwrap();
    phone.set_remote_store(Box::new(cloud.clone()));
    let mut laptop = FireLocal::new(dir_b.path()).unwrap();
    laptop.set_remote_store(Box::new(cloud.clone()));

    phone
        .put("lists/groceries".into(), br#"{"items":["rice"]}"#.to_vec())
        .unwrap();
    phone.sync_collections(&["lists"]).unwrap();
    laptop.sync_collections(&["lists"]).unwrap();
    assert_eq!(
        get_json(&laptop, "lists/groceries"),
        Some(json!({"items": ["rice"]}))
    );

    laptop.delete("lists/groceries".into()).unwrap();
    laptop.sync_collections(&["lists"]).unwrap();
    phone.sync_collections(&["lists"]).unwrap();
    assert_eq!(get_json(&phone, "lists/groceries"), None);
}

/// A failing remote leaves changes pending and stops the pass early.
#[test]
fn failed_push_keeps_changes_pending() {
    struct Offline(Arc<Mutex<usize>>);
    impl RemoteStore for Offline {
        fn push(&self, _: &Document) -> Result<(), String> {
            *self.0.lock().unwrap() += 1;
            Err("network unreachable".into())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Err("network unreachable".into())
        }
        fn pull(&self, _: &str) -> Result<Option<RemoteDocument>, String> {
            Err("network unreachable".into())
        }
        fn list(&self, _: &str) -> Result<Vec<RemoteDocument>, String> {
            Err("network unreachable".into())
        }
    }

    let dir = TestDir::new("sync_offline");
    let attempts = Arc::new(Mutex::new(0));
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_remote_store(Box::new(Offline(attempts.clone())));
    for i in 0..5 {
        db.put(format!("q/{i}"), br#"{}"#.to_vec()).unwrap();
    }
    assert_eq!(db.sync_push_pending().unwrap(), 0);
    assert_eq!(db.pending_count(), 5);
    assert_eq!(*attempts.lock().unwrap(), 1, "stops at the first failure");
    assert!(db.sync_pull_collection("q").is_err());
    assert_eq!(db.list_documents("q").unwrap().len(), 5);
}
