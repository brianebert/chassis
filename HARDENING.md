# bottom_up hardening notes

Findings from reviewing `bottom_up/src/main.rs` as it moves toward being the
canonical replacement for `iroh-service`. Line numbers are current as of this
writing; re-check them if the file has moved on.

## Done

Applied to `handle_empty_host_request` / `serve_empty_host_until_ctrl_c`
(lines 2562-2615 area):

1. **Body size cap** — `MAX_HOST_BODY_BYTES` (8 MiB) rejects an oversized
   `Content-Length` with `413` before allocating, instead of
   `vec![0u8; content_length]` on an attacker-controlled size.
2. **Read timeouts** — request line, header lines, and body read are each
   wrapped in `timeout(HOST_READ_TIMEOUT, …)` (10s), plus an outer
   `timeout(HOST_REQUEST_TIMEOUT, …)` (30s) around the whole per-connection
   handler so a stalled downstream await can't hold a task forever.
3. **Connection concurrency limit** — a `tokio::sync::Semaphore`
   (`HOST_MAX_CONCURRENT_CONNECTIONS`, 256 permits) bounds concurrently
   in-flight connections; once exhausted, new connections are dropped
   immediately instead of queuing unboundedly.

## Outstanding

Ranked roughly by how much it matters, most first.

1. **Stored content has full write access, no CSRF boundary.** Page content
   is injected client-side via `innerHTML` (`COLLECTION_CLIENT_JS`,
   `renderPageContent`), and the mutating endpoints (`/save-page`,
   `/add-child-page`, `/link-page`, `/unlink-page`, `/delete-page`,
   `/rename-page`) are gated only by "does this document have a write
   ticket" (`apply_host_document_edit`, line 2859) — same-origin, no
   per-request token. Since page content can arrive from any remote peer
   with write access via live sync, a single malicious or compromised
   writer can embed a `<script>` that silently calls
   `fetch('/save-page', …)` on behalf of anyone who later views that page —
   a self-propagating write, not just a defacement.
   Fix: sandbox rendering (`<iframe sandbox>` with no `allow-same-origin`),
   and/or require a CSRF token on the mutating endpoints that injected
   content can't know.

2. **`.iroh-doc-index-provider.json` isn't permission-locked.**
   `persist_provider_info` (line 3238) writes it with `tokio::fs::write` and
   the default umask, even though it holds write tickets — bearer
   capabilities for the document. Compare `load_or_create_endpoint_secret`
   (line 3194), which explicitly `chmod`s the endpoint key to `0o600`.
   Fix: apply the same `set_permissions(0o600)` treatment to the provider
   info file.

3. **No auth of the caller, only of the document.** Every write check is
   "does this doc have a write ticket," never "is this HTTP caller allowed
   to use it." `iroh-service` has a whole ACL layer (`auth.rs`) for this;
   `bottom_up` has nothing analogous. Fine while bound to loopback, but
   nothing stops `BOTTOM_UP_LISTEN` from being pointed at a public interface
   with the same posture.
   Fix: bearer-token check on mutating routes when not bound to loopback —
   the `TSS_ADMIN_TOKEN` pattern the bootstrap scripts already use for
   `iroh-service` is a reasonable model to copy.

4. **Plaintext only, no TLS.** `write_async_http_response` writes raw
   HTTP/1.1 with no transport security. Reasonable behind a
   TLS-terminating reverse proxy, but there's no guard today stopping a
   non-loopback `BOTTOM_UP_LISTEN` from serving cleartext directly.
   Fix: refuse to bind a non-loopback address unless an explicit env var
   confirms a proxy/TLS is in front.

5. **`Transfer-Encoding` isn't recognized.** The header loop in
   `handle_empty_host_request` only understands `Content-Length`; a chunked
   request silently gets treated as `content_length = 0` instead of being
   rejected. Harmless standalone (no keep-alive, no proxy in front today),
   but it's the classic setup for request smuggling once this sits behind a
   proxy that does support chunked encoding.
   Fix: `400 Bad Request` on any request carrying `Transfer-Encoding`.

6. **`.svg` blobs are served as `image/svg+xml`.** `mime_for_name`
   (line 3471) lets an uploaded SVG carry `<script>`; inert when embedded
   via `<img>`, but a direct navigation to `/blob/<hash>/<name>.svg`
   executes it in the site's origin — same underlying issue as #1 via a
   different entry point.
   Fix: `X-Content-Type-Options: nosniff` on all responses, plus either
   stripping script from uploaded SVGs or serving blob content from a
   separate origin so a successful injection can't reach the API surface.

7. **No per-namespace write-rate limiting.** The connection semaphore
   bounds concurrent connections but not repeated calls from one client.
   Each edit writes a new blob and rebuilds the whole collection chain to
   root; no garbage collection of superseded versions was found, so
   sustained churn is a storage-growth vector as much as a CPU one.
   Fix: a light rate limit on the mutating endpoints specifically.
