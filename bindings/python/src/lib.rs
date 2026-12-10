//! `firelocal._native`: the compiled core of the Python package.
//!
//! This layer exposes JSON-string primitives; the Pythonic API lives in
//! `firelocal/*.py`. Every call releases the GIL while it waits for and
//! uses the engine, and listener callbacks are delivered *after* the engine
//! lock is released, so a callback may freely call back into the database.

// pyo3 0.22 macros reference a `gil-refs` cfg the compiler does not know.
#![allow(unexpected_cfgs)]
// pyo3 0.22 #[pymethods] expansion trips this lint on every PyResult method.
#![allow(clippy::useless_conversion)]

use firelocal_core::model::Document;
use firelocal_core::query::StructuredQuery;
use firelocal_core::FireLocal;
use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

pyo3::create_exception!(
    _native,
    PermissionDeniedError,
    PyRuntimeError,
    "A security rule denied the operation."
);

type Pending = Arc<Mutex<Vec<(Arc<Py<PyAny>>, String)>>>;

fn to_py(e: io::Error) -> PyErr {
    match e.kind() {
        io::ErrorKind::NotFound => PyKeyError::new_err(e.to_string()),
        io::ErrorKind::PermissionDenied => PermissionDeniedError::new_err(e.to_string()),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => {
            PyValueError::new_err(e.to_string())
        }
        _ => PyRuntimeError::new_err(e.to_string()),
    }
}

fn closed() -> PyErr {
    PyRuntimeError::new_err("database is closed")
}

fn docs_to_json(docs: &[Document]) -> String {
    let arr: Vec<serde_json::Value> = docs
        .iter()
        .map(|d| serde_json::json!({"path": d.path, "id": d.id(), "data": d.fields}))
        .collect();
    serde_json::Value::Array(arr).to_string()
}

fn parse_object(json: &str) -> PyResult<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err(PyValueError::new_err("document data must be a dict")),
        Err(e) => Err(PyValueError::new_err(e.to_string())),
    }
}

#[pyclass(module = "firelocal._native")]
struct Engine {
    db: Arc<Mutex<Option<FireLocal>>>,
    pending: Pending,
}

impl Engine {
    /// Run `f` on the engine with the GIL released, then deliver any
    /// listener notifications the call produced.
    fn with<T: Send>(
        &self,
        py: Python<'_>,
        f: impl FnOnce(&mut FireLocal) -> io::Result<T> + Send,
    ) -> PyResult<T> {
        let db = self.db.clone();
        let result = py.allow_threads(move || -> PyResult<T> {
            let mut guard: MutexGuard<'_, Option<FireLocal>> =
                db.lock().unwrap_or_else(|p| p.into_inner());
            let engine = guard.as_mut().ok_or_else(closed)?;
            f(engine).map_err(to_py)
        });
        self.deliver(py)?;
        result
    }

    fn deliver(&self, py: Python<'_>) -> PyResult<()> {
        let batch: Vec<_> = std::mem::take(&mut *self.pending.lock().unwrap());
        for (callback, json) in batch {
            callback.call1(py, (json,))?;
        }
        Ok(())
    }
}

#[pymethods]
impl Engine {
    #[new]
    fn new(py: Python<'_>, path: String) -> PyResult<Self> {
        let db = py.allow_threads(|| FireLocal::new(path)).map_err(to_py)?;
        Ok(Self {
            db: Arc::new(Mutex::new(Some(db))),
            pending: Arc::default(),
        })
    }

    /// Flush buffered writes and release the database (and its lock).
    fn close(&self, py: Python<'_>) {
        let db = self.db.clone();
        py.allow_threads(move || {
            db.lock().unwrap_or_else(|p| p.into_inner()).take();
        });
    }

    fn is_closed(&self) -> bool {
        self.db.lock().unwrap_or_else(|p| p.into_inner()).is_none()
    }

    fn load_rules(&self, py: Python<'_>, rules: String) -> PyResult<()> {
        self.with(py, move |db| db.load_rules(&rules))
    }

    #[pyo3(signature = (uid=None))]
    fn set_auth_uid(&self, py: Python<'_>, uid: Option<String>) -> PyResult<()> {
        self.with(py, move |db| {
            db.set_auth_uid(uid);
            Ok(())
        })
    }

    /// Raw write: `value_json` is stored as-is (must be valid JSON).
    fn put(&self, py: Python<'_>, key: String, value_json: String) -> PyResult<()> {
        self.with(py, move |db| db.put(key, value_json.into_bytes()))
    }

    fn get(&self, py: Python<'_>, key: String) -> PyResult<Option<String>> {
        self.with(py, move |db| {
            Ok(db
                .get(&key)?
                .map(|b| String::from_utf8_lossy(&b).into_owned()))
        })
    }

    fn delete(&self, py: Python<'_>, key: String) -> PyResult<()> {
        self.with(py, move |db| db.delete(key))
    }

    /// Create/overwrite applying FieldValue sentinels.
    fn set(&self, py: Python<'_>, path: String, data_json: String) -> PyResult<()> {
        let fields = parse_object(&data_json)?;
        self.with(py, move |db| db.put_with_field_values(path, fields))
    }

    /// Merge top-level fields into an existing document.
    fn update(&self, py: Python<'_>, path: String, patch_json: String) -> PyResult<()> {
        let patch = parse_object(&patch_json)?;
        self.with(py, move |db| db.update_fields(&path, patch))
    }

