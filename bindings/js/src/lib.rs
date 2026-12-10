use firelocal_core::FireLocal as CoreFireLocal;
use firelocal_core::model::Document;
use firelocal_core::query::StructuredQuery;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, Error, JsFunction, Result, Status, Task};
use napi_derive::napi;
use std::sync::{Arc, Mutex, MutexGuard};

fn err(e: impl std::fmt::Display) -> Error {
    Error::new(Status::GenericFailure, e.to_string())
}

/// Serialize documents as `[{path, id, data}]` for the JS layer.
fn docs_to_json(docs: &[Document]) -> String {
    let arr: Vec<serde_json::Value> = docs
        .iter()
        .map(|d| serde_json::json!({"path": d.path, "id": d.id(), "data": d.fields}))
        .collect();
    serde_json::Value::Array(arr).to_string()
}

fn parse_object(json: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(json).map_err(err)? {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(err("document data must be a JSON object")),
    }
}

#[napi]
pub struct FireLocal {
    inner: Arc<Mutex<Option<CoreFireLocal>>>,
}

fn lock_inner(
    inner: &Arc<Mutex<Option<CoreFireLocal>>>,
) -> Result<MutexGuard<'_, Option<CoreFireLocal>>> {
    inner
        .lock()
        .map_err(|_| Error::new(Status::GenericFailure, "Lock error".to_string()))
}

fn closed_error() -> Error {
    Error::new(Status::GenericFailure, "Database is closed".to_string())
}

#[napi]
impl FireLocal {
    #[napi(constructor)]
    pub fn new(path: String) -> Result<Self> {
        let db = CoreFireLocal::new(path)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?;
        Ok(FireLocal {
            inner: Arc::new(Mutex::new(Some(db))),
        })
    }

