# FireLocal — User & Developer Guide

**Version:** 0.1.0 (beta)
**Last Updated:** July 2026

This guide documents the API that actually exists in the codebase. For a feature overview and current limitations, see the [README](README.md).

---

## Table of Contents

1. [Getting Started](#getting-started)
2. [Installation](#installation)
3. [Core Concepts](#core-concepts)
4. [Rust API Reference](#rust-api-reference)
5. [Security Rules](#security-rules)
6. [Queries and Listeners](#queries-and-listeners)
7. [Sync with Firestore](#sync-with-firestore)
8. [Storage Internals & Operations](#storage-internals--operations)
9. [Bindings](#bindings)
10. [Troubleshooting](#troubleshooting)
11. [FAQ](#faq)

---

## Getting Started

```rust
use firelocal_core::FireLocal;

fn main() -> std::io::Result<()> {
    // Opens (or creates) a database directory and takes an exclusive
    // process lock on it.
    let mut db = FireLocal::new("./my_database")?;

    // Values must be valid JSON.
    db.put(
        "users/alice".to_string(),
        serde_json::to_vec(&serde_json::json!({ "name": "Alice", "age": 30 }))?,
    )?;

    if let Some(data) = db.get("users/alice")? {
        let user: serde_json::Value = serde_json::from_slice(&data)?;
        println!("User: {user}");
    }

    Ok(())
}
```

---

## Installation

None of the packages are published to registries yet — build from source.

```bash
# Rust (path or git dependency)
firelocal-core = { git = "https://github.com/rajdipk/Firelocal.git" }

# CLI
cargo install --path firelocal-cli

# Node.js binding (requires Rust toolchain + napi)
cd bindings/js && npm install && npm run build

# WASM package (requires wasm-pack)
cd firelocal-wasm && wasm-pack build --target web

# Python binding (loads the C library built by cargo)
cargo build --release -p firelocal-core
cd bindings/python && pip install -e .

# Dart binding
cargo build --release -p firelocal-core
export FIRELOCAL_LIBRARY_PATH=/path/to/target/release/libfirelocal_core.so
```

---

## Core Concepts

### Documents and paths

A document is a JSON value stored at a slash-separated path: `users/alice`, `users/alice/posts/p1`. Path segments may contain alphanumerics, `_`, `-` and `.`. The parent path of a document is its **collection** (`users/alice/posts/p1` belongs to `users/alice/posts`).

Two document layouts are queryable:

- a plain JSON object — its top-level keys become the query fields;
- the envelope form `{"path": "<same path>", "fields": {...}}` — `fields` become the query fields.

Non-object JSON (arrays, scalars) can be stored and fetched by key but is not queryable.

### Durability model

Every write is appended to a write-ahead log (WAL) and fsynced before it is acknowledged. Each WAL record is CRC-framed; on startup, replay stops at the first torn/corrupt record, so a crash mid-write can never corrupt earlier data. A write batch is a *single* WAL record — after a crash either the whole batch replays or none of it does.

When the in-memory memtable exceeds a threshold (4 MB by default, see `set_memtable_flush_bytes`), it is flushed to an immutable SST file, and the WAL is truncated. `compact()` merges all SST files into one and drops tombstones.

### Consistency model

One process, one writer. The database directory holds an OS file lock; opening it from a second process fails with `WouldBlock` instead of corrupting data. Within a process, `FireLocal` is a single-threaded handle — bindings wrap it in a mutex.

---

## Rust API Reference

### Database lifecycle

```rust
let mut db = FireLocal::new("./data")?;              // open or create
let mut db = FireLocal::new_with_config("./data")?;  // + load .env config
let stats = db.stats();  // DbStats { memtable_entries, memtable_bytes, sst_files, wal_bytes }
```

### Documents

```rust
db.put("users/alice".to_string(), br#"{"name":"Alice"}"#.to_vec())?; // JSON required
let value: Option<Vec<u8>> = db.get("users/alice")?;
db.delete("users/alice".to_string())?;
```

`put` validates: non-empty path with legal characters, ≤100 MB payload, valid UTF-8, valid JSON. When rules are loaded, `put` is checked as `create` or `update` (depending on existence), `get` as `get`, `delete` as `delete`.

### FieldValue transforms

```rust
use serde_json::json;
let mut fields = serde_json::Map::new();
fields.insert("visits".into(), json!({"type": "Increment", "value": 1}));
db.put_with_field_values("users/alice".to_string(), fields)?;
```

Supported: `ServerTimestamp`, `Increment`, `ArrayUnion`, `ArrayRemove`, `Delete`.

### Write batches (atomic)

```rust
let mut batch = db.batch();
batch.set("a/1".to_string(), br#"{"v":1}"#.to_vec())
     .update("a/2".to_string(), br#"{"v":2}"#.to_vec())
     .delete("a/3".to_string());
db.commit_batch(&batch)?;   // one WAL record; all-or-nothing on crash
```

Limits: 1,000 operations / 100 MB per batch.

### Transactions (optimistic concurrency)

```rust
let result = db.run_transaction(3 /* max attempts */, |txn| {
    let current = txn.get("counters/hits")?;          // records read version
    // ... compute ...
    txn.set("counters/hits".to_string(), new_bytes);  // staged
    Ok(())
})?;
```

Reads record the document version they observed; at commit, if any read document changed, the closure re-runs (up to `max_attempts`). Writes commit atomically as a batch. A conflict after all retries returns `ErrorKind::WouldBlock`.

### Maintenance and tuning

```rust
db.flush()?;                       // memtable -> SST, truncate WAL
let stats = db.compact()?;         // merge all SSTs, drop tombstones; real stats
db.set_memtable_flush_bytes(8 * 1024 * 1024); // auto-flush threshold

// Durability: Strict (default) fsyncs the WAL on every commit. Relaxed
// defers fsync to sync()/flush()/drop or every ~1MB — much faster writes,
// bounded loss window on crash, never corruption.
use firelocal_core::Durability;
db.set_durability(Durability::Relaxed);
db.sync()?;                        // force buffered WAL writes to disk
```

---

## Security Rules

FireLocal implements a **subset** of the Firestore rules language. Anything outside the subset fails at `load_rules` time with a descriptive error — rules never silently evaluate to deny.

```rust
db.load_rules(r#"
    rules_version = '2';
    service cloud.firestore {
        match /databases/{database}/documents {
            // any signed-in user may read; only the owner may write
            match /users/{userId} {
                allow read: if request.auth != null;
                allow write: if request.auth.uid == userId;
            }
            // public, immutable
            match /posts/{postId} {
                allow get, list;
            }
        }
    }
"#)?;

db.set_auth_uid(Some("alice".to_string())); // request.auth.uid
db.set_auth_uid(None);                      // signed out
```

Supported:

- `rules_version = '...';` header and `//` line comments
- nested `match` blocks, `{variable}` path segments, `{name=**}` recursive wildcards
- operations: `read` (covers `get`, `list`), `write` (covers `create`, `update`, `delete`), and each granular op
- `allow ops;` (unconditional) and `allow ops: if <condition>;`
- conditions: `true` / `false`, string literals, `null`, `request.auth`, `request.auth.uid`, path variables, `==`, `!=`, `&&`, `||`, `!`, parentheses

Not supported (load-time error): `resource.data`, `request.resource`, functions, method calls, arithmetic, CEL features.

Semantics: **deny by default** once rules are loaded; **allow all** when no rules are loaded (development mode).

---

## Queries and Listeners

```rust
use firelocal_core::index::{QueryAst, QueryOperator};
use serde_json::json;

let admins = db.query(&QueryAst {
    collection: Some("users".to_string()),
    field: "role".to_string(),
    operator: QueryOperator::Equal(json!("admin")),
})?;
```

Operators: `Equal` (served by an inverted index), plus `In`, `NotIn`, `ArrayContains`, `ArrayContainsAny`, `LessThan(OrEqual)`, `GreaterThan(OrEqual)` (served by a collection scan + predicate filter). All results are post-filtered against the actual document content, and per-document `list` permission is enforced.

The higher-level API mirrors Firestore ergonomics:

```rust
use firelocal_core::api::CollectionReference;
use std::sync::{Arc, Mutex};

let db = Arc::new(Mutex::new(FireLocal::new("./data")?));
let users = CollectionReference::new(db.clone(), "users".to_string());

users.doc("alice").set(json!({"name": "Alice", "active": true}))?;
let doc = users.doc("alice").get();

let query = users.where_eq("active", json!(true));
let listener_id = query.on_snapshot(|docs| {
    println!("{} active users", docs.len());
});
```

Listeners run synchronously after every committed write.

---

## Sync with Firestore

No remote is configured by default — sync calls return `Unsupported` until you set one:

```rust
use firelocal_core::sync::firebase::FirebaseClient;

// reads FIREBASE_PROJECT_ID / FIREBASE_AUTH_TOKEN from env or .env
db.set_remote_store(Box::new(FirebaseClient::new()));

db.sync_push("users/alice")?;  // local -> Firestore
db.sync_pull("users/alice")?;  // Firestore -> local (goes through put + rules)

// Every put/batch write marks the document dirty; push them all at once:
let pushed = db.sync_dirty()?;   // failures stay marked for the next attempt
println!("pushed {pushed}, {} still pending", db.dirty_count());
```

### Background sync

```rust
use firelocal_core::sync::background::BackgroundSync;
use std::sync::{Arc, Mutex};
use std::time::Duration;

let db = Arc::new(Mutex::new(db));
let worker = BackgroundSync::start(db.clone(), Duration::from_secs(30));
// ... application writes through `db` as usual ...
worker.stop(); // or just drop it
```

The worker pushes all dirty documents every interval. Limitations: the dirty set is in-memory (writes made before a crash are re-pushed only when next written), deletions are not propagated, and there is no server-push real-time channel.

All JSON types round-trip (nested maps, arrays, null, ints, doubles, bools, strings). Custom backends implement the `RemoteStore` trait.

---

## Storage Internals & Operations

### On-disk layout

```
my_database/
├── wal.log                    # CRC-framed write-ahead log
├── 00000000000000000001.sst  # immutable sorted files, newest = highest seq
├── 00000000000000000002.sst
└── db                         # process lock file
```

### WAL record format

Framing: `[len: u32][crc32: u32][payload]`. Payload: tag byte `0` = put (`key`,`value`), `1` = delete (`key`), `2` = batch (`count`, then ops). Legacy JSON records written by pre-beta versions are still decoded during replay.

### SST format

Records (`[flag][k_len][key][v_len][value]`, key-sorted) are followed by a sparse key index (one entry per 16 records), a bloom filter (~10 bits/key), and a fixed 32-byte footer with a magic number. Point reads check the bloom filter (a miss is a definitive "not here"), binary-search the sparse index, and scan at most one 16-record block. Footer-less v1 files from earlier builds are still readable via linear scan.

### Operational guidance

- **Backups**: flush, then copy the directory (or copy the whole directory as-is — the WAL replays on open).
- **Compaction**: run `compact()` (or CLI `compact`) periodically to merge SST files and drop tombstones.
- **Monitoring**: `db.stats()` returns memtable entries/bytes, SST file count, and WAL size — real numbers suitable for dashboards.
- **Write throughput**: `Durability::Strict` fsyncs per commit. Use write batches (one fsync per batch) or `Durability::Relaxed` (group commit, bounded loss window) for high-volume ingest.

### Web console

`firelocal console <path> [--port 4400]` serves a local web UI (bound to
127.0.0.1 only, no authentication — a development tool, like the Firebase
emulator UI):

- **Read-write mode** — when the database is idle, the console takes the
  process lock: browse, create, edit, and delete documents; flush; compact.
- **Live read-only mode** — when an app holds the lock, the console
  attaches with `reader::DbReader`: it builds its view from the SST files
  and tails the WAL, so every committed write (including batches) appears
  live without touching the running process. Flush/compaction by the app
  are detected and the view rebuilds automatically.

`DbReader` is public API: `open(path)`, `refresh() -> bool`, `get(key)`,
`scan_prefix(prefix, limit)`, `stats()`. It never writes and never takes
the lock, so it is safe to point at a production directory.

---

## Bindings

| Binding | Location | Status | Notes |
|---------|----------|--------|-------|
| Node.js | `bindings/js` | Beta | napi-rs; `FireLocal`, `WriteBatch`, compaction, FieldValue helpers; call `close()` when done — on Windows the database directory cannot be deleted while it is open |
| WASM | `firelocal-wasm` | Experimental | In-memory; `exportSnapshot()`/`importSnapshot()` for persistence; `loadRules`, `setAuthUid`, `compact`, `stats` |
| Python | `bindings/python` | Experimental | ctypes over the C FFI; context-manager support |
| Dart | `bindings/dart` | Experimental | dart:ffi; locate the library via `FIRELOCAL_LIBRARY_PATH` |
| C#/.NET | `bindings/dotnet` | Experimental | P/Invoke wrapper |

### C FFI

The C ABI (used by Python/Dart/.NET) is defined in `firelocal-core/src/ffi.rs`:

- handles are thread-safe (mutex-wrapped) opaque pointers
- every function catches panics; nothing unwinds across the boundary
- on failure, call `firelocal_last_error()` for a thread-local message (do not free it)
- strings returned by `firelocal_get_resource`/`firelocal_compact` must be freed with `firelocal_free_string`

---

## Troubleshooting

**`database at '...' is locked by another process`** — another `FireLocal` instance (or process) has the directory open. Close it, or delete a stale `db.lock` only if you are certain no process is running.

**`Invalid JSON data` on put** — values must be valid JSON. Wrap raw strings/blobs in a JSON object (e.g. `{"blob": "..."}`).

**`Unknown operation ... in allow statement` / `Unsupported expression ... in rule condition`** — the rules file uses a construct outside the supported subset. See [Security Rules](#security-rules).

**Writes rejected after loading rules** — rules deny by default. Add explicit `allow` statements, and remember to call `set_auth_uid` if conditions use `request.auth`.

**Slow reads with many SST files** — run `compact()`.

**WASM data disappears on reload** — expected; call `exportSnapshot()` and store the bytes (e.g. IndexedDB), then reopen with `importSnapshot()`.

---

## FAQ

**Is FireLocal production-ready?**
It is beta software. The engine has crash-recovery and restart regression tests, a deny-by-default rules engine, and honest observability — but it has not had production burn-in, and reads/writes are not yet optimized (linear SST scans, fsync per write). Evaluate against the limitations in the README.

**Is it a drop-in replacement for the Firestore SDK?**
No. The API is Firestore-*style* (paths, batches, transactions, rules), not wire-compatible. The rules language is a documented subset.

**How do concurrent applications use it?**
They don't, across processes — the directory lock enforces a single process. Within a process, share one handle behind a mutex (bindings do this for you).

**Where did the enterprise security / rate limiting / health monitoring sections go?**
Removed. Those modules were unwired placeholder code and were deleted rather than documented as features. `db.stats()` provides real monitoring data.

---

**License:** MIT — see [LICENSE](LICENSE).
For issues and discussions: <https://github.com/rajdipk/Firelocal>
