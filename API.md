# Building against chassis

This is the reference for writing a program that runs on chassis: a small
static site served by a node, a script that talks to one over HTTP, or
chassis's own client code. If you only need the routes, skip to
[The API](#the-api). If you're new, start with the
[README's quickstart](README.md#quickstart-your-first-app), then read
the framing here: the API alone won't tell you why it's shaped the way
it is. Payments and the chassis wallet are in [PAYMENTS.md](PAYMENTS.md).

## Terms

| Term | Meaning |
|---|---|
| **node** (or **chassis**) | One running chassis process. It holds documents, serves them over HTTP on loopback and syncs them with other nodes. |
| **document** | A replicated key/value store. Its values are `{hash, size}` pointers to blobs. |
| **namespace** | A document's stable identifier (a 64-hex-digit id). It is also the capability boundary: a write ticket is a ticket for one namespace. |
| **blob** | Immutable bytes, addressed by their hash. |
| **app** | A document that follows chassis's app conventions: an `app.collection` key pointing at its files. |

## The framing

chassis is a peer-to-peer application runtime, not a conventional backend.
A few things follow from that, and they're easy to get wrong if you come
in assuming a normal client/server API:

- **Write access is a property of the node, not of who's asking.**
  There's no API key, no auth header, no user account. A request either
  lands on a node that holds write capability for the namespace it's
  writing to, or it doesn't - and if it doesn't, the write simply fails.
  Don't look for a credential to pass; there isn't one to find.
- **A capability ticket (`NamespaceSecret`, or a read-only ticket derived
  from it) is the only access control that exists anywhere.** Whoever
  holds the write ticket for a namespace can write to it; there are no
  ACLs, roles, or per-field permissions layered on top. A write ticket
  can't be revoked once a replica has it - only made moot by rotating to
  a brand-new namespace the old ticket has no claim on.
- **Never hardcode an origin or an absolute path.** The same app can be
  reached in several ways, and you can't know in advance which. See
  [URLs](#urls) for the one rule and the helpers that implement it.
- **Documents and blobs are the only two primitives.** A blob is
  content-addressed, immutable bytes. A document is a mutable key/value
  store whose values are `{hash, size}` pointers into the blob store.
  Everything else - "apps," "topics," directories, registries - is just a
  convention built on those two primitives, not a separate mechanism.
- **Documents can point at other documents.** A document's value doesn't
  have to be literal content; it can be `{namespace, ticket}` for another
  document entirely. This is how chassis builds collections with no
  special-cased directory service: the apps registry is a document whose
  entries point at other documents (the apps themselves); a chat app's
  `topics/<name>` entries point at one document per topic. If you need
  "many of these," mint one document per item and keep pointers to them
  in a parent document, rather than inventing your own indexing scheme.

## URLs

An app's page can be reached at any of these:

| How it's reached | Example page URL |
|---|---|
| Its own origin (local installs, `BOTTOM_UP_APP_ORIGINS=1`) | `http://hello.localhost:4919/` |
| By name | `http://127.0.0.1:4919/hello/` |
| By namespace | `http://127.0.0.1:4919/documents/<namespace>/` |
| Any of the last two behind a reverse proxy that adds a prefix | `https://example.com/apps/hello/` |

**The rule:** build every URL from the page's own location, never from
`window.location.origin` plus a path starting with `/`. A root-relative
path drops the reverse proxy's prefix. These helpers cover every case;
the examples below assume them:

```js
// The page's own directory. Relative paths resolve against it, so
// 'blob' means this app's own /blob wherever the app is mounted.
const API_BASE = new URL('.', window.location.href);

// A URL in this app's own namespace.
function apiUrl(path) {
  return new URL(path, API_BASE).toString();
}

// Anything a reverse proxy put in front of chassis's own paths ('' when
// there's none). "documents" can't be an app name, so its first
// appearance marks the by-namespace form; otherwise the last directory
// is the app's name and everything before it is the prefix. Apps are
// served flat (one path segment per file), so this is the whole story.
function pathPrefix() {
  const path = window.location.pathname;
  const segments = path.slice(0, path.lastIndexOf('/') + 1).split('/').filter(Boolean);
  const docs = segments.indexOf('documents');
  const prefix = docs !== -1 ? segments.slice(0, docs) : segments.slice(0, -1);
  return prefix.length ? `/${prefix.join('/')}` : '';
}

// A URL in some other namespace (another app, or a document you minted).
function documentsUrl(namespace, path) {
  return new URL(`${pathPrefix()}/documents/${namespace}/${path}`, window.location.origin).toString();
}

// fetch + JSON, with an error that says what the node answered.
async function fetchJson(url, init) {
  const response = await fetch(url, init);
  if (!response.ok) throw new Error(`${response.status}: ${await response.text()}`);
  return response.json();
}
```

On an app's own origin, `pathPrefix()` is `''` and `apiUrl('doc')` is
`/doc`, which that origin answers for the app's own namespace. Fetching
another namespace with `documentsUrl` works from any origin.

## Ready-made patterns

In these, `sender`, `text` and `roomName` stand for values your app
supplies (a display name, a message, a room name).

**One shared feed on your own document** (a guestbook, a comment thread,
a single chat room) needs no setup step and no credential in the request:

```js
// write one entry
const body = JSON.stringify({sender, ts: Date.now(), text});
const blob = await fetchJson(apiUrl('blob'), {method: 'POST', body});
const key = `msg/${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
await fetchJson(apiUrl(`doc/${key}`), {
  method: 'POST',
  headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: blob.hash, size: blob.size}),
});

// read entries back - poll this on an interval for something "live"
const entries = await fetchJson(apiUrl('doc?prefix=msg/&inline=1'));
// each entry: {key, hash, size, content} - content is the stored
// bytes as text, present because inline=1 and the blob is small
```

**Several independent rooms/threads** instead of one shared feed: mint a
separate document per room and keep a `{namespace, ticket}` pointer to it
under your own document's `topics/<name>` key, then address that room's
own document explicitly by namespace for its own entries:

```js
const params = new URLSearchParams({name: roomName, listed: '0'});
const {namespace, write_ticket} = await fetchJson(apiUrl(`doc?${params}`), {method: 'POST'});
const pointerBlob = await fetchJson(apiUrl('blob'), {
  method: 'POST', body: JSON.stringify({namespace, ticket: write_ticket}),
});
await fetchJson(apiUrl(`doc/topics/${encodeURIComponent(roomName)}`), {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: pointerBlob.hash, size: pointerBlob.size}),
});

