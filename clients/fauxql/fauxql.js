// fauxql: a small subset of SQL on a chassis document.
//
// A database is one chassis document. Each table is a schema entry,
// `fauxql.schema/<table>`, and each row an entry, `fauxql/<table>/<key>`,
// holding the row as JSON text. Everything is text for now; nothing is
// indexed, so a query reads its table's rows and filters them here.
//
// Supported:
//   CREATE TABLE [IF NOT EXISTS] t (col TYPE [PRIMARY KEY] [NOT NULL] [DEFAULT v], ...)
//   DROP TABLE [IF EXISTS] t
//   INSERT [OR REPLACE] INTO t [(cols)] VALUES (...), (...)
//   SELECT [DISTINCT] * | expr [AS name], ... FROM t [WHERE e] [GROUP BY e, ...]
//          [ORDER BY e [ASC|DESC], ...] [LIMIT n [OFFSET m]]
//   UPDATE t SET col = e, ... [WHERE e]
//   DELETE FROM t [WHERE e]
// Types: TEXT, INTEGER, REAL, BOOLEAN (and common aliases). Expressions:
// literals, ? parameters, columns, + - * / % ||, comparisons, AND OR NOT,
// IS [NOT] NULL, [NOT] LIKE, [NOT] IN (...), [NOT] BETWEEN, and functions
// COUNT SUM AVG MIN MAX (aggregates), LOWER UPPER LENGTH ABS COALESCE
// IFNULL ROUND SUBSTR TRIM.
// Not supported: joins, subqueries, transactions, indexes, ALTER TABLE.
//
// There is no compare-and-swap in a chassis document, so there are no
// transactions: each row is written on its own, two writers to the same
// row keep only the later write, and a primary-key clash between two
// chassis writing at the same moment isn't caught. See FAUXQL.md.
//
// Use in a page:  <script src="fauxql.js"></script>  ->  window.FauxQL
// Use in Node:    const FauxQL = require('./fauxql.js')
(function (root, factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else root.FauxQL = factory();
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';

  const SCHEMA_PREFIX = 'fauxql.schema/';
  const ROW_PREFIX = 'fauxql/';
  const IDENT = /^[A-Za-z_][A-Za-z0-9_]*$/;

  class FauxQLError extends Error {}
  const fail = (message) => { throw new FauxQLError(message); };

  // ------------------------------------------------------------ tokenizer

  const KEYWORDS = new Set(('SELECT DISTINCT FROM WHERE GROUP BY ORDER ASC DESC LIMIT OFFSET INSERT OR ' +
    'REPLACE INTO VALUES UPDATE SET DELETE CREATE TABLE DROP IF NOT EXISTS PRIMARY KEY NULL DEFAULT ' +
    'AND IS LIKE IN BETWEEN AS TRUE FALSE').split(' '));

  function tokenize(sql) {
    const tokens = [];
    let i = 0;
    while (i < sql.length) {
      const c = sql[i];
      if (/\s/.test(c)) { i++; continue; }
      if (c === '-' && sql[i + 1] === '-') { while (i < sql.length && sql[i] !== '\n') i++; continue; }
      if (c === "'") {
        let value = '';
        i++;
        for (;;) {
          if (i >= sql.length) fail('unterminated string');
          if (sql[i] === "'") {
            if (sql[i + 1] === "'") { value += "'"; i += 2; continue; }
            i++; break;
          }
          value += sql[i++];
        }
        tokens.push({ type: 'string', value });
        continue;
      }
      if (c === '"' || c === '`') {
        const end = sql.indexOf(c, i + 1);
        if (end < 0) fail('unterminated quoted name');
        tokens.push({ type: 'ident', value: sql.slice(i + 1, end) });
        i = end + 1;
        continue;
      }
      if (/[0-9]/.test(c) || (c === '.' && /[0-9]/.test(sql[i + 1] || ''))) {
        const m = /^[0-9]*\.?[0-9]+(?:[eE][+-]?[0-9]+)?|^[0-9]+\.?/.exec(sql.slice(i));
        tokens.push({ type: 'number', value: Number(m[0]) });
        i += m[0].length;
        continue;
      }
      if (/[A-Za-z_]/.test(c)) {
        const m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(sql.slice(i));
        const upper = m[0].toUpperCase();
        tokens.push(KEYWORDS.has(upper) ? { type: 'kw', value: upper } : { type: 'ident', value: m[0] });
        i += m[0].length;
        continue;
      }
      const two = sql.slice(i, i + 2);
      if (['<=', '>=', '!=', '<>', '||', '=='].includes(two)) {
        tokens.push({ type: 'op', value: two === '<>' ? '!=' : two === '==' ? '=' : two });
        i += 2;
        continue;
      }
      if ('=<>+-*/%(),;?.'.includes(c)) { tokens.push({ type: 'op', value: c }); i++; continue; }
      fail(`unexpected character ${JSON.stringify(c)}`);
    }
    tokens.push({ type: 'end' });
    return tokens;
  }

  // ------------------------------------------------------------ parser

  const TYPES = {
    TEXT: 'TEXT', VARCHAR: 'TEXT', CHAR: 'TEXT', STRING: 'TEXT', CLOB: 'TEXT',
    INTEGER: 'INTEGER', INT: 'INTEGER', BIGINT: 'INTEGER', SMALLINT: 'INTEGER',
    REAL: 'REAL', FLOAT: 'REAL', DOUBLE: 'REAL', NUMERIC: 'REAL', DECIMAL: 'REAL',
    BOOLEAN: 'BOOLEAN', BOOL: 'BOOLEAN',
  };
  const AGGREGATES = new Set(['COUNT', 'SUM', 'AVG', 'MIN', 'MAX']);

  function parse(sql) {
    const tokens = tokenize(sql);
    let pos = 0;
    let params = 0;
    const peek = (o = 0) => tokens[pos + o];
    const next = () => tokens[pos++];
    const isKw = (kw, o = 0) => peek(o).type === 'kw' && peek(o).value === kw;
    const isOp = (op, o = 0) => peek(o).type === 'op' && peek(o).value === op;
    const acceptKw = (kw) => (isKw(kw) ? (pos++, true) : false);
    const acceptOp = (op) => (isOp(op) ? (pos++, true) : false);
    const describe = (t) => (t.type === 'end' ? 'the end' : JSON.stringify(String(t.value)));
    const expectKw = (kw) => { if (!acceptKw(kw)) fail(`expected ${kw}, found ${describe(peek())}`); };
    const expectOp = (op) => { if (!acceptOp(op)) fail(`expected "${op}", found ${describe(peek())}`); };
    function name() {
      const t = next();
      if (t.type !== 'ident') fail(`expected a name, found ${describe(t)}`);
      return t.value;
    }
    function list(item) {
      const out = [item()];
      while (acceptOp(',')) out.push(item());
      return out;
    }

    // Expressions, lowest precedence first.
    function expr() { return or(); }
    function or() {
      let left = and();
      while (acceptKw('OR')) left = { k: 'or', left, right: and() };
      return left;
    }
    function and() {
      let left = not();
      while (acceptKw('AND')) left = { k: 'and', left, right: not() };
      return left;
    }
    function not() {
      if (acceptKw('NOT')) return { k: 'not', e: not() };
      return comparison();
    }
    function comparison() {
      const left = additive();
      if (peek().type === 'op' && ['=', '!=', '<', '<=', '>', '>='].includes(peek().value)) {
        return { k: 'cmp', op: next().value, left, right: additive() };
      }
      if (acceptKw('IS')) {
        const negate = acceptKw('NOT');
        expectKw('NULL');
        return { k: 'isnull', e: left, negate };
      }
      const negate = isKw('NOT') && (isKw('LIKE', 1) || isKw('IN', 1) || isKw('BETWEEN', 1)) ? (pos++, true) : false;
      if (acceptKw('LIKE')) return { k: 'like', e: left, pattern: additive(), negate };
      if (acceptKw('IN')) {
        expectOp('(');
        const items = list(expr);
        expectOp(')');
        return { k: 'in', e: left, items, negate };
      }
      if (acceptKw('BETWEEN')) {
        const low = additive();
        expectKw('AND');
        return { k: 'between', e: left, low, high: additive(), negate };
      }
      if (negate) fail('expected LIKE, IN or BETWEEN after NOT');
      return left;
    }
    function additive() {
      let left = multiplicative();
      while (peek().type === 'op' && ['+', '-', '||'].includes(peek().value)) {
        left = { k: 'bin', op: next().value, left, right: multiplicative() };
      }
      return left;
    }
    function multiplicative() {
      let left = unary();
      while (peek().type === 'op' && ['*', '/', '%'].includes(peek().value)) {
        left = { k: 'bin', op: next().value, left, right: unary() };
      }
      return left;
    }
    function unary() {
      if (acceptOp('-')) return { k: 'neg', e: unary() };
      if (acceptOp('+')) return unary();
      return primary();
    }
    function primary() {
      const t = next();
      if (t.type === 'number' || t.type === 'string') return { k: 'lit', v: t.value };
      if (t.type === 'kw' && t.value === 'NULL') return { k: 'lit', v: null };
      if (t.type === 'kw' && (t.value === 'TRUE' || t.value === 'FALSE')) return { k: 'lit', v: t.value === 'TRUE' };
      if (t.type === 'op' && t.value === '?') return { k: 'param', i: params++ };
      if (t.type === 'op' && t.value === '(') {
        const e = expr();
        expectOp(')');
        return e;
      }
      if (t.type === 'ident') {
        if (acceptOp('(')) {
          const fn = t.value.toUpperCase();
          if (fn === 'COUNT' && acceptOp('*')) {
            expectOp(')');
            return { k: 'call', fn, star: true, args: [] };
          }
          const args = isOp(')') ? [] : list(expr);
          expectOp(')');
          return { k: 'call', fn, args };
        }
        // `table.column` is accepted and means `column`: there's one table.
        if (acceptOp('.')) return { k: 'col', name: name() };
        return { k: 'col', name: t.value };
      }
      fail(`unexpected ${describe(t)}`);
    }

    function statement() {
      if (acceptKw('CREATE')) {
        expectKw('TABLE');
        let ifNotExists = false;
        if (acceptKw('IF')) { expectKw('NOT'); expectKw('EXISTS'); ifNotExists = true; }
        const table = name();
        expectOp('(');
        const columns = list(() => {
          const col = { name: name(), type: 'TEXT', primaryKey: false, notNull: false, default: null };
          if (peek().type === 'ident') {
            const declared = next().value.toUpperCase();
            col.type = TYPES[declared] || fail(`unknown type ${declared}`);
            if (acceptOp('(')) { list(() => next()); expectOp(')'); } // VARCHAR(20): size ignored
          }
          for (;;) {
            if (acceptKw('PRIMARY')) { expectKw('KEY'); col.primaryKey = true; continue; }
            if (acceptKw('NOT')) { expectKw('NULL'); col.notNull = true; continue; }
            if (acceptKw('DEFAULT')) {
              const e = unary();
              if (e.k !== 'lit' && !(e.k === 'neg' && e.e.k === 'lit')) fail('DEFAULT must be a literal');
              col.default = e.k === 'lit' ? e.v : -e.e.v;
              continue;
            }
            break;
          }
          return col;
        });
        expectOp(')');
        return { type: 'create', table, ifNotExists, columns };
      }
      if (acceptKw('DROP')) {
        expectKw('TABLE');
        let ifExists = false;
        if (acceptKw('IF')) { expectKw('EXISTS'); ifExists = true; }
        return { type: 'drop', table: name(), ifExists };
      }
      if (acceptKw('INSERT')) {
        let replace = false;
        if (acceptKw('OR')) { expectKw('REPLACE'); replace = true; }
        expectKw('INTO');
        const table = name();
        let columns = null;
        if (acceptOp('(')) { columns = list(name); expectOp(')'); }
        expectKw('VALUES');
        const rows = list(() => { expectOp('('); const values = list(expr); expectOp(')'); return values; });
        return { type: 'insert', table, replace, columns, rows };
      }
      if (acceptKw('SELECT')) {
        const distinct = acceptKw('DISTINCT');
        const items = list(() => {
          if (acceptOp('*')) return { star: true };
          const e = expr();
          let alias = null;
          if (acceptKw('AS')) alias = name();
          else if (peek().type === 'ident') alias = next().value;
          return { e, alias };
        });
        expectKw('FROM');
        const table = name();
        const q = { type: 'select', distinct, items, table, where: null, groupBy: null, orderBy: null, limit: null, offset: null };
        if (acceptKw('WHERE')) q.where = expr();
        if (acceptKw('GROUP')) { expectKw('BY'); q.groupBy = list(expr); }
        if (acceptKw('ORDER')) {
          expectKw('BY');
          q.orderBy = list(() => {
            const e = expr();
            const desc = acceptKw('DESC') ? true : (acceptKw('ASC'), false);
            return { e, desc };
          });
        }
        if (acceptKw('LIMIT')) {
          q.limit = expr();
          if (acceptKw('OFFSET')) q.offset = expr();
          else if (acceptOp(',')) { q.offset = q.limit; q.limit = expr(); } // LIMIT m, n
        }
        return q;
      }
      if (acceptKw('UPDATE')) {
        const table = name();
        expectKw('SET');
        const sets = list(() => { const col = name(); expectOp('='); return { col, e: expr() }; });
        let where = null;
        if (acceptKw('WHERE')) where = expr();
        return { type: 'update', table, sets, where };
      }
      if (acceptKw('DELETE')) {
        expectKw('FROM');
        const table = name();
        let where = null;
        if (acceptKw('WHERE')) where = expr();
        return { type: 'delete', table, where };
      }
      fail(`expected a statement, found ${describe(peek())}`);
    }

    const stmt = statement();
    acceptOp(';');
    if (peek().type !== 'end') fail(`unexpected ${describe(peek())} after the statement`);
    stmt.paramCount = params;
    return stmt;
  }

  // ------------------------------------------------------------ evaluation

  // SQL's three-valued logic: null is "unknown".
  const truthy = (v) => v !== null && v !== undefined && v !== false && v !== 0 && v !== '';

  function compare(a, b) {
    if (typeof a === 'boolean') a = a ? 1 : 0;
    if (typeof b === 'boolean') b = b ? 1 : 0;
    if (typeof a === 'number' && typeof b === 'number') return a < b ? -1 : a > b ? 1 : 0;
    // SQLite orders numbers before text.
    if (typeof a === 'number') return -1;
    if (typeof b === 'number') return 1;
    const x = String(a);
    const y = String(b);
    return x < y ? -1 : x > y ? 1 : 0;
  }

  // ORDER BY: nulls first ascending, as in SQLite.
  function orderCompare(a, b) {
    const an = a === null || a === undefined;
    const bn = b === null || b === undefined;
    if (an || bn) return an && bn ? 0 : an ? -1 : 1;
    return compare(a, b);
  }

  function likeRegex(pattern) {
    let source = '';
    for (const ch of String(pattern)) {
      if (ch === '%') source += '.*';
      else if (ch === '_') source += '.';
      else source += ch.replace(/[\\^$.*+?()[\]{}|]/g, '\\$&');
    }
    return new RegExp(`^${source}$`, 'is');
  }

  const toNumber = (v) => (typeof v === 'number' ? v : typeof v === 'boolean' ? (v ? 1 : 0) : Number(v));

  function hasAggregate(e) {
    if (!e || typeof e !== 'object') return false;
    if (e.k === 'call' && AGGREGATES.has(e.fn)) return true;
    return Object.values(e).some((v) => (Array.isArray(v) ? v.some(hasAggregate) : hasAggregate(v)));
  }

  // ctx: {row, group (rows, for aggregates), params, columns, aliases}
  function evaluate(e, ctx) {
    switch (e.k) {
      case 'lit': return e.v;
      case 'param':
        if (e.i >= ctx.params.length) fail(`missing value for parameter ${e.i + 1}`);
        return ctx.params[e.i];
      case 'col': {
        if (ctx.aliases && Object.prototype.hasOwnProperty.call(ctx.aliases, e.name)) return ctx.aliases[e.name];
        if (!ctx.columns.has(e.name)) fail(`no such column: ${e.name}`);
        const v = ctx.row ? ctx.row[e.name] : null;
        return v === undefined ? null : v;
      }
      case 'neg': { const v = evaluate(e.e, ctx); return v === null ? null : -toNumber(v); }
      case 'not': { const v = evaluate(e.e, ctx); return v === null ? null : !truthy(v); }
      case 'and': {
        const l = evaluate(e.left, ctx);
        if (l !== null && !truthy(l)) return false;
        const r = evaluate(e.right, ctx);
        if (r !== null && !truthy(r)) return false;
        return l === null || r === null ? null : true;
      }
      case 'or': {
        const l = evaluate(e.left, ctx);
        if (l !== null && truthy(l)) return true;
        const r = evaluate(e.right, ctx);
        if (r !== null && truthy(r)) return true;
        return l === null || r === null ? null : false;
      }
      case 'cmp': {
        const l = evaluate(e.left, ctx);
        const r = evaluate(e.right, ctx);
        if (l === null || r === null) return null;
        const c = compare(l, r);
        return { '=': c === 0, '!=': c !== 0, '<': c < 0, '<=': c <= 0, '>': c > 0, '>=': c >= 0 }[e.op];
      }
      case 'isnull': { const v = evaluate(e.e, ctx); return (v === null) !== e.negate; }
      case 'like': {
        const v = evaluate(e.e, ctx);
        const p = evaluate(e.pattern, ctx);
        if (v === null || p === null) return null;
        return likeRegex(p).test(String(v)) !== e.negate;
      }
      case 'in': {
        const v = evaluate(e.e, ctx);
        if (v === null) return null;
        let sawNull = false;
        for (const item of e.items) {
          const x = evaluate(item, ctx);
          if (x === null) { sawNull = true; continue; }
          if (compare(v, x) === 0) return !e.negate;
        }
        return sawNull ? null : e.negate;
      }
      case 'between': {
        const v = evaluate(e.e, ctx);
        const lo = evaluate(e.low, ctx);
        const hi = evaluate(e.high, ctx);
        if (v === null || lo === null || hi === null) return null;
        return (compare(v, lo) >= 0 && compare(v, hi) <= 0) !== e.negate;
      }
      case 'bin': {
        const l = evaluate(e.left, ctx);
        const r = evaluate(e.right, ctx);
        if (l === null || r === null) return null;
        if (e.op === '||') return String(l) + String(r);
        const a = toNumber(l);
        const b = toNumber(r);
        if (Number.isNaN(a) || Number.isNaN(b)) return null;
        switch (e.op) {
          case '+': return a + b;
          case '-': return a - b;
          case '*': return a * b;
          case '/':
            if (b === 0) return null;
            return Number.isInteger(a) && Number.isInteger(b) ? Math.trunc(a / b) : a / b;
          case '%': return b === 0 ? null : a % b;
        }
        break;
      }
      case 'call': return call(e, ctx);
    }
    fail(`can't evaluate ${e.k}`);
  }

  function call(e, ctx) {
    if (AGGREGATES.has(e.fn)) {
      if (!ctx.group) fail(`${e.fn}() isn't allowed here`);
      if (e.star) return ctx.group.length;
      if (e.args.length !== 1) fail(`${e.fn}() takes one argument`);
      const values = ctx.group
        .map((row) => evaluate(e.args[0], { ...ctx, row, group: null, aliases: null }))
        .filter((v) => v !== null);
      switch (e.fn) {
        case 'COUNT': return values.length;
        case 'SUM': return values.length ? values.reduce((s, v) => s + toNumber(v), 0) : null;
        case 'AVG': return values.length ? values.reduce((s, v) => s + toNumber(v), 0) / values.length : null;
        case 'MIN': return values.length ? values.reduce((m, v) => (compare(v, m) < 0 ? v : m)) : null;
        case 'MAX': return values.length ? values.reduce((m, v) => (compare(v, m) > 0 ? v : m)) : null;
      }
    }
    const args = e.args.map((a) => evaluate(a, ctx));
    const one = () => { if (args.length !== 1) fail(`${e.fn}() takes one argument`); return args[0]; };
    switch (e.fn) {
      case 'LOWER': { const v = one(); return v === null ? null : String(v).toLowerCase(); }
      case 'UPPER': { const v = one(); return v === null ? null : String(v).toUpperCase(); }
      case 'LENGTH': { const v = one(); return v === null ? null : [...String(v)].length; }
      case 'TRIM': { const v = one(); return v === null ? null : String(v).trim(); }
      case 'ABS': { const v = one(); return v === null ? null : Math.abs(toNumber(v)); }
      case 'COALESCE': case 'IFNULL': {
        for (const v of args) if (v !== null) return v;
        return null;
      }
      case 'ROUND': {
        if (args[0] === null) return null;
        const digits = args.length > 1 ? toNumber(args[1]) : 0;
        const f = 10 ** digits;
        return Math.round(toNumber(args[0]) * f) / f;
      }
      case 'SUBSTR': {
        if (args[0] === null) return null;
        const chars = [...String(args[0])];
        const start = Math.max(toNumber(args[1] ?? 1) - 1, 0);
        const length = args.length > 2 ? toNumber(args[2]) : chars.length;
        return chars.slice(start, start + length).join('');
      }
    }
    fail(`unknown function ${e.fn}()`);
  }

  // Coerces a value to a column's type, as SQLite's type affinity does:
  // numeric text becomes a number in a numeric column, and so on.
  function coerce(value, column) {
    if (value === null || value === undefined) return null;
    switch (column.type) {
      case 'TEXT':
        return typeof value === 'object' ? JSON.stringify(value) : String(value);
      case 'INTEGER': case 'REAL': {
        if (typeof value === 'boolean') return value ? 1 : 0;
        const n = typeof value === 'number' ? value : String(value).trim() === '' ? NaN : Number(value);
        if (Number.isNaN(n)) fail(`${column.name} is ${column.type}, not ${JSON.stringify(value)}`);
        if (column.type === 'INTEGER' && !Number.isInteger(n)) fail(`${column.name} is INTEGER, not ${n}`);
        return n;
      }
      case 'BOOLEAN': {
        if (typeof value === 'boolean') return value;
        if (value === 1 || value === 0) return value === 1;
        const s = String(value).toLowerCase();
        if (s === 'true' || s === '1') return true;
        if (s === 'false' || s === '0') return false;
        fail(`${column.name} is BOOLEAN, not ${JSON.stringify(value)}`);
      }
    }
    return value;
  }

  // ------------------------------------------------------------ storage

  // A row's key: its primary key, or a generated id for a table without
  // one. Encoded so any value is one safe key segment.
  function rowKey(table, schema, row) {
    const pk = schema.primaryKey;
    const id = pk ? row[pk] : row._rowid;
    if (id === null || id === undefined) fail(`${table}.${pk || '_rowid'} can't be NULL`);
    return `${ROW_PREFIX}${table}/${keySegment(typeof id === 'string' ? id : JSON.stringify(id))}`;
  }

  // Letters, digits and _.- stay as they are; every other byte of the
  // UTF-8 becomes ~XX. Only URL-safe characters result, so the key passes
  // through a reverse proxy unchanged (%2F, say, is refused by Apache).
  function keySegment(text) {
    let out = '';
    for (const byte of new TextEncoder().encode(text)) {
      const ch = String.fromCharCode(byte);
      out += /[A-Za-z0-9_.-]/.test(ch) ? ch : `~${byte.toString(16).toUpperCase().padStart(2, '0')}`;
    }
    return out;
  }

  const newRowId = () => `${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;

  class Database {
    // url(path) -> the URL of `path` in the database's document: apiUrl
    // for the app's own document, or (p) => documentsUrl(namespace, p).
    constructor(url, options = {}) {
      if (typeof url !== 'function') fail('new FauxQL.Database(url): url must be a function from a route path to a URL');
      this.url = url;
      this.fetch = options.fetch || ((...a) => fetch(...a));
    }

    async request(path, init) {
      const response = await this.fetch(this.url(path), init);
      if (!response.ok) {
        const text = await response.text();
        if (response.status === 404 && init && init.method === 'POST') {
          fail(`this chassis can't write this database (404 on ${path}): it has a read-only copy`);
        }
        fail(`${response.status} on ${path}: ${text.trim()}`);
      }
      return response.json();
    }

    async entries(prefix) {
      return this.request(`doc?prefix=${encodeURIComponent(prefix)}&inline=1`);
    }

    async put(key, value) {
      const blob = await this.request('blob', { method: 'POST', body: JSON.stringify(value) });
      await this.request(`doc/${key}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ hash: blob.hash, size: blob.size }),
      });
    }

    async schema(table) {
      if (!IDENT.test(table)) fail(`bad table name ${JSON.stringify(table)}`);
      const key = SCHEMA_PREFIX + table;
      const found = (await this.entries(key)).find((e) => e.key === key);
      const value = found && parseJson(found.content);
      if (!value || !Array.isArray(value.columns)) return null;
      return value;
    }

    async requireSchema(table) {
      return (await this.schema(table)) || fail(`no such table: ${table}`);
    }

    // Every live row of a table, each with its entry key as `_key`.
    async rows(table, schema) {
      const prefix = `${ROW_PREFIX}${table}/`;
      const out = [];
      for (const entry of await this.entries(prefix)) {
        const value = parseJson(entry.content);
        if (!value || typeof value !== 'object' || Array.isArray(value)) continue; // a deleted row, or junk
        const row = {};
        for (const column of schema.columns) {
          try { row[column.name] = coerce(value[column.name], column); } catch { row[column.name] = null; }
        }
        if (!schema.primaryKey) row._rowid = value._rowid;
        Object.defineProperty(row, '_key', { value: entry.key, enumerable: false });
        out.push(row);
      }
      return out;
    }

    async tables() {
      const out = [];
      for (const entry of await this.entries(SCHEMA_PREFIX)) {
        const value = parseJson(entry.content);
        if (value && Array.isArray(value.columns)) out.push(entry.key.slice(SCHEMA_PREFIX.length));
      }
      return out;
    }

    // Runs one statement. SELECT returns an array of row objects; other
    // statements return {changes}.
    async query(sql, params = []) {
      const stmt = parse(sql);
      if (params.length < stmt.paramCount) fail(`the statement has ${stmt.paramCount} ? parameters, ${params.length} given`);
      switch (stmt.type) {
        case 'create': return this.create(stmt);
        case 'drop': return this.drop(stmt);
        case 'insert': return this.insert(stmt, params);
        case 'select': return this.select(stmt, params);
        case 'update': return this.update(stmt, params);
        case 'delete': return this.remove(stmt, params);
      }
    }

    async create(stmt) {
      if (!IDENT.test(stmt.table)) fail(`bad table name ${JSON.stringify(stmt.table)}`);
      const keys = stmt.columns.filter((c) => c.primaryKey);
      if (keys.length > 1) fail('only one PRIMARY KEY column is supported');
      const names = new Set();
      for (const c of stmt.columns) {
        if (!IDENT.test(c.name) || c.name.startsWith('_')) fail(`bad column name ${JSON.stringify(c.name)}`);
        if (names.has(c.name)) fail(`duplicate column ${c.name}`);
        names.add(c.name);
        if (c.default !== null) c.default = coerce(c.default, c);
      }
      if (await this.schema(stmt.table)) {
        if (stmt.ifNotExists) return { changes: 0 };
        fail(`table ${stmt.table} already exists`);
      }
      await this.put(SCHEMA_PREFIX + stmt.table, {
        columns: stmt.columns.map((c) => ({ name: c.name, type: c.type, notNull: c.notNull || c.primaryKey, default: c.default })),
        primaryKey: keys.length ? keys[0].name : null,
      });
      return { changes: 0 };
    }

    async drop(stmt) {
      const schema = await this.schema(stmt.table);
      if (!schema) {
        if (stmt.ifExists) return { changes: 0 };
        fail(`no such table: ${stmt.table}`);
      }
      const rows = await this.rows(stmt.table, schema);
      for (const row of rows) await this.put(row._key, null);
      await this.put(SCHEMA_PREFIX + stmt.table, null);
      return { changes: rows.length };
    }

    // Checks and completes a row before it's written.
    complete(schema, values) {
      const row = {};
      for (const column of schema.columns) {
        let v = Object.prototype.hasOwnProperty.call(values, column.name) ? values[column.name] : column.default;
        v = coerce(v, column);
        if (v === null && column.notNull) fail(`${column.name} can't be NULL`);
        row[column.name] = v;
      }
      return row;
    }

    async insert(stmt, params) {
      const schema = await this.requireSchema(stmt.table);
      const all = schema.columns.map((c) => c.name);
      const columns = stmt.columns || all;
      for (const c of columns) if (!all.includes(c)) fail(`no such column: ${c}`);
      const ctx = { row: null, group: null, params, columns: new Set(), aliases: null };
      const prepared = stmt.rows.map((exprs) => {
        if (exprs.length !== columns.length) fail(`${columns.length} columns but ${exprs.length} values`);
        const values = {};
        columns.forEach((c, i) => { values[c] = evaluate(exprs[i], ctx); });
        const row = this.complete(schema, values);
        if (!schema.primaryKey) row._rowid = newRowId();
        return row;
      });
      // Primary keys: no clash within this statement, and (best effort; two
      // chassis inserting at the same moment can still collide) none with
      // a row already there.
      let existing = new Set();
      if (schema.primaryKey && !stmt.replace) {
        existing = new Set((await this.rows(stmt.table, schema)).map((r) => r._key));
      }
      const seen = new Set();
      for (const row of prepared) {
        const key = rowKey(stmt.table, schema, row);
        if (seen.has(key) || existing.has(key)) fail(`${stmt.table}.${schema.primaryKey} ${JSON.stringify(row[schema.primaryKey])} already exists`);
        seen.add(key);
      }
      for (const row of prepared) await this.put(rowKey(stmt.table, schema, row), row);
      return { changes: prepared.length };
    }

    async matching(stmt, schema, params) {
      const columns = new Set(schema.columns.map((c) => c.name));
      const rows = await this.rows(stmt.table, schema);
      if (!stmt.where) return rows;
      return rows.filter((row) => {
        const v = evaluate(stmt.where, { row, group: null, params, columns, aliases: null });
        return v !== null && truthy(v);
      });
    }

    async select(stmt, params) {
      const schema = await this.requireSchema(stmt.table);
      const columns = new Set(schema.columns.map((c) => c.name));
      const rows = await this.matching(stmt, schema, params);
      const base = { group: null, params, columns, aliases: null };
      const items = [];
      for (const item of stmt.items) {
        if (item.star) for (const c of schema.columns) items.push({ e: { k: 'col', name: c.name }, alias: c.name });
        else items.push({ e: item.e, alias: item.alias || label(item.e) });
      }
      const grouped = stmt.groupBy || items.some((i) => hasAggregate(i.e)) || (stmt.orderBy || []).some((o) => hasAggregate(o.e));

      // Each output row keeps the context it was computed in, for ORDER BY.
      let out;
      if (grouped) {
        const groups = new Map();
        if (stmt.groupBy) {
          for (const row of rows) {
            const key = JSON.stringify(stmt.groupBy.map((g) => evaluate(g, { ...base, row })));
            if (!groups.has(key)) groups.set(key, []);
            groups.get(key).push(row);
          }
        } else {
          groups.set('', rows); // one group, even when empty: COUNT(*) is 0
        }
        out = [...groups.values()].map((group) => {
          const ctx = { ...base, row: group[0] || null, group };
          return { ctx, values: project(items, ctx) };
        });
      } else {
        out = rows.map((row) => {
          const ctx = { ...base, row };
          return { ctx, values: project(items, ctx) };
        });
      }
      if (stmt.distinct) {
        const seen = new Set();
        out = out.filter((r) => {
          const key = JSON.stringify(items.map((i) => r.values[i.alias]));
          return seen.has(key) ? false : (seen.add(key), true);
        });
      }
      if (stmt.orderBy) {
        const keyed = out.map((r) => ({
          r,
          keys: stmt.orderBy.map((o) => evaluate(o.e, { ...r.ctx, aliases: r.values })),
        }));
        keyed.sort((a, b) => {
          for (let i = 0; i < stmt.orderBy.length; i++) {
            const c = orderCompare(a.keys[i], b.keys[i]);
            if (c) return stmt.orderBy[i].desc ? -c : c;
          }
          return 0;
        });
        out = keyed.map((k) => k.r);
      }
      const ctx = { ...base, row: null };
      const offset = stmt.offset ? toNumber(evaluate(stmt.offset, ctx)) : 0;
      const limit = stmt.limit ? toNumber(evaluate(stmt.limit, ctx)) : Infinity;
      return out.slice(offset, limit < 0 ? undefined : offset + limit).map((r) => r.values);
    }

    async update(stmt, params) {
      const schema = await this.requireSchema(stmt.table);
      const columns = new Set(schema.columns.map((c) => c.name));
      for (const s of stmt.sets) if (!columns.has(s.col)) fail(`no such column: ${s.col}`);
      const rows = await this.matching(stmt, schema, params);
      const changed = rows.map((row) => {
        const values = { ...row };
        for (const s of stmt.sets) values[s.col] = evaluate(s.e, { row, group: null, params, columns, aliases: null });
        const next = this.complete(schema, values);
        if (!schema.primaryKey) next._rowid = row._rowid;
        return { old: row, next };
      });
      if (schema.primaryKey && stmt.sets.some((s) => s.col === schema.primaryKey)) {
        const keys = new Set((await this.rows(stmt.table, schema)).map((r) => r._key));
        const moving = new Set(changed.map((c) => c.old._key));
        const seen = new Set();
        for (const c of changed) {
          const key = rowKey(stmt.table, schema, c.next);
          if (seen.has(key) || (key !== c.old._key && keys.has(key) && !moving.has(key))) {
            fail(`${stmt.table}.${schema.primaryKey} ${JSON.stringify(c.next[schema.primaryKey])} already exists`);
          }
          seen.add(key);
        }
      }
      for (const c of changed) {
        const key = rowKey(stmt.table, schema, c.next);
        await this.put(key, c.next);
        if (key !== c.old._key && !changed.some((o) => rowKey(stmt.table, schema, o.next) === c.old._key)) {
          await this.put(c.old._key, null);
        }
      }
      return { changes: changed.length };
    }

    async remove(stmt, params) {
      const schema = await this.requireSchema(stmt.table);
      const rows = await this.matching(stmt, schema, params);
      // A deleted row is written as null: any writer can overwrite an
      // entry, but only its author can delete it outright.
      for (const row of rows) await this.put(row._key, null);
      return { changes: rows.length };
    }
  }

  function project(items, ctx) {
    const values = {};
    for (const item of items) values[item.alias] = evaluate(item.e, ctx);
    return values;
  }

  // The column name SQLite would give an unnamed expression.
  function label(e) {
    switch (e.k) {
      case 'col': return e.name;
      case 'lit': return e.v === null ? 'NULL' : typeof e.v === 'string' ? `'${e.v}'` : String(e.v);
      case 'param': return '?';
      case 'call': return `${e.fn}(${e.star ? '*' : e.args.map(label).join(', ')})`;
      case 'neg': return `-${label(e.e)}`;
      case 'bin': return `${label(e.left)} ${e.op} ${label(e.right)}`;
      case 'cmp': return `${label(e.left)} ${e.op} ${label(e.right)}`;
      default: return e.k;
    }
  }

  function parseJson(text) {
    if (typeof text !== 'string') return undefined;
    try { return JSON.parse(text); } catch { return undefined; }
  }

  return { Database, FauxQLError, parse, tokenize, keySegment };
});
