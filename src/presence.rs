use super::*;

/// EndpointIds of other chassis seen in the root document's `presence/`
/// prefix (see `supervise_presence`). Used as a fallback bootstrap source for
/// every namespace's own live-sync task, alongside whatever a namespace's own
/// DocTicket embeds - critical for a namespace's own origin chassis, whose
/// stored ticket can end up listing no one but itself (self-fetched via
/// `/doc`, see vendor/README-patch.md's iroh-gossip incident writeup),
/// leaving it with no other way to learn a real peer address to dial after a
/// restart. Empty and never populated when `BOTTOM_UP_ROOT_TICKET` isn't set
/// - purely additive, doesn't change behavior for a chassis not opted into
/// the root document.
///
/// Deliberately no time-based staleness cutoff: an EndpointId doesn't expire
/// just because its heartbeat is old, and a chassis's own liveness is exactly as
/// verifiable as an actual dial attempt makes it, not as guessable as "how
/// long ago was the last write replicated to me" - the latter conflates "this
/// peer is gone" with "the channel this data travels over is itself stalled"
/// (confirmed as the actual situation in a real incident: the root
/// document's own gossip mesh went quiet for over an hour while every
/// still-alive peer's entry sat frozen, un-refreshed, well past any
/// reasonable fixed cutoff). Instead: `candidates` holds every id currently
/// believed reachable (with the `last_seen_ms` last read for it, used only to
/// detect a genuinely newer heartbeat); `failed_at` holds ids a real dial
/// attempt has already failed against, keyed by the `last_seen_ms` value that
/// attempt was made against - suppressing re-offering that *exact* stale
/// belief as a candidate again, without permanently blacklisting the id, so
/// a later, strictly newer heartbeat (real evidence the peer is back) lifts
/// the suppression on its own.
///
/// That "wait for a strictly newer heartbeat" rule has its own gap, though:
/// two mutually-isolated peers can never produce the newer heartbeat each is
/// waiting on from the other, since the same stalled channel carries both
/// (confirmed live, 2026-10-09).
/// `retry_backoff` closes it without reintroducing the time-based "assume
/// alive" cutoff rejected above - it paces a periodic *real* dial attempt
/// (see `retry_suppressed_candidates`) against each suppressed id, doubling
/// the wait on every failure, capped, independent of its heartbeat. A dial
/// succeeding is hard evidence, same standard `failed_at` already holds
/// unsuppression to - this just stops that evidence from being the only
/// path ever checked again.
#[derive(Default)]
pub(crate) struct PresenceState {
    pub(crate) candidates: HashMap<EndpointId, u64>,
    pub(crate) failed_at: HashMap<EndpointId, u64>,
    pub(crate) retry_backoff: HashMap<EndpointId, (Instant, Duration)>,
}

pub(crate) type SharedPresencePeers = Arc<std::sync::RwLock<PresenceState>>;

/// Removes `id` from the presence candidate list after a real dial attempt
/// against it has failed, recording the exact `last_seen_ms` value that
/// attempt was made against so a later, strictly newer heartbeat for the same
/// id can lift the suppression (see `PresenceState`, `run_presence_once`).
/// A no-op if `id` isn't currently a presence candidate at all (e.g. it came
/// from the namespace's own ticket instead).
pub(crate) fn mark_presence_dial_failed(presence_peers: &SharedPresencePeers, id: EndpointId) {
    let mut state = presence_peers.write().expect("presence peers lock poisoned");
    if let Some(last_seen_ms) = state.candidates.remove(&id) {
        state.failed_at.insert(id, last_seen_ms);
    }
}

pub(crate) const SUPPRESSED_RETRY_BASE: Duration = Duration::from_secs(60);
pub(crate) const SUPPRESSED_RETRY_CAP: Duration = Duration::from_secs(600);

