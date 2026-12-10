# firelocal

A local-first document database for Python, with a Firestore-style API and optional sync to Cloud Firestore. Data lives in a folder on disk. Everything works offline, with no account and no server.

```bash
pip install firelocal
```

Wheels are built for CPython 3.10+ on Linux (manylinux x86_64/aarch64, musllinux x86_64), macOS (x86_64, arm64) and Windows (x64). The engine is Rust, and it releases the GIL while working.

## Usage

```python
from firelocal import Database, FieldValue

with Database("./data") as db:
    notes = db.collection("notes")

    ref = notes.add({"title": "Groceries", "tags": ["home"], "pinned": False})
    ref.update({"tags": FieldValue.array_union("weekly")})
    notes.document("welcome").set({"title": "Hello", "pinned": True})

    for doc in notes.where("pinned", "==", True).order_by("title").get():
        print(doc.id, doc.to_dict())

    unsubscribe = notes.on_snapshot(lambda docs: print(len(docs), "notes"))
```

- **References:** `db.collection(path)`, `db.document(path)`, `collection.document(id=None)`, `doc.collection(id)`, `doc.parent`.
- **Writes:** `set(data)`, `update(partial)` (merge; raises `KeyError` if missing), `delete()`, `collection.add(data)`.
- **FieldValue:** `increment(n)`, `array_union(*v)`, `array_remove(*v)`, `server_timestamp()`, `delete()`.
- **Queries:** `where(field, op, value)` with `== != < <= > >= in not-in array-contains array-contains-any`, `order_by(field, "asc"|"desc")`, `limit(n)`, `offset(n)`, `get()` → list of `DocumentSnapshot` (`id`, `exists`, `to_dict()`, `get(field)`).
- **Listeners:** `on_snapshot(callback)` on queries and documents returns `unsubscribe()`. Callbacks run after the write completes, so they may read or write the database.
- **Batches:** `db.batch().set(ref, data).delete(ref).commit()` (atomic).
- **Errors:** a security-rules denial raises `firelocal.PermissionDeniedError` (a `RuntimeError`).
- **Low level:** `firelocal.FireLocal(path)` gives `put`/`get`/`delete` on dicts by path.

## Sync with Firestore

```python
db.enable_sync(
    "my-project",
    auth_token=token,                  # OAuth2 access token or Firebase ID token
    # emulator_host="127.0.0.1:8080",  # use the Firestore emulator instead
    # conflict_resolution="last-write-wins" | "client-wins" | "server-wins",
)
db.start_sync(["notes"], interval=30)        # background thread
report = db.sync_now(["notes"])              # {'pushed', 'updated', 'deleted', 'kept_local'}
print(db.pending_count)
```

Every write made while sync is enabled is queued durably, deletes included, so it survives crashes and restarts.

See the [main README](https://github.com/rajdipk/Firelocal#readme) for how sync works, the limitations and a comparison with alternatives.

## License

Licensed under either of [MIT](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/rajdipk/Firelocal/blob/main/LICENSE-APACHE), at your option.
