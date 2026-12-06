//! Firestore-style handle API.
//!
//! ```no_run
//! use firelocal_core::api::Database;
//! use serde_json::json;
//!
//! let db = Database::open("./data")?;
//! let users = db.collection("users");
//!
//! users.doc("alice").set(json!({"name": "Alice", "age": 30}))?;
//! let bob = users.add(json!({"name": "Bob", "age": 17}))?; // auto id
//!
//! let adults = users
//!     .where_("age", ">=", json!(18))?
//!     .order_by("name", "asc")?
//!     .get()?;
//! assert_eq!(adults[0].id(), "alice");
//!
//! bob.update(json!({"age": 18}))?;      // merge fields
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! [`Database`] is a cheap, cloneable, thread-safe handle (an
//! `Arc<Mutex<FireLocal>>` underneath), so it can be stored in app state and
//! shared across threads. Use [`Database::lock`] to reach the full engine
//! API (flush, compact, rules, stats...).
//!
//! **Listener callbacks** run synchronously inside the write that triggered
//! them, while the database is locked: a callback must not call back into
//! the same `Database` (it would deadlock). Hand the data off to a channel
//! or your UI framework instead.

use crate::field_value::{process_field_values, FieldValue};
use crate::model::Document;
use crate::query::{Direction, Filter, FilterOp, OrderBy, StructuredQuery};
use crate::transaction::{Transaction, WriteBatch};
use crate::FireLocal;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn to_object(data: Value) -> io::Result<Map<String, Value>> {
    match data {
        Value::Object(map) => Ok(map),
        other => Err(invalid(format!(
            "document data must be a JSON object, got {}",
            match other {
                Value::Null => "null",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Array(_) => "an array",
                Value::Object(_) => unreachable!(),
            }
        ))),
    }
}

fn serialize<T: Serialize>(value: &T) -> io::Result<Value> {
    serde_json::to_value(value).map_err(|e| invalid(e.to_string()))
}

/// A Firestore-style auto id: 20 characters from `[A-Za-z0-9]`.
pub fn auto_id() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let more = *uuid::Uuid::new_v4().as_bytes();
    bytes
        .iter()
        .chain(more.iter())
        .take(20)
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}

/// A thread-safe handle to a FireLocal database.
#[derive(Clone)]
pub struct Database {
    inner: Arc<Mutex<FireLocal>>,
}

impl Database {
    /// Open (or create) the database in directory `path`.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        Ok(Self::from_engine(FireLocal::new(path)?))
    }

    /// Wrap an engine instance you configured yourself.
    pub fn from_engine(db: FireLocal) -> Self {
        Self::from_shared(Arc::new(Mutex::new(db)))
    }

    /// Wrap an already shared engine.
    pub fn from_shared(inner: Arc<Mutex<FireLocal>>) -> Self {
        Self { inner }
    }

    /// The shared engine, e.g. for [`crate::sync::background::BackgroundSync`].
    pub fn shared(&self) -> Arc<Mutex<FireLocal>> {
        self.inner.clone()
    }

    /// Lock the engine for direct access to its full API.
    pub fn lock(&self) -> MutexGuard<'_, FireLocal> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            log::warn!("database mutex poisoned; continuing with recovered state");
            poisoned.into_inner()
        })
    }

    pub fn collection(&self, path: &str) -> CollectionRef {
        CollectionRef {
            db: self.clone(),
            path: path.trim_matches('/').to_string(),
        }
    }

    pub fn doc(&self, path: &str) -> DocumentRef {
        DocumentRef {
            db: self.clone(),
            path: path.trim_matches('/').to_string(),
        }
    }

    /// Start an atomic write batch.
    pub fn batch(&self) -> Batch {
        Batch {
            db: self.clone(),
            batch: WriteBatch::new(),
        }
    }

    /// Run a read-write transaction with optimistic concurrency control.
    /// The closure may run several times (up to `max_attempts`) if documents
    /// it read change before commit; all its writes commit atomically.
    pub fn run_transaction<T, F>(&self, max_attempts: u32, f: F) -> io::Result<T>
    where
        F: Fn(&mut Tx<'_, '_>) -> io::Result<T>,
    {
        self.lock()
            .run_transaction(max_attempts, |txn| f(&mut Tx { txn }))
    }

    /// Enable sync with a remote store and start tracking local changes.
    /// See [`FireLocal::set_remote_store`].
    #[cfg(feature = "sync")]
    pub fn enable_sync(&self, remote: impl crate::sync::RemoteStore + 'static) {
        self.lock().set_remote_store(Box::new(remote));
    }

    /// Push pending local changes, then pull `collections`.
    #[cfg(feature = "sync")]
    pub fn sync_now(&self, collections: &[&str]) -> io::Result<crate::sync::SyncReport> {
        self.lock().sync_collections(collections)
    }

    /// Sync in the background every `interval`: push pending changes, then
    /// pull `collections`. Stops when the returned worker is dropped.
    #[cfg(all(feature = "sync", not(target_arch = "wasm32")))]
    pub fn start_background_sync(
        &self,
        interval: std::time::Duration,
        collections: &[&str],
    ) -> crate::sync::background::BackgroundSync {
        crate::sync::background::BackgroundSync::start_with_collections(
            self.shared(),
            interval,
            collections.iter().map(|c| c.to_string()).collect(),
        )
    }
}

