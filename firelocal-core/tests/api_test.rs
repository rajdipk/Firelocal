//! The Firestore-style handle API (`firelocal_core::api`).

use firelocal_core::api::Database;
use firelocal_core::field_value::FieldValue;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::sync::{Arc, Mutex};

struct TestDir(&'static str);

impl TestDir {
    fn new(name: &'static str) -> Self {
        let _ = fs::remove_dir_all(name);
        Self(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

#[test]
fn crud_and_typed_documents() {
    let dir = TestDir::new("tmp_api_crud");
    let db = Database::open(dir.0).unwrap();
    let users = db.collection("users");

    users
        .doc("alice")
        .set(json!({"name": "Alice", "age": 30, "tags": ["a"]}))
        .unwrap();
    let alice = users.doc("alice").get().unwrap().unwrap();
    assert_eq!(alice.id(), "alice");
    assert_eq!(alice.get("name"), Some(&json!("Alice")));
    // Stored as plain JSON (not an envelope), so raw reads see the same data.
    assert_eq!(
        db.lock().get("users/alice").unwrap().unwrap(),
        serde_json::to_vec(&json!({"age": 30, "name": "Alice", "tags": ["a"]})).unwrap()
    );

    // update merges and applies FieldValue sentinels.
    users
        .doc("alice")
        .update(json!({
            "age": FieldValue::increment(1),
            "tags": FieldValue::array_union(vec![json!("b")]),
            "name": FieldValue::delete(),
            "city": "Kolkata",
        }))
        .unwrap();
    assert_eq!(
        users.doc("alice").get().unwrap().unwrap().data(),
        json!({"age": 31, "tags": ["a", "b"], "city": "Kolkata"})
    );
    assert!(users.doc("nobody").update(json!({"x": 1})).is_err());

    // add() generates Firestore-style ids.
    let added = users.add(json!({"name": "Bob"})).unwrap();
    assert_eq!(added.id().len(), 20);
    assert!(added.exists().unwrap());

    // Typed structs.
    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Profile {
        bio: String,
        followers: u32,
    }
    let p = Profile {
        bio: "hi".into(),
        followers: 3,
    };
    let profile = users.doc("alice").collection("meta").doc("profile");
    assert_eq!(profile.path(), "users/alice/meta/profile");
    assert_eq!(profile.parent().path(), "users/alice/meta");
    profile.set_as(&p).unwrap();
    assert_eq!(profile.get_as::<Profile>().unwrap(), Some(p));

    // Collection listing includes only direct children.
    assert_eq!(users.get().unwrap().len(), 2);

    users.doc("alice").delete().unwrap();
    assert!(users.doc("alice").get().unwrap().is_none());
    assert!(db.doc("not-an-object/x").set(json!([1, 2])).is_err());
}

#[test]
fn queries_filter_sort_and_limit() {
    let dir = TestDir::new("tmp_api_queries");
    let db = Database::open(dir.0).unwrap();
    let cities = db.collection("cities");
    for (id, name, pop, state, tags) in [
        ("kol", "Kolkata", 15_000_000, "WB", vec!["metro", "port"]),
        ("how", "Howrah", 1_100_000, "WB", vec!["port"]),
        ("pun", "Pune", 7_000_000, "MH", vec!["metro"]),
        ("mum", "Mumbai", 21_000_000, "MH", vec!["metro", "port"]),
    ] {
        cities
            .doc(id)
            .set(json!({"name": name, "pop": pop, "state": state, "tags": tags}))
            .unwrap();
    }

    let ids = |docs: Vec<firelocal_core::model::Document>| -> Vec<String> {
        docs.iter().map(|d| d.id().to_string()).collect()
    };

    let wb_by_pop = cities
        .where_("state", "==", json!("WB"))
        .unwrap()
        .order_by("pop", "desc")
        .unwrap()
        .get()
        .unwrap();
    assert_eq!(ids(wb_by_pop), ["kol", "how"]);

    let big_ports = cities
        .where_("tags", "array-contains", json!("port"))
        .unwrap()
        .where_("pop", ">", json!(5_000_000))
        .unwrap()
        .order_by("name", "asc")
        .unwrap()
        .get()
        .unwrap();
    assert_eq!(ids(big_ports), ["kol", "mum"]);

    let top2 = cities
        .order_by("pop", "desc")
        .unwrap()
        .limit(2)
        .get()
        .unwrap();
    assert_eq!(ids(top2), ["mum", "kol"]);

    let not_mh = cities
        .where_("state", "not-in", json!(["MH"]))
        .unwrap()
        .get()
        .unwrap();
    assert_eq!(not_mh.len(), 2);

    assert!(cities.where_("pop", "~", json!(1)).is_err());
}

#[test]
fn listeners_fire_on_relevant_changes_only() {
    let dir = TestDir::new("tmp_api_listeners");
    let db = Database::open(dir.0).unwrap();
    let users = db.collection("users");

    let active_calls = Arc::new(Mutex::new(Vec::<usize>::new()));
    let sink = active_calls.clone();
    let reg = users
        .where_("active", "==", json!(true))
        .unwrap()
        .on_snapshot(move |docs| sink.lock().unwrap().push(docs.len()));

    let doc_calls = Arc::new(Mutex::new(Vec::<bool>::new()));
    let sink = doc_calls.clone();
    let doc_reg = users
        .doc("alice")
        .on_snapshot(move |doc| sink.lock().unwrap().push(doc.is_some()));

    users.doc("alice").set(json!({"active": true})).unwrap();
    users.doc("bob").set(json!({"active": true})).unwrap();
    users.doc("carol").set(json!({"active": false})).unwrap(); // no change
    db.collection("other").doc("x").set(json!({})).unwrap(); // no change
    users.doc("alice").delete().unwrap();

    assert_eq!(*active_calls.lock().unwrap(), [0, 1, 2, 1]);
    assert_eq!(*doc_calls.lock().unwrap(), [false, true, false]);

    reg.remove();
    doc_reg.remove();
    users.doc("dave").set(json!({"active": true})).unwrap();
    assert_eq!(active_calls.lock().unwrap().len(), 4);
}

#[test]
fn batches_and_transactions() {
    let dir = TestDir::new("tmp_api_batch_txn");
    let db = Database::open(dir.0).unwrap();
    let counters = db.collection("counters");

    let mut batch = db.batch();
    batch.set(&counters.doc("a"), json!({"n": 1})).unwrap();
    batch.set(&counters.doc("b"), json!({"n": 2})).unwrap();
    batch.commit().unwrap();
    assert_eq!(counters.get().unwrap().len(), 2);

    let total = db
        .run_transaction(3, |tx| {
            let a = tx.get(&counters.doc("a"))?.unwrap();
            let b = tx.get(&counters.doc("b"))?.unwrap();
            let sum = a.get("n").unwrap().as_i64().unwrap() + b.get("n").unwrap().as_i64().unwrap();
            tx.set(&counters.doc("sum"), json!({"n": sum}))?;
            tx.delete(&counters.doc("a"));
            Ok(sum)
        })
        .unwrap();
    assert_eq!(total, 3);
    assert_eq!(
        counters.doc("sum").get().unwrap().unwrap().data(),
        json!({"n": 3})
    );
    assert!(!counters.doc("a").exists().unwrap());
}

#[cfg(feature = "sync")]
#[test]
fn handle_sync_round_trip() {
    use firelocal_core::sync::MemoryRemoteStore;

    let dir_a = TestDir::new("tmp_api_sync_a");
    let dir_b = TestDir::new("tmp_api_sync_b");
    let cloud = MemoryRemoteStore::new();

    let a = Database::open(dir_a.0).unwrap();
    a.enable_sync(cloud.clone());
    let b = Database::open(dir_b.0).unwrap();
    b.enable_sync(cloud.clone());

    a.collection("notes")
        .doc("n1")
        .set(json!({"t": "hello"}))
        .unwrap();
    assert_eq!(a.sync_now(&["notes"]).unwrap().pushed, 1);
    assert_eq!(b.sync_now(&["notes"]).unwrap().pulled.updated, 1);
    assert_eq!(
        b.collection("notes")
            .doc("n1")
            .get()
            .unwrap()
            .unwrap()
            .data(),
        json!({"t": "hello"})
    );
}
