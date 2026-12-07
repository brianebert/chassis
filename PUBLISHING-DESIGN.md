# How publishing works

Built, and switched on in v14 (2026-12-07): the fleet's root is now
e134863b…, publishers-only, and the presence document every chassis
writes is ea2491a0…. It replaced the publicly writable root document
with one only its publishers can write, and lets any chassis publish an
app by paying a small fee, with no publisher online. It also moves the
app libraries (`fauxql.js`, `chat-widget.js`, `payment-widget.js`) out of
the chassis binary and into the root document.

Keep this in step with the code, as SWAPS-DESIGN.md is for swaps.


## Contents

- [Why change](#why-change)
- [The idea](#the-idea)
- [The three documents](#the-three-documents)
- [Publishing an app](#publishing-an-app)
- [Building the Published list](#building-the-published-list)
- [Updates](#updates)
- [Names, withdrawal and descriptions](#names-withdrawal-and-descriptions)
- [Listing periods](#listing-periods)
- [The fee and the order of the list](#the-fee-and-the-order-of-the-list)
- [Libraries in the root](#libraries-in-the-root)
- [What changes in the code](#what-changes-in-the-code)
- [Moving to the new root](#moving-to-the-new-root)
- [Cutover](#cutover)
- [Testing](#testing)
- [Decisions](#decisions) and [Mainnet](#mainnet)
- [Known gaps](#known-gaps)


## Why change

Today the root document's write ticket is built into every chassis, on
purpose, so any chassis can publish with `POST /apps`. The cost is that
anyone with that ticket can write anything in the root: change or bury
other apps' `apps/<name>` entries, or point a well-known name at their
own code. That was acceptable while the root held only a directory. It
isn't once the root is also the source of the libraries every uploaded
app copies, and of a price that payments are verified against (a price
in a publicly writable document is the same spoofing hole the
`pricing/<item>` fix closed for apps).

Write access to an iroh document is all or nothing, and it can't be
revoked, only rotated. So the root has to become a new document whose
write ticket only the publishers hold. Everyone else gets a read ticket,
which means a publishing chassis can no longer write its own directory
entry into the root. The publication has to be recorded somewhere it can
write.


## The idea

- The **root** is written only by the publishers. It holds the rules:
  the publication fee, the libraries, a pointer to the publications
  document, and a one-time list of apps published before the change.
- The **publications document** is writable by every chassis. A chassis
  publishes by paying the fee on Stellar and then writing an entry here
  that names its app and the payment.
- **Every chassis builds the Published list itself.** An entry counts
  only if the payment it names really happened, paid at least the fee to
  the root's destination, and is bound to that exact app and name. An
  entry without a valid payment is ignored.

No publisher has to be online, nothing is queued, and writing to the
publications document grants nothing by itself: the payment is what
publishes, and Stellar is the witness every chassis checks.

A payment covers one exact version of the app's code, so **publishing an
update means paying again**. Visitors get the latest version someone paid
for; the app's data still changes freely. **The Published list is ordered
by the amount of each app's latest payment**, at least $0.02 and as much
more as the owner chooses, with the grandfathered apps pinned at the top.


## The three documents

| Document | Who writes | Holds |
|---|---|---|
| Root | Publishers only | `pricing/publish`, `publications.ticket`, `presence.ticket`, `libs/<file>`, `grandfathered/<name>` |
| Publications | Every chassis (its write ticket is `publications.ticket` in the root) | `pub/<namespace>/<tx>` entries, one per payment and author |
| The app's own | The app's owners | Its files, and `app.description` |

Only the root's read ticket is built into a release. The publications
document's write ticket is read from the root, so the publishers can
replace it (with a new, empty publications document) if it ever has to
be rotated, and every chassis follows.

Presence heartbeats (`presence/<endpoint id>`, how chassis find each
other's addresses) can't stay in a root every chassis only reads.
**Built (240795b):** presence has a document of its own, every chassis
can write it, and the root names it with `presence.ticket`. A chassis
writes its heartbeat there and reads presence from both the root (what
older chassis wrote) and the presence document. Without
`presence.ticket` it falls back to the root, as before. The live root
doesn't name one yet (checked 2026-12-04). Once v10 is out, the presence
document is created and its ticket written into the old root, so the fleet
moves its heartbeats there before the cutover; the new root then carries
the same `presence.ticket`, and the fleet stays one presence set across
the cutover.

**Root keys:**

| Key | Value |
|---|---|
| `pricing/publish` | `{network, asset_issuer, destination, prices: [{amount, from_ledger, days, grace_days}]}` |
| `publications.ticket` | The publications document's write ticket |
| `presence.ticket` | The presence document's write ticket (read by chassis since 240795b), the same one the old root names |
| `libs/<file>` | A blob: `fauxql.js`, `chat-widget.js`, `payment-widget.js` |
| `grandfathered/<name>` | The `apps/<name>` entry as it was in the old root, for apps published before the cutover |

**A publication entry**, at `pub/<namespace>/<tx>` in the publications
document, one per payment:

```json
{
  "name": "my-app",
  "namespace": "<64 hex>",
  "collection": "<the paid version's collection hash>",
  "read_ticket": "<the app's read ticket>",
  "proof": "<namespace signature over name, 0, namespace, 0, collection>",
  "tx": "<Stellar transaction hash>"
}
```

`proof` extends the signature `POST /apps` makes today
(`apps_proof_message` in `src/directory.rs`, which covers name and
namespace) to cover the collection too: only a holder of the app's write
ticket can produce it, and it names one exact version of the code.

iroh-docs keeps one entry per key *per author*, and an author can only
replace or delete its own entries. So a vandal writing `pub/<namespace>/<tx>`
can add an entry next to the owner's, but can't replace or remove it.
Chassis therefore read every author's entry for a key, never just the
latest one.


## Publishing an app

`POST /apps` stays the way to publish. On a chassis with a read-only root
it does this instead of writing `apps/<name>`:

1. **Check.** It holds the app's write ticket (as today), and the name
   isn't held by another app in the Published list it has built.
2. **Pay.** It asks the chassis wallet to pay `pricing/publish`'s
   destination at least the current fee (the owner can choose more; see
   [the order of the list](#the-fee-and-the-order-of-the-list)), with the
   transaction's memo set to `sha256(name, 0, namespace, 0, collection)`,
   where `collection` is the app's current `app.collection`. The owner
   approves it in the wallet's approval window, as for any other wallet
   payment.
3. **Record.** Once Horizon says the payment succeeded, it writes the
   publication entry into the publications document.

The landing page shows "publishing" until step 3 is done. If the payment
fails, nothing is written and nothing was spent. If the chassis stops
between steps 2 and 3, the payment is on the ledger and the chassis
writes the entry when it's asked again (it can find its own payment by
the memo).

An external wallet (Freighter) could pay instead, with the same memo;
that's a later addition to the landing page, not part of the first
version.


## Building the Published list

Every chassis watches two things, replacing today's watch of the root's
`apps/` prefix (`src/directory.rs`):

- **`grandfathered/` in the root.** Each entry is listed as is. Only the
  publishers can write these.
- **`pub/` in the publications document.** For each entry, from every
  author:
  1. Verify `proof` against `namespace` and `name`.
  2. Look up `tx` on Horizon (`/transactions/<hash>` and its operations)
     and check: it succeeded; its memo is the hash of `name, 0,
     namespace, 0, collection`; one of its operations pays at least the
     fee in effect at its ledger, in USDC from `pricing/publish`'s
     issuer, to its destination. The amount paid is remembered.
  3. If both hold, the entry is a valid claim on `name` for `namespace`,
     paying for `collection`.

Verdicts are cached on disk by transaction hash, so each chassis asks
Horizon about a payment once, and a chassis that can't reach Horizon
keeps the list it last built. Entries that fail are remembered as failed,
so spam costs one Horizon lookup per entry per chassis.

Several entries can name the same namespace and transaction (a vandal can
copy an entry and change its `read_ticket`). They're the same claim; the
read tickets' node addresses are merged, and junk ones just fail to dial.


## Updates

An app's code is its collection, the set of files `app.collection`
points at. A payment covers one collection, so:

- **Publishing an update means paying again.** The owner uploads or
  changes the app as today, then publishes it with `POST /apps`, which
  pays for the new collection and records it.
- **Visitors get the latest paid version.** For a published app, chassis
  serves the collection from its latest valid payment (by ledger order),
  not whatever `app.collection` says now. An unpaid change is visible
  only on the owner's own chassis, as an imported app is today, until
  it's paid for.
- **Data stays free.** Only the code is pinned. Everything the app keeps
  in documents (posts, votes, chat, fauxql tables, `app.description`)
  changes without paying.
- **Old versions are kept until replaced.** Chassis protect the latest
  paid collection's blobs from garbage collection, even after
  `app.collection` moves on, so visitors never see a half-updated app.
  The previous paid collection is released once a newer one is listed.
- **The grandfathered apps** (`nobody.news`, `chassis.engineering`) are
  served from their current `app.collection` as today: their owners are
  the publishers. If they're ever published by payment instead, they
  follow the same rules.


## Names, withdrawal and descriptions

- **First payment wins a name.** When valid claims from different apps
  name the same app name, the app whose first payment for it was earliest
  on the ledger (lowest paging token) holds it, for as long as it stays
  published. Later payments by the same app (updates) keep it. Every
  chassis reaches the same answer from the same ledger, without
  coordinating. The amount paid never decides who holds a name, so no one
  can outbid an owner for theirs.
- **The payment binds name, app and code.** The memo covers name,
  namespace and collection, so a payment can't be reused for another
  name, app or version. Renaming means paying again.
- **Withdrawal** (unpublishing) is free and needs no one else. The owner
  writes `withdrawn/<namespace>` into the publications document, holding
  a namespace signature over `withdraw, 0, name, 0, namespace, 0, tx`
  where `tx` is the app's latest payment. Every payment for that app up to
  and including `tx` stops counting and the name is free. Republishing
  pays again.
- **Descriptions** come from the app's own document (`app.description`),
  which only its owners can write, so they change without paying and
  can't be altered by anyone else. The publication entry doesn't carry
  one.


## Listing periods

Agreed 2026-12-06: **each payment lists an app for 30 days, and its name
stays reserved for it for 7 more days** so its owner can renew before
anyone else takes it. Grandfathered apps never expire.

- **The period runs from the payment's ledger close time**, which every
  chassis reads from Horizon, so they all drop an app at the same moment.
- **The numbers live in `pricing/publish`**, as `days` and `grace_days`
  on each price, so a change applies only to payments made after it. A
  price without `days` lists with no time limit.
- **Renewing is paying again**, for the same version or a new one. The
  landing page shows each paid app's days left, and its owner gets a
  Renew button in the last 7 days. A renewal of the same version carries
  the same memo as the payment before it, so only a payment newer than the
  app's latest counted one is taken as new.
- **In the grace period** the app is off the Published list (its owner
  keeps it under Imported, with a note saying until when the name is
  reserved), and no other app can take the name: the publish route
  refuses, and a payment someone makes anyway doesn't win it.
- **A lapse past the grace period ends the claim**, as a withdrawal does:
  payments before the lapse no longer count, for the name either. An
  app's owner who pays again later starts over and gets the name only if
  it's still free.


## The fee and the order of the list

- **$0.02 in USDC minimum to start**, set by `pricing/publish` in the
  root. The owner can pay more; the publish form asks how much, with the
  minimum filled in.
- Each price carries the ledger it applies from, so a later change
  doesn't invalidate earlier publications: a payment is checked against
  the minimum in effect at its own ledger.
- The destination and issuer come from the root, never from the request,
  for the same reason `pricing/<item>` has to live in a document the
  payer can't write.

**The Published list's order:**

1. The grandfathered apps, pinned at the top, in the order the
   publishers set.
2. Every other app, by the amount of its **latest** valid payment,
   highest first. Ties go to the earlier payment.

The amounts are on the ledger, so every chassis shows the same order. An
update pays again and that payment becomes the latest, so an owner
chooses their rank each time they publish: paying the minimum for an
update drops an app to the minimum's rank. The landing page shows each
app's latest amount next to its name, so the order explains itself.


## Libraries in the root

`fauxql.js`, `chat-widget.js` and `payment-widget.js` live under `libs/`
in the root, written by the publishers. Only the publishers can change
them, so they need no hash pinning.

- **The binary carries no library code.** The built-in `fauxql.js`
  fallback in `src/host.rs` is removed; chassis serves nothing to apps
  that the app didn't upload.
- **The upload page adds them.** When `index.html` loads one of the three
  with `<script src>` and the upload doesn't include it, the page reads
  it from the root with existing routes (`/root-namespace`, then
  `documents/<root>/doc?prefix=libs/` for its hash, then
  `documents/<root>/blob/<hash>/<file>`) and adds it to the files it
  sends, listed as "added from chassis". The server's upload handler
  doesn't change.
- **Apps pin what they upload.** An uploaded app keeps the version it was
  uploaded with; uploading again picks up the current one. An app that
  ships its own copy keeps it.
- **`clients/` in the chassis repo is the master copy**, with
  `clients/fauxql/`, `clients/chat-widget/` and `clients/payment-widget/`.
  The publishers write `libs/` from there; the app creator's sandbox
  copies from there too.


## What changes in the code

| File | Change |
|---|---|
| `src/presence.rs` | Done (240795b): heartbeats go to the presence document the root names in `presence.ticket`. Left: joining a root that has been replaced (see [Moving to the new root](#moving-to-the-new-root)) |
| `src/directory.rs` | Watches `grandfathered/` and the publications document instead of `apps/`; verifies claims; keeps the verdict cache; works out each app's name holder, latest paid collection and latest amount |
| `src/host.rs`, `src/content.rs` | Serve a published app from its latest paid collection, not `app.collection` |
| Blob garbage collection | Protects each published app's latest paid collection |
| `src/horizon.rs`, `src/payments.rs` | Look up a transaction by hash and check a payment against a price, memo and network |
| `src/wallet*.rs` | A wallet payment with a memo hash, to a destination from the root |
| `src/doc_api.rs` | `POST /apps` pays and records instead of writing the root; unpublish writes a withdrawal |
| `src/landing.rs`, `src/administration.rs`, `src/app_upload.rs` | Read the new Published list (`published_apps_by_namespace`, `is_published_app`); the landing page orders it and shows amounts, and its publish form asks for an amount |
| `src/host.rs` | Removes the `fauxql.js` fallback and `FAUXQL_JS` |
| `src/pages/upload_app.html` | Adds libraries from the root |
| `src/documents.rs` | No longer prints a root write ticket for general use |
| Installer and release | The new root's read ticket; `--update` replaces the old public root ticket in each job's environment (see [Moving to the new root](#moving-to-the-new-root)) |
| A root setup tool | Creates a root and its publications document and writes `pricing/publish`, `publications.ticket`, `presence.ticket`, `libs/` and `grandfathered/`. Run on 4939 for the real root, and anywhere for throwaway test roots |
| Docs | API.md, AGENTS.md, APP-DATA.md, FAUXQL.md, PAYMENTS.md, HARDENING.md, README.md; the app creator's prompt |

No new HTTP routes. `POST /apps` keeps its meaning (publish this app);
what it does underneath changes.


## Moving to the new root

An update doesn't move a chassis to a new root by itself.
`BOTTOM_UP_ROOT_TICKET` always wins (`join_root_document` in
`src/presence.rs`), and `install-chassis.sh` writes the old public root's
ticket into every launchd job's environment; `--update` only fills in
missing settings, so it would leave the old ticket in place. A chassis
without the variable rejoins whatever root it saved in
`.iroh-root-namespace`.

- **`--update` swaps the ticket**, but only where the job's
  `BOTTOM_UP_ROOT_TICKET` is exactly the old public root's ticket. A job
  pointed at some other root keeps it. The plist settings come from the
  installer script the update just installed (`--apply-env`), not from the
  one running `--update`, which is a release behind. Installers before
  that change (v10 and earlier) apply their own, so moving a v10 chassis
  takes the .pkg, a second `--update`, or the binary's switch below.
- **The binary carries the new root's read ticket.** A chassis whose
  root is the old public root's namespace (from the variable or
  `.iroh-root-namespace`) joins the new root instead and saves it. This
  covers hand-run chassis and data directories started before the
  installer set the variable.
- **Hand-run fleet chassis** (4949, 4950 and the scratch ones, started
  from saved env files) get their env files edited when they're moved.

The old root stays in the chassis's document store; nothing reads it
after the switch.


## Cutover

A hard cutover, agreed, and done on 2026-12-07: the presence document
(ea2491a0…) was named in the old root first, so the fleet moved its
heartbeats there while still on the old root, then in the new root; v14
carries the new root's read ticket (`ROOT_SUCCESSORS`, the installer's
`ROOT_TICKET`, with the old ticket in `REPLACED_ROOT_TICKETS`). The old
root's `presence.ticket` was written from a throwaway chassis: a root is
never among a chassis's own documents, so its HTTP write routes don't
reach it, and importing it on a fleet chassis would have.

1. Create the new root and the publications document on 4939 with the
   root setup tool. Write `pricing/publish`, `publications.ticket`, the
   `presence.ticket` the old root already names, `libs/`, and
   a `grandfathered/<name>` entry for `nobody.news` and
   `chassis.engineering`. The other apps published today
   (`Amusement Almanac with 4D find`, `Event capture for 4D search`,
   `peter.life`, `ugly.02`) aren't carried over; their owners can publish
   them again by paying.
2. Release chassis with the new root's read ticket (the release after
   v10, which ships mainnet, swaps and the presence document first), and
   move every
   chassis: the gateway, the Mac mini, 4919, 4949, 4950, Peter, and
   public installs through `--update`.
3. Abandon the old root. Chassis still on an old release keep using it,
   and anyone can still write it; nothing new reads it. Releases from
   240795b on still find the updated fleet through the shared presence
   document; older ones see only the old root's presence.


## Testing

Before the real root: a throwaway root and publications document on
4962 and 4963 (scratch chassis, already on testnet), with a test app
name (never a real one), so 4949 and 4950 stay on the real root:

- A cutover rehearsal: a chassis joined to one throwaway root, with that
  root's ticket in its environment, moves to a second throwaway root
  through the update path and keeps its presence neighbors.

- Publish from the chassis without the root's write ticket; the other
  lists it, having checked the payment itself.
- A forged entry (no payment, a payment with the wrong memo, too small an
  amount, the wrong destination, another app's payment) is ignored.
- A second app paying for a taken name doesn't get it, even paying more;
  withdrawing frees it.
- An unpaid update isn't served to other chassis; paying for it switches
  them over, and the old version keeps working until then.
- The list orders by latest amount, with grandfathered apps on top, and
  an update paid at the minimum moves an app down.
- A vandal entry under the same key doesn't hide the real one.
- With Horizon unreachable, the cached list still shows.
- Upload adds `fauxql.js` from the throwaway root's `libs/`.


## Decisions

- **Mainnet.** Publication fees are paid in mainnet USDC: a testnet reset
  would wipe the payments every publication points to. Mainnet support
  came first and is built (bbceddb); see [Mainnet](#mainnet).
  Development and testing run on testnet.
- **4939 holds the root's write ticket**, with a backup kept offline.
  Publishers need it only to change the root (prices, libraries,
  grandfathered apps, rotating the publications document), not to
  publish, so 4939 doesn't have to be online for anyone to publish.
- **Horizon** is configurable, defaulting to SDF's public server for the
  network.


## Mainnet

**Built (bbceddb).** Kept for the record: before it, every Stellar call used `STELLAR_TESTNET` (Horizon URL and USDC
issuer, in `src/payments.rs`) or `STELLAR_TESTNET_PASSPHRASE` (signing,
in `src/wallet.rs`), across `src/horizon.rs`, `src/payments.rs`,
`src/wallet*.rs`, `src/swap*.rs` and the wallet and create-app pages.

- **One network setting per chassis.** `testnet` or `mainnet`: the
  wallet page's saved choice, else `BOTTOM_UP_STELLAR_NETWORK`, read once
  at startup (a switch restarts chassis). It picks the
  passphrase, the default Horizon and Circle's USDC issuer for that
  network; `BOTTOM_UP_STELLAR_HORIZON_URL` overrides Horizon. Every call
  site takes the network from one place instead of the testnet constants.
- **Testnet-only helpers stay testnet-only.** Friendbot funding and the
  XLM-to-USDC faucet stand-in refuse on mainnet. A mainnet wallet is
  funded by its owner sending it XLM (for the account and trustline
  reserves) and USDC; the wallet page says so and shows its network.
- **Payments follow the network** (`payment/verify`, `wallet/pay`,
  `/payment/networks`), so app prices are paid on the chassis's network.
- **Swaps work on mainnet**, against bitcoin mainnet: a chassis's Stellar
  and bitcoin networks must both be mainnet or both be test networks, and
  a swap between chassis on different networks is refused. The escrow
  design was only exercised on testnet, so mainnet swaps are first tried
  with small amounts.
- **Publication verification uses the root's network**, from
  `pricing/publish`, whatever network the chassis's own wallet is on. A
  chassis whose wallet is on another network can still list publications
  but can't pay to publish; its publish form says why.
- **The seed matters more.** A mainnet wallet holds real money: the
  hot-wallet guidance in the docs applies (keep little in it; savings go
  to a hardware or hardened wallet).

The real root's `pricing/publish` says `mainnet`. Installs default to
mainnet after the cutover; the test chassis set `testnet` explicitly.


## Known gaps

- **Horizon is trusted.** A chassis believes what its Horizon says about
  a payment. A lying Horizon could list unpaid apps on the chassis that
  use it, not on others.
- **The publications document only grows.** Spam can't publish anything,
  but its entries stay. If it becomes a problem the publishers can point
  `publications.ticket` at a fresh document; valid publications would
  need re-recording there (their payments still count).
- **Names cost $0.02 to hold.** Cheap squatting is possible; the fee can
  rise for new publications without affecting old ones.
- **Rank can be bought.** That's the design, but it means the top of the
  list is whoever paid most most recently, not what's most used.
- **Every fix costs a payment.** An owner can't publish a small fix
  without paying at least the minimum, and choosing the minimum moves the
  app down.
- **A newly published app is listed once its content is reachable.**
  Other chassis fetch it through the entry's read ticket, so the
  publisher's chassis (or another holding the app) has to be online
  once after publishing for others to get it. That's true today too.
