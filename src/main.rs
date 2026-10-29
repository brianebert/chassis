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

/// How often the chassis-level blob GC cycle runs - see
/// `make_blob_gc_protect_callback`. Deliberately coarse (hours, not
/// minutes): the only real race this interval needs to outlast is a blob
/// uploaded in one HTTP request that a *separate*, later HTTP request
/// (e.g. deploy.py's blob-then-collection-then-publish sequence) hasn't
/// referenced from a doc yet - a gap measured in seconds for any real
/// client, never hours.
const BLOB_GC_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const STORE_DIR: &str = ".iroh-blobs";
const DOCS_DIR: &str = ".iroh-docs";
const RECEIVER_DIR: &str = ".iroh-receiver";
const ENDPOINT_KEY_FILE: &str = ".iroh-endpoint.key";
const PROVIDER_INFO_FILE: &str = ".iroh-doc-index-provider.json";
/// The root document's namespace id, persisted here the moment a
/// `BOTTOM_UP_ROOT_TICKET` join succeeds, so a *later* restart can rejoin
/// without the env var - see `join_root_document`. Plain text, one line: no
/// secret ever lives here, only the public namespace id, since the actual
/// capability (read or write) is already durably held by the local
/// `iroh-docs` store from whatever import originally granted it.
const ROOT_NAMESPACE_FILE: &str = ".iroh-root-namespace";
const IROH_SERVICES_API_KEY_FILE: &str = "iroh_api_key.txt";
// Authenticated relay for iroh-services: the auth token minted from this
// sidecar's own iroh_api_key.txt is attached to this one relay URL (see
// bind_endpoint_with_services), not layered onto the default n0 relay map.
const IROH_SERVICES_RELAY_URL: &str = "https://ervr76tpngmrs5erx.usw1.relay.iroh-svc.com";
const DATA_DIR_ENV: &str = "DATA_DIR";
const LISTEN_ENV: &str = "BOTTOM_UP_LISTEN";
const PATH_PREFIX_ENV: &str = "BOTTOM_UP_PATH_PREFIX";
const ROOT_TICKET_ENV: &str = "BOTTOM_UP_ROOT_TICKET";
const SLEEP_AWARE_SYNC_ENV: &str = "BOTTOM_UP_SLEEP_AWARE_SYNC";
// Local installs only (see "Per-app browser origins" below): serve each app
// on its own http://<app>.localhost:<port> origin. Never set on a
// reverse-proxied public sidecar - it also gates the chassis wallet.
const APP_ORIGINS_ENV: &str = "BOTTOM_UP_APP_ORIGINS";
// "0" turns the chassis wallet off even with per-app origins on.
const WALLET_ENV: &str = "BOTTOM_UP_WALLET";
// "keychain" (macOS default) or "file" (a 0600 key file in DATA_DIR - no
// better than DATA_DIR's own protection; for tests and non-macOS).
const WALLET_KEY_STORE_ENV: &str = "BOTTOM_UP_WALLET_KEY_STORE";
const IDLE_SYNC_TIMEOUT_ENV: &str = "BOTTOM_UP_IDLE_SYNC_TIMEOUT";
const CLAMSHELL_POLL_INTERVAL: Duration = Duration::from_secs(4);
const APPS_KEY_PREFIX: &str = "apps/";
/// A well-known doc key, alongside `app.collection`/`root-page.collection`/
/// `pages.collection`, holding the app's own self-declared name as plain
/// UTF-8 bytes. Written once, at doc-creation time only (see
/// `handle_doc_request`'s no-ticket branch) - never overwritten on a later
/// import or rename, so it can't flap between whatever different local
/// names different write-capable sidecars happen to call it. Read
/// best-effort (local-only, no network fetch) on import when the caller
/// supplied no explicit name, as a more meaningful default than the
/// namespace-hash fallback. Advisory only, same trust level as any other
/// doc content - unlike `apps/<name>`'s proof-of-possession binding, this
/// carries no cryptographic claim on the name.
const APP_NAME_KEY: &str = "name";
/// A well-known doc key, same posture as `APP_NAME_KEY`: presence of any
/// non-empty value means this app's own document has a `topics/`-style
/// child-document directory worth proactively watching (see
/// `spawn_topics_watch_once`) - i.e. it wants the same eager, permanent
/// discovery `BOTTOM_UP_WATCH_TOPICS` used to grant only to a hardcoded,
/// per-process namespace list, set identically on every sidecar by hand.
/// Self-declared and advisory; a fleet member discovers it automatically
/// via the same apps/ registry pipeline that already carries names and
/// descriptions, so a newly-published topic-bearing app needs no
/// launch-config change on any sidecar to be picked up.
const TOPICS_WATCH_KEY: &str = "topics.watch";
const TOPICS_KEY_PREFIX: &str = "topics/";
/// Self-declared key on a generated app's own document holding a private
/// chat topic this app minted for itself (see `mint_private_chat_topic`) -
/// a `{namespace, secret}` pointer, not a `NamespaceDirectoryEntry`. Every
/// future copy of this same *imported* document (same synced namespace,
/// wherever it ends up) sees this key for free via ordinary doc sync, and
/// its own client-side code can read it back to join the exact same
/// private chat - no publish step, no chat.js, no administration-topic
/// request, and it works identically whether the app is ever published or
/// stays merely Imported. See `PrivateChatTopicPointer` for why this stores
/// a raw secret instead of a ticket.
const PRIVATE_CHAT_TOPIC_KEY: &str = "chat.private-topic";
const PRESENCE_KEY_PREFIX: &str = "presence/";
// Every tick, run_presence_once writes a fresh PresenceEntry{last_seen_ms}
// under this sidecar's own key - a new content hash every time, since the
// timestamp always differs - and every other sidecar's live-sync engine
// then re-fetches it via ensure_local. At 60s this was measured (2026-09-06,
// via the new /stats-chart.html transport history) as a precise, permanent
// ~250-300KB direct-channel burst every 60 seconds across the fleet, purely
// from heartbeat churn. Presence's only real consumers (PresenceState's
// candidates/failed_at maps in run_presence_once) just need "has a newer
// heartbeat shown up since the last failed dial" - they don't need
// minute-level resolution. Widened 5x to collapse that steady-state
// chatter; lower this again only if 5 minutes proves too slow to notice a
// newly-appeared peer.
const PRESENCE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(300);
// How long startup waits for the iroh-services relay before carrying on
// without it (see bind_endpoint_with_services).
const IROH_SERVICES_ONLINE_TIMEOUT: Duration = Duration::from_secs(30);
// Fixed-cadence transport-rate sampling for the /stats.json history buffer,
// independent of how often (or whether) anything actually polls /stats.json
// - see spawn_transport_sampler.
const TRANSPORT_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
// 10s * 360 = 1 hour of history retained.
const TRANSPORT_HISTORY_CAPACITY: usize = 360;
const MAX_HOST_BODY_BYTES: usize = 8 * 1024 * 1024;
const HOST_READ_TIMEOUT: Duration = Duration::from_secs(10);
const HOST_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HOST_MAX_CONCURRENT_CONNECTIONS: usize = 256;
// How long download_hash will wait for *any* progress event (not just bytes -
// a TryProvider/ProviderFailed cycling through candidates counts as alive)
// before treating a blob fetch as stalled. iroh-blobs' own downloader has no
// such bound: a fetch whose providers are all unreachable can otherwise sit
// in its progress stream forever, silently starving whatever task called it
// (a namespace's own live-sync setup, presence's per-tick merge loop, or an
// HTTP handler serving content on demand) - see the comment on
// `pause_presence` for a real, already-documented case of exactly this.
const ON_DEMAND_STALL_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_APP_COLLECTION_HASH: &str =
    "55fdcd9242b25a2b8ae9943e32407995ba5adffcbd030595f1e7d41009bde0c4";
