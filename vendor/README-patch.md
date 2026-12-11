# Vendored crate patches

chassis builds against patched copies of three crates, applied through
`[patch.crates-io]` in [`../Cargo.toml`](../Cargo.toml). Each section
says what changed, why, how it was tested and how to drop it. Draft
upstream issues are in [`upstream-issues/`](upstream-issues/); none has
been filed yet.

| Crate | Patch | Fixes |
|---|---|---|
| netdev 0.45.0 | [1. Bounded Wi-Fi query](#1-netdev-bounded-wi-fi-transmit-rate-query) | A macOS Wi-Fi query that could freeze the whole process |
| iroh-gossip 0.101.0 | [2. Disconnect before active](#2-iroh-gossip-disconnect-a-peer-that-never-became-active) | A failed first dial that blocked redials forever |
| iroh-gossip 0.101.0 | [3. Send-side peer bookkeeping](#3-iroh-gossip-register-peers-we-only-send-to) | The root cause of "stuck at zero gossip neighbors" |
| iroh-gossip 0.101.0 | [4. Dial timeout](#4-iroh-gossip-time-out-dials) | A dial that never resolved, success or failure |
| iroh-gossip 0.101.0 | [5. Diagnostic counters](#5-iroh-gossip-diagnostic-counters) | Diagnostics only, no behaviour change |
| iroh-docs 0.101.0 | [6. Re-accept after leave](#6-iroh-docs-accept-sync-for-a-namespace-that-left) | Peers refused for a known but idle namespace |
| iroh-docs 0.101.0 | [7. Join gossip after sync](#7-iroh-docs-tell-gossip-about-a-peer-after-a-successful-sync) | A missing path from "sync worked" to gossip |

Incident dates refer to the project's own running chassis, identified by HTTP port
(4939, 4949, 4950) or by host name.

## 1. netdev: bounded Wi-Fi transmit-rate query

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
monitoring - this is what caused the 4949 chassis to go completely
unresponsive for 9+ hours on 2026-08-21/22 while still answering plain HTTP
requests normally. Also confirmed as a side effect of this fix: because the
isolated thread is a plain, detached `std::thread` rather than a tokio
`spawn_blocking` task, an orphaned thread from a real hang is invisible to
tokio's runtime shutdown machinery - `Runtime::drop()`/`shutdown_timeout()`
never waits on it, unlike the earlier `spawn_blocking`-based version of
this patch, which could make a graceful `kill -INT` restart itself hang
for a chosen duration once a hang had occurred.

Which code still reaches this patched copy: iroh itself uses netwatch 0.20
with netdev 0.48, and netdev 0.48 compiles the Wi-Fi query only with its
non-default `apple-wifi-extra` feature. Nothing in chassis's dependency
tree turns that feature on (`cargo tree -e features -i netdev@0.48.1`), so
iroh's own interface monitoring never makes the call. This patched 0.45
copy is still used by iroh-services 1.0, through portmapper and netwatch
0.19, which do make it. netdev 0.48's `get_wifi_transmit_rate`
(`src/os/macos/wifi.rs`) is still unbounded, so if anything ever enables
`apple-wifi-extra`, it needs the same patch.

Root cause is upstream, in `netdev`. Draft issue at
`vendor/upstream-issues/netdev-wifi-transmit-rate-hang.md`, not yet filed.
This is a local mitigation until that's fixed there.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
nothing uses netdev 0.45 (iroh-services moves past netwatch 0.19) or
upstream ships an equivalent fix: remove its line from the
`[patch.crates-io]` block, delete `vendor/netdev-0.45.0/`, and confirm
`cargo build` still resolves cleanly.

## 2. iroh-gossip: disconnect a peer that never became active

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
later `join_peers`/rejoin attempt for that peer (including chassis's own
wall-clock-gap-triggered restarts, `src/sleep_aware.rs`) just silently appends to the stuck
queue and does nothing.

The already-active branch (`remove_active` -> `remove_active_by_index`'s
`RemovalReason::ConnectionClosed` arm) already did this correctly - it was
only the not-yet-active branch that was missing it.

Confirmed as the root cause of a real incident (2026-08-22/23): after the
host machine slept overnight, 4939 lost its gossip neighbors with
4949/4950/nobody.news; 4949 and 4950 recovered a neighbor relationship with
each other within hours, but neither ever recovered one with 4939, despite
dozens of app-level rejoin attempts over 7+ hours (the existing
wall-clock-gap sleep-detection fix, `src/sleep_aware.rs`, kept firing and kept being
silently ineffective). Restarting each affected chassis reset the actor's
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

## 3. iroh-gossip: register peers we only send to

`iroh-gossip-0.101.0/src/proto/state.rs`'s `handle_out_event` - the
top-level, multi-topic forwarder that sits between each topic's own
HyParView state and `net.rs`'s actual connection teardown - is patched in
two places:

1. Its `topic::OutEvent::SendMessage` arm now registers
   `conns.entry(to).or_default().insert(topic)` (`conns` is
   `peer_topics: HashMap<PeerId, HashSet<TopicId>>`), the same bookkeeping
   the `RecvMessage` branch above it already did.
2. Its `topic::OutEvent::DisconnectPeer` arm's "is this peer still needed
   by another topic" check no longer uses
   `list.remove(&topic) || list.is_empty()` (short-circuits to `true`
   whenever *this* topic was present, regardless of what else remains in
   the set) - it now checks `list.is_empty()` strictly after the removal.

Reason: `conns` was populated *only* by inbound `RecvMessage`, never by
anything we send. A peer we only ever dial - which is every peer whose
join attempt fails before it replies, and every peer we're retrying after
a prior disconnect - was never registered. The next time that topic's own
HyParView state correctly decided to disconnect them (see #2, which makes that decision correctly even for a
peer that never reached the active view), `handle_out_event` found no
entry for the peer in `conns`, assumed some other topic must still need
them, and silently dropped the `DisconnectPeer` instead of forwarding it
to `net.rs`. `net.rs`'s own per-peer `PeerState::Pending` queue
(`net.rs:760`) is only cleared by a *forwarded* `DisconnectPeer`
(`net.rs:732-736`); without it, that peer's redial gate
(`if queue.is_empty() { queue_dial(...) }`, `net.rs:695`) stays blocked
forever, on every future `JoinPeers` command, for every topic that peer
participates in - not just the one that failed to disconnect them.

This is the actual root cause of the "gossip stuck at zero neighbors for
hours" problem this project chased for weeks. It fully explains what every prior
mitigation attempt (the periodic full-peer-list rejoin in
`src/presence.rs`, the empty-neighbor-triggered forced restart, and the
`on_sync_finished` gossip-join patch, #7) was retrying against: a gate
that closes itself, permanently, after a peer's *second* disconnect on a
given topic if nothing else has recently received a message from them -
which is the normal case for exactly the peers most likely to need a
successful rejoin. Confirmed directly in production logs across all three
local chassis and nobody.news on 2026-08-30/31: each peer's first
post-incident disconnect correctly forwarded (an earlier `RecvMessage` had
incidentally already registered it in `conns`); every disconnect after
that, for the rest of the process's life (~900 rejoin attempts over 9.75
hours in one case), was silently swallowed here.

The second change (the `||` short-circuit) is a related but lower-severity
bug found while fixing the first: without it, a peer shared by two topics
has its connection torn down the moment *either* topic disconnects them,
even though the other still wants it - wasteful (an extra reconnect) but
not the permanent-stuck-forever failure the first change fixes.

Confirmed with two unit tests added directly in `state.rs`
(`proto::state::chassis_patch_tests`): `send_only_peer_disconnect_reaches_transport_layer`
drives the real `State::handle` API through a Join-then-PeerDisconnected
sequence with no reply ever received, and asserts the top-level
`DisconnectPeer` is forwarded - confirmed failing without the first change
and passing with it. `shared_peer_disconnect_on_one_topic_keeps_connection_for_sibling_topic`
calls the private `handle_out_event` directly with a peer pre-registered
under two topics, and asserts disconnecting on one topic doesn't clear the
other's registration or forward a teardown - confirmed failing without the
second change and passing with it. Full existing `iroh-gossip` test suite
(`cargo test --lib` and `cargo test --test sim --features test-utils`)
still passes unmodified.

Root cause is upstream, in `iroh-gossip`. No draft issue written yet.

Lives in the same vendored copy as #2.

## 4. iroh-gossip: time out dials

`iroh-gossip-0.101.0/src/net.rs`'s `Dialer::queue_dial` now wraps its
`Endpoint::connect` call in a 30-second timeout (`DIAL_TIMEOUT`, via a new
`bounded_connect` helper), instead of calling it with no bound at all.

Reason: `iroh`'s own `Endpoint::resolve_remote` (`socket.rs:1320-1332`,
called internally by `connect`) awaits a oneshot reply from its
`RemoteStateActor` with no timeout of its own - if that actor's
address-lookup task ever stalls (a relay request hanging on a half-open
connection is enough), the whole connect future never resolves, success or
failure. `queue_dial`'s own dedup (`is_pending`, keyed on
`pending_dials`) means nothing can start a fresh dial to that peer until
the stuck one completes - which, per `resolve_remote`'s code, might be
never. chassis's own docs-ALPN dials (`refreshed_sync_peers` and the
periodic resync in `src/presence.rs`) already wrap every connect in an
explicit 10-second timeout for exactly this reason; `iroh-gossip`'s own
dialer had no equivalent.

Confirmed in a real incident (2026-08-31): one chassis had five
simultaneous dials - to every peer it knew about - never resolve for over
an hour (no success, no failure logged), leaving it with zero gossip
neighbors indefinitely, while sibling chassis, whose dials to the same
peers failed and retried normally within the same window, kept working
fine. This is a different failure from #2 and #3: those are
about a dial that *fails* having its cleanup silently dropped; this one is
about a dial that never resolves at all, bypassing that cleanup path
entirely since it never reaches it.

A genuine indefinite hang can't be reproduced in a fast, deterministic
unit test without waiting out the real 30-second timeout, so the fix
extracts the timeout-wrapping into a small `bounded_connect` function -
the exact seam `queue_dial` calls - and the test
(`net::tests::bounded_connect_does_not_hang_forever`) drives it directly
with a connect future that never resolves (`std::future::pending()`) and a
50ms stand-in duration, asserting it returns `DialOutcome::TimedOut`
within a 500ms outer bound rather than hanging - confirmed failing (the
outer bound trips) without the fix and passing with it. Full existing
`iroh-gossip` test suite (`cargo test --lib`, now 23 tests, and
`cargo test --test sim --features test-utils`) still passes unmodified.

Root cause is upstream, in `iroh` itself (`resolve_remote`'s unbounded
await) - this patch works around it defensively in `iroh-gossip` rather
than fixing `iroh` directly, as chassis already does for its own
docs-ALPN dials. No draft issue written yet.

Lives in the same vendored copy as #2 and #3.

## 5. iroh-gossip: diagnostic counters

Adds `Gossip::diagnostic_counters() -> DiagnosticCounters`, backed by a new
`AtomicDiagnosticCounters` struct shared between `Inner` (written from
`Gossip::handle_connection`, the `ProtocolHandler::accept` entry point) and
`Actor` (written once per `tokio::select!` arm resolution inside
`event_loop`). Plain `AtomicU64`s, not the existing `iroh_metrics::Counter`-
based `Metrics` struct already in this file - this project doesn't enable
`iroh-gossip`'s `"metrics"` feature (see `Cargo.toml`), so every existing
`self.metrics.actor_tick_*.inc()` call already here is presently a no-op.

Reason: a 2026-09-03 incident (chassis 4949 isolated from the rest of the
network for hours) was a case none of #2-#4 explains. A caller's `endpoint.connect(target, GOSSIP_ALPN)`
against the stuck chassis reported success - proving `iroh`'s own
`Router`/`Endpoint::accept` path was healthy - yet the stuck chassis's own
log never showed the `"connection established"` line `connection_loop`
logs immediately once `event_loop`'s `local_rx` arm dequeues a
`LocalActorMessage::HandleConnection`. That arm is the *only* place a
`Router`-accepted connection enters this actor
(`Gossip::handle_connection` sends into `local_tx`, capacity 16); nothing
in this file's log output distinguishes "the send into that channel is
stuck" from "the send succeeded but the actor never drained it" from "the
actor drained it but `handle_connection`'s own dispatch failed silently" -
all three look identical (nothing) from outside. A live thread-stack sample
(macOS `sample`) confirmed the actor's `event_loop` task was genuinely
still scheduled and doing real work elsewhere during the incident, ruling
out a full deadlock but not resolving which of the three explanations
applied.

`local_accept_sent` (incremented in `Gossip::handle_connection`, before the
channel send) versus `local_accept_processed` (incremented in the actor's
`HandleConnection` match arm, after dequeue) is the piece that actually
answers the open question: if `sent` keeps advancing while `processed`
stays flat, the fault is the channel handoff itself; if both advance
together but no matching `NeighborUp` ever follows, the fault is further
downstream. The remaining `tick_*` counters cover every other `select!`
arm (`rpc_rx`, `command_rx`, endpoint address updates, the dialer,
`in_event_rx`, timers, `connection_tasks`, `topic_event_forwarders`) for
the same reason - so a future incident can show whether *only* `local_rx`
is starved or whether the whole loop is unhealthy, without needing a fresh
live-sampling session each time.

Deliberately not a new periodic ticker: chassis prints a snapshot
(`gossip.diagnostic_counters()`) only at the two points that already log
"zero gossip neighbors, forcing a leave-and-reimport/restart"
(`run_presence_once` in `src/presence.rs`, `run_provider_live_sync_once`
in `src/live_sync.rs`) - a real anomaly the
existing watchdog logic already detected. Zero added log volume during
healthy operation; the counters exist for the one time they're needed.

Lives in the same vendored copy as #2-#4.

## 6. iroh-docs: accept sync for a namespace that left

`iroh-docs-0.101.0/src/engine/live.rs`'s `LiveActor::accept_sync_request` is
patched to lazily call `start_sync(namespace, vec![])` before delegating to
`self.state.accept_request`, whenever the namespace isn't already syncing.

Reason: once `Doc::leave()` has been called for a namespace, this crate
permanently rejects any peer trying to sync that namespace through this
chassis with `AbortReason::NotFound` - the accept check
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

chassis needs this because it syncs only the namespaces currently in use:
each one is torn down after an idle window and reactivated on demand.
Reactivation triggered by a *local* HTTP request is easy (chassis just
calls `start_sync` again); reactivation triggered by an *incoming
peer connection* has no hook without this patch, and rejecting those
connections as the steady state for any idle-but-known namespace would
reintroduce, as routine behavior rather than a rare post-restart accident,
the `RemoteAbort(NotFound)`-to-peers failure that caused at least two
real incidents here (2026-08-14, 2026-08-21).

`start_sync` is already idempotent when the namespace is syncing, and fails
cleanly (propagated as a rejection, same as today) if the namespace was
never persisted to this chassis's local store at all - so this only changes
behavior for the "known locally, currently idle" case, not for namespaces
this chassis has genuinely never heard of.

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

## 7. iroh-docs: tell gossip about a peer after a successful sync

`iroh-docs-0.101.0/src/engine/live.rs`'s `LiveActor::on_sync_finished` now
also calls `self.gossip.join(namespace, vec![peer])` for the peer a sync
just finished with, on every successful sync - both dial-initiated
(`Origin::Connect`) and accept-initiated (`Origin::Accept`).

Reason: on success, the unpatched code only does two things -
`register_useful_peer` (writes to a disk-persisted cache consulted only the
*next* time `start_sync` runs from scratch for that namespace) and
`broadcast_neighbors` (sends a `SyncReport` to gossip neighbors that
*already* exist - a no-op if the active view is empty, which was the
observed steady state during the "gossip stuck at zero neighbors for
hours" incidents that #3 later explained). Neither branch ever tells
gossip about the specific peer that was just proven reachable and
protocol-correct. `join_peers` (`engine/live.rs:463`, the only other
`gossip.join` call site) only runs from `start_sync`, using a caller-
supplied, coarse-grained, periodic peer list - not something triggered by
or targeted at an individual successful exchange.

Confirmed via `GossipState::join` (`engine/gossip.rs`) that this call is
cheap and correctly scoped when the namespace is already syncing (the
common case here, since a sync can't finish for a namespace that isn't):
it hits the `Occupied` branch and issues a single targeted
`GossipSender::join_peers` command (`iroh-gossip`'s own `Command::JoinPeers`)
to the already-running per-topic actor, not a fresh `subscribe_with_opts`
call - no duplicate subscription, no restarted shuffle timer.

Not proven to fix anything on its own (it predates #3, which found the
root cause) - only reasoned from source as a
real, previously-missing gap. An isolating two-node integration test was
attempted and discarded: a plain "node0 never bootstraps node1, node1 dials
in" scenario turned out to already produce `NeighborUp` on node0's side via
HyParView's own reciprocal join handshake (triggered by node1's *own*
`join_peers` call dialing node0's gossip endpoint directly), independent of
this patch entirely - so that test passed identically with the patch
reverted, and would have been a false-confidence regression test if kept.
The scenario this patch actually targets - a peer gossip has since silently
dropped from the active view while docs-level periodic resync keeps
successfully reaching them via a direct dial - needs a test that first
establishes and then forces a gossip-level (not docs-level) disconnect
while keeping the docs transport alive, which has not been built. Treat
this as a source-grounded, low-risk, defense-in-depth change validated by
the full existing `iroh-docs` test suite passing unmodified, not as an
empirically-proven fix - validate its real effect by watching
`/documents/<ns>/neighbors` on the real fleet.

Root cause is upstream, in `iroh-docs` (the same kind of gap as #6: no
code path bridges "sync succeeded with peer X" to
"tell gossip about peer X").

Lives in the same vendored copy as #6.
