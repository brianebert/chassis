# How publishing works

Any chassis can list an app in the network's Published list by paying a
small fee on Stellar, with no publisher online. The network's shared
documents are split so that only the publishers can change the rules,
while every chassis can still announce itself and record publications:

- The **root** (e134863b…), written only by the publishers, holds the
  publication fee, the app libraries, the apps listed by the publishers
  themselves, and the tickets of the other two shared documents.
- The **presence document** (ea2491a0…), written by every chassis, is
  where chassis find each other.
- The **publications document**, written by every chassis, holds one
  entry per paid publication.

Every chassis builds the Published list itself. An entry counts only if
the Stellar payment it names really happened, paid at least the fee to the
root's destination, and is bound to that exact app, name and version.
Writing to the publications document grants nothing by itself: the
payment is what publishes, and Stellar is the witness every chassis
checks.

Keep this in step with the code, as SWAPS-DESIGN.md is for swaps. The
code is in `src/publishing.rs`.


## Contents

- [The documents](#the-documents)
- [Publishing an app](#publishing-an-app)
- [Building the Published list](#building-the-published-list)
- [Updates](#updates)
- [Names, withdrawal and descriptions](#names-withdrawal-and-descriptions)
- [Listing periods](#listing-periods)
- [The fee and the order of the list](#the-fee-and-the-order-of-the-list)
- [The network the fee is paid on](#the-network-the-fee-is-paid-on)
- [Libraries in the root](#libraries-in-the-root)
- [Replaced roots](#replaced-roots)
- [Running a root](#running-a-root)
- [Known gaps](#known-gaps)


## The documents

| Document | Who writes | Holds |
|---|---|---|
| Root | Publishers only | `pricing/publish`, `publications.ticket`, `presence.ticket`, `libs/<file>`, `grandfathered/<name>` |
| Presence | Every chassis (its write ticket is `presence.ticket` in the root) | `presence/<endpoint id>` heartbeats |
| Publications | Every chassis (its write ticket is `publications.ticket` in the root) | `pub/<namespace>/<tx>` entries, one per payment and author; `withdrawn/<namespace>` |
| The app's own | The app's owners | Its files, and `app.description` |

Only the root's read ticket is built into a release (`ROOT_TICKET` in
`install-chassis.sh`). The other two documents' write tickets are read
from the root, so the publishers can replace either (with a new, empty
document) by writing a new ticket into the root, and every chassis
follows. Write access to an iroh document can't be revoked, only rotated,
so that is also the remedy for abuse.

**Presence.** A chassis writes its heartbeat to the presence document the
root names, and reads presence from both that document and the root's own
`presence/` entries. A root that names no presence document (a private or
test root) holds presence itself.

A chassis that can write the root (a publisher's) can list the whole
network at `/documents/<root>/network` (`network.html` for a page): every
chassis with a heartbeat in either document, when it was last seen, whether
it's a gossip neighbor and, with `probe=1`, whether it answers a connection
now. A phone that iOS has suspended keeps its last heartbeat, so it shows as
last seen rather than vanishing. See API.md.

**Root keys:**

| Key | Value |
|---|---|
| `pricing/publish` | `{network, asset_issuer, destination, prices: [{amount, from_ledger, days, grace_days}]}` |
| `publications.ticket` | The publications document's write ticket |
| `presence.ticket` | The presence document's write ticket |
| `libs/<file>` | A blob: `fauxql.js`, `chat-widget.js`, `payment-widget.js` |
| `grandfathered/<name>` | An app the publishers list themselves (`nobody.news`, `chassis.engineering`) |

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

`proof` (`publication_message`) can be made only by a holder of the app's
write ticket, and names one exact version of the code.

iroh-docs keeps one entry per key *per author*, and an author can only
replace or delete its own entries. So a vandal writing `pub/<namespace>/<tx>`
can add an entry next to the owner's, but can't replace or remove it.
Chassis therefore read every author's entry for a key, never just the
latest one.


## Publishing an app

The owner publishes from the landing page, which calls `POST /apps`
(`handle_paid_publish`):

1. **Check.** The chassis holds the app's write ticket, and the name isn't
   held or reserved by another app in the Published list it has built. An
   app already paid for at its current version, or listed by the
   publishers, is reported as published with nothing charged (unless the
   request is a renewal).
2. **Pay.** The chassis asks its own wallet to pay `pricing/publish`'s
   destination the amount requested (at least the current fee), in USDC,
   with the transaction's memo set to `sha256(name, 0, namespace, 0,
   collection)`, where `collection` is the app's current `app.collection`.
   The route answers `{"status": "approve", "request_id"}`, and the owner
   approves the payment in the wallet's approval window, as for any other
   wallet payment.
3. **Record.** The page calls again with the `request_id`. While the
   payment is pending the route answers `waiting`; once Horizon confirms
   it, the chassis checks the payment itself, writes the publication entry
   into the publications document, and answers `published`.

If the payment fails or is declined, nothing is written and nothing was
spent. If the chassis stops between paying and recording, the payment is
on the ledger, and the next publish request finds it by its memo among the
destination's payments and records it without paying again.

The same route takes `description_only` (save `app.description` without
publishing) and `renew` (pay again for the version already listed).


## Building the Published list

Every chassis rebuilds the list every minute from:

- **`grandfathered/` in the root.** Each entry is listed as is. Only the
  publishers can write these.
- **`pub/` in the publications document.** For each entry, from every
  author:
  1. Verify `proof` against `namespace`, `name` and `collection`.
  2. Look up `tx` on Horizon (`/transactions/<hash>` and its operations)
     and check (`check_payment`): it succeeded; its memo is the hash of
     `name, 0, namespace, 0, collection`; one of its operations pays at
     least the fee in effect at its ledger, in USDC from `pricing/publish`'s
     issuer, to its destination. The amount paid and the ledger close time
     are remembered.
  3. If both hold, the entry is a valid claim on `name` for `namespace`,
     paying for `collection`.
- **`withdrawn/` in the publications document**, which ends claims (see
  [Withdrawal](#names-withdrawal-and-descriptions)).

It also rebuilds on any change to either document. On the minute timer it
checks that the publications document still has gossip neighbors. After
two checks in a row with none, while presence knows other chassis and the
lid is open, it leaves the document and joins it again. Otherwise a chassis
that lost them (a sleep, a network blip, an iOS suspend) would keep a stale
list, missing new publications and withdrawals, until it restarted.

Horizon's answers are cached on disk by transaction hash
(`.publication-transactions.json`), so each chassis asks about a payment
once, and a chassis that can't reach Horizon keeps the list it last built.
Entries that fail are remembered as failed, so spam costs one Horizon
lookup per entry per chassis. A transaction Horizon doesn't know yet is
asked about again after a minute, doubling up to a day.

Several entries can name the same namespace and transaction (a vandal can
copy an entry and change its `read_ticket`). They're the same claim; the
read tickets' addresses are merged, and junk ones just fail to dial.


## Updates

An app's code is its collection, the set of files `app.collection` points
at. A payment covers one collection, so:

- **Publishing an update means paying again.** When the owner's current
  code differs from what was paid for, the landing page says so and offers
  **Publish update**, which pays for the new collection and records it.
- **Visitors get the latest paid version.** For a published app, chassis
  serves the collection from its latest valid payment (by ledger order),
  not whatever `app.collection` says now. An unpaid change is visible only
  on the owner's own chassis until it's paid for.
- **Data stays free.** Only the code is pinned. Everything the app keeps
  in documents (posts, votes, chat, fauxql tables, `app.description`)
  changes without paying.
- **Paid versions are kept.** Blob garbage collection protects each
  published app's latest paid collection (`paid_collections`), even after
  `app.collection` moves on, so visitors never see a half-updated app.
- **Grandfathered apps** are served from their current `app.collection`:
  their owners are the publishers.


## Names, withdrawal and descriptions

- **First payment wins a name.** When valid claims from different apps
  name the same app name, the app whose first payment for it was earliest
  on the ledger (lowest paging token) holds it, for as long as it stays
  published. Later payments by the same app (updates, renewals) keep it.
  Every chassis reaches the same answer from the same ledger, without
  coordinating. The amount paid never decides who holds a name, so no one
  can outbid an owner for theirs.
- **The payment binds name, app and code.** The memo covers name,
  namespace and collection, so a payment can't be reused for another
  name, app or version. Renaming means paying again.
- **Withdrawal** (unpublishing) is free and needs no one else. The owner's
  **Withdraw** button writes `withdrawn/<namespace>` into the publications
  document, holding a namespace signature over `withdraw, 0, name, 0,
  namespace, 0, tx` (`withdrawal_message`), where `tx` is the app's latest
  payment. Every payment for that app up to and including `tx` stops
  counting and the name is free. Republishing pays again: when Publish
  looks on the ledger for a payment already made for this exact version,
  it only takes one newer than any payment a publication of the app
  already names, so a withdrawn (or lapsed) payment isn't picked up again.
- **Descriptions** come from the app's own document (`app.description`),
  which only its owners can write, so they change without paying and can't
  be altered by anyone else. The publication entry doesn't carry one.


## Listing periods

Each payment lists an app for `days` (30) and keeps its name reserved for
`grace_days` (7) more, so its owner can renew before anyone else takes it.
Grandfathered apps never expire.

- **The period runs from the payment's ledger close time**, which every
  chassis reads from Horizon, so they all drop an app at the same moment.
- **The numbers live in `pricing/publish`**, on each price, so a change
  applies only to payments made after it. A price without `days` lists
  with no time limit.
- **Renewing is paying again**, for the same version or a new one. The
  landing page shows each paid app's days left, and its owner gets a
  **Renew** button in the last 7 days. A renewal of the same version
  carries the same memo as the payment before it, so only a payment newer
  than the app's latest counted one is taken as new.
- **In the grace period** the app is off the Published list (its owner
  keeps it under Imported, with a note saying until when the name is
  reserved), and no other app can take the name: the publish route
  refuses, and a payment someone makes anyway doesn't win it.
- **A lapse past the grace period ends the claim**, as a withdrawal does:
  payments before the lapse no longer count, for the name either. An
  owner who pays again later starts over and gets the name only if it's
  still free.


## The fee and the order of the list

- **$0.02 in USDC minimum**, set by `pricing/publish` in the root. The
  owner can pay more; the publish form asks how much, with the minimum
  filled in.
- Each price carries the ledger it applies from, so a later change
  doesn't invalidate earlier publications: a payment is checked against
  the minimum in effect at its own ledger.
- The destination and issuer come from the root, never from the request,
  so a payer can't name their own.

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


## The network the fee is paid on

The root's `pricing/publish` says `mainnet`: publication fees are real
USDC, since a testnet reset would wipe the payments every publication
points to. Verification uses the root's network whatever network the
chassis's own wallet is on, so every chassis lists the same apps.

Paying needs the chassis wallet on that network. Installs default to
testnet, so to publish, the owner switches the wallet to mainnet on the
wallet page, opens the Stellar account and funds it with XLM (account and
trustline reserves) and USDC (see [PAYMENTS.md](PAYMENTS.md#opening-a-mainnet-account)). A chassis
whose wallet is on testnet can list publications but its publish request
is refused with the reason.


## Libraries in the root

`fauxql.js`, `chat-widget.js` and `payment-widget.js` live under `libs/`
in the root, written by the publishers. Only the publishers can change
them, so they need no hash pinning.

- **The binary carries no library code.** chassis serves nothing to apps
  that the app didn't upload.
- **The upload page adds them.** When `index.html` loads one of the three
  with `<script src>` and the upload doesn't include it, the page reads
  it from the root with existing routes (`/root-namespace`, then
  `documents/<root>/doc?prefix=libs/` for its hash, then
  `documents/<root>/blob/<hash>/<file>`) and adds it to the files it
  sends, listed as "added from chassis".
- **Apps pin what they upload.** An uploaded app keeps the version it was
  uploaded with; uploading again picks up the current one. An app that
  ships its own copy keeps it.
- **`clients/` in the chassis repo is the master copy**, with
  `clients/fauxql/`, `clients/chat-widget/` and `clients/payment-widget/`.
  The publishers write `libs/` from there; the app creator's sandbox
  copies from there too.


## Replaced roots

When the publishers replace the root itself, a release names the
successor. A chassis whose root is a replaced one joins its successor
instead and saves it (`ROOT_SUCCESSORS` in `src/presence.rs`), whether the
old root comes from `BOTTOM_UP_ROOT_TICKET` or from the saved
`.iroh-root-namespace`. `install-chassis.sh --update` also rewrites a
job's `BOTTOM_UP_ROOT_TICKET` when it is exactly a replaced root's ticket
(`REPLACED_ROOT_TICKETS`); a job pointed at any other root keeps it.
`BOTTOM_UP_ROOT_SUCCESSOR=<old namespace>=<new ticket>` adds one successor
for rehearsing a move between test roots.

The previous shared root (28f7400e…) is replaced this way. Anyone can
still write it, and chassis on releases before v14 still read it; nothing
current does.

A root without `publications.ticket` (a private or test root) is treated
as publicly writable: publishing writes `apps/<name>` into it directly
(`src/directory.rs`), with no payment. `POST /apps` then takes
`{namespace, name?, description?}` and answers `{name, namespace,
description?}`; `POST /apps/<name>/delete` removes the `apps/<name>` entry,
only if this chassis wrote it (iroh-docs' same-author rule).


## Running a root

- **4939 holds the root's write ticket**, with a backup kept offline.
  Publishers need it only to change the root (prices, libraries,
  grandfathered apps, replacing the presence or publications document),
  not for anyone to publish, so 4939 doesn't have to be online.
- **Horizon** is configurable (`BOTTOM_UP_STELLAR_HORIZON_URL`), defaulting
  to SDF's public server for the network.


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
- **Only the chassis wallet pays.** An external wallet such as Freighter
  could pay with the same memo, but the landing page doesn't offer it.
- **A newly published app is listed once its content is reachable.**
  Other chassis fetch it through the entry's read ticket, so the
  publisher's chassis (or another holding the app) has to be online
  once after publishing for others to get it.