    fn list_documents(&self, py: Python<'_>, collection: String) -> PyResult<String> {
        self.with(py, move |db| {
            Ok(docs_to_json(&db.list_documents(&collection)?))
        })
    }

    fn run_query(&self, py: Python<'_>, query_json: String) -> PyResult<String> {
        let q: StructuredQuery =
            serde_json::from_str(&query_json).map_err(|e| PyValueError::new_err(e.to_string()))?;
        self.with(py, move |db| Ok(docs_to_json(&db.run_query(&q)?)))
    }

    /// Commit `[(op, path, data_json_or_None)]` atomically; op is "set" or
    /// "delete".
    fn commit_batch(
        &self,
        py: Python<'_>,
        ops: Vec<(String, String, Option<String>)>,
    ) -> PyResult<()> {
        let mut batch = firelocal_core::transaction::WriteBatch::new();
        for (op, path, data) in ops {
            match (op.as_str(), data) {
                ("set", Some(data)) => {
                    batch.set(path, data.into_bytes());
                }
                ("delete", _) => {
                    batch.delete(path);
                }
                _ => return Err(PyValueError::new_err(format!("bad batch op '{op}'"))),
            }
        }
        self.with(py, move |db| db.commit_batch(&batch))
    }

    /// Register `callback(result_json)`; it runs now and after each change.
    fn listen(&self, py: Python<'_>, query_json: String, callback: Py<PyAny>) -> PyResult<u64> {
        let q: StructuredQuery =
            serde_json::from_str(&query_json).map_err(|e| PyValueError::new_err(e.to_string()))?;
        let pending = self.pending.clone();
        let callback = Arc::new(callback);
        self.with(py, move |db| {
            Ok(db.listen(
                q,
                Arc::new(move |docs: Vec<Document>| {
                    pending
                        .lock()
                        .unwrap()
                        .push((callback.clone(), docs_to_json(&docs)));
                }),
            ))
        })
    }

    fn unlisten(&self, py: Python<'_>, id: u64) -> PyResult<()> {
        self.with(py, move |db| {
            db.unlisten(id);
            Ok(())
        })
    }

    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        self.with(py, |db| db.flush())
    }

    fn sync(&self, py: Python<'_>) -> PyResult<()> {
        self.with(py, |db| db.sync())
    }

    fn set_durability(&self, py: Python<'_>, relaxed: bool) -> PyResult<()> {
        self.with(py, move |db| {
            db.set_durability(if relaxed {
                firelocal_core::Durability::Relaxed
            } else {
                firelocal_core::Durability::Strict
            });
            Ok(())
        })
    }

    fn compact<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let s = self.with(py, |db| db.compact())?;
        let d = PyDict::new_bound(py);
        d.set_item("files_before", s.files_before)?;
        d.set_item("files_after", s.files_after)?;
        d.set_item("entries_before", s.entries_before)?;
        d.set_item("entries_after", s.entries_after)?;
        d.set_item("tombstones_removed", s.tombstones_removed)?;
        d.set_item("size_before", s.size_before)?;
        d.set_item("size_after", s.size_after)?;
        Ok(d)
    }

    #[pyo3(signature = (project_id, database_id=None, auth_token=None, emulator_host=None, conflict_resolution=None))]
    fn enable_firestore_sync(
        &self,
        py: Python<'_>,
        project_id: String,
        database_id: Option<String>,
        auth_token: Option<String>,
        emulator_host: Option<String>,
        conflict_resolution: Option<String>,
    ) -> PyResult<()> {
        use firelocal_core::sync::{firebase::FirebaseClient, ConflictResolution};
        let resolution = match conflict_resolution.as_deref() {
            None | Some("last-write-wins") => ConflictResolution::LastWriteWins,
            Some("client-wins") => ConflictResolution::ClientWins,
            Some("server-wins") => ConflictResolution::ServerWins,
            Some(other) => {
                return Err(PyValueError::new_err(format!(
                    "unknown conflict_resolution '{other}'"
                )))
            }
        };
        let mut client = FirebaseClient::with_project(
            &project_id,
            database_id.as_deref().unwrap_or("(default)"),
        );
        if let Some(token) = auth_token {
            client = client.with_auth_token(token);
        }
        if let Some(host) = emulator_host {
            client = client.with_emulator(&host);
        }
        self.with(py, move |db| {
            db.set_remote_store(Box::new(client));
            db.set_conflict_resolution(resolution);
            Ok(())
        })
    }

    /// Push pending changes, then pull `collections`. Network I/O happens
    /// with the GIL released.
    fn sync_now<'py>(
        &self,
        py: Python<'py>,
        collections: Vec<String>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let r = self.with(py, move |db| {
            let refs: Vec<&str> = collections.iter().map(String::as_str).collect();
            db.sync_collections(&refs)
        })?;
        let d = PyDict::new_bound(py);
        d.set_item("pushed", r.pushed)?;
        d.set_item("updated", r.pulled.updated)?;
        d.set_item("deleted", r.pulled.deleted)?;
        d.set_item("kept_local", r.pulled.kept_local)?;
        Ok(d)
    }

    fn mark_collection_pending(&self, py: Python<'_>, collection: String) -> PyResult<usize> {
        self.with(py, move |db| db.mark_collection_pending(&collection))
    }

    fn pending_count(&self, py: Python<'_>) -> PyResult<usize> {
        self.with(py, |db| Ok(db.pending_count()))
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Engine>()?;
    m.add(
        "PermissionDeniedError",
        m.py().get_type_bound::<PermissionDeniedError>(),
    )?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
