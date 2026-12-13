// chassis as a library for an iOS app: the whole chassis program, included
// as-is from chassis-oss/src (symlinked here), plus one C entry point the
// Swift app calls to start it on its own thread. Configuration is the usual
// environment variables (DATA_DIR, BOTTOM_UP_LISTEN, ...), set before start.
include!("main.rs");

#[no_mangle]
pub extern "C" fn chassis_ios_start() {
    std::thread::Builder::new()
        .name("chassis".into())
        .spawn(|| {
            if let Err(error) = main() {
                eprintln!("chassis exited: {error:?}");
            }
        })
        .expect("spawning the chassis thread");
}

/// The app calls this when it comes back to the foreground: iOS may have
/// taken back chassis's listening sockets while it was suspended, so the
/// host reopens them.
#[no_mangle]
pub extern "C" fn chassis_ios_resumed() {
    request_host_rebind();
}
