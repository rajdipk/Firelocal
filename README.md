<div align="center">
  <img src="https://raw.githubusercontent.com/rajdipk/Firelocal/main/assets/firelocal.png" alt="FireLocal Logo" width="420" style="max-width: 100%; height: auto;"/>
  <h1>FireLocal</h1>
  <p><strong>A local-first document database with a Firestore-style API — and optional sync to Cloud Firestore.</strong></p>
  <p>
    <a href="https://github.com/rajdipk/Firelocal/actions/workflows/ci.yml"><img src="https://github.com/rajdipk/Firelocal/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
    <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0"></a>
  </p>
</div>

FireLocal is an embedded database: your app writes JSON documents to a folder on disk, using the same `collection / doc / where / onSnapshot` model you know from Firestore. Everything works offline, with no account and no server. If you want your data in the cloud too, turn on sync. Every local change, deletions included, is queued durably and pushed to Firestore when the network is back.

It is written in Rust. It ships as a Rust crate, an npm package and a Python package, plus a CLI with a web console for browsing your data.

> **Status: beta (0.x).** The engine has a test suite covering crash recovery, restarts, sync and conflicts, but it has not had production burn-in yet. Read [Limitations](#limitations) before you depend on it.

## Who it's for

The official Firebase SDKs only cache data offline on web, iOS, Android and Flutter. FireLocal fills the gaps:

- **Desktop and Tauri apps, CLIs and services in Rust.**
- **Python scripts, notebooks and services** that need a local document store, and maybe a Firestore mirror.
- **Node.js tools, Electron apps and servers**: Firestore's admin SDK has no offline mode.
- **Prototypes that might move to Firestore later**: start with zero setup, add sync when you need it.
- **Devices on unreliable networks**, such as field apps, kiosks and edge boxes, where writes must never be lost.

## Install

```bash
cargo add firelocal-core      # Rust
npm install firelocal         # Node.js 18+ (prebuilt for Linux, macOS, Windows)
pip install firelocal         # Python 3.10+ (prebuilt wheels)
cargo install firelocal-cli   # the `firelocal` CLI + web console
```

> The first registry release is being prepared. Until it lands, build from source; see [Development](#development).

## Quick start

<details open>
<summary><b>Node.js</b></summary>

```js
const { Database, FieldValue } = require('firelocal');

const db = new Database('./data');
const users = db.collection('users');

users.doc('alice').set({ name: 'Alice', age: 30, city: 'Kolkata' });
const bob = users.add({ name: 'Bob', age: 17, city: 'Pune' });   // auto id
bob.update({ age: FieldValue.increment(1) });

const adults = users.where('age', '>=', 18).orderBy('name').get();
adults.forEach((doc) => console.log(doc.id, doc.data()));

// Live query: fires now and whenever the result changes.
const unsubscribe = users.where('city', '==', 'Kolkata').onSnapshot((snap) => {
  console.log('Kolkata users:', snap.size);
});
```
</details>

<details>
<summary><b>Python</b></summary>

```python
from firelocal import Database, FieldValue

db = Database("./data")
users = db.collection("users")

users.document("alice").set({"name": "Alice", "age": 30, "city": "Kolkata"})
bob = users.add({"name": "Bob", "age": 17, "city": "Pune"})
bob.update({"age": FieldValue.increment(1)})

for doc in users.where("age", ">=", 18).order_by("name").get():
    print(doc.id, doc.to_dict())

unsubscribe = users.where("city", "==", "Kolkata").on_snapshot(
    lambda docs: print("Kolkata users:", len(docs))
)
```
</details>

<details>
<summary><b>Rust</b></summary>

```rust
use firelocal_core::api::Database;
use firelocal_core::field_value::FieldValue;
use serde_json::json;

fn main() -> std::io::Result<()> {
    let db = Database::open("./data")?;            // Clone + Send + Sync handle
    let users = db.collection("users");

    users.doc("alice").set(json!({"name": "Alice", "age": 30}))?;
    let bob = users.add(json!({"name": "Bob", "age": 17}))?;
    bob.update(json!({"age": FieldValue::increment(1)}))?;

    for doc in users.where_("age", ">=", json!(18))?.order_by("name", "asc")?.get()? {
        println!("{} {}", doc.id(), doc.data());
    }

    // Typed documents via serde
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Profile { bio: String }
    users.doc("alice").collection("meta").doc("profile").set_as(&Profile { bio: "hi".into() })?;
    Ok(())
}
```
</details>

## Sync with Cloud Firestore

Sync is opt-in. Turn it on at startup, before your app writes:

```js
db.enableSync({ projectId: 'my-project', authToken: process.env.FIREBASE_TOKEN });
const stop = db.startSync({ collections: ['users', 'todos'], intervalMs: 30_000 });
// or, on demand:
await db.syncNow(['todos']);   // => { pushed, updated, deleted, keptLocal }
```

```python
db.enable_sync("my-project", auth_token=token)
db.start_sync(["users", "todos"], interval=30)
```

```rust
use firelocal_core::sync::firebase::FirebaseClient;
db.enable_sync(FirebaseClient::with_project("my-project", "(default)").with_auth_token(token));
let _worker = db.start_background_sync(Duration::from_secs(30), &["users", "todos"]);
```

**How it works**

- **Durable outbox.** While sync is enabled, every write also records a "pending" marker *in the same atomic log record* as the write. Pending changes, deletes included, survive crashes and restarts. A failed push (for example, because you're offline) leaves them queued.
- **Push** sends each pending set or delete to Firestore and clears its marker only when the server accepts it.
- **Pull** fetches whole collections. It creates and updates documents locally and deletes the ones the server no longer has. Pulled data is never echoed back as a local change.
- **Conflicts** happen when a document has an unpushed local change *and* a remote version. They're resolved per document by `last-write-wins` (the default; compares timestamps), `client-wins` or `server-wins`.

**Connecting**

- **Firestore emulator** (no account needed): pass `emulatorHost: '127.0.0.1:8080'` with any `projectId`.
- **Production:** pass a bearer token. Use an OAuth2 access token for admin-style access (for example from `gcloud auth print-access-token`, or a service account via your platform's auth library). Use a Firebase Auth **ID token** to act as a signed-in user under your security rules. Tokens expire, so refresh them yourself.
- From Rust, `FirebaseClient::new()` reads `FIREBASE_PROJECT_ID`, `FIREBASE_AUTH_TOKEN` and `FIRESTORE_EMULATOR_HOST` from the environment or a `.env` file.
- You can sync to any backend by implementing the four-method `RemoteStore` trait in Rust (`push`, `delete`, `pull`, `list`).

**Existing data:** writes made before sync was enabled aren't tracked. Call `markCollectionPending("users")` (Node) or `mark_collection_pending("users")` (Python, Rust) once to upload them. Otherwise the first pull treats them as deleted remotely.

## Features

- **Firestore-style API:** collections, subcollections, auto ids, `set` / `update` (merge) / `delete`, `FieldValue` (`increment`, `arrayUnion`, `arrayRemove`, `serverTimestamp`, `delete`), typed documents via serde (Rust).
- **Queries:** `==`, `!=`, `<`, `<=`, `>`, `>=`, `in`, `not-in`, `array-contains` and `array-contains-any`, combined freely, on nested fields (`"address.city"`), with `orderBy`, `limit` and `offset`. Firestore's ordering and missing-field semantics apply. Equality filters use an inverted index.
- **Live listeners** on queries and single documents. They fire only when the result actually changes.
- **Atomic batches and transactions**, with optimistic concurrency and automatic retry.
- **Durability:** a CRC-framed write-ahead log. Torn writes are detected and dropped on recovery. Choose `Strict` (fsync per commit, the default) or `Relaxed` (group commit; a bounded loss window, never corruption).
- **LSM storage:** memtable to SST flushes, sparse indexes and bloom filters for point reads, and compaction that drops tombstones.
- **Security rules:** a subset of Firestore rules (`match` with wildcards, `allow` per operation, conditions on `request.auth.uid` and path variables). Unsupported syntax is rejected at load time, never silently denied.
- **Single-writer safety:** an OS file lock stops a second process from corrupting the database. Read-only observers can attach to a live database.
- **CLI and web console:** `firelocal console ./data` opens a Firebase-style data browser at `http://127.0.0.1:4400`. It is fully editable when the database is idle and a live read-only view while your app is running.

## How it compares

| | **FireLocal** | **SQLite** | **PouchDB / RxDB** | **Firebase SDK offline cache** |
|---|---|---|---|---|
| Data model | JSON documents, Firestore-style | Relational / SQL | JSON documents | Firestore documents |
| Languages | Rust, Node, Python (+ experimental Dart, .NET, WASM) | Nearly all | JavaScript | Web, iOS, Android, Flutter |
| Works with no server / account | ✅ | ✅ | ✅ | ❌ needs a Firebase project |
| Sync | Firestore (REST), or bring your own | none built in | CouchDB (PouchDB); pluggable (RxDB) | Firestore, real-time |
| Live queries | ✅ local | ❌ | ✅ | ✅ |
| Maturity | beta | decades | mature | mature |

**Pick SQLite** if you want SQL, joins or the most battle-tested storage. **Pick PouchDB or RxDB** for JavaScript apps that sync with CouchDB or need a mature JS stack. **Use the Firebase SDK** on platforms where it caches offline. **Pick FireLocal** when you want the Firestore model, local-first, from Rust, Python or Node, with Firestore sync as an option rather than a requirement.

## Examples

- [`examples/node-todo`](examples/node-todo): an offline-first todo web app with live updates in every tab and optional Firestore sync (`npm install && npm start`).
- [`firelocal-core/examples/sync_demo.rs`](firelocal-core/examples/sync_demo.rs): two "devices" syncing through a shared store. One goes offline and restarts with its changes intact (`cargo run -p firelocal-core --example sync_demo`).

## Platform support

| Package | Status | Sync | Notes |
|---|---|---|---|
| Rust: `firelocal-core` | Beta | ✅ | Reference implementation; `api::Database` is the high-level handle |
| Node.js: `firelocal` | Beta | ✅ | Prebuilt for linux-x64/arm64 (glibc), macOS x64/arm64, Windows x64 |
| Python: `firelocal` | Beta | ✅ | abi3 wheels for CPython 3.10+ (manylinux x64/arm64, musllinux x64, macOS, Windows) |
| CLI: `firelocal-cli` | Beta | — | `put`/`get`/`shell`/`flush`/`compact`/`stats`/`console` |
| WASM, Dart, C#/.NET | Experimental | ❌ | Key/value API over the C FFI or WASM; build from source; not published |

## Limitations

- **Sync is periodic, not real-time.** Remote changes arrive when you pull: there is no server push channel. Pulls fetch whole collections, which suits collections of up to thousands of documents.
- **Conflicts are per document.** `last-write-wins` compares device and server clocks.
- **Firestore-only types** (timestamps, geopoints, references, bytes) are pulled as plain JSON (strings or objects) and pushed back that way.
- **Bring your own token.** There's no built-in Firebase Auth sign-in or service-account JWT signing.
- **One writer process per database directory.** Others can attach read-only.
- **Security rules are a subset:** no `resource.data`, functions or full CEL.
- **Listener callbacks run synchronously in Rust** inside the triggering write, so they must not call back into the same database (Node and Python deliver callbacks after the write, so reentrancy is fine there).
- **WASM storage is in memory;** persist it with `exportSnapshot()` / `importSnapshot()`.

## Development

```bash
cargo test --workspace                          # Rust core, CLI, sync, API
cargo clippy --workspace --all-targets --all-features -- -D warnings

cd bindings/js && npm ci && npm run build && npm test        # Node
pip install ./bindings/python pytest && pytest bindings/python/tests   # Python
```

**Releasing:** run `python3 scripts/set-version.py X.Y.Z`, commit, then tag `vX.Y.Z` and push the tag. [`release.yml`](.github/workflows/release.yml) publishes to crates.io, npm and PyPI (each needs its token secret) and attaches CLI binaries and wheels to a GitHub release. To rehearse without publishing, run the Release workflow by hand from the Actions tab: it builds everything, and the publish steps only run for a tag. GitHub's macOS runners are sometimes too busy to pick a job up; if a macOS job is cancelled with "not acquired by Runner", use **Re-run failed jobs** on that run and the skipped publish steps run after it.

The full guide covers internals, rules syntax and operations: [DOCUMENTATION.md](DOCUMENTATION.md).

## License

Licensed under either of

- MIT license ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in FireLocal by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
