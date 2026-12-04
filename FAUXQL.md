# fauxql: SQL on a chassis document

fauxql lets an app keep its data in tables and query them with a small
subset of SQL, stored in an ordinary chassis document. It is one
dependency-free file, [`clients/fauxql/fauxql.js`](clients/fauxql/fauxql.js),
that runs in the browser and in Node. Read [APP-DATA.md](APP-DATA.md) first:
which document a database lives in decides who can write it, exactly as
for any other app data.

```html
<script src="fauxql.js"></script>
<!-- type="module" so await works at the top level; a plain <script>
     needs the calls inside an async function instead. -->
<script type="module">
  // The app's own document (see API.md's URLs section for apiUrl).
  const db = new FauxQL.Database(apiUrl);

  await db.query(`CREATE TABLE IF NOT EXISTS posts (
    id TEXT PRIMARY KEY, author TEXT NOT NULL, score INTEGER DEFAULT 0, body TEXT)`);
  await db.query('INSERT INTO posts (id, author, body) VALUES (?, ?, ?)', [id, author, body]);
  const top = await db.query(
    'SELECT author, COUNT(*) AS posts, SUM(score) AS score FROM posts GROUP BY author ORDER BY score DESC LIMIT 10');
</script>
```

An app ships `fauxql.js` in its own files, like any other script: copy
`clients/fauxql/fauxql.js` next to its `index.html` and load it with a
relative `<script src="fauxql.js">`, which works on any mount. Chassis
doesn't serve a copy of its own, so the version an app uses is the one it
shipped. (Apps made with create-app get it automatically.) `query`
returns an array of row objects for `SELECT`, and `{changes}` for
everything else. Always pass values as `?` parameters rather than
building them into the SQL text.

**Module format.** In a browser, `fauxql.js` is a classic script that
defines the global `FauxQL`. In Node it is CommonJS
(`module.exports`); there is no ES module export. In Node 18 or later
(which has `fetch`), against a chassis on this machine:

```js
const FauxQL = require('./fauxql.js');

const namespace = '<namespace of the database document>';
const db = new FauxQL.Database(
  (path) => `http://127.0.0.1:4919/documents/${namespace}/${path}`);

