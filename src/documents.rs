use super::*;

pub(crate) async fn present_from_collections(store: &FsStore, args: &[String]) -> Result<()> {
    let app_hash = Hash::from_str(
        args.first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_APP_COLLECTION_HASH),
    )
    .context("parsing app collection hash")?;
    let listen = args.get(1).map(String::as_str).unwrap_or("127.0.0.1:4939");
    verify_collection(store, app_hash, "presenter app").await?;
    // Every hash this handler can be asked to serve is already verified local
    // above, so this endpoint never needs to fetch anything over the network;
    // it exists only to satisfy route_presenter_request's signature.
    let endpoint = Endpoint::builder(presets::N0)
        .bind()
        .await
        .context("binding presenter endpoint")?;
    let listener = TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    println!("presenting app collection at http://{listen}/");
    println!("app collection hash: {app_hash}");
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(error) =
                    handle_presenter_request(store, &endpoint, app_hash, stream).await
                {
                    eprintln!("request failed: {error:?}");
                }
            }
            Err(error) => eprintln!("accept failed: {error}"),
        }
    }
    Ok(())
}

pub(crate) async fn build_app_collection(
    repo_root: &Path,
    store: &FsStore,
    ckeditor_hash: Option<&str>,
) -> Result<()> {
    let ckeditor_hash = Hash::from_str(ckeditor_hash.unwrap_or(DEFAULT_CKEDITOR_HASH))
        .context("parsing ckeditor hash")?;
    store.get_bytes(ckeditor_hash).await.context(
        "ckeditor blob is not local; pass a local ckeditor blob hash or import the app first",
    )?;

    let index_bytes = tokio::fs::read(repo_root.join("migration/tss-iroh/hierarchy_index.html"))
        .await
        .context("reading hierarchy_index.html")?;
    let styles_bytes = tokio::fs::read(repo_root.join("migration/tss-iroh/hierarchy_styles.css"))
        .await
        .context("reading hierarchy_styles.css")?;
    let client_bytes = tokio::fs::read(repo_root.join("migration/tss-iroh/collection_client.js"))
        .await
        .context("reading collection_client.js")?;

    let mut collection = Collection::default();
    let index_hash = add_raw_blob(store, Bytes::from(index_bytes), "index.html").await?;
    let styles_hash = add_raw_blob(store, Bytes::from(styles_bytes), "styles.css").await?;
    let client_hash = add_raw_blob(store, Bytes::from(client_bytes), "client.js").await?;
    collection.push("index.html".to_string(), index_hash);
    collection.push("styles.css".to_string(), styles_hash);
    collection.push("client.js".to_string(), client_hash);
    collection.push("ckeditor.js".to_string(), ckeditor_hash);
    let app_hash = store_collection_hash(store, collection, "app").await?;
    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing app collection build")?;
    println!("app collection hash: {app_hash}");
    verify_collection(store, app_hash, "app").await?;
    Ok(())
}

/// Like `build_app_collection`, but reads all four files directly from an
/// arbitrary directory instead of the hardcoded migration/tss-iroh paths
/// and a pre-known ckeditor blob hash - for building an app.collection from
/// a self-contained app repo (e.g. one that vendors its own ckeditor.js)
/// rather than bottom_up's own built-in tss-shaped presenter.
pub(crate) async fn build_app_collection_from_dir(store: &FsStore, source_dir: &Path) -> Result<()> {
    let index_bytes = tokio::fs::read(source_dir.join("index.html"))
        .await
        .context("reading index.html")?;
    let styles_bytes = tokio::fs::read(source_dir.join("styles.css"))
        .await
        .context("reading styles.css")?;
    let client_bytes = tokio::fs::read(source_dir.join("client.js"))
        .await
        .context("reading client.js")?;
    let ckeditor_bytes = tokio::fs::read(source_dir.join("ckeditor.js"))
        .await
        .context("reading ckeditor.js")?;

    let mut collection = Collection::default();
    let index_hash = add_raw_blob(store, Bytes::from(index_bytes), "index.html").await?;
    let styles_hash = add_raw_blob(store, Bytes::from(styles_bytes), "styles.css").await?;
    let client_hash = add_raw_blob(store, Bytes::from(client_bytes), "client.js").await?;
    let ckeditor_hash = add_raw_blob(store, Bytes::from(ckeditor_bytes), "ckeditor.js").await?;
    collection.push("index.html".to_string(), index_hash);
    collection.push("styles.css".to_string(), styles_hash);
    collection.push("client.js".to_string(), client_hash);
    collection.push("ckeditor.js".to_string(), ckeditor_hash);
    let app_hash = store_collection_hash(store, collection, "app").await?;
    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing app collection build")?;
    println!("app collection hash: {app_hash}");
    verify_collection(store, app_hash, "app").await?;
    Ok(())
}

