"""Tests for the Firestore-style API (firelocal.Database)."""

import pytest

from firelocal import Database, FieldValue


@pytest.fixture
def db(tmp_path):
    database = Database(str(tmp_path / "db"))
    yield database
    database.close()


def test_crud_and_field_values(db):
    users = db.collection("users")
    users.document("alice").set({"name": "Alice", "age": 30, "tags": ["a"]})
    snap = users.document("alice").get()
    assert snap.exists and snap.id == "alice"
    assert snap.to_dict() == {"name": "Alice", "age": 30, "tags": ["a"]}

    users.document("alice").update({
        "age": FieldValue.increment(1),
        "tags": FieldValue.array_union("b"),
        "name": FieldValue.delete(),
    })
    assert users.document("alice").get().to_dict() == {"age": 31, "tags": ["a", "b"]}

    with pytest.raises(KeyError):
        users.document("ghost").update({"x": 1})
    assert not users.document("ghost").get().exists

    bob = users.add({"name": "Bob"})
    assert len(bob.id) == 20
    users.document("alice").collection("posts").document("p1").set({"t": 1})
    assert len(users.get()) == 2  # subcollections are not listed

    with pytest.raises(TypeError):
        users.document("x").set([1, 2])


def test_queries(db):
    cities = db.collection("cities")
    batch = db.batch()
    for cid, pop, state in [("kol", 15, "WB"), ("how", 1, "WB"), ("pun", 7, "MH")]:
        batch.set(cities.document(cid), {"pop": pop, "state": state, "geo": {"state": state}})
    batch.commit()

    wb = cities.where("state", "==", "WB").order_by("pop", "desc").get()
    assert [d.id for d in wb] == ["kol", "how"]
    nested = cities.where("geo.state", "==", "MH").get()
    assert [d.id for d in nested] == ["pun"]
    assert [d.id for d in cities.order_by("pop").limit(2).get()] == ["how", "pun"]
    with pytest.raises(ValueError):
        cities.where("pop", "~", 1)


def test_listeners_can_reenter_the_database(db):
    todos = db.collection("todos")
    seen = []

    def on_open(docs):
        seen.append(len(docs))
        # Callbacks run after the engine lock is released: reading the
        # database from inside one must not deadlock.
        todos.get()

    unsubscribe = todos.where("done", "==", False).on_snapshot(on_open)
    doc_events = []
    unsub_doc = todos.document("t1").on_snapshot(lambda s: doc_events.append(s.exists))

    todos.document("t1").set({"done": False})
    todos.document("t2").set({"done": False})
    todos.document("t1").update({"done": True})
    db.collection("other").document("x").set({})

    assert seen == [0, 1, 2, 1]
    assert doc_events == [False, True, True]  # created, then updated
    unsubscribe()
    unsub_doc()
    todos.document("t3").set({"done": False})
    assert seen == [0, 1, 2, 1]


def test_sync_failures_keep_changes_pending(tmp_path):
    path = str(tmp_path / "db")
    db = Database(path)
    db.enable_sync("demo-test", emulator_host="127.0.0.1:1")
    db.collection("todos").document("a").set({"x": 1})
    db.collection("todos").document("b").delete()
    assert db.pending_count == 2
    with pytest.raises(RuntimeError):
        db.sync_now(["todos"])
    assert db.pending_count == 2
    db.close()

    db = Database(path)
    db.enable_sync("demo-test", emulator_host="127.0.0.1:1")
    assert db.pending_count == 2
    db.close()
