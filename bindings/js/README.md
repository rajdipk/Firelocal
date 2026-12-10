# firelocal

A local-first document database for Node.js, with a Firestore-style API and optional sync to Cloud Firestore. Data lives in a folder on disk. Everything works offline, with no account and no server.

```bash
npm install firelocal
```

Prebuilt binaries ship for Linux (x64, arm64, glibc), macOS (x64, arm64) and Windows (x64). Node 18+.

## Usage

```js
const { Database, FieldValue } = require('firelocal');

const db = new Database('./data');
const todos = db.collection('todos');

const ref = todos.add({ title: 'Buy rice', done: false, createdAt: Date.now() });
ref.update({ done: true });
todos.doc('pinned').set({ title: 'Call home', done: false, createdAt: 0 });

const open = todos.where('done', '==', false).orderBy('createdAt').get();
open.forEach((doc) => console.log(doc.id, doc.data()));

const unsubscribe = todos.onSnapshot((snap) => console.log(snap.size, 'todos'));
```

- **References:** `db.collection(path)`, `db.doc(path)`, `collection.doc(id?)`, `doc.collection(id)`, `doc.parent`.
- **Writes:** `set(data)`, `update(partial)` (merge; throws if missing), `delete()`, `collection.add(data)`. All are synchronous local writes.
- **FieldValue:** `increment(n)`, `arrayUnion(...v)`, `arrayRemove(...v)`, `serverTimestamp()`, `delete()`.
- **Queries:** `where(field, op, value)` with `== != < <= > >= in not-in array-contains array-contains-any`, `orderBy(field, 'asc'|'desc')`, `limit(n)`, `offset(n)`, `get()` → `QuerySnapshot` (`docs`, `size`, `empty`, `forEach`). Dotted field paths reach nested fields.
- **Listeners:** `query.onSnapshot(cb)` and `doc.onSnapshot(cb)` return an unsubscribe function. Callbacks run on the event loop after the write, only when the result changed. As with the Firestore SDK, an active listener keeps the process alive until you unsubscribe or call `close()`.
- **Batches:** `db.batch().set(ref, data).delete(ref).commit()` (atomic).
- **Maintenance:** `flush()`, `compact()`, `close()`, `loadRules(rules)`.
- **Low level:** `require('firelocal').native.FireLocal` gives raw string `put`/`get`/`delete`.

## Sync with Firestore

```js
db.enableSync({
  projectId: 'my-project',
  authToken: process.env.FIREBASE_TOKEN,   // OAuth2 access token or Firebase ID token
  // emulatorHost: '127.0.0.1:8080',        // use the Firestore emulator instead
  // conflictResolution: 'last-write-wins' | 'client-wins' | 'server-wins'
});

const stop = db.startSync({ collections: ['todos'], intervalMs: 30000, onError: console.warn });
const report = await db.syncNow(['todos']);  // { pushed, updated, deleted, keptLocal }
console.log(db.pendingCount);                // changes waiting to be pushed
```

Every write made while sync is enabled is queued durably, deletes included, so it survives crashes and restarts. Network I/O runs off the main thread.

See the [main README](https://github.com/rajdipk/Firelocal#readme) for how sync works, the limitations and a comparison with alternatives. There's a full example app in [`examples/node-todo`](https://github.com/rajdipk/Firelocal/tree/main/examples/node-todo).

## License

Licensed under either of [MIT](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-APACHE), at your option.
