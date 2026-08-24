# `netmon::Actor` calls a blocking, un-timed-out macOS Wi-Fi query synchronously from async code — can permanently starve the entire tokio runtime

## Summary

On macOS, `netwatch`'s network-change monitor actor calls into `netdev`'s
interface enumeration synchronously from inside an `async fn`, with no
`spawn_blocking` anywhere in the path. One of the values that enumeration
collects — the Wi-Fi transmit rate — is fetched via a synchronous CoreWLAN
call that proxies to the `wifid` system daemon over XPC with no timeout. If
`wifid` is ever slow to respond (this happens in practice, most reliably
right after a sleep/wake resume, but not only then), the call blocks
forever, permanently stranding whichever tokio worker thread picked up the
actor's task.

Because that worker isn't returned to tokio, and stable tokio has no default
mechanism to hand off ownership of the shared I/O/timer driver away from a
thread that's permanently busy, this can silently stop *every* timer and I/O
event in the entire process — not just netmon-related work — while every
other worker thread sits idle. I've built a deterministic, fully isolated
reproduction (details below) that demonstrates this with a real,
unmodified `iroh::Endpoint` as the only public entry point, with just one
`netdev` leaf function patched to simulate the hang instead of relying on
`wifid` actually misbehaving.

This hit us in production: a long-running `iroh-docs`-based sync service ran
fine for many hours, then went completely and silently unresponsive
(everything — P2P sync, HTTP-triggered background tasks, unrelated periodic
logging) immediately following a laptop sleep/wake cycle, with no crash and
no further log output of any kind. Only a `sample`-based stack capture of
the still-running-but-wedged process (see below) revealed the cause.

## Versions

- `netwatch` 0.19.1
- `netdev` 0.45.0
- `iroh` 1.0.3
- `tokio` 1.53.1
- macOS (Apple Silicon)

## Root cause, traced call-by-call

1. `netwatch-0.19.1/src/netmon/actor.rs:148`, inside `Actor::handle_potential_change` (an `async fn`):
   ```rust
   let mut new_state = State::new().await;
   ```
   This is the *only* `.await` point anywhere in the chain below. Everything after it is a plain synchronous call.

2. `netwatch-0.19.1/src/interfaces.rs:259`, inside `State::new()`:
   ```rust
   let ifaces = netdev::interface::get_interfaces();
   ```

3. `netdev-0.45.0/src/interface/mod.rs:28` → `:104` (macOS branch):
   ```rust
   pub(crate) fn interfaces() -> Vec<Interface> {
       ...
       #[cfg(target_os = "macos")]
       { crate::os::macos::interface::interfaces() }
   ```

4. `netdev-0.45.0/src/os/macos/interface.rs:47-48`, inside the per-interface loop:
   ```rust
   if iface.if_type == InterfaceType::Wireless80211 {
       iface.transmit_speed = get_wifi_transmit_rate(&iface.name);
   }
   ```

5. `netdev-0.45.0/src/os/macos/wifi.rs:21` — **the actual blocking call**:
   ```rust
   pub(crate) fn get_wifi_transmit_rate(iface_name: &str) -> Option<u64> {
       autoreleasepool(|_pool| {
           let client = unsafe { CWWiFiClient::sharedWiFiClient() };
           let name = NSString::from_str(iface_name);
           let wifi_iface = unsafe { client.interfaceWithName(Some(&name)) };
           wifi_iface.map(|i| {
               let transmit_rate = unsafe { i.transmitRate() }; // <- blocks here
               (transmit_rate * 1e6) as u64
           })
       })
   }
   ```
   `transmitRate` is a CoreWLAN property backed by a synchronous XPC
   round-trip to `wifid` (`xpc_connection_send_message_with_reply_sync` →
   `mach_msg`, confirmed via a stack sample of the real hang). There is no
   timeout anywhere in this call or any caller above it.

Because step 1 is the only yield point, once execution passes it there is no
way for tokio to reclaim the thread until `transmitRate()` itself returns —
which, if `wifid` is wedged, may be never.

There are also **two separate call sites** into this same vulnerable
function inside `netwatch` — `interfaces.rs:259` (`State::new()`, shown
above) and `interfaces/bsd.rs:41` (`default_route()`, also called from
`State::new()`) — both reach `get_wifi_transmit_rate` via the same
`get_interfaces()` path and are both affected.

## Why this cascades to the whole process, not just netmon

Confirmed by tracing further and by direct observation of the reproduction:

- `netwatch::netmon::Monitor::network_change()` (`netmon.rs:87-90`) sends
  into the actor's inbox via a *bounded* channel
  (`ACTOR_CHAN_CAPACITY: usize = 16`, `netmon/actor.rs:44`). Once the actor
  task is wedged, nothing drains it again.