/// Like `build_app_collection_from_dir`, but takes already-in-memory files
/// (pulled from a Tenki sandbox's harness via its own `/export` endpoint -
/// see `run_create_app_session_inner`) rather than reading a fixed
/// four-file set off disk, and requires only `index.html` - a generated
/// app has no `ckeditor.js` (that's tss-specific) and may not need
/// `styles.css`/`client.js` at all. Operates on the already-open `store`
/// the HTTP server holds rather than opening a second standalone
/// store/endpoint the way the CLI path does.
pub(crate) async fn build_app_collection_from_files(
    store: &FsStore,
    files: Vec<(String, Vec<u8>)>,
) -> Result<Hash> {
    if !files.iter().any(|(name, _)| name == "index.html") {
        anyhow::bail!("generated app has no index.html");
    }
    let mut collection = Collection::default();
    for (name, bytes) in files {
        let hash = add_raw_blob(store, Bytes::from(bytes), &name).await?;
        collection.push(name, hash);
    }
    store_collection_hash(store, collection, "create-app").await
}

pub(crate) async fn set_doc_index_app_collection(
    repo_root: &Path,
    store: &FsStore,
    namespace_text: &str,
    app_hash: Hash,
) -> Result<()> {
    verify_collection(store, app_hash, "app").await?;
    let bottom_up_dir = runtime_dir(repo_root);
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;

    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip)
        .await
        .context("spawning Iroh docs protocol")?;
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    set_collection_hash(store, &doc, author, "app.collection", app_hash).await?;
    println!("updated app.collection: {app_hash}");
    Ok(())
}

pub(crate) async fn set_doc_index_collection_entries(
    repo_root: &Path,
    store: &FsStore,
    namespace_text: &str,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
) -> Result<()> {
    verify_collection(store, app_hash, "app").await?;
    verify_collection(store, root_hash, "root page").await?;
    verify_collection(store, pages_hash, "pages").await?;
    let bottom_up_dir = runtime_dir(repo_root);
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;

    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip)
        .await
        .context("spawning Iroh docs protocol")?;
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    set_collection_hash(store, &doc, author, "app.collection", app_hash).await?;
    set_collection_hash(store, &doc, author, "root-page.collection", root_hash).await?;
    set_collection_hash(store, &doc, author, "pages.collection", pages_hash).await?;
    println!("updated document index entries for {namespace}");
    Ok(())
}

/// Mints a fresh root document - the shared registry `apps/<name>` entries
/// live in - and prints its read and write tickets. Uses the main blob/docs
/// store directly (not the standalone receiver path), so whoever runs this
/// already has the root document locally the moment they start their own
/// `serve_document_host` against the same DATA_DIR. Does not persist
/// anything into `ProviderInfo` or start a router - it mints, prints, and
/// exits; the document becomes reachable once a long-running host process
/// (same or different DATA_DIR, with BOTTOM_UP_ROOT_TICKET set) joins it.
pub(crate) async fn create_root_document(repo_root: &Path, store: &FsStore) -> Result<()> {
    let bottom_up_dir = runtime_dir(repo_root);
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;
    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip)
        .await
        .context("spawning Iroh docs protocol")?;
    let doc = docs.create().await.context("creating root document")?;
    doc.start_sync(Vec::new())
        .await
        .context("starting root document sync")?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing root read ticket")?;
    let write_ticket = doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing root write ticket")?;
    println!("root document namespace: {}", doc.id());
    println!(
        "\nBOTTOM_UP_ROOT_TICKET (read-only; set on every chassis that should discover apps):\n{read_ticket}"
    );
    // The write ticket belongs to the root's publishers only
    // (PUBLISHING-DESIGN.md): kept in a private file, never printed.
    let write_ticket_path = bottom_up_dir.join("root-write-ticket.txt");
    write_private_file(&write_ticket_path, write_ticket.to_string().as_bytes())?;
    println!(
        "\nroot write ticket saved to {} (mode 600) for the publishers; keep a copy offline.\n\
         tools/root-setup.py sets up a publishers-only root (pricing, libraries, publications) on a running chassis.",
        write_ticket_path.display()
    );
    Ok(())
}

