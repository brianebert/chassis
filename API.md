# Building against chassis

This is the reference for writing a program that runs on chassis: a small
static site served by a chassis, a script that talks to one over HTTP, or
chassis's own client code. If you only need the routes, skip to
[The API](#the-api). If you're new, start with the
[README's quickstart](README.md#quickstart-your-first-app), then read
the framing here: the API alone won't tell you why it's shaped the way
it is. Storing an app's data is in [APP-DATA.md](APP-DATA.md); payments
and the chassis wallet are in [PAYMENTS.md](PAYMENTS.md).

## Terms

| Term | Meaning |
|---|---|
| **chassis** | The software, and also one running copy of it: "a chassis", "this chassis". A chassis holds documents, serves them over HTTP on loopback and syncs them with other chassis. These docs say *node* only where the iroh network layer is meant. |
| **document** | A replicated key/value store. Its values are `{hash, size}` pointers to blobs. |
| **namespace** | A document's stable identifier (a 64-hex-digit id). It is also the capability boundary: a write ticket is a ticket for one namespace. |
| **blob** | Immutable bytes, addressed by their hash. |
| **app** | A document that follows chassis's app conventions: an `app.collection` key pointing at its files. |

## The framing

chassis is a peer-to-peer application runtime, not a conventional backend.
A few things follow from that, and they're easy to get wrong if you come
in assuming a normal client/server API:

- **Write access is a property of the chassis, not of who's asking.**
  There's no API key, no auth header, no user account. A request either
  lands on a chassis that holds write capability for the namespace it's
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
- **Documents can point at other documents.** Every entry is still a
  `{hash, size}` blob pointer, but the blob it points to can hold
  `{namespace, ticket}` JSON naming another document. This is how chassis
  builds collections with no special-cased directory service: the
  network's root names its presence and publications documents, each
  publication entry carries a read ticket for the app it lists, and a chat
  app's `topics/<name>` entries point at one document per topic. If you need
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

// fetch + JSON, with an error that says what the chassis answered.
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

In these, `sender` and `text` stand for values your app
supplies (a display name and a message).

Where an app keeps its data, and the patterns for it, are in
[APP-DATA.md](APP-DATA.md). The short version:

- **Data the owner writes** (content, settings, prices) goes in the app's
  own document. Only chassis holding its write ticket can write it; on
  every other chassis it is read-only.
- **Data visitors write** (a guestbook, comments, chat, votes) goes in a
  separate document, minted once on the owner's chassis, with a
  `{namespace, ticket}` pointer to it in the app's own document. Each
  chassis joins it from the pointer, then writes with
  `documentsUrl(namespace, ...)`.
- **One key per item** (`msg/<time>-<random>`), never a shared value two
  writers update: there is no compare-and-swap.

Writing one entry, in whichever document you can write:

```js
const body = JSON.stringify({sender, ts: Date.now(), text});
const blob = await fetchJson(url('blob'), {method: 'POST', body});
const key = `msg/${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
await fetchJson(url(`doc/${key}`), {
  method: 'POST',
  headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: blob.hash, size: blob.size}),
});

// read entries back - poll this on an interval for something "live"
const entries = await fetchJson(url('doc?prefix=msg/&inline=1'));
// each entry: {key, hash, size, content} - content is the stored
// bytes as text, present because inline=1 and the blob is small
```

Here `url` is `apiUrl` for the app's own document or
`(p) => documentsUrl(namespace, p)` for another. Minting a document is
`POST /doc`, a chassis-level route: build it as
`` new URL(`${pathPrefix()}/doc?...`, window.location.origin) ``, not with
`apiUrl`, which would ask for `/<app name>/doc` when the app is reached by
name. [APP-DATA.md](APP-DATA.md#a-document-visitors-can-write) has the
full mint-or-join pattern.

**Charging for something:** see [PAYMENTS.md](PAYMENTS.md).

**Ready-made libraries:** `fauxql.js` (SQL over a document, see
[FAUXQL.md](FAUXQL.md)), `chat-widget.js` and `payment-widget.js` (styled
chat and payment components). Prefer them over hand-writing those
features. They live under `libs/` in the network's root, and an app
carries its own copy: the [upload page](#the-api) adds any of the three
that `index.html` loads with `<script src>` but the upload leaves out,
and the create-app sandbox ships them with the site. The master copies
are in `clients/` in the chassis repository; an app that ships its own
copy keeps it.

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
  redirects to the root form on the app's own origin. A path in folders
  that matches one of the app's own files (`/assets/logo.png`) is that
  file, even when its first folder has another app's name.
- **Storage is per app.** localStorage, cookies and IndexedDB are
  this app's alone. Data an app saved before this was on
  `127.0.0.1:<port>` and stays there, so the app doesn't see it on its
  new origin.
- **Navigations get redirected, fetches don't.** A link to another
  app's page goes to that app's origin. Fetching another namespace's
  `/documents/<ns>/...` data from your own origin keeps working.
- **Admin routes are landing-page only.** POSTs to `/apps`,
  `/apps/<name>/delete`, `/imports/<ns>/delete`, `/upload-app` and
  `/create-app/...` are refused from app origins. Any POST carrying a non-local `Origin`
  is refused.

## Known gotchas

- **Asset paths follow the same rule as API calls.** A relative
  `src`/`href` like `app.js` resolves against the page's directory, so it
  is right in every mounting in [URLs](#urls). What breaks is anything
  built from `window.location.origin` or a guessed path depth.
- **A production reverse proxy in front of chassis can have its own,
  separate allowlist of which paths it forwards.** A file chassis itself
  serves correctly can still 404 at the public domain if whatever's
  proxying to chassis (e.g. an Apache vhost) hasn't been told about it -
  this looks exactly like a chassis bug but isn't one. If a newly added
  asset 404s in production but works when queried against chassis
  directly, check the reverse proxy's config before chassis's own code.

## Create app

`/create-app` is an optional feature of the landing page: a chat UI where
a person describes an app and an AI agent builds it. Each session runs in
a fresh [Tenki](https://tenki.cloud) cloud sandbox from a prebuilt
template (the template and its agent harness are built separately, not
in this repository). The agent works in the sandbox, shows a live
preview, and on request imports the finished site into this chassis as a
new document. A session costs $1 in USDC on the chassis's Stellar network
(testnet by default; see [PAYMENTS.md](PAYMENTS.md)). With an external Stellar
wallet, the sandbox starts while chassis verifies the signed payment in the
background and is stopped if verification fails. With the chassis wallet,
payment is verified before the sandbox starts. A session stops at its token
budget (`BOTTOM_UP_TENKI_BUDGET_USD`, default $1), after an hour, or when
its tab goes away.

It is off unless the chassis is configured for Tenki, in one of two ways:

- **Direct:** `BOTTOM_UP_TENKI_API_KEY_FILE` names a file holding a Tenki
  API key.
- **Proxied:** `BOTTOM_UP_TENKI_PROXY_URL` names another chassis that holds
  the key and forwards this chassis's sandbox calls for it, after checking
  this chassis's endpoint id against its own allowlist
  (`BOTTOM_UP_TENKI_PROXY_WHITELIST_FILE`). No Tenki key on this chassis.
  The proxying chassis answers `POST /tenki-proxy/<method>` over HTTP: a
  JSON envelope signed with the caller's endpoint key, checked against
  the allowlist, then forwarded to Tenki. Anywhere without
  `BOTTOM_UP_TENKI_PROXY_WHITELIST_FILE` it answers 400.

`GET /create-app/whitelist-status` reports which applies:
`{mode: "direct" | "proxied" | "disabled", endpoint_id, whitelisted}`.

## The API

Every route below is app-agnostic: the same primitives serve chassis's
own landing page, a published app, a chat topic, or anything built
through `create-app`. There is no app-specific API surface anywhere.
Payment and wallet routes are listed in [PAYMENTS.md](PAYMENTS.md#routes).

JSON goes in and out as `Content-Type: application/json`. Most failures on
these generic routes have a plain-text explanation: common statuses are 400
for a malformed request (a body that doesn't parse, a hash or namespace
that isn't one), 403 for a refused operation, 404 for something that isn't
there, 405 for the wrong method, 413 for a body over 8 MiB, 429 for the
`POST /doc` rate limit, and 500 for a fault in chassis. This is not an
exhaustive HTTP contract; payment and wallet routes document their own
responses in [PAYMENTS.md](PAYMENTS.md#routes).

**Fixed routes** on the chassis's bare origin (`http://127.0.0.1:<port>/`,
or `localhost`). The ones named in [Per-app origins](#per-app-origins)
also answer on app origins:

| Method | Path | Request | Response |
|---|---|---|---|
| GET/HEAD | `/` | - | The chassis's landing page (HTML): the network's Published apps (the publishers' apps first, then by latest amount paid, with days left; Publish update, Renew and Withdraw for apps this chassis can write), imported-but-unpublished apps, and links to import an app from a ticket or from files, create an app and open the wallet. The open page fetches itself every 10s and updates both lists when they change, except while a row is in use (typing, a ticket shown, a publish under way). On an app's own origin, `/` is that app; see below |
| GET/HEAD | `/stats.json` | - | Live stats snapshot: `version` (this chassis's build, e.g. `0.0.24`), then counters including transport byte-rate history. `version` is stable; the rest is for people, not a stable contract |
| GET/HEAD | `/stats-chart.html` | - | Live chart of transport rates (HTML) |
| GET/HEAD | `/root-namespace` | - | `{namespace}`: the root document this chassis joined, or `null` if it runs on its own |
| POST | `/doc?name=&ticket=&listed=&skip_shape_detection=` | Query only. With `ticket` (a doc ticket or an app ticket), imports that document (read or write) under `name`; without, creates a new empty one. `listed` defaults to true (shown on the landing page); pass `listed=0` to keep it off. `skip_shape_detection` (any value) skips waiting to see whether an imported document is an app, which takes several seconds for one that isn't; set it when you know it isn't (a chat topic, a data document) | `{name, namespace, read_ticket, write_ticket?}` |
| POST | `/apps` | `{namespace, name?, description?, amount?, renew?, description_only?, request_id?}` | `{status, ...}`; see [Publishing](#publishing) |
| POST | `/apps/<name>/delete` | - | `{name, deleted}`. Withdraws a published app: writes a withdrawal signed with the app's write key into the publications document, so its payments stop counting and the name is free. Free; needs this chassis to hold the app's write ticket; refused (400) for apps the publishers list. Chassis that already hold the app keep it, under Imported |
| POST | `/imports/<namespace>/delete` | - | `{namespace, forgotten}`. Forgets a not-yet-published namespace on *this chassis only*; no author rule, since it can't affect any other chassis |
| GET/HEAD | `/upload-app` | - | The Import app from files page (HTML). Only on the bare loopback origin with per-app origins on; 404 elsewhere, including through a proxy |
| POST | `/upload-app` | `{name, files: [{path, content_base64}]}`. `index.html` is required; at most 50 files, and the request at most 8 MiB. A `path` is a file name, or names joined by `/` for files in folders (`assets/logo.png`): each name uses letters, digits, `.`, `-` and `_`, can't start with a dot, and is at most 100 characters; the whole path is at most 200. A top-level folder can't be named `blob`, `collection`, `create-app`, `documents` or `wallet`. A new name becomes a new app in Imported, with `topics.watch` and a private chat topic as for create-app. An existing Imported app this chassis can write is updated in place. Refused: a read-only import, a document that isn't an app, a published app, and a name another chassis published | `{name, namespace, updated, files, collection}`, or `{error}` with 400 |
| GET/HEAD | `/import-ticket` | - | The Import app from ticket page (HTML): paste an app ticket and it's imported with `POST /doc?ticket=`, then opened. A navigation to it from an app origin redirects to the bare loopback origin |
| GET/HEAD | `/create-app` | - | The [Create app](#create-app) chat UI (HTML) |
| GET/HEAD | `/create-app/whitelist-status` | - | `{mode, endpoint_id, whitelisted}`; see [Create app](#create-app) |
| GET/HEAD | `/create-app/<id>/status` | - | `{status, preview_url, namespace, name, error, ...}`. `status` is one of `verifying_payment`, `launching`, `ready` (preview up), `publishing`, `published`, `budget_exhausted`, `stopped`, `failed`. 404 for an unknown id |
| POST | `/create-app/<id>/stop` | - | Stops a running session early |

A session is started by paying for it; those routes are in
[PAYMENTS.md](PAYMENTS.md#routes).

### Publishing

Publishing lists an app for public sharing. A chassis can write in the
network's Published list, paid from the chassis wallet in Stellar mainnet
USDC; how the list is built is in
[PUBLISHING-DESIGN.md](PUBLISHING-DESIGN.md#publishing-an-app). It takes
several calls to `POST /apps`:

1. `{namespace, name?, description?, amount?}` answers
   `{status: "approve", request_id, amount, approve_url}`. Open
   `approve_url` (`http://wallet.localhost:<port>/approve/<request_id>`)
   in a popup, where the owner approves the payment in the chassis
   wallet's approval window. `amount` (USD) defaults to the minimum fee;
   more raises the app's place in the list. Chassis before v18 don't
   return `approve_url`; build it as shown.
2. `{namespace, request_id}` answers `{status: "waiting", request_id}`
   until the payment is made, then `{status: "published", name, tx}`.
   Pay requests expire after 15 minutes.

- **Nothing to pay:** a version already paid for, or an app the
  publishers list, answers `{status: "published", name, charged: false,
  note}` at step 1.
- **`renew: true`** pays again for the version already listed, to extend
  its listing.
- **`description_only: true`** saves `description` as the app's
  `app.description` and answers `{status: "saved", name}`, never paying.
- **Refusals** are plain text: the name is held or reserved by another
  app, the wallet is on a different network from the fee, there is no
  chassis wallet, the amount is below the minimum, the payment was
  declined or failed, or the pay request expired. Each comes back as 400
  with the reason; 500 means a fault in chassis.

Withdrawing is `POST /apps/<name>/delete`, above.

**Namespace-scoped routes**, one set per document. Each answers at three
places: `/<path>` on the app's own origin, `/<name>/<path>` if the
document is registered under a name, and `/documents/<namespace>/<path>`
always. `<path>` below is the part after that mount:

| Method | Path | Request | Response |
|---|---|---|---|
| POST | `blob` | The raw bytes as the body | `{hash, size}` |
| POST | `collection` | `{base?, upsert: [{name, hash, match_hash?}], remove: [{name?, hash?}]}`. Starts from collection `base` (or empty), drops anything `remove` names, then sets each `upsert` name; `match_hash` replaces only the entry with that hash (for a rename). Without `base` the result holds only `upsert` | `{hash, size}` of the new collection. Nothing points at it until you set a doc key, e.g. `app.collection` |
| POST | `doc/<key>` | `{hash, size}` of a blob already uploaded | `{key, hash, size, author, timestamp}` |
| POST | `doc/<key>/delete` | - | `{key, deleted}`; `deleted` is false if the key wasn't there. An error if the current entry was written by another chassis (only its author may delete it) |
| GET/HEAD | `doc?prefix=&inline=&after=&before=&last=&authors=` | Query only. All optional: `prefix` filters keys; `after`/`before` are exclusive key bounds; `last=N` keeps the N highest keys (with `authors=all`, the last N entries); `inline=1` adds content; `authors=all` lists every author's entry for each key instead of only the latest | Array of `{key, hash, size, author, timestamp, content?}`, ascending by key, latest entry per key (with `authors=all`, every author's, then by author). `content` is the blob as text, present only with `inline=1` when the blob is UTF-8 and at most 8 MiB |
| GET/HEAD | `neighbors` | - | `{namespace, endpoint_id, neighbors: [endpoint id, ...]}`: current gossip neighbors for this document; `endpoint_id` is the answering chassis's own |
| GET/HEAD | `ticket` | - | `{name?, namespace, read_ticket, write_ticket?, author?}`: this chassis's own tickets for the document. `author` is this chassis's own author id, the `author` on every entry it writes in any document, so a page can tell its own entries apart; only for a request from the owner. `write_ticket` only when this chassis can write it and the request comes from the owner: the bare loopback origin, or an app's own origin asking for that app's own document. Never on another app's origin, the wallet's, an unknown host or through a proxy. With per-app origins off, any loopback request gets it |
| GET/HEAD | `network?probe=` | Query only. `probe=1` also tries a connection to each chassis, all at once, 3s each | `{namespace, endpoint_id, chassis: [{endpoint_id, self, last_seen_ms, neighbor, answering?}, ...]}`: every chassis with a `presence/` heartbeat in the root or the presence document it names. `last_seen_ms` is its latest heartbeat (ms since the epoch); `neighbor` is whether it's a current gossip neighbor on either document; `answering`, only with `probe=1`, is whether it accepted the connection. This chassis first, then those answering, then the most recently seen. Only for this chassis's root document, only on the bare loopback origin (404 on app origins and through a proxy), and only on a chassis that can write the root (403 otherwise) |
| GET/HEAD | `network.html` | - | The same list as a page (HTML), with a button for the probe. Same restrictions |
| GET/HEAD | `collection/<hash>` | - | `{hash, entries: [{name, hash}, ...]}` |
| GET/HEAD | `blob/<hash>[/<name>]` | - | The raw bytes. With `<name>`, `Content-Type` follows its extension |
| GET/HEAD | (empty) or `index.html` | - | The app's `index.html`, from the collection `app.collection` points at |
| GET/HEAD | `<file>` | - | Any other file from `app.collection` (`.css`, `.js`, images, etc.), by its name, or its path for a file in folders (`assets/logo.png`). Not under a top-level `blob`, `collection`, `create-app`, `documents` or `wallet` folder |
