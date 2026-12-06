use super::*;

/// Guards against double-spawning `supervise_namespace_directory` for the
/// same namespace - a self-declared `TOPICS_WATCH_KEY` marker can be
/// (re)confirmed more than once (e.g. every time an app's `apps/` registry
/// entry is republished with a new description), but the permanent watcher
/// it authorizes must only ever start once.
pub(crate) struct TopicsWatchConfig {
    pub(crate) spawned: StdMutex<HashSet<String>>,
}

pub(crate) type SharedTopicsWatchConfig = Arc<TopicsWatchConfig>;

pub(crate) fn spawn_topics_watch_once(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    topics_watch: &SharedTopicsWatchConfig,
    namespace: &str,
    read_ticket: String,
) {
    {
        let mut spawned = topics_watch
            .spawned
            .lock()
            .expect("topics watch spawned-set lock poisoned");
        if !spawned.insert(namespace.to_string()) {
            return;
        }
    }
    println!("watching {namespace}/{TOPICS_KEY_PREFIX} for topics (self-declared)");
    tokio::spawn(supervise_namespace_directory(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        presence_peers.clone(),
        provider.clone(),
        namespace.to_string(),
        read_ticket,
        TOPICS_KEY_PREFIX.to_string(),
    ));
}

#[derive(Serialize, Deserialize)]
pub(crate) struct NamespaceDirectoryEntry {
    pub(crate) namespace: String,
    pub(crate) ticket: String,
}

/// The pointer shape stored under `PRIVATE_CHAT_TOPIC_KEY` - deliberately
/// the namespace's raw write secret, not a `NamespaceDirectoryEntry`'s
/// ticket (which also bundles a list of specific chassis addresses frozen at
/// mint time). A direct-dial address goes stale quickly - this project has
/// hit that exact staleness repeatedly (`administration`'s own
/// self-referential ticket, `crosstest`/`general`'s frozen provider list -
/// see `is_published_app`'s doc comment and `candidate provider ids for
/// fetching content` above `ensure_local`). Relay-based dialing
/// (`[[project_iroh_services_relay_preset_2026-09-20]]`) already resolves a
/// live peer from its endpoint id alone with no stored address needed, so
/// `handle_doc_request`'s own `secret=` branch reconstructs sync from bare
/// presence-known ids instead - `docs.import_namespace(Capability::Write(secret))`,
/// then `start_sync(refreshed_sync_peers(&endpoint, &presence_addrs, ...))`
/// where `presence_addrs` is built fresh from `EndpointAddr::new(id)` for
/// each presence candidate (the same pattern `ensure_local`'s own
/// presence-id widening already uses) - rather than trusting an embedded
/// address that might be months old. Passing an empty address list would
/// seed nothing at all: `refreshed_sync_peers` only ever dials the
/// addresses it's given, so the presence ids have to be turned into bare
/// `EndpointAddr`s explicitly first.
#[derive(Serialize, Deserialize)]
pub(crate) struct PrivateChatTopicPointer {
    pub(crate) namespace: String,
    pub(crate) secret: String,
}

