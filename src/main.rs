use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::ErrorKind,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

mod wallet;
mod config;
use config::*;
mod live_sync;
use live_sync::*;
mod sleep_aware;
use sleep_aware::*;
mod self_restart;
use self_restart::*;
mod presence;
use presence::*;
mod directory;
use directory::*;
mod content;
use content::*;
mod tenki;
use tenki::*;
mod administration;
use administration::*;
mod create_app;
use create_app::*;
mod payments;
use payments::*;
mod horizon;
use horizon::*;
mod wallet_api;
use wallet_api::*;
mod wallet_store;
use wallet_store::*;
mod app_origins;
use app_origins::*;
mod host;
use host::*;
mod doc_api;
use doc_api::*;
mod doc_request;
use doc_request::*;
mod provider;
use provider::*;
mod services;
use services::*;
mod landing;
use landing::*;
mod presenter;
use presenter::*;
mod stats;
use stats::*;

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use bytes::Bytes;
use futures_util::StreamExt;
use iroh::{
    endpoint::presets, endpoint::RemoteInfo, protocol::Router as IrohRouter, Endpoint, EndpointAddr,
    Watcher,
};
use iroh::{EndpointId, SecretKey, Signature};
use iroh_blobs::{
    api::downloader::{DownloadProgressItem, Shuffled},
    format::collection::Collection,
    hashseq::HashSeq,
    store::fs::{options::Options as FsStoreOptions, FsStore},
    store::{GcConfig, ProtectCb, ProtectOutcome},
    BlobFormat, BlobsProtocol, Hash, HashAndFormat, ALPN as BLOBS_ALPN,
};
use iroh_docs::{
    api::protocol::{AddrInfoOptions, ShareMode},
    engine::LiveEvent,
    protocol::Docs,
    store::Query,
    Capability, DocTicket, ALPN as DOCS_ALPN,
};
use iroh_gossip::{net::Gossip, TopicId, ALPN as GOSSIP_ALPN};
use iroh_tickets::{ParseError as TicketParseError, Ticket};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout, Duration};

// Not #[tokio::main]: that macro owns the Runtime and drops it implicitly
// when this function returns, which calls BlockingPool::shutdown(None) - an
// *unbounded* wait for every spawn_blocking thread to exit
// (tokio-1.53.1/src/runtime/blocking/pool.rs:282-286). If a blocking call
// ever times out and its thread is permanently orphaned (see
// vendor/README-patch.md - this is exactly what the netwatch patch's
// spawn_blocking calls can do if the underlying OS call never returns), a
// clean ctrl_c-triggered shutdown - exactly RESTART_CHECKLIST.md's `kill
// -INT` - would hang forever waiting for that thread instead of exiting.
// Building the Runtime by hand and calling shutdown_timeout() bounds that
// wait instead of leaving it unbounded.
fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(real_main());
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    result
}

