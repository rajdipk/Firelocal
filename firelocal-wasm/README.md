# FireLocal WASM

WebAssembly binding for FireLocal — an offline-first, Firestore-style document database, running in the browser.

> **Status: experimental.** Storage is **in-memory**; the database does not automatically persist across page reloads. Persistence is explicit via snapshots (see below).

## Build

```bash
wasm-pack build --target web --release
```

## Quick Start

```javascript
import init, { FireLocal } from 'firelocal-wasm';

await init();

const db = new FireLocal('my-app-db');

// Values must be JSON-serializable
db.put('users/alice', { name: 'Alice', age: 30 });

const user = db.get('users/alice');   // plain JS object, or null
db.delete('users/alice');
```

## Persistence via snapshots

The browser has no direct filesystem, so persistence is the host app's job:

```javascript
// Save: serialize the whole database and store it wherever you like
const bytes = db.exportSnapshot();           // Uint8Array
await idbKeyval.set('firelocal-snapshot', bytes);  // e.g. IndexedDB

// Restore on next load
const saved = await idbKeyval.get('firelocal-snapshot');
const db = saved
  ? FireLocal.importSnapshot('my-app-db', saved)
  : new FireLocal('my-app-db');
```

## Security rules

```javascript
db.loadRules(`
  service cloud.firestore {
    match /databases/{database}/documents {
      match /users/{userId} {
        allow read: if request.auth != null;
        allow write: if request.auth.uid == userId;
      }
    }
  }
`);
db.setAuthUid('alice');   // or db.setAuthUid(null) to sign out
```

## Maintenance

```javascript
db.flush();                 // memtable -> SST, truncate WAL
const stats = db.compact(); // real stats: { filesBefore, filesAfter, tombstonesRemoved, ... }
console.log(db.stats());    // { memtableEntries, memtableBytes, sstFiles, walBytes }
```

## API

| Method | Description |
|--------|-------------|
| `new FireLocal(path)` | Create an empty in-memory database |
| `FireLocal.importSnapshot(path, bytes)` | Reopen from a snapshot |
| `exportSnapshot(): Uint8Array` | Serialize the database for external storage |
| `put(key, value)` | Write a JSON document |
| `get(key)` | Read a document (object or `null`) |
| `delete(key)` | Delete a document |
| `loadRules(rules)` / `setAuthUid(uid)` | Security rules + auth context |
| `flush()` / `compact()` / `stats()` | Maintenance and monitoring |

## License

Licensed under either of [MIT](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-APACHE), at your option.