/// Periodically re-attempts a real connectivity check (a bare docs-ALPN
/// dial, by id only - never a stale ticket-embedded address, see
/// `merged_peer_addrs`) against every currently-suppressed presence
/// candidate, paced by its own exponential backoff rather than gated on a
/// newer heartbeat - see the `retry_backoff` doc comment on `PresenceState`
/// for why that's needed. Called once per presence tick in
/// `run_presence_once`; every other consumer of `candidates` (every
/// namespace's own `merged_peer_addrs` call) benefits immediately since
/// `PresenceState` is shared.
pub(crate) async fn retry_suppressed_candidates(endpoint: &Endpoint, presence_peers: &SharedPresencePeers) {
    let due: Vec<EndpointId> = {
        let state = presence_peers.read().expect("presence peers lock poisoned");
        let now = Instant::now();
        state
            .failed_at
            .keys()
            .copied()
            .filter(|id| match state.retry_backoff.get(id) {
                Some((next_retry, _)) => now >= *next_retry,
                None => true,
            })
            .collect()
    };
    for id in due {
        let reachable = matches!(
            timeout(
                Duration::from_secs(10),
                endpoint.connect(EndpointAddr::new(id), DOCS_ALPN)
            )
            .await,
            Ok(Ok(_))
        );
        let mut state = presence_peers.write().expect("presence peers lock poisoned");
        if reachable {
            state.failed_at.remove(&id);
            state.retry_backoff.remove(&id);
            state.candidates.insert(id, unix_now_ms());
            println!("presence: suppressed candidate {id} answered a real dial, unsuppressing");
        } else {
            let backoff = state
                .retry_backoff
                .get(&id)
                .map(|(_, backoff)| (*backoff * 2).min(SUPPRESSED_RETRY_CAP))
                .unwrap_or(SUPPRESSED_RETRY_BASE);
            state
                .retry_backoff
                .insert(id, (Instant::now() + backoff, backoff));
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PresenceEntry {
    pub(crate) last_seen_ms: u64,
}

/// Dials every distinct peer id concurrently (one task per id in a
/// `JoinSet`, mirroring the shape `net.rs`'s own gossip `Dialer` already
/// uses for its bounded dials), rather than the one-at-a-time loop this
/// used to be. Sequential dialing meant a handful of long-dead candidates
/// each cost their own full 10s timeout, serialized - the exact "up to
/// N*10s" cost that made a naive per-tick reactivation probe too expensive
/// to run often. Concurrent dialing bounds the whole batch to one timeout
/// window instead.
///
/// `by_id` is seeded with every candidate's ticket-known address *before*
/// any dial starts, and only overwritten per-id if that id's own
/// `remote_info` call comes back with something - a dial (or the whole
/// task) failing leaves the original ticket address in place rather than
/// erasing it. Seeding from deduplicated ids (not the raw, possibly
/// duplicate-containing `ticket_peers` slice) means at most one task ever
/// dials a given id, so there's no race over which of two concurrent
/// dials for the same id "wins" the merge.
pub(crate) async fn refreshed_sync_peers(
    endpoint: &Endpoint,
    ticket_peers: &[EndpointAddr],
    presence_peers: Option<&SharedPresencePeers>,
) -> Vec<EndpointAddr> {
    let mut by_id = BTreeMap::new();
    for peer in ticket_peers {
        by_id.entry(peer.id).or_insert_with(|| peer.clone());
    }

    let self_id = endpoint.id();
    let mut dials = JoinSet::new();
    for (&id, addr) in by_id.iter() {
        if id == self_id {
            record_docs_alpn_self_skip();
            continue;
        }
        let endpoint = endpoint.clone();
        let addr = addr.clone();
        let presence_peers = presence_peers.cloned();
        dials.spawn(async move {
            record_docs_alpn_attempt();
            match timeout(Duration::from_secs(10), endpoint.connect(addr, DOCS_ALPN)).await {
                Ok(Ok(connection)) => {
                    record_docs_alpn_success();
                    println!("refreshed sync peer {id} via docs ALPN dial");
                    drop(connection);
                }
                Ok(Err(error)) => {
                    record_docs_alpn_failure();
                    eprintln!("sync peer {id} docs ALPN dial failed: {error:?}");
                    if let Some(presence_peers) = &presence_peers {
                        mark_presence_dial_failed(presence_peers, id);
                    }
                }
                Err(_) => {
                    record_docs_alpn_timeout();
                    eprintln!("sync peer {id} docs ALPN dial timed out");
                    if let Some(presence_peers) = &presence_peers {
                        mark_presence_dial_failed(presence_peers, id);
                    }
                }
            }
            let refreshed = endpoint.remote_info(id).await.map(|info| {
                EndpointAddr::from_parts(info.id(), info.into_addrs().map(|addr| addr.into_addr()))
            });
            (id, refreshed)
        });
    }

    while let Some(result) = dials.join_next().await {
        match result {
            Ok((id, Some(addr))) => {
                by_id.insert(id, addr);
            }
            Ok((_, None)) => {}
            Err(join_error) => {
                eprintln!("refreshed sync peer dial task panicked: {join_error:?}");
            }
        }
    }

    by_id.into_values().collect()
}

/// Combines a namespace's own ticket-embedded providers with whatever this
/// process currently knows via the root document's `presence/` prefix,
/// deduplicated by id. Every result is address-less (`EndpointAddr::new`,
/// id only) regardless of source - `Docs` discovery/relay resolves live
/// addresses by id, already proven for `refreshed_sync_peers`'s own
/// fallback case. A ticket's *embedded* direct-socket hint is deliberately
/// discarded here, not just supplemented: it's frozen at ticket-mint time
/// (often self-referential on these chassis, see `root_doc_presence_ids`),
/// never refreshed the way `refreshed_sync_peers` refreshes it via
/// `remote_info`, and used to silently shadow a fresher presence-derived
/// entry for the same id (dedup kept whichever source listed the id first).
/// Relay-based resolution has since been confirmed reliable (since the
/// network moved to the iroh-services relay preset) where stale embedded
/// addresses have not - prefer it unconditionally rather than racing a
/// live lookup against a potentially-dead cached one.
pub(crate) fn merged_peer_addrs(
    ticket_addrs: &[EndpointAddr],
    presence_peers: &SharedPresencePeers,
    self_id: EndpointId,
) -> Vec<EndpointAddr> {
    let mut ids: Vec<EndpointId> = ticket_addrs.iter().map(|addr| addr.id).collect();
    let known_ids: HashSet<EndpointId> = ids.iter().copied().collect();
    let candidates: Vec<EndpointId> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    for id in candidates {
        if id != self_id && !known_ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.into_iter().map(EndpointAddr::new).collect()
}

/// Every `EndpointId` `doc`'s own already-local copy of the root document's
/// `presence/*` entries currently lists, as bare address-less
/// `EndpointAddr`s (same posture as `merged_peer_addrs`'s presence-derived
/// entries - relay/DNS discovery resolves them by id). Unlike
/// `merged_peer_addrs`, which only draws on the in-memory `presence_peers`
/// state (empty at root-document bootstrap, before presence's own task has
/// run even once), this reads straight from `doc`'s on-disk content -
/// available instantly on ANY restart of an already-known root document,
/// regardless of whether the frozen `BOTTOM_UP_ROOT_TICKET` happens to list
/// a still-reachable peer.
///
/// Built to fix a real, confirmed gap: 4939/4949/4950's actual configured
/// root tickets are all self-referential (list only themselves), so
/// `docs_alpn_self_skip` throws away the ticket's only chassis on every
/// restart, and reconnection has been surviving purely on incidental luck
/// (whichever `apps/*` entry was last republished happening to embed a
/// live peer address, or presence's own five-minute tick eventually
/// finding one). Seeding `start_sync` with this instead makes that
/// recovery deliberate rather than incidental, using data this process
/// already has, not a re-minted ticket.
pub(crate) async fn root_doc_presence_ids(
    doc: &iroh_docs::api::Doc,
    self_id: EndpointId,
) -> Vec<EndpointAddr> {
    let Ok(entries) = doc
        .get_many(Query::single_latest_per_key().key_prefix(PRESENCE_KEY_PREFIX))
        .await
    else {
        return Vec::new();
    };
    tokio::pin!(entries);
    let mut addrs = Vec::new();
    while let Some(Ok(entry)) = entries.next().await {
        let Some(id_text) = entry
            .key()
            .strip_prefix(PRESENCE_KEY_PREFIX.as_bytes())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            continue;
        };
        if let Ok(id) = EndpointId::from_str(id_text) {
            if id != self_id {
                addrs.push(EndpointAddr::new(id));
            }
        }
    }
    addrs
}

/// A presence ticket's text (an AppTicket or a plain DocTicket, as for
/// `BOTTOM_UP_ROOT_TICKET`).
fn parse_presence_ticket(bytes: &[u8]) -> Option<DocTicket> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let text = AppTicket::from_str(text)
        .ok()
        .map(|app| app.into_doc_ticket().to_string())
        .unwrap_or_else(|| text.to_string());
    DocTicket::from_str(&text).ok()
}

/// The presence document the root names under `PRESENCE_TICKET_KEY`,
/// fetching the ticket's content from `provider_ids` if it isn't here yet.
/// `None`: the root names none (yet), and presence lives in the root.
///
/// Presence lives outside the root so the root can be read-only to every
/// chassis but its publishers: every chassis has to write its heartbeat
/// somewhere, and the presence document's write ticket is shared for
/// exactly that (PUBLISHING-DESIGN.md).
pub(crate) async fn open_presence_document(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    root_doc: &iroh_docs::api::Doc,
    provider_ids: &[EndpointId],
) -> Option<iroh_docs::api::Doc> {
    let entry = root_doc
        .get_one(Query::single_latest_per_key().key_exact(PRESENCE_TICKET_KEY))
        .await
        .ok()??;
    if entry.content_len() == 0 {
        return None;
    }
    ensure_local(store, endpoint, provider_ids, entry.content_hash()).await.ok()?;
    let bytes = store.get_bytes(entry.content_hash()).await.ok()?;
    let ticket = parse_presence_ticket(&bytes)?;
    match docs.import(ticket).await {
        Ok(doc) => Some(doc),
        Err(error) => {
            eprintln!("presence: couldn't join the presence document the root names: {error:#}");
            None
        }
    }
}

/// Every other chassis seen in presence, for seeding a sync at startup: the
/// root's own `presence/` entries (all there is when the root names no
/// presence document, and what older chassis wrote) plus the presence
/// document's, when the root names one this chassis already has. Reads only
/// what's local; never waits on the network.
pub(crate) async fn presence_ids(
    store: &FsStore,
    docs: &Docs,
    root_doc: &iroh_docs::api::Doc,
    self_id: EndpointId,
) -> Vec<EndpointAddr> {
    let mut addrs = root_doc_presence_ids(root_doc, self_id).await;
    let Ok(Some(entry)) = root_doc
        .get_one(Query::single_latest_per_key().key_exact(PRESENCE_TICKET_KEY))
        .await
    else {
        return addrs;
    };
    let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
        return addrs;
    };
    let Some(ticket) = parse_presence_ticket(&bytes) else {
        return addrs;
    };
    if let Ok(Some(presence_doc)) = docs.open(ticket.capability.id()).await {
        for addr in root_doc_presence_ids(&presence_doc, self_id).await {
            if !addrs.iter().any(|known| known.id == addr.id) {
                addrs.push(addr);
            }
        }
    }
    addrs
}

/// Merges every other chassis's heartbeat in `doc` into `presence_peers`.
async fn merge_presence_entries(
    store: &FsStore,
    endpoint: &Endpoint,
    doc: &iroh_docs::api::Doc,
    provider_ids: &[EndpointId],
    self_id: EndpointId,
    presence_peers: &SharedPresencePeers,
) -> Result<()> {
    let entries = doc
        .get_many(Query::single_latest_per_key().key_prefix(PRESENCE_KEY_PREFIX))
        .await
        .context("listing presence entries")?;
    tokio::pin!(entries);
    while let Some(entry) = entries.next().await {
        let Ok(entry) = entry else { continue };
        let Some(id_text) = entry
            .key()
            .strip_prefix(PRESENCE_KEY_PREFIX.as_bytes())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            continue;
        };
        let Ok(id) = EndpointId::from_str(id_text) else {
            continue;
        };
        if id == self_id {
            continue;
        }
        // Content isn't fetched from a real peer for every other entry
        // on every tick - ensure_local is a no-op once this process has
        // seen a given id's entry once (document sync already replicates
        // it reactively), and a not-yet-fetched entry just isn't merged
        // in yet rather than treated as fatal.
        if ensure_local(store, endpoint, provider_ids, entry.content_hash())
            .await
            .is_err()
        {
            continue;
        }
        let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<PresenceEntry>(&bytes) else {
            continue;
        };
        let mut state = presence_peers.write().expect("presence peers lock poisoned");
        // A dial against this exact heartbeat already failed and nothing
        // newer has shown up since - stay suppressed rather than
        // immediately re-offering the same stale belief again next tick.
        if state.failed_at.get(&id).is_some_and(|&failed_at| parsed.last_seen_ms <= failed_at) {
            continue;
        }
        state.candidates.insert(id, parsed.last_seen_ms);
    }
    Ok(())
}