/// Mints a brand-new chat-topic document and records a
/// `{namespace, secret}` pointer to it under `PRIVATE_CHAT_TOPIC_KEY` on
/// `app_doc`, once. Every future copy of this same *imported* app (same
/// synced namespace, wherever it ends up) sees this key for free via
/// ordinary doc sync, and its own client-side code can read it back and
/// join the exact same private chat - no publish step, no chat.js, and no
/// `administration`-topic request at all. Unlike the administration
/// mechanism (which requires `is_published_app` to hold), this works
/// identically whether the app is ever published or stays merely Imported,
/// since it never touches `apps/` or chat's own document at all.
pub(crate) async fn mint_private_chat_topic(
    store: &FsStore,
    docs: &Docs,
    app_doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
) -> Result<()> {
    // Idempotent: don't orphan a previously-minted topic (and whatever
    // conversation already happened in it) by minting a second one if this
    // ever runs again for the same app document.
    if key_exists_soon(app_doc, PRIVATE_CHAT_TOPIC_KEY)
        .await
        .unwrap_or(false)
    {
        return Ok(());
    }
    let topic_doc = docs
        .create()
        .await
        .context("minting private chat-topic document")?;
    let write_ticket = topic_doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("extracting private chat-topic write capability")?;
    let Capability::Write(secret) = write_ticket.capability else {
        anyhow::bail!("newly minted document unexpectedly has no write capability");
    };
    let pointer = PrivateChatTopicPointer {
        namespace: topic_doc.id().to_string(),
        secret: hex::encode(secret.to_bytes()),
    };
    let pointer_hash = add_raw_blob(
        store,
        Bytes::from(
            serde_json::to_vec(&pointer).context("encoding private chat-topic pointer")?,
        ),
        "private chat-topic pointer",
    )
    .await?;
    set_collection_hash(store, app_doc, author, PRIVATE_CHAT_TOPIC_KEY, pointer_hash).await
}

/// An entry under the shared `administration` topic's own `requests/`
/// prefix - see "Give the app-creator a way to request a topic" in the
/// chat write-ticket reform plan. Written by any chassis that can reach
/// `administration` (every chassis, by design - see the doc comment on
/// `request_chat_topic_registration`); consumed only by whichever chassis
/// holds chat's real master ticket (`handle_administration_request`).
#[derive(Serialize, Deserialize)]
pub(crate) struct AdministrationTopicRequest {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) ticket: String,
}

