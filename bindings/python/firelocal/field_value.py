"""
FieldValue helpers for special write operations.

These produce the exact JSON shape the FireLocal core engine understands
(serde enum tagged with "type"/"value"). Use them as values inside the
dict passed to ``FireLocal.put_with_field_values``.
"""

from typing import Any, List


def server_timestamp() -> dict:
    """Set the field to the server-side timestamp (milliseconds since epoch)."""
    return {"type": "ServerTimestamp"}


def increment(n: int) -> dict:
    """Increment a numeric field by ``n`` (missing fields start at 0)."""
    return {"type": "Increment", "value": n}


def array_union(elements: List[Any]) -> dict:
    """Add elements to an array field, skipping ones already present."""
    return {"type": "ArrayUnion", "value": elements}


def array_remove(elements: List[Any]) -> dict:
    """Remove all matching elements from an array field."""
    return {"type": "ArrayRemove", "value": elements}


def delete_field() -> dict:
    """Delete the field from the document."""
    return {"type": "Delete"}


class FieldValue:
    """Firestore-style namespace for the same sentinels.

    Example:
        >>> doc.update({"visits": FieldValue.increment(1)})
    """

    server_timestamp = staticmethod(server_timestamp)
    increment = staticmethod(increment)
    delete = staticmethod(delete_field)

    @staticmethod
    def array_union(*elements: Any) -> dict:
        return array_union(list(elements))

    @staticmethod
    def array_remove(*elements: Any) -> dict:
        return array_remove(list(elements))