/// Everything `main` needs to finish setting up the root document, from
/// whichever source `join_root_document` used.
pub(crate) struct RootJoin {
    pub(crate) namespace: iroh_docs::NamespaceId,
    /// `Some` when this join came from `BOTTOM_UP_ROOT_TICKET` this run;
    /// `None` when it came from a namespace persisted by a past run's
    /// ticket-based join (see `ROOT_NAMESPACE_FILE`). Threaded through to
    /// `supervise_apps_directory`/`spawn_presence`, both of which fall back
    /// to reopening the document by id (no ticket needed - the capability
    /// is already durably held locally) wherever they'd otherwise reimport.
    pub(crate) ticket_text: Option<String>,
    pub(crate) ticket_nodes: Vec<EndpointAddr>,
    pub(crate) can_write: bool,
    pub(crate) doc: iroh_docs::api::Doc,
}

/// Joins the root document if configured either way: `BOTTOM_UP_ROOT_TICKET`
/// set (the normal path - also persists the namespace to
/// `ROOT_NAMESPACE_FILE` so a *later* restart can rejoin without it), or,
/// absent that, a namespace this same `DATA_DIR` persisted from some past
/// run's ticket-based join. The env var always wins when both are present -
/// pointing a chassis at a different root document is just setting it once
/// more, same as today.
///
/// A completely new instance has no way around supplying the ticket at
/// least once: nothing else can tell this process which namespace *is* the
/// root document. But once that's happened, `BOTTOM_UP_ROOT_TICKET` stops
/// being load-bearing on every subsequent restart - reopening the
/// already-local document recovers whatever capability (read or write) the
/// original import durably granted, and `root_doc_presence_ids` (used by
/// both call sites right after this returns) gives it real fleet-member
/// ids to reconnect through independent of any ticket.
///
/// A persisted-but-no-longer-locally-known namespace (`DATA_DIR` wiped, or
/// never actually finished importing) degrades to "no root document
/// configured" - logged, not a hard error - the same graceful fallback as
/// a chassis that never had either source set.
/// Roots that have been replaced, and the read ticket of the root that
/// replaces each: a chassis whose root is one of these joins the new one
/// instead, whether the old one comes from `BOTTOM_UP_ROOT_TICKET` (as
/// installed launchd jobs have it) or from `ROOT_NAMESPACE_FILE`. Filled in
/// by the release that moves the fleet to a publishers-only root
/// (PUBLISHING-DESIGN.md, "Replaced roots").
pub(crate) const ROOT_SUCCESSORS: &[(&str, &str)] = &[
    // The shared public root (writable by every chassis) -> the
    // publishers-only root, read-only to everyone else (v14, 2026-12-07).
    (
        "28f7400ea6105f5cb1dc0e3d61709e546d8a7bb7565c239edab9f01fb595eeeb",
        "appaaaqi4tpn52adyjuqy5ucn7t7h7yzwbrmkixvvb6qvck3ligempildc27nsjcsegagvi7fiypdpatpjckojvkm5hlbl5ynrdd2tb4o7xwhreh3y7lycgwcaagjuhi5dqom5c6l3foj3henzworyg4z3nojztkzlspaxhk43xgexhezlmmf4s42lsn5uc243wmmxgg33nf4aqacqkbibjp5ydaeakyg7ii6l7oaybac63nbcbs73qgaiaycuactex64bqcajiayic4aatnbeaaaaaaaaaaaad5wyagaibfadbalqacnueqhdz62kdylnv6dw3aaybaeuameboaajwqsd54wmyjsxh7e3o3mad",
    ),
];

