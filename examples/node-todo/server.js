// Offline-first todo app: FireLocal stores everything locally; every open
// browser tab updates live via onSnapshot + Server-Sent Events.
//
//   npm install && npm start          -> http://localhost:3000
//
// Optional sync (run two copies on different ports/dirs to watch them
// converge through the cloud):
//   FIRESTORE_EMULATOR_HOST=127.0.0.1:8080 FIREBASE_PROJECT_ID=demo-todo npm start
//   FIREBASE_PROJECT_ID=my-project FIREBASE_AUTH_TOKEN=... npm start

const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const { Database } = require('firelocal');

const PORT = Number(process.env.PORT || 3000);
const db = new Database(process.env.DATA_DIR || path.join(__dirname, 'data'));
const todos = db.collection('todos');

if (process.env.FIREBASE_PROJECT_ID) {
  db.enableSync({
    projectId: process.env.FIREBASE_PROJECT_ID,
    authToken: process.env.FIREBASE_AUTH_TOKEN,
    emulatorHost: process.env.FIRESTORE_EMULATOR_HOST,
  });
  db.startSync({
    collections: ['todos'],
    intervalMs: 5000,
    onError: (e) => console.warn('sync failed (will retry):', e.message),
  });
  console.log(`syncing with Firestore project ${process.env.FIREBASE_PROJECT_ID}`);
}

// Live updates: one listener, fanned out to every connected browser.
const clients = new Set();
let latest = [];
todos.orderBy('createdAt').onSnapshot((snap) => {
  latest = snap.docs.map((d) => ({ id: d.id, ...d.data() }));
  const msg = `data: ${JSON.stringify({ todos: latest, pending: db.pendingCount })}\n\n`;
  for (const res of clients) res.write(msg);
});

function readJson(req) {
  return new Promise((resolve, reject) => {
    let body = '';
    req.on('data', (c) => (body += c));
    req.on('end', () => {
      try {
        resolve(body ? JSON.parse(body) : {});
      } catch (e) {
        reject(e);
      }
    });
  });
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://localhost');
  try {
    if (req.method === 'GET' && url.pathname === '/') {
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      return fs.createReadStream(path.join(__dirname, 'index.html')).pipe(res);
    }
    if (req.method === 'GET' && url.pathname === '/events') {
      res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
      res.write(`data: ${JSON.stringify({ todos: latest, pending: db.pendingCount })}\n\n`);
      clients.add(res);
      req.on('close', () => clients.delete(res));
      return;
    }
    const m = url.pathname.match(/^\/todos(?:\/([A-Za-z0-9]+))?$/);
    if (m && req.method === 'POST' && !m[1]) {
      const { title } = await readJson(req);
      if (!title || typeof title !== 'string') throw new Error('title required');
      todos.add({ title: title.slice(0, 200), done: false, createdAt: Date.now() });
    } else if (m && req.method === 'PATCH' && m[1]) {
      const { done } = await readJson(req);
      todos.doc(m[1]).update({ done: Boolean(done) });
    } else if (m && req.method === 'DELETE' && m[1]) {
      todos.doc(m[1]).delete();
    } else {
      res.writeHead(404).end();
      return;
    }
    res.writeHead(204).end();
  } catch (e) {
    res.writeHead(400, { 'content-type': 'text/plain' }).end(String(e.message || e));
  }
});

server.listen(PORT, () => console.log(`todo app on http://localhost:${PORT}`));
process.on('SIGINT', () => {
  db.close();
  process.exit(0);
});
