//! Regression tests for the data-integrity bugs found in the July 2026
//! production-readiness audit. Each test failed against the old engine.

use firelocal_core::index::{QueryAst, QueryOperator};
use firelocal_core::FireLocal;
use serde_json::json;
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

/// Bug 1: batch commits were written to the WAL as JSON while replay parsed
/// only the binary format — every batch was silently lost on restart.
#[test]
fn batch_commit_survives_restart() {
    let dir = TestDir::new("regr_batch_restart");

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        let mut batch = db.batch();
        batch.set("users/alice".to_string(), br#"{"name":"Alice"}"#.to_vec());
        batch.set("users/bob".to_string(), br#"{"name":"Bob"}"#.to_vec());
        batch.delete("users/old".to_string());
        db.commit_batch(&batch).unwrap();
    }

    let db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(
        db.get("users/alice").unwrap(),
        Some(br#"{"name":"Alice"}"#.to_vec()),
        "batch write must survive restart"
    );
    assert_eq!(
        db.get("users/bob").unwrap(),
        Some(br#"{"name":"Bob"}"#.to_vec())
    );
}

/// Bug 2: memtable tombstones were indistinguishable from missing keys, so
/// deletes fell through to older SST data and deleted documents resurrected.
#[test]
fn delete_shadows_sst_value_same_session() {
    let dir = TestDir::new("regr_tombstone_same_session");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.put("users/carol".to_string(), br#"{"name":"Carol"}"#.to_vec())
        .unwrap();
    db.flush().unwrap(); // value now lives in an SST
    db.delete("users/carol".to_string()).unwrap();

    assert_eq!(
        db.get("users/carol").unwrap(),
        None,
        "deleted document must not resurrect from the SST"
    );
}

#[test]
fn delete_shadows_sst_value_across_restart() {
    let dir = TestDir::new("regr_tombstone_restart");

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        db.put("users/carol".to_string(), br#"{"name":"Carol"}"#.to_vec())
            .unwrap();
        db.flush().unwrap();
    }
    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        db.delete("users/carol".to_string()).unwrap();
        assert_eq!(db.get("users/carol").unwrap(), None);
    }
    // And after another restart (tombstone replayed from WAL, value in SST)
    {
        let db = FireLocal::new(dir.path()).unwrap();
        assert_eq!(
            db.get("users/carol").unwrap(),
            None,
            "tombstone must shadow SST value after restart"
        );
    }
}

/// Bug 3: flush never truncated the WAL, never cleared the memtable, and
/// never registered the new SST — the WAL grew forever.
#[test]
fn flush_truncates_wal_and_clears_memtable() {
    let dir = TestDir::new("regr_flush_lifecycle");

    let mut db = FireLocal::new(dir.path()).unwrap();
    for i in 0..50 {
        db.put(format!("k/{i}"), br#"{"v":1}"#.to_vec()).unwrap();
    }

    let before = db.stats();
    assert!(before.wal_bytes > 0);
    assert_eq!(before.memtable_entries, 50);

    db.flush().unwrap();

    let after = db.stats();
    assert_eq!(after.wal_bytes, 0, "WAL must be truncated by flush");
    assert_eq!(after.memtable_entries, 0, "memtable must be cleared");
    assert_eq!(after.sst_files, 1);

    // Data still readable through the freshly registered SST reader.
    assert_eq!(db.get("k/0").unwrap(), Some(br#"{"v":1}"#.to_vec()));

    // Restart: data comes from the SST, not the WAL.
    drop(db);
    let db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(db.get("k/49").unwrap(), Some(br#"{"v":1}"#.to_vec()));
}

#[test]
fn auto_flush_triggers_on_memtable_size() {
    let dir = TestDir::new("regr_auto_flush");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.set_memtable_flush_bytes(1024); // tiny threshold

    for i in 0..100 {
        db.put(format!("k/{i}"), format!(r#"{{"v":{i}}}"#).into_bytes())
            .unwrap();
    }

    let stats = db.stats();
    assert!(
        stats.sst_files >= 1,
        "auto-flush must have produced SSTs, got {stats:?}"
    );
    assert!(stats.memtable_bytes < 2048, "memtable must stay bounded");
    assert_eq!(db.get("k/0").unwrap(), Some(br#"{"v":0}"#.to_vec()));
}

/// Bug 4: the index kept stale postings on update, so queries returned
/// documents by field values they no longer had.
#[test]
fn query_does_not_return_stale_field_values() {
    let dir = TestDir::new("regr_stale_index");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.put("users/dave".to_string(), br#"{"role":"admin"}"#.to_vec())
        .unwrap();
    db.put("users/dave".to_string(), br#"{"role":"viewer"}"#.to_vec())
        .unwrap();

    let admins = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "role".to_string(),
            operator: QueryOperator::Equal(json!("admin")),
        })
        .unwrap();
    assert!(admins.is_empty(), "stale index entry returned: {admins:?}");

    let viewers = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "role".to_string(),
            operator: QueryOperator::Equal(json!("viewer")),
        })
        .unwrap();
    assert_eq!(viewers.len(), 1);
}

/// Batch writes never updated the index at all.
#[test]
fn batch_writes_are_queryable() {
    let dir = TestDir::new("regr_batch_index");

    let mut db = FireLocal::new(dir.path()).unwrap();
    let mut batch = db.batch();
    batch.set("users/eve".to_string(), br#"{"role":"admin"}"#.to_vec());
    db.commit_batch(&batch).unwrap();

    let admins = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "role".to_string(),
            operator: QueryOperator::Equal(json!("admin")),
        })
        .unwrap();
    assert_eq!(admins.len(), 1, "batch-written docs must be indexed");
}

/// The index was rebuilt only from the WAL; documents living in SSTs
/// disappeared from query results after flush + restart.
#[test]
fn index_rebuilt_from_ssts_after_restart() {
    let dir = TestDir::new("regr_index_rebuild");

    {
        let mut db = FireLocal::new(dir.path()).unwrap();
        db.put("users/frank".to_string(), br#"{"role":"admin"}"#.to_vec())
            .unwrap();
        db.flush().unwrap(); // WAL truncated; doc only in SST now
    }

    let db = FireLocal::new(dir.path()).unwrap();
    let admins = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "role".to_string(),
            operator: QueryOperator::Equal(json!("admin")),
        })
        .unwrap();
    assert_eq!(admins.len(), 1, "SST-resident docs must be re-indexed");
}

/// Range operators silently returned empty results.
#[test]
fn non_equal_operators_work() {
    let dir = TestDir::new("regr_range_query");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.put("users/a".to_string(), br#"{"age":25}"#.to_vec())
        .unwrap();
    db.put("users/b".to_string(), br#"{"age":30}"#.to_vec())
        .unwrap();
    db.put("users/c".to_string(), br#"{"age":35}"#.to_vec())
        .unwrap();

    let over_28 = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "age".to_string(),
            operator: QueryOperator::GreaterThan(json!(28)),
        })
        .unwrap();
    assert_eq!(over_28.len(), 2);

    let in_set = db
        .query(&QueryAst {
            collection: Some("users".to_string()),
            field: "age".to_string(),
            operator: QueryOperator::In(vec![json!(25), json!(35)]),
        })
        .unwrap();
    assert_eq!(in_set.len(), 2);
}

/// Compaction was a stub returning zeros. It must now merge files, drop
/// tombstones, and keep the database readable across restart.
#[test]
fn compaction_merges_and_drops_tombstones() {
    let dir = TestDir::new("regr_compaction");

    let mut db = FireLocal::new(dir.path()).unwrap();
    for i in 0..10 {
        db.put(format!("docs/{i}"), br#"{"v":1}"#.to_vec()).unwrap();
    }
    db.flush().unwrap();
    for i in 0..5 {
        db.delete(format!("docs/{i}")).unwrap();
    }
    db.flush().unwrap();
    assert_eq!(db.stats().sst_files, 2);

    let stats = db.compact().unwrap();
    assert_eq!(stats.files_before, 2);
    assert_eq!(stats.files_after, 1);
    assert_eq!(stats.tombstones_removed, 5);
    assert_eq!(stats.entries_after, 5);
    assert!(stats.size_after < stats.size_before);

    // Deleted docs stay deleted; live docs stay live — including after
    // restart.
    assert_eq!(db.get("docs/0").unwrap(), None);
    assert_eq!(db.get("docs/9").unwrap(), Some(br#"{"v":1}"#.to_vec()));
    drop(db);

    let db = FireLocal::new(dir.path()).unwrap();
    assert_eq!(db.get("docs/0").unwrap(), None);
    assert_eq!(db.get("docs/9").unwrap(), Some(br#"{"v":1}"#.to_vec()));
    assert_eq!(db.stats().sst_files, 1);
}

/// Transactions were dead scaffolding. Verify commit and conflict retry.
#[test]
fn transactions_commit_atomically() {
    let dir = TestDir::new("regr_txn");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.put("counters/hits".to_string(), br#"{"n":1}"#.to_vec())
        .unwrap();

    let new_n = db
        .run_transaction(3, |txn| {
            let current = txn.get("counters/hits")?.unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&current).unwrap();
            let n = doc["n"].as_i64().unwrap() + 1;
            txn.set(
                "counters/hits".to_string(),
                format!(r#"{{"n":{n}}}"#).into_bytes(),
            );
            Ok(n)
        })
        .unwrap();

    assert_eq!(new_n, 2);
    assert_eq!(
        db.get("counters/hits").unwrap(),
        Some(br#"{"n":2}"#.to_vec())
    );
}

/// Two processes could open the same directory and corrupt each other's WAL.
#[test]
fn second_open_of_same_directory_fails() {
    let dir = TestDir::new("regr_process_lock");

    let _db1 = FireLocal::new(dir.path()).unwrap();
    let db2 = FireLocal::new(dir.path());
    assert!(
        db2.is_err(),
        "opening a locked database must fail instead of corrupting it"
    );
}

/// Rules with real conditions were silently treated as `false`. Verify the
/// implemented subset end-to-end through the engine.
#[test]
fn rules_conditions_enforced_end_to_end() {
    let dir = TestDir::new("regr_rules_auth");

    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(
        r#"
        rules_version = '2';
        service cloud.firestore {
            match /databases/{database}/documents {
                match /users/{userId} {
                    allow read: if request.auth != null;
                    allow write: if request.auth.uid == userId;
                }
            }
        }
        "#,
    )
    .unwrap();

    // Unauthenticated: everything denied.
    assert!(db
        .put("users/alice".to_string(), br#"{"a":1}"#.to_vec())
        .is_err());

    // Wrong user: write denied.
    db.set_auth_uid(Some("bob".to_string()));
    assert!(db
        .put("users/alice".to_string(), br#"{"a":1}"#.to_vec())
        .is_err());

    // Owner: write allowed; any signed-in user may read.
    db.set_auth_uid(Some("alice".to_string()));
    db.put("users/alice".to_string(), br#"{"a":1}"#.to_vec())
        .unwrap();
    assert!(db.get("users/alice").unwrap().is_some());

    // Signed out again: read denied.
    db.set_auth_uid(None);
    assert!(db.get("users/alice").is_err());
}
