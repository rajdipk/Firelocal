"""
Tests for the FireLocal Python bindings.

Each test uses its own temporary directory and closes the database
explicitly: FireLocal holds an exclusive process lock on the database
directory, so two open handles on the same path are (correctly) rejected.
"""

import pytest

from firelocal import (
    FireLocal,
    server_timestamp,
    increment,
    array_union,
    array_remove,
    delete_field,
)


@pytest.fixture
def db_path(tmp_path):
    return str(tmp_path / "db")


def test_open_and_close(db_path):
    with FireLocal(db_path) as db:
        assert db.path == db_path


def test_put_and_get_roundtrip(db_path):
    with FireLocal(db_path) as db:
        data = {"name": "Alice", "age": 30, "tags": ["a", "b"], "meta": {"x": 1}}
        db.put("users/alice", data)
        assert db.get("users/alice") == data
        assert db.get("users/missing") is None


def test_delete(db_path):
    with FireLocal(db_path) as db:
        db.put("users/alice", {"name": "Alice"})
        db.delete("users/alice")
        assert db.get("users/alice") is None


def test_persistence_across_reopen(db_path):
    with FireLocal(db_path) as db:
        db.put("users/alice", {"name": "Alice"})

    with FireLocal(db_path) as db:
        assert db.get("users/alice") == {"name": "Alice"}


def test_second_open_of_same_directory_fails(db_path):
    with FireLocal(db_path):
        with pytest.raises(RuntimeError):
            FireLocal(db_path)


def test_batch_commit_is_atomic_and_persistent(db_path):
    with FireLocal(db_path) as db:
        batch = db.batch()
        batch.set("users/alice", {"name": "Alice"}) \
             .set("users/bob", {"name": "Bob"}) \
             .delete("users/ghost")
        batch.commit()
        assert db.get("users/alice") == {"name": "Alice"}
        assert db.get("users/bob") == {"name": "Bob"}

    # Batch writes must survive a restart.
    with FireLocal(db_path) as db:
        assert db.get("users/alice") == {"name": "Alice"}
        assert db.get("users/bob") == {"name": "Bob"}


def test_field_value_transforms(db_path):
    with FireLocal(db_path) as db:
        db.put("counters/hits", {"n": 5, "tags": ["a"]})

        db.put_with_field_values("counters/hits", {
            "n": increment(3),
            "tags": array_union(["b", "a"]),
            "stamp": server_timestamp(),
        })

        doc = db.get("counters/hits")
        assert doc["n"] == 8
        assert doc["tags"] == ["a", "b"]
        assert isinstance(doc["stamp"], int)

        db.put_with_field_values("counters/hits", {
            "n": increment(-8),
            "tags": array_remove(["a"]),
            "stamp": delete_field(),
        })
        doc = db.get("counters/hits")
        assert doc["n"] == 0
        assert doc["tags"] == ["b"]
        assert "stamp" not in doc


def test_flush_and_compaction_stats(db_path):
    with FireLocal(db_path) as db:
        for i in range(10):
            db.put(f"docs/{i}", {"v": i})
        db.flush()
        for i in range(5):
            db.delete(f"docs/{i}")

        stats = db.compact()
        assert stats.tombstones_removed == 5
        assert stats.entries_after == 5
        assert stats.files_after == 1
        assert 0.0 <= stats.size_reduction_percent <= 100.0

        # Deleted docs stay deleted; live docs stay live.
        assert db.get("docs/0") is None
        assert db.get("docs/9") == {"v": 9}


def test_rules_enforcement(db_path):
    with FireLocal(db_path) as db:
        db.load_rules("""
            service cloud.firestore {
                match /databases/{database}/documents {
                    match /public/{doc} {
                        allow read, write: if true;
                    }
                }
            }
        """)
        db.put("public/one", {"ok": True})
        assert db.get("public/one") == {"ok": True}

        with pytest.raises(RuntimeError):
            db.put("private/one", {"ok": False})


if __name__ == "__main__":
    pytest.main([__file__, "-v"])