/// A reference to a collection, e.g. `users` or `users/alice/posts`.
#[derive(Clone)]
pub struct CollectionRef {
    db: Database,
    path: String,
}

impl CollectionRef {
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn doc(&self, id: &str) -> DocumentRef {
        DocumentRef {
            db: self.db.clone(),
            path: format!("{}/{}", self.path, id),
        }
    }

    /// Create a document with an auto-generated id.
    pub fn add(&self, data: Value) -> io::Result<DocumentRef> {
        let doc = self.doc(&auto_id());
        doc.set(data)?;
        Ok(doc)
    }

    /// Every document in the collection, sorted by id.
    pub fn get(&self) -> io::Result<Vec<Document>> {
        self.db.lock().list_documents(&self.path)
    }

    /// A query over this collection with no constraints yet.
    pub fn query(&self) -> Query {
        Query {
            db: self.db.clone(),
            q: StructuredQuery::new(self.path.clone()),
        }
    }

    /// Filter with a Firestore operator: `==`, `!=`, `<`, `<=`, `>`, `>=`,
    /// `in`, `not-in`, `array-contains`, `array-contains-any`.
    pub fn where_(&self, field: &str, op: &str, value: Value) -> io::Result<Query> {
        self.query().where_(field, op, value)
    }

    pub fn order_by(&self, field: &str, direction: &str) -> io::Result<Query> {
        self.query().order_by(field, direction)
    }

    pub fn limit(&self, n: usize) -> Query {
        self.query().limit(n)
    }

    /// Listen to the whole collection.
    pub fn on_snapshot<F>(&self, callback: F) -> ListenerRegistration
    where
        F: Fn(Vec<Document>) + Send + Sync + 'static,
    {
        self.query().on_snapshot(callback)
    }
}

/// A reference to one document, e.g. `users/alice`.
#[derive(Clone)]
pub struct DocumentRef {
    db: Database,
    path: String,
}

impl DocumentRef {
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// The collection containing this document.
    pub fn parent(&self) -> CollectionRef {
        let parent = self.path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        self.db.collection(parent)
    }

    /// A subcollection of this document.
    pub fn collection(&self, id: &str) -> CollectionRef {
        self.db.collection(&format!("{}/{}", self.path, id))
    }

    pub fn get(&self) -> io::Result<Option<Document>> {
        Ok(self
            .db
            .lock()
            .get(&self.path)?
            .and_then(|bytes| crate::parse_doc(&self.path, &bytes)))
    }

    /// Read and deserialize into a typed struct.
    pub fn get_as<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        match self.get()? {
            Some(doc) => doc
                .to()
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            None => Ok(None),
        }
    }

    pub fn exists(&self) -> io::Result<bool> {
        Ok(self.db.lock().get(&self.path)?.is_some())
    }

    /// Create or overwrite the document. `FieldValue` sentinels
    /// (`FieldValue::increment(1)` etc.) are applied against the old value.
    pub fn set(&self, data: Value) -> io::Result<()> {
        let fields = to_object(data)?;
        self.db
            .lock()
            .put_with_field_values(self.path.clone(), fields)
    }

    /// [`Self::set`] from any serializable struct.
    pub fn set_as<T: Serialize>(&self, value: &T) -> io::Result<()> {
        self.set(serialize(value)?)
    }

    /// Merge `data`'s top-level fields into the existing document. Fails
    /// with `NotFound` if the document does not exist. Supports
    /// `FieldValue` sentinels, including `FieldValue::delete()`.
    pub fn update(&self, data: Value) -> io::Result<()> {
        let patch = to_object(data)?;
        let mut db = self.db.lock();
        let existing = db
            .get(&self.path)?
            .and_then(|b| crate::parse_doc(&self.path, &b))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("cannot update missing document '{}'", self.path),
                )
            })?;
        // Keys set to `FieldValue::delete()` are dropped from the patch by
        // `process_field_values`; remember them to remove from the result.
        let deleted: Vec<String> = patch
            .iter()
            .filter(|(_, v)| {
                matches!(
                    serde_json::from_value::<FieldValue>((*v).clone()),
                    Ok(FieldValue::Delete)
                )
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut patch = patch;
        process_field_values(&mut patch, Some(&existing.fields));
        let mut merged = existing.fields;
        merged.extend(patch);
        for k in deleted {
            merged.remove(&k);
        }
        let bytes = serde_json::to_vec(&merged).map_err(|e| invalid(e.to_string()))?;
        db.put(self.path.clone(), bytes)
    }

    pub fn delete(&self) -> io::Result<()> {
        self.db.lock().delete(self.path.clone())
    }

    /// Listen to this document. The callback gets `None` while it does not
    /// exist, and fires only when the document itself changes.
    pub fn on_snapshot<F>(&self, callback: F) -> ListenerRegistration
    where
        F: Fn(Option<Document>) + Send + Sync + 'static,
    {
        let path = self.path.clone();
        let last: Mutex<Option<Option<Document>>> = Mutex::new(None);
        self.parent().on_snapshot(move |docs| {
            let current = docs.into_iter().find(|d| d.path == path);
            let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
            if last.as_ref() != Some(&current) {
                *last = Some(current.clone());
                drop(last);
                callback(current);
            }
        })
    }
}

