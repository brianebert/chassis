use super::*;

/// Requests that the shared `administration` topic register a dedicated
/// chat-topic document (minted here) as `topics/<app_name>` in chat's own
/// document - see "Give the app-creator a way to request a topic" in the
/// chat write-ticket reform plan. This deliberately never touches chat's
/// own write ticket: `administration`'s own ticket is freely discoverable
/// (every topic's write ticket travels in its own `topics/<name>` pointer,
/// and read access to chat is universal by design), and a separate watcher
/// - running only wherever chat's real master ticket lives - performs the
/// actual chat-document write after validating the request against the
/// `apps/` registry (`handle_administration_request`, below). This
/// function only ever writes into `administration`'s own document and a
/// brand-new document it mints itself.
/// Resolves chat's own `topics/administration` pointer, joins (or
/// refreshes) local write access to it under the fixed local name
/// "administration", and returns the open document - shared by both
/// `request_chat_topic_registration` and `request_chat_topic_removal`,
/// since both need to post into the same document the same way.
pub(crate) async fn join_administration_topic(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
) -> Result<iroh_docs::api::Doc> {
    let snapshot = provider_snapshot(provider);
    let chat_namespace_str =
        resolve_document_name(&snapshot, "chat").context("'chat' is not known locally")?;
    let chat_app_info = snapshot
        .doc_namespace
        .get(&chat_namespace_str)
        .context("chat namespace missing from provider snapshot")?;
    let chat_namespace =
        iroh_docs::NamespaceId::from_str(&chat_namespace_str).context("parsing chat namespace")?;
    let chat_doc = docs
        .open(chat_namespace)
        .await?
        .context("chat document is not local")?;
    let chat_provider_ids: Vec<_> = DocTicket::from_str(&chat_app_info.read_ticket)
        .ok()
        .map(|ticket| ticket.nodes.iter().map(|node| node.id).collect())
        .unwrap_or_default();

    let admin_entry = latest_doc_entry(&chat_doc, "topics/administration")
        .await
        .context("'administration' topic is not registered in chat yet")?;
    ensure_local(store, endpoint, &chat_provider_ids, admin_entry.content_hash()).await?;
    let admin_bytes = store
        .get_bytes(admin_entry.content_hash())
        .await
        .context("reading topics/administration content")?;
    let admin_pointer: NamespaceDirectoryEntry =
        serde_json::from_slice(&admin_bytes).context("parsing administration topic pointer")?;

    // Join (or refresh) write access to `administration` under a fixed
    // local name - idempotent: re-importing the same namespace under the
    // same name updates that one ProviderInfo entry in place rather than
    // colliding with it (verified live during the 2026-10 chat rekey).
    handle_doc_request(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        &format!(
            "name=administration&ticket={}&listed=0&skip_shape_detection=1",
            percent_encode_form(&admin_pointer.ticket)
        ),
    )
    .await
    .context("joining administration topic")?;
    let admin_namespace = iroh_docs::NamespaceId::from_str(&admin_pointer.namespace)
        .context("parsing administration namespace")?;
    docs.open(admin_namespace)
        .await?
        .context("administration document is not local after import")
}

/// Mints a fresh, dedicated chat-topic document for `app_name` - the
/// fallback path in `request_chat_topic_registration` for an app with no
/// `chat.private-topic` key of its own (predates the feature, or was
/// published some other way than create-app). Same primitive chat.js's own
/// createTopic() uses, just invoked server-side. Unlisted: this is an
/// internal document, not a top-level app, and deliberately a different
/// local name than the app's own document to avoid the two colliding
/// (verified live this session that two different namespaces claiming the
/// same local name silently breaks name resolution for both).
pub(crate) async fn mint_dedicated_chat_topic(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    app_name: &str,
) -> Result<(String, String)> {
    let topic_doc_response = handle_doc_request(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        &format!("name={}&listed=0", percent_encode_form(&format!("{app_name}-chat-topic"))),
    )
    .await
    .context("minting generated app's own chat-topic document")?;
    let topic_doc: DocResponse = serde_json::from_slice(&topic_doc_response)
        .context("parsing chat-topic document response")?;
    let topic_write_ticket = topic_doc
        .write_ticket
        .context("newly minted chat-topic document has no write ticket")?;
    Ok((topic_doc.namespace, topic_write_ticket))
}