const DEFAULT_CKEDITOR_HASH: &str =
    "7fdc9cbd4e91adea8315239a3cbc61a5367a06a8c180f3480f57846dbaab575b";
// Reserved so a registered document can never shadow a fixed top-level route
// (those are matched before the by-name lookup, so a colliding name would
// just be permanently unreachable rather than causing a conflict).
const RESERVED_DOCUMENT_NAMES: [&str; 5] = [
    "stats.json",
    "stats-chart.html",
    "doc",
    "documents",
    "apps",
];

static APP_STATS: OnceLock<Arc<AppStats>> = OnceLock::new();

/// External mount prefix (e.g. "/apps" when reverse-proxied under
/// nobody.news/apps/), used only for the handful of absolute URLs this
/// server generates itself (redirect Location headers, landing-page links).
/// Client-side JS never needs this - it resolves everything relative to
/// window.location.href, which already reflects whatever prefix the proxy
/// exposed it under.
static PATH_PREFIX: OnceLock<String> = OnceLock::new();

fn path_prefix() -> &'static str {
    PATH_PREFIX.get().map(String::as_str).unwrap_or("")
}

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

fn spawn_provider_live_sync(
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

async fn supervise_provider_live_sync(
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
const NAMESPACE_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const NAMESPACE_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Process-wide "last locally requested at" per namespace, driving the idle
/// sweep below. Deliberately a separate map from `SyncRegistry` rather than
/// folded into it: this tracks *why* a namespace should keep syncing (local
/// request activity), while `SyncRegistry` tracks *whether* it currently is
/// - a namespace kept alive only by a peer syncing through it (the
/// vendor-patched `iroh-docs` lazy-reactivate path, which never touches this
/// map at all) has no local request activity to record.
static NAMESPACE_ACTIVITY: OnceLock<StdMutex<HashMap<String, Instant>>> = OnceLock::new();

fn namespace_activity() -> &'static StdMutex<HashMap<String, Instant>> {
    NAMESPACE_ACTIVITY.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn record_namespace_request(namespace: &str) {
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
static LAST_LOCAL_ACTIVITY: OnceLock<StdMutex<Instant>> = OnceLock::new();

fn last_local_activity() -> &'static StdMutex<Instant> {
    LAST_LOCAL_ACTIVITY.get_or_init(|| StdMutex::new(Instant::now()))
}

fn record_global_activity() {
    *last_local_activity()
        .lock()
        .expect("last local activity lock poisoned") = Instant::now();
}

/// Level-triggered companion to `spawn_sleep_aware_sync_guard`'s pause: set
/// true for as long as the lid stays closed (or the idle timeout stays
/// tripped), not just on the closed/open edge. `ensure_namespace_syncing`
/// checks this before reactivating anything, so a request that sneaks in
/// mid-sleep (e.g. during a brief macOS dark-wake) can't respawn a
/// live-sync task the guard already tore down - without this, such a
/// respawn runs unsupervised until its own wall-clock-gap check kills it,
/// which repeats every dark-wake cycle for as long as the lid stays shut.
static SLEEP_PAUSED: AtomicBool = AtomicBool::new(false);

fn is_sleep_paused() -> bool {
    SLEEP_PAUSED.load(Ordering::Relaxed)
}

fn set_sleep_paused(paused: bool) {
    SLEEP_PAUSED.store(paused, Ordering::Relaxed);
}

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
// without a connected home relay - an offline node gains nothing from
// restarting. The backoff keeps a node that's genuinely alone from churning.
const SELF_RESTART_ENV: &str = "BOTTOM_UP_SELF_RESTART";
const SELF_RESTART_STATE_FILE: &str = "self_restart_count";
const SELF_RESTART_BASE_ISOLATION: Duration = Duration::from_secs(10 * 60);
const SELF_RESTART_MAX_ISOLATION: Duration = Duration::from_secs(6 * 60 * 60);
const SELF_RESTART_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

struct RootIsolation {
    since: Option<Instant>,
    forced_reactivations: u32,
}

static ROOT_ISOLATION: StdMutex<RootIsolation> = StdMutex::new(RootIsolation {
    since: None,
    forced_reactivations: 0,
});
static SELF_RESTART_COUNT: AtomicU32 = AtomicU32::new(0);
static SELF_RESTART_STATE_PATH: OnceLock<PathBuf> = OnceLock::new();
static SELF_RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);

fn self_restart_notify() -> &'static tokio::sync::Notify {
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
fn self_restart_supervisor() -> Option<String> {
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

async fn load_self_restart_state(data_dir: &Path) {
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

fn self_restart_isolation_threshold(count: u32) -> Duration {
    SELF_RESTART_BASE_ISOLATION
        .checked_mul(1u32.checked_shl(count).unwrap_or(u32::MAX))
        .unwrap_or(SELF_RESTART_MAX_ISOLATION)
        .min(SELF_RESTART_MAX_ISOLATION)
}

fn reset_root_isolation() {
    let mut isolation = ROOT_ISOLATION.lock().expect("root isolation lock poisoned");
    isolation.since = None;
    isolation.forced_reactivations = 0;
}

/// Starts the isolation clock on the first empty observation; any neighbor
/// at all clears it and the self-restart backoff along with it.
fn note_root_neighbor_count(count: usize) {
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

fn note_forced_root_reactivation() {
    ROOT_ISOLATION
        .lock()
        .expect("root isolation lock poisoned")
        .forced_reactivations += 1;
}

fn self_restart_reason(endpoint: &Endpoint) -> Option<String> {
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
async fn request_self_restart(reason: String) {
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
fn ensure_namespace_syncing(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    namespace: &str,
) {
    record_namespace_request(namespace);
    record_global_activity();
    if sync_registry().is_running(namespace) {
        return;
    }
    if is_sleep_paused() {
        return;
    }
    let snapshot = provider_snapshot(provider);
    let Some(document) = snapshot.doc_namespace.get(namespace) else {
        return;
    };
    println!("namespace {namespace} requested while idle, reactivating live sync");
    spawn_provider_live_sync(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        gossip.clone(),
        presence_peers.clone(),
        namespace.to_string(),
        document.read_ticket.clone(),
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
/// keep that map from accumulating stale entries.
///
/// Shared between `spawn_namespace_idle_sweep` (one namespace, on its own
/// idle timeout) and the sleep-aware pause action (every namespace, all at
/// once, on a lid-close or global-idle trigger) - same teardown, different
/// callers deciding when it applies.
async fn graceful_stop_namespace(namespace: &str, log_prefix: &str) {
    if let Some(SyncTaskHandle { join, stop }) = sync_registry().take_for_graceful_stop(namespace)
    {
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
}

fn spawn_transport_sampler(stats: Arc<AppStats>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TRANSPORT_SAMPLE_INTERVAL);
        loop {
            tick.tick().await;
            stats.record_transport_sample();
        }
    });
}

fn spawn_namespace_idle_sweep() {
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
                graceful_stop_namespace(&namespace, "namespace idle sweep").await;
                println!(
                    "namespace idle sweep: torn down {namespace} after {}s idle",
                    NAMESPACE_IDLE_TIMEOUT.as_secs()
                );
            }
        }
    });
}

/// Reads the current lid state via `ioreg`, the same live property backing
/// `pmset -g log`'s own Clamshell Sleep entries. Returns `None` (rather than
/// a default) on any failure to read or parse it - a Mac with no clamshell,
/// or a transient shell-out failure, should leave the caller's last-known
/// state alone rather than be silently treated as "open".
async fn read_clamshell_closed() -> Option<bool> {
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
async fn pause_all_namespaces() -> Vec<String> {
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
fn resume_all_namespaces(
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
async fn pause_presence() {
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
fn spawn_sleep_aware_sync_guard(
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

async fn run_provider_live_sync_once(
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
async fn sync_provider_doc_current_entries_once(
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
async fn sync_provider_doc_current_entries(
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

async fn sync_provider_doc_index_entry(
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