(async () => {
  console.log(await db.query('SELECT COUNT(*) AS n FROM posts'));
})();
```

From an ES module, load it with `createRequire` from `node:module`. Pass
`{fetch}` as the second argument to `Database` to use another HTTP client.

## Which document

`new FauxQL.Database(url)` takes a function from a route path to a URL
in the database's document:

| Database for | Pass | Who can write |
|---|---|---|
| The owners' data (content, settings) | `apiUrl` | Chassis holding the app's write ticket |
| Data visitors write | `(p) => documentsUrl(namespace, p)`, with `namespace` from APP-DATA.md's `sharedDoc` | Every chassis that joined the shared document from its pointer |

A database can share a document with other data: fauxql only uses keys
starting `fauxql/` and `fauxql.schema/`. On a chassis with a read-only
copy, reads work and writes fail with "it has a read-only copy".

## The SQL

| Statement | Form |
|---|---|
| Create | `CREATE TABLE [IF NOT EXISTS] t (col TYPE [PRIMARY KEY] [NOT NULL] [DEFAULT v], ...)` |
| Drop | `DROP TABLE [IF EXISTS] t` |
| Insert | `INSERT [OR REPLACE] INTO t [(cols)] VALUES (...), (...)` |
| Select | `SELECT [DISTINCT] * \| expr [AS name], ... FROM t [WHERE e] [GROUP BY e, ...] [ORDER BY e [ASC\|DESC], ...] [LIMIT n [OFFSET m]]` |
| Update | `UPDATE t SET col = e, ... [WHERE e]` |
| Delete | `DELETE FROM t [WHERE e]` |

- **Types:** `TEXT`, `INTEGER`, `REAL`, `BOOLEAN`, and common aliases
  (`VARCHAR(n)`, `INT`, `FLOAT`, `BOOL`...). Values are converted the way
  SQLite's type affinity does: `'42'` into an `INTEGER` column is 42, and a
  value that can't convert is an error. One `PRIMARY KEY` column at most; a
  table without one gets a hidden generated row id.
- **Expressions:** literals (`'text'`, numbers, `NULL`, `TRUE`, `FALSE`),
  `?` parameters, columns, `+ - * / %`, `||` (concatenate), `= != <> <
  <= > >=`, `AND OR NOT`, `IS [NOT] NULL`, `[NOT] LIKE` (`%` and `_`, case
  insensitive), `[NOT] IN (...)`, `[NOT] BETWEEN a AND b`. `NULL` follows
  SQL's three-valued logic.
- **Functions:** `COUNT(*)`, `COUNT SUM AVG MIN MAX`, `LOWER UPPER LENGTH
  TRIM ABS ROUND SUBSTR COALESCE IFNULL`.
- **Ordering:** `NULL` sorts first ascending, numbers before text, as in
  SQLite. `ORDER BY` may name a select alias.
- **Not supported:** joins, subqueries, transactions, indexes,
  `ALTER TABLE`, `UNIQUE`, foreign keys. Query two tables and combine
  them in JavaScript for now.

`db.tables()` lists the tables.

## How it's stored

| Key | Holds |
|---|---|
| `fauxql.schema/<table>` | `{columns: [{name, type, notNull, default}], primaryKey}` |
| `fauxql/<table>/<key>` | The row as JSON text. `<key>` is the primary key (or the generated row id), with letters, digits and `_.-` kept and every other byte written `~XX`, so keys pass through reverse proxies unchanged |

A deleted row (and a dropped table's schema) is overwritten with `null`
rather than removed, because a chassis can only remove entries it wrote
itself, while any writer can overwrite one. Deleted rows therefore still
take a key each; that's what lets a deletion sync to every copy.

## What it can't promise

fauxql inherits a chassis document's behavior; it adds no coordination.

- **No transactions.** A statement writes its rows one at a time. If it
  fails partway (the chassis restarts, the network drops), the rows
  written so far stay written.
- **Lost updates.** `UPDATE t SET n = n + 1` reads, computes and writes. Two
  chassis doing it at once can both read 5 and both write 6. For counters
  and votes, insert one row per event and `COUNT` them instead.
- **Primary keys are checked, not guaranteed.** An insert checks the key
  isn't taken, but two chassis inserting the same key at the same moment
  both succeed, and the later write wins. Generate keys that can't clash
  (a time plus randomness, or the writer's own id) when several chassis
  insert.
- **Writes take seconds to reach other chassis.** Poll to see others'
  changes.
- **Every query reads the whole table.** There are no indexes: a `SELECT`
  lists the table's rows and filters them in JavaScript. Hundreds to a few
  thousand small rows are fine; much more and you want the optimizations
  below.
- **Rows from a shared document are untrusted.** Anyone with its write
  ticket can write anything under `fauxql/`. fauxql converts each row to
  the table's columns and types on read, dropping anything that doesn't
  fit (a malformed row reads as `NULL`s or is skipped), but values are
  still whatever someone wrote: escape them before showing them.

## Testing

`node --test clients/fauxql/fauxql.test.js` runs the tests against an
in-memory stand-in for a chassis document. fauxql was also run live: one
chassis created a throwaway database and wrote to it; a second joined it
with a read ticket, read the same rows, and had its write refused.

## Optimizing later

All text for now, as a first version. Likely next steps, in order of
payoff:

- **Primary-key lookups.** `WHERE id = ?` could fetch the one key instead
  of the table.
- **Indexes.** Entries like `fauxql.index/<table>/<column>/<value>/<key>`
  would let `WHERE col = ?` and `ORDER BY col` read only what they need,
  at the cost of an extra write per indexed column.
- **Incremental reads.** Cache rows by key with their hashes, list the
  table without `inline=1`, and download only rows whose hash changed.
- **A server-side query route** in chassis itself, so a query doesn't ship
  the table to the page.