async fn real_main() -> Result<()> {
    // Opt-in via RUST_LOG (e.g. RUST_LOG=iroh_docs=debug): with no filter set,
    // this initializes to nothing and prints nothing, so it's a no-op by
    // default. Without this, iroh/iroh-docs/iroh-gossip's own internal
    // debug!/warn!/error! logging (their actual sync-protocol diagnostics)
    // has no subscriber at all and is silently discarded - a real blind
    // spot when diagnosing sync behavior from the outside.
    if std::env::var("RUST_LOG").is_ok() {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .init();
    }
    let repo_root = repo_root()?;
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() == 1 {
        let listen = std::env::var(LISTEN_ENV).unwrap_or_else(|_| "127.0.0.1:4939".to_string());
        return serve_document_host(&repo_root, Box::leak(listen.into_boxed_str())).await;
    }
    if args.get(1).map(String::as_str) == Some("doc-index-import") {
        let ticket = args
            .get(2)
            .context("usage: cargo run -- doc-index-import <doc-ticket>")?;
        return import_doc_index(&repo_root, ticket).await;
    }
    if args.get(1).map(String::as_str) == Some("relay-check") {
        return relay_check(&args[2..]).await;
    }
    if args.get(1).map(String::as_str) == Some("watch-namespace-directory") {
        let directory_ticket = args
            .get(2)
            .context("usage: watch-namespace-directory <directory-doc-ticket> <key-prefix>")?
            .clone();
        let key_prefix = args
            .get(3)
            .context("usage: watch-namespace-directory <directory-doc-ticket> <key-prefix>")?
            .clone();
        return watch_namespace_directory_command(&repo_root, directory_ticket, key_prefix).await;
    }

    println!("opening bottom_up filesystem blob store");
    let runtime_dir = runtime_dir(&repo_root);
    let store = FsStore::load(runtime_dir.join(STORE_DIR))
        .await
        .context("opening bottom_up filesystem blob store")?;
    println!("opened bottom_up filesystem blob store");
    if args.get(1).map(String::as_str) == Some("present") {
        return present_from_collections(&store, &args[2..]).await;
    }
    if args.get(1).map(String::as_str) == Some("build-app") {
        return build_app_collection(&repo_root, &store, args.get(2).map(String::as_str)).await;
    }
    if args.get(1).map(String::as_str) == Some("doc-index-set-app") {
        let namespace = args
            .get(2)
            .context("usage: doc-index-set-app <namespace> [app-hash]")?;
        let hash = Hash::from_str(
            args.get(3)
                .map(String::as_str)
                .unwrap_or(DEFAULT_APP_COLLECTION_HASH),
        )
        .context("parsing app collection hash")?;
        return set_doc_index_app_collection(&repo_root, &store, namespace, hash).await;
    }
    if args.get(1).map(String::as_str) == Some("doc-index-set-entries") {
        let namespace = args.get(2).context(
            "usage: doc-index-set-entries <namespace> <app-hash> <root-page-hash> <pages-hash>",
        )?;
        let app_hash = Hash::from_str(args.get(3).context("missing app hash")?)
            .context("parsing app collection hash")?;
        let root_hash = Hash::from_str(args.get(4).context("missing root page hash")?)
            .context("parsing root page collection hash")?;
        let pages_hash = Hash::from_str(args.get(5).context("missing pages hash")?)
            .context("parsing pages collection hash")?;
        return set_doc_index_collection_entries(
            &repo_root, &store, namespace, app_hash, root_hash, pages_hash,
        )
        .await;
    }
    if args.get(1).map(String::as_str) == Some("create-root-document") {
        return create_root_document(&repo_root, &store).await;
    }
    if args.get(1).map(String::as_str) == Some("create-document") {
        return create_document(&repo_root, &store).await;
    }
    if args.get(1).map(String::as_str) == Some("build-app-from-dir") {
        let source_dir = args.get(2).context("usage: build-app-from-dir <dir>")?;
        return build_app_collection_from_dir(&store, Path::new(source_dir)).await;
    }

    anyhow::bail!(
        "usage: bottom_up [doc-index-import <ticket> | relay-check <endpoint-id> [docs|blobs|gossip|raw-alpn] | doc-index-set-app <namespace> [hash] | doc-index-set-entries <namespace> <app-hash> <root-page-hash> <pages-hash> | build-app [ckeditor-hash] | present [app root pages addr] | watch-namespace-directory <directory-doc-ticket> <key-prefix> | create-root-document | create-document | build-app-from-dir <dir>]"
    )
}

