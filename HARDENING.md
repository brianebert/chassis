# chassis hardening notes

What chassis trusts, what has been hardened, and what is still open.
The trust model and Open are the current state; Done records fixes and
says where each one lives.

The core trust model and HTTP hardening were audited against commit
`4860cda` (2026-11-16). Later Done entries track the code that introduced
them: signed releases at `0cfcdca` (2026-11-18), payment redemption at
`1704108` (2026-11-22), and swaps at `a246105` (2026-11-22), documented at
`69f5aa1`. Swap changes since then, through `6362435` (2026-11-29), are
**reconciled here but not security-audited**: bitcoind over iroh, per-offer
windows and their limits, bitcoin fee bumps, the saved bitcoin wallet state,
and requests and quotes. Function names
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

2. **The public installer's root ticket grants write access to the fleet's
   root document, on purpose.** `install-chassis.sh` ships `ROOT_TICKET`
   with `Capability::Write` for the root namespace (`28f7400e…`). Every
   chassis has to write to the root document: it announces itself under
   `presence/<endpoint-id>` and publishes apps under `apps/<name>`. So
   anyone who downloads the installer can write any key in the root
   document. What limits the damage:
   - `apps/<name>` entries carry a signature by the app namespace's own
     write secret over the name and namespace (`verify_apps_proof` in
     `src/directory.rs`). An entry without a valid proof is ignored, so
     nobody can publish an app pointing at a namespace they can't write.
   - App content lives in each app's own namespace, which root-document
     writers cannot touch.

   What it does not limit:
   - **Name takeover.** A valid proof shows the publisher endorsed *their
     own* namespace for a name, not that the name is theirs. Two
     publishers claiming the same `apps/<name>` race under iroh-docs'
     last-writer-wins (Data integrity #8), so a root writer can point a
     popular name at their own app. Whether chassis that already imported
     the old namespace follow the change has not been tested.
   - **Junk and spoofed presence.** A root writer can add arbitrary keys,
     or fake `presence/` entries that make chassis dial addresses that don't
     answer. Nothing caps the root document's size.
   - **Revocation.** Write capabilities can't be revoked in iroh-docs; the
     only remedy for abuse is rotating to a new root namespace and
     shipping a new installer.

3. **Write capabilities are bearer secrets.** Whoever holds a document's
   write ticket can write it, from anywhere, forever (see 2). Never paste
   one where it could be shared, and rotate the namespace if one leaks.

4. **The relay key in the installer is shared and public.** Fleet chassis
   connect through an authenticated iroh-services relay, and the installer
   includes the key so a new chassis can reach the fleet. Anyone can use that
   relay with it; the cost of abuse falls on the relay's account.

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
- **The wallet** is never active behind a reverse proxy (any `Forwarded` or
  `X-Forwarded-*` header) or on a non-loopback `Host`, its approval page
  is on its own origin (`wallet.localhost`), and apps never see keys.
- **Provider info is owner-only.** `.iroh-doc-index-provider.json` holds
  write tickets. `persist_provider_info` / `persist_provider_info_sync`
  (`src/provider.rs`) now create it 0600, and tighten a file an older
  build left world-readable the next time they write it. Tests:
  `provider::tests`.
- **Request framing is unambiguous or refused.** chassis only
  understands `Content-Length` bodies. It used to treat a chunked body as
  empty and an unparseable `Content-Length` as zero, the classic setup for
  request smuggling behind a proxy. Now, before any body is read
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

5. **Root-document abuse** (Trust model #2): no size cap on the root
   document, and no defence against `apps/<name>` takeover beyond
   last-writer-wins.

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
   the second write silently drops the first's change. The same
   last-writer-wins rule decides `apps/<name>` races in the root document.
   Options, cheapest first:
   - **One writer per document.** Keep each write capability on one chassis;
     an in-process mutex then fully fixes the same-chassis case.
   - **A lease in the document itself** (owner, fencing token, expiry).
     Narrows the window but can't close it, since iroh-docs has no atomic
     compare-and-swap, and it adds latency to every write.
   - **A mergeable data model.** Store independent entries per file or
     item so iroh-docs' per-key last-writer-wins is correct by itself.
     The most work, and the only option that needs no coordination.
