# `hyparview::handle_connection_closed` doesn't emit `DisconnectPeer` for a peer that fails before reaching the active view — permanently blocks all future redials to it in `net.rs`

## Summary

`HyParView::State::handle_connection_closed` has two branches: one for a
peer that was in the active view when its connection closed, and one for
every other case. The active-view branch correctly emits
`OutEvent::DisconnectPeer(peer)` so that callers (specifically
`iroh-gossip`'s own `net.rs`) learn the connection attempt is over. The
other branch — hit whenever a peer's connection closes *before* it was ever
promoted into the active view, e.g. its very first join/dial attempt fails
— only updates HyParView's internal passive-view/peer-data bookkeeping and
never emits `DisconnectPeer` at all.

`net.rs` tracks its own per-peer connection state (`PeerState::Pending {
queue }`) independently of HyParView's active/passive views, and gates
redialing on it: `if queue.is_empty() { queue_dial(...) }`. That queue is
only ever drained in response to a `DisconnectPeer` output event. Once a
peer's very first connection attempt fails and this event is never emitted
for it, that peer's `Pending` queue keeps whatever message was in flight at
failure time, is never empty again, and `queue_dial` is never called for
that peer for the rest of the process's life — no matter how many times the
application layer subsequently asks to (re)join it.

This hit us in production after a laptop sleep/wake cycle: one sidecar
(`4939`) lost its gossip neighbor relationship with two peers, and never
recovered it — not once, over 7+ hours, despite dozens of app-level rejoin
attempts (a periodic sleep-detection-triggered rejoin routine we already
had in place kept firing and kept silently doing nothing). The two peers
that *did* eventually reconnect to each other had, at the moment of the
sleep, both already been in each other's active views — so their
reconnection went through the (correct) active-view branch. `4939`'s
relationship with them had apparently not yet reached the active view at
the moment its connections dropped, so it fell into the untouched branch
instead and never recovered without a full process restart (which resets
the actor's peer map from scratch).

## Versions

- `iroh-gossip` 0.101.0
- `iroh-docs` 0.101.0 (the caller that owns `net.rs`'s per-peer state described above)
- `iroh` 1.0.3

## Root cause, traced call-by-call

`iroh-gossip-0.101.0/src/proto/hyparview.rs`, `State::handle_connection_closed`:

```rust
fn handle_connection_closed(&mut self, peer: PI, io: &mut impl IO<PI>) {
    self.pending_neighbor_requests.remove(&peer);
    if self.active_view.contains(&peer) {
        self.remove_active(&peer, RemovalReason::ConnectionClosed, io);
    } else {
        // <-- this branch never pushes OutEvent::DisconnectPeer
        if !self.alive_disconnect_peers.remove(&peer) {
            self.passive_view.remove(&peer);
            self.peer_data.remove(&peer);
        }
    }
}
```

Compare with the active-view path, `remove_active` → `remove_active_by_index`,
which correctly does emit it:

```rust
RemovalReason::ConnectionClosed => io.push(OutEvent::DisconnectPeer(peer)),
```

`net.rs`'s per-peer connection state machine (`PeerState::Pending { queue }`)
is keyed independently of HyParView's active/passive-view membership, and
its only redial gate is:

```rust
if queue.is_empty() {
    queue_dial(...)
}
```

`DisconnectPeer` is what drains/resets that queue. A peer whose very first
join attempt fails before ever being promoted to the active view hits the
branch above, `DisconnectPeer` is never emitted, the queue stays non-empty
forever, and `queue_dial` is permanently gated off for that specific peer —
independent of how many times a caller re-requests joining it afterward.

## Confirmed with a deterministic, non-networked unit test

Added directly in `hyparview.rs`, drives `State::handle` with no networking
involved at all:

```rust
#[test]
fn stale_peer_disconnect_clears_pending_redial_gate() {
    let mut io: VecDeque<TopicOutEvent<u64>> = VecDeque::new();
    let rng = rand::rngs::StdRng::seed_from_u64(1);
    let mut state: State<u64, _> = State::new(0u64, None, Config::default(), rng);
    state.handle(InEvent::RequestJoin(1u64), &mut io);
    io.clear();
    state.handle(InEvent::PeerDisconnected(1u64), &mut io);
    assert!(
        io.iter().any(|event| matches!(event, TopicOutEvent::DisconnectPeer(peer) if *peer == 1u64)),
        "handle_connection_closed must emit DisconnectPeer even for a peer \
         that never reached the active view"
    );
}
```

This fails against the unpatched crate (no `DisconnectPeer` in `io` at all)
and passes once the `else` branch above also pushes it.

## Suggested fix

Emit `OutEvent::DisconnectPeer(peer)` unconditionally in
`handle_connection_closed`, in both branches — the peer's connection is
gone either way, regardless of which of HyParView's own views it happened
to be in at the time:

```rust
fn handle_connection_closed(&mut self, peer: PI, io: &mut impl IO<PI>) {
    self.pending_neighbor_requests.remove(&peer);
    if self.active_view.contains(&peer) {
        self.remove_active(&peer, RemovalReason::ConnectionClosed, io);
    } else {
        io.push(OutEvent::DisconnectPeer(peer));
        if !self.alive_disconnect_peers.remove(&peer) {
            self.passive_view.remove(&peer);
            self.peer_data.remove(&peer);
        }
    }
}
```

This is a strict widening of an event that's already emitted correctly in
the sibling branch — I don't see a reason a caller would want the
not-yet-active case to be silent while the already-active case isn't; happy
to send a PR with this change (plus the regression test above) if welcome.

---

**Status: draft, not yet filed.** We carry this as a local `[patch.crates-io]`
override in the meantime — see `../README-patch.md`.
