# Building against chassis

This is the reference for writing a program that runs on `chassis` -
whether that's a small static site served by one, a script that talks to
one over HTTP, or chassis's own future client code. If you only need the
route table, skip to [The API](#the-api). If you're new to chassis, read
the framing first - the API alone won't tell you why it's shaped the way
it is, and that shape matters for how you write client code against it.

## The framing

chassis is a peer-to-peer application runtime, not a conventional backend.
A few things follow from that, and they're easy to get wrong if you come
in assuming a normal client/server API:

- **Write access is a property of the server, not of who's asking.**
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
- **Never hardcode an origin or an absolute path.** A site's eventual
  mount point - by name, by raw namespace, possibly behind a
  reverse-proxy prefix - isn't something you can know in advance. Resolve
  every call relative to the page's own current URL:
  ```js
  const API_BASE = new URL('.', window.location.href);
  function apiUrl(path) { return new URL(path, API_BASE).toString(); }
  ```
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

## Ready-made patterns

**One shared feed on your own document** (a guestbook, a comment thread,
a single chat room) needs no setup step and no credential in the request:

```js
// write one entry
const body = JSON.stringify({sender, ts: Date.now(), text});
const blob = await fetchJson('blob', {method: 'POST', body});
const key = `msg/${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
await fetchJson(`doc/${key}`, {
  method: 'POST',
  headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: blob.hash, size: blob.size}),
});

// read entries back - poll this on an interval for something "live"
const entries = await fetchJson('doc?prefix=msg/&inline=1');
// each entry: {key, hash, size, content} - content is the stored
// bytes as text, present because inline=1 and the blob is small
```

**Several independent rooms/threads** instead of one shared feed: mint a
separate document per room and keep a `{namespace, ticket}` pointer to it
under your own document's `topics/<name>` key, then address that room's
own document explicitly by namespace for its own entries:

```js
const params = new URLSearchParams({name: roomName, listed: '0'});
const {namespace, write_ticket} = await fetchJson(`doc?${params}`, {method: 'POST'});
const pointerBlob = await fetchJson('blob', {
  method: 'POST', body: JSON.stringify({namespace, ticket: write_ticket}),
});
await fetchJson(`doc/topics/${encodeURIComponent(roomName)}`, {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: pointerBlob.hash, size: pointerBlob.size}),
});

function documentsUrl(namespace, path) {
  return new URL(`/documents/${namespace}/${path}`, window.location.origin).toString();
}
// then read/write that room's own msg/* entries via documentsUrl(namespace, ...)
// in place of the plain paths in the simple case above
```

**Charging for something** - write the price and payout address once, as an
ordinary doc entry chassis itself trusts (same model as `app.collection`;
see the gotcha below for why this isn't a client-side option anymore). No
terminal needed: visit `/pricing` on the app itself (e.g.
`/<name>/pricing` or `/documents/<namespace>/pricing`) for a small form
that does the same `/blob` + `/doc/pricing/<item-id>` writes below - it's
served wherever this sidecar holds the app's write ticket, read-only
otherwise. The curl-equivalent, for scripting or CI:

```js
const pricing = {
  amount_usd: 5,
  description: 'One month of premium',
  destination: {stellar: 'G...', evm: '0x...'},  // only chains you take
};
const blob = await fetchJson('blob', {method: 'POST', body: JSON.stringify(pricing)});
await fetchJson('doc/pricing/premium', {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: blob.hash, size: blob.size}),
});
// a payer's client then POSTs to /payment/verify/{stellar,evm}/premium -
// see payment-widget.js below, which does this whole flow for you
```

**Chat or payments, if you're building inside the `create-app` sandbox**:
ready-made, already-styled components (`chat-widget.js`, `payment-widget.js`)
ship alongside the site's own files - prefer them over hand-writing either
feature. They aren't part of chassis itself, so if you're building outside
that sandbox, the raw patterns above are what you have.

## Per-app origins and the chassis wallet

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

**Chassis wallet.** Instead of a browser extension, an app can ask
chassis's own wallet to pay one of its `pricing/<item-id>` entries:
`POST wallet/pay/<item-id>` from the app's own origin. Then open the
returned `approve_url` in a popup (synchronously in the click handler,
for Safari) and poll `status_path`. The user approves on
`http://wallet.localhost:<port>/`, a separate origin the app can't
script or frame. The first time, they also allow the app to request
payments at all. Chassis builds, signs and submits the payment, then
verifies and redeems it through the same code as
`/payment/verify/stellar`, so the receipt is identical.