/// Creates a fresh, standalone document with no directory/registry wiring -
/// unlike `create_root_document` (the fleet's shared root) and topic
/// creation (which registers into chat's own topics/ directory), this is
/// for a document that isn't meant to be auto-discovered by anything; the
/// caller decides separately whether/how to import or publish it.
pub(crate) async fn create_document(repo_root: &Path, store: &FsStore) -> Result<()> {
    let bottom_up_dir = runtime_dir(repo_root);
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;
    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip)
        .await
        .context("spawning Iroh docs protocol")?;
    let doc = docs.create().await.context("creating document")?;
    doc.start_sync(Vec::new())
        .await
        .context("starting document sync")?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing read ticket")?;
    let write_ticket = doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing write ticket")?;
    println!("document namespace: {}", doc.id());
    println!("\nread ticket:\n{read_ticket}");
    println!("\nwrite ticket:\n{write_ticket}");
    Ok(())
}

/// Runs `supervise_namespace_directory` as its own long-lived process, using
/// the receiver identity/store (separate from the main host's). This is the
/// entry point for standing up a companion service that discovers and syncs
/// namespaces referenced from a directory document at runtime — e.g. a
/// chat/topics app's list of topic documents — without changing the default
/// `bottom_up` serve path at all.
pub(crate) async fn watch_namespace_directory_command(
    repo_root: &Path,
    directory_ticket: String,
    key_prefix: String,
) -> Result<()> {
    let receiver = start_receiver_node(repo_root).await?;
    let directory_namespace = DocTicket::from_str(&directory_ticket)
        .context("parsing directory doc ticket")?
        .capability
        .id()
        .to_string();
    println!("watching namespace directory {directory_namespace} (prefix {key_prefix:?})");
    // This standalone CLI watcher's whole purpose is discovering entries for
    // a human operator to inspect/reuse afterward, so - unlike the host's
    // now purely in-memory registry - it still round-trips through the
    // provider file: pre-loaded here, and persisted back on shutdown below.
    let provider_path = receiver.receiver_dir.join(PROVIDER_INFO_FILE);
    let provider: SharedProviderInfo = Arc::new(std::sync::RwLock::new(
        load_provider_info(&provider_path).await?,
    ));
    tokio::select! {
        () = supervise_namespace_directory(
            receiver.store.clone(),
            receiver.endpoint.clone(),
            receiver.docs.clone(),
            // This standalone CLI watcher has no root document/presence
            // registry of its own - always empty, purely a no-op fallback.
            Arc::new(std::sync::RwLock::new(PresenceState::default())),
            provider.clone(),
            directory_namespace,
            directory_ticket,
            key_prefix,
        ) => {}
        result = shutdown_signal() => {
            result?;
            println!("shutting down namespace directory watch");
        }
    }
    persist_provider_info(&provider_path, &provider_snapshot(&provider)).await?;
    receiver.iroh_router.shutdown().await?;
    Ok(())
}

pub(crate) async fn import_doc_index(repo_root: &Path, ticket_text: &str) -> Result<()> {
    println!("[1/7] starting receiver endpoint");
    let receiver = start_receiver_node(repo_root).await?;

    println!("[2/7] importing doc ticket");
    let progress = Arc::new(Mutex::new(ImportProgress::default()));
    let state = hydrate_doc_index_ticket(&receiver, ticket_text, &progress).await?;
    println!(
        "ready: imported {} pages and {} assets into {}",
        state.page_count,
        state.asset_count,
        receiver.receiver_dir.display()
    );
    receiver.iroh_router.shutdown().await?;
    Ok(())
}

