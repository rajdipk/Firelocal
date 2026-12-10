'use strict';

// Firestore-style API over the native FireLocal engine.
//
//   const { Database, FieldValue } = require('firelocal');
//   const db = new Database('./data');
//   db.collection('users').doc('alice').set({ name: 'Alice', age: 30 });
//   const adults = db.collection('users').where('age', '>=', 18).orderBy('name').get();
//
// Local reads and writes are synchronous (they hit the local disk only).
// Network sync is asynchronous and never blocks the event loop.

const native = require('./index.js');

const OPS = {
  '==': 'Equal',
  '!=': 'NotEqual',
  '<': 'LessThan',
  '<=': 'LessThanOrEqual',
  '>': 'GreaterThan',
  '>=': 'GreaterThanOrEqual',
  in: 'In',
  'not-in': 'NotIn',
  'array-contains': 'ArrayContains',
  'array-contains-any': 'ArrayContainsAny',
};

function assertObject(data) {
  if (data === null || typeof data !== 'object' || Array.isArray(data)) {
    throw new TypeError('document data must be a plain object');
  }
}

function autoId() {
  const chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789';
  const bytes = require('crypto').randomBytes(20);
  let id = '';
  for (const b of bytes) id += chars[b % chars.length];
  return id;
}

function getField(data, path) {
  if (data == null) return undefined;
  if (Object.prototype.hasOwnProperty.call(data, path)) return data[path];
  let cur = data;
  for (const part of path.split('.')) {
    if (cur == null || typeof cur !== 'object') return undefined;
    cur = cur[part];
  }
  return cur;
}

/** Special values applied by `set()` / `update()` against the stored value. */
const FieldValue = Object.freeze({
  serverTimestamp: () => ({ type: 'ServerTimestamp' }),
  increment: (n) => ({ type: 'Increment', value: Math.trunc(n) }),
  arrayUnion: (...elements) => ({ type: 'ArrayUnion', value: elements }),
  arrayRemove: (...elements) => ({ type: 'ArrayRemove', value: elements }),
  delete: () => ({ type: 'Delete' }),
});

class DocumentSnapshot {
  constructor(ref, data) {
    this.ref = ref;
    this.id = ref.id;
    this.exists = data !== undefined;
    this._data = data;
  }
  /** The document's fields, or `undefined` when it does not exist. */
  data() {
    return this._data === undefined ? undefined : structuredClone(this._data);
  }
  /** One field; dots address nested fields (`'address.city'`). */
  get(field) {
    return getField(this._data, field);
  }
}

class QuerySnapshot {
  constructor(docs) {
    this.docs = docs;
    this.size = docs.length;
    this.empty = docs.length === 0;
  }
  forEach(fn) {
    this.docs.forEach(fn);
  }
}

class Query {
  constructor(db, collection, q) {
    this._db = db;
    this._collection = collection;
    this._q = q || { collection, filters: [], order_by: [], limit: null, offset: 0 };
  }
  _with(change) {
    return new Query(this._db, this._collection, { ...this._q, ...change });
  }
  /** Filter: `==`, `!=`, `<`, `<=`, `>`, `>=`, `in`, `not-in`, `array-contains`, `array-contains-any`. */
  where(field, op, value) {
    const native = OPS[op];
    if (!native) throw new Error(`unknown query operator '${op}'`);
    return this._with({ filters: [...this._q.filters, { field, op: native, value }] });
  }
  orderBy(field, direction = 'asc') {
    const d = String(direction).toLowerCase();
    if (d !== 'asc' && d !== 'desc') throw new Error(`unknown sort direction '${direction}'`);
    return this._with({
      order_by: [...this._q.order_by, { field, direction: d === 'asc' ? 'Ascending' : 'Descending' }],
    });
  }
  limit(n) {
    return this._with({ limit: n });
  }
  offset(n) {
    return this._with({ offset: n });
  }
  _snapshot(json) {
    return new QuerySnapshot(
      JSON.parse(json).map((d) => new DocumentSnapshot(this._db.doc(d.path), d.data)),
    );
  }
  get() {
    return this._snapshot(this._db._native.runQuery(JSON.stringify(this._q)));
  }
  /** Calls `onNext(QuerySnapshot)` now and whenever the result changes. Returns an unsubscribe function. */
  onSnapshot(onNext) {
    const id = this._db._native.listen(JSON.stringify(this._q), (json) => onNext(this._snapshot(json)));
    let active = true;
    return () => {
      if (active) {
        active = false;
        try {
          this._db._native.unlisten(id);
        } catch (_) {
          // database already closed
        }
      }
    };
  }
}

