//! WASM binding for FireLocal.
//!
//! Storage model: the database lives in memory (`MemoryStorage`) — there is
//! no direct filesystem in the browser. Persistence is explicit: call
//! `exportSnapshot()` to obtain bytes the host app stores (IndexedDB,
//! localStorage, a file...), and reopen later with `importSnapshot()`.

use firelocal_core::store::io::MemoryStorage;
use firelocal_core::FireLocal as FireLocalCore;
use std::sync::{Arc, Mutex, MutexGuard};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct FireLocal {
    inner: Arc<Mutex<FireLocalCore<MemoryStorage>>>,
    storage: MemoryStorage,
}

fn js_err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

impl FireLocal {
    fn lock(&self) -> Result<MutexGuard<'_, FireLocalCore<MemoryStorage>>, JsValue> {
        self.inner
            .lock()
            .map_err(|_| JsValue::from_str("database lock poisoned"))
    }

    fn open(path: String, storage: MemoryStorage) -> Result<FireLocal, JsValue> {
        let db = FireLocalCore::new_with_storage(path, storage.clone()).map_err(js_err)?;
        Ok(FireLocal {
            inner: Arc::new(Mutex::new(db)),
            storage,
        })
    }
}

#[wasm_bindgen]
impl FireLocal {
    #[wasm_bindgen(constructor)]
    pub fn new(path: String) -> Result<FireLocal, JsValue> {
        Self::open(path, MemoryStorage::new())
    }

    /// Reopen a database from a snapshot produced by `exportSnapshot`.
    #[wasm_bindgen(js_name = importSnapshot)]
    pub fn import_snapshot(path: String, snapshot: &[u8]) -> Result<FireLocal, JsValue> {
        let files: Vec<(std::path::PathBuf, Vec<u8>)> =
            serde_json::from_slice(snapshot).map_err(js_err)?;
        let storage = MemoryStorage::new();
        storage.restore(files);
        Self::open(path, storage)
    }

    /// Serialize the whole database so the host app can persist it
    /// (IndexedDB, localStorage, file download, ...).
    #[wasm_bindgen(js_name = exportSnapshot)]
    pub fn export_snapshot(&self) -> Result<Vec<u8>, JsValue> {
        {
            // Fold the memtable into an SST so the snapshot is complete.
            let mut db = self.lock()?;
            db.flush().map_err(js_err)?;
        }
        serde_json::to_vec(&self.storage.dump()).map_err(js_err)
    }

    /// Load Firestore-style security rules.
    #[wasm_bindgen(js_name = loadRules)]
    pub fn load_rules(&self, rules: String) -> Result<(), JsValue> {
        self.lock()?.load_rules(&rules).map_err(js_err)
    }

    /// Set (or clear with `null`/`undefined`) the authenticated uid used by
    /// security rules.
    #[wasm_bindgen(js_name = setAuthUid)]
    pub fn set_auth_uid(&self, uid: Option<String>) -> Result<(), JsValue> {
        self.lock()?.set_auth_uid(uid);
        Ok(())
    }

    /// Write a document
    #[wasm_bindgen]
    pub fn put(&self, key: String, value: JsValue) -> Result<(), JsValue> {
        let json_str = js_sys::JSON::stringify(&value)
            .map_err(|_| JsValue::from_str("Failed to stringify value"))?;

        let value_str = json_str
            .as_string()
            .ok_or_else(|| JsValue::from_str("Invalid JSON"))?;

        self.lock()?
            .put(key, value_str.into_bytes())
            .map_err(js_err)
    }

    /// Read a document
    #[wasm_bindgen]
    pub fn get(&self, key: String) -> Result<JsValue, JsValue> {
        let bytes = self.lock()?.get(&key).map_err(js_err)?;
        match bytes {
            Some(bytes) => {
                let s = std::str::from_utf8(&bytes).map_err(js_err)?;
                js_sys::JSON::parse(s).map_err(|_| JsValue::from_str("Failed to parse JSON"))
            }
            None => Ok(JsValue::NULL),
        }
    }

    /// Delete a document
    #[wasm_bindgen]
    pub fn delete(&self, key: String) -> Result<(), JsValue> {
        self.lock()?.delete(key).map_err(js_err)
    }

    /// Flush the memtable to an SST and truncate the WAL.
    #[wasm_bindgen]
    pub fn flush(&self) -> Result<(), JsValue> {
        self.lock()?.flush().map_err(js_err)
    }

    /// Run compaction; returns real statistics.
    #[wasm_bindgen]
    pub fn compact(&self) -> Result<JsValue, JsValue> {
        let stats = self.lock()?.compact().map_err(js_err)?;
        let obj = js_sys::Object::new();
        let set = |k: &str, v: f64| {
            let _ = js_sys::Reflect::set(&obj, &JsValue::from_str(k), &JsValue::from_f64(v));
        };
        set("filesBefore", stats.files_before as f64);
        set("filesAfter", stats.files_after as f64);
        set("entriesBefore", stats.entries_before as f64);
        set("entriesAfter", stats.entries_after as f64);
        set("tombstonesRemoved", stats.tombstones_removed as f64);
        set("sizeBefore", stats.size_before as f64);
        set("sizeAfter", stats.size_after as f64);
        Ok(obj.into())
    }

    /// Database statistics (real numbers).
    #[wasm_bindgen]
    pub fn stats(&self) -> Result<JsValue, JsValue> {
        let stats = self.lock()?.stats();
        let obj = js_sys::Object::new();
        let set = |k: &str, v: f64| {
            let _ = js_sys::Reflect::set(&obj, &JsValue::from_str(k), &JsValue::from_f64(v));
        };
        set("memtableEntries", stats.memtable_entries as f64);
        set("memtableBytes", stats.memtable_bytes as f64);
        set("sstFiles", stats.sst_files as f64);
        set("walBytes", stats.wal_bytes as f64);
        Ok(obj.into())
    }
}
