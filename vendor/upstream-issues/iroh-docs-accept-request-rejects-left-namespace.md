# `LiveActor::accept_sync_request` permanently rejects a namespace after `leave()`, with no public way to make it accept again short of a full `start_sync`

## Summary

Once `Doc::leave()` has been called for a namespace, any peer that
subsequently tries to sync through this node for that namespace is rejected
with `AbortReason::NotFound` — forever, even though the namespace's data is
still fully present in the local store and the node is otherwise healthy.
There's no public, cheaper way to stay "accept-eligible" for a namespace
without also paying for `start_sync`'s full ongoing cost (periodic
reconciliation + a permanent gossip-topic subscription with its own
perpetual shuffle timer).

We hit this designing a resource-usage improvement for our own application:
we want to stop syncing topics/documents nobody is actively viewing, and
resume syncing them the moment a local request (or a peer wanting to sync
through us) shows up again. The "resume on local request" half is easy —
just call `start_sync` again. The "resume on an incoming peer connection"
half has no public hook at all, because whether to accept is decided purely
by whether the namespace happens to be in the live actor's internal
`state` map, and there's no public API to influence that except the very
same `start_sync`/`leave()` pair that also controls the expensive
background work.

## Versions

- `iroh-docs` 0.101.0
- `iroh-gossip` 0.101.0 (referenced only because `start_sync`'s unconditional
  `gossip.join` is part of why there's no cheap middle state — see below)
- `iroh` 1.0.3

## Root cause, traced call-by-call

`iroh-docs-0.101.0/src/engine/state.rs`, `NamespaceStates::accept_request`:

```rust
pub fn accept_request(&mut self, me: &EndpointId, namespace: &NamespaceId, node: EndpointId) -> AcceptOutcome {
    let Some(state) = self.entry(namespace, node) else {
        return AcceptOutcome::Reject(AbortReason::NotFound);
    };
    state.accept_request(me, &node)
}
```

`entry()` only returns `Some` if `namespace` is already a key in the
internal map — which is inserted by `start_sync()` and removed by
`leave()`:

```rust
// engine/live.rs, start_sync
if !self.state.is_syncing(&namespace) {
    let opts = OpenOpts::default().sync().subscribe(...);
    self.sync.open(namespace, opts).await?;
    self.state.insert(namespace);   // <-- accept-eligibility begins here
}
...
self.join_peers(namespace, peers).await?;   // <-- unconditional gossip.join

// engine/live.rs, leave
if self.state.remove(&namespace) {   // <-- accept-eligibility ends here
    self.sync.set_sync(namespace, false).await?;
    ...
    self.gossip.quit(&namespace);    // <-- the only way to stop the perpetual
                                      //     shuffle timer gossip.join started
}
```

We looked for a cheaper middle state — "stay accept-eligible, but don't run
the periodic resync or hold a gossip subscription" — and it doesn't exist:
`start_sync` unconditionally calls `join_peers`, which unconditionally
calls `gossip.join` even with zero peers, and `iroh-gossip`'s
`hyparview::State::handle` schedules a perpetual `shuffle_interval` timer
on the *first* event any topic ever processes, independent of peer-list
size. `leave()` is the only function that stops that timer
(`gossip.quit`), and it does so in the same branch that also removes the
namespace from `state`, which is what re-enables the `NotFound` rejection.
So today, accept-eligibility and the expensive background work are the same
on/off switch — there's no public way to split them.

## Local workaround

We carry a local patch (see `../README-patch.md`) that makes
`accept_sync_request` lazily call `start_sync(namespace, vec![])` before
delegating to `state.accept_request`, whenever the namespace isn't already
syncing — `start_sync` is already idempotent when it is, and fails cleanly
if the namespace was never known to this node's local store at all (the
correct case to still reject). This restores accept-eligibility on demand,
at the cost of also restarting the full background sync/gossip machinery
at that point — which is an acceptable tradeoff for us (better than a
permanent, silent rejection), but a real per-connection cost increase
compared to a hypothetical cheaper "just mark it acceptable" seam.

## Suggested fix(es), in order of how much API surface they'd add

1. A public way to distinguish "reject because genuinely unknown" from
   "reject because idle" isn't strictly necessary if a caller can just
   install their own accept policy: `net::handle_connection`'s internal
   `accept_cb: Fn(NamespaceId, PublicKey) -> Future<Output = AcceptOutcome>`
   parameter already has exactly the right shape for this — it's just not
   reachable through `Docs`/`Engine`/`ProtocolHandler`'s public surface,
   which hardcodes its own callback (`engine/live.rs`'s
   `handle_connection`) with no way for an application to substitute or
   wrap it.
2. Alternatively, a narrower fix scoped to this exact case: expose
   something like `Doc::set_accept_policy` or make `leave()` optionally
   keep the namespace accept-eligible (a `leave(keep_acceptable: bool)`
   or a separate `Doc::park()`/`Doc::resume_on_accept()` pair) without
   requiring the caller to reimplement `start_sync`'s reactivation logic
   themselves.

Happy to discuss either direction, or send a PR, if there's interest.

---

**Status: draft, not yet filed.** We carry the local workaround described
above as a `[patch.crates-io]` override in the meantime — see
`../README-patch.md`.