// the room's own entries: the feed pattern above, with
// documentsUrl(namespace, ...) in place of apiUrl(...)
const roomEntries = await fetchJson(documentsUrl(namespace, 'doc?prefix=msg/&inline=1'));
```

**Charging for something:** see [PAYMENTS.md](PAYMENTS.md).

**Chat or payments, if you're building inside the `create-app` sandbox**:
ready-made, already-styled components (`chat-widget.js`, `payment-widget.js`)
ship alongside the site's own files - prefer them over hand-writing either
feature. They aren't part of chassis itself, so if you're building outside
that sandbox, the raw patterns above are what you have.

## Per-app origins

On a local install (`BOTTOM_UP_APP_ORIGINS=1`, which the installer sets),
each app is served at the root of its own browser origin,
`http://<label>.localhost:<port>/`. The label is the app's name as a DNS
label (`nobody.news` becomes `nobody-news`). Browsers resolve
`*.localhost` to loopback by themselves. Consequences for an app:

- **Its own routes are at the root.** On its own origin, `/` is its
  `index.html`. Any path that doesn't name an app explicitly is that
  app's own namespace-scoped route, so `/doc?prefix=` lists its own
  document and `/wallet/available` is its own.
- **Some fixed routes keep their meaning on every origin:**
  `/payment/networks`, `/stats.json`, `/root-namespace`,
  `/stats-chart.html`, and `POST /doc` (minting or importing a
  document).
- **Old prefixed paths still work.** `/<name>/...` and
  `/documents/<ns>/...` still answer for fetches. A navigation to them
  redirects to the root form on the app's own origin.
- **Storage is per app.** localStorage, cookies and IndexedDB are
  this app's alone. Data an app saved before this was on
  `127.0.0.1:<port>` and stays there, so the app doesn't see it on its
  new origin.
- **Navigations get redirected, fetches don't.** A link to another
  app's page goes to that app's origin. Fetching another namespace's
  `/documents/<ns>/...` data from your own origin keeps working.
- **Admin routes are landing-page only.** POSTs to `/apps`,
  `/apps/<name>/delete`, `/imports/<ns>/delete` and `/create-app/...`
  are refused from app origins. Any POST carrying a non-local `Origin`
  is refused.

## Known gotchas