/// Supervised, auto-restarting wrapper around `run_namespace_directory_watch_once`,
/// mirroring `supervise_provider_live_sync`'s backoff shape. Not wired into any
/// startup path today — this is additive infrastructure a future feature (e.g.
/// a chat/topics app) can spawn once it has a directory document and key
/// prefix to watch; it does not change default `bottom_up` behavior on its own.
pub(crate) async fn supervise_namespace_directory(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    directory_namespace: String,
    directory_ticket: String,
    key_prefix: String,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        match run_namespace_directory_watch_once(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            directory_namespace.clone(),
            directory_ticket.clone(),
            key_prefix.clone(),
        )
        .await
        {
            Ok(()) => eprintln!("namespace directory watch ended unexpectedly for {directory_namespace}/{key_prefix}"),
            Err(error) => eprintln!(
                "namespace directory watch stopped for {directory_namespace}/{key_prefix}: {error:?}"
            ),
        }
        record_live_sync_restart();
        eprintln!(
            "namespace directory watch restarting {directory_namespace}/{key_prefix} in {}s",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

/// Watches `key_prefix` on the directory document for entries whose content
/// decodes as `{namespace, ticket}` and, for each newly-seen one, imports and
/// starts a supervised live sync for that namespace (reusing
/// `spawn_provider_live_sync`, the same mechanism static `ProviderInfo`
/// entries use). This is how a document with a fixed, known namespace at
/// startup (today's model) can grow into one that discovers new namespaces
/// at runtime, driven by data instead of the `doc-index-import` CLI command.
pub(crate) async fn run_namespace_directory_watch_once(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    directory_namespace: String,
    directory_ticket: String,
    key_prefix: String,
) -> Result<()> {
    let ticket = DocTicket::from_str(&directory_ticket)
        .context("parsing namespace directory doc ticket")?;
    let provider_ids = ticket.nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    let provider_addrs = ticket.nodes.clone();
    let doc = docs
        .import(ticket)
        .await
        .context("joining namespace directory doc ticket")?;
    doc.start_sync(refreshed_sync_peers(&endpoint, &provider_addrs, Some(&presence_peers)).await)
        .await
        .context("starting namespace directory doc sync")?;
    println!("namespace directory watch subscribed to {directory_namespace}/{key_prefix}");

    // key -> (content hash, namespace), for entries we've successfully
    // processed. The hash lets an in-place update to an already-known key
    // be reprocessed instead of ignored; the namespace is what a later
    // tombstone needs to know to tear down (a tombstone's own content is
    // empty, so it can't carry that information itself).
    let mut seen: HashMap<Vec<u8>, (Hash, String)> = HashMap::new();
    let initial = doc
        .get_many(Query::single_latest_per_key().key_prefix(&key_prefix))
        .await
        .context("listing existing namespace directory entries")?;
    tokio::pin!(initial);
    while let Some(entry) = initial.next().await {
        let entry = entry.context("reading existing namespace directory entry")?;
        handle_directory_entry(
            &store,
            &endpoint,
            &presence_peers,
            &provider,
            &provider_ids,
            &key_prefix,
            &entry,
            &mut seen,
        )
        .await;
    }

    let mut events = doc
        .subscribe()
        .await
        .context("subscribing to namespace directory doc")?;
    loop {
        let event = events
            .next()
            .await
            .context("namespace directory event stream ended")?
            .context("reading namespace directory live event")?;
        let entry = match event {
            LiveEvent::InsertLocal { entry } => entry,
            LiveEvent::InsertRemote { entry, .. } => entry,
            _ => continue,
        };
        if !entry.key().starts_with(key_prefix.as_bytes()) {
            continue;
        }
        handle_directory_entry(
            &store,
            &endpoint,
            &presence_peers,
            &provider,
            &provider_ids,
            &key_prefix,
            &entry,
            &mut seen,
        )
        .await;
    }
}

/// Handles one entry under a watched directory prefix - either a new/updated
/// `{namespace, ticket}` pointer to import, or a tombstone (iroh-docs models
/// deletion as an empty entry at the same key) tearing one down.
///
/// On import, this - critically - persists into `ProviderInfo`, the same as
/// the manual `/doc` import flow does. Without this, the HTTP router's write gate
/// (which only ever consults `ProviderInfo`, not the underlying `Docs`
/// capability state) would treat every dynamically discovered namespace as
/// read-only, even when the ticket actually grants write access.
pub(crate) async fn handle_directory_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    directory_provider_ids: &[iroh::EndpointId],
    key_prefix: &str,
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, (Hash, String)>,
) {
    let key = entry.key().to_vec();
    if entry.content_len() == 0 {
        let Some((_, namespace)) = seen.remove(&key) else {
            return;
        };
        sync_registry().abort_task(&namespace);
        update_provider(provider, |p| p.doc_namespace.remove(&namespace));
        println!(
            "namespace directory: removed {namespace} ({:?})",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    let hash = entry.content_hash();
    // Keyed on (key, content hash), not just key - see the identical fix
    // and rationale in handle_apps_directory_entry.
    if seen.get(&key).is_some_and(|(seen_hash, _)| *seen_hash == hash) {
        return;
    }
    // Same fix as handle_apps_directory_entry's identical gap: widen the
    // frozen directory_provider_ids snapshot with live presence peers, so a
    // namespace whose author joined after this watcher started isn't
    // permanently unfetchable.
    let presence_ids: Vec<_> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .chain(directory_provider_ids.iter().copied())
        .collect();
    if let Err(error) = ensure_local(store, endpoint, &presence_ids, hash).await {
        eprintln!("namespace directory: could not fetch entry content {hash}: {error:?}");
        return;
    }
    let bytes = match store.get_bytes(hash).await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("namespace directory: could not read entry content {hash}: {error:?}");
            return;
        }
    };
    let discovered: NamespaceDirectoryEntry = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "namespace directory: entry {:?} is not a namespace pointer: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    seen.insert(key.clone(), (hash, discovered.namespace.clone()));
    println!(
        "namespace directory: discovered {} at {}",
        discovered.namespace, discovered.ticket
    );
    // "topic-" prefixed, not the bare directory-key suffix: this function is
    // only ever used for topics.watch today (see spawn_topics_watch_once),
    // and chat.js's own openTopic already learned the hard way that a bare
    // topic name can collide with a real published app of the same name -
    // it always re-imports under "topic-<name>" for exactly that reason.
    // This watcher used to register the bare name instead, which meant any
    // topic sharing a name with a published app made both permanently
    // unresolvable by name (resolve_document_name refuses an ambiguous
    // match) - confirmed live 2026-09-21 publishing an app named
    // "nobody.news" alongside a chat topic of the same name.
    let bare_name = String::from_utf8_lossy(&key)
        .strip_prefix(key_prefix)
        .unwrap_or(&String::from_utf8_lossy(&key))
        .to_string();
    let name = format!("topic-{bare_name}");
    let parsed_ticket = DocTicket::from_str(&discovered.ticket).ok();
    let is_write_ticket = parsed_ticket
        .as_ref()
        .map(|ticket| matches!(ticket.capability, Capability::Write(_)))
        .unwrap_or(false);
    // Seed the stored ticket with the directory's own known-reachable peers,
    // in addition to whatever chassis the topic's own ticket embeds. A ticket
    // is only as fresh as whoever originally shared it - if that peer has
    // since gone offline, its addresses are dead weight, but any peer we
    // already know serves the directory itself is a reasonable bet to also
    // have this specific topic (exactly the case where one process watches
    // topics/ and mirrors everything it finds), so it's worth trying
    // alongside the ticket's own chassis rather than only those. Stored here
    // (not just used for an immediate spawn) since navigate-triggered sync
    // means this ticket may not actually be dialed until a later local
    // request reactivates it - see `ensure_namespace_syncing`.
    let sync_ticket = match parsed_ticket {
        Some(mut ticket) => {
            let known_ids = ticket
                .nodes
                .iter()
                .map(|node| node.id)
                .collect::<HashSet<_>>();
            for &id in directory_provider_ids {
                if !known_ids.contains(&id) {
                    ticket.nodes.push(EndpointAddr::new(id));
                }
            }
            ticket.to_string()
        }
        None => discovered.ticket.clone(),
    };
    update_provider(provider, |p| {
        p.doc_namespace.insert(
            discovered.namespace.clone(),
            ProviderDocumentInfo {
                name,
                read_ticket: sync_ticket,
                write_ticket: is_write_ticket.then(|| discovered.ticket.clone()),
                listed: false,
            },
        );
    });
    // No eager spawn here - navigate-triggered sync only starts this namespace's
    // live-sync task once a local request scoped to it arrives, via
    // `ensure_namespace_syncing`. A peer syncing *through* this chassis
    // before that happens is handled by the vendor-patched `iroh-docs`
    // lazy-reactivate accept path instead (see vendor/README-patch.md).
}

/// A pointer entry under a root document's "apps/" prefix. Unlike
/// `NamespaceDirectoryEntry` (chat topics), this never carries a write
/// ticket - write access to the root document is meant to be liberal, and a
/// raw write ticket embeds the app's actual write secret, so storing one
/// here would hand write access to the named app to anyone who can merely
/// read the (potentially broadly-shared) root document. `proof` instead
/// demonstrates - via a signature only the app's own write-secret holder
/// could produce - that the publisher held write access at publish time,
/// without the secret itself ever appearing here. See `verify_apps_proof`.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct AppsDirectoryEntry {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) read_ticket: String,
    pub(crate) proof: String,
    /// Free-text, publisher-supplied, not covered by `proof` - see
    /// `apps_proof_message`. Defaults to `None` so entries published before
    /// this field existed keep deserializing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// Only in a new root's `grandfathered/` entries: where the publishers
    /// place the app at the top of the Published list (lowest first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) order: Option<i64>,
}

