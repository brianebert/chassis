use super::*;

pub(crate) fn spawn_provider_live_sync(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    namespace: String,
    ticket: String,
    skip_tss_hydration: bool,
) {
    record_namespace_request(&namespace);
    let registry_namespace = namespace.clone();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        supervise_provider_live_sync(
            store,
            endpoint,
            docs,
            gossip,
            presence_peers,
            namespace,
            ticket,
            skip_tss_hydration,
            stop_rx,
        )
        .await;
    });
    sync_registry().register_task(registry_namespace, handle, stop_tx);
}

pub(crate) async fn supervise_provider_live_sync(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    namespace: String,
    ticket_text: String,
    skip_tss_hydration: bool,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        let result = run_provider_live_sync_once(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            gossip.clone(),
            presence_peers.clone(),
            namespace.clone(),
            ticket_text.clone(),
            skip_tss_hydration,
            &mut stop_rx,
        )
        .await;
        // Checked after every attempt regardless of how it returned: a
        // graceful-stop request (the idle sweep tearing this namespace down)
        // should never trigger the backoff-and-restart loop below, no matter
        // which of run_provider_live_sync_once's several exit paths happened
        // to race with it.
        if !matches!(
            stop_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ) {
            println!("provider live sync stopped for {namespace} (idle teardown)");
            return;
        }
        match result {
            Ok(()) => eprintln!("provider live sync ended unexpectedly for {namespace}"),
            Err(error) => eprintln!("provider live sync stopped for {namespace}: {error:?}"),
        }
        record_live_sync_restart();
        eprintln!(
            "provider live sync restarting {namespace} in {}s",
            delay.as_secs()
        );
        tokio::select! {
            _ = &mut stop_rx => {
                println!("provider live sync stopped for {namespace} (idle teardown, during backoff)");
                return;
            }
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

/// How long a namespace can go without a local request before the idle
/// sweep tears down its live-sync task. Not a considered final answer - see
/// PROPOSAL-navigate-triggered-sync.md's "Out of scope" section.
pub(crate) const NAMESPACE_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub(crate) const NAMESPACE_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Process-wide "last locally requested at" per namespace, driving the idle
/// sweep below. Deliberately a separate map from `SyncRegistry` rather than
/// folded into it: this tracks *why* a namespace should keep syncing (local
/// request activity), while `SyncRegistry` tracks *whether* it currently is
/// - a namespace kept alive only by a peer syncing through it (the
/// vendor-patched `iroh-docs` lazy-reactivate path, which never touches this
/// map at all) has no local request activity to record.
pub(crate) static NAMESPACE_ACTIVITY: OnceLock<StdMutex<HashMap<String, Instant>>> = OnceLock::new();

pub(crate) fn namespace_activity() -> &'static StdMutex<HashMap<String, Instant>> {
    NAMESPACE_ACTIVITY.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub(crate) fn record_namespace_request(namespace: &str) {
    namespace_activity()
        .lock()
        .expect("namespace activity lock poisoned")
        .insert(namespace.to_string(), Instant::now());
}

/// Process-wide "last locally requested at" across every namespace, driving
/// the optional idle half of sleep-aware sync (see
/// `spawn_sleep_aware_sync_guard`) - deliberately a single timestamp rather
/// than derived from `NAMESPACE_ACTIVITY`'s per-namespace map, since the
/// question here is simply "has anything local happened recently," not
/// "which specific namespace."
pub(crate) static LAST_LOCAL_ACTIVITY: OnceLock<StdMutex<Instant>> = OnceLock::new();

pub(crate) fn last_local_activity() -> &'static StdMutex<Instant> {
    LAST_LOCAL_ACTIVITY.get_or_init(|| StdMutex::new(Instant::now()))
}

pub(crate) fn record_global_activity() {
    *last_local_activity()
        .lock()
        .expect("last local activity lock poisoned") = Instant::now();
}

/// Ensures `namespace` has a live-sync task running, spawning one from its
/// known ticket if it doesn't, and always records this as fresh activity
/// (resetting the idle clock) whether or not a spawn was needed. A no-op for
/// any namespace not present in `provider` - notably the root registry
/// document, which isn't tracked there and is synced unconditionally for
/// the process's whole lifetime regardless of local request activity (see
/// PROPOSAL-navigate-triggered-sync.md's Tier 1).
///
/// Fires the spawn and returns immediately rather than waiting for the
/// task's initial reconciliation to finish - the same fire-and-forget
/// posture every other spawn_provider_live_sync call site in this file
/// already takes. A request that reactivates an idle namespace may briefly
/// serve slightly-stale local state rather than blocking on a fresh dial;
/// this is the explicit tradeoff the proposal calls out under "Cold-start
/// latency on first request after idle."
pub(crate) fn ensure_namespace_syncing(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    namespace: &str,
) {
    record_global_activity();
    // Only namespaces in `provider` (the ones this machinery actually
    // live-syncs) go into the idle sweep's activity map. Recording the root
    // registry document too - every `/documents/<root>/neighbors` request
    // did - made the sweep log "torn down" for it 5 minutes later while
    // stopping nothing, since its sync isn't a registered task here.
    let read_ticket = {
        let info = provider.read().expect("provider lock poisoned");
        let Some(document) = info.doc_namespace.get(namespace) else {
            return;
        };
        document.read_ticket.clone()
    };
    record_namespace_request(namespace);
    if sync_registry().is_running(namespace) {
        return;
    }
    if is_sleep_paused() {
        return;
    }
    println!("namespace {namespace} requested while idle, reactivating live sync");
    spawn_provider_live_sync(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        gossip.clone(),
        presence_peers.clone(),
        namespace.to_string(),
        read_ticket,
        false,
    );
}

/// Periodically tears down any namespace's live-sync task once it's gone
/// `NAMESPACE_IDLE_TIMEOUT` without a local request - the idle half of
/// navigate-triggered sync. Signals the task via its graceful-stop channel
/// (see `SyncTaskHandle`); the task itself calls `doc.leave()` (in
/// `run_provider_live_sync_once`'s stop-signal arm) before exiting, so the
/// engine-level sync/gossip state is only ever released by the same task
/// that owns the `doc` handle for it, never by a second handle opened here.
/// A task that doesn't exit within a short wait is forced with
/// `AbortHandle::abort()` as a fallback, at the cost of skipping that
/// cycle's `doc.leave()` call (the namespace stays engine-level "syncing"
/// until next torn down successfully - a stuck task is already a symptom
/// worth investigating on its own, not a case worth building more machinery
/// around here).
///
/// Confirmed live (disposable sidecar, temporarily shortened timers) that
/// this forced-abort fallback path does fire if a namespace goes idle while
/// its live-sync task is still in `run_provider_live_sync_once`'s initial
/// setup (import/start_sync/subscribe) rather than already parked in its
/// steady-state select loop - that setup has no cancellation point of its
/// own, so the graceful stop signal has nothing to be received by until
/// setup finishes. Under `NAMESPACE_IDLE_TIMEOUT`'s real 5-minute default
/// this window is negligible (setup's own dial is bounded to ~10s), but a
/// far shorter idle timeout used for testing can hit it reliably - which is
/// how this was found, not by reasoning about it in the abstract.
/// Gracefully stops a namespace's live-sync task if one is registered:
/// signals it, waits up to 5s for its own `doc.leave()`-then-exit (see
/// `SyncTaskHandle`'s own doc comment for why this matters over a bare
/// `abort()`), and force-aborts as a last resort. Always clears this
/// namespace's `NAMESPACE_ACTIVITY` entry regardless of whether a task was
/// actually found, so callers don't need their own not-found branch just to
/// keep that map from accumulating stale entries. Returns whether a task
/// was actually found and stopped.
///
/// Shared between `spawn_namespace_idle_sweep` (one namespace, on its own
/// idle timeout) and the sleep-aware pause action (every namespace, all at
/// once, on a lid-close or global-idle trigger) - same teardown, different
/// callers deciding when it applies.
pub(crate) async fn graceful_stop_namespace(namespace: &str, log_prefix: &str) -> bool {
    let task = sync_registry().take_for_graceful_stop(namespace);
    let stopped = task.is_some();
    if let Some(SyncTaskHandle { join, stop }) = task {
        let abort_handle = join.abort_handle();
        let _ = stop.send(());
        if tokio::time::timeout(Duration::from_secs(5), join)
            .await
            .is_err()
        {
            eprintln!("{log_prefix}: {namespace} did not stop within 5s, forcing abort");
            abort_handle.abort();
        }
    }
    namespace_activity()
        .lock()
        .expect("namespace activity lock poisoned")
        .remove(namespace);
    stopped
}

pub(crate) async fn run_provider_live_sync_once(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    namespace: String,
    ticket_text: String,
    skip_tss_hydration: bool,
    stop_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let ticket = DocTicket::from_str(&ticket_text).context("parsing provider sync doc ticket")?;
    let namespace_id = ticket.capability.id();
    let provider_ids = ticket.nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    let provider_addrs = ticket.nodes.clone();
    if provider_ids.is_empty() {
        anyhow::bail!("provider sync doc ticket has no provider nodes");
    }
    let is_write_ticket = matches!(ticket.capability, Capability::Write(_));
    let doc = docs
        .import(ticket)
        .await
        .context("joining provider live sync doc ticket")?;
    doc.start_sync(
        refreshed_sync_peers(
            &endpoint,
            &merged_peer_addrs(&provider_addrs, &presence_peers, endpoint.id()),
            Some(&presence_peers),
        )
        .await,
    )
    .await
    .context("starting provider live sync with ticket providers")?;
    sync_provider_doc_current_entries(
        &store,
        &endpoint,
        &provider_ids,
        &namespace,
        &doc,
        is_write_ticket,
        skip_tss_hydration,
    )
    .await?;
    let mut events = doc
        .subscribe()
        .await
        .context("subscribing to provider doc")?;
    let mut resync = tokio::time::interval(Duration::from_secs(60));
    resync.tick().await;
    println!("{} provider live sync subscribed to {namespace}", unix_now_ms());
    // Wall-clock (not the tick interval's own monotonic clock) time of the
    // last resync tick, to detect a system sleep/wake cycle: tokio's
    // interval is driven by a monotonic clock that doesn't advance during
    // sleep, so it fires on schedule the instant the process wakes rather
    // than after a multi-hour gap - only comparing against real wall-clock
    // time catches that the process was actually asleep. Confirmed cause of
    // a real incident (2026-08-21): gossip neighbors for a topic died at
    // sleep time and never recovered for 12+ hours despite this resync loop
    // firing every 60s the whole time, because reconnecting through
    // whatever iroh's own connection pool has cached for that peer isn't
    // enough on its own - only a full restart (fresh `docs.import`, fresh
    // `start_sync`) via returning `Err` here and letting
    // `supervise_provider_live_sync` restart this task actually recovers.
    let mut last_tick_wall_clock = SystemTime::now();
    // Consecutive periodic ticks (each ~60s apart) this namespace's gossip
    // topic has reported zero neighbors while peers are expected. Wall-clock
    // gap detection above only fires when a sleep/wake cycle is the known
    // cause; this catches isolation with no such cause (e.g. the namespace's
    // active-view membership got wedged some other way) that would otherwise
    // sit silently until a human notices. Requires two consecutive misses
    // (~120s) before acting, to avoid restarting on a single transient
    // mesh-reshuffle sample.
    let mut empty_neighbor_ticks: u32 = 0;
    loop {
        tokio::select! {
            _ = &mut *stop_rx => {
                println!(
                    "{} provider live sync idle-torn-down {namespace}",
                    unix_now_ms()
                );
                if let Err(error) = doc.leave().await {
                    eprintln!(
                        "{} provider live sync leave failed for {namespace}: {error:?}",
                        unix_now_ms()
                    );
                }
                return Ok(());
            }
            event = events.next() => {
                let Some(event) = event else {
                    anyhow::bail!("provider doc live event stream ended for {namespace}");
                };
                match event.context("reading provider doc live event")? {
                    LiveEvent::InsertLocal { entry } => {
                        record_doc_insert_local();
                        let Some(key) = index_entry_key(entry.key())? else {
                            continue;
                        };
                        println!(
                            "{} provider live sync local {namespace} {key}: {} ({})",
                            unix_now_ms(),
                            entry.content_hash(),
                            entry.timestamp()
                        );
                        if let Err(error) = sync_provider_doc_index_entry(
                            &store,
                            &endpoint,
                            &provider_ids,
                            &namespace,
                            key,
                            entry.content_hash(),
                            entry.timestamp(),
                            is_write_ticket,
                        )
                        .await
                        {
                            eprintln!(
                                "{} provider live sync failed for local {key}: {error:?}",
                                unix_now_ms()
                            );
                        }
                    }
                    LiveEvent::InsertRemote { entry, from, .. } => {
                        record_doc_insert_remote();
                        let Some(key) = index_entry_key(entry.key())? else {
                            continue;
                        };
                        println!(
                            "{} provider live sync remote {namespace} {key} from {from}: {} ({})",
                            unix_now_ms(),
                            entry.content_hash(),
                            entry.timestamp()
                        );
                        if let Err(error) = sync_provider_doc_index_entry(
                            &store,
                            &endpoint,
                            &provider_ids,
                            &namespace,
                            key,
                            entry.content_hash(),
                            entry.timestamp(),
                            is_write_ticket,
                        )
                        .await
                        {
                            eprintln!(
                                "{} provider live sync failed for remote {key}: {error:?}",
                                unix_now_ms()
                            );
                        }
                    }
                    LiveEvent::ContentReady { hash } => {
                        record_doc_content_ready();
                        println!("{} provider live sync content ready {hash}", unix_now_ms());
                    }
                    LiveEvent::PendingContentReady => {
                        record_doc_pending_content_ready();
                        println!(
                            "{} provider live sync pending content ready for {namespace}",
                            unix_now_ms()
                        );
                    }
                    LiveEvent::NeighborUp(peer) => {
                        record_doc_neighbor_up();
                        println!(
                            "{} provider live sync neighbor up {namespace} {peer}",
                            unix_now_ms()
                        );
                    }
                    LiveEvent::NeighborDown(peer) => {
                        record_doc_neighbor_down();
                        println!(
                            "{} provider live sync neighbor down {namespace} {peer}",
                            unix_now_ms()
                        );
                    }
                    LiveEvent::SyncFinished(_) => {}
                }
            }
            _ = resync.tick() => {
                let now = SystemTime::now();
                let elapsed = now
                    .duration_since(last_tick_wall_clock)
                    .unwrap_or(Duration::from_secs(60));
                last_tick_wall_clock = now;
                if elapsed > Duration::from_secs(180) {
                    anyhow::bail!(
                        "wall-clock gap of {}s since last resync tick for {namespace} (expected ~60s) - probably a system sleep/wake cycle, restarting live sync to force fresh connections",
                        elapsed.as_secs()
                    );
                }
                let tick_peer_addrs =
                    merged_peer_addrs(&provider_addrs, &presence_peers, endpoint.id());
                // Recomputed every tick, not just once at start: presence_peers
                // fills in gradually (the heartbeat task needs its own first
                // tick to populate it), so a namespace whose own ticket lists
                // no one but itself can still gain a real peer to check
                // against once presence catches up, without waiting for a
                // full task restart.
                let expects_peers = tick_peer_addrs.iter().any(|addr| addr.id != endpoint.id());
                // No per-tick `start_sync` nudge here on purpose (removed
                // 2026-09-04 - see git history for the intermediate version
                // that only nudged on zero-neighbor ticks, and the matching
                // comment in `run_presence_once` for the full reasoning).
                // `handle_join` in proto/hyparview.rs sends `Message::Join`
                // unconditionally, with no backoff, every time it's called -
                // even gated to "only when empty," that was still a redial
                // once a minute, forever, toward a peer that's actually
                // asleep or offline. HyParView's own repair
                // (`refill_active_from_passive`) already reconnects through
                // whichever other peers are still alive whenever one drops.
                // Between task starts, this namespace used to also get an
                // escalation branch here - `bail!`ing to force a full task
                // restart (re-running this function's own bootstrap
                // `start_sync` above) after `empty_neighbor_ticks >= 2`.
                // Disabled 2026-09-04 for experimentation (see the matching
                // disable in `run_presence_once` for the full tradeoff);
                // the counter and log line stay for observability, the
                // restart they used to trigger doesn't run. Revert this
                // commit to restore the 2026-09-01 zero-neighbors safety net
                // this traded away.
                if expects_peers {
                    match current_gossip_neighbors(&gossip, namespace_id).await {
                        Ok(neighbors) if neighbors.is_empty() => {
                            empty_neighbor_ticks += 1;
                            eprintln!(
                                "{} provider live sync found zero gossip neighbors for {namespace} ({empty_neighbor_ticks} consecutive tick(s))",
                                unix_now_ms()
                            );
                        }
                        Ok(_) => empty_neighbor_ticks = 0,
                        Err(error) => {
                            // Don't let a failed *check* masquerade as either
                            // signal - leave the counter as-is and try again
                            // next tick.
                            eprintln!(
                                "{} provider live sync neighbor check failed for {namespace}: {error:?}",
                                unix_now_ms()
                            );
                        }
                    }
                }
                record_doc_resync();
                println!(
                    "{} provider live sync periodic resync for {namespace}",
                    unix_now_ms()
                );
                if let Err(error) = sync_provider_doc_current_entries_once(
                    &store,
                    &endpoint,
                    &provider_ids,
                    &namespace,
                    &doc,
                    is_write_ticket,
                )
                .await
                {
                    eprintln!(
                        "{} provider live sync periodic resync failed for {namespace}: {error:?}",
                        unix_now_ms()
                    );
                }
            }
        }
    }
}

/// Checks the tss app's three known keys once each, hydrating whichever are
/// present, with no retry. Used on periodic resync, where a document that
/// isn't tss-shaped (most chat topics) has already been established as such
/// by the initial check - polling for up to 120s per key, every resync
/// cycle, for every non-tss document, is pure waste, and with several
/// documents open concurrently it backs up the shared Docs actor badly
/// enough to stall unrelated requests. The live event stream (InsertLocal/
/// InsertRemote) already handles genuinely new arrivals reactively; this is
/// just a light catch-up pass, not the primary mechanism.
pub(crate) async fn sync_provider_doc_current_entries_once(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    namespace: &str,
    doc: &iroh_docs::api::Doc,
    include_editor: bool,
) -> Result<()> {
    for key in ["app.collection", "root-page.collection", "pages.collection"] {
        let entry = doc
            .get_one(Query::single_latest_per_key().key_exact(key))
            .await
            .with_context(|| format!("querying doc entry {key}"))?;
        let Some(entry) = entry else {
            continue;
        };
        sync_provider_doc_index_entry(
            store,
            endpoint,
            provider_ids,
            namespace,
            key,
            entry.content_hash(),
            entry.timestamp(),
            include_editor,
        )
        .await
        .with_context(|| format!("hydrating current provider entry {key}"))?;
    }
    Ok(())
}

/// Eagerly hydrates the tss app's three known keys, if they exist, retrying
/// for a while if not. This is tss-specific by nature (nothing else uses
/// this fixed 3-key shape), so a missing key isn't an error - it just means
/// the synced document isn't a tss-shaped one (e.g. a chat topic, keyed by
/// `msg/<author>/<seq>` instead). Failing hard here would otherwise put a
/// non-tss document into a permanent restart-with-backoff loop in
/// `supervise_provider_live_sync`, since it would never acquire these keys.
///
/// Only used for the initial sync right after connecting, where a genuine
/// tss doc's content may legitimately still be arriving - see
/// `sync_provider_doc_current_entries_once` for the cheap periodic-resync
/// counterpart, which doesn't retry.
///
/// `skip_entirely`, when true, bypasses all three tss-specific checks
/// outright rather than just bounding them - for a caller that already
/// knows structurally this namespace is never tss-shaped (a chat topic, or
/// any /doc caller that said so), even the bounded ~4.5s-per-key cost
/// below is pure waste. It still calls `nudge_doc_sync` first, though: that
/// waste-avoidance doesn't extend to skipping active polling altogether -
/// see that function's own comment for why. Absent skip_entirely (the
/// general case - apps/ discovery, generic /doc import, startup wiring), each
/// key is still bounded via key_exists_soon rather than wait_for_doc_entry's
/// raw up-to-120s retry: this function
/// runs once per namespace on every live-sync task's initial connect, so an
/// unbounded per-key wait here was blocking the shared iroh-docs actor for
/// up to 360s on first connect for *any* non-tss-shaped document - not just
/// topics, but chat's own directory doc too (it only ever sets
/// app.collection, never the two page-tree keys).
pub(crate) async fn sync_provider_doc_current_entries(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    namespace: &str,
    doc: &iroh_docs::api::Doc,
    include_editor: bool,
    skip_entirely: bool,
) -> Result<()> {
    if skip_entirely {
        nudge_doc_sync(doc).await;
        return Ok(());
    }
    for key in ["app.collection", "root-page.collection", "pages.collection"] {
        if !key_exists_soon(doc, key).await? {
            println!("provider live sync {namespace}: no {key} entry, skipping tss hydration for this document");
            continue;
        }
        let entry = wait_for_doc_entry(doc, key).await?;
        sync_provider_doc_index_entry(
            store,
            endpoint,
            provider_ids,
            namespace,
            key,
            entry.content_hash(),
            entry.timestamp(),
            include_editor,
        )
        .await
        .with_context(|| format!("hydrating current provider entry {key}"))?;
    }
    Ok(())
}

pub(crate) async fn sync_provider_doc_index_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    namespace: &str,
    key: &str,
    hash: Hash,
    _timestamp: u64,
    include_editor: bool,
) -> Result<()> {
    println!("provider live sync {namespace} {key}: {hash}");
    let downloader = store.downloader(endpoint);
    match key {
        "app.collection" => {
            hydrate_app_collection_hash(
                store,
                endpoint,
                &downloader,
                provider_ids,
                hash,
                include_editor,
            )
            .await?;
        }
        "root-page.collection" => {
            hydrate_page_collection_hash(store, endpoint, &downloader, provider_ids, key, hash)
                .await?;
        }
        "pages.collection" => {
            hydrate_pages_collection_hash(store, endpoint, &downloader, provider_ids, "", hash)
                .await?;
        }
        _ => {}
    }
    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing provider blob store after live update")?;
    println!("provider live sync hydrated {namespace} {key}: {hash}");
    Ok(())
}