pub(crate) async fn start_receiver_node(repo_root: &Path) -> Result<ReceiverNode> {
    let receiver_dir = runtime_dir(repo_root).join(RECEIVER_DIR);
    let blobs_dir = receiver_dir.join("blobs");
    let docs_dir = receiver_dir.join("docs");
    for directory in [&receiver_dir, &blobs_dir, &docs_dir] {
        tokio::fs::create_dir_all(directory)
            .await
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    let store = FsStore::load(blobs_dir)
        .await
        .context("opening receiver blob store")?;
    let endpoint_secret = load_or_create_endpoint_secret(&receiver_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding receiver Iroh endpoint")?;
    let services_client =
        start_iroh_services_client(&receiver_dir, &endpoint, "bottom-up-receiver").await?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip.clone())
        .await
        .context("spawning receiver Iroh docs protocol")?;
    let iroh_router = IrohRouter::builder(endpoint.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(&store, None))
        .accept(GOSSIP_ALPN, gossip.clone())
        .accept(DOCS_ALPN, docs.clone())
        .spawn();
    Ok(ReceiverNode {
        receiver_dir,
        store,
        endpoint,
        docs,
        iroh_router,
        _services_client: services_client,
    })
}

pub(crate) async fn hydrate_doc_index_ticket(
    receiver: &ReceiverNode,
    ticket_text: &str,
    progress: &Arc<Mutex<ImportProgress>>,
) -> Result<ReceiverImportState> {
    hydrate_doc_index_ticket_into(
        &receiver.store,
        &receiver.endpoint,
        &receiver.docs,
        ticket_text,
        progress,
        false,
    )
    .await
}

pub(crate) async fn hydrate_doc_index_ticket_into(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    ticket_text: &str,
    progress: &Arc<Mutex<ImportProgress>>,
    skip_shape_detection: bool,
) -> Result<ReceiverImportState> {
    update_progress(
        progress,
        "[2/7] importing doc ticket",
        "Parsing and joining ticket.",
    )
    .await;
    let ticket = DocTicket::from_str(ticket_text).context("parsing doc ticket")?;
    let is_write_ticket = matches!(ticket.capability, Capability::Write(_));
    let provider_ids = ticket.nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    let provider_addrs = ticket.nodes.clone();
    if provider_ids.is_empty() {
        anyhow::bail!("doc ticket has no provider nodes");
    }
    let doc = docs
        .import(ticket)
        .await
        .context("importing and syncing doc ticket")?;
    doc.start_sync(provider_addrs)
        .await
        .context("starting doc sync with ticket providers")?;

    let downloader = store.downloader(endpoint);

    // Not every imported document is app-shaped - a chat *topic* (as
    // opposed to chat's own directory doc) only ever has msg/* keys, no
    // app.collection at all. A brief bounded check here, rather than
    // wait_for_doc_entry's up-to-120s retry loop, keeps importing a topic
    // ticket directly from hanging until it times out - the same class of
    // bug already fixed below for root-page.collection/pages.collection,
    // just for the one wait that ran before either of those. See
    // key_exists_soon's own comment for why this can't be a single
    // immediate check either.
    //
    // skip_shape_detection lets a caller that already knows structurally
    // it's importing a topic (chat.js, via /doc's skip_shape_detection
    // param) skip
    // both this and the root-page.collection check below entirely - a topic
    // never has either key, by construction (handle_create_topic always
    // starts one empty), so probing for them can only ever time out its
    // full ~4.5s budget rather than resolve early. That was the entire cost
    // of a topic's first-ever open on a given chassis: ~9s of confirming an
    // answer that was already certain before the ticket was even parsed.
    let has_app_collection =
        !skip_shape_detection && key_exists_soon(&doc, "app.collection").await?;
    let (app_hash, app_timestamp) = if has_app_collection {
        update_progress(
            progress,
            "[3/7] waiting for doc index entries",
            "Waiting for app collection hash.",
        )
        .await;
        let app_entry = wait_for_doc_entry(&doc, "app.collection").await?;

        update_progress(
            progress,
            "[4/7] fetching app shell",
            "Fetching app collection.",
        )
        .await;
        download_hash(
            store,
            endpoint,
            &downloader,
            &provider_ids,
            "app.collection",
            app_entry.content_hash(),
            BlobFormat::Raw,
            BlobFormat::HashSeq,
        )
        .await?;
        let app_collection = load_downloaded_collection(
            store,
            endpoint,
            &downloader,
            &provider_ids,
            "app.collection",
            app_entry.content_hash(),
        )
        .await?;
        let app_entries = collection_entries(&app_collection);
        // "index.html"/"styles.css"/"client.js" is tss's own naming
        // convention, not a requirement - other apps (e.g. chat) are free
        // to name their assets however their own index.html references
        // them. A name not being present just means this app doesn't use
        // it.
        for name in ["index.html", "styles.css", "client.js"] {
            let Ok(hash) = collection_hash_by_name(&app_collection, name) else {
                continue;
            };
            update_progress(
                progress,
                "[4/7] fetching app shell",
                &format!("Fetching {name}."),
            )
            .await;
            download_hash(
                store,
                endpoint,
                &downloader,
                &provider_ids,
                name,
                hash,
                BlobFormat::Raw,
                BlobFormat::Raw,
            )
            .await?;
        }

        if is_write_ticket {
            update_progress(
                progress,
                "[5/7] fetching editor",
                "Write ticket detected; fetching ckeditor.js if present.",
            )
            .await;
            if let Some(hash) = app_entries
                .iter()
                .find_map(|(name, hash)| (name == "ckeditor.js").then_some(*hash))
            {
                download_hash(
                    store,
                    endpoint,
                    &downloader,
                    &provider_ids,
                    "ckeditor.js",
                    hash,
                    BlobFormat::Raw,
                    BlobFormat::Raw,
                )
                .await?;
            }
        }
        (app_entry.content_hash().to_string(), Some(app_entry.timestamp()))
    } else {
        update_progress(
            progress,
            "[3/7] no app collection",
            "No app.collection; not an app-shaped document.",
        )
        .await;
        (String::new(), None)
    };

    // "root-page.collection"/"pages.collection" are tss's own page-tree
    // shape, not something every app has - chat's directory/topic docs, for
    // instance, only ever set app.collection and topics/msg keys. A brief
    // bounded check here, rather than wait_for_doc_entry's up-to-120s retry
    // loop, keeps importing a non-tss doc from hanging until it times out
    // (and Apache in front of the HTTP /doc endpoint gives up first at
    // its own, shorter timeout, turning a slow-but-eventual failure into a
    // silent hang from the caller's perspective).
    let has_page_tree =
        !skip_shape_detection && key_exists_soon(&doc, "root-page.collection").await?;
    let (root_hash, pages_hash, root_timestamp, pages_timestamp, page_count, asset_count) =
        if has_page_tree {
            update_progress(
                progress,
                "[6/7] waiting for page tree",
                "Waiting for root/pages collection hashes.",
            )
            .await;
            let root_entry = wait_for_doc_entry(&doc, "root-page.collection").await?;
            let pages_entry = wait_for_doc_entry(&doc, "pages.collection").await?;

            update_progress(
                progress,
                "[6/7] fetching pages collection",
                "Fetching pages collection.",
            )
            .await;
            download_hash(
                store,
                endpoint,
                &downloader,
                &provider_ids,
                "pages.collection",
                pages_entry.content_hash(),
                BlobFormat::Raw,
                BlobFormat::HashSeq,
            )
            .await?;
            let pages_collection = load_downloaded_collection(
                store,
                endpoint,
                &downloader,
                &provider_ids,
                "pages.collection",
                pages_entry.content_hash(),
            )
            .await?;
            let page_entries = collection_entries(&pages_collection)
                .into_iter()
                .filter(|(name, _)| name.starts_with("page::"))
                .collect::<Vec<_>>();

            let mut asset_count = 0usize;
            for (index, (page_name, page_hash)) in page_entries.iter().enumerate() {
                update_progress(
                    progress,
                    "[7/7] fetching pages and assets",
                    &format!(
                        "{}/{} pages, {} assets. Fetching {page_name}.",
                        index,
                        page_entries.len(),
                        asset_count
                    ),
                )
                .await;
                download_hash(
                    store,
                    endpoint,
                    &downloader,
                    &provider_ids,
                    page_name,
                    *page_hash,
                    BlobFormat::Raw,
                    BlobFormat::HashSeq,
                )
                .await?;
                let page_collection = load_downloaded_collection(
                    store, endpoint, &downloader, &provider_ids, page_name, *page_hash,
                )
                .await
                .with_context(|| format!("loading {page_name} collection"))?;
                for (entry_name, hash) in collection_entries(&page_collection) {
                    if entry_name == "presentation.html" || entry_name.starts_with("images::") {
                        download_hash(
                            store,
                            endpoint,
                            &downloader,
                            &provider_ids,
                            &format!("{page_name}/{entry_name}"),
                            hash,
                            BlobFormat::Raw,
                            BlobFormat::Raw,
                        )
                        .await?;
                        if entry_name.starts_with("images::") {
                            asset_count += 1;
                        }
                    }
                }
            }

            download_hash(
                store,
                endpoint,
                &downloader,
                &provider_ids,
                "root-page.collection",
                root_entry.content_hash(),
                BlobFormat::Raw,
                BlobFormat::HashSeq,
            )
            .await?;

            (
                root_entry.content_hash().to_string(),
                pages_entry.content_hash().to_string(),
                Some(root_entry.timestamp()),
                Some(pages_entry.timestamp()),
                page_entries.len(),
                asset_count,
            )
        } else {
            update_progress(
                progress,
                "[6/7] no page tree",
                "No root-page.collection; not a tss-shaped document.",
            )
            .await;
            (String::new(), String::new(), None, None, 0, 0)
        };

    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing receiver blob store")?;
    let state = ReceiverImportState {
        app_collection_hash: app_hash,
        root_page_collection_hash: root_hash,
        pages_collection_hash: pages_hash,
        app_collection_timestamp: app_timestamp,
        root_page_collection_timestamp: root_timestamp,
        pages_collection_timestamp: pages_timestamp,
        doc_namespace: doc.id().to_string(),
        page_count,
        asset_count,
        read_ticket: None,
        write_ticket: Some(is_write_ticket),
    };
    update_progress(
        progress,
        "ready",
        &format!(
            "Imported {} pages and {} assets.",
            state.page_count, state.asset_count
        ),
    )
    .await;
    {
        let mut progress = progress.lock().await;
        progress.done = true;
    }
    Ok(state)
}

pub(crate) async fn update_progress(progress: &Arc<Mutex<ImportProgress>>, step: &str, detail: &str) {
    println!("{step} {detail}");
    let mut progress = progress.lock().await;
    progress.step = step.to_string();
    progress.detail = detail.to_string();
    progress.error = None;
}


pub(crate) async fn add_raw_blob(store: &FsStore, bytes: Bytes, label: &str) -> Result<Hash> {
    // `.temp_tag()` instead of a bare `.await` deliberately: awaiting
    // `add_bytes` directly resolves through iroh-blobs' own `with_tag()`,
    // which creates a *permanent* named tag - protecting this blob from GC
    // forever, even after nothing references it anymore (e.g. the doc entry
    // that would have pointed at it gets deleted later). A temp tag only
    // protects it for the duration of this call, which is all that's
    // needed: ongoing protection comes from `collect_live_hashes` walking
    // actual doc/collection references, not from blob-store tag bookkeeping.
    let tag = store
        .add_bytes(bytes)
        .temp_tag()
        .await
        .with_context(|| format!("adding {label} blob"))?;
    Ok(tag.hash())
}

pub(crate) async fn store_collection_hash(
    store: &FsStore,
    collection: Collection,
    label: &str,
) -> Result<Hash> {
    let tag = collection
        .store(store.as_ref())
        .await
        .map_err(|error| anyhow::anyhow!(error))
        .with_context(|| format!("storing {label} collection"))?;
    Ok(tag.hash())
}

pub(crate) async fn set_doc_hash(
    store: &FsStore,
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    key: &str,
    hash: Hash,
) -> Result<()> {
    let size = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading {key} blob {hash}"))?
        .len() as u64;
    doc.set_hash(author, key.to_string(), hash, size)
        .await
        .with_context(|| format!("publishing {key}"))?;
    Ok(())
}