- **How it pays:** from its own USDC when that covers the price,
  otherwise with XLM converted on Stellar's exchange, so the destination
  receives exactly the priced USDC either way.
- **USDC:** every new wallet is funded by Friendbot and trusts Circle's
  testnet USDC (`GBBD47IF…LLFLA5`). The wallet page's "Get 10 test USDC"
  button swaps the wallet's own XLM for 10 USDC on the exchange, asking
  Friendbot for more XLM first when it runs low. It also links [Circle's faucet](https://faucet.circle.com/), which
  needs a captcha.
- **Keys:** a 24-word BIP-39 phrase plus an optional BIP-39 passphrase,
  on SEP-0005's path, so the same words and passphrase open the same
  account in Freighter.
- **Where it's stored:** only the 64-byte BIP-39 seed, sealed in DATA_DIR
  under a key in the macOS Keychain. The words and passphrase are never
  stored, so the words are shown once, at creation, and can't be shown
  again.

`payment-widget.js` already does all of this and offers it first when
available. `/create-app` offers the chassis wallet first too, through
`/create-app/pay/wallet`. It's Stellar testnet only, and never active behind a reverse
proxy.

## Known gotchas

- **Relative asset paths need a real `pathPrefix()`, not "drop the last
  path segment."** A page can be reached by several different URL shapes
  (bare name, `/documents/<ns>/...`, behind a reverse-proxy prefix on a
  production host) - a multi-page app needs to compute its own mount name
  from `window.location.pathname` rather than assume a fixed depth. This
  has broken real apps three separate times; don't assume a plain
  relative `src`/`href` is safe once a page has more than one file.
- **A production reverse proxy in front of chassis can have its own,
  separate allowlist of which paths it forwards.** A file chassis itself
  serves correctly can still 404 at the public domain if whatever's
  proxying to chassis (e.g. an Apache vhost) hasn't been told about it -
  this looks exactly like a chassis bug but isn't one. If a newly added
  asset 404s in production but works when queried against chassis
  directly, check the reverse proxy's config before chassis's own code.
- **A payment's price and destination come from `pricing/<item-id>` on
  the app's own document, never from the paying client's request.** This
  closes what used to be a real gap (a copied page could claim any
  destination/amount it liked and still "verify"): now a forked copy of a
  site's code can't redirect payments while still claiming to be the same
  app, because changing `pricing/<item-id>` needs write access to the real
  namespace. A fork published under a genuinely different name/namespace
  is just a different, separately-identified app, not impersonation.

## The API

Every route below is app-agnostic: the same primitives serve chassis's
own landing page, a published app, a chat topic, or anything built
through `create-app`. There is no app-specific API surface anywhere.

**Fixed**, independent of any one namespace:

| Method | Path | Purpose |
|---|---|---|
| GET/HEAD | `/` | Landing page: published apps, imported-but-unpublished apps, and an add/import form |
| GET/HEAD | `/stats.json` | Live stats snapshot, including transport byte-rate history |
| GET/HEAD | `/stats-chart.html` | Live chart of transport rates |
| POST | `/doc?name=&ticket=&listed=&skip_shape_detection=` | With `ticket`: import an existing document (read or write) under `name`. Without: create a brand-new empty document and register it under `name`. `listed` defaults to true (on the landing page) - pass `listed=0` explicitly to keep an import off it. Response: `{name, namespace, read_ticket, write_ticket?}` |
| POST | `/apps` | Publish (or re-publish, e.g. to edit `description`) an already-imported namespace into the root apps registry. Body: `{namespace, name?, description?}` JSON |
| POST | `/apps/<name>/delete` | Remove an app from the registry (author-gated). Sidecars that still hold the app locally keep it, demoted to Imported |
| POST | `/imports/<namespace>/delete` | Remove a not-yet-published namespace from *this sidecar's own* local state only - no author gate, since it can't affect any other sidecar |
| GET/HEAD | `/create-app` | "Create app" chat UI, where enabled |
| POST | `/create-app` | Body `{"agree_to_pay": bool}`. Spawns a background task that launches a real sandbox and returns immediately with `{"session_id"}` |
| GET/HEAD | `/create-app/<id>/status` | `{status, preview_url, namespace, name, error}` |
| POST | `/create-app/<id>/stop` | Interrupts a running session early |
| POST | `/create-app/pay/wallet` | Ask the chassis wallet to pay for one /create-app session ($1 USDC, Stellar testnet). Bare loopback origin only, and its `Origin` must be that origin. Returns `{request_id, approve_url}` |
| POST | `/create-app/pay/wallet/<id>` | That request's state, as `/wallet/requests/<id>`; once `paid`, also `session_id`. The first poll that sees it paid starts the sandbox, so one payment starts one session |

**Namespace-scoped**, reachable both as `/documents/<namespace>/<path>` and,
if registered under a name, `/<name>/<path>`:

| Method | Path | Purpose |
|---|---|---|
| POST | `/blob` | Upload content-addressed bytes |
| POST | `/collection` | Create/patch a `{name→hash}` collection (upsert by name or `match_hash`, remove by name or hash) |
| POST | `/doc/<key>` | Point a doc key at an already-stored blob hash |
| POST | `/doc/<key>/delete` | Delete a doc key (author-gated) |
| GET/HEAD | `/neighbors` | Current gossip neighbors for this namespace |
| GET/HEAD | `/ticket` | This sidecar's own ticket for this namespace: `{name?, namespace, read_ticket, write_ticket?}` |
| GET/HEAD | `/doc?prefix=&inline=&after=&before=&last=` | List/query doc entries |
| GET/HEAD | `/collection/<hash>` | Read a collection's entries |
| GET/HEAD | `/blob/<hash>[/<name>]` | Read raw bytes |
| GET/HEAD | `/` or `/index.html` | Serves the app's `index.html` (via `app.collection`) |
| GET/HEAD | `/<bare-asset-name>` | Any other single-segment asset from `app.collection` (`.css`, `.js`, images, etc.) |
| POST | `/payment/verify/stellar/<item-id>` | Verify a Stellar USDC payment against this namespace's own `pricing/<item-id>` entry - never the caller's claimed destination/amount |
| POST | `/payment/verify/evm/<item-id>` | Verify an EVM USDC payment against this namespace's own `pricing/<item-id>` entry - never the caller's claimed destination/amount |
| GET | `/wallet/available` | Whether the chassis wallet can pay for this app: `{available, wallet_origin?}`. Answers only on the app's own origin (per-app origins on) |
| POST | `/wallet/pay/<item-id>` | Ask the chassis wallet to pay this app's own `pricing/<item-id>` (Stellar destination required). Must carry the app's own `Origin`. Returns `{request_id, approve_url, status_path}`; the user approves at `approve_url` |
| GET | `/wallet/requests/<id>` | That pay request's state: `pending`, `processing`, `paid` (with `receipt`, same shape as `/payment/verify`), `rejected` or `failed` (with `error`) |
| GET/HEAD | `/pricing` | Copy-paste-free form for setting `pricing/<item-id>` - same `/blob`+`/doc` writes as the pattern above, served regardless of write access (shows a read-only message if this sidecar lacks it) |

For why each of these routes is shaped the way it is, and the history of
changes to this API, see `RESTART_CHECKLIST.md`'s "Current chassis API"
section - that file is the operator's reference (restarting a sidecar
without breaking live sync); this file is the builder's reference. The
route table itself should stay identical between the two; if you change
one, update the other.
