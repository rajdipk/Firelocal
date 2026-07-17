//! C ABI for FireLocal.
//!
//! Design notes:
//! - Handles are opaque pointers to `Mutex`-wrapped state, so a handle may
//!   be shared across threads by the host language.
//! - Every entry point is wrapped in `catch_unwind`: a Rust panic must never
//!   unwind across the `extern "C"` boundary (that is undefined behavior).
//! - Failures return `-1`/null and store a message retrievable with
//!   `firelocal_last_error` (thread-local, valid until the next failing call
//!   on the same thread).

use crate::transaction::WriteBatch;
use crate::FireLocal;
use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;

/// Opaque database handle exposed to C.
pub struct FireLocalHandle {
    inner: Mutex<FireLocal>,
}

/// Opaque write-batch handle exposed to C.
pub struct BatchHandle {
    inner: Mutex<WriteBatch>,
}

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl std::fmt::Display) {
    let c = CString::new(msg.to_string())
        .unwrap_or_else(|_| CString::new("error message contained NUL").unwrap());
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some(c));
}

/// Returns the last error message recorded on this thread, or null.
/// The pointer is owned by the library and valid until the next failing
/// FireLocal call on the same thread. Do NOT free it.
#[unsafe(no_mangle)]
pub extern "C" fn firelocal_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|c| c.as_ptr())
            .unwrap_or(std::ptr::null())
    })
}

/// Run `f` with panics converted to an error result.
fn guarded<T>(default: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(panic) => {
            let msg = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "internal panic".to_string());
            set_last_error(format!("panic: {msg}"));
            default
        }
    }
}

unsafe fn cstr_arg(ptr: *const c_char, name: &str) -> Result<String, ()> {
    if ptr.is_null() {
        set_last_error(format!("{name} must not be null"));
        return Err(());
    }
    match unsafe { CStr::from_ptr(ptr) }.to_str() {
        Ok(s) => Ok(s.to_string()),
        Err(_) => {
            set_last_error(format!("{name} is not valid UTF-8"));
            Err(())
        }
    }
}

/// # Safety
/// `path` must be a valid, null-terminated UTF-8 string. The returned handle
/// must be released with `firelocal_destroy`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_open(path: *const c_char) -> *mut FireLocalHandle {
    guarded(std::ptr::null_mut(), || {
        let Ok(path) = (unsafe { cstr_arg(path, "path") }) else {
            return std::ptr::null_mut();
        };
        match FireLocal::new(path) {
            Ok(db) => Box::into_raw(Box::new(FireLocalHandle {
                inner: Mutex::new(db),
            })),
            Err(e) => {
                set_last_error(e);
                std::ptr::null_mut()
            }
        }
    })
}

/// # Safety
/// `db` must be a handle from `firelocal_open` that has not been destroyed.
/// The handle must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_destroy(db: *mut FireLocalHandle) {
    guarded((), || {
        if !db.is_null() {
            drop(unsafe { Box::from_raw(db) });
        }
    })
}

unsafe fn with_db<T>(
    db: *mut FireLocalHandle,
    default: T,
    f: impl FnOnce(&mut FireLocal) -> T,
) -> T {
    if db.is_null() {
        set_last_error("database handle must not be null");
        return default;
    }
    let handle = unsafe { &*db };
    match handle.inner.lock() {
        Ok(mut guard) => f(&mut guard),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// # Safety
/// `db` must be a live handle; `rules` a valid null-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_load_rules(
    db: *mut FireLocalHandle,
    rules: *const c_char,
) -> i32 {
    guarded(-1, || {
        let Ok(rules) = (unsafe { cstr_arg(rules, "rules") }) else {
            return -1;
        };
        unsafe {
            with_db(db, -1, |db| match db.load_rules(&rules) {
                Ok(()) => 0,
                Err(e) => {
                    set_last_error(e);
                    -1
                }
            })
        }
    })
}

/// # Safety
/// `db` must be a live handle; `key` and `val` valid null-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_put_resource(
    db: *mut FireLocalHandle,
    key: *const c_char,
    val: *const c_char,
) -> i32 {
    guarded(-1, || {
        let (Ok(key), Ok(val)) = (unsafe { cstr_arg(key, "key") }, unsafe {
            cstr_arg(val, "value")
        }) else {
            return -1;
        };
        unsafe {
            with_db(db, -1, |db| match db.put(key, val.into_bytes()) {
                Ok(()) => 0,
                Err(e) => {
                    set_last_error(e);
                    -1
                }
            })
        }
    })
}