    /// Close the database, flushing buffered writes and releasing the WAL
    /// file handle and the exclusive process lock. Required on Windows
    /// before the database directory can be removed. Subsequent calls on
    /// this instance fail; calling close() again is a no-op.
    #[napi]
    pub fn close(&self) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        guard.take();
        Ok(())
    }

    #[napi]
    pub fn load_rules(&self, rules: String) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.load_rules(&rules)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    #[napi]
    pub fn put(&self, key: String, value_json: String) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        let bytes = value_json.into_bytes();
        db.put(key, bytes)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    #[napi]
    pub fn get(&self, key: String) -> Result<Option<String>> {
        let guard = lock_inner(&self.inner)?;
        let db = guard.as_ref().ok_or_else(closed_error)?;

        if let Ok(Some(bytes)) = db.get(&key) {
            let s = String::from_utf8(bytes)
                .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?;
            Ok(Some(s))
        } else {
            Ok(None)
        }
    }

    #[napi]
    pub fn delete(&self, key: String) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        db.delete(key)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    #[napi]
    pub fn flush(&self) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        db.flush()
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    /// Choose write durability: relaxed = group commit (deferred fsync,
    /// bounded loss window on crash, never corruption), strict = fsync per
    /// commit (default).
    #[napi]
    pub fn set_durability(&self, relaxed: bool) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        db.set_durability(if relaxed {
            firelocal_core::Durability::Relaxed
        } else {
            firelocal_core::Durability::Strict
        });
        Ok(())
    }

    /// Force buffered WAL writes to stable storage (no-op under strict
    /// durability).
    #[napi]
    pub fn sync(&self) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        db.sync()
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    /// Create a new write batch
    #[napi]
    pub fn batch(&self) -> Result<WriteBatch> {
        let guard = lock_inner(&self.inner)?;
        let db = guard.as_ref().ok_or_else(closed_error)?;

        let core_batch = db.batch();
        Ok(WriteBatch {
            inner: Arc::new(Mutex::new(core_batch)),
        })
    }

    /// Commit a write batch atomically
    #[napi]
    pub fn commit_batch(&self, batch: &WriteBatch) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        let batch_inner = batch
            .inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "Lock error".to_string()))?;

        db.commit_batch(&batch_inner)
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))
    }

    /// Create or overwrite a document, applying FieldValue sentinels.
    #[napi]
    pub fn set(&self, path: String, data_json: String) -> Result<()> {
        let fields = parse_object(&data_json)?;
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.put_with_field_values(path, fields).map_err(err)
    }

    /// Merge top-level fields into an existing document (fails if missing).
    #[napi]
    pub fn update(&self, path: String, patch_json: String) -> Result<()> {
        let patch = parse_object(&patch_json)?;
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.update_fields(&path, patch).map_err(err)
    }

    /// All documents directly in a collection, as JSON `[{path,id,data}]`.
    #[napi]
    pub fn list_documents(&self, collection: String) -> Result<String> {
        let guard = lock_inner(&self.inner)?;
        let db = guard.as_ref().ok_or_else(closed_error)?;
        Ok(docs_to_json(&db.list_documents(&collection).map_err(err)?))
    }

    /// Run a structured query given as JSON; returns `[{path,id,data}]`.
    #[napi]
    pub fn run_query(&self, query_json: String) -> Result<String> {
        let q: StructuredQuery = serde_json::from_str(&query_json).map_err(err)?;
        let guard = lock_inner(&self.inner)?;
        let db = guard.as_ref().ok_or_else(closed_error)?;
        Ok(docs_to_json(&db.run_query(&q).map_err(err)?))
    }

    /// Register a listener; `callback(resultJson)` is invoked asynchronously
    /// on the event loop with the result now and after every change.
    /// Returns an id for `unlisten`.
    #[napi(ts_args_type = "queryJson: string, callback: (resultJson: string) => void")]
    pub fn listen(&self, query_json: String, callback: JsFunction) -> Result<u32> {
        let q: StructuredQuery = serde_json::from_str(&query_json).map_err(err)?;
        let tsfn: ThreadsafeFunction<String, ErrorStrategy::Fatal> = callback
            .create_threadsafe_function(0, |ctx: ThreadSafeCallContext<String>| {
                ctx.env.create_string(&ctx.value).map(|v| vec![v])
            })?;
        // Like the Firestore SDK, an active listener keeps the process alive
        // until it is unsubscribed or the database is closed (both drop the
        // callback, releasing this function).
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        let id = db.listen(
            q,
            Arc::new(move |docs: Vec<Document>| {
                tsfn.call(docs_to_json(&docs), ThreadsafeFunctionCallMode::NonBlocking);
            }),
        );
        Ok(id as u32)
    }

    #[napi]
    pub fn unlisten(&self, id: u32) -> Result<()> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.unlisten(id as u64);
        Ok(())
    }

    /// Sync with Cloud Firestore (or its emulator) over the REST API.
    /// Tracking of local changes starts now; call before writing.
    #[napi]
    pub fn enable_firestore_sync(&self, options: FirestoreOptions) -> Result<()> {
        use firelocal_core::sync::{ConflictResolution, firebase::FirebaseClient};
        let mut client = FirebaseClient::with_project(
            &options.project_id,
            options.database_id.as_deref().unwrap_or("(default)"),
        );
        if let Some(token) = options.auth_token {
            client = client.with_auth_token(token);
        }
        if let Some(host) = options.emulator_host {
            client = client.with_emulator(&host);
        }
        let resolution = match options.conflict_resolution.as_deref() {
            None | Some("last-write-wins") => ConflictResolution::LastWriteWins,
            Some("client-wins") => ConflictResolution::ClientWins,
            Some("server-wins") => ConflictResolution::ServerWins,
            Some(other) => return Err(err(format!("unknown conflict resolution '{other}'"))),
        };
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.set_remote_store(Box::new(client));
        db.set_conflict_resolution(resolution);
        Ok(())
    }

    /// Push pending changes, then pull the given collections. Runs off the
    /// main thread; resolves with a report.
    #[napi(ts_return_type = "Promise<SyncReport>")]
    pub fn sync_now(&self, collections: Vec<String>) -> napi::bindgen_prelude::AsyncTask<SyncTask> {
        napi::bindgen_prelude::AsyncTask::new(SyncTask {
            inner: self.inner.clone(),
            collections,
        })
    }

    /// Queue every existing document in `collection` for upload (for data
    /// written before sync was enabled). Returns how many were queued.
    #[napi]
    pub fn mark_collection_pending(&self, collection: String) -> Result<u32> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        db.mark_collection_pending(&collection)
            .map(|n| n as u32)
            .map_err(err)
    }

    /// Number of local changes not yet pushed.
    #[napi]
    pub fn pending_count(&self) -> Result<u32> {
        let guard = lock_inner(&self.inner)?;
        let db = guard.as_ref().ok_or_else(closed_error)?;
        Ok(db.pending_count() as u32)
    }

    /// Run compaction
    #[napi]
    pub fn compact(&self) -> Result<CompactionStats> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;

        let stats = db
            .compact()
            .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?;

        Ok(CompactionStats {
            files_before: stats.files_before as u32,
            files_after: stats.files_after as u32,
            entries_before: stats.entries_before as u32,
            entries_after: stats.entries_after as u32,
            tombstones_removed: stats.tombstones_removed as u32,
            size_before: stats.size_before as i64,
            size_after: stats.size_after as i64,
        })
    }
}

