'use strict';
// Tests for the Firestore-style API (firestore.js). Run: node test/api.test.js

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { Database, FieldValue } = require('..');

const tick = () => new Promise((r) => setImmediate(r));

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'firelocal-js-'));
  const db = new Database(dir);
  try {
    // --- CRUD -------------------------------------------------------------
    const users = db.collection('users');
    users.doc('alice').set({ name: 'Alice', age: 30, tags: ['a'] });
    let snap = users.doc('alice').get();
    assert.equal(snap.exists, true);
    assert.equal(snap.id, 'alice');
    assert.deepEqual(snap.data(), { name: 'Alice', age: 30, tags: ['a'] });

    users.doc('alice').update({
      age: FieldValue.increment(1),
      tags: FieldValue.arrayUnion('b'),
      name: FieldValue.delete(),
    });
    assert.deepEqual(users.doc('alice').get().data(), { age: 31, tags: ['a', 'b'] });
    assert.throws(() => users.doc('ghost').update({ x: 1 }));
    assert.equal(users.doc('ghost').get().exists, false);

    const bob = users.add({ name: 'Bob', age: 17 });
    assert.equal(bob.id.length, 20);
    assert.equal(users.get().size, 2);

    const post = users.doc('alice').collection('posts').doc('p1');
    post.set({ title: 'hi' });
    assert.equal(post.parent.path, 'users/alice/posts');
    assert.equal(users.get().size, 2, 'subcollections are not listed');

    // --- Queries ----------------------------------------------------------
    const cities = db.collection('cities');
    const batch = db.batch();
    for (const [id, pop, state] of [['kol', 15, 'WB'], ['how', 1, 'WB'], ['pun', 7, 'MH']]) {
      batch.set(cities.doc(id), { pop, state });
    }
    batch.commit();
    const wb = cities.where('state', '==', 'WB').orderBy('pop', 'desc').get();
    assert.deepEqual(wb.docs.map((d) => d.id), ['kol', 'how']);
    const top = cities.orderBy('pop', 'desc').limit(1).get();
    assert.equal(top.docs[0].id, 'kol');
    assert.throws(() => cities.where('pop', '~', 1));

    // --- Listeners (delivered asynchronously on the event loop) -----------
    const sizes = [];
    const unsub = cities.where('state', '==', 'MH').onSnapshot((s) => sizes.push(s.size));
    const docEvents = [];
    const unsubDoc = cities.doc('mum').onSnapshot((d) => docEvents.push(d.exists));
    await tick();
    cities.doc('mum').set({ pop: 21, state: 'MH' });
    cities.doc('kol').update({ pop: 16 }); // irrelevant to both listeners
    await tick();
    cities.doc('mum').delete();
    await tick();
    await tick();
    assert.deepEqual(sizes, [1, 2, 1]);
    assert.deepEqual(docEvents, [false, true, false]);
    unsub();
    unsubDoc();

    // --- Sync: failures leave changes pending, never block ----------------
    const dir2 = fs.mkdtempSync(path.join(os.tmpdir(), 'firelocal-js-sync-'));
    const db2 = new Database(dir2);
    db2.enableSync({ projectId: 'demo-test', emulatorHost: '127.0.0.1:1' });
    db2.collection('todos').doc('t1').set({ done: false });
    db2.collection('todos').doc('t2').delete();
    assert.equal(db2.pendingCount, 2);
    await assert.rejects(db2.syncNow(['todos']));
    assert.equal(db2.pendingCount, 2);
    db2.close();
    const reopened = new Database(dir2);
    reopened.enableSync({ projectId: 'demo-test', emulatorHost: '127.0.0.1:1' });
    assert.equal(reopened.pendingCount, 2, 'pending changes survive restart');
    reopened.close();
    fs.rmSync(dir2, { recursive: true, force: true });

    console.log('firestore API tests passed');
  } finally {
    db.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