- The caller of `network_change()` is `iroh`'s own internal socket actor
  (`iroh-1.0.3/src/socket.rs:1777-1780`), a single sequential actor that
  also handles connection resolution, adding connections, and direct-address
  refresh for the entire `Endpoint`. Once 16 unconsumed notifications pile
  up, *that* actor's own `.send(...).await` blocks too — and since it's one
  sequential actor, it can never process any other queued message again
  either. This is exactly what public API `Endpoint::network_change()`
  (`endpoint.rs:1644`, "there is no harm in calling this function") is
  documented for — but repeated calls after the underlying monitor wedges
  will each pile up and eventually block the caller forever.
- Separately, and more severely: stable tokio's multi-thread runtime has a
  single shared I/O/timer driver, and by default has no mechanism to hand
  off driver ownership away from a worker that becomes permanently busy
  (the "eager driver handoff" that would do this is gated behind
  `tokio_unstable` and an opt-in flag — see
  `tokio-1.53.1/src/runtime/scheduler/multi_thread/worker.rs:651-672`). In
  my reproduction, once the patched call wedges, *every* timer in the
  process — including a completely unrelated 1-second canary task that
  never touches `iroh`/`netwatch`/`netdev` — stops firing forever, while 9
  of 10 worker threads remain cleanly idle-parked (confirmed via `sample`).
  This isn't a tokio bug — it's tokio's well-documented "never block inside
  async code without `spawn_blocking`" contract being violated by this call
  chain — but it means the blast radius of this one un-timed-out call is
  the entire process, not just Wi-Fi metadata collection.

## Reproduction

I built a minimal, self-contained reproduction using a real, unmodified
`iroh::Endpoint` as the sole entry point (not a synthetic stand-in), with a
local `[patch.crates-io]` override of `netdev` where only
`get_wifi_transmit_rate`'s body is replaced with a controllable stand-in
(returns normally until an atomic flag is flipped, then blocks forever) —
everything else, including all of `netwatch` and `iroh`, is untouched,
real, published-version code.

- Binding the endpoint normally succeeds (flag starts `false`).
- After a successful bind, flipping the flag and calling the endpoint's
  public `network_change()` API repeatedly reproduces the full cascade:
  the netmon actor wedges on the first triggered recheck, its channel
  fills after 16 concurrent calls, `iroh`'s own socket actor then blocks
  on that channel, and — separately — every timer in the process
  (including an unrelated canary task) stops firing permanently, even
  though 9 of 10 worker threads remain idle.

Happy to share the full repro project (it's small, no external
dependencies beyond published crates.io versions plus the one local patch)
if useful for verification.

## Suggested fix

A bare `tokio::time::timeout(...)` wrapped around a caller of this function
does **not** fix this on its own — a timeout only works by dropping a
future that's cooperatively yielding; a thread stuck inside a synchronous
FFI call isn't running a poll loop that can be cancelled that way. It also
isn't enough to fix this at either of `netwatch`'s two call sites
individually: there are two of them (`interfaces.rs:259` and
`interfaces/bsd.rs:41`), both reachable from `State::new()`, and it's easy
to fix one and miss the other (which is exactly what happened during our
first attempt at this).

The fix needs to isolate the call at its true source instead — inside
`get_wifi_transmit_rate` itself, in `netdev-0.45.0/src/os/macos/wifi.rs` —
so that every current and future caller is protected by construction, not
by each caller separately remembering to defend against it:

```rust
pub(crate) fn get_wifi_transmit_rate(iface_name: &str) -> Option<u64> {
    let iface_name = iface_name.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = autoreleasepool(|_pool| {
            let client = unsafe { CWWiFiClient::sharedWiFiClient() };
            let name = NSString::from_str(&iface_name);
            let wifi_iface = unsafe { client.interfaceWithName(Some(&name)) };
            wifi_iface.map(|i| {
                let transmit_rate = unsafe { i.transmitRate() };
                (transmit_rate * 1e6) as u64
            })
        });
        let _ = tx.send(result);
    });
    rx.recv_timeout(std::time::Duration::from_secs(2)).ok().flatten()
}
```

Deliberately a plain `std::thread` + `mpsc`, not `tokio::task::spawn_blocking`
— this function has no business assuming its caller is even running inside
any particular async runtime, or an async runtime at all. As a useful side
effect, an orphaned thread from a real hang is then invisible to a tokio
runtime's shutdown machinery (`Runtime::drop()`/`shutdown_timeout()` never
waits on a plain detached thread), so a wedged call here no longer risks
making an otherwise-clean graceful shutdown hang too.

On a healthy system this is a no-op (the real call normally returns in
microseconds). On a wedged `wifid`, the caller loses one piece of interface
metadata for a cycle instead of losing itself, the whole `Endpoint`, and the
rest of the host process forever.

I'd be glad to send a PR with this change if that's welcome.

---

**Status: draft, not yet filed.** We carry this as a local `[patch.crates-io]`
override in the meantime — see `../README-patch.md`.
