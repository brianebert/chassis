use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::ErrorKind,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use iroh::{
    endpoint::presets, endpoint::RemoteInfo, protocol::Router as IrohRouter, Endpoint, EndpointAddr,
};
use iroh::{EndpointId, SecretKey, Signature};
use iroh_blobs::{
    api::downloader::{DownloadProgressItem, Shuffled},
    format::collection::Collection,
    hashseq::HashSeq,
    store::fs::FsStore,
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
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout, Duration};

const STORE_DIR: &str = ".iroh-blobs";
const DOCS_DIR: &str = ".iroh-docs";
const RECEIVER_DIR: &str = ".iroh-receiver";
const ENDPOINT_KEY_FILE: &str = ".iroh-endpoint.key";
const PROVIDER_INFO_FILE: &str = ".iroh-doc-index-provider.json";
const IROH_SERVICES_API_KEY_FILE: &str = "iroh_api_key.txt";
const DATA_DIR_ENV: &str = "DATA_DIR";
const LISTEN_ENV: &str = "BOTTOM_UP_LISTEN";
const PATH_PREFIX_ENV: &str = "BOTTOM_UP_PATH_PREFIX";
const WATCH_TOPICS_ENV: &str = "BOTTOM_UP_WATCH_TOPICS";
const ROOT_TICKET_ENV: &str = "BOTTOM_UP_ROOT_TICKET";
const SLEEP_AWARE_SYNC_ENV: &str = "BOTTOM_UP_SLEEP_AWARE_SYNC";
const IDLE_SYNC_TIMEOUT_ENV: &str = "BOTTOM_UP_IDLE_SYNC_TIMEOUT";
const CLAMSHELL_POLL_INTERVAL: Duration = Duration::from_secs(4);
const APPS_KEY_PREFIX: &str = "apps/";
const TOPICS_KEY_PREFIX: &str = "topics/";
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
const DEFAULT_APP_COLLECTION_HASH: &str =
    "55fdcd9242b25a2b8ae9943e32407995ba5adffcbd030595f1e7d41009bde0c4";
const DEFAULT_ROOT_PAGE_COLLECTION_HASH: &str =
    "7973548a44d175ffa241819065c515606cfab38638d072e512a0d18c48a7f1aa";
const DEFAULT_PAGES_COLLECTION_HASH: &str =
    "b50fbd6bfab138088aee076f13afee1b08d896fb4ff8308016cec2e980047aa2";
const DEFAULT_CKEDITOR_HASH: &str =
    "7fdc9cbd4e91adea8315239a3cbc61a5367a06a8c180f3480f57846dbaab575b";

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

/// Process-wide map of namespace -> the JoinHandle for its supervised live-sync
/// task, so a later deletion (a topic removed from its directory) can
/// `.abort()` it instead of leaving it running forever.
///
/// This originally also held a hash -> EndpointId "who delivered this entry"
/// hint for `ensure_local` to try before falling back to a namespace's
/// ticket-derived peer list. Dropped after checking iroh-docs' own source:
/// every namespace bottom_up opens uses the default `DownloadPolicy`
/// (`EverythingExcept([])` - fetch all content, from whoever reported it),
/// which already auto-downloads content from the reporting peer for both
/// live gossip inserts and full backfill sync, before any of bottom_up's own
/// code runs. Confirmed by testing across two independent processes: the
/// hinted fetch path never engaged (content was already local by the time it
/// was read) even without it. What a hint map would still add - retrying a
/// specific peer after their reported-Complete auto-download attempt fails
/// transiently - was judged too narrow to justify the complexity.
/// A supervised live-sync task plus the graceful-stop channel that lets the
/// idle sweep (see `spawn_namespace_idle_sweep`) ask it to call `doc.leave()`
/// and exit cleanly, instead of the abrupt `JoinHandle::abort()` used for
/// outright namespace removal (a topic deleted from its directory) - abort()
/// interrupts the task at whatever await point it's at, with no chance to run
/// its own `doc.leave()` cleanup, which would leave `iroh-docs`' engine-level
/// state (gossip subscription, perpetual shuffle timer) running forever
/// regardless of whether this process's own supervising task is alive.
struct SyncTaskHandle {
    join: tokio::task::JoinHandle<()>,
    stop: tokio::sync::oneshot::Sender<()>,
}

struct SyncRegistry {
    tasks: StdMutex<HashMap<String, SyncTaskHandle>>,
}

impl SyncRegistry {
    fn new() -> Self {
        Self {
            tasks: StdMutex::new(HashMap::new()),
        }
    }

    fn register_task(
        &self,
        namespace: String,
        join: tokio::task::JoinHandle<()>,
        stop: tokio::sync::oneshot::Sender<()>,
    ) {
        let mut tasks = self.tasks.lock().expect("sync registry task lock poisoned");
        if let Some(previous) = tasks.insert(namespace, SyncTaskHandle { join, stop }) {
            previous.join.abort();
        }
    }

    fn abort_task(&self, namespace: &str) {
        if let Some(entry) = self
            .tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .remove(namespace)
        {
            entry.join.abort();
        }
    }

    /// True if a live-sync task is currently registered and hasn't already
    /// finished on its own (in which case it's pruned here rather than left
    /// as a stale entry).
    fn is_running(&self, namespace: &str) -> bool {
        let mut tasks = self.tasks.lock().expect("sync registry task lock poisoned");
        match tasks.get(namespace) {
            Some(entry) if !entry.join.is_finished() => true,
            Some(_) => {
                tasks.remove(namespace);
                false
            }
            None => false,
        }
    }

    /// Removes a task from the registry for a graceful stop, handing
    /// ownership of both halves to the caller - unlike `abort_task`, this
    /// doesn't kill the task itself, it just stops tracking it so the caller
    /// can signal it and await its own clean exit.
    fn take_for_graceful_stop(&self, namespace: &str) -> Option<SyncTaskHandle> {
        self.tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .remove(namespace)
    }

    /// Snapshot of every namespace with a currently-registered live-sync
    /// task, for the sleep-aware pause action to stop all of them at once
    /// (as opposed to `is_running`'s single-namespace check).
    fn running_namespaces(&self) -> Vec<String> {
        self.tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .keys()
            .cloned()
            .collect()
    }
}

static SYNC_REGISTRY: OnceLock<SyncRegistry> = OnceLock::new();

fn sync_registry() -> &'static SyncRegistry {
    SYNC_REGISTRY.get_or_init(SyncRegistry::new)
}

/// In-memory replacement for the host's use of `ProviderInfo`. The struct
/// itself is unchanged and still doubles as the on-disk format for the
/// standalone receiver CLI tools (`import_doc_index`,
/// `watch_namespace_directory_command`) - those remain file-backed via
/// `load_provider_info`/`persist_provider_info`, since they're one-shot
/// processes with their own store, not the long-running host's request
/// path. The host itself no longer touches disk for this at all: its
/// registry is populated reactively (by `/import`, by the existing chat
/// topics/ directory watch, and by the apps/ root-document watch) and read
/// fresh per request from this shared handle instead of being reloaded from
/// a JSON file on every request.
type SharedProviderInfo = Arc<std::sync::RwLock<ProviderInfo>>;

fn provider_snapshot(provider: &SharedProviderInfo) -> ProviderInfo {
    provider.read().expect("provider lock poisoned").clone()
}

fn update_provider<R>(provider: &SharedProviderInfo, f: impl FnOnce(&mut ProviderInfo) -> R) -> R {
    f(&mut provider.write().expect("provider lock poisoned"))
}

/// EndpointIds of other sidecars seen in the root document's `presence/`
/// prefix (see `supervise_presence`). Used as a fallback bootstrap source for
/// every namespace's own live-sync task, alongside whatever a namespace's own
/// DocTicket embeds - critical for a namespace's own origin sidecar, whose
/// stored ticket can end up listing no one but itself (self-fetched via
/// `/import`, see vendor/README-patch.md's iroh-gossip incident writeup),
/// leaving it with no other way to learn a real peer address to dial after a
/// restart. Empty and never populated when `BOTTOM_UP_ROOT_TICKET` isn't set
/// - purely additive, doesn't change behavior for a sidecar not opted into
/// the root document.
///
/// Deliberately no time-based staleness cutoff: an EndpointId doesn't expire
/// just because its heartbeat is old, and a node's own liveness is exactly as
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
#[derive(Default)]
struct PresenceState {
    candidates: HashMap<EndpointId, u64>,
    failed_at: HashMap<EndpointId, u64>,
}

type SharedPresencePeers = Arc<std::sync::RwLock<PresenceState>>;

/// Removes `id` from the presence candidate list after a real dial attempt
/// against it has failed, recording the exact `last_seen_ms` value that
/// attempt was made against so a later, strictly newer heartbeat for the same
/// id can lift the suppression (see `PresenceState`, `run_presence_once`).
/// A no-op if `id` isn't currently a presence candidate at all (e.g. it came
/// from the namespace's own ticket instead).
fn mark_presence_dial_failed(presence_peers: &SharedPresencePeers, id: EndpointId) {
    let mut state = presence_peers.write().expect("presence peers lock poisoned");
    if let Some(last_seen_ms) = state.candidates.remove(&id) {
        state.failed_at.insert(id, last_seen_ms);
    }
}

#[derive(Serialize, Deserialize)]
struct PresenceEntry {
    last_seen_ms: u64,
}

/// Namespaces named in `BOTTOM_UP_WATCH_TOPICS` (`targets`) whose topics/
/// directory watch should be spawned the moment the namespace becomes known
/// - whichever happens first: it's already in `ProviderInfo` at startup (a
/// sidecar with a persisted provider-info file), or the apps/ root-document
/// watch discovers it later (a sidecar relying purely on root-document
/// discovery, with nothing in `ProviderInfo` yet at the moment `main` used to
/// check it once and give up). `spawned` guards against double-spawning if
/// both paths reach the same namespace.
struct TopicsWatchConfig {
    targets: HashSet<String>,
    spawned: StdMutex<HashSet<String>>,
}

type SharedTopicsWatchConfig = Arc<TopicsWatchConfig>;