#[napi]
pub struct WriteBatch {
    inner: Arc<Mutex<firelocal_core::transaction::WriteBatch>>,
}

#[napi]
impl WriteBatch {
    #[napi]
    pub fn set(&self, path: String, data: String) -> Result<()> {
        let mut batch = self
            .inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "Lock error".to_string()))?;

        batch.set(path, data.into_bytes());
        Ok(())
    }

    #[napi]
    pub fn update(&self, path: String, data: String) -> Result<()> {
        let mut batch = self
            .inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "Lock error".to_string()))?;

        batch.update(path, data.into_bytes());
        Ok(())
    }

    #[napi]
    pub fn delete(&self, path: String) -> Result<()> {
        let mut batch = self
            .inner
            .lock()
            .map_err(|_| Error::new(Status::GenericFailure, "Lock error".to_string()))?;

        batch.delete(path);
        Ok(())
    }
}

#[napi(object)]
pub struct CompactionStats {
    pub files_before: u32,
    pub files_after: u32,
    pub entries_before: u32,
    pub entries_after: u32,
    pub tombstones_removed: u32,
    pub size_before: i64,
    pub size_after: i64,
}

#[napi(object)]
pub struct SyncReport {
    pub pushed: u32,
    pub updated: u32,
    pub deleted: u32,
    pub kept_local: u32,
}

#[napi(object)]
pub struct FirestoreOptions {
    /// Firebase project id.
    pub project_id: String,
    /// Database id; defaults to "(default)".
    pub database_id: Option<String>,
    /// Bearer token (OAuth2 access token or Firebase ID token).
    pub auth_token: Option<String>,
    /// e.g. "127.0.0.1:8080" to use the Firestore emulator.
    pub emulator_host: Option<String>,
    /// "last-write-wins" (default), "client-wins" or "server-wins".
    pub conflict_resolution: Option<String>,
}

/// Runs a sync pass on the libuv thread pool so the event loop never blocks
/// on the network.
pub struct SyncTask {
    inner: Arc<Mutex<Option<CoreFireLocal>>>,
    collections: Vec<String>,
}

impl Task for SyncTask {
    type Output = firelocal_core::sync::SyncReport;
    type JsValue = SyncReport;

    fn compute(&mut self) -> Result<Self::Output> {
        let mut guard = lock_inner(&self.inner)?;
        let db = guard.as_mut().ok_or_else(closed_error)?;
        let refs: Vec<&str> = self.collections.iter().map(String::as_str).collect();
        db.sync_collections(&refs).map_err(err)
    }

    fn resolve(&mut self, _env: Env, r: Self::Output) -> Result<Self::JsValue> {
        Ok(SyncReport {
            pushed: r.pushed as u32,
            updated: r.pulled.updated as u32,
            deleted: r.pulled.deleted as u32,
            kept_local: r.pulled.kept_local as u32,
        })
    }
}

/// FieldValue helpers
#[napi]
pub fn server_timestamp() -> String {
    serde_json::to_string(&firelocal_core::field_value::FieldValue::server_timestamp())
        .unwrap_or_default()
}

#[napi]
pub fn increment(n: i64) -> String {
    serde_json::to_string(&firelocal_core::field_value::FieldValue::increment(n))
        .unwrap_or_default()
}

#[napi]
pub fn array_union(elements: Vec<String>) -> String {
    let values: Vec<serde_json::Value> = elements
        .into_iter()
        .map(serde_json::Value::String)
        .collect();
    serde_json::to_string(&firelocal_core::field_value::FieldValue::array_union(
        values,
    ))
    .unwrap_or_default()
}

#[napi]
pub fn array_remove(elements: Vec<String>) -> String {
    let values: Vec<serde_json::Value> = elements
        .into_iter()
        .map(serde_json::Value::String)
        .collect();
    serde_json::to_string(&firelocal_core::field_value::FieldValue::array_remove(
        values,
    ))
    .unwrap_or_default()
}

#[napi]
pub fn delete_field() -> String {
    serde_json::to_string(&firelocal_core::field_value::FieldValue::delete()).unwrap_or_default()
}