/// `<old root namespace>=<new root ticket>`: one more successor, for
/// rehearsing a move between throwaway roots. It grants nothing
/// `BOTTOM_UP_ROOT_TICKET` doesn't already.
pub(crate) const ROOT_SUCCESSOR_ENV: &str = "BOTTOM_UP_ROOT_SUCCESSOR";

fn ticket_namespace(text: &str) -> Option<iroh_docs::NamespaceId> {
    let text = text.trim();
    let ticket = AppTicket::from_str(text)
        .ok()
        .map(|app| app.into_doc_ticket())
        .or_else(|| DocTicket::from_str(text).ok())?;
    Some(ticket.capability.id())
}

/// The successor of root `namespace`, if it has been replaced.
pub(crate) fn root_successor(namespace: iroh_docs::NamespaceId) -> Option<String> {
    let text = namespace.to_string();
    if let Ok(value) = std::env::var(ROOT_SUCCESSOR_ENV) {
        if let Some((old, new)) = value.split_once('=') {
            if old.trim() == text {
                return Some(new.trim().to_string());
            }
        }
    }
    ROOT_SUCCESSORS
        .iter()
        .find(|(old, _)| *old == text)
        .map(|(_, new)| new.to_string())
}

/// The ticket to join the root with: `BOTTOM_UP_ROOT_TICKET`, or the
/// successor of the root it (or the saved namespace) names. `None`: rejoin
/// the saved root as it is.
async fn root_ticket_to_join(namespace_file: &Path) -> Option<String> {
    let configured = std::env::var(ROOT_TICKET_ENV).ok();
    let current = match &configured {
        Some(text) => ticket_namespace(text),
        None => tokio::fs::read_to_string(namespace_file)
            .await
            .ok()
            .and_then(|saved| iroh_docs::NamespaceId::from_str(saved.trim()).ok()),
    };
    if let Some(successor) = current.and_then(root_successor) {
        println!(
            "root document {} has been replaced; joining its successor",
            current.map(|namespace| namespace.to_string()).unwrap_or_default()
        );
        return Some(successor);
    }
    configured
}

