# Storing app data in chassis documents

How a chassis app keeps data: what goes where, how to read and write it,
and the mistakes that look like they work until a second chassis tries.
It generalizes what chassis's chat already does, so it applies to any
data an app keeps: posts, votes, profiles, settings, receipts, game
state. If you'd rather use tables and SQL, [FAUXQL.md](FAUXQL.md) builds
them on the same documents, under the same rules. Routes are in [API.md](API.md#the-api); URL helpers
(`apiUrl`, `pathPrefix`, `documentsUrl`, `fetchJson`) are in
[API.md's URLs section](API.md#urls), and the examples here use them.

## The rules in brief

For agents writing app code, and for anyone who wants the short version:

1. **Data is blobs plus document entries.** Upload the bytes (`POST blob`),
   then point a key at them (`POST doc/<key>` with `{hash, size}`). Read
   with `GET doc?prefix=<p>&inline=1`.
2. **The app's own document is writable only where its write ticket is.**
   That is the chassis it was created or imported on, plus any chassis the
   owner chose to share the write ticket with. Everywhere else it is
   read-only. Put only the owners' data there.
3. **Data visitors write goes in a separate document.** Mint it once, and
   store a pointer to it (`{namespace, ticket}`) in the app's own document.
   Every chassis joins it from the pointer before using it.
4. **One key per item, never one shared value.** There is no
   compare-and-swap: two writers to the same key keep only the later one.
   Append unique keys and compute totals by listing.
5. **Documents control access by ticket; they don't encrypt.** Never put
   secrets in them. Store private data only if everyone holding the
   document's read or write ticket may see it. For a published app, that's
   everyone: its document is readable by the whole network.
6. **Trust nothing you read from a shared document.** Anyone holding its
   ticket can write anything. Validate on read; names in entries are
   self-asserted.
7. **Build every URL from the page's location**, never from `/` (see
   [URLs](API.md#urls)).

## The model

| Piece | What it is |
|---|---|
| **Blob** | Immutable bytes, named by their hash. Uploading the same bytes twice gives the same hash. |
| **Document** | A replicated key/value store, named by its namespace (64 hex digits). Each value is a `{hash, size}` pointer to a blob. |
| **Entry** | One key's value, plus who wrote it (`author`, the writing chassis's signing key) and when (`timestamp`, microseconds). Listing returns the latest entry per key, ascending by key. |
| **Ticket** | A string that lets a chassis join a document: a read ticket to read it, a write ticket to read and write it. The only access control there is. |

Every chassis that has joined a document keeps a full copy and syncs it
with the others, usually within seconds. There is no central server to
ask; a page asks the chassis serving it, which answers from its own copy.

An app is a document with an `app.collection` key pointing at its files.
Its data lives in the same document, under other keys, or in documents it
points to.

## Who can write

Write access belongs to the chassis serving the request, not to the
person or the page. There is no login and no API key.

- The chassis that created or imported an app with its write ticket can
  write the app's document.
- So can any chassis the owner gives the write ticket to
  (`GET ticket` shows it; importing it with `POST /doc?ticket=` gives that
  chassis write access). Nothing stops an owner sharing it, and chassis
  can't tell a shared copy from the original: from then on the app has
  several owners. See [Sharing the write ticket](#sharing-the-write-ticket).
- Every other chassis that has the app (from the published registry, or a
  read ticket) holds a **read-only** copy. There, `POST blob` and
  `POST doc/<key>` answer 404 (the write routes exist only where the
  chassis can write), and the page can tell beforehand: `GET ticket` has
  no `write_ticket`.
- A visitor to a public site is using whichever chassis serves that site,
  so they write with that chassis's capabilities.

So a feature that writes to the app's own document works for its owners
and fails for everyone else. That's right for owner data and wrong for
anything visitors write.

## Where data goes

| Data | Where | Why |
|---|---|---|
| The owners' content and settings: posts they publish, configuration, announcements, prices (`pricing/<item>`) | The app's own document | Only chassis holding the write ticket can change it, which is what makes it trustworthy. Payments rely on this for prices |
| Anything visitors write: comments, a guestbook, votes, chat, sign-ups, game moves | A separate document, pointed to from the app's own document | Every chassis can join it with write access from the pointer |
| Several independent groups (rooms, threads, boards) | One document per group, each with its pointer under a prefix like `topics/<name>` | Groups sync and fill independently, and each can be replaced on its own |
| A viewer's own preferences (theme, draft, last-read position) | `localStorage` on the app's own origin | Not synced and not shared. Each app origin has its own storage |
| Secrets (keys, passwords, private messages) | Nowhere in a document | Anyone who can read the document can read them |

## Reading and writing

Writing one entry is two requests: the bytes, then the key.

```js
// in this app's own document: apiUrl(...)
// in another document:        documentsUrl(namespace, ...)
async function put(url, key, value) {
  const blob = await fetchJson(url('blob'), {method: 'POST', body: JSON.stringify(value)});
  return fetchJson(url(`doc/${key}`), {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({hash: blob.hash, size: blob.size}),
  });
}

async function list(url, prefix, extra = '') {
  const entries = await fetchJson(url(`doc?prefix=${encodeURIComponent(prefix)}&inline=1${extra}`));
  return entries.map((e) => ({...e, value: safeParse(e.content)}));
}

function safeParse(text) {
  try { return JSON.parse(text); } catch { return undefined; }
}

const here = apiUrl;                                   // this app's document
const there = (ns) => (path) => documentsUrl(ns, path); // another document
```

- **Set the key right after uploading.** A blob no entry points at can be
  removed by the chassis's next cleanup (they run every 6 hours).
- **Paging.** Listings are ascending by key. `last=N` keeps the N highest
  keys, and `after=<key>` / `before=<key>` are exclusive bounds, so a feed
  polls with `after=<newest key seen>` to fetch only what's new.
- **`content`** comes back with `inline=1` only when the blob is UTF-8 text.
  For images and other binary data, store the bytes as their own blob and
  fetch `blob/<hash>/<name>`, whose `Content-Type` follows the name's
  extension.
- **Deleting.** `POST doc/<key>/delete` removes a key only if this chassis
  wrote its current entry. Other chassis's entries stay; hide them on read
  if needed.
- **Limits.** A request body is at most 8 MiB. `POST /doc` (minting *or*
  joining a document) is limited to 30 a minute per chassis, shared by
  everyone using it, so join once per page load, not on every poll.

## A document visitors can write

Mint the document once, from a chassis that can write the app's own
document (the owner's), and store a pointer to it there. A page then joins
it from the pointer once per page load, before first using it, and reuses
the result for every later read and poll:

```js
// POST /doc is a chassis-level route, not an app route: build it from the
// prefix, never with apiUrl() (which would ask for /<app name>/doc).
function chassisUrl(path) {
  return new URL(`${pathPrefix()}/${path}`, window.location.origin).toString();
}

// Returns the namespace of the shared document named by pointerKey,
// minting it if this chassis is allowed to and it doesn't exist yet. The
// result is kept for the page's lifetime, so each document is joined once
// per page load: joins count against POST /doc's 30-a-minute limit.
const sharedDocs = new Map();
function sharedDoc(pointerKey) {
  if (!sharedDocs.has(pointerKey)) {
    const joining = joinOrMint(pointerKey);
    joining.catch(() => sharedDocs.delete(pointerKey)); // let a later call retry
    sharedDocs.set(pointerKey, joining);
  }
  return sharedDocs.get(pointerKey);
}

async function joinOrMint(pointerKey) {
  const [pointer] = await fetchJson(apiUrl(`doc?prefix=${encodeURIComponent(pointerKey)}&inline=1`));
  const saved = pointer && safeParse(pointer.content);
  if (saved?.namespace && saved?.ticket) {
    // Join on first use in this page: the chassis serving it may never have
    // joined this document. Joining an already-joined one is cheap.
    const params = new URLSearchParams({name: pointerKey, ticket: saved.ticket, listed: '0'});
    await fetchJson(chassisUrl(`doc?${params}`), {method: 'POST'});
    return saved.namespace;
  }
  // No pointer yet. Only a chassis that can write the app's own document
  // can record one, so check before minting rather than leave an orphan.
  const {write_ticket: canWrite} = await fetchJson(apiUrl('ticket'));
  if (!canWrite) throw new Error(`${pointerKey} isn't set up yet: open this app once on its owner's chassis`);
  const params = new URLSearchParams({name: pointerKey, listed: '0'});
  const {namespace, write_ticket} = await fetchJson(chassisUrl(`doc?${params}`), {method: 'POST'});
  await put(here, pointerKey, {namespace, ticket: write_ticket});
  return namespace;
}

// A guestbook
const ns = await sharedDoc('guestbook.doc');
await put(there(ns), `entry/${Date.now()}-${Math.random().toString(36).slice(2, 10)}`,
          {name, text, ts: Date.now()});
const recent = await list(there(ns), 'entry/', '&last=50');
```

- **Open the app once on the owner's chassis** after adding a feature like
  this, so the pointer exists before others visit. A visitor's chassis
  can't create it.
- **Apps made with create-app already have one:** the app's own chat
  document, made at import and recorded under `chat.private-topic` as
  `{namespace, secret}`; a chassis joins it with `POST /doc?secret=<hex>`.
  `chat-widget.js` uses it. "Private" in the key's name means the topic
  belongs to this app, not that it's confidential: the secret sits in the
  app's document, so anyone who can read the app can join and write it. An
  app can keep its own non-chat data there under its own prefix, or mint
  its own documents as above.
- **Several groups:** call `sharedDoc` with a key per group,
  `topics/<name>`, and list `topics/` to find them.

## Designing keys

Each key holds one value, and the last write to a key wins. Design keys
so that two writers never need the same one:

| Want | Do | Not |
|---|---|---|
| A feed, log or chat | `msg/<time>-<random>` per message | One `messages` key holding an array |
| Votes or likes | `vote/<poll>/<voter>`, one per voter; count by listing | A `count` key incremented by each voter |
| A profile per person | `profile/<id>`; each writes only their own | One `profiles` object |
| An item edited over time | `item/<id>`, rewritten whole; the latest wins | Read-modify-write of a shared parent |
| Ordering | Keys that sort the way you want: fixed-width times, zero-padded numbers | Relying on `timestamp` across chassis clocks |

Keys are compared as text, so `msg/10` sorts before `msg/9`; use
`Date.now()` (13 digits for centuries) or pad numbers. Use prefixes as
tables (`entry/`, `vote/`, `profile/`), and keep one item per key so a
listing is the query.

Without compare-and-swap, a value two people edit at once loses one
edit. If that matters, store each change as its own key
(`edit/<item>/<time>-<random>`) and combine them on read.
[HARDENING.md](HARDENING.md#data-integrity) has the longer discussion.

## Consistency and timing

- **Writes reach other chassis in seconds, not instantly.** A page that
  lists right after another chassis wrote may not see it yet. Poll on an
  interval (2-5 seconds suits a feed) with `after=`.
- **Your own writes are visible at once** on the chassis that made them.
- **A chassis that was asleep catches up** when it wakes and syncs.
- **The last writer wins per key**, by entry timestamp.

## Trust and safety

- **Anyone with a document's write ticket can write any key in it.** A
  shared document's pointer is readable by everyone who can read the app,
  so on a published app, everyone. Treat every entry as untrusted input:
  check its shape and size, and escape it before putting it in the page
  (`textContent`, never `innerHTML`).
- **A later write can hide an earlier one.** A listing shows the latest
  entry for each key, so in a document many chassis write, anyone can
  write over a key someone else used and the original drops out of
  sight. It isn't gone: each author's entry stays, and only its author
  can delete it. Read with `authors=all` to get every author's entry for
  each key; then a vandal can add entries next to real ones but can't
  hide them. Check each entry's `author` against what it claims.
- **Names are self-asserted.** `{name: "Alice"}` is whatever the writer
  typed. `author` on an entry is real (it is the writing chassis's signing
  key), but it identifies a chassis, not a person, and a public site's
  visitors share the site's chassis.
- **A write ticket can't be revoked.** To shut out abuse, mint a new
  document, point the key at it, and stop reading the old one. The old
  data stays where it was.
- **Trust what only the owners can write.** Prices, settings and anything
  that grants something belong in the app's own document; read them only
  from there. A copied page can't change them, because it can't write the
  real app's document. That trust is exactly as wide as the write ticket
  has been shared.

## Sharing the write ticket

An owner can give the app's write ticket to anyone: a co-maintainer, a
second machine of their own, a group that runs the app together. Nothing
in chassis prevents it, and it is a legitimate way to have several
owners. Before doing it, know what it hands over:

- **Everything in the document.** The app's files (`app.collection`), its
  prices and payment destinations (`pricing/<item>`), its settings, and
  the pointers to its shared documents. A holder can change any of them,
  including where payments go.
- **For good.** A write ticket can't be revoked. To take control back, the
  owner has to move the app to a new document (a new namespace, with a
  new ticket) and publish that, and everyone who had the old app keeps
  the old one until they pick up the new.
- **Without attribution you can rely on.** Each entry's `author` is the
  writing chassis's key, so owners can see which chassis wrote what, but
  the document accepts every holder's writes equally.
- **Shared documents come with it.** The pointers in the app's document
  carry their own tickets, so a holder can also read and write every
  shared document the app points to (and could anyway, as can every
  reader, since those pointers are readable).

With several owners, the "one key per item" rule matters more: two owners
editing the same setting or file list at once keep only the later edit
(see [Designing keys](#designing-keys)).
- **Payment receipts** are signed by the verifying chassis; an app that
  wants durable proof of payment stores the receipt in a document (see
  [PAYMENTS.md](PAYMENTS.md)).

## Checklist

Before shipping a feature that stores data:

- [ ] Each piece of data is in the right place: the owners' data in the app's
      document, visitor data in a pointed-to document, private data in
      `localStorage`, secrets nowhere.
- [ ] Every write is blob then key, with the key set straight away.
- [ ] Keys are unique per item; no shared counters or arrays.
- [ ] Reads validate and escape what they get.
- [ ] Minting goes through the chassis-level `/doc`, built from
      `pathPrefix()`; every other call uses `apiUrl` or `documentsUrl`.
- [ ] Each shared document is joined once per page load, before its first
      use, and that result is reused for later reads and polls.
- [ ] The app was opened once on the owner's chassis to create its shared
      documents.
- [ ] Tested from a second chassis that has only a read-only copy of the
      app: that's where mistakes in rules 2 and 3 show up.
