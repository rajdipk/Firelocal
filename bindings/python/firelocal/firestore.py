"""
Firestore-style API.

    from firelocal import Database, FieldValue

    db = Database("./data")
    users = db.collection("users")
    users.document("alice").set({"name": "Alice", "age": 30})
    adults = users.where("age", ">=", 18).order_by("name").get()

Local reads and writes hit only the local disk. Network sync is explicit
(:meth:`Database.sync_now`) or periodic (:meth:`Database.start_sync`).
"""

import copy
import json
import secrets
import string
import threading
from typing import Any, Callable, Dict, Iterator, List, Optional

from . import _native

_OPS = {
    "==": "Equal",
    "!=": "NotEqual",
    "<": "LessThan",
    "<=": "LessThanOrEqual",
    ">": "GreaterThan",
    ">=": "GreaterThanOrEqual",
    "in": "In",
    "not-in": "NotIn",
    "array-contains": "ArrayContains",
    "array-contains-any": "ArrayContainsAny",
}

ASCENDING = "asc"
DESCENDING = "desc"

_ID_CHARS = string.ascii_letters + string.digits


def auto_id() -> str:
    """A Firestore-style 20-character random id."""
    return "".join(secrets.choice(_ID_CHARS) for _ in range(20))


def _check_data(data: Any) -> Dict[str, Any]:
    if not isinstance(data, dict):
        raise TypeError("document data must be a dict")
    return data


def _field(data: Optional[Dict[str, Any]], path: str) -> Any:
    if data is None:
        return None
    if path in data:
        return data[path]
    cur: Any = data
    for part in path.split("."):
        if not isinstance(cur, dict) or part not in cur:
            return None
        cur = cur[part]
    return cur


class DocumentSnapshot:
    def __init__(self, reference: "DocumentReference", data: Optional[Dict[str, Any]]):
        self.reference = reference
        self.id = reference.id
        self.exists = data is not None
        self._data = data

    def to_dict(self) -> Optional[Dict[str, Any]]:
        """The document's fields (a copy), or None if it does not exist."""
        return copy.deepcopy(self._data)

    def get(self, field: str) -> Any:
        """One field; dots address nested fields (``"address.city"``)."""
        return _field(self._data, field)

    def __repr__(self) -> str:
        return f"DocumentSnapshot({self.reference.path!r}, exists={self.exists})"


class Query:
    def __init__(self, db: "Database", collection: str, q: Optional[dict] = None):
        self._db = db
        self._collection = collection
        self._q = q or {
            "collection": collection,
            "filters": [],
            "order_by": [],
            "limit": None,
            "offset": 0,
        }

    def _with(self, **change) -> "Query":
        q = dict(self._q)
        q.update(change)
        return Query(self._db, self._collection, q)

    def where(self, field: str, op: str, value: Any) -> "Query":
        """Filter with ``==``, ``!=``, ``<``, ``<=``, ``>``, ``>=``, ``in``,
        ``not-in``, ``array-contains`` or ``array-contains-any``."""
        if op not in _OPS:
            raise ValueError(f"unknown query operator {op!r}")
        f = {"field": field, "op": _OPS[op], "value": value}
        return self._with(filters=self._q["filters"] + [f])

    def order_by(self, field: str, direction: str = ASCENDING) -> "Query":
        d = direction.lower()
        if d not in ("asc", "desc", "ascending", "descending"):
            raise ValueError(f"unknown sort direction {direction!r}")
        o = {"field": field, "direction": "Ascending" if d.startswith("asc") else "Descending"}
        return self._with(order_by=self._q["order_by"] + [o])

    def limit(self, n: int) -> "Query":
        return self._with(limit=n)

    def offset(self, n: int) -> "Query":
        return self._with(offset=n)

    def _snapshots(self, raw: str) -> List[DocumentSnapshot]:
        return [
            DocumentSnapshot(self._db.document(d["path"]), d["data"])
            for d in json.loads(raw)
        ]

    def get(self) -> List[DocumentSnapshot]:
        return self._snapshots(self._db._engine.run_query(json.dumps(self._q)))

    def stream(self) -> Iterator[DocumentSnapshot]:
        return iter(self.get())

    def on_snapshot(self, callback: Callable[[List[DocumentSnapshot]], None]) -> Callable[[], None]:
        """Call ``callback(docs)`` now and whenever the result changes.
        Returns an ``unsubscribe()`` function."""
        listener_id = self._db._engine.listen(
            json.dumps(self._q), lambda raw: callback(self._snapshots(raw))
        )
        done = []

        def unsubscribe() -> None:
            if not done:
                done.append(True)
                if not self._db._engine.is_closed():
                    self._db._engine.unlisten(listener_id)

        return unsubscribe


class CollectionReference(Query):
    def __init__(self, db: "Database", path: str):
        super().__init__(db, path)
        self.path = path
        self.id = path.rsplit("/", 1)[-1]

    def document(self, document_id: Optional[str] = None) -> "DocumentReference":
        return DocumentReference(self._db, f"{self.path}/{document_id or auto_id()}")

    doc = document

    def add(self, data: Dict[str, Any]) -> "DocumentReference":
        """Create a document with an auto-generated id."""
        ref = self.document()
        ref.set(data)
        return ref

    def list_documents(self) -> List["DocumentReference"]:
        return [s.reference for s in self.get()]