/// Put a document after applying FieldValue transforms (ServerTimestamp,
/// Increment, ArrayUnion, ArrayRemove, Delete) found in the JSON object.
///
/// # Safety
/// `db` must be a live handle; `key` and `val` valid null-terminated strings;
/// `val` must be a JSON object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_put_field_values(
    db: *mut FireLocalHandle,
    key: *const c_char,
    val: *const c_char,
) -> i32 {
    guarded(-1, || {
        let (Ok(key), Ok(val)) = (unsafe { cstr_arg(key, "key") }, unsafe {
            cstr_arg(val, "value")
        }) else {
            return -1;
        };
        let map = match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&val) {
            Ok(map) => map,
            Err(e) => {
                set_last_error(format!("value must be a JSON object: {e}"));
                return -1;
            }
        };
        unsafe {
            with_db(db, -1, |db| match db.put_with_field_values(key, map) {
                Ok(()) => 0,
                Err(e) => {
                    set_last_error(e);
                    -1
                }
            })
        }
    })
}

/// # Safety
/// `db` must be a live handle; `key` a valid null-terminated string.
/// A non-null return value must be freed with `firelocal_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_get_resource(
    db: *mut FireLocalHandle,
    key: *const c_char,
) -> *mut c_char {
    guarded(std::ptr::null_mut(), || {
        let Ok(key) = (unsafe { cstr_arg(key, "key") }) else {
            return std::ptr::null_mut();
        };
        unsafe {
            with_db(db, std::ptr::null_mut(), |db| match db.get(&key) {
                Ok(Some(val)) => match std::str::from_utf8(&val)
                    .ok()
                    .and_then(|s| CString::new(s).ok())
                {
                    Some(c) => c.into_raw(),
                    None => {
                        set_last_error("stored value is not a C-compatible string");
                        std::ptr::null_mut()
                    }
                },
                Ok(None) => std::ptr::null_mut(), // not found: null, no error set
                Err(e) => {
                    set_last_error(e);
                    std::ptr::null_mut()
                }
            })
        }
    })
}

/// # Safety
/// `s` must be a pointer returned by this library (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_free_string(s: *mut c_char) {
    guarded((), || {
        if !s.is_null() {
            drop(unsafe { CString::from_raw(s) });
        }
    })
}

/// # Safety
/// `db` must be a live handle; `key` a valid null-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_delete(db: *mut FireLocalHandle, key: *const c_char) -> i32 {
    guarded(-1, || {
        let Ok(key) = (unsafe { cstr_arg(key, "key") }) else {
            return -1;
        };
        unsafe {
            with_db(db, -1, |db| match db.delete(key) {
                Ok(()) => 0,
                Err(e) => {
                    set_last_error(e);
                    -1
                }
            })
        }
    })
}

/// # Safety
/// `db` must be a live handle. The returned batch must be released with
/// `firelocal_batch_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_new(db: *mut FireLocalHandle) -> *mut BatchHandle {
    guarded(std::ptr::null_mut(), || {
        if db.is_null() {
            set_last_error("database handle must not be null");
            return std::ptr::null_mut();
        }
        Box::into_raw(Box::new(BatchHandle {
            inner: Mutex::new(WriteBatch::new()),
        }))
    })
}

unsafe fn with_batch<T>(
    batch: *mut BatchHandle,
    default: T,
    f: impl FnOnce(&mut WriteBatch) -> T,
) -> T {
    if batch.is_null() {
        set_last_error("batch handle must not be null");
        return default;
    }
    let handle = unsafe { &*batch };
    match handle.inner.lock() {
        Ok(mut guard) => f(&mut guard),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// # Safety
/// `batch` must be a live batch handle; `key`/`val` valid strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_set(
    batch: *mut BatchHandle,
    key: *const c_char,
    val: *const c_char,
) -> i32 {
    guarded(-1, || {
        let (Ok(key), Ok(val)) = (unsafe { cstr_arg(key, "key") }, unsafe {
            cstr_arg(val, "value")
        }) else {
            return -1;
        };
        unsafe {
            with_batch(batch, -1, |b| {
                b.set(key, val.into_bytes());
                0
            })
        }
    })
}

/// # Safety
/// `batch` must be a live batch handle; `path`/`data` valid strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_update(
    batch: *mut BatchHandle,
    path: *const c_char,
    data: *const c_char,
) -> i32 {
    guarded(-1, || {
        let (Ok(path), Ok(data)) = (unsafe { cstr_arg(path, "path") }, unsafe {
            cstr_arg(data, "data")
        }) else {
            return -1;
        };
        unsafe {
            with_batch(batch, -1, |b| {
                b.update(path, data.into_bytes());
                0
            })
        }
    })
}

