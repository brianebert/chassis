use objc2::rc::autoreleasepool;
use objc2_core_wlan::CWWiFiClient;
use objc2_foundation::NSString;

/// Returns the macOS Wi-Fi transmit rate in bps for the given interface name.
///
/// The CoreWLAN calls below produce autoreleased Obj-C/XPC objects
/// (`CWFRequestParameters`, `CWFInterface`, the `CWFXPCRequestProtocolCoreWLAN`
/// proxy). This is called from long-lived threads with no draining autorelease
/// pool (e.g. `netwatch`'s interface monitor re-enumerates on every network
/// event), so without an explicit pool those objects are added to a pool that
/// never drains and accumulate without bound — a steady multi-MB/hour macOS
/// leak. A scoped pool per call frees them immediately.
/// PATCHED (chassis-local, see ../../../README-patch.md): `transmitRate` is
/// a CoreWLAN property backed by a synchronous XPC round-trip to macOS's
/// `wifid` daemon, with no timeout and no async/callback variant offered by
/// CoreWLAN itself - there is no way to bound the underlying call directly.
/// If `wifid` is ever unresponsive (observed in practice right after a
/// sleep/wake resume), the call blocks forever. Isolating it on its own
/// thread and bounding how long the caller waits is the only lever
/// available; deliberately not using tokio here even though the eventual
/// caller (netwatch) happens to be async, since this function has no
/// business depending on any particular async runtime, and a caller could
/// just as easily be plain synchronous code.
///
/// If the timeout fires, the spawned thread is abandoned, not killed:
/// forcibly terminating a thread mid-XPC-call risks corrupting Objective-C
/// runtime or XPC connection state that's only partially set up - a leaked
/// thread is the safe failure mode here, not a shortcut.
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
        // The receiver may already be gone if we're past the timeout below -
        // that's fine, this send failing just means nobody's listening.
        let _ = tx.send(result);
    });

    rx.recv_timeout(std::time::Duration::from_secs(2))
        .ok()
        .flatten()
}