class DocumentReference:
    def __init__(self, db: "Database", path: str):
        self._db = db
        self.path = path
        self.id = path.rsplit("/", 1)[-1]

    @property
    def parent(self) -> CollectionReference:
        return CollectionReference(self._db, self.path.rsplit("/", 1)[0])

    def collection(self, collection_id: str) -> CollectionReference:
        return CollectionReference(self._db, f"{self.path}/{collection_id}")

    def get(self) -> DocumentSnapshot:
        raw = self._db._engine.get(self.path)
        return DocumentSnapshot(self, None if raw is None else json.loads(raw))

    def set(self, data: Dict[str, Any]) -> None:
        """Create or overwrite. FieldValue sentinels are applied."""
        self._db._engine.set(self.path, json.dumps(_check_data(data)))

    def update(self, data: Dict[str, Any]) -> None:
        """Merge top-level fields into an existing document.
        Raises KeyError if the document does not exist."""
        self._db._engine.update(self.path, json.dumps(_check_data(data)))

    def delete(self) -> None:
        self._db._engine.delete(self.path)

    def on_snapshot(self, callback: Callable[[DocumentSnapshot], None]) -> Callable[[], None]:
        """Call ``callback(snapshot)`` now and whenever this document changes."""
        last: List[Any] = []

        def on_collection(docs: List[DocumentSnapshot]) -> None:
            snap = next((d for d in docs if d.reference.path == self.path), None)
            key = None if snap is None else json.dumps(snap._data, sort_keys=True)
            if not last or last[0] != key:
                last[:] = [key]
                callback(snap or DocumentSnapshot(self, None))

        return self.parent.on_snapshot(on_collection)

    def __eq__(self, other: object) -> bool:
        return isinstance(other, DocumentReference) and other.path == self.path

    def __hash__(self) -> int:
        return hash(self.path)

    def __repr__(self) -> str:
        return f"DocumentReference({self.path!r})"


class WriteBatch:
    def __init__(self, db: "Database"):
        self._db = db
        self._ops: list = []

    def set(self, ref: DocumentReference, data: Dict[str, Any]) -> "WriteBatch":
        self._ops.append(("set", ref.path, json.dumps(_check_data(data))))
        return self

    def delete(self, ref: DocumentReference) -> "WriteBatch":
        self._ops.append(("delete", ref.path, None))
        return self

    def commit(self) -> None:
        self._db._engine.commit_batch(self._ops)
        self._ops = []


class Database:
    """A Firestore-style database stored in a local directory."""

    def __init__(self, path: str):
        self.path = str(path)
        self._engine = _native.Engine(self.path)
        self._sync_thread: Optional[threading.Thread] = None
        self._sync_stop = threading.Event()

    def collection(self, path: str) -> CollectionReference:
        return CollectionReference(self, path.strip("/"))

    def document(self, path: str) -> DocumentReference:
        return DocumentReference(self, path.strip("/"))

    doc = document

    def batch(self) -> WriteBatch:
        return WriteBatch(self)

    def load_rules(self, rules: str) -> None:
        self._engine.load_rules(rules)

    # -- sync -----------------------------------------------------------

    def enable_sync(
        self,
        project_id: str,
        *,
        database_id: Optional[str] = None,
        auth_token: Optional[str] = None,
        emulator_host: Optional[str] = None,
        conflict_resolution: Optional[str] = None,
    ) -> None:
        """Sync with Cloud Firestore (or the emulator, e.g.
        ``emulator_host="127.0.0.1:8080"``). Local changes are tracked from
        this call on, so call it before writing. ``conflict_resolution`` is
        ``"last-write-wins"`` (default), ``"client-wins"`` or ``"server-wins"``."""
        self._engine.enable_firestore_sync(
            project_id, database_id, auth_token, emulator_host, conflict_resolution
        )

    def sync_now(self, collections: Optional[List[str]] = None) -> Dict[str, int]:
        """Push pending changes, then pull ``collections``. Returns counts:
        pushed, updated, deleted, kept_local."""
        return self._engine.sync_now(list(collections or []))

    def mark_collection_pending(self, collection: str) -> int:
        """Queue every existing document in ``collection`` for upload (for
        data written before sync was enabled). Returns how many."""
        return self._engine.mark_collection_pending(collection)

    @property
    def pending_count(self) -> int:
        """Local changes not yet pushed."""
        return self._engine.pending_count()

    def start_sync(
        self,
        collections: Optional[List[str]] = None,
        interval: float = 30.0,
        on_error: Optional[Callable[[Exception], None]] = None,
    ) -> None:
        """Sync in a daemon thread every ``interval`` seconds until
        :meth:`stop_sync` or :meth:`close`."""
        if self._sync_thread is not None:
            raise RuntimeError("background sync already running")
        self._sync_stop.clear()

        def run() -> None:
            while not self._sync_stop.is_set():
                try:
                    self.sync_now(collections)
                except Exception as e:  # offline etc.: retry next tick
                    if on_error:
                        on_error(e)
                self._sync_stop.wait(interval)

        self._sync_thread = threading.Thread(target=run, name="firelocal-sync", daemon=True)
        self._sync_thread.start()

    def stop_sync(self) -> None:
        if self._sync_thread is not None:
            self._sync_stop.set()
            self._sync_thread.join()
            self._sync_thread = None

    # -- maintenance ----------------------------------------------------

    def flush(self) -> None:
        self._engine.flush()

    def compact(self) -> Dict[str, int]:
        return self._engine.compact()

    def close(self) -> None:
        self.stop_sync()
        self._engine.close()

    def __enter__(self) -> "Database":
        return self

    def __exit__(self, *exc) -> None:
        self.close()