async fn relay_check(args: &[String]) -> Result<()> {
    let target = EndpointId::from_str(
        args.first()
            .context("usage: relay-check <endpoint-id> [docs|blobs|gossip|raw-alpn]")?,
    )
    .context("parsing target endpoint id")?;
    let alpn_name = args.get(1).map(String::as_str).unwrap_or("docs");
    let alpn = relay_check_alpn(alpn_name);

    println!("starting temporary Iroh endpoint with N0 preset");
    let endpoint = Endpoint::builder(presets::N0)
        .bind()
        .await
        .context("binding relay-check endpoint")?;
    println!("checker endpoint id: {}", endpoint.id());
    println!("checker endpoint addr before online: {:?}", endpoint.addr());

    match timeout(Duration::from_secs(10), endpoint.online()).await {
        Ok(()) => println!("checker endpoint reached relay/online state"),
        Err(_) => println!("checker endpoint did not report online within 10s"),
    }
    println!(
        "checker endpoint addr after online wait: {:?}",
        endpoint.addr()
    );

    print_remote_info("before dial", endpoint.remote_info(target).await);
    println!("dialing {target} with ALPN {alpn_name:?} ({:?})", alpn);
    let dial = timeout(Duration::from_secs(30), endpoint.connect(target, &alpn)).await;
    match dial {
        Ok(Ok(connection)) => {
            println!("dial succeeded");
            println!("connected remote id: {}", connection.remote_id());
            print_remote_info("after successful dial", endpoint.remote_info(target).await);
        }
        Ok(Err(error)) => {
            println!("dial failed: {error:?}");
            print_remote_info("after failed dial", endpoint.remote_info(target).await);
        }
        Err(_) => {
            println!("dial timed out after 30s");
            print_remote_info("after timed out dial", endpoint.remote_info(target).await);
        }
    }

    endpoint.close().await;
    Ok(())
}

fn relay_check_alpn(name: &str) -> Vec<u8> {
    match name {
        "docs" => DOCS_ALPN.to_vec(),
        "blobs" => BLOBS_ALPN.to_vec(),
        "gossip" => GOSSIP_ALPN.to_vec(),
        raw => raw.as_bytes().to_vec(),
    }
}

fn print_remote_info(label: &str, info: Option<RemoteInfo>) {
    println!("remote info {label}:");
    match info {
        Some(info) => {
            println!("  endpoint id: {}", info.id());
            let mut count = 0usize;
            for addr in info.addrs() {
                count += 1;
                println!("  - {:?} usage {:?}", addr.addr(), addr.usage());
            }
            if count == 0 {
                println!("  no transport addresses known");
            }
        }
        None => println!("  none"),
    }
}

