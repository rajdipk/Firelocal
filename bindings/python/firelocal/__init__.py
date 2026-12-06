"""
FireLocal: an offline-first embedded document database with a
Firestore-style API and optional sync to Cloud Firestore.

    from firelocal import Database, FieldValue

    db = Database("./data")
    db.collection("users").document("alice").set({"name": "Alice"})
"""

from ._native import PermissionDeniedError
from .core import CompactionStats, FireLocal, WriteBatch
from .field_value import (
    FieldValue,
    array_remove,
    array_union,
    delete_field,
    increment,
    server_timestamp,
)
from .firestore import (
    ASCENDING,
    DESCENDING,
    CollectionReference,
    Database,
    DocumentReference,
    DocumentSnapshot,
    Query,
    auto_id,
)

__version__ = "0.1.0"
__all__ = [
    "Database",
    "PermissionDeniedError",
    "CollectionReference",
    "DocumentReference",
    "DocumentSnapshot",
    "Query",
    "FieldValue",
    "ASCENDING",
    "DESCENDING",
    "auto_id",
    "FireLocal",
    "WriteBatch",
    "CompactionStats",
    "server_timestamp",
    "increment",
    "array_union",
    "array_remove",
    "delete_field",
]