/// The exact bytes signed/verified for an apps/ proof - binds `name` and
/// `namespace` together, not just the namespace alone, so the signature
/// attests "the holder of this namespace's write secret specifically
/// endorsed this name for it," not merely "holds some namespace." A NUL
/// separator keeps the two fields unambiguous (names can't contain NUL;
/// namespace bytes are fixed-width anyway, but this keeps the scheme
/// obviously correct rather than relying on that).
pub(crate) fn apps_proof_message(name: &str, namespace: iroh_docs::NamespaceId) -> Vec<u8> {
    let mut message = name.as_bytes().to_vec();
    message.push(0);
    message.extend_from_slice(namespace.as_bytes());
    message
}

/// Verifies that `proof` is a valid signature, over `name` and `namespace`
/// together (see `apps_proof_message`), produced by `namespace`'s write
/// secret - proving the publisher held write access to that namespace *and*
/// specifically endorsed this name for it, without the secret itself ever
/// having been transmitted. This proves possession and endorsement, not
/// exclusive ownership of the name: two different publishers racing to
/// claim the same name is a separate, unresolved race (see HARDENING.md
/// #8) governed by iroh-docs' own last-write-wins on the `apps/<name>` key,
/// not something a valid signature can or does prevent.
pub(crate) fn verify_apps_proof(name: &str, namespace: iroh_docs::NamespaceId, proof_hex: &str) -> Result<()> {
    let bytes = hex::decode(proof_hex).context("proof is not valid hex")?;
    let signature =
        Signature::try_from(bytes.as_slice()).context("proof is not a valid signature")?;
    let key = namespace
        .into_public_key()
        .context("namespace is not a valid key")?;
    key.verify(&apps_proof_message(name, namespace), &signature)
        .context("proof does not verify")
}