/// A query under construction. Builder methods consume and return it.
#[derive(Clone)]
pub struct Query {
    db: Database,
    q: StructuredQuery,
}

impl Query {
    pub fn where_(mut self, field: &str, op: &str, value: Value) -> io::Result<Self> {
        self.q
            .filters
            .push(Filter::new(field, FilterOp::parse(op)?, value)?);
        Ok(self)
    }

    /// Sort by a field, `"asc"` or `"desc"`. Documents without the field
    /// are excluded, as in Firestore.
    pub fn order_by(mut self, field: &str, direction: &str) -> io::Result<Self> {
        self.q.order_by.push(OrderBy {
            field: field.to_string(),
            direction: Direction::parse(direction)?,
        });
        Ok(self)
    }

    pub fn limit(mut self, n: usize) -> Self {
        self.q.limit = Some(n);
        self
    }

    pub fn offset(mut self, n: usize) -> Self {
        self.q.offset = n;
        self
    }

    /// The underlying query description.
    pub fn structured(&self) -> &StructuredQuery {
        &self.q
    }

    pub fn get(&self) -> io::Result<Vec<Document>> {
        self.db.lock().run_query(&self.q)
    }

    /// Receive the result now and every time a write changes it.
    pub fn on_snapshot<F>(&self, callback: F) -> ListenerRegistration
    where
        F: Fn(Vec<Document>) + Send + Sync + 'static,
    {
        let id = self.db.lock().listen(self.q.clone(), Arc::new(callback));
        ListenerRegistration {
            db: self.db.clone(),
            id,
        }
    }
}

/// Returned by `on_snapshot`; call [`Self::remove`] to stop listening.
/// Dropping it does *not* unsubscribe (matching Firestore).
pub struct ListenerRegistration {
    db: Database,
    id: u64,
}

impl ListenerRegistration {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn remove(self) {
        self.db.lock().unlisten(self.id);
    }
}

/// An atomic write batch: all operations commit together or not at all.
pub struct Batch {
    db: Database,
    batch: WriteBatch,
}

impl Batch {
    pub fn set(&mut self, doc: &DocumentRef, data: Value) -> io::Result<&mut Self> {
        let bytes = serde_json::to_vec(&to_object(data)?).map_err(|e| invalid(e.to_string()))?;
        self.batch.set(doc.path.clone(), bytes);
        Ok(self)
    }

    pub fn delete(&mut self, doc: &DocumentRef) -> &mut Self {
        self.batch.delete(doc.path.clone());
        self
    }

    pub fn len(&self) -> usize {
        self.batch.len()
    }

    pub fn is_empty(&self) -> bool {
        self.batch.is_empty()
    }

    pub fn commit(self) -> io::Result<()> {
        self.db.lock().commit_batch(&self.batch)
    }
}

/// Typed view of an in-flight transaction.
pub struct Tx<'a, 'db> {
    txn: &'a mut Transaction<'db, crate::store::io::StdStorage>,
}

impl Tx<'_, '_> {
    /// Read a document; the transaction retries if it changes before commit.
    pub fn get(&mut self, doc: &DocumentRef) -> io::Result<Option<Document>> {
        Ok(self
            .txn
            .get(&doc.path)?
            .and_then(|bytes| crate::parse_doc(&doc.path, &bytes)))
    }

    pub fn set(&mut self, doc: &DocumentRef, data: Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(&to_object(data)?).map_err(|e| invalid(e.to_string()))?;
        self.txn.set(doc.path.clone(), bytes);
        Ok(())
    }

    pub fn delete(&mut self, doc: &DocumentRef) {
        self.txn.delete(doc.path.clone());
    }
}
