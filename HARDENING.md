# chassis hardening notes

What chassis trusts, what has been hardened, and what is still open.
The trust model and Open are the current state; Done records fixes and
says where each one lives.

The core trust model and HTTP hardening were audited against commit
`4860cda` (2026-11-16). Later Done entries track the code that introduced
them: signed releases at `0cfcdca` (2026-11-18), payment redemption at
`1704108` (2026-11-22), and swaps at `a246105` (2026-11-22), documented at
`69f5aa1`. Everything after that is **reconciled here but not
security-audited**:
- through `6362435` (2026-11-29): bitcoind over iroh, per-offer windows
  and their limits, bitcoin fee bumps, the saved bitcoin wallet state, and
  requests and quotes;
- through `e065a0c` (2026-12-07): mainnet, serving several bitcoin
  networks each with its own access list, wallet birthday scans, the
  default remote bitcoind peer (Trust model #5; its Esplora fallback was
  removed after v15),
  paid publishing and the root switch (switched on in v14: Open #9),
  and the installer's `--apply-env`, `--data-dir` and launchd restart
  changes;
- through `c09228c` (2026-12-08): the wallet's network picker and
  restart-on-switch, bitcoin from bitcoind only (the Esplora fallback
  removed), bitcoind-over-iroh reply limits enforced while streaming,
  calls rebuilt from their parameters and paced under each client's call
  limit, raw-byte block replies, block-filter scans, and publish and
  withdraw refusals as 400.

Function names
are given instead of line numbers so this stays findable as files move.

## Trust model

Read this first. Several things that look like holes are deliberate.

1. **Write access belongs to the chassis, not the caller.** A document is
   writable through a chassis if that chassis holds the document's write
   capability. There is no API key, login or auth header: anything that
   can reach a chassis's HTTP port can use every write capability it
   holds. chassis listens on loopback (`127.0.0.1:4939` by default,
   `BOTTOM_UP_LISTEN`), so "can reach the port" means "is a program on
   this machine, or a web page that machine's browser has open". Loopback
   narrows who can call; it doesn't make every caller trustworthy. The
   security boundary is this machine plus the browser-origin controls
   under Done (per-app origins, `Origin` checks on POSTs) - any local
   process can still use every capability the chassis holds. chassis refuses
   to start on any other address unless
   `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN=1` says a proxy or firewall is in
   front (see Done).

2. **Every chassis writes two shared documents; only publishers write the
   root.** The installer ships a *read* ticket for the root
   (`e134863b…`, `ROOT_TICKET` in `install-chassis.sh`), which holds the
   publication fee, the libraries, the grandfathered apps and the tickets
   of two documents every chassis can write: the publications document
   (`publications.ticket`) and the presence document (`presence.ticket`).
   So anyone can write those two. What limits the damage:
   - A publication entry counts only if the Stellar payment it names
     really happened, paid at least the fee to the root's destination with
     a memo binding that app, name and collection (`check_payment`,
     `src/publishing.rs`), and carries a signature by the app namespace's
     write secret. Anything else is ignored. A name belongs to whoever
     paid for it first, not whoever paid most or wrote last.
   - App content lives in each app's own namespace, which writers of the
     shared documents cannot touch.
   - The publishers can replace either shared document by writing a new
     ticket into the root; every chassis follows.

   What it does not limit:
   - **Junk and spoofed presence.** A writer can add arbitrary entries to
     either document, or fake `presence/` entries that make chassis dial
     addresses that don't answer. Nothing caps their size. The network
     view (`/documents/<root>/network`, API.md) lists those fake entries
     too, and its probe dials them; it answers only on the bare loopback
     origin of a chassis that can write the root, so only a publisher
     sees or triggers it.
   - **Revocation.** Write capabilities can't be revoked in iroh-docs; the
     remedy is a new document named from the root.

   The previous shared root (`28f7400e…`) gave every chassis write
   access. Current releases move off it (`ROOT_SUCCESSORS`,
   `src/presence.rs`) and nothing current reads it, but anyone can still
   write it, so chassis on releases before v14 see whatever is written
   there.

3. **Write capabilities are bearer secrets.** Whoever holds a document's
   write ticket can write it, from anywhere, forever (see 2). Never paste
   one where it could be shared, and rotate the namespace if one leaks.

4. **The relay key in the installer is shared and public.** Fleet chassis
   connect through an authenticated iroh-services relay, and the installer
   includes the key so a new chassis can reach the fleet. Anyone can use that
   relay with it; the cost of abuse falls on the relay's account.

5. **A wallet trusts its bitcoind for chain data, and installs default to
   the project's.** The installer sets `BOTTOM_UP_BITCOIN_RPC_PEER` to a
   chassis serving the project's bitcoind (`install-chassis.sh`,
   `BITCOIN_RPC_PEER`), unless the job sets its own
   `BOTTOM_UP_BITCOIN_RPC_URL`.
   - **What the peer learns.** The wallet reads whole blocks, or block
     filters that it matches locally, so the peer doesn't learn its
     addresses. It learns roughly when the wallet was made (where its
     first scan starts), every transaction it broadcasts, the outpoints a
     swap asks about (`gettxspendingprevout`), and, when scanning by
     filter, which blocks the wallet fetched whole: those hold its
     transactions, or matched falsely.
   - **What the peer can do.** Withhold or invent blocks and mempool
     transactions: a wrong balance, or a swap that doesn't see a redeem
     or refund in time. A chassis that needs better uses its own bitcoind.
   - **No public-server fallback.** Until v15, a peer that didn't
     answer within 8 s sent the wallet to the network's public Esplora
     server, which then learned the wallet's addresses. Now the wallet
     waits for the peer (`bitcoin_backend`, `src/bitcoin_wallet.rs`), so
     no third party learns them; the cost is that bitcoin stops while
     the peer is away.
   - **`any` on a serving chassis means anyone on the network.** Only
     read and broadcast calls are forwarded (`RPC_SERVED_METHODS`), so
     the risk is load, bounded in `serve_rpc_request`
     (`src/bitcoin_rpc.rs`): 6,000 calls a minute per client, 4 requests
     at a time, at most 10 block-sized calls a request, params rebuilt to
     fixed shapes (`sanitize_rpc_request`: no fully decoded blocks), and
     a 64 MiB reply cap applied while bitcoind's reply streams in
     (`post_capped`). Before this the cap was checked only after the whole
     reply had been read and parsed, and params passed through as sent, so
     one request could make the serving chassis hold gigabytes (found in
     review, 2026-12-07).

