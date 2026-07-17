use firelocal_core::FireLocal as CoreFireLocal;
use napi::{Error, Result, Status};
use napi_derive::napi;
use std::sync::{Arc, Mutex, MutexGuard};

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
