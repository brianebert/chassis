# Local patch: netdev 0.45.0

`netdev-0.45.0/src/os/macos/wifi.rs`'s `get_wifi_transmit_rate` is patched
to run the real CoreWLAN/XPC call on its own `std::thread`, with the caller
bounded by a 2s `recv_timeout` on a channel, instead of calling it directly
and unconditionally inline.

Reason: on macOS, that call synchronously queries Wi-Fi transmit rate via a
CoreWLAN/XPC round-trip to the system's `wifid` daemon, with no timeout and
no async/callback variant offered by CoreWLAN itself - there's no way to
bound the underlying call directly, only how long a caller is willing to
wait for it. If `wifid` is ever unresponsive - observed in practice
immediately after a laptop sleep/wake resume - the unpatched call blocks
forever.

This function is called from two separate places inside `netwatch`
(`interfaces.rs`'s `State::new()` and `interfaces/bsd.rs`'s
`default_route()`), both from async code with no `spawn_blocking` of their
own. An earlier version of this patch fixed both of *those* call sites
instead (wrapping each in `tokio::task::spawn_blocking` + a timeout) - that
worked, but meant every current and future caller of this function had to
remember to defend against it independently, and it's why the first attempt
at fixing this only patched one of the two `netwatch` call sites and missed
the second. Fixing it here, at the one function that actually owns the
danger, protects every caller (including any not yet discovered) with a
single change, and doesn't require the caller to be running inside any
particular async runtime - deliberately `std::thread` + `mpsc`, not
`tokio::task::spawn_blocking`, since this function has no business assuming
its caller is even async at all.

Confirmed via a reproduction (real `iroh::Endpoint` as the entry point,
this one function patched with a controllable flag to simulate the hang
instead of relying on real Wi-Fi flakiness) that an unpatched hang here can
silently stall every timer in the entire process, not just interface
monitoring - this is what caused the 4949 sidecar to go completely
unresponsive for 9+ hours on 2026-08-21/22 while still answering plain HTTP
requests normally. Also confirmed as a side effect of this fix: because the
isolated thread is a plain, detached `std::thread` rather than a tokio
`spawn_blocking` task, an orphaned thread from a real hang is invisible to
tokio's runtime shutdown machinery - `Runtime::drop()`/`shutdown_timeout()`
never waits on it, unlike the earlier `spawn_blocking`-based version of
this patch, which could make a graceful `kill -INT` restart itself hang
for a chosen duration once a hang had occurred.

Root cause is upstream, in `netdev`. Draft issue at
`vendor/upstream-issues/netdev-wifi-transmit-rate-hang.md`, not yet filed.
This is a local mitigation until that's fixed there.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
upstream ships an equivalent fix: remove its line from the
`[patch.crates-io]` block, delete `vendor/netdev-0.45.0/`, bump the
`netdev`/`iroh` versions, and confirm `cargo build` still resolves cleanly.

# Local patch: iroh-gossip 0.101.0

`iroh-gossip-0.101.0/src/proto/hyparview.rs`'s `handle_connection_closed` is
patched to emit `OutEvent::DisconnectPeer(peer)` even when the peer that
just disconnected was never in our active view, not only in the
already-active case.

Reason: when a peer's very first join/dial attempt fails - before it's ever
been promoted into the active view - the unpatched code only updates
HyParView's own passive-view/peer-data bookkeeping; it never tells `net.rs`
that the connection attempt is over. `net.rs`'s own per-peer state
(`PeerState::Pending { queue }`) is keyed separately from HyParView's
active/passive views, and its redial gate is `if queue.is_empty() {
queue_dial(...) }` - once that peer's `Pending` queue has a single message
in it from the failed attempt, it can never be empty again, so `queue_dial`
is never called for that peer for the rest of the process's life. Every
later `join_peers`/rejoin attempt for that peer (including main.rs's own
wall-clock-gap-triggered restarts) just silently appends to the stuck
queue and does nothing.

The already-active branch (`remove_active` -> `remove_active_by_index`'s
`RemovalReason::ConnectionClosed` arm) already did this correctly - it was
only the not-yet-active branch that was missing it.

