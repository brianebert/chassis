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
mod documents;
use documents::*;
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
mod app_upload;
use app_upload::*;
mod stellar_network;
use stellar_network::*;
mod payments;
use payments::*;
mod horizon;
use horizon::*;
mod wallet_api;
use wallet_api::*;
mod wallet_store;
use wallet_store::*;
mod bitcoin_wallet;
use bitcoin_wallet::*;
mod bitcoin_rpc;
use bitcoin_rpc::*;
mod swap_htlc;
mod swap_escrow;
use swap_escrow::*;
mod swap;
use swap::*;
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
mod publishing;
use publishing::*;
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
// clean ctrl_c-triggered shutdown (a `kill -INT` restart) would hang forever waiting for that thread instead of exiting.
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
    // Settles the Stellar network first (the wallet page's saved choice,
    // else BOTTOM_UP_STELLAR_NETWORK), so a bad setting stops startup
    // instead of a later request.
    init_stellar(&runtime_dir(&repo_root()?));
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
        let listen_addresses =
            resolve_listen_address(&listen, env_flag(ALLOW_NON_LOOPBACK_LISTEN_ENV))?;
        return serve_document_host(
            &repo_root,
            Box::leak(listen.into_boxed_str()),
            listen_addresses,
        )
        .await;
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

async fn serve_document_host(
    repo_root: &Path,
    listen: &'static str,
    listen_addresses: Vec<std::net::SocketAddr>,
) -> Result<()> {
    println!("opening bottom_up filesystem blob store");
    let bottom_up_dir = runtime_dir(repo_root);
    std::fs::create_dir_all(&bottom_up_dir)
        .with_context(|| format!("creating {}", bottom_up_dir.display()))?;
    let redeemed = load_redeemed_payments(&bottom_up_dir).context("loading redeemed payments")?;
    println!("payments: {redeemed} redeemed transaction(s) on record");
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
    // after `docs` is set up to bind this chassis's docs author to the same
    // key as its EndpointId (see the author_import/author_set_default call
    // further down).
    let endpoint_secret_bytes = endpoint_secret.to_bytes();
    // Distinguished by listen address, not a fixed literal: iroh-services
    // doesn't enforce name uniqueness server-side, so every chassis that had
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
    // Chassis is meant to hold one individual's data per chassis, and
    // EndpointId is already this project's notion of "which chassis" for
    // everything else (peer dialing, provider lists, self-skip checks) - so
    // every write this chassis makes is authored under an iroh-docs Author
    // derived from the *same* secret key as its own EndpointId, rather than
    // an unrelated randomly-generated one. `iroh_docs::Author` is just a
    // wrapper around an `iroh::SecretKey` (same type `EndpointId` is a
    // `PublicKey` of), and both types' `Display` impls hex-encode the same
    // 32 raw bytes with no extra domain separation - so `entry.author` and
    // `endpoint.id()` are byte-for-byte and string-for-string identical for
    // anything this chassis writes from here on. Idempotent: safe to import
    // and set as default on every startup, not just the first.
    let identity_author = iroh_docs::Author::from_bytes(&endpoint_secret_bytes);
    docs.author_import(identity_author.clone())
        .await
        .context("importing endpoint-derived docs author")?;
    docs.author_set_default(identity_author.id())
        .await
        .context("setting endpoint-derived author as this chassis's default")?;
    let iroh_router = IrohRouter::builder(endpoint.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(&store, None))
        .accept(GOSSIP_ALPN, gossip.clone())
        .accept(DOCS_ALPN, docs.clone())
        .accept(SWAP_ALPN, SwapProtocol)
        .accept(BITCOIN_RPC_ALPN, BitcoinRpcProtocol { v1: false })
        .accept(BITCOIN_RPC_V1_ALPN, BitcoinRpcProtocol { v1: true })
        // Registered unconditionally, same as the other three handlers -
        // harmless when telemetry isn't configured for this chassis, since
        // ClientHost's own auth (verify_rcan) rejects any dial-in that
        // doesn't carry a capability this chassis actually granted (see
        // setup_net_diagnostics, only reachable when it is configured).
        .accept(
            iroh_services::CLIENT_HOST_ALPN,
            iroh_services::ClientHost::new(&endpoint),
        )
        .spawn();
    set_bitcoin_rpc_endpoint(&endpoint);
    if let Some(line) = describe_bitcoin_rpc_serving() {
        println!("{line}");
    }
    spawn_swap_driver(endpoint.clone());
    spawn_bitcoin_scanner();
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
    // change behavior for a chassis not opted into the root document.
    let presence_peers: SharedPresencePeers = Arc::new(std::sync::RwLock::new(PresenceState::default()));
    // Navigate-triggered sync (see `ensure_namespace_syncing`):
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
        for addr in presence_ids(&store, &docs, &root_doc, endpoint.id()).await {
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
        tokio::spawn(supervise_publications(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            topics_watch.clone(),
            namespace,
            bottom_up_dir.clone(),
        ));
        tokio::spawn(maybe_spawn_administration_watcher(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            namespace,
        ));
        // Opt-in bootstrap-peer registry: publishes this chassis's own
        // liveness into the root document and keeps presence_peers refreshed
        // with every other id seen there. See merged_peer_addrs and
        // vendor/README-patch.md's iroh-gossip incident writeup for why a
        // namespace's own ticket alone isn't always enough for that
        // namespace's origin chassis to bootstrap a reconnect from.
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
    let shutdown_store = store.clone();
    serve_empty_host_until_ctrl_c(
        store,
        provider,
        root_namespace,
        endpoint,
        docs,
        gossip,
        presence_peers,
        listen,
        listen_addresses,
    )
    .await?;
    let restarting = SELF_RESTART_REQUESTED.load(Ordering::Relaxed);
    // Commit pending blob writes first (the store batches them for up to a
    // second), so they're safe even if the router shutdown below stalls.
    match timeout(STORE_SHUTDOWN_TIMEOUT, shutdown_store.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("shutdown: closing the blob store failed: {error:#}"),
        Err(_) => eprintln!(
            "shutdown: the blob store did not close within {}s",
            STORE_SHUTDOWN_TIMEOUT.as_secs()
        ),
    }
    // Bounded: a graceful QUIC close can stall indefinitely (seen with an
    // iroh connection task spinning in open_path_on_conn), and the stuck
    // state a self-restart exists to escape may be exactly what it waits
    // on. launchd force-kills about 20s after SIGTERM, so stay well under.
    let limit = if restarting { SELF_RESTART_SHUTDOWN_TIMEOUT } else { SIGNAL_SHUTDOWN_TIMEOUT };
    match timeout(limit, iroh_router.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("shutdown: router shutdown failed: {error:#}"),
        Err(_) => eprintln!(
            "shutdown: router shutdown did not finish within {}s, exiting anyway",
            limit.as_secs()
        ),
    }
    if restarting {
        anyhow::bail!("exiting non-zero so the supervisor restarts this process");
    }
    Ok(())
}