fn spawn_topics_watch_once(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    topics_watch: &SharedTopicsWatchConfig,
    namespace: &str,
    read_ticket: String,
) {
    if !topics_watch.targets.contains(namespace) {
        return;
    }
    {
        let mut spawned = topics_watch
            .spawned
            .lock()
            .expect("topics watch spawned-set lock poisoned");
        if !spawned.insert(namespace.to_string()) {
            return;
        }
    }
    println!("watching {namespace}/{TOPICS_KEY_PREFIX} for topics");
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
    let root_hash = Hash::from_str(
        args.get(1)
            .map(String::as_str)
            .unwrap_or(DEFAULT_ROOT_PAGE_COLLECTION_HASH),
    )
    .context("parsing root page collection hash")?;
    let pages_hash = Hash::from_str(
        args.get(2)
            .map(String::as_str)
            .unwrap_or(DEFAULT_PAGES_COLLECTION_HASH),
    )
    .context("parsing pages collection hash")?;
    let listen = args.get(3).map(String::as_str).unwrap_or("127.0.0.1:4939");
    verify_collection(store, app_hash, "presenter app").await?;
    verify_collection(store, root_hash, "presenter root page").await?;
    verify_collection(store, pages_hash, "presenter pages").await?;
    // Every hash this handler can be asked to serve is already verified local
    // above, so this endpoint never needs to fetch anything over the network;
    // it exists only to satisfy route_presenter_request's signature.
    let endpoint = Endpoint::builder(presets::N0)
        .bind()
        .await
        .context("binding presenter endpoint")?;
    let listener = TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    println!("presenting collection-native TSS at http://{listen}/tss/");
    println!("app collection hash: {app_hash}");
    println!("root page collection hash: {root_hash}");
    println!("pages collection hash: {pages_hash}");
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(error) = handle_presenter_request(
                    store, &endpoint, app_hash, root_hash, pages_hash, stream,
                )
                .await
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

async fn serve_document_host(repo_root: &Path, listen: &'static str) -> Result<()> {
    println!("opening bottom_up filesystem blob store");
    let bottom_up_dir = runtime_dir(repo_root);
    let store = FsStore::load(bottom_up_dir.join(STORE_DIR))
        .await
        .context("opening bottom_up filesystem blob store")?;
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
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    println!("document host endpoint id: {}", endpoint.id());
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
    // Distinguished by listen address, not a fixed literal: iroh-services
    // doesn't enforce name uniqueness server-side, so every sidecar that had
    // telemetry enabled under the old "bottom-up-host" constant would
    // register as the same logical endpoint, collapsing to one entry on the
    // metrics dashboard regardless of how many processes were actually
    // reporting.
    let _services_client =
        start_iroh_services_client(&bottom_up_dir, &endpoint, &format!("bottom-up-host-{listen}"))
            .await?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip.clone())
        .await
        .context("spawning Iroh docs protocol")?;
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
        .spawn();
    let provider: SharedProviderInfo = Arc::new(std::sync::RwLock::new(ProviderInfo::default()));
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
    // Opt-in: for each listed namespace, watch its "topics/" entries for
    // child documents to discover and sync - in this same process, sharing
    // this same store/endpoint/docs, so anything discovered is immediately
    // usable by the HTTP handlers below. Empty by default; doesn't change
    // behavior unless configured.
    //
    // A named namespace might already be in `info` (a sidecar with a
    // persisted provider-info file) or might not become known until the
    // apps/ root-document watch discovers it later (a sidecar relying purely
    // on root-document discovery, set up below) - `topics_watch` is a shared
    // target list plus already-spawned guard, checked from both places via
    // `spawn_topics_watch_once`, so whichever path learns the namespace
    // first spawns its watch exactly once. Previously this only checked
    // `info` here, synchronously, before the apps/ watch below had any
    // chance to run - so a root-document-only sidecar (nothing in `info` at
    // this point) always lost that race and never watched its topics at all.
    let topics_watch: SharedTopicsWatchConfig = Arc::new(TopicsWatchConfig {
        targets: std::env::var(WATCH_TOPICS_ENV)
            .ok()
            .map(|watch_list| {
                watch_list
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        spawned: StdMutex::new(HashSet::new()),
    });
    for directory_namespace in &topics_watch.targets {
        if let Some(document) = info.doc_namespace.get(directory_namespace) {
            spawn_topics_watch_once(
                &store,
                &endpoint,
                &docs,
                &presence_peers,
                &provider,
                &topics_watch,
                directory_namespace,
                document.read_ticket.clone(),
            );
        }
    }
    // Opt-in, mirrors BOTTOM_UP_WATCH_TOPICS above: joins a shared "root"
    // document and watches its "apps/" prefix for {namespace, read_ticket,
    // proof} pointers, each proving (via a signature only the app's own
    // write-secret holder could produce) that its publisher held write
    // access to the named app - without that secret ever appearing in the
    // (potentially broadly-readable) root document itself. Absent by
    // default; doesn't change behavior unless configured.
    let mut root_namespace: Option<iroh_docs::NamespaceId> = None;
    let mut root_presence_args: Option<(iroh_docs::NamespaceId, String, Vec<EndpointAddr>)> = None;
    if let Ok(root_ticket_text) = std::env::var(ROOT_TICKET_ENV) {
        let root_ticket =
            DocTicket::from_str(&root_ticket_text).context("parsing BOTTOM_UP_ROOT_TICKET")?;
        let root_can_write = matches!(root_ticket.capability, Capability::Write(_));
        let namespace = root_ticket.capability.id();
        let root_ticket_nodes = root_ticket.nodes.clone();
        let root_doc = docs.import(root_ticket).await.context("joining root document")?;
        root_doc
            .start_sync(
                refreshed_sync_peers(
                    &endpoint,
                    &merged_peer_addrs(&root_ticket_nodes, &presence_peers, endpoint.id()),
                    Some(&presence_peers),
                )
                .await,
            )
            .await
            .context("starting root document sync")?;
        root_namespace = Some(namespace);
        println!("joined root document {namespace} (write: {root_can_write})");
        tokio::spawn(supervise_apps_directory(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            presence_peers.clone(),
            provider.clone(),
            topics_watch.clone(),
            namespace,
            root_ticket_text.clone(),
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
            root_ticket_text.clone(),
            root_ticket_nodes.clone(),
            presence_peers.clone(),
        );
        root_presence_args = Some((namespace, root_ticket_text, root_ticket_nodes));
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
    // it's importing a topic (chat.js, via /import's topic form field) skip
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
    // (and Apache in front of the HTTP /import endpoint gives up first at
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
                    &downloader,
                    &provider_ids,
                    page_name,
                    *page_hash,
                    BlobFormat::Raw,
                    BlobFormat::HashSeq,
                )
                .await?;
                let page_collection = load_downloaded_collection(
                    store, &downloader, &provider_ids, page_name, *page_hash,
                )
                .await
                .with_context(|| format!("loading {page_name} collection"))?;
                for (entry_name, hash) in collection_entries(&page_collection) {
                    if entry_name == "presentation.html" || entry_name.starts_with("images::") {
                        download_hash(
                            store,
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

fn is_document_edit_path(path: &str) -> bool {
    matches!(
        path,
        "/save-page"
            | "/add-child-page"
            | "/link-page"
            | "/unlink-page"
            | "/delete-page"
            | "/rename-page"
    )
}

async fn build_document_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    endpoint: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    match endpoint {
        "/save-page" => build_save_page_mutation(store, pages_collection_hash, body).await,
        "/add-child-page" => {
            build_add_child_page_mutation(store, pages_collection_hash, body).await
        }
        "/link-page" => build_link_page_mutation(store, pages_collection_hash, body).await,
        "/unlink-page" => {
            build_unlink_page_mutation(store, pages_collection_hash, body, false).await
        }
        "/delete-page" => build_delete_page_mutation(store, pages_collection_hash, body).await,
        "/rename-page" => build_rename_page_mutation(store, pages_collection_hash, body).await,
        _ => anyhow::bail!("unknown document edit endpoint {endpoint}"),
    }
}

async fn build_save_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    let request: SavePageRequest =
        serde_json::from_slice(body).context("parsing save page request")?;
    if request.path.is_empty() {
        anyhow::bail!("save request path is empty");
    }
    let mut changed_pages = Vec::new();
    let leaf = request.path.last().context("save request path is empty")?;
    let leaf_old_hash = Hash::from_str(&request.page_hash).context("parsing edited page hash")?;
    if leaf.hash != request.page_hash {
        anyhow::bail!("save request path leaf does not match page_hash");
    }
    let presentation_hash = add_raw_blob(
        store,
        Bytes::from(request.html.into_bytes()),
        "presentation.html",
    )
    .await?;
    let leaf_new_hash =
        rebuild_page_collection(store, leaf_old_hash, Some(presentation_hash), None)
            .await
            .context("rebuilding edited page collection")?;
    changed_pages.push(PageHashChange {
        name: nonempty_name(&leaf.name, &request.page_name),
        old_hash: leaf_old_hash,
        new_hash: leaf_new_hash,
    });

    let mut child_name = nonempty_name(&leaf.name, &request.page_name);
    let mut child_new_hash = leaf_new_hash;
    for parent in request.path[..request.path.len() - 1].iter().rev() {
        let parent_old_hash =
            Hash::from_str(&parent.hash).context("parsing parent page collection hash")?;
        let parent_new_hash = rebuild_page_collection(
            store,
            parent_old_hash,
            None,
            Some((&child_name, child_new_hash)),
        )
        .await
        .with_context(|| format!("rebuilding parent page collection {}", parent.name))?;
        changed_pages.push(PageHashChange {
            name: parent.name.clone(),
            old_hash: parent_old_hash,
            new_hash: parent_new_hash,
        });
        child_name = parent.name.clone();
        child_new_hash = parent_new_hash;
    }

    let root_page_hash = child_new_hash;
    let pages_hash = rebuild_pages_collection(
        store,
        Hash::from_str(pages_collection_hash).context("parsing pages collection hash")?,
        &changed_pages,
    )
    .await
    .context("rebuilding pages collection")?;
    let mut path = request.path.clone();
    for row in &mut path {
        if let Some(change) = changed_pages
            .iter()
            .find(|change| row.hash == change.old_hash.to_string() || row.name == change.name)
        {
            row.hash = change.new_hash.to_string();
        }
    }
    Ok(DocumentMutation {
        root_page_hash,
        pages_hash,
        response: SavePageResponse {
            page_collection_hash: leaf_new_hash.to_string(),
            root_page_collection_hash: root_page_hash.to_string(),
            pages_collection_hash: pages_hash.to_string(),
            path,
        },
    })
}

async fn build_add_child_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    let request: NamedPathRequest =
        serde_json::from_slice(body).context("parsing add child page request")?;
    validate_page_name(&request.name)?;
    let parent = request.path.last().context("add request path is empty")?;
    let parent_old_hash = Hash::from_str(&parent.hash).context("parsing parent page hash")?;
    let new_page_hash = create_empty_page_collection(store, &request.name).await?;
    let (root_page_hash, mut path, changed_pages) = rebuild_path_after_current_page_change(
        store,
        &request.path,
        parent_old_hash,
        rebuild_page_collection_with_children(
            store,
            parent_old_hash,
            None,
            &[(request.name.clone(), new_page_hash)],
            &[],
        )
        .await
        .context("rebuilding parent with new child")?,
    )
    .await?;
    let pages_hash = rebuild_pages_collection_edits(
        store,
        Hash::from_str(pages_collection_hash).context("parsing pages collection hash")?,
        &changed_pages,
        &[PageIndexEdit::upsert(&request.name, new_page_hash)],
    )
    .await?;
    path.push(PagePathEntry {
        name: request.name.clone(),
        hash: new_page_hash.to_string(),
    });
    Ok(DocumentMutation::new(
        new_page_hash,
        root_page_hash,
        pages_hash,
        path,
    ))
}

async fn build_link_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    let request: LinkPageRequest =
        serde_json::from_slice(body).context("parsing link page request")?;
    validate_page_name(&request.name)?;
    let linked_hash = Hash::from_str(&request.hash).context("parsing linked page hash")?;
    load_collection(store, linked_hash, "linked page")
        .await
        .context("linked page collection is not local")?;
    let parent = request.path.last().context("link request path is empty")?;
    let parent_old_hash = Hash::from_str(&parent.hash).context("parsing parent page hash")?;
    let parent_new_hash = rebuild_page_collection_with_children(
        store,
        parent_old_hash,
        None,
        &[(request.name.clone(), linked_hash)],
        &[],
    )
    .await
    .context("rebuilding parent with linked child")?;
    let (root_page_hash, mut path, changed_pages) = rebuild_path_after_current_page_change(
        store,
        &request.path,
        parent_old_hash,
        parent_new_hash,
    )
    .await?;
    let pages_hash = rebuild_pages_collection_edits(
        store,
        Hash::from_str(pages_collection_hash).context("parsing pages collection hash")?,
        &changed_pages,
        &[PageIndexEdit::upsert(&request.name, linked_hash)],
    )
    .await?;
    path.push(PagePathEntry {
        name: request.name.clone(),
        hash: linked_hash.to_string(),
    });
    Ok(DocumentMutation::new(
        linked_hash,
        root_page_hash,
        pages_hash,
        path,
    ))
}

async fn build_unlink_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
    remove_from_index: bool,
) -> Result<DocumentMutation> {
    let request: NamedPathRequest =
        serde_json::from_slice(body).context("parsing unlink page request")?;
    validate_page_name(&request.name)?;
    let parent = request
        .path
        .last()
        .context("unlink request path is empty")?;
    let parent_old_hash = Hash::from_str(&parent.hash).context("parsing parent page hash")?;
    let current = load_collection(store, parent_old_hash, "parent")
        .await
        .context("loading parent collection")?;
    let removed_hash = collection_hash_by_name(&current, &format!("child::{}", request.name))
        .context("parent has no child with that name")?;
    let parent_new_hash = rebuild_page_collection_with_children(
        store,
        parent_old_hash,
        None,
        &[],
        &[request.name.clone()],
    )
    .await
    .context("rebuilding parent without child")?;
    let (root_page_hash, path, changed_pages) = rebuild_path_after_current_page_change(
        store,
        &request.path,
        parent_old_hash,
        parent_new_hash,
    )
    .await?;
    let page_edits = if remove_from_index {
        vec![PageIndexEdit::remove(&request.name, removed_hash)]
    } else {
        Vec::new()
    };
    let pages_hash = rebuild_pages_collection_edits(
        store,
        Hash::from_str(pages_collection_hash).context("parsing pages collection hash")?,
        &changed_pages,
        &page_edits,
    )
    .await?;
    Ok(DocumentMutation::new(
        parent_new_hash,
        root_page_hash,
        pages_hash,
        path,
    ))
}

async fn build_delete_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    let request: DeletePageRequest =
        serde_json::from_slice(body).context("parsing delete page request")?;
    if request.path.len() < 2 {
        anyhow::bail!("the root page cannot be deleted");
    }
    let leaf = request
        .path
        .last()
        .context("delete request path is empty")?;
    if leaf.hash != request.hash {
        anyhow::bail!("delete request path leaf does not match hash");
    }
    let parent_path = request.path[..request.path.len() - 1].to_vec();
    let unlink = NamedPathRequest {
        path: parent_path,
        name: leaf.name.clone(),
    };
    build_unlink_page_mutation(
        store,
        pages_collection_hash,
        &serde_json::to_vec(&unlink).context("encoding unlink request")?,
        true,
    )
    .await
}

async fn build_rename_page_mutation(
    store: &FsStore,
    pages_collection_hash: &str,
    body: &[u8],
) -> Result<DocumentMutation> {
    let request: NamedPathRequest =
        serde_json::from_slice(body).context("parsing rename page request")?;
    validate_page_name(&request.name)?;
    if request.path.is_empty() {
        anyhow::bail!("rename request path is empty");
    }
    let leaf = request
        .path
        .last()
        .context("rename request path is empty")?;
    let leaf_hash = Hash::from_str(&leaf.hash).context("parsing renamed page hash")?;
    let mut path = request.path.clone();
    let previous_name = leaf.name.clone();
    path.last_mut().expect("checked non-empty").name = request.name.clone();

    let (root_page_hash, path, changed_pages) = if request.path.len() == 1 {
        (leaf_hash, path, Vec::new())
    } else {
        let parent_path = request.path[..request.path.len() - 1].to_vec();
        let parent = parent_path.last().context("rename parent path is empty")?;
        let parent_old_hash = Hash::from_str(&parent.hash).context("parsing parent page hash")?;
        let parent_new_hash = rebuild_page_collection_with_children(
            store,
            parent_old_hash,
            None,
            &[(request.name.clone(), leaf_hash)],
            &[previous_name.clone()],
        )
        .await
        .context("rebuilding parent with renamed child")?;
        let (root_hash, mut parent_new_path, changed_pages) =
            rebuild_path_after_current_page_change(
                store,
                &parent_path,
                parent_old_hash,
                parent_new_hash,
            )
            .await?;
        parent_new_path.push(PagePathEntry {
            name: request.name.clone(),
            hash: leaf_hash.to_string(),
        });
        (root_hash, parent_new_path, changed_pages)
    };
    let pages_hash = rebuild_pages_collection_edits(
        store,
        Hash::from_str(pages_collection_hash).context("parsing pages collection hash")?,
        &changed_pages,
        &[
            PageIndexEdit::remove(&previous_name, leaf_hash),
            PageIndexEdit::upsert(&request.name, leaf_hash),
        ],
    )
    .await?;
    Ok(DocumentMutation::new(
        leaf_hash,
        root_page_hash,
        pages_hash,
        path,
    ))
}

fn nonempty_name(preferred: &str, fallback: &str) -> String {
    if preferred.trim().is_empty() {
        fallback.to_string()
    } else {
        preferred.to_string()
    }
}

async fn add_raw_blob(store: &FsStore, bytes: Bytes, label: &str) -> Result<Hash> {
    let tag = store
        .add_bytes(bytes)
        .await
        .with_context(|| format!("adding {label} blob"))?;
    Ok(tag.hash)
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

async fn rebuild_page_collection(
    store: &FsStore,
    current_hash: Hash,
    presentation_hash: Option<Hash>,
    child_replacement: Option<(&str, Hash)>,
) -> Result<Hash> {
    let upserts = child_replacement
        .map(|(name, hash)| vec![(name.to_string(), hash)])
        .unwrap_or_default();
    rebuild_page_collection_with_children(store, current_hash, presentation_hash, &upserts, &[])
        .await
}

async fn rebuild_page_collection_with_children(
    store: &FsStore,
    current_hash: Hash,
    presentation_hash: Option<Hash>,
    child_upserts: &[(String, Hash)],
    child_removals: &[String],
) -> Result<Hash> {
    let current = load_collection(store, current_hash, "current page")
        .await
        .context("loading current page collection")?;
    let mut next = Collection::default();
    let mut replaced_presentation = false;
    let mut replaced_children = HashSet::new();
    let upsert_map = child_upserts
        .iter()
        .map(|(name, hash)| (name.as_str(), *hash))
        .collect::<HashMap<_, _>>();
    let removals = child_removals
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    for (name, hash) in collection_entries(&current) {
        if name == "presentation.html" {
            next.push(name, presentation_hash.unwrap_or(hash));
            replaced_presentation = true;
        } else if let Some(child_name) = name.strip_prefix("child::") {
            let child_name = child_name.to_string();
            if removals.contains(child_name.as_str()) {
                continue;
            }
            if let Some(child_hash) = upsert_map.get(child_name.as_str()) {
                next.push(name, *child_hash);
                replaced_children.insert(child_name);
            } else {
                next.push(name, hash);
            }
        } else {
            next.push(name, hash);
        }
    }
    if let Some(hash) = presentation_hash {
        if !replaced_presentation {
            next.push("presentation.html".to_string(), hash);
        }
    }
    for (child_name, child_hash) in child_upserts {
        if !replaced_children.contains(child_name) {
            next.push(format!("child::{child_name}"), *child_hash);
        }
    }
    store_collection_hash(store, next, "page").await
}

async fn create_empty_page_collection(store: &FsStore, name: &str) -> Result<Hash> {
    let html = format!("<h1>{}</h1><p></p>", escape_html(name));
    let presentation_hash = add_raw_blob(
        store,
        Bytes::from(html.into_bytes()),
        "new page presentation",
    )
    .await?;
    let mut collection = Collection::default();
    collection.push("presentation.html".to_string(), presentation_hash);
    store_collection_hash(store, collection, "new page").await
}

async fn rebuild_path_after_current_page_change(
    store: &FsStore,
    path: &[PagePathEntry],
    old_current_hash: Hash,
    new_current_hash: Hash,
) -> Result<(Hash, Vec<PagePathEntry>, Vec<PageHashChange>)> {
    if path.is_empty() {
        anyhow::bail!("request path is empty");
    }
    let current = path.last().context("request path is empty")?;
    if current.hash != old_current_hash.to_string() {
        anyhow::bail!("request path leaf does not match current page hash");
    }
    let mut changed_pages = vec![PageHashChange {
        name: current.name.clone(),
        old_hash: old_current_hash,
        new_hash: new_current_hash,
    }];
    let mut new_path = path.to_vec();
    new_path.last_mut().expect("checked non-empty").hash = new_current_hash.to_string();

    let mut child_name = current.name.clone();
    let mut child_new_hash = new_current_hash;
    for index in (0..path.len() - 1).rev() {
        let parent = &path[index];
        let parent_old_hash =
            Hash::from_str(&parent.hash).context("parsing ancestor page collection hash")?;
        let parent_new_hash = rebuild_page_collection_with_children(
            store,
            parent_old_hash,
            None,
            &[(child_name.clone(), child_new_hash)],
            &[],
        )
        .await
        .with_context(|| format!("rebuilding ancestor page collection {}", parent.name))?;
        changed_pages.push(PageHashChange {
            name: parent.name.clone(),
            old_hash: parent_old_hash,
            new_hash: parent_new_hash,
        });
        new_path[index].hash = parent_new_hash.to_string();
        child_name = parent.name.clone();
        child_new_hash = parent_new_hash;
    }
    Ok((child_new_hash, new_path, changed_pages))
}

async fn rebuild_pages_collection(
    store: &FsStore,
    pages_hash: Hash,
    changes: &[PageHashChange],
) -> Result<Hash> {
    rebuild_pages_collection_edits(store, pages_hash, changes, &[]).await
}

async fn rebuild_pages_collection_edits(
    store: &FsStore,
    pages_hash: Hash,
    changes: &[PageHashChange],
    edits: &[PageIndexEdit],
) -> Result<Hash> {
    let current = load_collection(store, pages_hash, "current pages")
        .await
        .context("loading current pages collection")?;
    let mut next = Collection::default();
    let mut applied = vec![false; changes.len()];
    for (name, hash) in collection_entries(&current) {
        if edits
            .iter()
            .any(|edit| edit.removes(&name, hash) || edit.replaces_name(&name))
        {
            continue;
        }
        let replacement = changes.iter().enumerate().find(|(_, change)| {
            name == format!("page::{}", change.name) || hash == change.old_hash
        });
        if let Some((index, change)) = replacement {
            next.push(name, change.new_hash);
            applied[index] = true;
        } else {
            next.push(name, hash);
        }
    }
    for (index, change) in changes.iter().enumerate() {
        if !applied[index] {
            next.push(format!("page::{}", change.name), change.new_hash);
        }
    }
    let existing = collection_entries(&next)
        .into_iter()
        .map(|(name, _)| name)
        .collect::<HashSet<_>>();
    for edit in edits {
        if let Some((name, hash)) = edit.upsert.as_ref() {
            let entry_name = format!("page::{name}");
            if !existing.contains(&entry_name) {
                next.push(entry_name, *hash);
            }
        }
    }
    store_collection_hash(store, next, "pages").await
}

async fn publish_document_mutation(
    store: &FsStore,
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    previous_root_page_hash: Hash,
    mutation: &DocumentMutation,
) -> Result<()> {
    set_doc_hash(
        store,
        doc,
        author,
        "last-root-page.collection",
        previous_root_page_hash,
    )
    .await?;
    set_doc_hash(
        store,
        doc,
        author,
        "root-page.collection",
        mutation.root_page_hash,
    )
    .await?;
    set_doc_hash(store, doc, author, "pages.collection", mutation.pages_hash).await
}

fn validate_page_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("page name is required");
    }
    if trimmed.eq_ignore_ascii_case("home") || trimmed.eq_ignore_ascii_case("up") {
        anyhow::bail!("page name is reserved");
    }
    if trimmed.contains("::") {
        anyhow::bail!("page name cannot contain ::");
    }
    Ok(())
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
    root_presence_args: Option<(iroh_docs::NamespaceId, String, Vec<EndpointAddr>)>,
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
async fn refreshed_sync_peers(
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
/// deduplicated by id. Presence-derived peers carry no address hints (just
/// like `refreshed_sync_peers`'s own fallback for an unknown peer) - `Docs`
/// discovery/relay resolves them by id, the same path already proven for
/// `refreshed_sync_peers`'s existing address-less `EndpointAddr::new` case.
fn merged_peer_addrs(
    ticket_addrs: &[EndpointAddr],
    presence_peers: &SharedPresencePeers,
    self_id: EndpointId,
) -> Vec<EndpointAddr> {
    let mut addrs = ticket_addrs.to_vec();
    let known_ids: HashSet<EndpointId> = addrs.iter().map(|addr| addr.id).collect();
    let candidates: Vec<EndpointId> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    for id in candidates {
        if id != self_id && !known_ids.contains(&id) {
            addrs.push(EndpointAddr::new(id));
        }
    }
    addrs
}

/// Handle for the single, process-wide presence task, mirroring
/// `SyncTaskHandle`'s shape but held as one slot rather than a per-namespace
/// map - there is exactly one presence task per process, not one per
/// namespace. Lets the sleep-aware pause action (see
/// `spawn_sleep_aware_sync_guard`) signal it to stop cleanly, the same way
/// `SyncRegistry` lets namespaces be stopped.
struct PresenceTaskHandle {
    join: tokio::task::JoinHandle<()>,
    stop: tokio::sync::oneshot::Sender<()>,
}

static PRESENCE_TASK: OnceLock<StdMutex<Option<PresenceTaskHandle>>> = OnceLock::new();

fn presence_task() -> &'static StdMutex<Option<PresenceTaskHandle>> {
    PRESENCE_TASK.get_or_init(|| StdMutex::new(None))
}

fn spawn_presence(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket_text: String,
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

async fn supervise_presence(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket_text: String,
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
            &root_ticket_text,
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

/// Publishes this sidecar's own liveness into the root document's
/// `presence/<endpoint-id>` on a timer, and merges every other id seen there
/// into `presence_peers` (see `PresenceState` for why this is a merge, never
/// a wholesale replace, and carries no time-based staleness cutoff). The root
/// document is deliberately the source for this instead of any individual
/// namespace's own ticket: every sidecar rejoins it reliably on restart
/// (its ticket comes from `BOTTOM_UP_ROOT_TICKET`, minted once and never
/// self-reimported), unlike a namespace's own ticket, which for that
/// namespace's origin sidecar can end up self-referential and useless for
/// bootstrapping (see `merged_peer_addrs`, `vendor/README-patch.md`).
///
/// Also the *only* reactivation path the root document's own gossip topic
/// has. Every namespace tracked in `provider` gets request-triggered
/// reactivation for free (`ensure_namespace_syncing`, driven by whatever
/// HTTP route a browser or peer happens to hit), but nothing ever browses
/// `/documents/<root-namespace>/...` directly, so that path never fires
/// here. Confirmed live (2026-09-01): the root topic dropped to zero gossip
/// neighbors fleet-wide and sat there for ~16h with nothing to notice or
/// react, while `chat`/`crosstest` on the same sidecars recovered fine
/// because *something* kept hitting their routes. This tick is that
/// something for presence: every tick nudges sync with a merged peer list
/// (ticket nodes plus whatever `presence_peers` has independently learned);
/// after two consecutive ticks with zero gossip neighbors (same threshold
/// and rationale as `run_provider_live_sync_once`'s own watchdog - don't
/// react to a single mesh-reshuffle sample), force a full leave-and-reimport
/// rather than trust a bare `start_sync` retry on the same handle to be
/// enough - the same "only a fresh `docs.import` actually clears it" lesson
/// the 2026-08-21 sleep/wake incident already established for provider docs.
async fn run_presence_once(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    root_namespace: iroh_docs::NamespaceId,
    // Unused while escalation is disabled for experimentation - see the
    // comment above the neighbor-check match below. Kept (not deleted) so
    // reverting that disable doesn't also require re-threading this
    // parameter back through every call site.
    _root_ticket_text: &str,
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
                return Ok(());
            }
            _ = ticker.tick() => {}
        }
        let entry = PresenceEntry {
            last_seen_ms: unix_now_ms(),
        };
        root_doc
            .set_bytes(
                author,
                format!("{PRESENCE_KEY_PREFIX}{self_id}"),
                serde_json::to_vec(&entry).context("encoding presence entry")?,
            )
            .await
            .context("writing presence heartbeat")?;
        let entries = root_doc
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
            // seen a given id's entry once (root-doc sync already replicates
            // it reactively), and a not-yet-fetched entry just isn't merged
            // in yet rather than treated as fatal.
            if ensure_local(store, endpoint, &root_provider_ids, entry.content_hash())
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
            if state.failed_at.get(&id).is_some_and(|&failed_at| parsed.last_seen_ms <= failed_at)
            {
                continue;
            }
            state.candidates.insert(id, parsed.last_seen_ms);
        }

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
        // isolation) deliberately disabled 2026-09-04 for experimentation -
        // see git history for the full leave/reimport/bail sequence that
        // used to run here once `empty_neighbor_ticks >= 2`. The counter and
        // log line stay so the experiment's own behavior is still
        // observable; the recovery action they used to trigger doesn't run.
        // This trades away the 2026-09-01 zero-neighbors safety net - a
        // topic that never gets *anything* else to reactivate it (nothing
        // ever browses the root document's own route) could now sit at zero
        // neighbors indefinitely with nothing forcing it to try a fresh
        // `docs.import`/`start_sync`. Revert this commit to restore it.
        match current_gossip_neighbors(gossip, root_namespace).await {
            Ok(neighbors) if neighbors.is_empty() => {
                empty_neighbor_ticks += 1;
                eprintln!(
                    "presence found zero gossip neighbors for root document {root_namespace} ({empty_neighbor_ticks} consecutive tick(s))"
                );
            }
            Ok(_) => empty_neighbor_ticks = 0,
            Err(error) => {
                eprintln!("presence neighbor check failed for root document: {error:?}");
            }
        }
    }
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
/// any /import caller that said so), even the bounded ~4.5s-per-key cost
/// below is pure waste. It still calls `nudge_doc_sync` first, though: that
/// waste-avoidance doesn't extend to skipping active polling altogether -
/// see that function's own comment for why. Absent skip_entirely (the
/// general case - apps/ discovery, generic /import, startup wiring), each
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
            hydrate_app_collection_hash(store, &downloader, provider_ids, hash, include_editor)
                .await?;
        }
        "root-page.collection" => {
            hydrate_page_collection_hash(store, &downloader, provider_ids, key, hash).await?;
        }
        "pages.collection" => {
            hydrate_pages_collection_hash(store, &downloader, provider_ids, "", hash).await?;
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

#[derive(Serialize, Deserialize)]
struct NamespaceDirectoryEntry {
    namespace: String,
    ticket: String,
}

/// Supervised, auto-restarting wrapper around `run_namespace_directory_watch_once`,
/// mirroring `supervise_provider_live_sync`'s backoff shape. Not wired into any
/// startup path today — this is additive infrastructure a future feature (e.g.
/// a chat/topics app) can spawn once it has a directory document and key
/// prefix to watch; it does not change default `bottom_up` behavior on its own.
async fn supervise_namespace_directory(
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
async fn run_namespace_directory_watch_once(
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

    // key -> namespace, for entries we've successfully processed. Doubles as
    // both the "already handled" check and the lookup a later tombstone
    // needs to know which namespace to tear down (a tombstone's own content
    // is empty, so it can't carry that information itself).
    let mut seen: HashMap<Vec<u8>, String> = HashMap::new();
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
/// the manual `/import` flow does. Without this, the HTTP router's write gate
/// (which only ever consults `ProviderInfo`, not the underlying `Docs`
/// capability state) would treat every dynamically discovered namespace as
/// read-only, even when the ticket actually grants write access.
async fn handle_directory_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    provider: &SharedProviderInfo,
    directory_provider_ids: &[iroh::EndpointId],
    key_prefix: &str,
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, String>,
) {
    let key = entry.key().to_vec();
    if entry.content_len() == 0 {
        let Some(namespace) = seen.remove(&key) else {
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
    if seen.contains_key(&key) {
        return;
    }
    let hash = entry.content_hash();
    if let Err(error) = ensure_local(store, endpoint, directory_provider_ids, hash).await {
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
    seen.insert(key.clone(), discovered.namespace.clone());
    println!(
        "namespace directory: discovered {} at {}",
        discovered.namespace, discovered.ticket
    );
    let name = String::from_utf8_lossy(&key)
        .strip_prefix(key_prefix)
        .unwrap_or(&String::from_utf8_lossy(&key))
        .to_string();
    let parsed_ticket = DocTicket::from_str(&discovered.ticket).ok();
    let is_write_ticket = parsed_ticket
        .as_ref()
        .map(|ticket| matches!(ticket.capability, Capability::Write(_)))
        .unwrap_or(false);
    // Seed the stored ticket with the directory's own known-reachable peers,
    // in addition to whatever nodes the topic's own ticket embeds. A ticket
    // is only as fresh as whoever originally shared it - if that peer has
    // since gone offline, its addresses are dead weight, but any peer we
    // already know serves the directory itself is a reasonable bet to also
    // have this specific topic (exactly the case where one process watches
    // topics/ and mirrors everything it finds), so it's worth trying
    // alongside the ticket's own nodes rather than only those. Stored here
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
    // No eager spawn here - navigate-triggered sync (see
    // PROPOSAL-navigate-triggered-sync.md) only starts this namespace's
    // live-sync task once a local request scoped to it arrives, via
    // `ensure_namespace_syncing`. A peer syncing *through* this sidecar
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
#[derive(Serialize, Deserialize)]
struct AppsDirectoryEntry {
    name: String,
    namespace: String,
    read_ticket: String,
    proof: String,
}

/// The exact bytes signed/verified for an apps/ proof - binds `name` and
/// `namespace` together, not just the namespace alone, so the signature
/// attests "the holder of this namespace's write secret specifically
/// endorsed this name for it," not merely "holds some namespace." A NUL
/// separator keeps the two fields unambiguous (names can't contain NUL;
/// namespace bytes are fixed-width anyway, but this keeps the scheme
/// obviously correct rather than relying on that).
fn apps_proof_message(name: &str, namespace: iroh_docs::NamespaceId) -> Vec<u8> {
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
fn verify_apps_proof(name: &str, namespace: iroh_docs::NamespaceId, proof_hex: &str) -> Result<()> {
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
async fn supervise_apps_directory(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket: String,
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

async fn run_apps_directory_watch_once(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket: String,
) -> Result<()> {
    let ticket = DocTicket::from_str(&root_ticket).context("parsing root document ticket")?;
    let provider_ids = ticket.nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    let provider_addrs = ticket.nodes.clone();
    let doc = docs
        .import(ticket)
        .await
        .context("joining root document")?;
    doc.start_sync(refreshed_sync_peers(&endpoint, &provider_addrs, Some(&presence_peers)).await)
        .await
        .context("starting root document sync")?;
    println!("apps directory watch subscribed to {root_namespace}/{APPS_KEY_PREFIX}");

    let mut seen: HashMap<Vec<u8>, String> = HashMap::new();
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
        )
        .await;
    }

    let mut events = doc
        .subscribe()
        .await
        .context("subscribing to apps directory doc")?;
    loop {
        let event = events
            .next()
            .await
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
        )
        .await;
    }
}

/// Handles one entry under the root document's "apps/" prefix - either a
/// new/updated, proof-verified `AppsDirectoryEntry` to register, or a
/// tombstone tearing one down. Entries that fail proof verification are
/// silently discarded (logged, not treated as fatal), the same tolerant
/// posture `handle_directory_entry` already takes toward malformed JSON.
async fn handle_apps_directory_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    topics_watch: &SharedTopicsWatchConfig,
    directory_provider_ids: &[iroh::EndpointId],
    entry: &iroh_docs::Entry,
    seen: &mut HashMap<Vec<u8>, String>,
) {
    let key = entry.key().to_vec();
    if entry.content_len() == 0 {
        let Some(namespace) = seen.remove(&key) else {
            return;
        };
        sync_registry().abort_task(&namespace);
        update_provider(provider, |p| p.doc_namespace.remove(&namespace));
        println!(
            "apps directory: removed {namespace} ({:?})",
            String::from_utf8_lossy(&key)
        );
        return;
    }
    if seen.contains_key(&key) {
        return;
    }
    let hash = entry.content_hash();
    if let Err(error) = ensure_local(store, endpoint, directory_provider_ids, hash).await {
        eprintln!("apps directory: could not fetch entry content {hash}: {error:?}");
        return;
    }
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
    seen.insert(key.clone(), discovered.namespace.clone());
    println!("apps directory: discovered {} at {key:?}", discovered.namespace);
    let name = key_name;
    // Never clobber a write ticket this sidecar already holds for this
    // namespace: a sidecar that both publishes an app and watches apps/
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
    // local request first hits it. Note this doesn't fully apply if the app
    // is also a `BOTTOM_UP_WATCH_TOPICS` target - `spawn_topics_watch_once`
    // below independently imports and `start_sync`s this same namespace
    // (to read its topics/ prefix) regardless of local request activity, so
    // such an app's own doc stays permanently synced either way. That's an
    // existing, separate mechanism this proposal doesn't touch - it's why
    // the proposal calls topics, not apps, "where nearly all the benefit
    // is."
    spawn_topics_watch_once(
        store,
        endpoint,
        docs,
        presence_peers,
        provider,
        topics_watch,
        &discovered.namespace,
        discovered.read_ticket,
    );
}

fn index_entry_key(bytes: &[u8]) -> Result<Option<&'static str>> {
    let key = std::str::from_utf8(bytes).context("doc entry key is not UTF-8")?;
    Ok(match key {
        "app.collection" => Some("app.collection"),
        "root-page.collection" => Some("root-page.collection"),
        "pages.collection" => Some("pages.collection"),
        _ => None,
    })
}

async fn hydrate_app_collection_hash(
    store: &FsStore,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    hash: Hash,
    include_editor: bool,
) -> Result<()> {
    download_hash(
        store,
        downloader,
        provider_ids,
        "app.collection",
        hash,
        BlobFormat::Raw,
        BlobFormat::HashSeq,
    )
    .await?;
    let app_collection =
        load_downloaded_collection(store, downloader, provider_ids, "app.collection", hash).await?;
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

async fn hydrate_page_collection_hash(
    store: &FsStore,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    hash: Hash,
) -> Result<usize> {
    download_hash(
        store,
        downloader,
        provider_ids,
        label,
        hash,
        BlobFormat::Raw,
        BlobFormat::HashSeq,
    )
    .await?;
    let page_collection = load_downloaded_collection(store, downloader, provider_ids, label, hash)
        .await
        .with_context(|| format!("loading {label} collection"))?;
    let mut asset_count = 0usize;
    for (entry_name, entry_hash) in collection_entries(&page_collection) {
        if entry_name == "presentation.html" || entry_name.starts_with("images::") {
            download_hash(
                store,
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

async fn hydrate_pages_collection_hash(
    store: &FsStore,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    old_pages_hash: &str,
    new_pages_hash: Hash,
) -> Result<(usize, usize)> {
    download_hash(
        store,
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
        let page_asset_count =
            hydrate_page_collection_hash(store, downloader, provider_ids, page_name, *page_hash)
                .await?;
        asset_count += page_asset_count;
    }
    Ok((page_entries.len(), asset_count))
}

async fn wait_for_doc_entry(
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
async fn key_exists_soon(doc: &iroh_docs::api::Doc, key: &str) -> Result<bool> {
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
async fn nudge_doc_sync(doc: &iroh_docs::api::Doc) {
    for _ in 0..6u32 {
        if doc.get_one(Query::single_latest_per_key()).await.is_ok() {
            // Not checked for Some/None: existing content already being
            // local isn't the signal here - each call is the nudge itself.
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

async fn download_hash(
    store: &FsStore,
    downloader: &iroh_blobs::api::downloader::Downloader,
    provider_ids: &[iroh::EndpointId],
    label: &str,
    hash: Hash,
    request_format: BlobFormat,
    tag_format: BlobFormat,
) -> Result<()> {
    if store.get_bytes(hash).await.is_ok() {
        record_blob_already_local();
        store
            .tags()
            .create(HashAndFormat {
                hash,
                format: tag_format,
            })
            .await
            .with_context(|| format!("tagging local {label}"))?;
        println!("      {label}: already local {hash}");
        return Ok(());
    }
    println!("      {label}: fetching {hash}");
    let started = Instant::now();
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
    while let Some(item) = stream.next().await {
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
    store
        .tags()
        .create(HashAndFormat {
            hash,
            format: tag_format,
        })
        .await
        .with_context(|| format!("tagging downloaded {label}"))?;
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
async fn ensure_local(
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
             (only this sidecar's own id is a listed provider - its stored ticket is likely \
             self-referential from a self-fetch+reimport during a restart)"
        );
    }
    let downloader = store.downloader(endpoint);
    download_hash(
        store,
        &downloader,
        &remote_provider_ids,
        "on-demand",
        hash,
        BlobFormat::Raw,
        BlobFormat::Raw,
    )
    .await
}

async fn load_downloaded_collection(
    store: &FsStore,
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

async fn load_collection(store: &FsStore, root: Hash, label: &str) -> Result<Collection> {
    let mut collection = Collection::default();
    for (name, hash) in load_collection_entries(store, root, label).await? {
        collection.push(name, hash);
    }
    Ok(collection)
}

async fn load_collection_entries(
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

fn collection_entries(collection: &Collection) -> Vec<(String, Hash)> {
    collection
        .iter()
        .map(|(name, hash)| (name.clone(), *hash))
        .collect()
}

fn parse_optional_hash(value: &str, label: &str) -> Result<Option<Hash>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("{label} is not a 64-character hex hash");
    }
    Hash::from_str(value)
        .map(Some)
        .with_context(|| format!("parsing {label}"))
}

async fn serve_empty_host_until_ctrl_c(
    store: FsStore,
    provider: SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    listen: &'static str,
) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    let connection_limit = Arc::new(Semaphore::new(HOST_MAX_CONCURRENT_CONNECTIONS));
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, _) = result.context("accepting HTTP host connection")?;
                let Ok(permit) = connection_limit.clone().try_acquire_owned() else {
                    eprintln!("host connection limit reached; dropping connection");
                    drop(stream);
                    continue;
                };
                let request_store = store.clone();
                let request_provider = provider.clone();
                let request_endpoint = endpoint.clone();
                let request_docs = docs.clone();
                let request_gossip = gossip.clone();
                let request_presence_peers = presence_peers.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    match timeout(
                        HOST_REQUEST_TIMEOUT,
                        handle_empty_host_request(
                            request_store,
                            request_provider,
                            root_namespace,
                            request_endpoint,
                            request_docs,
                            request_gossip,
                            request_presence_peers,
                            stream,
                        ),
                    )
                    .await
                    {
                        Ok(Err(error)) => eprintln!("host request failed: {error:?}"),
                        Err(_) => eprintln!("host request timed out"),
                        Ok(Ok(())) => {}
                    }
                });
            }
            result = tokio::signal::ctrl_c() => {
                result.context("waiting for Ctrl-C")?;
                break;
            }
        }
    }
    Ok(())
}

async fn handle_empty_host_request(
    store: FsStore,
    provider: SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    stream: tokio::net::TcpStream,
) -> Result<()> {
    let mut reader = TokioBufReader::new(stream);
    let mut request_line = String::new();
    timeout(HOST_READ_TIMEOUT, reader.read_line(&mut request_line))
        .await
        .context("timed out reading host request line")?
        .context("reading host request line")?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or("GET").to_string();
    let raw_target = request_parts.next().unwrap_or("/").to_string();
    let mut target_parts = raw_target.splitn(2, '?');
    let path = target_parts.next().unwrap_or("/").to_string();
    let query = target_parts.next().unwrap_or("").to_string();
    record_http_request(&method, &path);
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        timeout(HOST_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .context("timed out reading host header")?
            .context("reading host header")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    if content_length > MAX_HOST_BODY_BYTES {
        let mut stream = reader.into_inner();
        return write_async_http_response(
            &mut stream,
            "413 Payload Too Large",
            "text/plain; charset=utf-8",
            b"request body too large\n",
        )
        .await;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        timeout(
            HOST_READ_TIMEOUT,
            tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body),
        )
        .await
        .context("timed out reading host request body")?
        .context("reading host request body")?;
    }
    let mut stream = reader.into_inner();

    if (method == "GET" || method == "HEAD") && path == "/stats.json" {
        let body =
            serde_json::to_vec_pretty(&stats_snapshot()).context("encoding host stats snapshot")?;
        return write_async_http_response(&mut stream, "200 OK", "application/json", &body).await;
    }

    if (method == "GET" || method == "HEAD") && path == "/stats-chart.html" {
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            transport_chart_page().as_bytes(),
        )
        .await;
    }

    if (method == "GET" || method == "HEAD") && path == "/" {
        let info = provider_snapshot(&provider);
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            landing_page(&info).as_bytes(),
        )
        .await;
    }

    if method == "POST" && path == "/import" {
        let response = import_provider_document_ticket(
            &store,
            &endpoint,
            &docs,
            &gossip,
            &presence_peers,
            &provider,
            &body,
        )
        .await;
        return match response {
            Ok(location) => write_async_redirect(&mut stream, &location).await,
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }

    if method == "POST" && path == "/apps" {
        let response = handle_publish_app(&docs, &provider, root_namespace, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }

    if method == "POST" {
        if let Some(name) = path
            .strip_prefix("/apps/")
            .and_then(|rest| rest.strip_suffix("/delete"))
        {
            let response = handle_delete_app(&docs, root_namespace, name).await;
            return match response {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let status = if error.downcast_ref::<AuthorMismatch>().is_some() {
                        "403 Forbidden"
                    } else {
                        "500 Internal Server Error"
                    };
                    let body = format!("{}\n", error);
                    write_async_http_response(
                        &mut stream,
                        status,
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }

    let info = provider_snapshot(&provider);
    // Every app is reachable two ways: by its stable namespace hash
    // (/documents/<namespace>/...), or - if it's registered under a name -
    // directly at /<name>/..., served with no redirect hop. This is how
    // /tss/ has always worked; it's just not a special case of "tss"
    // specifically anymore, any named app gets it for free.
    let resolved = document_route_path(&path)
        .map(|(namespace, suffix)| (namespace.to_string(), suffix))
        .or_else(|| {
            let (name, suffix) = top_level_named_path(&path)?;
            let namespace = resolve_document_name(&info, name).ok()?;
            Some((namespace, suffix))
        });
    let Some((route_namespace, document_path)) = resolved else {
        return write_async_http_response(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found\n",
        )
        .await;
    };
    let route_namespace = route_namespace.as_str();
    // Navigate-triggered sync: every namespace-scoped route passes through
    // here, so this is the one place that needs to both mark the namespace
    // as recently requested and reactivate its live-sync task if the idle
    // sweep had torn it down. A no-op for the root registry document
    // (always synced, never in `provider`) and for a namespace not yet
    // known at all (handled the same as before - can_write is simply false
    // and downstream routes 404/403 as they already did).
    ensure_namespace_syncing(
        &store,
        &endpoint,
        &docs,
        &gossip,
        &presence_peers,
        &provider,
        route_namespace,
    );
    let can_write = info
        .doc_namespace
        .get(route_namespace)
        .and_then(|doc| doc.write_ticket.as_ref())
        .is_some();
    let provider_ids = provider_ids_for_namespace(&info, &presence_peers, route_namespace);
    if method == "POST" && is_document_edit_path(document_path) && can_write {
        let response =
            apply_host_document_edit(&store, &docs, route_namespace, document_path, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "POST" && can_write && document_path == "/blob" {
        let response = handle_generic_blob_upload(&store, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "POST" && can_write && document_path == "/collection" {
        let response = handle_generic_collection_patch(&store, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "POST" && can_write {
        // Checked before the plain "/doc/<key>" publish route below, since
        // that route's strip_prefix is greedy over everything after "/doc/"
        // (slashes included) and would otherwise swallow this path too.
        if let Some(key) = document_path
            .strip_prefix("/doc/")
            .and_then(|rest| rest.strip_suffix("/delete"))
        {
            let response = handle_generic_doc_delete(&docs, route_namespace, key).await;
            return match response {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let status = if error.downcast_ref::<AuthorMismatch>().is_some() {
                        "403 Forbidden"
                    } else {
                        "500 Internal Server Error"
                    };
                    let body = format!("{}\n", error);
                    write_async_http_response(
                        &mut stream,
                        status,
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }
    if method == "POST" && can_write {
        if let Some(key) = document_path.strip_prefix("/doc/") {
            let response =
                handle_generic_doc_publish(&store, &docs, route_namespace, key, &body).await;
            return match response {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let body = format!("{}\n", error);
                    write_async_http_response(
                        &mut stream,
                        "500 Internal Server Error",
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }
    if method == "POST" && can_write && document_path == "/topics" {
        let response = handle_create_topic(&store, &docs, route_namespace, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "POST" && can_write {
        if let Some(name) = document_path
            .strip_prefix("/topics/")
            .and_then(|rest| rest.strip_suffix("/delete"))
        {
            let response = handle_delete_topic(&docs, route_namespace, name).await;
            return match response {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let status = if error.downcast_ref::<AuthorMismatch>().is_some() {
                        "403 Forbidden"
                    } else {
                        "500 Internal Server Error"
                    };
                    let body = format!("{}\n", error);
                    write_async_http_response(
                        &mut stream,
                        status,
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }
    if (method == "GET" || method == "HEAD") && document_path == "/neighbors" {
        let response = handle_generic_neighbors(&gossip, route_namespace).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if (method == "GET" || method == "HEAD") && document_path == "/ticket" {
        let response = handle_generic_ticket(&docs, route_namespace).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if (method == "GET" || method == "HEAD") && document_path == "/doc" {
        let prefix = query_value(&query, "prefix").unwrap_or_default();
        let inline = query_value(&query, "inline").is_some();
        let after = query_value(&query, "after");
        let last = query_value(&query, "last").and_then(|v| v.parse::<usize>().ok());
        let response = handle_generic_doc_list(
            &store,
            &endpoint,
            &provider_ids,
            &docs,
            route_namespace,
            &prefix,
            inline,
            after.as_deref(),
            last,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "500 Internal Server Error",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if (method == "GET" || method == "HEAD") && document_path.starts_with("/collection/") {
        let hash = &document_path["/collection/".len()..];
        let response = read_generic_collection(&store, &endpoint, &provider_ids, hash).await;
        return match response {
            Ok((status, content_type, body)) => {
                write_async_http_response(&mut stream, status, content_type, &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if (method == "GET" || method == "HEAD") && document_path.starts_with("/blob/") {
        let rest = &document_path["/blob/".len()..];
        let response = read_generic_blob(&store, &endpoint, &provider_ids, rest).await;
        return match response {
            Ok((status, content_type, body)) => {
                write_async_http_response(&mut stream, status, content_type, &body).await
            }
            Err(error) => {
                let body = format!("{}\n", error);
                write_async_http_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "GET" || method == "HEAD" {
        if document_path == "/" || document_path == "/index.html" {
            let response = match resolve_app_hash(&docs, route_namespace).await {
                Ok(app_hash) => {
                    app_collection_entry(&store, &endpoint, &provider_ids, app_hash, "index.html")
                        .await
                }
                Err(error) => Err(error),
            };
            return match response {
                Ok((status, content_type, body)) => {
                    write_async_http_response(&mut stream, status, content_type, &body).await
                }
                Err(error) => {
                    let body = format!("{}\n", error);
                    write_async_http_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
        // Any other bare top-level filename is looked up generically in the
        // app's own app.collection (its own .css/.js under whatever name it
        // likes, images, etc.) - not a fixed enumeration. If it's not there
        // (or the app can't be resolved), fall through rather than 404
        // immediately: tss's /root.json and other non-file routes are still
        // handled below, by route_presenter_request.
        if let Some(name) = document_path.strip_prefix('/') {
            if !name.is_empty() && !name.contains('/') {
                if let Ok(app_hash) = resolve_app_hash(&docs, route_namespace).await {
                    if let Ok((status, content_type, body)) =
                        app_collection_entry(&store, &endpoint, &provider_ids, app_hash, name)
                            .await
                    {
                        return write_async_http_response(&mut stream, status, content_type, &body)
                            .await;
                    }
                }
            }
        }
    }
    let presenter_state = match load_presenter_state_for_namespace(&docs, route_namespace).await {
        Ok(state) => state,
        Err(error) => {
            let body = format!("{}\n", error);
            return write_async_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
            .await;
        }
    };
    let response = route_presenter_request(
        &store,
        &endpoint,
        &provider_ids,
        presenter_state.app_hash,
        presenter_state.root_hash,
        presenter_state.pages_hash,
        can_write,
        document_path,
    )
    .await;
    match response {
        Ok((status, content_type, body)) => {
            write_async_http_response(&mut stream, status, content_type, &body).await
        }
        Err(error) => {
            let body = format!("{}\n", error);
            write_async_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
            .await
        }
    }
}

async fn apply_host_document_edit(
    store: &FsStore,
    docs: &Docs,
    namespace_text: &str,
    endpoint: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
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
    let state = load_presenter_state_for_namespace(docs, namespace_text).await?;
    let mutation =
        build_document_mutation(store, &state.pages_hash.to_string(), endpoint, body).await?;
    publish_document_mutation(store, &doc, author, state.root_hash, &mutation).await?;
    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing host blob store after document edit")?;
    let root_entry = latest_doc_entry(&doc, "root-page.collection").await?;
    let pages_entry = latest_doc_entry(&doc, "pages.collection").await?;
    println!(
        "host document edit confirmed root-page.collection: {} ({})",
        root_entry.content_hash(),
        root_entry.timestamp()
    );
    println!(
        "host document edit confirmed pages.collection: {} ({})",
        pages_entry.content_hash(),
        pages_entry.timestamp()
    );
    serde_json::to_vec_pretty(&mutation.response).context("encoding host document edit response")
}

#[derive(Serialize)]
struct HashSizeResponse {
    hash: String,
    size: u64,
}

#[derive(Deserialize)]
struct CollectionUpsertRequest {
    name: String,
    hash: String,
    #[serde(default)]
    match_hash: Option<String>,
}

#[derive(Deserialize)]
struct CollectionRemovalRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Deserialize)]
struct CollectionPatchRequest {
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    upsert: Vec<CollectionUpsertRequest>,
    #[serde(default)]
    remove: Vec<CollectionRemovalRequest>,
}

#[derive(Deserialize)]
struct DocPublishRequest {
    hash: String,
    size: u64,
}

#[derive(Deserialize)]
struct CreateTopicRequest {
    name: String,
}

#[derive(Serialize)]
struct CreateTopicResponse {
    name: String,
    namespace: String,
    read_ticket: String,
    write_ticket: String,
}

#[derive(Serialize)]
struct DeleteTopicResponse {
    name: String,
    deleted: bool,
}

#[derive(Serialize)]
struct DocEntryResponse {
    key: String,
    hash: String,
    size: u64,
    author: String,
    timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
}

#[derive(Serialize)]
struct DocDeleteResponse {
    key: String,
    deleted: bool,
}

#[derive(Serialize)]
struct TicketResponse {
    namespace: String,
    read_ticket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    write_ticket: Option<String>,
}

/// Generic, app-agnostic blob store: any writer with a namespace's write ticket
/// can add content-addressed bytes, independent of what document/app it's for.
async fn handle_generic_blob_upload(store: &FsStore, body: &[u8]) -> Result<Vec<u8>> {
    let hash = add_raw_blob(store, Bytes::copy_from_slice(body), "generic blob").await?;
    serde_json::to_vec(&HashSizeResponse {
        hash: hash.to_string(),
        size: body.len() as u64,
    })
    .context("encoding blob response")
}

/// Generic collection patch: upserts/removals by name, or by `match_hash` when a
/// caller needs to replace one specific instance of a name (e.g. a rename).
/// Unifies what `rebuild_page_collection_with_children` and
/// `rebuild_pages_collection_edits` each do for the tss app specifically.
async fn handle_generic_collection_patch(store: &FsStore, body: &[u8]) -> Result<Vec<u8>> {
    let request: CollectionPatchRequest =
        serde_json::from_slice(body).context("parsing collection patch request")?;
    let current = match &request.base {
        Some(hash) => {
            let hash = Hash::from_str(hash).context("parsing base collection hash")?;
            load_collection(store, hash, "base").await?
        }
        None => Collection::default(),
    };
    let upserts = request
        .upsert
        .iter()
        .map(|entry| {
            let hash = Hash::from_str(&entry.hash).context("parsing upsert hash")?;
            let match_hash = entry
                .match_hash
                .as_deref()
                .map(Hash::from_str)
                .transpose()
                .context("parsing upsert match_hash")?;
            Ok((entry.name.clone(), hash, match_hash))
        })
        .collect::<Result<Vec<(String, Hash, Option<Hash>)>>>()?;
    let removals = request
        .remove
        .iter()
        .map(|entry| {
            let hash = entry
                .hash
                .as_deref()
                .map(Hash::from_str)
                .transpose()
                .context("parsing removal hash")?;
            Ok((entry.name.clone(), hash))
        })
        .collect::<Result<Vec<(Option<String>, Option<Hash>)>>>()?;

    let mut next = Collection::default();
    let mut applied = vec![false; upserts.len()];
    for (name, hash) in collection_entries(&current) {
        let removed = removals.iter().any(|(remove_name, remove_hash)| {
            remove_name.as_deref() == Some(name.as_str()) || *remove_hash == Some(hash)
        });
        if removed {
            continue;
        }
        let replacement =
            upserts
                .iter()
                .enumerate()
                .find(|(_, (upsert_name, _, match_hash))| match match_hash {
                    Some(expected) => *expected == hash,
                    None => *upsert_name == name,
                });
        if let Some((index, (_, new_hash, _))) = replacement {
            next.push(name, *new_hash);
            applied[index] = true;
        } else {
            next.push(name, hash);
        }
    }
    for (index, (name, hash, _)) in upserts.iter().enumerate() {
        if !applied[index] {
            next.push(name.clone(), *hash);
        }
    }
    let hash = store_collection_hash(store, next, "generic").await?;
    let size = store
        .get_bytes(hash)
        .await
        .context("reading patched collection size")?
        .len() as u64;
    serde_json::to_vec(&HashSizeResponse {
        hash: hash.to_string(),
        size,
    })
    .context("encoding collection response")
}

/// Generic doc-key publish: point `key` at an already-stored blob hash. Works for
/// any key string, not just the tss app's three fixed collection keys.
async fn handle_generic_doc_publish(
    store: &FsStore,
    docs: &Docs,
    namespace_text: &str,
    key: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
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
    let request: DocPublishRequest =
        serde_json::from_slice(body).context("parsing doc publish request")?;
    let hash = Hash::from_str(&request.hash).context("parsing publish hash")?;
    let actual_size = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading blob {hash} for publish"))?
        .len() as u64;
    if actual_size != request.size {
        anyhow::bail!(
            "publish size mismatch for {hash}: request said {}, blob is {actual_size}",
            request.size
        );
    }
    set_doc_hash(store, &doc, author, key, hash).await?;
    let entry = latest_doc_entry(&doc, key).await?;
    serde_json::to_vec(&DocEntryResponse {
        key: key.to_string(),
        hash: entry.content_hash().to_string(),
        size: entry.content_len(),
        author: entry.author().to_string(),
        timestamp: entry.timestamp(),
        content: None,
    })
    .context("encoding doc publish response")
}

/// Generic doc delete: removes the current entry at `key`, but only if this
/// process's own default author wrote it (see `delete_doc_entry_as_owner`).
/// Mirrors `handle_generic_doc_publish` so any app built on the generic
/// `/doc/<key>` surface gets author-gated deletion for free, not just chat.
async fn handle_generic_doc_delete(
    docs: &Docs,
    namespace_text: &str,
    key: &str,
) -> Result<Vec<u8>> {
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
    let deleted = delete_doc_entry_as_owner(&doc, author, key).await?;
    serde_json::to_vec(&DocDeleteResponse {
        key: key.to_string(),
        deleted,
    })
    .context("encoding doc delete response")
}

/// Generic doc read: list current entries under a key prefix. This is the read
/// path a blob-tree app (tss) doesn't need, since it already has `/collection/<hash>`
/// to walk, but an append-only app (e.g. chat, keyed by `msg/<author>/<seq>`)
/// has no collection to walk and needs to ask the doc directly.
///
/// `inline`, when set, fetches (with fetch-on-miss) and embeds each entry's
/// content as UTF-8 text, so a caller with many small entries (e.g. a chat
/// history) can load them in one round trip instead of one-per-entry. Binary
/// or oversized-for-a-single-listing content just omits `content` rather than
/// failing the whole response.
/// Shares a fresh ticket for an already-imported namespace, addressed at
/// this process's own current endpoint - unlike `ProviderInfo`'s stored
/// `read_ticket`/`write_ticket`, which are just whatever ticket string was
/// passed in at import time and keep pointing at whichever peer originally
/// shared it, even after that peer goes offline. Useful for handing out a
/// namespace to a new peer once the original sharer may no longer be
/// reachable. `write_ticket` is only present if this process itself holds
/// write access.
#[derive(Serialize)]
struct NeighborsResponse {
    namespace: String,
    neighbors: Vec<String>,
}

// iroh-docs never exposes a live "who are my current neighbors" query for a
// namespace it's syncing - it only forwards NeighborUp/NeighborDown as
// one-shot LiveEvents, which main.rs just logs (see the `provider live sync
// neighbor up/down` lines). But iroh-docs drives its own gossip membership
// through the *same* `Gossip` actor chassis itself constructs and hands it a
// clone of - subscribing to that namespace's topic a second time here is
// pure fan-out (iroh-gossip's net.rs actor keys its per-topic swarm state by
// TopicId and immediately replays every currently-active neighbor to any new
// subscriber), so this neither disturbs nor duplicates the sync iroh-docs is
// already doing.
//
// A fresh GossipReceiver's own `neighbors()` only reflects what's actually
// been polled off its event stream so far (see api.rs's GossipReceiver -
// `neighbors` is populated inside `poll_next`, not at subscribe time), so the
// currently-active neighbors iroh-gossip just replayed into our queue sit
// unread until we actually poll for them. Draining with a short idle timeout
// (rather than `joined()`, which would hang forever if we're isolated - the
// exact case this endpoint exists to reveal) lets that seed burst land
// before we read the result back out.
async fn current_gossip_neighbors(
    gossip: &Gossip,
    namespace: iroh_docs::NamespaceId,
) -> Result<Vec<EndpointId>> {
    let topic_id = TopicId::from(namespace.to_bytes());
    let mut topic = gossip
        .subscribe(topic_id, Vec::new())
        .await
        .context("subscribing to gossip topic for neighbor query")?;
    while (timeout(Duration::from_millis(300), topic.next()).await).is_ok_and(|item| item.is_some())
    {
        // Keep draining: each of these is either the initial replay of
        // already-active neighbors or a genuine live event that arrived
        // while we were listening - both correctly update `topic.neighbors()`
        // as a side effect of being polled. Stop once nothing new shows up
        // within the timeout, which is as close to "caught up" as a purely
        // local, no-network-I/O event replay gets.
    }
    Ok(topic.neighbors().collect())
}

async fn handle_generic_neighbors(gossip: &Gossip, namespace_text: &str) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let neighbors = current_gossip_neighbors(gossip, namespace)
        .await?
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    serde_json::to_vec_pretty(&NeighborsResponse {
        namespace: namespace.to_string(),
        neighbors,
    })
    .context("encoding neighbors response")
}

async fn handle_generic_ticket(docs: &Docs, namespace_text: &str) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing read ticket")?;
    // Whether this process can produce a write ticket is a property of the
    // doc's own capability (baked in when this replica was originally
    // created or imported), not of ProviderInfo - which is just this
    // process's own bookkeeping of what it has been told about, and starts
    // empty on every restart. Attempting the share and treating failure as
    // "read-only" (rather than trusting a caller-supplied can_write flag
    // sourced from ProviderInfo) means a write-capable replica's ticket
    // stays recoverable even if ProviderInfo doesn't yet know about it.
    let write_ticket = doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .ok()
        .map(|ticket| ticket.to_string());
    serde_json::to_vec_pretty(&TicketResponse {
        namespace: namespace.to_string(),
        read_ticket: read_ticket.to_string(),
        write_ticket,
    })
    .context("encoding ticket response")
}

#[derive(Deserialize)]
struct PublishAppRequest {
    namespace: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Serialize)]
struct PublishAppResponse {
    name: String,
    namespace: String,
}

/// Publishes `apps/<name>` on the root document, proving this sidecar holds
/// write access to `namespace` without ever putting that write secret on
/// the wire: it looks the namespace up in what this process already knows
/// locally (via `provider`, populated by prior `/import`/create flows), and
/// if that entry has a write ticket, signs `namespace`'s own bytes with the
/// secret extracted from it. The signature (`proof`) is what gets published,
/// never the secret or the write ticket itself.
async fn handle_publish_app(
    docs: &Docs,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    body: &[u8],
) -> Result<Vec<u8>> {
    let root_namespace =
        root_namespace.context("no root document configured (BOTTOM_UP_ROOT_TICKET not set)")?;
    let request: PublishAppRequest =
        serde_json::from_slice(body).context("parsing publish-app request")?;
    let namespace = iroh_docs::NamespaceId::from_str(&request.namespace)
        .context("parsing app namespace")?;

    let snapshot = provider_snapshot(provider);
    let app_info = snapshot
        .doc_namespace
        .get(&namespace.to_string())
        .context("namespace is not known locally on this sidecar; create or /import it first")?;
    let write_ticket_text = app_info
        .write_ticket
        .as_ref()
        .context("this sidecar does not hold write access to that namespace")?;
    let Capability::Write(secret) = DocTicket::from_str(write_ticket_text)
        .context("parsing stored write ticket")?
        .capability
    else {
        anyhow::bail!("stored ticket for {namespace} is not a write ticket");
    };
    let name = request.name.unwrap_or_else(|| app_info.name.clone());
    if name.is_empty() || name.contains('/') {
        anyhow::bail!("app name must be non-empty and must not contain '/'");
    }
    let proof = secret.sign(&apps_proof_message(&name, namespace));

    // Deliberately not app_info.read_ticket: that field only records
    // whichever ticket string this sidecar was most recently /import-ed
    // with for this namespace, which can itself be a write ticket (e.g.
    // after recovering this sidecar's own write access via /import). The
    // apps/ directory is broadly readable by design, so what gets published
    // here must be a freshly-minted, genuinely read-only share regardless of
    // what this process happens to have cached - reusing app_info.read_ticket
    // previously let a write ticket leak into the directory disguised as a
    // read-only pointer.
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing app read ticket")?
        .to_string();

    let entry = AppsDirectoryEntry {
        name: name.clone(),
        namespace: namespace.to_string(),
        read_ticket,
        proof: hex::encode(proof.to_bytes()),
    };
    let root_doc = docs
        .open(root_namespace)
        .await?
        .context("root document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    root_doc
        .set_bytes(
            author,
            format!("{APPS_KEY_PREFIX}{name}"),
            serde_json::to_vec(&entry).context("encoding apps directory entry")?,
        )
        .await
        .context("publishing apps directory entry")?;
    serde_json::to_vec(&PublishAppResponse {
        name,
        namespace: namespace.to_string(),
    })
    .context("encoding publish-app response")
}

/// Deletes `apps/<name>` from the root document, gated the same way as
/// `handle_delete_topic`: only the same author that published the entry can
/// remove it (`delete_doc_entry_as_owner`).
async fn handle_delete_app(
    docs: &Docs,
    root_namespace: Option<iroh_docs::NamespaceId>,
    name: &str,
) -> Result<Vec<u8>> {
    let root_namespace =
        root_namespace.context("no root document configured (BOTTOM_UP_ROOT_TICKET not set)")?;
    if name.is_empty() {
        anyhow::bail!("app name must not be empty");
    }
    let root_doc = docs
        .open(root_namespace)
        .await?
        .context("root document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let deleted =
        delete_doc_entry_as_owner(&root_doc, author, &format!("{APPS_KEY_PREFIX}{name}")).await?;
    serde_json::to_vec(&DeleteTopicResponse {
        name: name.to_string(),
        deleted,
    })
    .context("encoding delete-app response")
}

async fn handle_generic_doc_list(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    namespace_text: &str,
    prefix: &str,
    inline: bool,
    after: Option<&str>,
    last: Option<usize>,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    // Query::single_latest_per_key() sorts ascending by key by default, which
    // `after` relies on: keys like `msg/<Date.now()>-<rand>` sort in time
    // order because the epoch-millis segment is a fixed width (until some
    // time in the year 2286, when it gains a 14th digit).
    let query = Query::single_latest_per_key().key_prefix(prefix).build();
    let entries = doc.get_many(query).await.context("listing doc entries")?;
    tokio::pin!(entries);
    let after = after.map(str::as_bytes);
    // `last` keeps only the newest N matching entries. Walking the whole
    // ascending stream to find them is cheap - it's local index metadata,
    // not per-message content - but the `inline` hydration below (an
    // on-demand blob fetch for anything not already local) is not, so a
    // ring buffer here is what actually matters: entries that fall out the
    // front are dropped before that expensive step ever runs on them.
    // Without this, opening a large topic like chat's `general` pulls and
    // hydrates its entire history on every fresh page load.
    let mut kept: VecDeque<_> = VecDeque::new();
    while let Some(entry) = entries.next().await {
        let entry = entry.context("reading doc entry")?;
        if after.is_some_and(|after| entry.key() <= after) {
            continue;
        }
        kept.push_back(entry);
        if let Some(last) = last {
            if kept.len() > last {
                kept.pop_front();
            }
        }
    }
    let mut results = Vec::with_capacity(kept.len());
    for entry in kept {
        let hash = entry.content_hash();
        let content = if inline && entry.content_len() <= MAX_HOST_BODY_BYTES as u64 {
            match ensure_local(store, endpoint, provider_ids, hash).await {
                Ok(()) => store
                    .get_bytes(hash)
                    .await
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes.to_vec()).ok()),
                Err(_) => None,
            }
        } else {
            None
        };
        results.push(DocEntryResponse {
            key: String::from_utf8_lossy(entry.key()).into_owned(),
            hash: hash.to_string(),
            size: entry.content_len(),
            author: entry.author().to_string(),
            timestamp: entry.timestamp(),
            content,
        });
    }
    serde_json::to_vec_pretty(&results).context("encoding doc list response")
}

/// Creates a new writable document and publishes a pointer to it
/// (`{namespace, ticket}`, matching `NamespaceDirectoryEntry`) under
/// `topics/<name>` on an existing directory document. This is the write side
/// of `watch-namespace-directory` - the two together let a directory-holding
/// app (e.g. chat) grow its own set of child documents at runtime, with no
/// sidecar restart or manual ProviderInfo edit.
async fn handle_create_topic(
    store: &FsStore,
    docs: &Docs,
    directory_namespace_text: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: CreateTopicRequest =
        serde_json::from_slice(body).context("parsing create-topic request")?;
    let name = request.name.trim();
    if name.is_empty() {
        anyhow::bail!("topic name must not be empty");
    }
    if name.contains('/') {
        anyhow::bail!("topic name must not contain '/'");
    }

    let topic_doc = docs.create().await.context("creating topic document")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    topic_doc
        .start_sync(Vec::new())
        .await
        .context("starting topic document sync")?;
    let read_ticket = topic_doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing topic read ticket")?;
    let write_ticket = topic_doc
        .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing topic write ticket")?;
    let namespace = topic_doc.id().to_string();

    let directory_namespace = iroh_docs::NamespaceId::from_str(directory_namespace_text)
        .context("parsing directory namespace")?;
    let directory_doc = docs
        .open(directory_namespace)
        .await?
        .with_context(|| format!("directory namespace {directory_namespace} is not local"))?;
    let entry = NamespaceDirectoryEntry {
        namespace: namespace.clone(),
        ticket: write_ticket.to_string(),
    };
    let entry_bytes = serde_json::to_vec(&entry).context("encoding topic directory entry")?;
    directory_doc
        .set_bytes(author, format!("topics/{name}"), entry_bytes)
        .await
        .context("publishing topic directory entry")?;

    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing host blob store after topic creation")?;

    serde_json::to_vec(&CreateTopicResponse {
        name: name.to_string(),
        namespace,
        read_ticket: read_ticket.to_string(),
        write_ticket: write_ticket.to_string(),
    })
    .context("encoding create-topic response")
}

/// Deletes a topic by writing a tombstone at its directory key. The actual
/// teardown (aborting its sync task, removing it from `ProviderInfo`) isn't
/// done here - it happens reactively in `handle_directory_entry` once the
/// watcher observes the tombstone, the same as it would for a tombstone
/// written by any other peer with write access to the directory.
async fn handle_delete_topic(
    docs: &Docs,
    directory_namespace_text: &str,
    name: &str,
) -> Result<Vec<u8>> {
    if name.is_empty() {
        anyhow::bail!("topic name must not be empty");
    }
    let directory_namespace = iroh_docs::NamespaceId::from_str(directory_namespace_text)
        .context("parsing directory namespace")?;
    let directory_doc = docs
        .open(directory_namespace)
        .await?
        .with_context(|| format!("directory namespace {directory_namespace} is not local"))?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let deleted = delete_doc_entry_as_owner(
        &directory_doc,
        author,
        &format!("{TOPICS_KEY_PREFIX}{name}"),
    )
    .await?;
    serde_json::to_vec(&DeleteTopicResponse {
        name: name.to_string(),
        deleted,
    })
    .context("encoding delete-topic response")
}

async fn write_async_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    record_http_response(status, body.len() as u64);
    // JSON responses are always a live read of mutable doc/topic/neighbor
    // state - never content-addressed like a blob/collection response is -
    // so a browser must never reuse a cached copy across a reload.
    let cache_control = if content_type == "application/json" {
        "cache-control: no-store\r\n"
    } else {
        ""
    };
    let headers = if status == "302 Found" {
        format!(
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    } else if status == "303 See Other" {
        format!(
            "HTTP/1.1 303 See Other\r\nlocation: /progress\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    };
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing async response headers")?;
    stream
        .write_all(body)
        .await
        .context("writing async response body")
}

async fn write_async_redirect(stream: &mut tokio::net::TcpStream, location: &str) -> Result<()> {
    let body = format!("see {location}\n");
    record_http_response("302 Found", body.len() as u64);
    let headers = format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing redirect headers")?;
    stream
        .write_all(body.as_bytes())
        .await
        .context("writing redirect body")
}

fn document_route_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/documents/")?;
    let Some((namespace, suffix)) = rest.split_once('/') else {
        return Some((rest, "/"));
    };
    if namespace.is_empty() {
        return None;
    }
    Some((
        namespace,
        &rest[namespace.len()..namespace.len() + suffix.len() + 1],
    ))
}

/// Splits a bare top-level path into its first segment (a candidate app
/// name) and the remainder, the same shape `document_route_path` returns for
/// the explicit `/documents/<namespace>/...` form. Whether the first segment
/// actually names a known app is for the caller to check via
/// `resolve_document_name` - this is pure syntax, no lookup.
fn top_level_named_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let Some((name, suffix)) = rest.split_once('/') else {
        return Some((rest, "/"));
    };
    if name.is_empty() {
        return None;
    }
    Some((name, &rest[name.len()..name.len() + suffix.len() + 1]))
}

/// Resolves just `app.collection`, the one key every app needs to serve its
/// own UI. Unlike `load_presenter_state_for_namespace`, this doesn't require
/// `root-page.collection`/`pages.collection` - those are tss-specific, and
/// requiring them here would make it impossible for any other app (e.g.
/// chat, which only ever sets `app.collection`) to serve its own client.js.
async fn resolve_app_hash(docs: &Docs, namespace_text: &str) -> Result<Hash> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    get_doc_entry_hash(&doc, "app.collection").await
}

async fn load_presenter_state_for_namespace(
    docs: &Docs,
    namespace_text: &str,
) -> Result<ProviderPresenterState> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    Ok(ProviderPresenterState {
        app_hash: get_doc_entry_hash(&doc, "app.collection").await?,
        root_hash: get_doc_entry_hash(&doc, "root-page.collection").await?,
        pages_hash: get_doc_entry_hash(&doc, "pages.collection").await?,
    })
}

async fn get_doc_entry_hash(doc: &iroh_docs::api::Doc, key: &'static str) -> Result<Hash> {
    let entry = doc
        .get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying doc entry {key}"))?
        .with_context(|| format!("document has no {key} entry"))?;
    Ok(entry.content_hash())
}

/// Candidate provider ids for fetching content that isn't local yet, for a
/// given namespace: the namespace's currently-stored ticket's nodes, merged
/// with every peer this sidecar currently believes reachable via presence
/// (see `PresenceState`).
///
/// The ticket alone is a snapshot frozen at whatever moment it was last
/// imported - relying on it exclusively is what let a message sit
/// permanently unfetchable on three sidecars while a fourth held it fine
/// (`crosstest`/`general`, found and fixed live 2026-08-29): the stored
/// ticket named only the namespace's original publisher, and a peer who
/// authored content later was never added to it, so every on-demand fetch
/// retried the wrong peer forever. Presence is fleet-wide, live, and free to
/// read (an in-memory `RwLock`), so merging it in here costs nothing on the
/// common path where the ticket alone is already sufficient, and closes the
/// gap on the path where it isn't - without needing to know in advance
/// which peer actually holds the missing content.
///
/// Still not exhaustive: a peer that's reachable but was never a presence
/// heartbeat participant (e.g. it only ever joined this one namespace's
/// gossip topic, never the root document) won't show up here either. See
/// PROPOSAL-navigate-triggered-sync.md's follow-up notes on this function
/// for what a more complete fix would add.
fn provider_ids_for_namespace(
    provider: &ProviderInfo,
    presence_peers: &SharedPresencePeers,
    namespace: &str,
) -> Vec<iroh::EndpointId> {
    let mut ids: Vec<iroh::EndpointId> = provider
        .doc_namespace
        .get(namespace)
        .and_then(|doc| DocTicket::from_str(&doc.read_ticket).ok())
        .map(|ticket| ticket.nodes.iter().map(|node| node.id).collect())
        .unwrap_or_default();
    let known: HashSet<iroh::EndpointId> = ids.iter().copied().collect();
    let presence_ids: Vec<iroh::EndpointId> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    for id in presence_ids {
        if !known.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn resolve_document_name(provider: &ProviderInfo, name: &str) -> Result<String> {
    let matches = provider
        .doc_namespace
        .iter()
        .filter_map(|(namespace, doc)| (doc.name == name).then_some(namespace.clone()))
        .collect::<Vec<_>>();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => anyhow::bail!("no document named {name}"),
        _ => anyhow::bail!("document name {name} is ambiguous"),
    }
}

async fn import_provider_document_ticket(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    body: &[u8],
) -> Result<String> {
    let ticket = form_value(body, "ticket").context("POST /import requires ticket")?;
    let requested_name = form_value(body, "name").unwrap_or_default();
    // Opt-in: a caller that already knows structurally what it's importing
    // (chat.js, for topics) can skip hydrate_doc_index_ticket_into's
    // app/tss-shape probing outright. Left unset, every ticket still gets
    // probed as before - this only saves the ~9s cost when the caller can
    // already guarantee the answer.
    let skip_shape_detection = form_value(body, "skip_shape_detection").is_ok();

    // If this ticket's namespace is already open locally, this is a repeat
    // import of a document already fully known to this process - e.g. a
    // chat topic being re-opened, which chat.js does unconditionally on
    // every click rather than tracking what's already imported. Skip
    // hydrate_doc_index_ticket_into entirely in that case: for a document
    // that will never be app-shaped (a topic), its two key_exists_soon
    // checks always exhaust their full ~4.5s budget each (since the answer
    // "no app.collection" never changes), costing ~9s on every single
    // re-open for no benefit - the namespace's own spawn_provider_live_sync
    // task (started below, same as the full path) already keeps its content
    // fresh independent of this handler.
    let parsed_ticket = DocTicket::from_str(&ticket).context("parsing doc ticket")?;
    let is_write_ticket = matches!(parsed_ticket.capability, Capability::Write(_));
    let already_local = docs
        .open(parsed_ticket.capability.id())
        .await
        .ok()
        .flatten()
        .is_some();
    let namespace = parsed_ticket.capability.id().to_string();
    if !already_local {
        let progress = Arc::new(Mutex::new(ImportProgress::default()));
        hydrate_doc_index_ticket_into(
            store,
            endpoint,
            docs,
            &ticket,
            &progress,
            skip_shape_detection,
        )
        .await?;
    }
    let name = if requested_name.trim().is_empty() {
        format!("document-{}", &namespace[..namespace.len().min(12)])
    } else {
        requested_name.trim().to_string()
    };
    // Reserved so a registered app can never shadow a fixed top-level route
    // (those are matched before the by-name lookup, so a colliding name
    // would just be permanently unreachable rather than causing a conflict).
    const RESERVED_DOCUMENT_NAMES: [&str; 5] =
        ["stats.json", "stats-chart.html", "import", "documents", "apps"];
    if RESERVED_DOCUMENT_NAMES.contains(&name.as_str()) {
        anyhow::bail!("document name {name:?} is reserved");
    }

    // Not listed when the caller already told us this is a topic
    // (skip_shape_detection) - matches handle_directory_entry's own
    // listed: false for the same class of document, discovered reactively
    // rather than via this on-demand /import path. A topic belongs under
    // chat's own topics/ prefix, not as an independent top-level entry on
    // this sidecar's landing page next to real apps like tss/chat.
    let read_ticket = update_provider(provider, |p| {
        p.doc_namespace.insert(
            namespace.clone(),
            ProviderDocumentInfo {
                name,
                read_ticket: ticket.clone(),
                write_ticket: is_write_ticket.then_some(ticket.clone()),
                listed: !skip_shape_detection,
            },
        );
        ticket
    });
    spawn_provider_live_sync(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        gossip.clone(),
        presence_peers.clone(),
        namespace.clone(),
        read_ticket,
        skip_shape_detection,
    );
    Ok(format!("{}/documents/{namespace}/", path_prefix()))
}

fn query_value(query: &str, key: &str) -> Option<String> {
    form_value(query.as_bytes(), key).ok()
}

fn form_value(body: &[u8], key: &str) -> Result<String> {
    let body = std::str::from_utf8(body).context("form body is not UTF-8")?;
    for pair in body.split('&') {
        let (candidate, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode_form(candidate)? == key {
            return percent_decode_form(value);
        }
    }
    anyhow::bail!("form field {key:?} not found")
}

fn percent_decode_form(value: &str) -> Result<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut chars = value.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let hi = chars.next().context("incomplete percent escape")?;
                let lo = chars.next().context("incomplete percent escape")?;
                let pair = [hi, lo];
                let text = std::str::from_utf8(&pair).context("percent escape is not UTF-8")?;
                bytes.push(u8::from_str_radix(text, 16).context("invalid percent escape")?);
            }
            byte => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).context("decoded form value is not UTF-8")
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn set_collection_hash(
    store: &FsStore,
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    key: &'static str,
    hash: Hash,
) -> Result<()> {
    let size = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading {key} collection blob {hash}"))?
        .len() as u64;
    doc.set_hash(author, key, hash, size)
        .await
        .with_context(|| format!("setting doc entry {key}"))?;
    println!("{key}: {hash} ({size} bytes)");
    Ok(())
}

async fn latest_doc_entry(
    doc: &iroh_docs::api::Doc,
    key: &str,
) -> Result<iroh_docs::Entry> {
    doc.get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying latest doc entry {key}"))?
        .with_context(|| format!("doc entry {key} was not found after save"))
}

/// A delete was refused because the caller's own default author doesn't
/// match the entry's author. Kept as a distinct error type (rather than an
/// anyhow string) so HTTP dispatch can distinguish "not allowed" (403) from
/// any other failure (500) without parsing error text.
#[derive(Debug)]
struct AuthorMismatch {
    key: String,
}

impl std::fmt::Display for AuthorMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "doc entry {} was written by a different author; refusing to delete",
            self.key
        )
    }
}

impl std::error::Error for AuthorMismatch {}

/// Deletes the current entry at `key`, but only if it was written by
/// `author` (this process's own `docs.author_default()`) - "same signer
/// must delete", enforced at sidecar-process granularity since that's the
/// only identity bottom_up has today (one persistent default author per
/// DATA_DIR, not per HTTP caller). A key with no current entry is treated
/// as already-gone (idempotent no-op: `Ok(false)`, no `doc.del` call) -
/// deliberately not layered on `latest_doc_entry` above, since that helper
/// turns "not found" into an `Err`, which would break this idempotency.
/// Generic over any key shape - reused by `handle_delete_topic`, and
/// intended for `apps/<name>` deletion once that exists.
async fn delete_doc_entry_as_owner(
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    key: &str,
) -> Result<bool> {
    let existing = doc
        .get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying doc entry {key} before delete"))?;
    let Some(entry) = existing else {
        return Ok(false);
    };
    if entry.author() != author {
        return Err(anyhow::Error::new(AuthorMismatch {
            key: key.to_string(),
        }));
    }
    doc.del(author, key.to_string())
        .await
        .with_context(|| format!("deleting doc entry {key}"))?;
    Ok(true)
}

async fn load_or_create_endpoint_secret(bottom_up_dir: &Path) -> Result<SecretKey> {
    let path = bottom_up_dir.join(ENDPOINT_KEY_FILE);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let bytes: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("{} must contain exactly 32 bytes", path.display()))?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let secret = SecretKey::generate();
            tokio::fs::write(&path, secret.to_bytes())
                .await
                .with_context(|| format!("writing {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .await
                    .with_context(|| format!("setting permissions on {}", path.display()))?;
            }
            Ok(secret)
        }
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

async fn load_provider_info(path: &Path) -> Result<ProviderInfo> {
    match tokio::fs::read(path).await {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(provider) => Ok(provider),
            Err(error) => {
                eprintln!(
                    "ignoring provider info with unsupported shape at {}: {error}",
                    path.display()
                );
                Ok(ProviderInfo::default())
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ProviderInfo::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

async fn persist_provider_info(path: &Path, provider: &ProviderInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(provider).context("encoding provider info")?;
    tokio::fs::write(path, bytes)
        .await
        .with_context(|| format!("writing {}", path.display()))
}

fn landing_page(provider: &ProviderInfo) -> String {
    let prefix = path_prefix();
    let mut rows = String::new();
    for (namespace, doc) in &provider.doc_namespace {
        if !doc.listed {
            continue;
        }
        // Named route, not the raw /documents/<ns>/ one: that route serves
        // the same app-shell HTML (index.html, including this same
        // app.collection's asset files), but this app's own relative asset
        // references (e.g. index.html's `<script src="./chat.js">`) only
        // resolve correctly from the URL depth the named route sits at -
        // from /documents/<ns>/ instead, ./chat.js resolves to
        // /documents/<ns>/chat.js, a route this app doesn't serve, 404ing.
        rows.push_str(&format!(
            r#"<li><a href="{prefix}/{}/">{}</a><br><code>{}</code></li>"#,
            escape_html(&doc.name),
            escape_html(&doc.name),
            escape_html(namespace)
        ));
    }
    if rows.is_empty() {
        rows.push_str("<li>No local documents are currently advertised.</li>");
    }
    format!(
        r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>bottom_up documents</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem; max-width: 70rem; }}
    li {{ margin: 0 0 1rem; }}
    code {{ overflow-wrap: anywhere; }}
  </style>
</head>
<body>
  <h1>Documents</h1>
  <ul>{rows}</ul>
  <h2>Add Document</h2>
  <form method="post" action="{prefix}/import">
    <p>
      <label for="documentName">Name</label><br>
      <input id="documentName" name="name" type="text" placeholder="document name">
    </p>
    <p>
      <label for="ticket">Document ticket</label><br>
      <textarea id="ticket" name="ticket" rows="6" style="box-sizing:border-box;width:100%;"></textarea>
    </p>
    <button type="submit">Import document</button>
  </form>
</body>
</html>
"#
    )
}

/// Self-contained live chart of the transport-rate history buffer (see
/// `AppStats::transport_history`, `TRANSPORT_SAMPLE_INTERVAL`) - fetches
/// `/stats.json` on load and every `TRANSPORT_SAMPLE_INTERVAL`, and redraws
/// a plain-canvas line chart of all four byte rates over the retained
/// window. No external JS/CSS - same offline-friendly, no-CDN convention as
/// `landing_page`.
fn transport_chart_page() -> String {
    let prefix = path_prefix();
    let sample_interval_ms = TRANSPORT_SAMPLE_INTERVAL.as_millis();
    format!(
        r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>bottom_up transport rates</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem; max-width: 60rem; }}
    canvas {{ border: 1px solid #ccc; max-width: 100%; }}
    .legend {{ display: flex; gap: 1.5rem; margin: 0.5rem 0 1rem; flex-wrap: wrap; }}
    .legend span {{ display: inline-flex; align-items: center; gap: 0.4rem; }}
    .swatch {{ width: 0.9rem; height: 0.9rem; border-radius: 2px; display: inline-block; }}
    #status {{ color: #666; font-size: 0.9rem; }}
  </style>
</head>
<body>
  <h1>Transport rates</h1>
  <p id="status">Loading...</p>
  <div class="legend">
    <span><i class="swatch" style="background:#2563eb"></i>direct out</span>
    <span><i class="swatch" style="background:#16a34a"></i>direct in</span>
    <span><i class="swatch" style="background:#dc2626"></i>relay out</span>
    <span><i class="swatch" style="background:#ea580c"></i>relay in</span>
  </div>
  <canvas id="chart" width="960" height="420"></canvas>
  <script>
    const statsUrl = "{prefix}/stats.json";
    const sampleIntervalMs = {sample_interval_ms};
    const canvas = document.getElementById("chart");
    const ctx = canvas.getContext("2d");
    const statusEl = document.getElementById("status");

    function draw(history) {{
      const w = canvas.width, h = canvas.height;
      const padL = 60, padR = 10, padT = 10, padB = 30;
      ctx.clearRect(0, 0, w, h);
      if (!history || history.length === 0) {{
        ctx.fillStyle = "#666";
        ctx.fillText("No samples yet.", padL, h / 2);
        return;
      }}

      const series = [
        {{ key: "send_direct_bytes_per_sec", color: "#2563eb" }},
        {{ key: "recv_direct_bytes_per_sec", color: "#16a34a" }},
        {{ key: "send_relay_bytes_per_sec", color: "#dc2626" }},
        {{ key: "recv_relay_bytes_per_sec", color: "#ea580c" }},
      ];
      let maxRate = 1; // avoid divide-by-zero when everything is idle
      for (const point of history) {{
        for (const s of series) {{
          maxRate = Math.max(maxRate, point[s.key] || 0);
        }}
      }}
      // Round the axis ceiling up to a friendly KB/s step.
      const maxKb = Math.ceil((maxRate / 1024) / 5) * 5 || 5;
      maxRate = maxKb * 1024;

      const first = history[0].at_unix_ms;
      const last = history[history.length - 1].at_unix_ms;
      const span = Math.max(1, last - first);
      const plotW = w - padL - padR;
      const plotH = h - padT - padB;

      const x = (t) => padL + ((t - first) / span) * plotW;
      const y = (v) => padT + plotH - (v / maxRate) * plotH;

      // Axes.
      ctx.strokeStyle = "#999";
      ctx.beginPath();
      ctx.moveTo(padL, padT);
      ctx.lineTo(padL, padT + plotH);
      ctx.lineTo(padL + plotW, padT + plotH);
      ctx.stroke();

      ctx.fillStyle = "#666";
      ctx.font = "12px system-ui, sans-serif";
      ctx.fillText(maxKb + " KB/s", 4, padT + 10);
      ctx.fillText("0", 4, padT + plotH);

      const fmtTime = (ms) => new Date(ms).toLocaleTimeString();
      ctx.fillText(fmtTime(first), padL, h - 8);
      ctx.textAlign = "right";
      ctx.fillText(fmtTime(last), padL + plotW, h - 8);
      ctx.textAlign = "left";

      for (const s of series) {{
        ctx.strokeStyle = s.color;
        ctx.lineWidth = 1.5;
        ctx.beginPath();
        history.forEach((point, i) => {{
          const px = x(point.at_unix_ms);
          const py = y(point[s.key] || 0);
          if (i === 0) ctx.moveTo(px, py); else ctx.lineTo(px, py);
        }});
        ctx.stroke();
      }}
    }}

    async function refresh() {{
      try {{
        const res = await fetch(statsUrl, {{ cache: "no-store" }});
        if (!res.ok) throw new Error("HTTP " + res.status);
        const stats = await res.json();
        const history = stats.transport.history || [];
        draw(history);
        const spanMin = history.length > 1
          ? ((history[history.length - 1].at_unix_ms - history[0].at_unix_ms) / 60000).toFixed(1)
          : 0;
        statusEl.textContent = history.length + " samples covering " + spanMin + " min - last updated " + new Date().toLocaleTimeString();
      }} catch (err) {{
        statusEl.textContent = "Failed to load stats: " + err;
      }}
    }}

    refresh();
    setInterval(refresh, sampleIntervalMs);
  </script>
</body>
</html>
"##
    )
}

async fn handle_presenter_request(
    store: &FsStore,
    endpoint: &Endpoint,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
    mut stream: TcpStream,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone().context("cloning stream")?);
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .context("reading request line")?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    while {
        let mut line = String::new();
        reader.read_line(&mut line).context("reading header")?;
        !line.trim().is_empty()
    } {}

    let response = route_presenter_request(
        store,
        endpoint,
        &[],
        app_hash,
        root_hash,
        pages_hash,
        false,
        path,
    )
    .await;
    match response {
        Ok((status, content_type, body)) => {
            write_http_response(&mut stream, status, content_type, &body)
        }
        Err(error) => {
            let body = format!("{}\n", error);
            write_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
        }
    }
}

/// Generic, app-agnostic collection read: any hash, any document. Doesn't need
/// a document's presenter state (app/root/pages keys) at all, just the store.
async fn read_generic_collection(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    hash: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    let hash = Hash::from_str(hash).context("parsing collection hash")?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let collection = load_collection(store, hash, "requested")
        .await
        .with_context(|| format!("loading collection {hash}"))?;
    let response = CollectionResponse {
        hash: hash.to_string(),
        entries: collection
            .iter()
            .map(|(name, hash)| CollectionEntryResponse {
                name: name.clone(),
                hash: hash.to_string(),
            })
            .collect(),
    };
    Ok((
        "200 OK",
        "application/json",
        serde_json::to_vec_pretty(&response).context("encoding collection response")?,
    ))
}

/// Generic, app-agnostic blob read: same reasoning as `read_generic_collection`.
async fn read_generic_blob(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    rest: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    let (hash, name) = rest.split_once('/').unwrap_or((rest, "blob"));
    let hash = Hash::from_str(hash).context("parsing blob hash")?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let bytes = store.get_bytes(hash).await.context("reading blob")?;
    Ok(("200 OK", mime_for_name(name), bytes.to_vec()))
}

async fn route_presenter_request(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
    can_write: bool,
    path: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    if path == "/tss" {
        return Ok((
            "302 Found",
            "text/plain; charset=utf-8",
            b"see /tss/\n".to_vec(),
        ));
    }
    if path == "/root.json" {
        let config = RootConfig {
            app_collection_hash: app_hash.to_string(),
            root_page_collection_hash: root_hash.to_string(),
            pages_collection_hash: pages_hash.to_string(),
            can_write,
        };
        return Ok((
            "200 OK",
            "application/json",
            serde_json::to_vec_pretty(&config).context("encoding root config")?,
        ));
    }
    if let Some(hash) = path.strip_prefix("/collection/") {
        return read_generic_collection(store, endpoint, provider_ids, hash).await;
    }
    if let Some(rest) = path.strip_prefix("/blob/") {
        return read_generic_blob(store, endpoint, provider_ids, rest).await;
    }
    if path == "/" || path == "/index.html" {
        return app_collection_entry(store, endpoint, provider_ids, app_hash, "index.html").await;
    }
    if let Some(name) = path.strip_prefix('/') {
        if !name.is_empty() && !name.contains('/') {
            if let Ok(response) =
                app_collection_entry(store, endpoint, provider_ids, app_hash, name).await
            {
                return Ok(response);
            }
        }
    }
    Ok((
        "404 Not Found",
        "text/plain; charset=utf-8",
        b"not found\n".to_vec(),
    ))
}

/// Serves any single named entry from an app's `app.collection` - not just a
/// fixed enumeration of "known" filenames. An app's own `index.html` decides
/// what else it references (its own `.css`/`.js` under whatever name it
/// likes, images, fonts, ...); the server doesn't need to know the set in
/// advance, the same way `/blob/<hash>/<name>` doesn't. Content-type comes
/// from `mime_for_name`, and both the collection root and the resolved entry
/// go through `ensure_local` first, matching the fetch-on-miss behavior
/// `/collection` and `/blob` already have.
async fn app_collection_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    app_hash: Hash,
    name: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    ensure_local(store, endpoint, provider_ids, app_hash).await?;
    let collection = load_collection(store, app_hash, "app")
        .await
        .context("loading app collection")?;
    let hash = collection_hash_by_name(&collection, name)?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let bytes = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading app asset {name}"))?;
    Ok(("200 OK", mime_for_name(name), bytes.to_vec()))
}

fn collection_hash_by_name(collection: &Collection, name: &str) -> Result<Hash> {
    collection
        .iter()
        .find_map(|(candidate, hash)| (candidate == name).then_some(*hash))
        .with_context(|| format!("collection has no entry named {name}"))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    // See write_async_http_response's comment: JSON is always a live read
    // of mutable state, never content-addressed, so it must never be cached.
    let cache_control = if content_type == "application/json" {
        "cache-control: no-store\r\n"
    } else {
        ""
    };
    if status == "302 Found" {
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing redirect response headers")?;
    } else {
        write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing response headers")?;
    }
    stream.write_all(body).context("writing response body")
}

fn mime_for_name(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    if name.ends_with(".png") {
        "image/png"
    } else if name.ends_with(".jpg") || name.ends_with(".jpeg") {
        "image/jpeg"
    } else if name.ends_with(".gif") {
        "image/gif"
    } else if name.ends_with(".webp") {
        "image/webp"
    } else if name.ends_with(".svg") {
        "image/svg+xml"
    } else if name.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if name.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if name.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

async fn verify_collection(store: &FsStore, hash: Hash, label: &str) -> Result<()> {
    let loaded = load_collection(store, hash, label)
        .await
        .with_context(|| format!("loading {label} collection by hash"))?;
    println!("loaded {label} collection entries:");
    for (name, hash) in loaded.iter() {
        let bytes = store
            .get_bytes(*hash)
            .await
            .with_context(|| format!("reading {label} collection blob {name} ({hash})"))?;
        println!("  {name}: {hash} ({} bytes)", bytes.len());
    }
    Ok(())
}

fn repo_root() -> Result<PathBuf> {
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn runtime_dir(repo_root: &Path) -> PathBuf {
    std::env::var_os(DATA_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("bottom_up"))
}

async fn start_iroh_services_client(
    runtime_dir: &Path,
    endpoint: &Endpoint,
    endpoint_name: &str,
) -> Result<Option<iroh_services::Client>> {
    let key_path = runtime_dir.join(IROH_SERVICES_API_KEY_FILE);
    let key = match tokio::fs::read_to_string(&key_path).await {
        Ok(key) => key.trim().to_string(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", key_path.display())),
    };
    if key.is_empty() {
        return Ok(None);
    }

    println!("waiting for Iroh endpoint to report online before starting iroh-services client");
    endpoint.online().await;

    let client = iroh_services::Client::builder(endpoint)
        .api_secret_from_str(&key)?
        .name(endpoint_name)?
        .build()
        .await
        .context("starting iroh-services client")?;
    client
        .ping()
        .await
        .context("pinging iroh-services after client startup")?;
    println!("iroh-services metrics client started as {endpoint_name}");
    Ok(Some(client))
}

#[derive(Serialize)]
struct StatsSnapshot {
    endpoint_id: String,
    uptime_ms: u64,
    started_at_unix_ms: u64,
    docs_alpn: DocsAlpnStatsSnapshot,
    document_sync: DocumentSyncStatsSnapshot,
    content_hydration: ContentHydrationStatsSnapshot,
    http: HttpStatsSnapshot,
    transport: TransportStatsSnapshot,
}

#[derive(Serialize)]
struct DocsAlpnStatsSnapshot {
    attempts: u64,
    successes: u64,
    failures: u64,
    timeouts: u64,
    self_skips: u64,
}

#[derive(Serialize)]
struct DocumentSyncStatsSnapshot {
    resyncs: u64,
    restarts: u64,
    insert_local: u64,
    insert_remote: u64,
    content_ready: u64,
    pending_content_ready: u64,
    neighbor_up: u64,
    neighbor_down: u64,
}

#[derive(Serialize)]
struct ContentHydrationStatsSnapshot {
    downloaded_blobs: u64,
    downloaded_bytes: u64,
    download_duration_ms: u64,
    bytes_per_second: u64,
    already_local: u64,
    download_failures: u64,
    provider_attempts: u64,
    provider_failures: u64,
}

#[derive(Serialize)]
struct HttpStatsSnapshot {
    requests: u64,
    responses: u64,
    response_body_bytes: u64,
    requests_by_route: BTreeMap<String, u64>,
    responses_by_status: BTreeMap<String, u64>,
}

#[derive(Serialize)]
struct TransportStatsSnapshot {
    transport_metrics_available: bool,
    // Cumulative byte counters since process start, read straight from
    // `Endpoint::metrics()` (real AtomicU64 counters in this build - iroh's
    // "metrics" feature, which gates iroh-metrics' Counter type, is on by
    // default and confirmed enabled via `cargo metadata`'s resolved feature
    // list; this is unrelated to iroh-gossip's own separate "metrics"
    // feature, which is NOT enabled and makes that crate's own counters
    // permanent no-ops).
    send_direct_bytes: Option<u64>,
    send_relay_bytes: Option<u64>,
    recv_direct_bytes: Option<u64>,
    recv_relay_bytes: Option<u64>,
    // Rate since the previous time this snapshot was taken (any caller,
    // any interval) - null on the first snapshot after startup, since
    // there's no prior sample to diff against.
    send_direct_bytes_per_sec: Option<f64>,
    send_relay_bytes_per_sec: Option<f64>,
    recv_direct_bytes_per_sec: Option<f64>,
    recv_relay_bytes_per_sec: Option<f64>,
    rate_interval_ms: Option<u64>,
    // Fixed-cadence rate history (see TRANSPORT_SAMPLE_INTERVAL), oldest
    // first, for driving a live rate chart. The four *_bytes_per_sec/
    // rate_interval_ms fields above always mirror history's last element -
    // duplicated at the top level so a consumer that only wants "the
    // current rate" doesn't have to reach into the array.
    history: Vec<TransportRateSample>,
    note: &'static str,
}

/// Last-observed transport byte counters, kept to derive a rate on the next
/// periodic sample. Counters are endpoint-wide totals across all peers, not
/// per-peer.
struct TransportSample {
    at: Instant,
    send_direct: u64,
    send_relay: u64,
    recv_direct: u64,
    recv_relay: u64,
}

/// One fixed-interval transport-rate observation, retained in a rolling
/// buffer for charting.
#[derive(Clone, Serialize)]
struct TransportRateSample {
    at_unix_ms: u64,
    interval_ms: u64,
    send_direct_bytes_per_sec: f64,
    send_relay_bytes_per_sec: f64,
    recv_direct_bytes_per_sec: f64,
    recv_relay_bytes_per_sec: f64,
}

struct AppStats {
    endpoint_id: String,
    // Present once the real Iroh endpoint is bound (serve_document_host);
    // absent in the `stats_snapshot()` "uninitialized" fallback path, where
    // transport stats simply report unavailable rather than panicking.
    endpoint: Option<Endpoint>,
    transport_prev: StdMutex<Option<TransportSample>>,
    transport_history: StdMutex<VecDeque<TransportRateSample>>,
    started: Instant,
    started_at_unix_ms: u64,
    docs_alpn_attempts: AtomicU64,
    docs_alpn_successes: AtomicU64,
    docs_alpn_failures: AtomicU64,
    docs_alpn_timeouts: AtomicU64,
    docs_alpn_self_skips: AtomicU64,
    doc_resyncs: AtomicU64,
    doc_restarts: AtomicU64,
    doc_insert_local: AtomicU64,
    doc_insert_remote: AtomicU64,
    doc_content_ready: AtomicU64,
    doc_pending_content_ready: AtomicU64,
    doc_neighbor_up: AtomicU64,
    doc_neighbor_down: AtomicU64,
    blob_downloaded_count: AtomicU64,
    blob_downloaded_bytes: AtomicU64,
    blob_download_duration_ms: AtomicU64,
    blob_already_local: AtomicU64,
    blob_download_failures: AtomicU64,
    blob_provider_attempts: AtomicU64,
    blob_provider_failures: AtomicU64,
    http_requests: AtomicU64,
    http_responses: AtomicU64,
    http_response_body_bytes: AtomicU64,
    http_requests_by_route: StdMutex<BTreeMap<String, u64>>,
    http_responses_by_status: StdMutex<BTreeMap<String, u64>>,
}

impl AppStats {
    fn new(endpoint_id: String) -> Self {
        Self {
            endpoint_id,
            endpoint: None,
            transport_prev: StdMutex::new(None),
            transport_history: StdMutex::new(VecDeque::new()),
            started: Instant::now(),
            started_at_unix_ms: unix_now_ms(),
            docs_alpn_attempts: AtomicU64::new(0),
            docs_alpn_successes: AtomicU64::new(0),
            docs_alpn_failures: AtomicU64::new(0),
            docs_alpn_timeouts: AtomicU64::new(0),
            docs_alpn_self_skips: AtomicU64::new(0),
            doc_resyncs: AtomicU64::new(0),
            doc_restarts: AtomicU64::new(0),
            doc_insert_local: AtomicU64::new(0),
            doc_insert_remote: AtomicU64::new(0),
            doc_content_ready: AtomicU64::new(0),
            doc_pending_content_ready: AtomicU64::new(0),
            doc_neighbor_up: AtomicU64::new(0),
            doc_neighbor_down: AtomicU64::new(0),
            blob_downloaded_count: AtomicU64::new(0),
            blob_downloaded_bytes: AtomicU64::new(0),
            blob_download_duration_ms: AtomicU64::new(0),
            blob_already_local: AtomicU64::new(0),
            blob_download_failures: AtomicU64::new(0),
            blob_provider_attempts: AtomicU64::new(0),
            blob_provider_failures: AtomicU64::new(0),
            http_requests: AtomicU64::new(0),
            http_responses: AtomicU64::new(0),
            http_response_body_bytes: AtomicU64::new(0),
            http_requests_by_route: StdMutex::new(BTreeMap::new()),
            http_responses_by_status: StdMutex::new(BTreeMap::new()),
        }
    }

    fn with_endpoint(endpoint: Endpoint) -> Self {
        let mut stats = Self::new(endpoint.id().to_string());
        stats.endpoint = Some(endpoint);
        stats
    }

    /// Called on a fixed `TRANSPORT_SAMPLE_INTERVAL` cadence by
    /// `spawn_transport_sampler`, independent of any `/stats.json` request.
    /// Diffs the live counters against the previous tick and appends one
    /// evenly-spaced sample to the rolling history buffer.
    fn record_transport_sample(&self) {
        let Some(endpoint) = &self.endpoint else {
            return;
        };
        let metrics = endpoint.metrics();
        let send_direct = metrics.socket.send_ipv4.get() + metrics.socket.send_ipv6.get();
        let send_relay = metrics.socket.send_relay.get();
        let recv_direct = metrics.socket.recv_data_ipv4.get() + metrics.socket.recv_data_ipv6.get();
        let recv_relay = metrics.socket.recv_data_relay.get();
        let now = Instant::now();

        let mut prev = self
            .transport_prev
            .lock()
            .expect("transport_prev lock poisoned");
        if let Some(p) = prev.as_ref() {
            let elapsed = now.duration_since(p.at).as_secs_f64();
            // Guard against a zero-length window and against any counter
            // appearing to go backwards (shouldn't happen within one
            // process's lifetime, but a saturating diff would silently
            // under-report rather than emit a nonsense negative rate).
            if elapsed > 0.0
                && send_direct >= p.send_direct
                && send_relay >= p.send_relay
                && recv_direct >= p.recv_direct
                && recv_relay >= p.recv_relay
            {
                let sample = TransportRateSample {
                    at_unix_ms: unix_now_ms(),
                    interval_ms: (elapsed * 1000.0) as u64,
                    send_direct_bytes_per_sec: (send_direct - p.send_direct) as f64 / elapsed,
                    send_relay_bytes_per_sec: (send_relay - p.send_relay) as f64 / elapsed,
                    recv_direct_bytes_per_sec: (recv_direct - p.recv_direct) as f64 / elapsed,
                    recv_relay_bytes_per_sec: (recv_relay - p.recv_relay) as f64 / elapsed,
                };
                let mut history = self
                    .transport_history
                    .lock()
                    .expect("transport_history lock poisoned");
                if history.len() >= TRANSPORT_HISTORY_CAPACITY {
                    history.pop_front();
                }
                history.push_back(sample);
            }
        }
        *prev = Some(TransportSample {
            at: now,
            send_direct,
            send_relay,
            recv_direct,
            recv_relay,
        });
    }

    fn transport_snapshot(&self) -> TransportStatsSnapshot {
        let Some(endpoint) = &self.endpoint else {
            return TransportStatsSnapshot {
                transport_metrics_available: false,
                send_direct_bytes: None,
                send_relay_bytes: None,
                recv_direct_bytes: None,
                recv_relay_bytes: None,
                send_direct_bytes_per_sec: None,
                send_relay_bytes_per_sec: None,
                recv_direct_bytes_per_sec: None,
                recv_relay_bytes_per_sec: None,
                rate_interval_ms: None,
                history: Vec::new(),
                note: "no live Iroh endpoint attached to this stats instance",
            };
        };

        let metrics = endpoint.metrics();
        let send_direct = metrics.socket.send_ipv4.get() + metrics.socket.send_ipv6.get();
        let send_relay = metrics.socket.send_relay.get();
        let recv_direct = metrics.socket.recv_data_ipv4.get() + metrics.socket.recv_data_ipv6.get();
        let recv_relay = metrics.socket.recv_data_relay.get();

        let history: Vec<TransportRateSample> = self
            .transport_history
            .lock()
            .expect("transport_history lock poisoned")
            .iter()
            .cloned()
            .collect();
        let latest = history.last();

        TransportStatsSnapshot {
            transport_metrics_available: true,
            send_direct_bytes: Some(send_direct),
            send_relay_bytes: Some(send_relay),
            recv_direct_bytes: Some(recv_direct),
            recv_relay_bytes: Some(recv_relay),
            send_direct_bytes_per_sec: latest.map(|s| s.send_direct_bytes_per_sec),
            send_relay_bytes_per_sec: latest.map(|s| s.send_relay_bytes_per_sec),
            recv_direct_bytes_per_sec: latest.map(|s| s.recv_direct_bytes_per_sec),
            recv_relay_bytes_per_sec: latest.map(|s| s.recv_relay_bytes_per_sec),
            rate_interval_ms: latest.map(|s| s.interval_ms),
            history,
            note: "cumulative bytes and history are endpoint-wide totals across all peers, not broken out per remote",
        }
    }

    fn snapshot(&self) -> StatsSnapshot {
        let downloaded_bytes = load_atomic(&self.blob_downloaded_bytes);
        let download_duration_ms = load_atomic(&self.blob_download_duration_ms);
        let bytes_per_second = if download_duration_ms == 0 {
            0
        } else {
            downloaded_bytes.saturating_mul(1000) / download_duration_ms
        };
        StatsSnapshot {
            endpoint_id: self.endpoint_id.clone(),
            uptime_ms: self.started.elapsed().as_millis() as u64,
            started_at_unix_ms: self.started_at_unix_ms,
            docs_alpn: DocsAlpnStatsSnapshot {
                attempts: load_atomic(&self.docs_alpn_attempts),
                successes: load_atomic(&self.docs_alpn_successes),
                failures: load_atomic(&self.docs_alpn_failures),
                timeouts: load_atomic(&self.docs_alpn_timeouts),
                self_skips: load_atomic(&self.docs_alpn_self_skips),
            },
            document_sync: DocumentSyncStatsSnapshot {
                resyncs: load_atomic(&self.doc_resyncs),
                restarts: load_atomic(&self.doc_restarts),
                insert_local: load_atomic(&self.doc_insert_local),
                insert_remote: load_atomic(&self.doc_insert_remote),
                content_ready: load_atomic(&self.doc_content_ready),
                pending_content_ready: load_atomic(&self.doc_pending_content_ready),
                neighbor_up: load_atomic(&self.doc_neighbor_up),
                neighbor_down: load_atomic(&self.doc_neighbor_down),
            },
            content_hydration: ContentHydrationStatsSnapshot {
                downloaded_blobs: load_atomic(&self.blob_downloaded_count),
                downloaded_bytes,
                download_duration_ms,
                bytes_per_second,
                already_local: load_atomic(&self.blob_already_local),
                download_failures: load_atomic(&self.blob_download_failures),
                provider_attempts: load_atomic(&self.blob_provider_attempts),
                provider_failures: load_atomic(&self.blob_provider_failures),
            },
            http: HttpStatsSnapshot {
                requests: load_atomic(&self.http_requests),
                responses: load_atomic(&self.http_responses),
                response_body_bytes: load_atomic(&self.http_response_body_bytes),
                requests_by_route: self
                    .http_requests_by_route
                    .lock()
                    .map(|routes| routes.clone())
                    .unwrap_or_default(),
                responses_by_status: self
                    .http_responses_by_status
                    .lock()
                    .map(|statuses| statuses.clone())
                    .unwrap_or_default(),
            },
            transport: self.transport_snapshot(),
        }
    }
}

fn load_atomic(value: &AtomicU64) -> u64 {
    value.load(Ordering::Relaxed)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn stats_snapshot() -> StatsSnapshot {
    APP_STATS
        .get()
        .map(|stats| stats.snapshot())
        .unwrap_or_else(|| AppStats::new("uninitialized".to_string()).snapshot())
}

fn with_stats(action: impl FnOnce(&AppStats)) {
    if let Some(stats) = APP_STATS.get() {
        action(stats);
    }
}

fn increment(value: &AtomicU64) {
    value.fetch_add(1, Ordering::Relaxed);
}

fn record_docs_alpn_attempt() {
    with_stats(|stats| increment(&stats.docs_alpn_attempts));
}

fn record_docs_alpn_success() {
    with_stats(|stats| increment(&stats.docs_alpn_successes));
}

fn record_docs_alpn_failure() {
    with_stats(|stats| increment(&stats.docs_alpn_failures));
}

fn record_docs_alpn_timeout() {
    with_stats(|stats| increment(&stats.docs_alpn_timeouts));
}

fn record_docs_alpn_self_skip() {
    with_stats(|stats| increment(&stats.docs_alpn_self_skips));
}

fn record_live_sync_restart() {
    with_stats(|stats| increment(&stats.doc_restarts));
}

fn record_doc_resync() {
    with_stats(|stats| increment(&stats.doc_resyncs));
}

fn record_doc_insert_local() {
    with_stats(|stats| increment(&stats.doc_insert_local));
}

fn record_doc_insert_remote() {
    with_stats(|stats| increment(&stats.doc_insert_remote));
}

fn record_doc_content_ready() {
    with_stats(|stats| increment(&stats.doc_content_ready));
}

fn record_doc_pending_content_ready() {
    with_stats(|stats| increment(&stats.doc_pending_content_ready));
}

fn record_doc_neighbor_up() {
    with_stats(|stats| increment(&stats.doc_neighbor_up));
}

fn record_doc_neighbor_down() {
    with_stats(|stats| increment(&stats.doc_neighbor_down));
}

fn record_blob_already_local() {
    with_stats(|stats| increment(&stats.blob_already_local));
}

fn record_blob_provider_attempt() {
    with_stats(|stats| increment(&stats.blob_provider_attempts));
}

fn record_blob_provider_failure() {
    with_stats(|stats| increment(&stats.blob_provider_failures));
}

fn record_blob_download_failure() {
    with_stats(|stats| increment(&stats.blob_download_failures));
}

fn record_blob_download_success(bytes: u64, duration_ms: u64) {
    with_stats(|stats| {
        increment(&stats.blob_downloaded_count);
        stats
            .blob_downloaded_bytes
            .fetch_add(bytes, Ordering::Relaxed);
        stats
            .blob_download_duration_ms
            .fetch_add(duration_ms.max(1), Ordering::Relaxed);
    });
}

fn record_http_request(method: &str, path: &str) {
    with_stats(|stats| {
        increment(&stats.http_requests);
        let key = format!("{} {}", method, normalized_route(path));
        if let Ok(mut routes) = stats.http_requests_by_route.lock() {
            *routes.entry(key).or_default() += 1;
        }
    });
}

fn record_http_response(status: &str, body_bytes: u64) {
    with_stats(|stats| {
        increment(&stats.http_responses);
        stats
            .http_response_body_bytes
            .fetch_add(body_bytes, Ordering::Relaxed);
        if let Ok(mut statuses) = stats.http_responses_by_status.lock() {
            *statuses.entry(status.to_string()).or_default() += 1;
        }
    });
}

fn normalized_route(path: &str) -> &'static str {
    if path == "/" {
        "/"
    } else if path == "/stats.json" {
        "/stats.json"
    } else if path == "/stats-chart.html" {
        "/stats-chart.html"
    } else if path == "/import" {
        "/import"
    } else if document_route_path(path).is_some() {
        "/documents/*"
    } else if top_level_named_path(path).is_some() {
        "/<name>/*"
    } else {
        "other"
    }
}

#[derive(Serialize)]
struct RootConfig {
    app_collection_hash: String,
    root_page_collection_hash: String,
    pages_collection_hash: String,
    can_write: bool,
}

#[derive(Deserialize)]
struct StoredCollectionMeta {
    header: [u8; 13],
    names: Vec<String>,
}

#[derive(Serialize)]
struct CollectionResponse {
    hash: String,
    entries: Vec<CollectionEntryResponse>,
}

#[derive(Serialize)]
struct CollectionEntryResponse {
    name: String,
    hash: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct ProviderInfo {
    endpoint_id: String,
    endpoint_addr: String,
    doc_namespace: BTreeMap<String, ProviderDocumentInfo>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ProviderDocumentInfo {
    name: String,
    read_ticket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    write_ticket: Option<String>,
    /// Whether this document should appear on the `/apps/` landing page.
    /// True for real top-level apps (tss, and anything imported by hand via
    /// `/import`); false for documents discovered dynamically as a directory
    /// app's children (e.g. chat topics), which would otherwise clutter the
    /// same shared listing every app appears on. Defaults to true so
    /// existing persisted entries, written before this field existed,
    /// continue to be listed exactly as before.
    #[serde(default = "default_listed")]
    listed: bool,
}

fn default_listed() -> bool {
    true
}

struct ReceiverNode {
    receiver_dir: PathBuf,
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    iroh_router: iroh::protocol::Router,
    _services_client: Option<iroh_services::Client>,
}

struct ProviderPresenterState {
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
}

#[derive(Clone, Default)]
struct ImportProgress {
    step: String,
    detail: String,
    done: bool,
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ReceiverImportState {
    app_collection_hash: String,
    root_page_collection_hash: String,
    pages_collection_hash: String,
    #[serde(default)]
    app_collection_timestamp: Option<u64>,
    #[serde(default)]
    root_page_collection_timestamp: Option<u64>,
    #[serde(default)]
    pages_collection_timestamp: Option<u64>,
    doc_namespace: String,
    page_count: usize,
    asset_count: usize,
    #[serde(default)]
    read_ticket: Option<String>,
    #[serde(default)]
    write_ticket: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PagePathEntry {
    name: String,
    hash: String,
}

#[derive(Deserialize)]
struct SavePageRequest {
    page_hash: String,
    page_name: String,
    html: String,
    path: Vec<PagePathEntry>,
}

#[derive(Deserialize, Serialize)]
struct NamedPathRequest {
    path: Vec<PagePathEntry>,
    name: String,
}

#[derive(Deserialize)]
struct LinkPageRequest {
    path: Vec<PagePathEntry>,
    name: String,
    hash: String,
}

#[derive(Deserialize)]
struct DeletePageRequest {
    path: Vec<PagePathEntry>,
    hash: String,
}

#[derive(Serialize)]
struct SavePageResponse {
    page_collection_hash: String,
    root_page_collection_hash: String,
    pages_collection_hash: String,
    path: Vec<PagePathEntry>,
}

struct PageHashChange {
    name: String,
    old_hash: Hash,
    new_hash: Hash,
}

struct DocumentMutation {
    root_page_hash: Hash,
    pages_hash: Hash,
    response: SavePageResponse,
}

impl DocumentMutation {
    fn new(
        page_collection_hash: Hash,
        root_page_hash: Hash,
        pages_hash: Hash,
        path: Vec<PagePathEntry>,
    ) -> Self {
        Self {
            root_page_hash,
            pages_hash,
            response: SavePageResponse {
                page_collection_hash: page_collection_hash.to_string(),
                root_page_collection_hash: root_page_hash.to_string(),
                pages_collection_hash: pages_hash.to_string(),
                path,
            },
        }
    }
}

struct PageIndexEdit {
    remove_name: Option<String>,
    remove_hash: Option<Hash>,
    upsert: Option<(String, Hash)>,
}

impl PageIndexEdit {
    fn remove(name: &str, hash: Hash) -> Self {
        Self {
            remove_name: Some(name.to_string()),
            remove_hash: Some(hash),
            upsert: None,
        }
    }

    fn upsert(name: &str, hash: Hash) -> Self {
        Self {
            remove_name: None,
            remove_hash: None,
            upsert: Some((name.to_string(), hash)),
        }
    }

    fn removes(&self, entry_name: &str, hash: Hash) -> bool {
        self.remove_name
            .as_ref()
            .is_some_and(|name| entry_name == format!("page::{name}"))
            || self.remove_hash.is_some_and(|candidate| candidate == hash)
    }

    fn replaces_name(&self, entry_name: &str) -> bool {
        self.upsert
            .as_ref()
            .is_some_and(|(name, _)| entry_name == format!("page::{name}"))
    }
}