/// Supervised, auto-restarting wrapper around `run_apps_directory_watch_once`,
/// mirroring `supervise_namespace_directory`'s backoff shape. Kept as a
/// separate, dedicated trio rather than a generalization of the topics one:
/// the entry shape differs (proof-verified, never write-ticket-bearing) and
/// the insert behavior differs (must preserve a locally-held write ticket
/// rather than ever setting one from a discovered entry) enough that sharing
/// one generic implementation isn't worth the abstraction cost here.
pub(crate) async fn supervise_apps_directory(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket: Option<String>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        match run_apps_directory_watch_once(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            topics_watch.clone(),
            root_namespace,
            root_ticket.clone(),
        )
        .await
        {
            Ok(()) => eprintln!("apps directory watch ended unexpectedly for {root_namespace}"),
            Err(error) => {
                eprintln!("apps directory watch stopped for {root_namespace}: {error:?}")
            }
        }
        record_live_sync_restart();
        eprintln!(
            "apps directory watch restarting {root_namespace} in {}s",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

pub(crate) async fn run_apps_directory_watch_once(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket: Option<String>,
) -> Result<()> {
    // With a ticket: parse+import as always. Without one (this chassis
    // rejoined the root document from a persisted namespace id instead -
    // see `join_root_document`), the document is already local from a
    // past import, so just reopen it by id - no ticket needed to recover
    // whatever capability that past import already durably granted.
    let (provider_ids, mut provider_addrs, doc) = match root_ticket {
        Some(root_ticket) => {
            let ticket =
                DocTicket::from_str(&root_ticket).context("parsing root document ticket")?;
            let provider_ids = ticket.nodes.iter().map(|node| node.id).collect::<Vec<_>>();
            let provider_addrs = ticket.nodes.clone();
            let doc = docs
                .import(ticket)
                .await
                .context("joining root document")?;
            (provider_ids, provider_addrs, doc)
        }
        None => {
            let doc = docs
                .open(root_namespace)
                .await
                .context("reopening root document")?
                .context("persisted root document is not locally known")?;
            (Vec::new(), Vec::new(), doc)
        }
    };
    let known_ids: HashSet<EndpointId> = provider_addrs.iter().map(|addr| addr.id).collect();
    for addr in presence_ids(&store, &docs, &doc, endpoint.id()).await {
        if !known_ids.contains(&addr.id) {
            provider_addrs.push(addr);
        }
    }
    doc.start_sync(refreshed_sync_peers(&endpoint, &provider_addrs, Some(&presence_peers)).await)
        .await
        .context("starting root document sync")?;
    println!("apps directory watch subscribed to {root_namespace}/{APPS_KEY_PREFIX}");

    let mut seen: HashMap<Vec<u8>, (Hash, String)> = HashMap::new();
    let mut failed: HashMap<Vec<u8>, FailedFetch> = HashMap::new();
    let initial = doc
        .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
        .await
        .context("listing existing apps directory entries")?;
    tokio::pin!(initial);
    while let Some(entry) = initial.next().await {
        let entry = entry.context("reading existing apps directory entry")?;
        handle_apps_directory_entry(
            &store,
            &endpoint,
            &docs,
            &presence_peers,
            &provider,
            &topics_watch,
            &provider_ids,
            &entry,
            &mut seen,
            &mut failed,
        )
        .await;
    }

    let mut events = doc
        .subscribe()
        .await
        .context("subscribing to apps directory doc")?;
    // Belt-and-suspenders against `doc.subscribe()` silently missing a live
    // event - confirmed to actually happen (2026-09-19: apps/hi.boo synced
    // into the root document's local replica on two other chassis, visible
    // to a direct get_many, but neither one's live event stream ever
    // delivered the InsertRemote for it, so ProviderInfo/the landing page
    // never saw it, on both chassis, indefinitely). Rather than one more
    // instance of the sleep/wake/gossip-neighbor class of bug already
    // tracked elsewhere, just re-run the same query this task already does
    // at startup on a short timer - cheap (a local read of a doc that's
    // already kept open and syncing), idempotent via the shared `seen` map,
    // and self-healing within one interval regardless of what actually
    // caused the miss.
    let mut rescan = tokio::time::interval(Duration::from_secs(60));
    rescan.tick().await; // first tick fires immediately; the scan just above already covers it
    loop {
        tokio::select! {
            event = events.next() => {
                let event = event
                    .context("apps directory event stream ended")?
                    .context("reading apps directory live event")?;
                let entry = match event {
                    LiveEvent::InsertLocal { entry } => entry,
                    LiveEvent::InsertRemote { entry, .. } => entry,
                    _ => continue,
                };
                if !entry.key().starts_with(APPS_KEY_PREFIX.as_bytes()) {
                    continue;
                }
                handle_apps_directory_entry(
                    &store,
                    &endpoint,
                    &docs,
                    &presence_peers,
                    &provider,
                    &topics_watch,
                    &provider_ids,
                    &entry,
                    &mut seen,
                    &mut failed,
                )
                .await;
            }
            _ = rescan.tick() => {
                let entries = match doc
                    .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
                    .await
                {
                    Ok(entries) => entries,
                    Err(error) => {
                        eprintln!("apps directory rescan: listing entries failed: {error:?}");
                        continue;
                    }
                };
                tokio::pin!(entries);
                while let Some(entry) = entries.next().await {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            eprintln!("apps directory rescan: reading entry failed: {error:?}");
                            continue;
                        }
                    };
                    handle_apps_directory_entry(
                        &store,
                        &endpoint,
                        &docs,
                        &presence_peers,
                        &provider,
                        &topics_watch,
                        &provider_ids,
                        &entry,
                        &mut seen,
                        &mut failed,
                    )
                    .await;
                }
            }
        }
    }
}

