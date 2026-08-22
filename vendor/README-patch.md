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
upstream ships an equivalent fix: remove the `[patch.crates-io]` block,
delete this `vendor/` directory, bump the `netdev`/`iroh` versions, and
confirm `cargo build` still resolves cleanly.
