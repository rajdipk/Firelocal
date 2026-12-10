//! Two "devices" sharing data through a remote store, with one of them
//! going offline. Runs entirely in-process — no cloud account needed.
//!
//!     cargo run -p firelocal-core --example sync_demo
//!
//! Swap `MemoryRemoteStore` for `firebase::FirebaseClient` to sync through
//! Cloud Firestore or the Firestore emulator instead.

use firelocal_core::api::Database;
use firelocal_core::sync::MemoryRemoteStore;
use serde_json::json;

fn main() -> std::io::Result<()> {
    let base = std::env::temp_dir().join("firelocal-sync-demo");
    let _ = std::fs::remove_dir_all(&base);

    let cloud = MemoryRemoteStore::new();
    let phone = Database::open(base.join("phone"))?;
    let laptop = Database::open(base.join("laptop"))?;
    phone.enable_sync(cloud.clone());
    laptop.enable_sync(cloud.clone());

    // The phone adds items and syncs.
    let groceries = phone.collection("lists/groceries/items");
    groceries
        .doc("rice")
        .set(json!({"qty": 1, "done": false}))?;
    groceries.doc("dal").set(json!({"qty": 2, "done": false}))?;
    println!(
        "phone  push: {:?}",
        phone.sync_now(&["lists/groceries/items"])?
    );

    // The laptop pulls them and starts listening for changes.
    println!(
        "laptop pull: {:?}",
        laptop.sync_now(&["lists/groceries/items"])?
    );
    let items = laptop.collection("lists/groceries/items");
    let _listener = items
        .where_("done", "==", json!(false))?
        .on_snapshot(|docs| {
            let names: Vec<&str> = docs.iter().map(|d| d.id()).collect();
            println!("laptop sees to-buy: {names:?}");
        });

    // The phone goes "offline": writes keep working and queue up, even
    // across an app restart (pending changes are stored in the WAL).
    groceries.doc("rice").update(json!({"done": true}))?;
    groceries.doc("dal").delete()?;
    groceries.doc("tea").set(json!({"qty": 1, "done": false}))?;
    println!(
        "phone pending changes while offline: {}",
        phone.lock().pending_count()
    );
    // Every handle (Database, CollectionRef, DocumentRef) shares the engine;
    // it closes when the last one is dropped.
    drop(groceries);
    drop(phone);
    let phone = Database::open(base.join("phone"))?;
    phone.enable_sync(cloud.clone());
    println!(
        "after restart, still pending: {}",
        phone.lock().pending_count()
    );

    // Back online: push, then the laptop pulls (its listener fires).
    phone.sync_now(&[])?;
    laptop.sync_now(&["lists/groceries/items"])?;

    let all: Vec<_> = items
        .get()?
        .into_iter()
        .map(|d| (d.id().to_string(), d.data()))
        .collect();
    println!("laptop final state: {all:?}");
    Ok(())
}