pub(crate) async fn request_chat_topic_registration(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    app_namespace: iroh_docs::NamespaceId,
    app_name: &str,
) -> Result<()> {
    let admin_doc =
        join_administration_topic(store, endpoint, docs, gossip, presence_peers, provider).await?;

    // Prefer the app's own pre-minted private chat topic (PRIVATE_CHAT_TOPIC_KEY/
    // mint_private_chat_topic, set unconditionally for every generated app at
    // create time) over minting a second, disconnected document here -
    // otherwise chat.js's own topic and the app's embedded widget's default
    // conversation end up as two unrelated conversations that happen to
    // share a name, confirmed live and confusing (see "buns": messages
    // posted through the app's own widget never appeared in chat.js's
    // "buns" topic, and vice versa, because they were genuinely different
    // documents). Reusing the same namespace makes them the same
    // conversation, with chat.js joining via an ordinary write ticket and
    // the widget joining via its own secret-only /doc path - both are just
    // different capability representations of the one real document.
    let (topic_namespace, topic_write_ticket) = match docs.open(app_namespace).await {
        Ok(Some(app_doc)) => match latest_doc_entry(&app_doc, PRIVATE_CHAT_TOPIC_KEY).await {
            Ok(entry) if entry.content_len() > 0 => {
                let pointer_bytes = store
                    .get_bytes(entry.content_hash())
                    .await
                    .context("reading chat.private-topic content")?;
                let pointer: PrivateChatTopicPointer = serde_json::from_slice(&pointer_bytes)
                    .context("parsing chat.private-topic pointer")?;
                let secret_bytes =
                    hex::decode(&pointer.secret).context("decoding private chat-topic secret")?;
                let secret_array: [u8; 32] = secret_bytes
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("private chat-topic secret must be 32 bytes"))?;
                let secret = iroh_docs::NamespaceSecret::from_bytes(&secret_array);
                let topic_doc = docs
                    .import_namespace(Capability::Write(secret))
                    .await
                    .context("importing private chat-topic document")?;
                let write_ticket = topic_doc
                    .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                    .await
                    .context("sharing private chat-topic write ticket")?
                    .to_string();
                (pointer.namespace, write_ticket)
            }
            _ => mint_dedicated_chat_topic(store, endpoint, docs, gossip, presence_peers, provider, app_name).await?,
        },
        _ => mint_dedicated_chat_topic(store, endpoint, docs, gossip, presence_peers, provider, app_name).await?,
    };

    let request = AdministrationTopicRequest {
        name: app_name.to_string(),
        namespace: topic_namespace,
        ticket: topic_write_ticket,
    };
    let request_bytes =
        serde_json::to_vec(&request).context("encoding administration topic request")?;
    let request_hash = add_raw_blob(store, Bytes::from(request_bytes), "administration request")
        .await
        .context("uploading administration topic request")?;
    let request_size = store
        .get_bytes(request_hash)
        .await
        .context("reading administration topic request blob back")?
        .len() as u64;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let request_key = format!("requests/{}", mint_create_app_session_id());
    admin_doc
        .set_hash(author, request_key.clone(), request_hash, request_size)
        .await
        .context("writing administration topic request entry")?;
    println!("create-app: requested chat topic registration for {app_name:?} via administration/{request_key}");
    Ok(())
}

/// A removal request under `administration`'s own `removals/` prefix - the
/// mirror image of `AdministrationTopicRequest`, written when an app is
/// deleted/unpublished. Deliberately just the name: the watcher re-derives
/// everything else (whether the name is actually, currently unpublished)
/// from live state at processing time rather than trusting anything this
/// struct itself claims - see `handle_administration_removal`.
#[derive(Serialize, Deserialize)]
pub(crate) struct AdministrationTopicRemoval {
    pub(crate) name: String,
}