async fn present_from_collections(store: &FsStore, args: &[String]) -> Result<()> {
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

async fn build_app_collection(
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
async fn build_app_collection_from_dir(store: &FsStore, source_dir: &Path) -> Result<()> {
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
async fn build_app_collection_from_files(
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

async fn serve_document_host(repo_root: &Path, listen: &'static str) -> Result<()> {
    println!("opening bottom_up filesystem blob store");
    let bottom_up_dir = runtime_dir(repo_root);
    let store_root = bottom_up_dir.join(STORE_DIR);
    // `provider`/`store_cell`/`docs_cell` are created here, ahead of the
    // store itself, purely so the blob-gc protect callback below has
    // something to close over - none of the three are actually populated
    // yet at this point (see the doc comment on
    // `make_blob_gc_protect_callback` for why that's fine). `provider`
    // specifically gets its real, persisted contents written into this same
    // Arc further down (`load_provider_info`) rather than being replaced by
    // a second one, since the callback already holds a clone of this one.
    let provider: SharedProviderInfo = Arc::new(std::sync::RwLock::new(ProviderInfo {
        endpoint_id: String::new(),
        endpoint_addr: String::new(),
        doc_namespace: BTreeMap::new(),
    }));
    let store_cell: Arc<OnceLock<FsStore>> = Arc::new(OnceLock::new());
    let docs_cell: Arc<OnceLock<Docs>> = Arc::new(OnceLock::new());
    let root_namespace_cell: Arc<OnceLock<iroh_docs::NamespaceId>> = Arc::new(OnceLock::new());
    let mut store_options = FsStoreOptions::new(&store_root);
    store_options.gc = Some(GcConfig {
        interval: BLOB_GC_INTERVAL,
        add_protected: Some(make_blob_gc_protect_callback(
            provider.clone(),
            Arc::clone(&store_cell),
            Arc::clone(&docs_cell),
            Arc::clone(&root_namespace_cell),
        )),
    });
    let store = FsStore::load_with_opts(store_root.join("blobs.db"), store_options)
        .await
        .context("opening bottom_up filesystem blob store")?;
    let _ = store_cell.set(store.clone());
    println!("opened bottom_up filesystem blob store");
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;

    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    // Cloned before the secret is moved into the endpoint builder below - used
    // after `docs` is set up to bind this sidecar's docs author to the same
    // key as its EndpointId (see the author_import/author_set_default call
    // further down).
    let endpoint_secret_bytes = endpoint_secret.to_bytes();
    // Distinguished by listen address, not a fixed literal: iroh-services
    // doesn't enforce name uniqueness server-side, so every sidecar that had
    // telemetry enabled under the old "bottom-up-host" constant would
    // register as the same logical endpoint, collapsing to one entry on the
    // metrics dashboard regardless of how many processes were actually
    // reporting.
    let (endpoint, services) = bind_endpoint_with_services(
        &bottom_up_dir,
        endpoint_secret,
        &format!("bottom-up-host-{listen}"),
    )
    .await
    .context("binding Iroh endpoint")?;
    println!("document host endpoint id: {}", endpoint.id());
    setup_net_diagnostics(services.as_ref())
        .await
        .context("setting up iroh-services net diagnostics")?;
    let app_stats = Arc::new(AppStats::with_endpoint(endpoint.clone()));
    spawn_transport_sampler(Arc::clone(&app_stats));
    let _ = APP_STATS.set(app_stats);
    let configured_prefix = std::env::var(PATH_PREFIX_ENV)
        .ok()
        .map(|value| value.trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty());
    if let Some(prefix) = &configured_prefix {
        println!("external mount prefix: {prefix}");
    }
    let _ = PATH_PREFIX.set(configured_prefix.unwrap_or_default());
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip.clone())
        .await
        .context("spawning Iroh docs protocol")?;
    let _ = docs_cell.set(docs.clone());
    // Chassis is meant to hold one individual's data per sidecar, and
    // EndpointId is already this project's notion of "which sidecar" for
    // everything else (peer dialing, provider lists, self-skip checks) - so
    // every write this sidecar makes is authored under an iroh-docs Author
    // derived from the *same* secret key as its own EndpointId, rather than
    // an unrelated randomly-generated one. `iroh_docs::Author` is just a
    // wrapper around an `iroh::SecretKey` (same type `EndpointId` is a
    // `PublicKey` of), and both types' `Display` impls hex-encode the same
    // 32 raw bytes with no extra domain separation - so `entry.author` and
    // `endpoint.id()` are byte-for-byte and string-for-string identical for
    // anything this sidecar writes from here on. Idempotent: safe to import
    // and set as default on every startup, not just the first.
    let identity_author = iroh_docs::Author::from_bytes(&endpoint_secret_bytes);
    docs.author_import(identity_author.clone())
        .await
        .context("importing endpoint-derived docs author")?;
    docs.author_set_default(identity_author.id())
        .await
        .context("setting endpoint-derived author as this sidecar's default")?;
    let iroh_router = IrohRouter::builder(endpoint.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(&store, None))
        .accept(GOSSIP_ALPN, gossip.clone())
        .accept(DOCS_ALPN, docs.clone())
        // Registered unconditionally, same as the other three handlers -
        // harmless when telemetry isn't configured for this sidecar, since
        // ClientHost's own auth (verify_rcan) rejects any dial-in that
        // doesn't carry a capability this sidecar actually granted (see
        // setup_net_diagnostics, only reachable when it is configured).
        .accept(
            iroh_services::CLIENT_HOST_ALPN,
            iroh_services::ClientHost::new(&endpoint),
        )
        .spawn();
    let provider_info_path = bottom_up_dir.join(PROVIDER_INFO_FILE);
    let persisted_provider_info = load_provider_info(&provider_info_path)
        .await
        .context("loading persisted provider info")?;
    let _ = PROVIDER_INFO_PATH.set(provider_info_path);
    load_self_restart_state(&bottom_up_dir).await;
    configure_app_origins(&bottom_up_dir);
    // Written into the same `Arc` created at the top of this function
    // (already captured by the blob-gc protect callback) rather than
    // creating a second, disconnected one.
    *provider.write().expect("provider info lock poisoned") = persisted_provider_info;
    let info = provider_snapshot(&provider);
    // Empty until (and unless) BOTTOM_UP_ROOT_TICKET is set and
    // spawn_presence below starts populating it - purely additive, doesn't
    // change behavior for a sidecar not opted into the root document.
    let presence_peers: SharedPresencePeers = Arc::new(std::sync::RwLock::new(PresenceState::default()));
    // Navigate-triggered sync (see PROPOSAL-navigate-triggered-sync.md):
    // apps/topics are no longer put into permanent live sync here at
    // startup - `provider` is always empty at this point anyway (it's
    // populated reactively from here on, not loaded from disk), so this was
    // already a no-op in practice. Individual namespaces are synced on
    // demand via `ensure_namespace_syncing`, called from the HTTP routing
    // path below, and torn down after an idle window by this sweep.
    spawn_namespace_idle_sweep();
    if info.doc_namespace.is_empty() {
        println!("document host ready with no known documents");
    } else {
        println!(
            "document host ready with {} known document(s)",
            info.doc_namespace.len()
        );
    }
    // Which namespaces get their "topics/" entries watched for child
    // documents to discover and sync is no longer configured here - it's
    // discovered per-app from each app's own self-declared `TOPICS_WATCH_KEY`
    // (see `check_topics_watch_marker`, spawned from `handle_apps_directory_entry`
    // as each app is discovered via the apps/ root-document watch below).
    // `topics_watch` itself is now just the already-spawned guard shared
    // between however many apps end up declaring the marker.
    let topics_watch: SharedTopicsWatchConfig = Arc::new(TopicsWatchConfig {
        spawned: StdMutex::new(HashSet::new()),
    });
    // Opt-in: joins a shared "root"
    // document and watches its "apps/" prefix for {namespace, read_ticket,
    // proof} pointers, each proving (via a signature only the app's own
    // write-secret holder could produce) that its publisher held write
    // access to the named app - without that secret ever appearing in the
    // (potentially broadly-readable) root document itself. Absent by
    // default; doesn't change behavior unless configured.
    let mut root_namespace: Option<iroh_docs::NamespaceId> = None;
    let mut root_presence_args: Option<(iroh_docs::NamespaceId, Option<String>, Vec<EndpointAddr>)> =
        None;
    if let Some(join) = join_root_document(&bottom_up_dir, &docs).await? {
        let RootJoin {
            namespace,
            ticket_text,
            ticket_nodes,
            can_write,
            doc: root_doc,
        } = join;
        let mut bootstrap_addrs = merged_peer_addrs(&ticket_nodes, &presence_peers, endpoint.id());
        let known_ids: HashSet<EndpointId> = bootstrap_addrs.iter().map(|addr| addr.id).collect();
        for addr in root_doc_presence_ids(&root_doc, endpoint.id()).await {
            if !known_ids.contains(&addr.id) {
                bootstrap_addrs.push(addr);
            }
        }
        root_doc
            .start_sync(refreshed_sync_peers(&endpoint, &bootstrap_addrs, Some(&presence_peers)).await)
            .await
            .context("starting root document sync")?;
        root_namespace = Some(namespace);
        let _ = root_namespace_cell.set(namespace);
        println!("joined root document {namespace} (write: {can_write})");
        tokio::spawn(supervise_apps_directory(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            topics_watch.clone(),
            namespace,
            ticket_text.clone(),
        ));
        tokio::spawn(maybe_spawn_administration_watcher(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            namespace,
        ));
        // Opt-in bootstrap-peer registry: publishes this sidecar's own
        // liveness into the root document and keeps presence_peers refreshed
        // with every other id seen there. See merged_peer_addrs and
        // vendor/README-patch.md's iroh-gossip incident writeup for why a
        // namespace's own ticket alone isn't always enough for that
        // namespace's origin sidecar to bootstrap a reconnect from.
        spawn_presence(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            gossip.clone(),
            namespace,
            ticket_text.clone(),
            ticket_nodes.clone(),
            presence_peers.clone(),
        );
        root_presence_args = Some((namespace, ticket_text, ticket_nodes));
    }
    if std::env::var(SLEEP_AWARE_SYNC_ENV).is_ok() {
        spawn_sleep_aware_sync_guard(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            gossip.clone(),
            presence_peers.clone(),
            provider.clone(),
            root_presence_args,
        );
    }
    println!("presenting documents at http://{listen}/");
    serve_empty_host_until_ctrl_c(
        store,
        provider,
        root_namespace,
        endpoint,
        docs,
        gossip,
        presence_peers,
        listen,
    )
    .await?;
    if SELF_RESTART_REQUESTED.load(Ordering::Relaxed) {
        // Bounded, unlike the Ctrl-C path: the stuck state this restart
        // exists to escape may be exactly what a graceful QUIC close waits on.
        if timeout(SELF_RESTART_SHUTDOWN_TIMEOUT, iroh_router.shutdown())
            .await
            .is_err()
        {
            eprintln!(
                "self-restart: router shutdown did not finish within {}s, exiting anyway",
                SELF_RESTART_SHUTDOWN_TIMEOUT.as_secs()
            );
        }
        anyhow::bail!("exiting non-zero so the supervisor restarts this process");
    }
    iroh_router.shutdown().await?;
    Ok(())
}

async fn set_doc_index_app_collection(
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

async fn set_doc_index_collection_entries(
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
async fn create_root_document(repo_root: &Path, store: &FsStore) -> Result<()> {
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
        "\nBOTTOM_UP_ROOT_TICKET (read-only; set on every sidecar that should discover apps):\n{read_ticket}"
    );
    println!(
        "\nroot write ticket (liberal write access by design; use THIS as BOTTOM_UP_ROOT_TICKET on any sidecar that should be able to POST /apps):\n{write_ticket}"
    );
    println!(
        "\nNote: publishing proves possession of an app's own namespace, not exclusive ownership of a name - two publishers racing on the same apps/<name> key is an accepted, unresolved race (see HARDENING.md #8)."
    );
    Ok(())
}

/// Creates a fresh, standalone document with no directory/registry wiring -
/// unlike `create_root_document` (the fleet's shared root) and topic
/// creation (which registers into chat's own topics/ directory), this is
/// for a document that isn't meant to be auto-discovered by anything; the
/// caller decides separately whether/how to import or publish it.
async fn create_document(repo_root: &Path, store: &FsStore) -> Result<()> {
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
async fn watch_namespace_directory_command(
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
        result = tokio::signal::ctrl_c() => {
            result.context("waiting for ctrl-c")?;
            println!("shutting down namespace directory watch");
        }
    }
    persist_provider_info(&provider_path, &provider_snapshot(&provider)).await?;
    receiver.iroh_router.shutdown().await?;
    Ok(())
}

async fn import_doc_index(repo_root: &Path, ticket_text: &str) -> Result<()> {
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

async fn start_receiver_node(repo_root: &Path) -> Result<ReceiverNode> {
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

async fn hydrate_doc_index_ticket(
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

async fn hydrate_doc_index_ticket_into(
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
    // of a topic's first-ever open on a given sidecar: ~9s of confirming an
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

async fn update_progress(progress: &Arc<Mutex<ImportProgress>>, step: &str, detail: &str) {
    println!("{step} {detail}");
    let mut progress = progress.lock().await;
    progress.step = step.to_string();
    progress.detail = detail.to_string();
    progress.error = None;
}


async fn add_raw_blob(store: &FsStore, bytes: Bytes, label: &str) -> Result<Hash> {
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

async fn store_collection_hash(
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

async fn set_doc_hash(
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