pub(crate) async fn join_root_document(bottom_up_dir: &Path, docs: &Docs) -> Result<Option<RootJoin>> {
    let namespace_file = bottom_up_dir.join(ROOT_NAMESPACE_FILE);
    if let Some(raw_root_ticket_text) = root_ticket_to_join(&namespace_file).await {
        // BOTTOM_UP_ROOT_TICKET may be either kind, same as the `/doc?ticket=`
        // route already normalizes (see handle_doc_request): a self-describing
        // AppTicket - what GET /documents/<ns>/ticket actually emits today -
        // or a plain DocTicket. Normalize to a DocTicket string either way,
        // since that's what docs.import() and every later re-parse of
        // ticket_text (e.g. provider live-sync's own re-dial) expects.
        let root_ticket_text = AppTicket::from_str(&raw_root_ticket_text)
            .ok()
            .map(|app| app.into_doc_ticket().to_string())
            .unwrap_or(raw_root_ticket_text);
        let root_ticket =
            DocTicket::from_str(&root_ticket_text).context("parsing BOTTOM_UP_ROOT_TICKET")?;
        let can_write = matches!(root_ticket.capability, Capability::Write(_));
        let namespace = root_ticket.capability.id();
        let ticket_nodes = root_ticket.nodes.clone();
        let doc = docs
            .import(root_ticket)
            .await
            .context("joining root document")?;
        tokio::fs::write(&namespace_file, namespace.to_string())
            .await
            .with_context(|| format!("persisting {}", namespace_file.display()))?;
        return Ok(Some(RootJoin {
            namespace,
            ticket_text: Some(root_ticket_text),
            ticket_nodes,
            can_write,
            doc,
        }));
    }
    let Ok(saved) = tokio::fs::read_to_string(&namespace_file).await else {
        return Ok(None);
    };
    let Ok(namespace) = iroh_docs::NamespaceId::from_str(saved.trim()) else {
        eprintln!(
            "ignoring malformed {} - set BOTTOM_UP_ROOT_TICKET to rejoin",
            namespace_file.display()
        );
        return Ok(None);
    };
    let Some(doc) = docs
        .open(namespace)
        .await
        .context("reopening persisted root document")?
    else {
        eprintln!(
            "persisted root document {namespace} is not locally known (DATA_DIR reset?) - \
             set BOTTOM_UP_ROOT_TICKET to rejoin"
        );
        return Ok(None);
    };
    let can_write = doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .is_ok();
    Ok(Some(RootJoin {
        namespace,
        ticket_text: None,
        ticket_nodes: Vec::new(),
        can_write,
        doc,
    }))
}

/// Handle for the single, process-wide presence task, mirroring
/// `SyncTaskHandle`'s shape but held as one slot rather than a per-namespace
/// map - there is exactly one presence task per process, not one per
/// namespace. Lets the sleep-aware pause action (see
/// `spawn_sleep_aware_sync_guard`) signal it to stop cleanly, the same way
/// `SyncRegistry` lets namespaces be stopped.
pub(crate) struct PresenceTaskHandle {
    pub(crate) join: tokio::task::JoinHandle<()>,
    pub(crate) stop: tokio::sync::oneshot::Sender<()>,
}

pub(crate) static PRESENCE_TASK: OnceLock<StdMutex<Option<PresenceTaskHandle>>> = OnceLock::new();

pub(crate) fn presence_task() -> &'static StdMutex<Option<PresenceTaskHandle>> {
    PRESENCE_TASK.get_or_init(|| StdMutex::new(None))
}

pub(crate) fn spawn_presence(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket_text: Option<String>,
    root_ticket_nodes: Vec<EndpointAddr>,
    presence_peers: SharedPresencePeers,
) {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let join = tokio::spawn(supervise_presence(
        store,
        endpoint,
        docs,
        gossip,
        root_namespace,
        root_ticket_text,
        root_ticket_nodes,
        presence_peers,
        stop_rx,
    ));
    let mut slot = presence_task().lock().expect("presence task lock poisoned");
    if let Some(previous) = slot.replace(PresenceTaskHandle {
        join,
        stop: stop_tx,
    }) {
        previous.join.abort();
    }
}