## Done

- **HTTP request limits** (`src/host.rs`, `src/config.rs`): an 8 MiB body
  cap (`MAX_HOST_BODY_BYTES`, rejected with 413 before allocating),
  timeouts on the request line, headers and body, an outer per-request
  timeout, and a 256-connection semaphore
  (`HOST_MAX_CONCURRENT_CONNECTIONS`).
- **Endpoint key file** is created with mode 0600 (`src/provider.rs`), and
  so is the wallet store (`src/wallet_store.rs`).
- **`POST /doc` rate limit**: 30 new documents a minute, globally
  (`DOC_CREATE_RATE_LIMIT`, `src/doc_request.rs`). It is the one route
  that creates state without an existing capability.
- **Per-app browser origins** (`src/app_origins.rs`, on when
  `BOTTOM_UP_APP_ORIGINS=1`, which the installer sets): each app is served
  from its own `<label>.localhost` origin, so apps can't read each other's
  storage. POSTs with a foreign `Origin` are refused, and admin routes
  refuse any app origin. This closes most of the old "stored script calls
  a mutating route" problem for local installs.
- **Write tickets go only to the owner.** `GET .../ticket` includes
  `write_ticket` only on the bare loopback origin, or on an app's own
  origin for that app's own document; never on another app's origin,
  through a proxy or on an unknown host (`src/host.rs`). Before
  2026-12-16 any app could fetch the write ticket of every document its
  chassis could write, the root's included on a publisher's chassis.
  A ticket fetched that way can't be revoked; the remedy is rotating the
  document.
- **The wallet** is never active behind a reverse proxy (any `Forwarded` or
  `X-Forwarded-*` header) or on a non-loopback `Host`, its approval page
  is on its own origin (`wallet.localhost`), and apps never see keys.
- **Provider info is owner-only.** `.iroh-doc-index-provider.json` holds
  write tickets. `persist_provider_info` / `persist_provider_info_sync`
  (`src/provider.rs`) now create it 0600, and tighten a file an older
  build left world-readable the next time they write it. Tests:
  `provider::tests`.
