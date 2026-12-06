"""
Low-level key/value API: documents addressed by path, values are dicts.

For the Firestore-style API (collections, queries, listeners, sync) see
:class:`firelocal.Database`.
"""

import json
from typing import Any, Dict, Optional

from . import _native


class FireLocal:
    """
    A FireLocal database opened at a directory.

    Example:
        >>> with FireLocal("./data") as db:
        ...     db.put("users/alice", {"name": "Alice", "age": 30})
        ...     db.get("users/alice")
        {'name': 'Alice', 'age': 30}
    """

    def __init__(self, path: str):
        self.path = path
        self._engine = _native.Engine(str(path))

    def load_rules(self, rules: str) -> None:
        """Load Firestore-style security rules (a supported subset)."""
        self._engine.load_rules(rules)

    def set_auth_uid(self, uid: Optional[str]) -> None:
        """Set ``request.auth.uid`` for rules evaluation (None = signed out)."""
        self._engine.set_auth_uid(uid)

    def put(self, key: str, value: Dict[str, Any]) -> None:
        """Write a document (overwrites)."""
        self._engine.put(key, json.dumps(value))

    def put_with_field_values(self, key: str, value: Dict[str, Any]) -> None:
        """Write a document, applying FieldValue transforms found in ``value``."""
        self._engine.set(key, json.dumps(value))

    def get(self, key: str) -> Optional[Dict[str, Any]]:
        """Read a document, or None if it does not exist."""
        raw = self._engine.get(key)
        return None if raw is None else json.loads(raw)

    def delete(self, key: str) -> None:
        self._engine.delete(key)

    def batch(self) -> "WriteBatch":
        return WriteBatch(self)

    def compact(self) -> "CompactionStats":
        """Merge SST files and drop tombstones."""
        return CompactionStats(**self._engine.compact())

    def flush(self) -> None:
        """Flush the memtable to an SST file."""
        self._engine.flush()

    def set_durability(self, relaxed: bool) -> None:
        """
        relaxed=True enables group commit (deferred fsync: much faster writes,
        bounded loss window on crash, never corruption); relaxed=False
        restores per-commit fsync (the default).
        """
        self._engine.set_durability(relaxed)

    def sync(self) -> None:
        """Force buffered WAL writes to stable storage."""
        self._engine.sync()

    def close(self) -> None:
        """Flush and release the database and its directory lock."""
        engine = getattr(self, "_engine", None)
        if engine is not None:
            engine.close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


class WriteBatch:
    """
    Atomic write batch: every operation commits together or none do.

    Example:
        >>> batch = db.batch()
        >>> batch.set("users/alice", {"name": "Alice"})
        >>> batch.delete("users/charlie")
        >>> batch.commit()
    """

    def __init__(self, db: FireLocal):
        self._db = db
        self._ops = []

    def set(self, path: str, data: Dict[str, Any]) -> "WriteBatch":
        self._ops.append(("set", path, json.dumps(data)))
        return self

    def update(self, path: str, data: Dict[str, Any]) -> "WriteBatch":
        """Replace the document's data (kept for compatibility; same as set)."""
        return self.set(path, data)

    def delete(self, path: str) -> "WriteBatch":
        self._ops.append(("delete", path, None))
        return self

    def commit(self) -> None:
        self._db._engine.commit_batch(self._ops)
        self._ops = []


class CompactionStats:
    """Statistics from a compaction run."""

    def __init__(self, files_before: int, files_after: int,
                 entries_before: int, entries_after: int,
                 tombstones_removed: int, size_before: int, size_after: int):
        self.files_before = files_before
        self.files_after = files_after
        self.entries_before = entries_before
        self.entries_after = entries_after
        self.tombstones_removed = tombstones_removed
        self.size_before = size_before
        self.size_after = size_after

    @property
    def size_reduction(self) -> int:
        """Bytes saved."""
        return max(0, self.size_before - self.size_after)

    @property
    def size_reduction_percent(self) -> float:
        if self.size_before == 0:
            return 0.0
        return (self.size_reduction / self.size_before) * 100.0

    def __repr__(self):
        return (f"CompactionStats(files: {self.files_before}→{self.files_after}, "
                f"tombstones: {self.tombstones_removed}, "
                f"reduction: {self.size_reduction_percent:.1f}%)")