pub(crate) async fn supervise_presence(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket_text: Option<String>,
    root_ticket_nodes: Vec<EndpointAddr>,
    presence_peers: SharedPresencePeers,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        match run_presence_once(
            &store,
            &endpoint,
            &docs,
            &gossip,
            root_namespace,
            root_ticket_text.as_deref(),
            &root_ticket_nodes,
            &presence_peers,
            &mut stop_rx,
        )
        .await
        {
            // Ok(()) is reserved for a deliberate stop request (see the
            // stop_rx arm below) - unlike a namespace's live-sync task,
            // presence doesn't get respawned by ensure_namespace_syncing on
            // the next local request, so it must not auto-restart here; the
            // sleep-aware resume action calls spawn_presence again itself
            // when it's actually time to come back.
            Ok(()) => {
                eprintln!("presence heartbeat stopped by request");
                return;
            }
            Err(error) => eprintln!("presence heartbeat stopped: {error:?}"),
        }
        eprintln!("presence heartbeat restarting in {}s", delay.as_secs());
        // A stop request landing during this backoff wait must be honored
        // immediately too, not just while run_presence_once's own select
        // loop is running - otherwise a pause requested right after a
        // transient error can sit unacknowledged for up to 60s (this
        // function's own max backoff) before `pause_presence`'s 5s wait
        // gives up and force-aborts instead of getting the clean
        // `root_doc.leave()` a graceful stop is supposed to guarantee.
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = &mut stop_rx => {
                eprintln!("presence heartbeat stopped by request during backoff");
                return;
            }
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

/// Publishes this chassis's own liveness into the root document's
/// `presence/<endpoint-id>` on a timer, and merges every other id seen there
/// into `presence_peers` (see `PresenceState` for why this is a merge, never
/// a wholesale replace, and carries no time-based staleness cutoff). The root
/// document is deliberately the source for this instead of any individual
/// namespace's own ticket: every chassis rejoins it reliably on restart
/// (its ticket comes from `BOTTOM_UP_ROOT_TICKET`, minted once and never
/// self-reimported), unlike a namespace's own ticket, which for that
/// namespace's origin chassis can end up self-referential and useless for
/// bootstrapping (see `merged_peer_addrs`, `vendor/README-patch.md`).
///
/// Also the *only* reactivation path the root document's own gossip topic
/// has. Every namespace tracked in `provider` gets request-triggered
/// reactivation for free (`ensure_namespace_syncing`, driven by whatever
/// HTTP route a browser or peer happens to hit), but nothing ever browses
/// `/documents/<root-namespace>/...` directly, so that path never fires
/// here. Confirmed live (2026-09-01): the root topic dropped to zero gossip
/// neighbors fleet-wide and sat there for ~16h with nothing to notice or
/// react, while `chat`/`crosstest` on the same chassis recovered fine
/// because *something* kept hitting their routes. This tick is that
/// something for presence: every tick nudges sync with a merged peer list
/// (ticket chassis plus whatever `presence_peers` has independently learned);
/// after two consecutive ticks with zero gossip neighbors (same threshold
/// and rationale as `run_provider_live_sync_once`'s own watchdog - don't
/// react to a single mesh-reshuffle sample), force a full leave-and-reimport
/// rather than trust a bare `start_sync` retry on the same handle to be
/// enough - the same "only a fresh `docs.import` actually clears it" lesson
/// the 2026-08-21 sleep/wake incident already established for provider docs.
pub(crate) async fn run_presence_once(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket_text: Option<&str>,
    root_ticket_nodes: &[EndpointAddr],
    presence_peers: &SharedPresencePeers,
    stop_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let root_doc = docs
        .open(root_namespace)
        .await
        .context("opening root document for presence")?
        .context("root document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author for presence heartbeat")?;
    let self_id = endpoint.id();
    let root_provider_ids: Vec<EndpointId> =
        root_ticket_nodes.iter().map(|node| node.id).collect();
    // One-time dial-out from the ticket's/presence's known peer list, at
    // task start (which for presence means process startup or a
    // sleep-aware resume) - not repeated on every tick below. HyParView's
    // own repair (`refill_active_from_passive`) handles reconnection among
    // whichever peers are still alive after that; this seed is only what
    // gets HyParView something to work with in the first place, since it
    // has no bootstrap/discovery mechanism of its own (see the removed
    // per-tick nudge below and vendor/README-patch.md for the full
    // reasoning - a clean pause's `Disconnect{alive:false}` purges a peer
    // from the *passive* view too, not just active, so nothing organic is
    // left to rediscover it without this).
    root_doc
        .start_sync(merged_peer_addrs(root_ticket_nodes, presence_peers, self_id))
        .await
        .context("bootstrapping root document sync")?;
    // Where heartbeats go: the presence document the root names, or the
    // root itself when it names none. Looked for again each tick until
    // found, since the root's pointer may sync in after this starts.
    let mut presence_doc: Option<iroh_docs::api::Doc> = None;
    let mut last_heartbeat_error: Option<String> = None;
    let mut ticker = tokio::time::interval(PRESENCE_HEARTBEAT_INTERVAL);
    let mut empty_neighbor_ticks: u32 = 0;
    loop {
        tokio::select! {
            _ = &mut *stop_rx => {
                if let Err(error) = root_doc.leave().await {
                    eprintln!(
                        "root document leave failed during sleep-aware pause: {error:?}"
                    );
                }
                if let Some(doc) = presence_doc.take() {
                    if let Err(error) = doc.leave().await {
                        eprintln!("presence document leave failed during sleep-aware pause: {error:?}");
                    }
                }
                return Ok(());
            }
            _ = ticker.tick() => {}
        }
        let mut heartbeat_provider_ids = root_provider_ids.clone();
        if let Ok(neighbors) = current_gossip_neighbors(gossip, root_namespace).await {
            for id in neighbors {
                if !heartbeat_provider_ids.contains(&id) {
                    heartbeat_provider_ids.push(id);
                }
            }
        }
        if presence_doc.is_none() {
            if let Some(doc) = open_presence_document(store, endpoint, docs, &root_doc, &heartbeat_provider_ids).await {
                println!("presence: heartbeats go to presence document {}, named by the root", doc.id());
                if let Err(error) = doc
                    .start_sync(merged_peer_addrs(root_ticket_nodes, presence_peers, self_id))
                    .await
                {
                    eprintln!("presence document sync failed to start: {error:?}");
                }
                presence_doc = Some(doc);
            }
        }
        if let Some(doc) = &presence_doc {
            if let Ok(neighbors) = current_gossip_neighbors(gossip, doc.id()).await {
                for id in neighbors {
                    if !heartbeat_provider_ids.contains(&id) {
                        heartbeat_provider_ids.push(id);
                    }
                }
            }
        }
        // A heartbeat that can't be written (a read-only root that names no
        // presence document) is reported, once per distinct error, and the
        // rest of the tick still runs: reading others' presence, the
        // neighbor check and the self-restart mustn't depend on it.
        let entry = PresenceEntry {
            last_seen_ms: unix_now_ms(),
        };
        let heartbeat_doc = presence_doc.as_ref().unwrap_or(&root_doc);
        match heartbeat_doc
            .set_bytes(
                author,
                format!("{PRESENCE_KEY_PREFIX}{self_id}"),
                serde_json::to_vec(&entry).context("encoding presence entry")?,
            )
            .await
        {
            Ok(_) => last_heartbeat_error = None,
            Err(error) => {
                let text = format!("{error:#}");
                if last_heartbeat_error.as_deref() != Some(text.as_str()) {
                    eprintln!("presence heartbeat not written to {}: {text}", heartbeat_doc.id());
                }
                last_heartbeat_error = Some(text);
            }
        }
        // Others' heartbeats: the presence document's, and the root's own
        // (older chassis, or a root that names no presence document). The
        // provider list above merges the documents' current gossip
        // neighbors with the root ticket's chassis: presence can't lean on
        // provider_ids_for_namespace's presence-augmentation the way every
        // other on-demand fetch does (that would be circular), so without
        // this a peer only reachable this way could never surface as a
        // candidate at all (confirmed live 2026-09-11 against `crosstest`'s
        // stuck message).
        if let Some(doc) = &presence_doc {
            if let Err(error) =
                merge_presence_entries(store, endpoint, doc, &heartbeat_provider_ids, self_id, presence_peers).await
            {
                eprintln!("presence: reading the presence document failed: {error:#}");
            }
        }
        merge_presence_entries(store, endpoint, &root_doc, &heartbeat_provider_ids, self_id, presence_peers).await?;

        retry_suppressed_candidates(endpoint, presence_peers).await;

        let tick_peer_addrs = merged_peer_addrs(root_ticket_nodes, presence_peers, self_id);
        let expects_peers = tick_peer_addrs.iter().any(|addr| addr.id != self_id);
        if !expects_peers {
            continue;
        }
        // No per-tick `start_sync` nudge here on purpose (removed
        // 2026-09-04, having previously only fired on zero-neighbor ticks -
        // see git history for that intermediate version). `handle_join` in
        // proto/hyparview.rs sends `Message::Join` unconditionally, with no
        // backoff, every time it's called - even gated to "only when
        // empty," that was still a redial once a minute, forever, toward a
        // peer that's actually asleep or offline (confirmed via nobody.
        // news's logs during a 2026-09-02 lid-closed window). HyParView's
        // own repair (`refill_active_from_passive`) already reconnects
        // through whichever *other* peers are still alive whenever one
        // drops, with no help needed here. The only redial this namespace
        // gets between task starts is the escalation branch below - forcing
        // a full leave-and-reimport (which is itself a task restart in all
        // but name) after sustained isolation, preserving the safety net
        // the 2026-09-01 zero-neighbors incident needed without generating
        // traffic on every single empty tick along the way.
        // Escalation (forced leave+reimport+restart after sustained
        // isolation) was disabled fleet-wide 2026-09-04 for a sleep-traffic
        // experiment (proving zero network traffic across a real sleep) and
        // re-enabled
        // here alone on 2026-09-13, after the root document sat at zero
        // gossip neighbors on both nobody.news (never sleeps - no lid, no
        // IDLE_SYNC_TIMEOUT configured) and 4939 simultaneously, silently
        // diverging two independent `apps/chat` description edits for over
        // an hour. This is the *only* reactivation path the root topic has
        // at all (see the doc comment on this function) - unlike every other
        // namespace, nothing ever browses `/documents/<root-namespace>/...`
        // to trigger `ensure_namespace_syncing`'s request-driven recovery.
        // Safe to re-enable without reopening the sleep-traffic question:
        // this whole function is itself paused/resumed alongside every other
        // namespace during real sleep (`pause_presence`/`spawn_presence` in
        // the sleep-aware guard), so this tick - and any escalation it
        // triggers - simply doesn't run while genuinely asleep. It only
        // fires while presence is actively ticking but the root topic has
        // independently gone stale, exactly the nobody.news case. The
        // fleet-wide per-namespace version of this same escalation (in
        // `run_provider_live_sync_once`, covering chat/tss/topics) stays
        // disabled - that one really did generate redial traffic during
        // sleep and is what the 2026-09-04/05 experiment was about; this
        // root-only version ticks at most once per `PRESENCE_HEARTBEAT_INTERVAL`
        // regardless of how many namespaces exist, so it was never the cost
        // that experiment was measuring.
        match current_gossip_neighbors(gossip, root_namespace).await {
            Ok(neighbors) if neighbors.is_empty() => {
                empty_neighbor_ticks += 1;
                eprintln!(
                    "presence found zero gossip neighbors for root document {root_namespace} ({empty_neighbor_ticks} consecutive tick(s))"
                );
                note_root_neighbor_count(0);
                if let Some(reason) = self_restart_reason(endpoint) {
                    request_self_restart(reason).await;
                    return Ok(());
                }
                if empty_neighbor_ticks >= 2 {
                    eprintln!(
                        "root document {root_namespace} gossip actor diagnostics: {:?}",
                        gossip.diagnostic_counters()
                    );
                    eprintln!(
                        "root document {root_namespace} has had zero gossip neighbors for {empty_neighbor_ticks} consecutive ticks - forcing leave and reimport"
                    );
                    note_forced_root_reactivation();
                    if let Err(error) = root_doc.leave().await {
                        eprintln!(
                            "root document leave failed during forced reactivation: {error:?}"
                        );
                    }
                    // With a ticket: reimport fresh, same as always. Without
                    // one (this process only knows the root document by a
                    // persisted namespace id - see `join_root_document`),
                    // there's no ticket to reimport, but none is needed
                    // either: the document is already local from a past
                    // import, so reopening it by id recovers the same
                    // durable capability a reimport would have.
                    let fresh_doc = match root_ticket_text {
                        Some(text) => {
                            let fresh_ticket = DocTicket::from_str(text)
                                .context("reparsing root ticket for forced reactivation")?;
                            docs.import(fresh_ticket)
                                .await
                                .context("reimporting root document for forced reactivation")?
                        }
                        None => docs
                            .open(root_namespace)
                            .await
                            .context("reopening root document for forced reactivation")?
                            .context("root document unexpectedly not local during forced reactivation")?,
                    };
                    fresh_doc
                        .start_sync(tick_peer_addrs)
                        .await
                        .context("restarting root document sync after forced reactivation")?;
                    if let Some(doc) = presence_doc.take() {
                        if let Err(error) = doc.leave().await {
                            eprintln!("presence document leave failed during forced reactivation: {error:?}");
                        }
                    }
                    anyhow::bail!(
                        "root document {root_namespace} forced reactivation after {empty_neighbor_ticks} consecutive empty-neighbor ticks"
                    );
                }
            }
            Ok(neighbors) => {
                empty_neighbor_ticks = 0;
                note_root_neighbor_count(neighbors.len());
            }
            Err(error) => {
                eprintln!("presence neighbor check failed for root document: {error:?}");
            }
        }
    }
}

/// The network view page, at `/documents/<root>/network.html`.
pub(crate) const NETWORK_PAGE: &str = include_str!("pages/network.html");

/// How long `GET /documents/<root>/network?probe=1` waits on each chassis's
/// connection attempt. All are tried at once, so this bounds the request.
const NETWORK_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Serialize)]
struct NetworkChassis {
    endpoint_id: String,
    /// This chassis itself.
    #[serde(rename = "self")]
    is_self: bool,
    /// The chassis's own last heartbeat time (ms since the epoch).
    last_seen_ms: u64,
    /// A current gossip neighbor on the root or the presence document.
    neighbor: bool,
    /// With `probe=1` only: whether it accepted a connection just now.
    #[serde(skip_serializing_if = "Option::is_none")]
    answering: Option<bool>,
}