- **Request framing is unambiguous or refused.** chassis only
  understands `Content-Length` bodies, so anything else is refused rather
  than guessed at (treating a chunked body as empty is the classic setup
  for request smuggling behind a proxy). Before any body is read
  (`read_request_headers` / `request_body_length`, `src/host.rs`):
  - any `Transfer-Encoding` header gets 400, whatever its value and
    whatever else the request says;
  - a `Content-Length` that isn't a plain run of digits (non-numeric,
    negative, signed) or overflows gets 400;
  - more than one `Content-Length` header gets 400, even with identical
    values;
  - a malformed header line (no colon, empty name, whitespace before the
    colon, a folded continuation line, or bytes that aren't UTF-8) gets
    400, as RFC 9112 requires;
  - a single valid value over 8 MiB still gets 413.

  Malformed input gets a 400 response, not a dropped connection. Tests:
  `host::tests`.
- **Release binaries are signed, and updates check the signature.**
  `release/build.sh` signs `bottom_up` with a Developer ID Application
  certificate (hardened runtime, identifier `engineering.chassis.bottom_up`)
  and has Apple notarize it. `install-chassis.sh --update` refuses a
  downloaded binary not signed by team `8LZB8WN288` before stopping
  anything. `chassis.sha256` alone came from the same release as the
  binary, so it caught a corrupt download but not a tampered release.
  An install still on v7 or earlier runs its old updater for that one
  update, so the move to the first signed release is not checked.
- **Payments are redeemed once per chassis, and receipts can be checked.**
  Payments are Stellar only: EVM payments, whose only proof was a public
  transaction hash anyone could redeem, were removed. Every redeemed
  transaction hash is appended to `redeemed-payments.txt` in `DATA_DIR`
  (mode 0600, fsynced before the redemption counts) and loaded at startup
  (`claim_payment_source`, `load_redeemed_payments`, `src/payments.rs`),
  and `verify_stellar_payment` refuses a transaction applied more than
  `PAYMENT_MAX_AGE` before it is submitted. Receipts now carry the signed
  message and the signer's endpoint id. Tested live on testnet: a replay
  was refused in the same process, after a restart, and on a fresh chassis
  once the payment was over 10 minutes old. Tests:
  `payments::redemption_tests`.
- **Swaps trust nothing a peer says until it's checked.** Swap messages
  (`chassis/swap/1`, `src/swap.rs`) are accepted only from the swap's own
  counterparty, capped at 64 KiB, and a chassis moves its own funds only
  on its owner's word: Accept on an offer, Quote on a request, or, for a
  taker that asked for a quote, the confirmation of its own request, whose
  terms the quote must match exactly. For an offer the taker rebuilds the
  escrow's three transactions and compares them byte for byte, then checks
  its signers, thresholds and balance on Horizon (`validate_escrow`,
  `src/swap_escrow.rs`); for a quote it rebuilds all four transactions and
  checks the fees, time limit and signatures before signing
  (`check_quote`), then checks the escrow it created
  (`validate_quote_escrow`); the maker checks the bitcoin lock pays the agreed
  amount to the agreed script before redeeming. The wallet API that
  drives swaps answers only POSTs from the wallet page's own origin.
- **Non-loopback listening needs an explicit override.** At startup
  `resolve_listen_address` (`src/host.rs`) resolves `BOTTOM_UP_LISTEN`
  once, and `validate_listen_addresses` refuses the result if any address
  isn't loopback, unless `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN=1` is set,
  which logs a warning. `0.0.0.0`, `[::]` and IPv4-mapped addresses are
  refused too, and so is a name resolving to a mix of loopback and other
  addresses. The host then binds exactly the validated addresses (all of
  them: `localhost` gets both 127.0.0.1 and ::1), never the name, so DNS
  can't hand the bind a different answer than the check saw. This is a
  guard, not authentication: with the override set, the chassis is still
  open to whoever reaches it, over plain HTTP (Open #2 covers adding a
  token). Tests: `host::tests`.

## Open

Most important first.

1. **Apps share an origin when per-app origins are off.** Without
   `BOTTOM_UP_APP_ORIGINS=1` (for example behind a reverse proxy), every
   app shares one origin, so a script in any app's content can call
   another app's writable routes on behalf of whoever views it. App
   content arrives from any peer with write access to that app.
   Fix: serve each app from its own host name behind proxies too, or
   render untrusted content in a sandboxed iframe.

2. **No caller authentication when deliberately exposed.** With
   `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN=1`, every write capability on the
   chassis is open to whoever reaches the port, in cleartext. Public chassis
   today sit behind a TLS reverse proxy that limits which paths it
   forwards. Fix: a bearer-token check on mutating routes whenever the
   override is set.

3. **SVG is served as `image/svg+xml`, with no `nosniff`.** `mime_for_name`
   (`src/presenter.rs`) lets an uploaded SVG carry script, which runs when
   the SVG is opened directly. With per-app origins it runs only in that
   app's own origin. Fix: `X-Content-Type-Options: nosniff` on every
   response, and serve SVG as an attachment or from a separate origin.

4. **Writes have no rate limit beyond `POST /doc`.** Repeated blob uploads
   and document writes from one client are bounded only by the connection
   limit. Blob GC removes unreferenced content, but a client can still
   grow storage quickly. Fix: a light per-namespace limit on writes.

5. **Shared-document abuse** (Trust model #2): no size cap on the
   publications and presence documents, which every chassis can write.

6. **One payment can be credited once per chassis, within 10 minutes.**
   Horizon answers a resubmitted transaction with its original success
   (confirmed live), so a signed envelope "verifies" again wherever it is
   resubmitted. Each chassis refuses one it has already redeemed (see Done)
   and any transaction applied more than `PAYMENT_MAX_AGE` (10 minutes)
   earlier, but two chassis don't share their records: inside that window
   the holder of the envelope, normally the payer, can redeem it once on
   each. That matters most for `/create-app`, where it would start a
   second paid sandbox on a second create-app chassis. Fix, if it matters:
   bind each payment to one chassis, e.g. a memo naming the chassis's endpoint
   id, which `payment-widget.js` would have to set.

7. **A swap taker that goes offline can lose its bitcoin to a modified
   maker.** At Accept the taker signs the escrow's buyer transaction and
   sends the signature in `Locked`; an unmodified maker submits that claim,
   with the secret, in the same step as its bitcoin redeem
   (`deliver_claim`, `src/swap.rs`), and never reclaims after redeeming. So
   with an unmodified maker an offline taker loses nothing. But the reclaim
   is pre-authorized and anyone can submit it after `reclaim_after`, so a
   maker running changed code could redeem, skip the delivery and reclaim.
   Against that, the taker has to claim for itself before `reclaim_after`,
   at least W/2 and 3 hours by default after the redeem; if it can't, the
   swap ends `lost`. That part is inherent to hash time locks. The
   remaining fix is a watchtower: the same signature given to an always-on
   chassis the taker trusts, which submits the claim when the secret
   appears on bitcoin. Until then: a longer window (the maker picks it
   per offer, default `BOTTOM_UP_SWAP_WINDOW_SECS`; a taker refuses one
   outside 6–48 hours, or 300 seconds–48 hours on regtest), or keeping the
   taker awake for the swap. Also: a taker that crashes
   between broadcasting its lock and saving the lock's txid needs its
   refund found by hand. See [SWAPS.md](SWAPS.md#staying-online).

## Data integrity

8. **Lost updates between writers.** Changing an app is: read the current
   collection, `POST /collection` with `base`, then set `app.collection`.
   There is no compare-and-swap, so two writers (two tabs, or two chassis
   holding the same write capability) can start from the same base, and
   the second write silently drops the first's change. (Published names
   aren't decided this way: the earliest valid payment holds a name, see
   [PUBLISHING-DESIGN.md](PUBLISHING-DESIGN.md#names-withdrawal-and-descriptions).)
   Options, cheapest first:
   - **One writer per document.** Keep each write capability on one chassis;
     an in-process mutex then fully fixes the same-chassis case.
   - **A lease in the document itself** (owner, fencing token, expiry).
     Narrows the window but can't close it, since iroh-docs has no atomic
     compare-and-swap, and it adds latency to every write.
   - **A mergeable data model.** Store independent entries per file or
     item so iroh-docs' per-key last-writer-wins is correct by itself.
     The most work, and the only option that needs no coordination.

9. **Paid publishing isn't audited.** Payment checks, name holding,
   listing periods and the move to a successor root (`ROOT_SUCCESSORS`,
   `src/presence.rs`) are tested on test chassis and throwaway roots, not
   reviewed by anyone outside the project.

10. **The installer's trust anchors are only as good as the release.**
    The root ticket and the default bitcoind peer are constants in a
    downloaded script. The binary's signature is checked on update; the
    script is trusted because it comes from the same release, so a
    compromised release or GitHub account changes both.
