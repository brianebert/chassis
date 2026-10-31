use super::*;

/// Level-triggered companion to `spawn_sleep_aware_sync_guard`'s pause: set
/// true for as long as the lid stays closed (or the idle timeout stays
/// tripped), not just on the closed/open edge. `ensure_namespace_syncing`
/// checks this before reactivating anything, so a request that sneaks in
/// mid-sleep (e.g. during a brief macOS dark-wake) can't respawn a
/// live-sync task the guard already tore down - without this, such a
/// respawn runs unsupervised until its own wall-clock-gap check kills it,
/// which repeats every dark-wake cycle for as long as the lid stays shut.
pub(crate) static SLEEP_PAUSED: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_sleep_paused() -> bool {
    SLEEP_PAUSED.load(Ordering::Relaxed)
}

pub(crate) fn set_sleep_paused(paused: bool) {
    SLEEP_PAUSED.store(paused, Ordering::Relaxed);
}

pub(crate) fn spawn_transport_sampler(stats: Arc<AppStats>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TRANSPORT_SAMPLE_INTERVAL);
        loop {
            tick.tick().await;
            stats.record_transport_sample();
        }
    });
}

pub(crate) fn spawn_namespace_idle_sweep() {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(NAMESPACE_IDLE_SWEEP_INTERVAL);
        loop {
            tick.tick().await;
            let now = Instant::now();
            let idle_namespaces: Vec<String> = {
                let activity = namespace_activity()
                    .lock()
                    .expect("namespace activity lock poisoned");
                activity
                    .iter()
                    .filter(|(_, last)| now.duration_since(**last) >= NAMESPACE_IDLE_TIMEOUT)
                    .map(|(namespace, _)| namespace.clone())
                    .collect()
            };
            for namespace in idle_namespaces {
                if graceful_stop_namespace(&namespace, "namespace idle sweep").await {
                    println!(
                        "namespace idle sweep: torn down {namespace} after {}s idle",
                        NAMESPACE_IDLE_TIMEOUT.as_secs()
                    );
                }
            }
        }
    });
}