#[derive(Serialize)]
struct NetworkResponse {
    namespace: String,
    endpoint_id: String,
    chassis: Vec<NetworkChassis>,
}

/// Every `presence/<id>` heartbeat in `doc`, newest per id, merged into
/// `seen`. Reads only what's local. The heartbeat's own `last_seen_ms` when
/// its content is here, otherwise the entry's write time (the same moment,
/// by the writer's clock).
async fn collect_presence_heartbeats(store: &FsStore, doc: &iroh_docs::api::Doc, seen: &mut HashMap<EndpointId, u64>) {
    let Ok(entries) = doc
        .get_many(Query::single_latest_per_key().key_prefix(PRESENCE_KEY_PREFIX))
        .await
    else {
        return;
    };
    tokio::pin!(entries);
    while let Some(Ok(entry)) = entries.next().await {
        let Some(id) = entry
            .key()
            .strip_prefix(PRESENCE_KEY_PREFIX.as_bytes())
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|text| EndpointId::from_str(text).ok())
        else {
            continue;
        };
        let last_seen_ms = match store.get_bytes(entry.content_hash()).await {
            Ok(bytes) => serde_json::from_slice::<PresenceEntry>(&bytes)
                .map(|parsed| parsed.last_seen_ms)
                .unwrap_or(entry.timestamp() / 1000),
            Err(_) => entry.timestamp() / 1000,
        };
        let known = seen.entry(id).or_insert(last_seen_ms);
        *known = (*known).max(last_seen_ms);
    }
}

