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

Root cause is upstream, in `netdev` (draft issue on file, originally aimed
at `netwatch` before this fix moved to the more precise location - update
before filing). This is a local mitigation until that's fixed there.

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

Root cause is upstream, in `iroh-gossip`. Not yet filed as an issue - draft
it from this file's contents if/when asked to.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
upstream ships an equivalent fix: remove its line from the
`[patch.crates-io]` block, delete `vendor/iroh-gossip-0.101.0/`, bump the
`iroh-gossip`/`iroh-docs`/`iroh` versions, and confirm `cargo build` still
resolves cleanly.
