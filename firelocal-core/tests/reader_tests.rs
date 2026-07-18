//! Tests for the read-only attach reader (`firelocal_core::reader::DbReader`)
//! that powers `firelocal console` against a live database.

use firelocal_core::reader::DbReader;
use firelocal_core::FireLocal;
use std::fs;

const ALLOW_ALL: &str = "service cloud.firestore { match /databases/{database}/documents { match /{document=**} { allow read, write: if true; } } }";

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

#[test]
fn attaches_to_live_db_and_tails_wal() {
    let dir = TestDir::new("reader_live_tail");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(ALLOW_ALL).unwrap();
    db.put("users/alice".to_string(), br#"{"n":1}"#.to_vec())
        .unwrap();

    // Attach while the writer holds the process lock.
    let mut reader = DbReader::open(dir.path()).unwrap();
    assert_eq!(reader.get("users/alice"), Some(br#"{"n":1}"#.as_slice()));

    // New writes become visible after refresh.
    db.put("users/bob".to_string(), br#"{"n":2}"#.to_vec())
        .unwrap();
    assert!(reader.refresh().unwrap());
    assert_eq!(reader.get("users/bob"), Some(br#"{"n":2}"#.as_slice()));

    // No change → refresh reports false.
    assert!(!reader.refresh().unwrap());

    // Deletes become visible too.
    db.delete("users/alice".to_string()).unwrap();
    assert!(reader.refresh().unwrap());
    assert_eq!(reader.get("users/alice"), None);
    assert_eq!(reader.len(), 1);
}

#[test]
fn batch_commits_apply_atomically() {
    let dir = TestDir::new("reader_batch");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(ALLOW_ALL).unwrap();

    let mut reader = DbReader::open(dir.path()).unwrap();

    let mut batch = db.batch();
    batch.set("a/1".to_string(), br#"{"v":1}"#.to_vec());
    batch.set("a/2".to_string(), br#"{"v":2}"#.to_vec());
    batch.delete("a/3".to_string());
    db.commit_batch(&batch).unwrap();

    reader.refresh().unwrap();
    assert_eq!(reader.get("a/1"), Some(br#"{"v":1}"#.as_slice()));
    assert_eq!(reader.get("a/2"), Some(br#"{"v":2}"#.as_slice()));
    assert_eq!(reader.get("a/3"), None);
}

#[test]
fn survives_flush_and_compaction() {
    let dir = TestDir::new("reader_flush_compact");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(ALLOW_ALL).unwrap();
    for i in 0..20 {
        db.put(
            format!("docs/{i:03}"),
            format!(r#"{{"i":{i}}}"#).into_bytes(),
        )
        .unwrap();
    }

    let mut reader = DbReader::open(dir.path()).unwrap();
    assert_eq!(reader.len(), 20);

    // Flush truncates the WAL and creates an SST; the reader rebuilds.
    db.flush().unwrap();
    db.put("docs/extra".to_string(), br#"{"i":-1}"#.to_vec())
        .unwrap();
    db.delete("docs/000".to_string()).unwrap();
    reader.refresh().unwrap();
    assert_eq!(reader.len(), 20); // 20 - 1 deleted + 1 extra
    assert_eq!(reader.get("docs/000"), None);
    assert_eq!(reader.get("docs/extra"), Some(br#"{"i":-1}"#.as_slice()));

    // Compaction rewrites the SST set; the reader rebuilds again.
    db.flush().unwrap();
    db.compact().unwrap();
    reader.refresh().unwrap();
    assert_eq!(reader.len(), 20);
    assert_eq!(reader.get("docs/000"), None);
    assert_eq!(reader.get("docs/019"), Some(br#"{"i":19}"#.as_slice()));
}

#[test]
fn scan_prefix_orders_and_limits() {
    let dir = TestDir::new("reader_scan");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(ALLOW_ALL).unwrap();
    db.put("users/a".to_string(), br#"{"u":1}"#.to_vec())
        .unwrap();
    db.put("users/b".to_string(), br#"{"u":2}"#.to_vec())
        .unwrap();
    db.put("orders/1".to_string(), br#"{"o":1}"#.to_vec())
        .unwrap();

    let reader = DbReader::open(dir.path()).unwrap();
    let users = reader.scan_prefix("users/", 10);
    assert_eq!(
        users.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        vec!["users/a", "users/b"]
    );
    let all = reader.scan_prefix("", 2);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].0, "orders/1");
}

#[test]
fn tolerates_partial_trailing_frame() {
    use std::io::Write;

    let dir = TestDir::new("reader_partial_frame");
    let mut db = FireLocal::new(dir.path()).unwrap();
    db.load_rules(ALLOW_ALL).unwrap();
    db.put("k/1".to_string(), br#"{"v":1}"#.to_vec()).unwrap();

    let mut reader = DbReader::open(dir.path()).unwrap();

    // Simulate an append caught mid-write: a frame header promising more
    // bytes than exist yet.
    let wal = std::path::Path::new(dir.path()).join("wal.log");
    let mut f = fs::OpenOptions::new().append(true).open(&wal).unwrap();
    f.write_all(&100u32.to_le_bytes()).unwrap();
    f.write_all(&0u32.to_le_bytes()).unwrap();
    f.write_all(b"short").unwrap();
    drop(f);

    // The partial frame is ignored, the view stays consistent.
    reader.refresh().unwrap();
    assert_eq!(reader.get("k/1"), Some(br#"{"v":1}"#.as_slice()));
    assert_eq!(reader.len(), 1);
}