/// `GET /documents/<root>/network[?probe=1]`: every chassis in this
/// chassis's root network, from the `presence/` heartbeats in the root and
/// in the presence document it names. Only for a chassis that can write the
/// root (the publishers'); the caller checks the origin. Returns the HTTP
/// status, content type and body.
pub(crate) async fn handle_network_request(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    root_namespace: Option<iroh_docs::NamespaceId>,
    route_namespace: &str,
    probe: bool,
) -> (&'static str, &'static str, Vec<u8>) {
    let text = |status, message: String| (status, "text/plain; charset=utf-8", format!("{message}\n").into_bytes());
    let Some(root) = root_namespace else {
        return text("404 Not Found", "this chassis hasn't joined a root document".to_string());
    };
    if route_namespace != root.to_string() {
        return text("404 Not Found", format!("{route_namespace} isn't this chassis's root document ({root})"));
    }
    let root_doc = match docs.open(root).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return text("500 Internal Server Error", format!("root document {root} isn't here")),
        Err(error) => return text("500 Internal Server Error", format!("opening the root document: {error:#}")),
    };
    // Exporting the write secret is the only way iroh-docs tells whether
    // this chassis holds it. Its start_sync side effect is a no-op: the
    // root always syncs.
    if root_doc.share(ShareMode::Write, AddrInfoOptions::Id).await.is_err() {
        return text(
            "403 Forbidden",
            "the network view needs write access to the root document; this chassis can only read it".to_string(),
        );
    }

    let mut seen: HashMap<EndpointId, u64> = HashMap::new();
    collect_presence_heartbeats(store, &root_doc, &mut seen).await;
    let mut gossip_namespaces = vec![root];
    if let Ok(Some(entry)) = root_doc
        .get_one(Query::single_latest_per_key().key_exact(PRESENCE_TICKET_KEY))
        .await
    {
        if let Some(ticket) = match store.get_bytes(entry.content_hash()).await {
            Ok(bytes) => parse_presence_ticket(&bytes),
            Err(_) => None,
        } {
            let presence_namespace = ticket.capability.id();
            if let Ok(Some(presence_doc)) = docs.open(presence_namespace).await {
                collect_presence_heartbeats(store, &presence_doc, &mut seen).await;
                gossip_namespaces.push(presence_namespace);
            }
        }
    }

    let mut neighbors: HashSet<EndpointId> = HashSet::new();
    for namespace in gossip_namespaces {
        if let Ok(ids) = current_gossip_neighbors(gossip, namespace).await {
            neighbors.extend(ids);
        }
    }

    let self_id = endpoint.id();
    let mut answering: HashMap<EndpointId, bool> = HashMap::new();
    if probe {
        let mut dials = JoinSet::new();
        for &id in seen.keys().filter(|&&id| id != self_id) {
            let endpoint = endpoint.clone();
            dials.spawn(async move {
                let reached = matches!(
                    timeout(NETWORK_PROBE_TIMEOUT, endpoint.connect(EndpointAddr::new(id), DOCS_ALPN)).await,
                    Ok(Ok(_))
                );
                (id, reached)
            });
        }
        while let Some(Ok((id, reached))) = dials.join_next().await {
            answering.insert(id, reached);
        }
        answering.insert(self_id, true);
    }

    let mut chassis: Vec<NetworkChassis> = seen
        .into_iter()
        .map(|(id, last_seen_ms)| NetworkChassis {
            endpoint_id: id.to_string(),
            is_self: id == self_id,
            last_seen_ms,
            neighbor: neighbors.contains(&id),
            answering: probe.then(|| answering.get(&id).copied().unwrap_or(false)),
        })
        .collect();
    // This chassis first, then those answering, then by latest heartbeat.
    chassis.sort_by(|a, b| {
        b.is_self
            .cmp(&a.is_self)
            .then(b.answering.unwrap_or(false).cmp(&a.answering.unwrap_or(false)))
            .then(b.last_seen_ms.cmp(&a.last_seen_ms))
    });
    match serde_json::to_vec_pretty(&NetworkResponse {
        namespace: root.to_string(),
        endpoint_id: self_id.to_string(),
        chassis,
    }) {
        Ok(body) => ("200 OK", "application/json", body),
        Err(error) => text("500 Internal Server Error", format!("encoding network response: {error:#}")),
    }
}
