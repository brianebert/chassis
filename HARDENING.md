# chassis hardening notes

What chassis trusts, what has been hardened, and what is still open.
Checked against the code on 2026-11-16; function names are given instead
of line numbers so this stays findable as files move.

## Trust model

Read this first. Several things that look like holes are deliberate.

1. **Write access belongs to the node, not the caller.** A document is
   writable through a chassis if that chassis holds the document's write
   capability. There is no API key, login or auth header: anything that
   can reach a chassis's HTTP port can use every write capability it
   holds. This is safe only because chassis listens on loopback
   (`127.0.0.1:4939` by default, `BOTTOM_UP_LISTEN`), so "can reach the
   port" means "is a program on this machine" (see Open #3).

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
     popular name at their own app. Whether nodes that already imported
     the old namespace follow the change has not been tested.
   - **Junk and spoofed presence.** A root writer can add arbitrary keys,
     or fake `presence/` entries that make nodes dial addresses that don't
     answer. Nothing caps the root document's size.
   - **Revocation.** Write capabilities can't be revoked in iroh-docs; the
     only remedy for abuse is rotating to a new root namespace and
     shipping a new installer.

3. **Write capabilities are bearer secrets.** Whoever holds a document's
   write ticket can write it, from anywhere, forever (see 2). Never paste
   one where it could be shared, and rotate the namespace if one leaks.

4. **The relay key in the installer is shared and public.** Fleet nodes
   connect through an authenticated iroh-services relay, and the installer
   includes the key so a new node can reach the fleet. Anyone can use that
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

## Open

Most important first.

1. **Apps share an origin when per-app origins are off.** Without
   `BOTTOM_UP_APP_ORIGINS=1` (for example behind a reverse proxy), every
   app shares one origin, so a script in any app's content can call
   another app's writable routes on behalf of whoever views it. App
   content arrives from any peer with write access to that app.
   Fix: serve each app from its own host name behind proxies too, or
   render untrusted content in a sandboxed iframe.

2. **The provider-info file isn't permission-locked.** It holds write
   tickets, but `persist_provider_info` / `persist_provider_info_sync`
   (`src/provider.rs`) write it with the default umask, unlike the
   endpoint key. Fix: create it 0600 the same way.

3. **No guard against listening publicly.** Nothing stops
   `BOTTOM_UP_LISTEN` from naming a public interface, and then every write
   capability on the node is open to the network, in cleartext (chassis
   speaks plain HTTP/1.1). Public nodes today sit behind a TLS reverse
   proxy that limits which paths it forwards. Fix: refuse a non-loopback
   listen address unless an explicit setting confirms a proxy is in
   front, and add a bearer-token check on mutating routes in that mode.

4. **`Transfer-Encoding` is ignored.** The header parser in `src/host.rs`
   only reads `Content-Length`; a chunked request is treated as having an
   empty body instead of being rejected. Harmless alone, but the classic
   setup for request smuggling behind a proxy. Fix: answer any request
   carrying `Transfer-Encoding` with 400.

5. **SVG is served as `image/svg+xml`, with no `nosniff`.** `mime_for_name`
   (`src/presenter.rs`) lets an uploaded SVG carry script, which runs when
   the SVG is opened directly. With per-app origins it runs only in that
   app's own origin. Fix: `X-Content-Type-Options: nosniff` on every
   response, and serve SVG as an attachment or from a separate origin.

6. **Writes have no rate limit beyond `POST /doc`.** Repeated blob uploads
   and document writes from one client are bounded only by the connection
   limit. Blob GC removes unreferenced content, but a client can still
   grow storage quickly. Fix: a light per-namespace limit on writes.

7. **Root-document abuse** (Trust model #2): no size cap on the root
   document, and no defence against `apps/<name>` takeover beyond
   last-writer-wins.

## Data integrity

8. **Lost updates between writers.** Changing an app is: read the current
   collection, `POST /collection` with `base`, then set `app.collection`.
   There is no compare-and-swap, so two writers (two tabs, or two nodes
   holding the same write capability) can start from the same base, and
   the second write silently drops the first's change. The same
   last-writer-wins rule decides `apps/<name>` races in the root document.
   Options, cheapest first:
   - **One writer per document.** Keep each write capability on one node;
     an in-process mutex then fully fixes the same-node case.
   - **A lease in the document itself** (owner, fencing token, expiry).
     Narrows the window but can't close it, since iroh-docs has no atomic
     compare-and-swap, and it adds latency to every write.
   - **A mergeable data model.** Store independent entries per file or
     item so iroh-docs' per-key last-writer-wins is correct by itself.
     The most work, and the only option that needs no coordination.
