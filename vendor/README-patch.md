# Local patch: netwatch 0.19.1

`netwatch-0.19.1/src/interfaces.rs`'s `State::new()` is patched to run
`netdev::interface::get_interfaces()` via `tokio::task::spawn_blocking` with
a 2s `tokio::time::timeout`, instead of calling it directly and
unconditionally inline.

Reason: on macOS, that call synchronously queries Wi-Fi transmit rate via a
CoreWLAN/XPC round-trip with no timeout of its own
(`netdev-0.45.0/src/os/macos/wifi.rs`). If the system's Wi-Fi daemon is ever
unresponsive - observed in practice immediately after a laptop sleep/wake
resume - the unpatched call blocks forever, permanently stranding whichever
tokio worker thread is polling `netwatch`'s network-change monitor actor.
Confirmed via a reproduction (real `iroh::Endpoint` as the entry point,
`netdev`'s one leaf call patched to simulate the hang) that this can
silently stall every timer in the entire process, not just interface
monitoring - this is what caused the 4949 sidecar to go completely
unresponsive for 9+ hours on 2026-08-21/22 while still answering plain HTTP
requests normally.

Root cause is upstream, in `netwatch`/`netdev` (draft issue on file). This
is a local mitigation until that's fixed there: apply the same class of fix
(don't call unverified synchronous code inline from async code) at the one
call site chassis actually depends on.

Applied via `[patch.crates-io]` in `../Cargo.toml`. To drop this patch once
upstream ships an equivalent fix: remove the `[patch.crates-io]` block,
delete this `vendor/` directory, bump the `netwatch`/`iroh` versions, and
confirm `cargo build` still resolves cleanly.
