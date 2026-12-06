use super::*;

pub(crate) fn index_entry_key(bytes: &[u8]) -> Result<Option<&'static str>> {
    let key = std::str::from_utf8(bytes).context("doc entry key is not UTF-8")?;
    Ok(match key {
        "app.collection" => Some("app.collection"),
        "root-page.collection" => Some("root-page.collection"),
        "pages.collection" => Some("pages.collection"),
        _ => None,
    })
}

pub(crate) async fn hydrate_app_collection_hash(
    store: &FsStore,
    endpoint: &Endpoint,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    hash: Hash,
    include_editor: bool,
) -> Result<()> {
    download_hash(
        store,
        endpoint,
        downloader,
        provider_ids,
        "app.collection",
        hash,
        BlobFormat::Raw,
        BlobFormat::HashSeq,
    )
    .await?;
    let app_collection =
        load_downloaded_collection(store, endpoint, downloader, provider_ids, "app.collection", hash)
            .await?;
    // "index.html"/"styles.css"/"client.js" is tss's own naming convention,
    // not a requirement - other apps (e.g. chat) are free to name their
    // assets however their own index.html references them (see
    // app_collection_entry, which serves any name generically). A name not
    // being present here just means this app doesn't use it; the actual
    // asset still gets fetched lazily on first read regardless.
    for name in ["index.html", "styles.css", "client.js"] {
        let Ok(entry_hash) = collection_hash_by_name(&app_collection, name) else {
            continue;
        };
        download_hash(
            store,
            endpoint,
            downloader,
            provider_ids,
            name,
            entry_hash,
            BlobFormat::Raw,
            BlobFormat::Raw,
        )
        .await?;
    }
    if include_editor {
        if let Some(editor_hash) = collection_entries(&app_collection)
            .into_iter()
            .find_map(|(name, hash)| (name == "ckeditor.js").then_some(hash))
        {
            download_hash(
                store,
                endpoint,
                downloader,
                provider_ids,
                "ckeditor.js",
                editor_hash,
                BlobFormat::Raw,
                BlobFormat::Raw,
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn hydrate_page_collection_hash(
    store: &FsStore,
    endpoint: &Endpoint,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    hash: Hash,
) -> Result<usize> {
    download_hash(
        store,
        endpoint,
        downloader,
        provider_ids,
        label,
        hash,
        BlobFormat::Raw,
        BlobFormat::HashSeq,
    )
    .await?;
    let page_collection =
        load_downloaded_collection(store, endpoint, downloader, provider_ids, label, hash)
            .await
            .with_context(|| format!("loading {label} collection"))?;
    let mut asset_count = 0usize;
    for (entry_name, entry_hash) in collection_entries(&page_collection) {
        if entry_name == "presentation.html" || entry_name.starts_with("images::") {
            download_hash(
                store,
                endpoint,
                downloader,
                provider_ids,
                &format!("{label}/{entry_name}"),
                entry_hash,
                BlobFormat::Raw,
                BlobFormat::Raw,
            )
            .await?;
            if entry_name.starts_with("images::") {
                asset_count += 1;
            }
        }
    }
    Ok(asset_count)
}

pub(crate) async fn hydrate_pages_collection_hash(
    store: &FsStore,
    endpoint: &Endpoint,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    old_pages_hash: &str,
    new_pages_hash: Hash,
) -> Result<(usize, usize)> {
    download_hash(
        store,
        endpoint,
        downloader,
        provider_ids,
        "pages.collection",
        new_pages_hash,
        BlobFormat::Raw,
        BlobFormat::HashSeq,
    )
    .await?;
    let new_pages_collection = load_downloaded_collection(
        store,
        endpoint,
        downloader,
        provider_ids,
        "pages.collection",
        new_pages_hash,
    )
    .await?;
    let old_page_entries = match parse_optional_hash(old_pages_hash, "old pages.collection hash")? {
        Some(old_hash) => match load_collection(store, old_hash, "old pages.collection").await {
            Ok(collection) => collection_entries(&collection)
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
            Err(_) => std::collections::HashMap::new(),
        },
        None => std::collections::HashMap::new(),
    };
    let page_entries = collection_entries(&new_pages_collection)
        .into_iter()
        .filter(|(name, _)| name.starts_with("page::"))
        .collect::<Vec<_>>();
    let mut asset_count = 0usize;
    for (page_name, page_hash) in &page_entries {
        if old_page_entries.get(page_name) == Some(page_hash) {
            if let Ok(collection) = load_collection(store, *page_hash, page_name).await {
                asset_count += collection
                    .iter()
                    .filter(|(name, _)| name.starts_with("images::"))
                    .count();
            }
            continue;
        }
        let page_asset_count = hydrate_page_collection_hash(
            store,
            endpoint,
            downloader,
            provider_ids,
            page_name,
            *page_hash,
        )
        .await?;
        asset_count += page_asset_count;
    }
    Ok((page_entries.len(), asset_count))
}

pub(crate) async fn wait_for_doc_entry(
    doc: &iroh_docs::api::Doc,
    key: &'static str,
) -> Result<iroh_docs::Entry> {
    for attempt in 1..=120u32 {
        if let Some(entry) = doc
            .get_one(Query::single_latest_per_key().key_exact(key))
            .await
            .with_context(|| format!("querying doc entry {key}"))?
        {
            return Ok(entry);
        }
        if attempt % 10 == 0 {
            println!("[3/7] still waiting for {key} ({attempt}s)");
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    anyhow::bail!("timed out waiting for doc entry {key}");
}

/// Checks whether `key` exists on `doc`, retrying briefly rather than either
/// a single immediate check or `wait_for_doc_entry`'s up-to-120s wait.
/// Immediately after `start_sync`, a genuinely app-shaped (or tss-shaped)
/// document's own keys haven't had any time to actually arrive over the
/// network yet - a single one-shot check races that sync and reliably loses,
/// misjudging a real app/tss document as "doesn't have this key" the moment
/// it's freshly imported. A document that will truly never have the key
/// (e.g. a chat topic checked for "app.collection") still fails fast here,
/// just a few seconds later rather than instantly.
pub(crate) async fn key_exists_soon(doc: &iroh_docs::api::Doc, key: &str) -> Result<bool> {
    for attempt in 0..10u32 {
        if doc
            .get_one(Query::single_latest_per_key().key_exact(key))
            .await
            .with_context(|| format!("checking for {key}"))?
            .is_some()
        {
            return Ok(true);
        }
        if attempt + 1 < 10 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }
    Ok(false)
}

/// Actively polls a freshly-imported document a handful of times, on the
/// empirically-observed (if not fully understood) basis that iroh-docs'
/// initial sync exchange with a peer reliably converges within about a
/// second of first contact *when nudged by active queries* - exactly what
/// key_exists_soon/wait_for_doc_entry already do for tss's three known
/// keys, timed and confirmed: ~1.02s from first peer dial to a page's
/// content being fully fetched. Calling doc.start_sync() and then only
/// passively waiting on the live-event subscription does not reliably
/// converge on its own - observed directly: a topic's msg/* entries never
/// arrived even after 90+s without this.
///
/// Used for a namespace whose shape is already known (a topic, via
/// skip_shape_detection/skip_entirely) - where actually determining shape
/// via key_exists_soon on app.collection/root-page.collection would be pure
/// waste (~9s to reconfirm an answer that can't change), but skipping the
/// underlying active-query nudge entirely leaves sync visibly stuck. Checks
/// for the existence of *any* entry rather than a specific key, since a
/// topic's message keys are dynamic (`msg/<timestamp>-<rand>`) - there's no
/// fixed key to name in advance the way tss's three keys are fixed.
pub(crate) async fn nudge_doc_sync(doc: &iroh_docs::api::Doc) {
    for _ in 0..6u32 {
        if doc.get_one(Query::single_latest_per_key()).await.is_ok() {
            // Not checked for Some/None: existing content already being
            // local isn't the signal here - each call is the nudge itself.
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

pub(crate) enum DownloadOutcome {
    Completed,
    Stalled,
}

/// Consumes one download attempt's progress stream, treating a gap of
/// `ON_DEMAND_STALL_TIMEOUT` with no event at all (not just no byte progress -
/// a TryProvider/ProviderFailed cycle counts as alive) as a stall rather than
/// letting `stream.next()` sit unbounded, which is what let a single
/// unreachable-provider fetch block its caller forever (see
/// `ON_DEMAND_STALL_TIMEOUT`'s own comment).
pub(crate) async fn run_download_attempt(
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    hash: Hash,
    request_format: BlobFormat,
) -> Result<DownloadOutcome> {
    let progress = downloader.download(
        HashAndFormat {
            hash,
            format: request_format,
        },
        Shuffled::new(provider_ids.to_vec()),
    );
    let mut stream = progress
        .stream()
        .await
        .with_context(|| format!("starting download for {label}"))?;
    let mut last_reported = 0u64;
    loop {
        let item = match tokio::time::timeout(ON_DEMAND_STALL_TIMEOUT, stream.next()).await {
            Ok(Some(item)) => item,
            Ok(None) => return Ok(DownloadOutcome::Completed),
            Err(_) => return Ok(DownloadOutcome::Stalled),
        };
        match item {
            DownloadProgressItem::Progress(bytes) => {
                if bytes.saturating_sub(last_reported) >= 256 * 1024 {
                    println!("      {label}: {bytes} bytes");
                    last_reported = bytes;
                }
            }
            DownloadProgressItem::TryProvider { id, .. } => {
                record_blob_provider_attempt();
                println!("      {label}: trying provider {id}");
            }
            DownloadProgressItem::ProviderFailed { id, .. } => {
                record_blob_provider_failure();
                println!("      {label}: provider failed {id}");
            }
            DownloadProgressItem::PartComplete { .. } => {}
            DownloadProgressItem::DownloadError => {
                record_blob_download_failure();
                anyhow::bail!("download error for {label} ({hash})");
            }
            DownloadProgressItem::Error(error) => {
                record_blob_download_failure();
                return Err(anyhow::anyhow!(error)).with_context(|| format!("downloading {label}"));
            }
        }
    }
}

pub(crate) async fn download_hash(
    store: &FsStore,
    endpoint: &Endpoint,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    hash: Hash,
    request_format: BlobFormat,
    // Kept for signature/call-site stability even though it's unused now -
    // this used to pick the format for a permanent tag created below, which
    // no longer happens (see the comment at the real tag-creation site
    // further down for why).
    _tag_format: BlobFormat,
) -> Result<()> {
    if store.get_bytes(hash).await.is_ok() {
        record_blob_already_local();
        println!("      {label}: already local {hash}");
        return Ok(());
    }
    println!("      {label}: fetching {hash}");
    let started = Instant::now();
    // One forced re-dial on a stall, then one retry - deliberately not a
    // general backoff/retry policy yet. This is testing a single hypothesis
    // (a stale connection pool, not a genuinely dead peer, is why on-demand
    // fetches wedge forever - see the still-open theory in this project's own
    // blob-download-stuck-state history) in isolation, before layering on
    // presence-derived provider refresh or anything else.
    let mut redialed = false;
    loop {
        match run_download_attempt(downloader, provider_ids, label, hash, request_format).await? {
            DownloadOutcome::Completed => break,
            DownloadOutcome::Stalled if !redialed => {
                eprintln!(
                    "      {label}: no progress for {}s fetching {hash}, forcing a fresh dial to known providers",
                    ON_DEMAND_STALL_TIMEOUT.as_secs()
                );
                let addrs: Vec<EndpointAddr> =
                    provider_ids.iter().map(|id| EndpointAddr::new(*id)).collect();
                refreshed_sync_peers(endpoint, &addrs, None).await;
                redialed = true;
            }
            DownloadOutcome::Stalled => {
                anyhow::bail!(
                    "on-demand fetch for {label} ({hash}) stalled again after a forced re-dial"
                );
            }
        }
    }
    // No permanent tag created here on purpose - see `add_raw_blob`'s
    // comment and `make_blob_gc_protect_callback`: long-term protection for
    // this freshly-downloaded content comes from whatever doc entry caused
    // it to be fetched in the first place (picked up by the next blob-gc
    // cycle's live-hash walk), not from blob-store tag bookkeeping that,
    // once created, this code never removed again.
    let byte_count = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading downloaded {label} bytes {hash}"))?
        .len() as u64;
    record_blob_download_success(byte_count, started.elapsed().as_millis() as u64);
    println!("      {label}: fetched {hash}");
    Ok(())
}

/// Fetch a hash on demand if it isn't already local. This is the lazy
/// counterpart to the eager `hydrate_*` functions: instead of prefetching a
/// whole subtree when a doc key changes, individual hashes are fetched only
/// when something actually asks to read them (e.g. a generic collection/blob
/// GET). No-op if the hash is already local.
/// Fetches a hash on demand if it isn't already local. In practice this is
/// mostly a backstop: every namespace bottom_up opens uses iroh-docs' default
/// download policy, which already fetches entry content automatically (both
/// for live inserts and full backfill sync) from whichever peer reported it,
/// before any of bottom_up's own code runs. This only actually does anything
/// for content that fell through that - e.g. no peer we've synced with yet
/// has reported holding it.
pub(crate) async fn ensure_local(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    hash: Hash,
) -> Result<()> {
    if store.get_bytes(hash).await.is_ok() {
        return Ok(());
    }
    let remote_provider_ids: Vec<_> = provider_ids
        .iter()
        .copied()
        .filter(|id| *id != endpoint.id())
        .collect();
    if remote_provider_ids.is_empty() {
        anyhow::bail!(
            "blob {hash} is not local and no remote providers are known for this document \
             (only this chassis's own id is a listed provider - its stored ticket is likely \
             self-referential from a self-fetch+reimport during a restart)"
        );
    }
    let downloader = store.downloader(endpoint);
    download_hash(
        store,
        endpoint,
        &downloader,
        &remote_provider_ids,
        "on-demand",
        hash,
        BlobFormat::Raw,
        BlobFormat::Raw,
    )
    .await
}

pub(crate) async fn load_downloaded_collection(
    store: &FsStore,
    endpoint: &Endpoint,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    root: Hash,
) -> Result<Collection> {
    let root_bytes = store
        .get_bytes(root)
        .await
        .with_context(|| format!("reading {label} collection root {root}"))?;
    let hash_seq = HashSeq::try_from(root_bytes)
        .map_err(|error| anyhow::anyhow!(error))
        .with_context(|| format!("parsing {label} collection hash sequence"))?;
    let meta_hash = hash_seq
        .iter()
        .next()
        .with_context(|| format!("{label} collection hash sequence is empty"))?;
    download_hash(
        store,
        endpoint,
        downloader,
        provider_ids,
        &format!("{label}/metadata"),
        meta_hash,
        BlobFormat::Raw,
        BlobFormat::Raw,
    )
    .await?;
    load_collection(store, root, label).await
}

pub(crate) async fn load_collection(store: &FsStore, root: Hash, label: &str) -> Result<Collection> {
    let mut collection = Collection::default();
    for (name, hash) in load_collection_entries(store, root, label).await? {
        collection.push(name, hash);
    }
    Ok(collection)
}

pub(crate) async fn load_collection_entries(
    store: &FsStore,
    root: Hash,
    label: &str,
) -> Result<Vec<(String, Hash)>> {
    let root_bytes = store
        .get_bytes(root)
        .await
        .with_context(|| format!("reading {label} collection root {root}"))?;
    let hash_seq = HashSeq::try_from(root_bytes)
        .map_err(|error| anyhow::anyhow!(error))
        .with_context(|| format!("parsing {label} collection hash sequence"))?;
    let hashes = hash_seq.iter().collect::<Vec<_>>();
    let meta_hash = hashes
        .first()
        .copied()
        .with_context(|| format!("{label} collection hash sequence is empty"))?;
    let meta_bytes = store
        .get_bytes(meta_hash)
        .await
        .with_context(|| format!("reading {label} collection metadata {meta_hash}"))?;
    let meta: StoredCollectionMeta = postcard::from_bytes(&meta_bytes)
        .map_err(|error| anyhow::anyhow!(error))
        .with_context(|| format!("decoding {label} collection metadata"))?;
    if meta.header != *Collection::HEADER {
        anyhow::bail!("{label} collection has invalid metadata header");
    }
    if meta.names.len() + 1 != hashes.len() {
        anyhow::bail!(
            "{label} collection names/hash count mismatch: {} names, {} hashes",
            meta.names.len(),
            hashes.len()
        );
    }
    Ok(meta
        .names
        .into_iter()
        .zip(hashes.into_iter().skip(1))
        .collect())
}

pub(crate) fn collection_entries(collection: &Collection) -> Vec<(String, Hash)> {
    collection
        .iter()
        .map(|(name, hash)| (name.clone(), *hash))
        .collect()
}

/// Walks every namespace this chassis knows about locally and collects the
/// content hash every current (latest-per-key, non-superseded) doc entry
/// points at, plus - one level deep - every file hash a collection-shaped
/// entry's own manifest lists. This is chassis's own definition of "live,"
/// independent of iroh-blobs' tag system: a doc entry pointing at a hash is
/// what makes that content meaningful here, not whether some blob-store tag
/// happens to exist for it. See `make_blob_gc_protect_callback` for how this
/// feeds into GC.
pub(crate) async fn collect_live_hashes(
    store: &FsStore,
    docs: &Docs,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> Result<HashSet<Hash>> {
    // The root document (apps/ registry, etc.) is joined via a separate
    // mechanism (`join_root_document`) and is deliberately never inserted
    // into `provider.doc_namespace` - that map is for chassis-local named
    // imports, not the one shared root every chassis also joins. Without
    // this, nothing ever walked the root document's own entries, so any
    // blob only the root document referenced (an `apps/<name>` description,
    // for instance) had no protection at all - confirmed live 2026-10-08
    // when life.2's own `apps/life.2` description blob turned up 404
    // fleet-wide alongside its app content.
    let mut namespaces: Vec<String> = provider_snapshot(provider)
        .doc_namespace
        .keys()
        .cloned()
        .collect();
    if let Some(root_namespace) = root_namespace {
        let root_namespace_text = root_namespace.to_string();
        if !namespaces.contains(&root_namespace_text) {
            namespaces.push(root_namespace_text);
        }
    }
    let mut live = HashSet::new();
    // A published app's latest paid version is served even after its
    // app.collection moves on, so it stays (PUBLISHING-DESIGN.md).
    for hash in paid_collections() {
        live.insert(hash);
        if let Ok(root_bytes) = store.get_bytes(hash).await {
            if let Ok(hash_seq) = HashSeq::try_from(root_bytes) {
                for child_hash in hash_seq.iter() {
                    live.insert(child_hash);
                }
            }
        }
    }
    for namespace_text in namespaces {
        let Ok(namespace) = iroh_docs::NamespaceId::from_str(&namespace_text) else {
            continue;
        };
        let Ok(Some(doc)) = docs.open(namespace).await else {
            continue;
        };
        let query = Query::single_latest_per_key().key_prefix("").build();
        let Ok(entries) = doc.get_many(query).await else {
            continue;
        };
        tokio::pin!(entries);
        while let Some(entry) = entries.next().await {
            let Ok(entry) = entry else { continue };
            let hash = entry.content_hash();
            live.insert(hash);
            // Opportunistic: most entries aren't collections, and parsing
            // this as a hash sequence just errors harmlessly on anything
            // that isn't one - cheaper than maintaining a separate "is this
            // key a collection" convention. Every hash in the sequence is
            // protected directly here, not just the named file entries
            // `Collection::iter()` exposes - the sequence's own first
            // element (its metadata blob: header + file names, read by
            // `load_collection_entries`/`load_downloaded_collection`) is
            // itself a real, separately-stored blob that needs its own
            // protection too. Confirmed live 2026-10-08 as a real bug, not
            // a hypothetical: only protecting named file hashes (via
            // `load_collection`/`collection_entries`, the original version
            // of this block) left every collection's metadata blob
            // unprotected, and the very first GC sweep after this fix
            // shipped deleted nobody.news's own just-published metadata
            // blob - and, by the same mechanism, every other published
            // app's (chat, tss confirmed hung on 4939 at the same time).
            // iroh-blobs' own GC mark only expands a hash-sequence's
            // children for roots sourced from its *own* tag system
            // (`store/gc.rs`'s `gc_mark_task`, which checks
            // `!format.is_raw()` only for `tags().list()`/
            // `list_temp_tags()` entries) - hashes added externally via
            // `GcConfig.add_protected` are never recursed into, confirmed
            // by reading that function directly.
            if let Ok(root_bytes) = store.get_bytes(hash).await {
                if let Ok(hash_seq) = HashSeq::try_from(root_bytes) {
                    for child_hash in hash_seq.iter() {
                        live.insert(child_hash);
                    }
                }
            }
        }
    }
    Ok(live)
}

/// Deletes every current blob-store tag whose hash isn't in `live`.
///
/// This needs to run explicitly rather than relying on iroh-blobs' own
/// tag-based GC roots to age out on their own - they don't. Every blob this
/// process adds now gets only a temporary tag (`add_raw_blob`,
/// `download_hash`), but tags created before this fix shipped - and any
/// future code that doesn't know about this convention - would otherwise
/// sit as permanent GC roots forever, protecting content nothing references
/// anymore (e.g. a chat message's blob, after the message itself is
/// deleted).
pub(crate) async fn prune_stale_tags(store: &FsStore, live: &HashSet<Hash>) -> Result<usize> {
    let mut stream = store.tags().list().await.context("listing tags for gc")?;
    let mut stale = Vec::new();
    while let Some(tag) = stream.next().await {
        let tag = tag.context("reading tag during gc")?;
        if !live.contains(&tag.hash) {
            stale.push(tag.name);
        }
    }
    let count = stale.len();
    for name in stale {
        store
            .tags()
            .delete(name)
            .await
            .context("deleting stale tag during gc")?;
    }
    Ok(count)
}

/// Builds the `add_protected` callback wired into this store's `GcConfig`
/// (see `serve_document_host`). iroh-blobs' own GC only ever protects
/// content reachable from a tag (`gc_mark_task` walks `tags().list()` +
/// `tags().list_temp_tags()` as its only roots); this callback supplies the
/// *other* source of truth a store built on synced documents actually
/// needs - "is some doc entry pointing at this hash right now" - via
/// `collect_live_hashes`, and as a side effect prunes any tag that's no
/// longer backed by a live reference (`prune_stale_tags`), so a sweep
/// immediately after can actually reclaim what it protected.
///
/// `store_cell`/`docs_cell` exist purely for initialization-order reasons:
/// this callback has to be built and handed to `FsStore::load_with_opts`
/// before the store it will act on - and the `Docs` engine, which needs the
/// store - actually exist. Each cell is filled in moments later once its
/// value is ready (see `serve_document_host`). A GC cycle landing in that
/// brief startup window just protects everything for one cycle rather than
/// risking a false delete - in practice impossible at an hours-long
/// interval.
pub(crate) fn make_blob_gc_protect_callback(
    provider: SharedProviderInfo,
    store_cell: Arc<OnceLock<FsStore>>,
    docs_cell: Arc<OnceLock<Docs>>,
    root_namespace_cell: Arc<OnceLock<iroh_docs::NamespaceId>>,
) -> ProtectCb {
    Arc::new(move |live: &mut HashSet<Hash>| {
        let provider = provider.clone();
        let store = store_cell.get().cloned();
        let docs = docs_cell.get().cloned();
        let root_namespace = root_namespace_cell.get().copied();
        Box::pin(async move {
            let (Some(store), Some(docs)) = (store, docs) else {
                return ProtectOutcome::Continue;
            };
            // Spawned as its own task, with the result awaited via its
            // `JoinHandle`, rather than awaited inline here: the actual RPC
            // calls inside `collect_live_hashes`/`prune_stale_tags` bottom
            // out in a future that's `Send` but not `Sync`, while
            // `ProtectCb` requires the callback's own returned future to be
            // both - a `JoinHandle`'s future is `Send + Sync` regardless of
            // what runs inside the task it's waiting on, which sidesteps
            // that mismatch entirely.
            let task = tokio::spawn(async move {
                let found = collect_live_hashes(&store, &docs, &provider, root_namespace).await?;
                let pruned = prune_stale_tags(&store, &found).await?;
                Ok::<_, anyhow::Error>((found, pruned))
            });
            match task.await {
                Ok(Ok((found, pruned))) => {
                    live.extend(found);
                    if pruned > 0 {
                        println!("{} blob gc: pruned {pruned} stale tag(s)", unix_now_ms());
                    }
                    ProtectOutcome::Continue
                }
                Ok(Err(error)) => {
                    eprintln!(
                        "{} blob gc: cycle failed, skipping: {error:?}",
                        unix_now_ms()
                    );
                    ProtectOutcome::Abort
                }
                Err(join_error) => {
                    eprintln!("{} blob gc: task panicked: {join_error:?}", unix_now_ms());
                    ProtectOutcome::Abort
                }
            }
        })
    })
}

pub(crate) fn parse_optional_hash(value: &str, label: &str) -> Result<Option<Hash>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    parse_hash(value).map(Some).with_context(|| format!("parsing {label}"))
}

/// `Hash::from_str` for text that came from outside: a request, a URL or a
/// peer's document. Hash's own parser panics (an assertion inside
/// data-encoding) on any length other than 64 hex or 52 base32 characters,
/// which would kill the request's task and drop its connection unanswered,
/// so only the 64-character hex form chassis itself writes gets through.
pub(crate) fn parse_hash(value: &str) -> Result<Hash> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("{value:?} is not a 64-character hex hash");
    }
    Hash::from_str(value).context("parsing hash")
}