/// Posts a removal request into `administration`'s own `removals/` prefix -
/// the write side of the mirror image of `request_chat_topic_registration`.
/// Fired from `handle_delete_app`, right after its own tombstone write
/// succeeds, same posture as the registration request's call site in
/// `handle_publish_app`: always fire after the real state change actually
/// landed, never from a path that could run before or without it.
pub(crate) async fn request_chat_topic_removal(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    app_name: &str,
) -> Result<()> {
    let admin_doc =
        join_administration_topic(store, endpoint, docs, gossip, presence_peers, provider).await?;
    let removal = AdministrationTopicRemoval {
        name: app_name.to_string(),
    };
    let removal_bytes =
        serde_json::to_vec(&removal).context("encoding administration topic removal")?;
    let removal_hash = add_raw_blob(store, Bytes::from(removal_bytes), "administration removal")
        .await
        .context("uploading administration topic removal")?;
    let removal_size = store
        .get_bytes(removal_hash)
        .await
        .context("reading administration topic removal blob back")?
        .len() as u64;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let removal_key = format!("removals/{}", mint_create_app_session_id());
    admin_doc
        .set_hash(author, removal_key.clone(), removal_hash, removal_size)
        .await
        .context("writing administration topic removal entry")?;
    println!("delete-app: requested chat topic removal for {app_name:?} via administration/{removal_key}");
    Ok(())
}

/// Best-effort, local-only check of whether `name` is currently a live
/// (non-tombstoned) entry in the root `apps/` registry - the one real guard
/// `handle_administration_request` applies against a spammed or squatted
/// request. Deliberately does NOT compare the request's own `namespace`
/// against the published app's namespace - those are two different
/// documents by design (the app's own site content vs. the dedicated
/// chat-topic document `request_chat_topic_registration` mints
/// specifically for this), so no such equality could ever hold for a
/// legitimate request. This is not full cryptographic auth (that already
/// happened once, when the app itself was published via the proof-verified
/// `/apps` flow, `verify_apps_proof`) - it just confirms the name is real,
/// proportionate to this system's existing trust model (anyone who can
/// reach these APIs can already mint topics freely by design).
pub(crate) async fn is_published_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    root_namespace: iroh_docs::NamespaceId,
    name: &str,
) -> bool {
    let Ok(Some(root_doc)) = docs.open(root_namespace).await else {
        return false;
    };
    let Ok(entry) = latest_doc_entry(&root_doc, &format!("{APPS_KEY_PREFIX}{name}")).await else {
        return false;
    };
    if entry.content_len() == 0 {
        return false; // tombstone
    }
    // apps/ entries aren't always already hydrated locally by the time this
    // runs (confirmed live: a fresh entry from another sidecar genuinely
    // wasn't local yet on first check) - widen the fetch candidates with
    // every presence-known peer, same fix as administration's own
    // self-referential ticket above, rather than failing closed on a
    // transient timing gap.
    let presence_ids: Vec<_> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    let _ = ensure_local(store, endpoint, &presence_ids, entry.content_hash()).await;
    let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
        return false;
    };
    serde_json::from_slice::<AppsDirectoryEntry>(&bytes).is_ok()
}