class CollectionReference extends Query {
  constructor(db, path) {
    super(db, path);
    this.path = path;
    this.id = path.split('/').pop();
  }
  doc(id = autoId()) {
    return new DocumentReference(this._db, `${this.path}/${id}`);
  }
  /** Create a document with an auto-generated id. */
  add(data) {
    const ref = this.doc();
    ref.set(data);
    return ref;
  }
}

class DocumentReference {
  constructor(db, path) {
    this._db = db;
    this.path = path;
    this.id = path.split('/').pop();
  }
  get parent() {
    return new CollectionReference(this._db, this.path.split('/').slice(0, -1).join('/'));
  }
  collection(id) {
    return new CollectionReference(this._db, `${this.path}/${id}`);
  }
  get() {
    const raw = this._db._native.get(this.path);
    return new DocumentSnapshot(this, raw == null ? undefined : JSON.parse(raw));
  }
  /** Create or overwrite. FieldValue sentinels are applied. */
  set(data) {
    assertObject(data);
    this._db._native.set(this.path, JSON.stringify(data));
  }
  /** Merge top-level fields into an existing document; throws if it does not exist. */
  update(data) {
    assertObject(data);
    this._db._native.update(this.path, JSON.stringify(data));
  }
  delete() {
    this._db._native.delete(this.path);
  }
  /** Calls `onNext(DocumentSnapshot)` now and whenever this document changes. */
  onSnapshot(onNext) {
    let last;
    return this.parent.onSnapshot((snap) => {
      const doc = snap.docs.find((d) => d.ref.path === this.path);
      const key = doc ? JSON.stringify(doc._data) : '';
      if (key !== last) {
        last = key;
        onNext(doc || new DocumentSnapshot(this, undefined));
      }
    });
  }
}

class WriteBatch {
  constructor(db) {
    this._db = db;
    this._batch = db._native.batch();
  }
  set(ref, data) {
    assertObject(data);
    this._batch.set(ref.path, JSON.stringify(data));
    return this;
  }
  delete(ref) {
    this._batch.delete(ref.path);
    return this;
  }
  /** Apply every operation atomically. */
  commit() {
    this._db._native.commitBatch(this._batch);
  }
}

class Database {
  /** Open (or create) a database in directory `path`. */
  constructor(path) {
    this._native = new native.FireLocal(path);
  }
  collection(path) {
    return new CollectionReference(this, path.replace(/^\/+|\/+$/g, ''));
  }
  doc(path) {
    return new DocumentReference(this, path.replace(/^\/+|\/+$/g, ''));
  }
  batch() {
    return new WriteBatch(this);
  }
  /** Load Firestore-style security rules (a supported subset). */
  loadRules(rules) {
    this._native.loadRules(rules);
  }

  /**
   * Sync with Cloud Firestore or the Firestore emulator.
   * Options: { projectId, databaseId?, authToken?, emulatorHost?, conflictResolution? }.
   * Local changes are tracked from this call on, so call it before writing.
   */
  enableSync(options) {
    this._native.enableFirestoreSync(options);
  }
  /** Push pending changes, then pull `collections`. Resolves with a report. */
  syncNow(collections = []) {
    return this._native.syncNow(collections);
  }
  /**
   * Sync every `intervalMs` (default 30s). Returns a `stop()` function.
   * Errors (e.g. offline) are passed to `onError` and retried next tick.
   */
  startSync({ collections = [], intervalMs = 30000, onError, onSync } = {}) {
    let running = false;
    const tick = async () => {
      if (running) return;
      running = true;
      try {
        const report = await this.syncNow(collections);
        if (onSync) onSync(report);
      } catch (e) {
        if (onError) onError(e);
      } finally {
        running = false;
      }
    };
    tick();
    const timer = setInterval(tick, intervalMs);
    if (timer.unref) timer.unref();
    return () => clearInterval(timer);
  }
  /** Queue existing documents written before sync was enabled. */
  markCollectionPending(collection) {
    return this._native.markCollectionPending(collection);
  }
  /** Local changes not yet pushed. */
  get pendingCount() {
    return this._native.pendingCount();
  }

  flush() {
    this._native.flush();
  }
  compact() {
    return this._native.compact();
  }
  /** Flush and release the database (required before deleting its directory). */
  close() {
    this._native.close();
  }
}

module.exports = {
  Database,
  FieldValue,
  CollectionReference,
  DocumentReference,
  DocumentSnapshot,
  Query,
  QuerySnapshot,
  WriteBatch,
  /** The low-level native binding (string-keyed put/get/delete). */
  native,
};