- **Asset paths follow the same rule as API calls.** A relative
  `src`/`href` like `app.js` resolves against the page's directory, so it
  is right in every mounting in [URLs](#urls). What breaks is anything
  built from `window.location.origin` or a guessed path depth. This has
  broken real apps three separate times.
- **A production reverse proxy in front of chassis can have its own,
  separate allowlist of which paths it forwards.** A file chassis itself
  serves correctly can still 404 at the public domain if whatever's
  proxying to chassis (e.g. an Apache vhost) hasn't been told about it -
  this looks exactly like a chassis bug but isn't one. If a newly added
  asset 404s in production but works when queried against chassis
  directly, check the reverse proxy's config before chassis's own code.

## The API

Every route below is app-agnostic: the same primitives serve chassis's
own landing page, a published app, a chat topic, or anything built
through `create-app`. There is no app-specific API surface anywhere.
Payment and wallet routes are listed in [PAYMENTS.md](PAYMENTS.md#routes).

**Fixed routes** on the node's bare origin (`http://127.0.0.1:<port>/`,
or `localhost`). The ones named in [Per-app origins](#per-app-origins)
also answer on app origins:

| Method | Path | Purpose |
|---|---|---|
| GET/HEAD | `/` | The node's landing page: published apps, imported-but-unpublished apps, and an add/import form. (On an app's own origin, `/` is that app; see below.) |
| GET/HEAD | `/stats.json` | Live stats snapshot, including transport byte-rate history |
| GET/HEAD | `/stats-chart.html` | Live chart of transport rates |
| GET/HEAD | `/root-namespace` | `{namespace}` of the root document this node joined, or `null` if it runs on its own |
| POST | `/doc?name=&ticket=&listed=&skip_shape_detection=` | With `ticket`: import an existing document (read or write) under `name`. Without: create a brand-new empty document and register it under `name`. `listed` defaults to true (on the landing page) - pass `listed=0` explicitly to keep an import off it. Response: `{name, namespace, read_ticket, write_ticket?}` |
| POST | `/apps` | Publish (or re-publish, e.g. to edit `description`) an already-imported namespace into the root apps registry. Body: `{namespace, name?, description?}` JSON |
| POST | `/apps/<name>/delete` | Remove an app from the registry (author-gated). Nodes that still hold the app locally keep it, demoted to Imported |
| POST | `/imports/<namespace>/delete` | Remove a not-yet-published namespace from *this node's own* local state only - no author gate, since it can't affect any other node |
| GET/HEAD | `/create-app` | "Create app" chat UI, where enabled |
| POST | `/create-app` | Body `{"agree_to_pay": bool}`. Spawns a background task that launches a real sandbox and returns immediately with `{"session_id"}` |
| GET/HEAD | `/create-app/<id>/status` | `{status, preview_url, namespace, name, error}` |
| POST | `/create-app/<id>/stop` | Interrupts a running session early |

**Namespace-scoped routes**, one set per document. Each answers at three
places: `/<path>` on the app's own origin, `/<name>/<path>` if the
document is registered under a name, and `/documents/<namespace>/<path>`
always. `<path>` below is the part after that mount:

| Method | Path | Purpose |
|---|---|---|
| POST | `blob` | Upload content-addressed bytes. Returns `{hash, size}` |
| POST | `collection` | Create/patch a `{name→hash}` collection. Body `{base?, upsert: [{name, hash, match_hash?}], remove: [{name?, hash?}]}`; without `base` the result holds only `upsert`. Returns `{hash, size}` |
| POST | `doc/<key>` | Point a doc key at an already-stored blob. Body `{hash, size}` |
| POST | `doc/<key>/delete` | Delete a doc key (author-gated) |
| GET/HEAD | `neighbors` | Current gossip neighbors for this namespace |
| GET/HEAD | `ticket` | This node's own ticket for this namespace: `{name?, namespace, read_ticket, write_ticket?}` |
| GET/HEAD | `doc?prefix=&inline=&after=&before=&last=` | List/query doc entries |
| GET/HEAD | `collection/<hash>` | Read a collection's entries |
| GET/HEAD | `blob/<hash>[/<name>]` | Read raw bytes |
| GET/HEAD | (empty) or `index.html` | Serves the app's `index.html` (via `app.collection`) |
| GET/HEAD | `<bare-asset-name>` | Any other single-segment asset from `app.collection` (`.css`, `.js`, images, etc.) |
