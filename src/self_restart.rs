use super::*;

// Self-restart after sustained root-document isolation. The stuck
// zero-gossip-neighbors state (4919, 2026-10-24: 15h isolated after a
// clamshell sleep, 385 in-process leave-and-reimports changed nothing) has
// only ever been cleared by a fresh process, and launchd/systemd only
// restart a process that exits. So once the root document has had zero
// neighbors for SELF_RESTART_BASE_ISOLATION * 2^n (n = consecutive
// self-restarts so far, persisted in DATA_DIR, capped at
// SELF_RESTART_MAX_ISOLATION) and presence's own forced reactivation has
// already been tried, the host shuts down and exits non-zero. Never while
// asleep (presence is paused then, and pausing clears the isolation clock),
// never without a supervisor that will actually respawn it, and never
// without a connected home relay - an offline chassis gains nothing from
// restarting. The backoff keeps a chassis that's genuinely alone from churning.
pub(crate) const SELF_RESTART_ENV: &str = "BOTTOM_UP_SELF_RESTART";
pub(crate) const SELF_RESTART_STATE_FILE: &str = "self_restart_count";
pub(crate) const SELF_RESTART_BASE_ISOLATION: Duration = Duration::from_secs(10 * 60);
pub(crate) const SELF_RESTART_MAX_ISOLATION: Duration = Duration::from_secs(6 * 60 * 60);
pub(crate) const SELF_RESTART_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a Ctrl-C/SIGTERM shutdown waits for the iroh router.
pub(crate) const SIGNAL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long any shutdown waits for the blob store to commit and close.
pub(crate) const STORE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct RootIsolation {
    pub(crate) since: Option<Instant>,
    pub(crate) forced_reactivations: u32,
}

pub(crate) static ROOT_ISOLATION: StdMutex<RootIsolation> = StdMutex::new(RootIsolation {
    since: None,
    forced_reactivations: 0,
});
pub(crate) static SELF_RESTART_COUNT: AtomicU32 = AtomicU32::new(0);
pub(crate) static SELF_RESTART_STATE_PATH: OnceLock<PathBuf> = OnceLock::new();
pub(crate) static SELF_RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn self_restart_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Who will respawn this process if it exits, or `None` if nothing will -
/// in which case self-restart stays off. Detected rather than configured so
/// a hand-started host (`XPC_SERVICE_NAME=0` from a terminal) can't kill
/// itself for good, and existing installs need no new plist entry. Both
/// supervisors leave the process parented to pid 1; the env checks narrow
/// that to the installer's own launchd label or a systemd unit.
/// `BOTTOM_UP_SELF_RESTART=0`/`1` overrides detection either way.
pub(crate) fn self_restart_supervisor() -> Option<String> {
    match std::env::var(SELF_RESTART_ENV).as_deref() {
        Ok("0") => return None,
        Ok("1") => return Some(format!("{SELF_RESTART_ENV}=1")),
        _ => {}
    }
    if std::os::unix::process::parent_id() != 1 {
        return None;
    }
    if let Ok(label) = std::env::var("XPC_SERVICE_NAME") {
        if label.starts_with("engineering.chassis.") {
            return Some(format!("launchd job {label}"));
        }
    }
    if std::env::var_os("INVOCATION_ID").is_some_and(|id| !id.is_empty()) {
        return Some("systemd unit".to_string());
    }
    None
}

pub(crate) async fn load_self_restart_state(data_dir: &Path) {
    let path = data_dir.join(SELF_RESTART_STATE_FILE);
    let count = tokio::fs::read_to_string(&path)
        .await
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    SELF_RESTART_COUNT.store(count, Ordering::Relaxed);
    let _ = SELF_RESTART_STATE_PATH.set(path);
    match self_restart_supervisor() {
        Some(supervisor) => println!(
            "self-restart on sustained isolation: enabled ({supervisor}), {count} consecutive self-restart(s) so far, next after {}s isolated",
            self_restart_isolation_threshold(count).as_secs()
        ),
        None => println!("self-restart on sustained isolation: disabled (no supervisor detected)"),
    }
}

