// Run: node --test clients/fauxql/
// Uses an in-memory stand-in for a chassis document's routes (POST blob,
// POST doc/<key>, GET doc?prefix=&inline=1), keyed and decoded the way
// chassis does it: the key in a path is taken literally, the prefix
// query is percent-decoded.
const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');
const FauxQL = require('./fauxql.js');

function fakeChassis({ writable = true } = {}) {
  const blobs = new Map();
  const doc = new Map();
  const respond = (status, body) => ({
    ok: status < 300,
    status,
    json: async () => body,
    text: async () => (typeof body === 'string' ? body : JSON.stringify(body)),
  });
  async function fetch(url, init = {}) {
    const u = new URL(url, 'http://chassis.test/');
    const path = u.pathname.replace(/^\//, '');
    const method = init.method || 'GET';
    if (method === 'POST' && !writable) return respond(404, 'not found');
    if (method === 'POST' && path === 'blob') {
      const bytes = Buffer.from(init.body ?? '');
      const hash = crypto.createHash('sha256').update(bytes).digest('hex');
      blobs.set(hash, bytes);
      return respond(200, { hash, size: bytes.length });
    }
    if (method === 'POST' && path.startsWith('doc/')) {
      const key = path.slice(4);
      const { hash } = JSON.parse(init.body);
      if (!blobs.has(hash)) return respond(400, 'no such blob');
      doc.set(key, hash);
      return respond(200, { key, hash });
    }
    if (method === 'GET' && path === 'doc') {
      const prefix = u.searchParams.get('prefix') || '';
      const out = [...doc.keys()].filter((k) => k.startsWith(prefix)).sort()
        .map((key) => ({ key, hash: doc.get(key), content: blobs.get(doc.get(key)).toString('utf8') }));
      return respond(200, out);
    }
    return respond(404, 'not found');
  }
  return { fetch, doc, blobs };
}

function database(options) {
  const chassis = fakeChassis(options);
  const db = new FauxQL.Database((path) => `http://chassis.test/${path}`, { fetch: chassis.fetch });
  return { db, chassis };
}

async function seeded() {
  const { db, chassis } = database();
  await db.query('CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER, city TEXT, active BOOLEAN DEFAULT TRUE)');
  await db.query(
    `INSERT INTO users (id, name, age, city) VALUES
       (1, 'Ana', 34, 'Oakland'), (2, 'Ben', 27, 'Berkeley'), (3, 'Cy', NULL, 'Oakland'),
       (4, 'Dee', 41, 'Guadalajara'), (5, 'Eve', 27, 'Berkeley')`,
  );
  return { db, chassis };
}

test('create, insert and select everything', async () => {
  const { db } = await seeded();
  const rows = await db.query('SELECT * FROM users ORDER BY id');
  assert.equal(rows.length, 5);
  assert.deepEqual(rows[0], { id: 1, name: 'Ana', age: 34, city: 'Oakland', active: true });
  assert.equal(rows[2].age, null);
  assert.deepEqual(await db.tables(), ['users']);
});

test('where, comparisons, null logic, like, in, between', async () => {
  const { db } = await seeded();
  const names = async (where, params = []) =>
    (await db.query(`SELECT name FROM users WHERE ${where} ORDER BY name`, params)).map((r) => r.name);
  assert.deepEqual(await names('age > 30'), ['Ana', 'Dee']);
  assert.deepEqual(await names('age IS NULL'), ['Cy']);
  assert.deepEqual(await names('NOT age > 30'), ['Ben', 'Eve']); // NULL stays unknown
  assert.deepEqual(await names("city = 'Oakland' AND (age < 40 OR age IS NULL)"), ['Ana', 'Cy']);
  assert.deepEqual(await names("name LIKE 'd%'"), ['Dee']);
  assert.deepEqual(await names("city NOT IN ('Oakland', 'Berkeley')"), ['Dee']);
  assert.deepEqual(await names('age BETWEEN ? AND ?', [27, 34]), ['Ana', 'Ben', 'Eve']);
  assert.deepEqual(await names('active'), ['Ana', 'Ben', 'Cy', 'Dee', 'Eve']);
  assert.deepEqual(await names('id = ?', [3]), ['Cy']);
});

test('group by, aggregates, aliases, order by an alias, limit and offset', async () => {
  const { db } = await seeded();
  const byCity = await db.query(
    'SELECT city, COUNT(*) AS n, AVG(age) AS avg_age, MAX(age) FROM users GROUP BY city ORDER BY n DESC, city',
  );
  assert.deepEqual(byCity, [
    { city: 'Berkeley', n: 2, avg_age: 27, 'MAX(age)': 27 },
    { city: 'Oakland', n: 2, avg_age: 34, 'MAX(age)': 34 },
    { city: 'Guadalajara', n: 1, avg_age: 41, 'MAX(age)': 41 },
  ]);
  assert.deepEqual(await db.query('SELECT COUNT(*) AS n, SUM(age) AS total FROM users'), [{ n: 5, total: 129 }]);
  assert.deepEqual(await db.query("SELECT COUNT(*) AS n FROM users WHERE city = 'Nowhere'"), [{ n: 0 }]);
  const page = await db.query('SELECT name FROM users ORDER BY age DESC, name LIMIT 2 OFFSET 1');
  assert.deepEqual(page.map((r) => r.name), ['Ana', 'Ben']);
  const nullsFirst = await db.query('SELECT name FROM users ORDER BY age LIMIT 1');
  assert.equal(nullsFirst[0].name, 'Cy');
  assert.deepEqual(await db.query('SELECT DISTINCT city FROM users ORDER BY city'),
    [{ city: 'Berkeley' }, { city: 'Guadalajara' }, { city: 'Oakland' }]);
  assert.deepEqual(await db.query("SELECT UPPER(name) || '!' AS shout, age * 2 AS twice FROM users WHERE id = 2"),
    [{ shout: 'BEN!', twice: 54 }]);
});

test('update and delete', async () => {
  const { db } = await seeded();
  assert.deepEqual(await db.query("UPDATE users SET age = age + 1 WHERE city = 'Berkeley'"), { changes: 2 });
  assert.deepEqual((await db.query("SELECT age FROM users WHERE city = 'Berkeley'")).map((r) => r.age), [28, 28]);
  assert.deepEqual(await db.query('DELETE FROM users WHERE age IS NULL'), { changes: 1 });
  assert.equal((await db.query('SELECT COUNT(*) AS n FROM users'))[0].n, 4);
  // Changing a primary key moves the row.
  await db.query('UPDATE users SET id = 10 WHERE id = 1');
  assert.deepEqual((await db.query('SELECT id FROM users ORDER BY id')).map((r) => r.id), [2, 4, 5, 10]);
  await assert.rejects(db.query('UPDATE users SET id = 2 WHERE id = 4'), /already exists/);
});

test('primary keys, types, NOT NULL and defaults are enforced', async () => {
  const { db } = await seeded();
  await assert.rejects(db.query("INSERT INTO users (id, name) VALUES (1, 'Dup')"), /already exists/);
  await db.query("INSERT OR REPLACE INTO users (id, name) VALUES (1, 'Ana 2')");
  assert.equal((await db.query('SELECT name FROM users WHERE id = 1'))[0].name, 'Ana 2');
  await assert.rejects(db.query("INSERT INTO users (id, name, age) VALUES (9, 'X', 'old')"), /INTEGER/);
  await assert.rejects(db.query('INSERT INTO users (id) VALUES (9)'), /name can't be NULL/);
  await db.query("INSERT INTO users (id, name, age, active) VALUES ('9', 'Nine', '50', 'false')");
  assert.deepEqual((await db.query('SELECT * FROM users WHERE id = 9'))[0],
    { id: 9, name: 'Nine', age: 50, city: null, active: false });
  await assert.rejects(db.query('SELECT nope FROM users'), /no such column: nope/);
  await assert.rejects(db.query('SELECT * FROM nope'), /no such table: nope/);
  await assert.rejects(db.query('SELECT * FROM users WHERE id = ?'), /parameters/);
});

test('tables without a primary key get generated row ids', async () => {
  const { db } = database();
  await db.query('CREATE TABLE log (msg TEXT, ts INTEGER)');
  await db.query("INSERT INTO log VALUES ('a', 1), ('a', 1)");
  assert.equal((await db.query('SELECT COUNT(*) AS n FROM log'))[0].n, 2);
  await db.query("DELETE FROM log WHERE msg = 'a'");
  assert.equal((await db.query('SELECT COUNT(*) AS n FROM log'))[0].n, 0);
});

test('keys are URL-safe for any primary key, and quotes and comments parse', async () => {
  const { db, chassis } = database();
  await db.query('CREATE TABLE notes (slug TEXT PRIMARY KEY, body TEXT)');
  const odd = "a/b c?%&~é'\"";
  await db.query('INSERT INTO notes VALUES (?, ?) -- a comment', [odd, "it's"]);
  assert.deepEqual(await db.query("SELECT body FROM notes WHERE slug = ?", [odd]), [{ body: "it's" }]);
  for (const key of chassis.doc.keys()) assert.match(key, /^[A-Za-z0-9_.\-~/]+$/);
  assert.deepEqual(await db.query("SELECT 'x''y' AS q FROM notes"), [{ q: "x'y" }]);
});

test('drop table and if [not] exists', async () => {
  const { db } = await seeded();
  await db.query('CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY)');
  await assert.rejects(db.query('CREATE TABLE users (id INTEGER)'), /already exists/);
  assert.deepEqual(await db.query('DROP TABLE users'), { changes: 5 });
  assert.deepEqual(await db.tables(), []);
  await assert.rejects(db.query('SELECT * FROM users'), /no such table/);
  await db.query('DROP TABLE IF EXISTS users');
  // A re-created table starts empty: the old rows were tombstoned.
  await db.query('CREATE TABLE users (id INTEGER PRIMARY KEY)');
  assert.deepEqual(await db.query('SELECT * FROM users'), []);
});

test('rows written by others are untrusted: junk is skipped or nulled', async () => {
  const { db, chassis } = await seeded();
  const put = (key, text) => {
    const hash = crypto.createHash('sha256').update(text).digest('hex');
    chassis.blobs.set(hash, Buffer.from(text));
    chassis.doc.set(key, hash);
  };
  put('fauxql/users/99', 'not json');
  put('fauxql/users/98', '[1,2,3]');
  put('fauxql/users/97', JSON.stringify({ id: 97, name: 'Zed', age: 'lots', extra: '<script>' }));
  const rows = await db.query('SELECT * FROM users WHERE id = 97');
  assert.deepEqual(rows, [{ id: 97, name: 'Zed', age: null, city: null, active: null }]);
  assert.equal((await db.query('SELECT COUNT(*) AS n FROM users'))[0].n, 6);
});

test('a read-only copy says so', async () => {
  const { db, chassis } = await seeded();
  const readOnly = new FauxQL.Database((p) => `http://chassis.test/${p}`, {
    fetch: (url, init = {}) => (init.method === 'POST' ? fakeChassis({ writable: false }).fetch(url, init) : chassis.fetch(url, init)),
  });
  assert.equal((await readOnly.query('SELECT COUNT(*) AS n FROM users'))[0].n, 5);
  await assert.rejects(readOnly.query("INSERT INTO users (id, name) VALUES (6, 'F')"), /read-only copy/);
});

test('parse errors are clear', () => {
  assert.throws(() => FauxQL.parse('SELEC * FROM t'), /expected a statement/);
  assert.throws(() => FauxQL.parse("SELECT * FROM t WHERE a = 'x"), /unterminated string/);
  assert.throws(() => FauxQL.parse('SELECT * FROM t WHERE'), /unexpected the end/);
  assert.throws(() => FauxQL.parse('SELECT * FROM a JOIN b'), /after the statement/);
});