Confirmed as the root cause of a real incident (2026-08-22/23): after the
host machine slept overnight, 4939 lost its gossip neighbors with
4949/4950/nobody.news; 4949 and 4950 recovered a neighbor relationship with
each other within hours, but neither ever recovered one with 4939, despite
dozens of app-level rejoin attempts over 7+ hours (the existing
wall-clock-gap sleep-detection fix, see main.rs, kept firing and kept being
silently ineffective). Restarting each affected sidecar reset the actor's
peer map and always cleared it - the strongest available evidence, since
nothing short of a fresh `Gossip` actor ever did.

Validated with a deterministic, non-networked unit test added directly in
`hyparview.rs` (`proto::hyparview::chassis_patch_tests`) that drives
`State::handle` directly: request a join, then feed back a
`PeerDisconnected` for that same peer before it ever becomes active, and
assert `OutEvent::DisconnectPeer` was emitted. Confirmed failing without
this patch and passing with it (`cargo test --lib chassis_patch_tests` in
this vendor directory).

Root cause is upstream, in `iroh-gossip`. Draft issue at
`vendor/upstream-issues/iroh-gossip-hyparview-disconnect.md`, not yet filed.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
upstream ships an equivalent fix: remove its line from the
`[patch.crates-io]` block, delete `vendor/iroh-gossip-0.101.0/`, bump the
`iroh-gossip`/`iroh-docs`/`iroh` versions, and confirm `cargo build` still
resolves cleanly.

# Local patch: iroh-docs 0.101.0

`iroh-docs-0.101.0/src/engine/live.rs`'s `LiveActor::accept_sync_request` is
patched to lazily call `start_sync(namespace, vec![])` before delegating to
`self.state.accept_request`, whenever the namespace isn't already syncing.

Reason: once `Doc::leave()` has been called for a namespace, this crate
permanently rejects any peer trying to sync that namespace through this
node with `AbortReason::NotFound` - the accept check
(`engine/state.rs::accept_request`) is keyed purely on whether the
namespace is present in an internal map that only `start_sync` inserts into
and only `leave()` removes from. There is no public, cheaper way to stay
accept-eligible without also paying for `start_sync`'s full ongoing cost
(periodic reconciliation + a permanent gossip subscription with its own
perpetual shuffle timer) - confirmed by tracing `start_sync` ->
`join_peers` -> `gossip.join` (unconditional, even with zero peers) and
`iroh-gossip`'s `hyparview::State::handle` (schedules a perpetual
`shuffle_interval` timer on the first event any topic ever processes,
independent of peer-list size); `leave()`'s `gossip.quit` is the only way
to stop that timer, and it does so in the same branch that also revokes
accept-eligibility. No achievable middle state exists in the public API.

This is needed for `chassis`'s navigate-triggered-sync design (see
`../PROPOSAL-navigate-triggered-sync.md`): syncing only namespaces
currently being viewed, torn down after an idle window, and reactivated on
demand. Reactivation triggered by a *local* HTTP request is easy (just call
`start_sync` again from `main.rs`); reactivation triggered by an *incoming
peer connection* has no hook without this patch, and rejecting those
connections as the steady state for any idle-but-known namespace would
reintroduce, as routine behavior rather than a rare post-restart accident,
the exact `RemoteAbort(NotFound)`-to-peers failure class already documented
in `RESTART_CHECKLIST.md` and responsible for at least two real incidents
here (2026-08-14, 2026-08-21).

`start_sync` is already idempotent when the namespace is syncing, and fails
cleanly (propagated as a rejection, same as today) if the namespace was
never persisted to this node's local store at all - so this only changes
behavior for the "known locally, currently idle" case, not for namespaces
this node has genuinely never heard of.

Confirmed with a real two-node integration test added directly in
`tests/sync.rs` (`chassis_patch_leave_then_reaccept`): node0 creates a doc,
node1 imports and syncs it, node0 calls `leave()`, node1 writes a new entry
and re-dials node0. Confirmed failing (60s timeout, node0 never receives
the entry) with the patch temporarily reverted, and passing with it
restored. Full existing `iroh-docs` test suite (`cargo test --lib` and
`cargo test --test sync`, excluding the pre-existing `--ignored` flaky
tests and the relay-server test) still passes unmodified.

Root cause is upstream, in `iroh-docs`. Draft issue at
`vendor/upstream-issues/iroh-docs-accept-request-rejects-left-namespace.md`,
not yet filed.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
upstream ships an equivalent fix: remove its line from the
`[patch.crates-io]` block, delete `vendor/iroh-docs-0.101.0/`, bump the
`iroh-docs`/`iroh-gossip`/`iroh` versions, and confirm `cargo build` still
resolves cleanly.