pub(crate) fn self_restart_isolation_threshold(count: u32) -> Duration {
    SELF_RESTART_BASE_ISOLATION
        .checked_mul(1u32.checked_shl(count).unwrap_or(u32::MAX))
        .unwrap_or(SELF_RESTART_MAX_ISOLATION)
        .min(SELF_RESTART_MAX_ISOLATION)
}

pub(crate) fn reset_root_isolation() {
    let mut isolation = ROOT_ISOLATION.lock().expect("root isolation lock poisoned");
    isolation.since = None;
    isolation.forced_reactivations = 0;
}

/// Starts the isolation clock on the first empty observation; any neighbor
/// at all clears it and the self-restart backoff along with it.
pub(crate) fn note_root_neighbor_count(count: usize) {
    if count == 0 {
        ROOT_ISOLATION
            .lock()
            .expect("root isolation lock poisoned")
            .since
            .get_or_insert_with(Instant::now);
        return;
    }
    reset_root_isolation();
    if SELF_RESTART_COUNT.swap(0, Ordering::Relaxed) > 0 {
        if let Some(path) = SELF_RESTART_STATE_PATH.get() {
            let _ = std::fs::remove_file(path);
        }
        println!("self-restart: root document has gossip neighbors again, backoff reset");
    }
}

pub(crate) fn note_forced_root_reactivation() {
    ROOT_ISOLATION
        .lock()
        .expect("root isolation lock poisoned")
        .forced_reactivations += 1;
}

pub(crate) fn self_restart_reason(endpoint: &Endpoint) -> Option<String> {
    let (isolated_for, forced_reactivations) = {
        let isolation = ROOT_ISOLATION.lock().expect("root isolation lock poisoned");
        (isolation.since?.elapsed(), isolation.forced_reactivations)
    };
    let count = SELF_RESTART_COUNT.load(Ordering::Relaxed);
    let threshold = self_restart_isolation_threshold(count);
    if isolated_for < threshold || forced_reactivations == 0 {
        return None;
    }
    let supervisor = self_restart_supervisor()?;
    if !endpoint
        .home_relay_status()
        .get()
        .iter()
        .any(|status| status.is_connected())
    {
        eprintln!(
            "self-restart: root document isolated for {}s, but no home relay is connected (probably offline) - not restarting",
            isolated_for.as_secs()
        );
        return None;
    }
    Some(format!(
        "root document had zero gossip neighbors for {}s (threshold {}s) despite {forced_reactivations} forced reactivation(s); home relay connected; supervisor: {supervisor}",
        isolated_for.as_secs(),
        threshold.as_secs()
    ))
}

/// Records the restart for the next process's backoff, then wakes the host's
/// accept loop, which shuts down and returns an error from `main` (exit 1).
pub(crate) async fn request_self_restart(reason: String) {
    let count = SELF_RESTART_COUNT.load(Ordering::Relaxed).saturating_add(1);
    if let Some(path) = SELF_RESTART_STATE_PATH.get() {
        if let Err(error) = tokio::fs::write(path, count.to_string()).await {
            eprintln!("self-restart: failed to record restart count: {error:?}");
        }
    }
    eprintln!("self-restart #{count}: {reason} - shutting down for the supervisor to restart this process");
    SELF_RESTART_REQUESTED.store(true, Ordering::Relaxed);
    self_restart_notify().notify_one();
}

/// Set while chassis is restarting onto a newly picked network: the wallet
/// refuses payments from then on, so nothing is paid on the old network
/// after the owner switched away from it.
pub(crate) static NETWORK_SWITCHING: AtomicBool = AtomicBool::new(false);

/// Restarts chassis for a network switch. Unlike `request_self_restart`,
/// it isn't a sign of trouble, so it leaves the isolation backoff alone.
pub(crate) fn request_network_switch_restart(network: &str) {
    NETWORK_SWITCHING.store(true, Ordering::Relaxed);
    eprintln!("network switch: the wallet picked Stellar {network} - shutting down for the supervisor to restart this process on it");
    SELF_RESTART_REQUESTED.store(true, Ordering::Relaxed);
    self_restart_notify().notify_one();
}