/// Backoff state for an apps/ entry whose content blob could not be
/// fetched. Without this, a permanently-unfetchable entry (its content
/// gone from every provider) would be retried on every single 60s rescan
/// tick forever: `seen` is only ever updated on a *successful* fetch (see
/// `handle_apps_directory_entry`), so a failing entry never reaches it and
/// the rescan has no other record that it already tried. Confirmed live
/// 2026-10-09: this was the retry loop behind 4949's crash and 4950's
/// elevated memory, both hammering apps/life.2's permanently-lost
/// description blob once a minute, indefinitely.
pub(crate) struct FailedFetch {
    pub(crate) hash: Hash,
    pub(crate) next_retry: Instant,
    pub(crate) backoff: Duration,
}

/// Handles one entry under the root document's "apps/" prefix - either a
/// new/updated, proof-verified `AppsDirectoryEntry` to register, or a
/// tombstone tearing one down. Entries that fail proof verification are
/// silently discarded (logged, not treated as fatal), the same tolerant
/// posture `handle_directory_entry` already takes toward malformed JSON.
pub(crate) async fn handle_apps_directory_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    topics_watch: &SharedTopicsWatchConfig,
    directory_provider_ids: &[iroh::EndpointId],
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, (Hash, String)>,
    failed: &mut HashMap<Vec<u8>, FailedFetch>,
) {
    let key = entry.key().to_vec();
    if entry.content_len() == 0 {
        failed.remove(&key);
        let Some((_, namespace)) = seen.remove(&key) else {
            return;
        };
        // Demoting to "Imported" on unpublish should only happen on the
        // chassis that actually published this app (i.e. holds write
        // access to it, checked the same way the landing page's own
        // can_write gate does) - every other chassis only ever knew about
        // this namespace because it discovered the apps/ entry, never
        // because anyone there deliberately imported it, so it should
        // disappear from that chassis's landing page entirely instead of
        // silently reappearing under Imported. Confirmed requirement
        // 2026-09-19: an app must not auto-propagate into other chassis'
        // Imported lists just by having been published at some point.
        let is_origin = provider_snapshot(provider)
            .doc_namespace
            .get(&namespace)
            .is_some_and(|doc| doc.write_ticket.is_some());
        if is_origin {
            println!(
                "apps directory: unpublished {namespace} ({:?}) - demoted to Imported (write access held)",
                String::from_utf8_lossy(&key)
            );
        } else {
            update_provider(provider, |p| {
                p.doc_namespace.remove(&namespace);
            });
            println!(
                "apps directory: unpublished {namespace} ({:?}) - removed (no write access)",
                String::from_utf8_lossy(&key)
            );
        }
        return;
    }
    let hash = entry.content_hash();
    // Keyed on (key, content hash), not just key: an in-place update to an
    // already-known app (e.g. republishing apps/tss after a namespace
    // rotation) must be reprocessed, not silently ignored forever just
    // because this key was seen once before. Bit for bit identical content
    // republished under the same key is the only thing this correctly
    // treats as a no-op.
    if seen.get(&key).is_some_and(|(seen_hash, _)| *seen_hash == hash) {
        return;
    }
    // A prior fetch of this exact (key, hash) failed and is still backing
    // off - skip this tick rather than retrying a blob that's likely
    // permanently gone. A different hash at the same key (the entry was
    // updated) always gets a fresh attempt, below.
    if let Some(entry) = failed.get(&key) {
        if entry.hash == hash && Instant::now() < entry.next_retry {
            return;
        }
    }
    // directory_provider_ids is a one-time snapshot of the root ticket's
    // chassis, captured when this watcher started - it never includes a
    // chassis that joined or started publishing later. Widen with every
    // presence-known peer at fetch time, same fix as is_published_app's
    // identical self-referential/stale-provider gap: confirmed live
    // 2026-10-03 that this was silently dropping newly published apps
    // (apps/fun) from every other chassis's Apps list forever, since the
    // publishing chassis's own id was never in the frozen snapshot.
    let presence_ids: Vec<_> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .chain(directory_provider_ids.iter().copied())
        .collect();
    if let Err(error) = ensure_local(store, endpoint, &presence_ids, hash).await {
        // Exponential backoff per (key, hash), capped at BLOB_GC_INTERVAL
        // (6h): doubles on each consecutive failure of the same entry,
        // resets to the base interval if the entry's hash changed (a
        // fresh republish deserves a fresh attempt, not a stale backoff
        // carried over from different content). Never gives up
        // permanently - the content could still reappear if a provider
        // comes back - it just stops hammering a dead fetch every minute.
        let next_backoff = match failed.get(&key) {
            Some(prev) if prev.hash == hash => (prev.backoff * 2).min(BLOB_GC_INTERVAL),
            _ => Duration::from_secs(60),
        };
        failed.insert(
            key.clone(),
            FailedFetch {
                hash,
                next_retry: Instant::now() + next_backoff,
                backoff: next_backoff,
            },
        );
        eprintln!(
            "apps directory: could not fetch entry content {hash}: {error:?} (retrying in {}s)",
            next_backoff.as_secs()
        );
        return;
    }
    failed.remove(&key);
    let bytes = match store.get_bytes(hash).await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("apps directory: could not read entry content {hash}: {error:?}");
            return;
        }
    };
    let discovered: AppsDirectoryEntry = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "apps directory: entry {:?} is not an apps pointer: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let Ok(namespace) = iroh_docs::NamespaceId::from_str(&discovered.namespace) else {
        eprintln!(
            "apps directory: entry {:?} has an invalid namespace id",
            String::from_utf8_lossy(&key)
        );
        return;
    };
    // The key is the canonical identity of the entry (it's what iroh-docs
    // actually indexes on); the signed `name` inside the value must match
    // it exactly, not just be *a* validly-signed name for this namespace -
    // otherwise a legitimately-signed entry for "foo" could be republished
    // verbatim under key apps/bar and still pass verification.
    let key_name = String::from_utf8_lossy(&key)
        .strip_prefix(APPS_KEY_PREFIX)
        .unwrap_or(&String::from_utf8_lossy(&key))
        .to_string();
    if discovered.name != key_name {
        eprintln!(
            "apps directory: entry {:?} claims name {:?}, discarding",
            String::from_utf8_lossy(&key),
            discovered.name
        );
        return;
    }
    if let Err(error) = verify_apps_proof(&key_name, namespace, &discovered.proof) {
        eprintln!(
            "apps directory: entry {:?} failed proof verification, discarding: {error:?}",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    seen.insert(key.clone(), (hash, discovered.namespace.clone()));
    println!("apps directory: discovered {} at {key:?}", discovered.namespace);
    let name = key_name;
    // Never clobber a write ticket this chassis already holds for this
    // namespace: a chassis that both publishes an app and watches apps/
    // would otherwise downgrade its own write access to read-only the
    // moment it observes its own published (necessarily write-ticket-free)
    // entry.
    update_provider(provider, |p| {
        let existing_write = p
            .doc_namespace
            .get(&discovered.namespace)
            .and_then(|d| d.write_ticket.clone());
        p.doc_namespace.insert(
            discovered.namespace.clone(),
            ProviderDocumentInfo {
                name,
                read_ticket: discovered.read_ticket.clone(),
                write_ticket: existing_write,
                listed: true,
            },
        );
    });
    // No eager spawn_provider_live_sync here - same navigate-triggered-sync
    // reasoning as `handle_directory_entry`'s discovery path: this app's own
    // content sync starts on demand via `ensure_namespace_syncing` when a
    // local request first hits it. `check_topics_watch_marker` is a
    // deliberate, bounded exception: it briefly opens/syncs this app's own
    // document (independent of any real local request) purely to check for
    // a self-declared `TOPICS_WATCH_KEY`. If absent, that sync is no
    // different from any other locally-known-but-idle document and gets
    // reclaimed by the normal idle sweep; if present, `spawn_topics_watch_once`
    // takes over and keeps this namespace permanently synced from here on -
    // the same promise `BOTTOM_UP_WATCH_TOPICS`'s hardcoded per-chassis list
    // used to make, now discovered automatically instead.
    tokio::spawn(check_topics_watch_marker(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        presence_peers.clone(),
        provider.clone(),
        topics_watch.clone(),
        discovered.namespace.clone(),
        discovered.read_ticket,
    ));
}