/// Reads the current lid state via `ioreg`, the same live property backing
/// `pmset -g log`'s own Clamshell Sleep entries. Returns `None` (rather than
/// a default) on any failure to read or parse it - a Mac with no clamshell,
/// or a transient shell-out failure, should leave the caller's last-known
/// state alone rather than be silently treated as "open".
pub(crate) async fn read_clamshell_closed() -> Option<bool> {
    // `std::process::Command` inside `spawn_blocking` rather than
    // `tokio::process` - this crate keeps tokio's feature set to just what's
    // used (macros/rt-multi-thread/signal/time), and a single ~4s-interval
    // shell-out doesn't justify adding the "process" feature for it.
    tokio::task::spawn_blocking(|| {
        let output = std::process::Command::new("ioreg")
            .args([
                "-r",
                "-k",
                "AppleClamshellState",
                "-d",
                "4",
                "-c",
                "IOPMrootDomain",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if line.contains("AppleClamshellState") {
                return Some(line.contains("Yes"));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// Gracefully stops every currently-registered namespace's live-sync task
/// (see `graceful_stop_namespace`) and returns their names, so the caller
/// can reactivate exactly the same set later - `ensure_namespace_syncing`
/// looks up each one's current ticket itself, so nothing but the name needs
/// to survive the pause.
pub(crate) async fn pause_all_namespaces() -> Vec<String> {
    let names = sync_registry().running_namespaces();
    for namespace in &names {
        graceful_stop_namespace(namespace, "sleep-aware sync").await;
    }
    names
}

/// Reactivates every namespace named in `names` via `ensure_namespace_syncing`
/// - the same request-triggered reactivation path a browser hitting an idle
/// namespace's route already uses, just called directly for the whole
/// previously-active set at once instead of one at a time on request.
pub(crate) fn resume_all_namespaces(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    names: &[String],
) {
    for namespace in names {
        ensure_namespace_syncing(store, endpoint, docs, gossip, presence_peers, provider, namespace);
    }
}

/// Gracefully stops the presence task, if one is running (see
/// `PresenceTaskHandle`) - same stop-signal-then-wait-then-force-abort shape
/// as `graceful_stop_namespace`, just against the single presence slot
/// instead of the per-namespace registry.
///
/// Confirmed live that the force-abort path fires more often for presence
/// than for a namespace's own live-sync task: `run_presence_once`'s per-tick
/// body loops over every other presence entry calling `ensure_local`, with
/// no timeout of its own, so a tick that lands on a slow or stuck on-demand
/// blob fetch (the same class of stall this project's on-demand fetch code
/// can hit generally) leaves nothing polling the stop signal until that
/// fetch resolves. Same accepted tradeoff `spawn_namespace_idle_sweep`'s own
/// doc comment already calls out for the equivalent case there: a stuck tick
/// costs one skipped `root_doc.leave()` and a hard abort instead of a clean
/// exit, which is fine - it isn't a case worth adding a timeout deep inside
/// presence's merge loop just to serve this one caller.
pub(crate) async fn pause_presence() {
    reset_root_isolation();
    let handle = presence_task()
        .lock()
        .expect("presence task lock poisoned")
        .take();
    let Some(PresenceTaskHandle { join, stop }) = handle else {
        return;
    };
    let abort_handle = join.abort_handle();
    let _ = stop.send(());
    if tokio::time::timeout(Duration::from_secs(5), join)
        .await
        .is_err()
    {
        eprintln!("sleep-aware sync: presence did not stop within 5s, forcing abort");
        abort_handle.abort();
    }
}

/// Opt-in (`BOTTOM_UP_SLEEP_AWARE_SYNC`) background guard that pauses every
/// namespace's live sync and the presence heartbeat whenever this Mac's lid
/// closes, and resumes them the moment it reopens - reusing `presence_peers`
/// (untouched by the pause, since it's just in-process state) to seed the
/// very first reconnect attempt on resume with real, recent addresses
/// instead of starting cold. See the design discussion this was built from:
/// repeated dark-wake cycles while the lid is closed were found to leave
/// iroh's own per-peer connection state wedged in a way nothing but a fresh
/// `docs.import`/`start_sync` clears (`vendor/README-patch.md` and this
/// file's own reactivation-path comments elsewhere already document why) -
/// rather than fight that wedged state after the fact, this stops generating
/// the traffic that provokes the dark-wake cycles in the first place while
/// nothing productive can happen anyway (lid closed = no one watching).
///
/// `BOTTOM_UP_IDLE_SYNC_TIMEOUT`, if also set, adds a second, independent
/// trigger: pause after this many seconds of no local request activity
/// (`LAST_LOCAL_ACTIVITY`), even with the lid open. Left unset (the
/// default), sync stays fully active for as long as the lid is open,
/// regardless of local idle time - lid state is the only gate. A lid-open
/// transition always resumes immediately, overriding whatever the idle
/// clock would otherwise say, by resetting `LAST_LOCAL_ACTIVITY` right at
/// the moment the lid opens: the physical act of opening it counts as
/// activity in its own right.
pub(crate) fn spawn_sleep_aware_sync_guard(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    root_presence_args: Option<(iroh_docs::NamespaceId, Option<String>, Vec<EndpointAddr>)>,
) {
    let idle_timeout = std::env::var(IDLE_SYNC_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs);
    tokio::spawn(async move {
        let mut lid_closed = false;
        let mut paused = false;
        let mut paused_namespaces: Vec<String> = Vec::new();
        let mut tick = tokio::time::interval(CLAMSHELL_POLL_INTERVAL);
        loop {
            tick.tick().await;
            let now_closed = read_clamshell_closed().await.unwrap_or(lid_closed);

            if now_closed && !lid_closed {
                println!("sleep-aware sync: lid closed");
            }
            if !now_closed && lid_closed {
                println!("sleep-aware sync: lid opened");
                // Opening the lid always counts as activity in its own
                // right, so the idle clock (if configured) doesn't
                // immediately veto the resume this same tick is about to
                // trigger.
                record_global_activity();
            }
            lid_closed = now_closed;

            let idle_elapsed = idle_timeout.is_some_and(|timeout| {
                last_local_activity()
                    .lock()
                    .expect("last local activity lock poisoned")
                    .elapsed()
                    >= timeout
            });
            let should_pause = lid_closed || idle_elapsed;
            set_sleep_paused(should_pause);

            if should_pause && !paused {
                paused = true;
                paused_namespaces = pause_all_namespaces().await;
                pause_presence().await;
                println!(
                    "sleep-aware sync: paused ({} namespace(s) stopped, presence stopped)",
                    paused_namespaces.len()
                );
            } else if !should_pause && paused {
                paused = false;
                resume_all_namespaces(
                    &store,
                    &endpoint,
                    &docs,
                    &gossip,
                    &presence_peers,
                    &provider,
                    &paused_namespaces,
                );
                let resumed_count = paused_namespaces.len();
                paused_namespaces.clear();
                if let Some((root_namespace, root_ticket_text, root_ticket_nodes)) =
                    root_presence_args.clone()
                {
                    spawn_presence(
                        store.clone(),
                        endpoint.clone(),
                        docs.clone(),
                        gossip.clone(),
                        root_namespace,
                        root_ticket_text,
                        root_ticket_nodes,
                        presence_peers.clone(),
                    );
                }
                println!("sleep-aware sync: resumed ({resumed_count} namespace(s))");
            }
        }
    });
}