/// Supervised, auto-restarting watcher for the `administration` topic's
/// `requests/` prefix - the consuming half of "Give the app-creator a way
/// to request a topic." Only useful - and only spawned, see
/// `maybe_spawn_administration_watcher` - on whichever sidecar actually
/// holds chat's real write ticket; elsewhere every write here would simply
/// fail.
pub(crate) async fn supervise_administration_requests(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    admin_namespace: iroh_docs::NamespaceId,
    admin_ticket: String,
    root_namespace: iroh_docs::NamespaceId,
    chat_namespace: iroh_docs::NamespaceId,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        match run_administration_requests_watch_once(
            &store,
            &endpoint,
            &docs,
            &presence_peers,
            admin_namespace,
            &admin_ticket,
            root_namespace,
            chat_namespace,
        )
        .await
        {
            Ok(()) => eprintln!("administration requests watch ended unexpectedly"),
            Err(error) => eprintln!("administration requests watch stopped: {error:?}"),
        }
        record_live_sync_restart();
        eprintln!(
            "administration requests watch restarting in {}s",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

pub(crate) async fn run_administration_requests_watch_once(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    admin_namespace: iroh_docs::NamespaceId,
    admin_ticket: &str,
    root_namespace: iroh_docs::NamespaceId,
    chat_namespace: iroh_docs::NamespaceId,
) -> Result<()> {
    let ticket = DocTicket::from_str(admin_ticket).context("parsing administration doc ticket")?;
    // `administration`'s own ticket is self-authored by the admin sidecar
    // (it minted this document itself), so its node list is just its own
    // address - of no help fetching a request's *content*, which was
    // written by some *other* sidecar. Widen the blob-fetch candidate list
    // with every presence-known peer (this is a small, closed fleet - any
    // sidecar might hold it) rather than relying on the ticket's own,
    // self-referential list the way `ensure_local` normally would -
    // confirmed live this was necessary, not just defensive (the ticket-
    // only list genuinely failed to fetch a real cross-sidecar request).
    let provider_ids: Vec<_> = ticket
        .nodes
        .iter()
        .map(|node| node.id)
        .chain(
            presence_peers
                .read()
                .expect("presence peers lock poisoned")
                .candidates
                .keys()
                .copied(),
        )
        .collect();
    let provider_addrs = ticket.nodes.clone();
    let admin_doc = docs
        .import(ticket)
        .await
        .context("joining administration doc ticket")?;
    admin_doc
        .start_sync(refreshed_sync_peers(endpoint, &provider_addrs, Some(presence_peers)).await)
        .await
        .context("starting administration doc sync")?;
    println!(
        "administration requests watch subscribed to {admin_namespace}/requests/ and /removals/"
    );

    let chat_doc = docs
        .open(chat_namespace)
        .await?
        .context("chat document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;

    // One shared map is safe even though it holds both prefixes' entries -
    // the key bytes themselves (which embed the prefix) are what's hashed,
    // so a requests/<id> and a removals/<id> never collide.
    let mut seen: HashMap<Vec<u8>, Hash> = HashMap::new();
    let initial = admin_doc
        .get_many(Query::single_latest_per_key().key_prefix("requests/"))
        .await
        .context("listing existing administration requests")?;
    tokio::pin!(initial);
    while let Some(entry) = initial.next().await {
        let entry = entry.context("reading existing administration request")?;
        handle_administration_request(
            store,
            endpoint,
            docs,
            presence_peers,
            &provider_ids,
            root_namespace,
            &chat_doc,
            author,
            &entry,
            &mut seen,
        )
        .await;
    }
    let initial_removals = admin_doc
        .get_many(Query::single_latest_per_key().key_prefix("removals/"))
        .await
        .context("listing existing administration removals")?;
    tokio::pin!(initial_removals);
    while let Some(entry) = initial_removals.next().await {
        let entry = entry.context("reading existing administration removal")?;
        handle_administration_removal(
            store,
            endpoint,
            docs,
            presence_peers,
            &provider_ids,
            root_namespace,
            &chat_doc,
            author,
            &entry,
            &mut seen,
        )
        .await;
    }

    let mut events = admin_doc
        .subscribe()
        .await
        .context("subscribing to administration doc")?;
    loop {
        let event = events
            .next()
            .await
            .context("administration event stream ended")?
            .context("reading administration live event")?;
        let entry = match event {
            LiveEvent::InsertLocal { entry } => entry,
            LiveEvent::InsertRemote { entry, .. } => entry,
            _ => continue,
        };
        if entry.key().starts_with(b"requests/") {
            handle_administration_request(
                store,
                endpoint,
                docs,
                presence_peers,
                &provider_ids,
                root_namespace,
                &chat_doc,
                author,
                &entry,
                &mut seen,
            )
            .await;
        } else if entry.key().starts_with(b"removals/") {
            handle_administration_removal(
                store,
                endpoint,
                docs,
                presence_peers,
                &provider_ids,
                root_namespace,
                &chat_doc,
                author,
                &entry,
                &mut seen,
            )
            .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_administration_request(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider_ids: &[iroh::EndpointId],
    root_namespace: iroh_docs::NamespaceId,
    chat_doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, Hash>,
) {
    let key = entry.key().to_vec();
    let hash = entry.content_hash();
    // Keyed on (key, content hash), not just key - same reasoning as
    // handle_directory_entry: an in-place update to an already-handled key
    // should be reprocessed. Marked done only on a *definitive* outcome
    // (parsed and either registered or validly rejected) below - a
    // transient content-fetch failure must NOT mark this seen, or a real
    // request could be silently dropped forever the one time a fetch
    // briefly fails (confirmed live this was a real risk, not theoretical:
    // an early version of this function marked `seen` up front and did
    // exactly that).
    if seen.get(&key).is_some_and(|seen_hash| *seen_hash == hash) {
        return;
    }
    if entry.content_len() == 0 {
        seen.insert(key.clone(), hash);
        return; // tombstone
    }
    // The sidecar that wrote this entry may not yet be a presence candidate
    // at the exact moment its own event fires - confirmed live, a real,
    // not-hypothetical timing race (first attempt failed with "no remote
    // providers known" against a request from a sidecar this one was
    // already gossip-connected to moments later). A bounded retry, not a
    // restart, is the right fix - this entry's own `seen` state is never
    // marked on failure (see above), so without this it would otherwise
    // just sit unprocessed until something else happened to restart the
    // watcher.
    let mut fetch_result = ensure_local(store, endpoint, provider_ids, hash).await;
    for _ in 0..4 {
        if fetch_result.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        fetch_result = ensure_local(store, endpoint, provider_ids, hash).await;
    }
    if let Err(error) = fetch_result {
        eprintln!(
            "administration request {:?}: could not fetch content after retrying: {error:?}",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    let bytes = match store.get_bytes(hash).await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!(
                "administration request {:?}: could not read content: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let request: AdministrationTopicRequest = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "administration request {:?} is not a valid request: {error:?}",
                String::from_utf8_lossy(&key)
            );
            seen.insert(key.clone(), hash);
            return;
        }
    };
    if !is_published_app(store, endpoint, docs, presence_peers, root_namespace, &request.name).await {
        eprintln!(
            "administration request {:?}: {:?} is not a currently-published app - ignoring",
            String::from_utf8_lossy(&key),
            request.name
        );
        seen.insert(key.clone(), hash);
        return;
    }
    let pointer = NamespaceDirectoryEntry {
        namespace: request.namespace.clone(),
        ticket: request.ticket.clone(),
    };
    let pointer_bytes = match serde_json::to_vec(&pointer) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!(
                "administration request {:?}: encoding pointer failed: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let pointer_hash = match add_raw_blob(store, Bytes::from(pointer_bytes), "chat topic pointer").await {
        Ok(hash) => hash,
        Err(error) => {
            eprintln!(
                "administration request {:?}: uploading pointer failed: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let pointer_size = match store.get_bytes(pointer_hash).await {
        Ok(bytes) => bytes.len() as u64,
        Err(error) => {
            eprintln!(
                "administration request {:?}: reading pointer blob back failed: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let topic_key = format!("topics/{}", request.name);
    if let Err(error) = chat_doc
        .set_hash(author, topic_key.clone(), pointer_hash, pointer_size)
        .await
    {
        eprintln!(
            "administration request {:?}: writing {topic_key} into chat failed: {error:?}",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    seen.insert(key.clone(), hash);
    println!(
        "administration: registered chat topic {topic_key} for app {:?} (via {:?})",
        request.name,
        String::from_utf8_lossy(&key)
    );
}

/// Mirror of `handle_administration_request` for the `removals/` prefix -
/// tombstones `topics/<name>` in chat once `name` is genuinely no longer
/// published. Re-checks publish state at *processing* time, not request
/// time: a request that was valid when written can go stale by the time
/// it's handled (someone deletes `foo`, then a different publisher claims
/// `foo` again before this runs) - honoring a stale removal in that case
/// would tear down the new, legitimate topic instead of the one that was
/// actually meant. Same "never trust a snapshot, always re-check live
/// state" posture `is_published_app` already uses on the registration
/// side, just checking for absence instead of presence.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_administration_removal(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider_ids: &[iroh::EndpointId],
    root_namespace: iroh_docs::NamespaceId,
    chat_doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, Hash>,
) {
    let key = entry.key().to_vec();
    let hash = entry.content_hash();
    if seen.get(&key).is_some_and(|seen_hash| *seen_hash == hash) {
        return;
    }
    if entry.content_len() == 0 {
        seen.insert(key.clone(), hash);
        return; // tombstone of the removal request itself
    }
    let mut fetch_result = ensure_local(store, endpoint, provider_ids, hash).await;
    for _ in 0..4 {
        if fetch_result.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        fetch_result = ensure_local(store, endpoint, provider_ids, hash).await;
    }
    if let Err(error) = fetch_result {
        eprintln!(
            "administration removal {:?}: could not fetch content after retrying: {error:?}",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    let bytes = match store.get_bytes(hash).await {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!(
                "administration removal {:?}: could not read content: {error:?}",
                String::from_utf8_lossy(&key)
            );
            return;
        }
    };
    let removal: AdministrationTopicRemoval = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            eprintln!(
                "administration removal {:?} is not a valid removal: {error:?}",
                String::from_utf8_lossy(&key)
            );
            seen.insert(key.clone(), hash);
            return;
        }
    };
    if is_published_app(store, endpoint, docs, presence_peers, root_namespace, &removal.name).await
    {
        eprintln!(
            "administration removal {:?}: {:?} is currently published again - ignoring stale removal",
            String::from_utf8_lossy(&key),
            removal.name
        );
        seen.insert(key.clone(), hash);
        return;
    }
    let topic_key = format!("topics/{}", removal.name);
    match delete_doc_entry_as_owner(chat_doc, author, &topic_key).await {
        Ok(_) => {
            seen.insert(key.clone(), hash);
            println!(
                "administration: removed chat topic {topic_key} for app {:?} (via {:?})",
                removal.name,
                String::from_utf8_lossy(&key)
            );
        }
        Err(error) => {
            eprintln!(
                "administration removal {:?}: deleting {topic_key} from chat failed: {error:?}",
                String::from_utf8_lossy(&key)
            );
        }
    }
}

/// Spawns `supervise_administration_requests` iff this sidecar actually
/// holds chat's real write ticket locally - checked once, at startup. On
/// every other sidecar this is a harmless no-op: every write the watcher
/// would attempt requires that same write ticket, so there'd be nothing
/// useful for it to do there anyway.
pub(crate) async fn maybe_spawn_administration_watcher(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    root_namespace: iroh_docs::NamespaceId,
) {
    let snapshot = provider_snapshot(&provider);
    let Ok(chat_namespace_str) = resolve_document_name(&snapshot, "chat") else {
        return;
    };
    let Some(chat_app_info) = snapshot.doc_namespace.get(&chat_namespace_str) else {
        return;
    };
    if chat_app_info.write_ticket.is_none() {
        return;
    }
    let Ok(chat_namespace) = iroh_docs::NamespaceId::from_str(&chat_namespace_str) else {
        return;
    };
    let Ok(Some(chat_doc)) = docs.open(chat_namespace).await else {
        return;
    };
    let Ok(admin_entry) = latest_doc_entry(&chat_doc, "topics/administration").await else {
        eprintln!(
            "this sidecar holds chat's write ticket but 'administration' isn't registered yet - \
             administration-requests watcher not started"
        );
        return;
    };
    let Ok(admin_bytes) = store.get_bytes(admin_entry.content_hash()).await else {
        return;
    };
    let Ok(admin_pointer) = serde_json::from_slice::<NamespaceDirectoryEntry>(&admin_bytes) else {
        return;
    };
    let Ok(admin_namespace) = iroh_docs::NamespaceId::from_str(&admin_pointer.namespace) else {
        return;
    };
    println!("holds chat's write ticket - starting administration-requests watcher");
    tokio::spawn(supervise_administration_requests(
        store,
        endpoint,
        docs,
        presence_peers,
        admin_namespace,
        admin_pointer.ticket,
        root_namespace,
        chat_namespace,
    ));
}

// --- create-app payment: pay with USDC on Stellar or an EVM chain --------
//
// Users pay their own network fee on every chain (no sponsorship yet - see
// [[project_create_app_wallet_payments]]). The UI is entirely data-driven
// off GET /create-app/payment-options, so adding a token or network later
// is a change to the constants below only - CREATE_APP_PAGE's markup/JS
// never names a specific chain or token.
//
// Stellar: the wallet only signs (Stellar Wallets Kit's signTransaction
// does not submit) - chassis itself submits the signed XDR to Horizon.
//
// EVM (Ethereum/Polygon): MetaMask both signs and submits in one call
// (eth_sendTransaction) - there is no way to get a signed-but-unbroadcast
// raw transaction out of MetaMask's dapp-facing provider. So the browser
// gets a tx hash back immediately, and mining can take the better part of
// a minute.
//
// Both handlers below start the Tenki sandbox the moment a payment is
// *submitted* - not once it's confirmed - then independently verify the
// actual on-chain effect (destination, asset, amount) from the chain's own
// data (Horizon's decoded operation list; the EVM transaction's own
// calldata) in the background, rather than trusting the client's claim of
// having paid. If that verification doesn't pan out - the transaction
// fails, never mines, or has already been redeemed - the session just
// started is killed the same way a user-initiated stop is
// (kill_unpaid_create_app_session). This trades a small window of free
// compute (the time it takes verification to fail) for not making a
// paying user wait out Horizon/RPC latency before they can start working -
// a deliberate choice, not an oversight.