/// # Safety
/// `batch` must be a live batch handle; `path` a valid string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_delete(
    batch: *mut BatchHandle,
    path: *const c_char,
) -> i32 {
    guarded(-1, || {
        let Ok(path) = (unsafe { cstr_arg(path, "path") }) else {
            return -1;
        };
        unsafe {
            with_batch(batch, -1, |b| {
                b.delete(path);
                0
            })
        }
    })
}

/// # Safety
/// `db` and `batch` must be live handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_commit(
    db: *mut FireLocalHandle,
    batch: *mut BatchHandle,
) -> i32 {
    guarded(-1, || unsafe {
        with_batch(batch, -1, |b| {
            with_db(db, -1, |db| match db.commit_batch(b) {
                Ok(()) => 0,
                Err(e) => {
                    set_last_error(e);
                    -1
                }
            })
        })
    })
}

/// # Safety
/// `batch` must be a batch handle that has not been freed; it must not be
/// used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_batch_free(batch: *mut BatchHandle) {
    guarded((), || {
        if !batch.is_null() {
            drop(unsafe { Box::from_raw(batch) });
        }
    })
}

/// # Safety
/// `db` must be a live handle. A non-null return value must be freed with
/// `firelocal_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_compact(db: *mut FireLocalHandle) -> *mut c_char {
    guarded(std::ptr::null_mut(), || unsafe {
        with_db(db, std::ptr::null_mut(), |db| match db.compact() {
            Ok(stats) => {
                let json = format!(
                    r#"{{"files_before":{},"files_after":{},"entries_before":{},"entries_after":{},"tombstones_removed":{},"size_before":{},"size_after":{}}}"#,
                    stats.files_before,
                    stats.files_after,
                    stats.entries_before,
                    stats.entries_after,
                    stats.tombstones_removed,
                    stats.size_before,
                    stats.size_after
                );
                CString::new(json)
                    .map(|c| c.into_raw())
                    .unwrap_or(std::ptr::null_mut())
            }
            Err(e) => {
                set_last_error(e);
                std::ptr::null_mut()
            }
        })
    })
}

/// # Safety
/// `db` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_flush(db: *mut FireLocalHandle) -> i32 {
    guarded(-1, || unsafe {
        with_db(db, -1, |db| match db.flush() {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e);
                -1
            }
        })
    })
}

/// Choose write durability: `relaxed != 0` enables group commit (deferred
/// fsync, bounded loss window on crash, never corruption); `0` restores
/// per-commit fsync (the default).
///
/// # Safety
/// `db` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_set_durability(db: *mut FireLocalHandle, relaxed: i32) -> i32 {
    guarded(-1, || unsafe {
        with_db(db, -1, |db| {
            db.set_durability(if relaxed != 0 {
                crate::Durability::Relaxed
            } else {
                crate::Durability::Strict
            });
            0
        })
    })
}

/// Force buffered WAL writes to stable storage (no-op under strict
/// durability).
///
/// # Safety
/// `db` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_sync(db: *mut FireLocalHandle) -> i32 {
    guarded(-1, || unsafe {
        with_db(db, -1, |db| match db.sync() {
            Ok(()) => 0,
            Err(e) => {
                set_last_error(e);
                -1
            }
        })
    })
}

/// Set (or clear, with null) the authenticated uid used by security rules.
///
/// # Safety
/// `db` must be a live handle; `uid` null or a valid string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn firelocal_set_auth_uid(
    db: *mut FireLocalHandle,
    uid: *const c_char,
) -> i32 {
    guarded(-1, || {
        let uid = if uid.is_null() {
            None
        } else {
            match unsafe { cstr_arg(uid, "uid") } {
                Ok(u) => Some(u),
                Err(()) => return -1,
            }
        };
        unsafe {
            with_db(db, -1, |db| {
                db.set_auth_uid(uid);
                0
            })
        }
    })
}
