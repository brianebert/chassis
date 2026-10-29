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
// "Create app" via an ephemeral Tenki (https://tenki.cloud) sandbox agent -
// see the design plan for the full transport-split rationale. Every secret
// here is file-based (env var holds a path, not the value), extending the
// existing IROH_SERVICES_API_KEY_FILE convention to credentials that, unlike
// that one, aren't per-sidecar-provisioned.
const TENKI_API_KEY_FILE_ENV: &str = "BOTTOM_UP_TENKI_API_KEY_FILE";
// The Anthropic key is no longer read by chassis at all - the template's
// own write-secret-env build step bakes in the literal placeholder
// "secrets://CLAUDE_KEY", and Tenki's own Secrets/Policies mechanism
// substitutes the real value only on an outbound call to api.anthropic.com
// that matches the "claude-api" request policy. See CLAUDE_SECRET_POLICY
// below for the session-time opt-in this requires.
const CLAUDE_SECRET_POLICY: &str = "claude-api";
// Reverse-proxy mode: when set, this sidecar never holds the real Tenki API
// key at all - it signs every Tenki call with its own iroh identity key
// (which it already has unconditionally) and sends it to another chassis
// instance's /tenki-proxy/<method> route instead of api.tenki.cloud
// directly. That instance (e.g. nobody.news) holds the real key, checks the
// caller's EndpointId against TENKI_PROXY_WHITELIST_FILE_ENV, verifies the
// signature, then forwards to the real Tenki API on the caller's behalf.
// Mutually exclusive with TENKI_API_KEY_FILE_ENV in practice - if both are
// set, proxied mode wins (see load_tenki_config).
const TENKI_PROXY_URL_ENV: &str = "BOTTOM_UP_TENKI_PROXY_URL";
// Overrides the message /create-app's page shows in "disabled" mode (see
// handle_whitelist_status_request) in place of the default "App creation
// is not configured on this sidecar." - set only on nobody.news, where
// create-app is permanently disabled (BOTTOM_UP_TENKI_PROXY_ONLY) and
// visitors should be told to self-host their own chassis instead. Every
// other sidecar keeps the default, unset. Rendered via the page's own
// `textContent` assignment, so this is always plain text - deliberately
// not turned into a real link yet, since there is no installer download to
// point it at.
const CREATE_APP_DISABLED_MESSAGE_ENV: &str = "BOTTOM_UP_CREATE_APP_DISABLED_MESSAGE";
// Set on whichever sidecar holds the real Tenki key purely to serve
// /tenki-proxy/<method> on other, whitelisted sidecars' behalf (nobody.news)
// - NOT to imply that host's own local /create-app should also work. Direct
// mode's whole point is "this process can call Tenki with its own key," and
// nothing about that check involves the whitelist at all (the whitelist only
// ever gated the proxy route) - so a Direct-mode host's own /create-app
// silently bypassed the whitelist entirely, letting anyone who can reach its
// public web UI spend real money with no check whatsoever. Confirmed live
// 2026-09-26 on nobody.news, whose own EndpointId is deliberately excluded
// from the whitelist precisely because it's not supposed to be a caller of
// its own key this way. Set this to disable the local /create-app UI/POST
// entirely on such a host, independent of whether Tenki secrets are
// otherwise configured for the proxy route's own forwarding use.
const TENKI_PROXY_ONLY_ENV: &str = "BOTTOM_UP_TENKI_PROXY_ONLY";
// Only meaningful on the sidecar acting as the proxy (holds the real key).
// Plain newline-delimited file, one hex EndpointId per line, '#' comments -
// deliberately not a chassis doc: every other piece of shared state in this
// project (presence/, topics/, apps/) is meant to replicate to peers, but a
// proxy whitelist is node-local security config that should NOT be more
// widely readable/writable than the one process enforcing it. Maintained by
// hand for now, no dynamic provisioning.
const TENKI_PROXY_WHITELIST_FILE_ENV: &str = "BOTTOM_UP_TENKI_PROXY_WHITELIST_FILE";
// Replay-protection window for a proxied request's signature: timestamp_ms
// must be within this many ms of the proxy's own clock, and (endpoint_id,
// nonce) must not have been seen before within the same window - tracked
// in-memory only (see TENKI_PROXY_SEEN_NONCES), not persisted. A proxy
// restart has a brief window where a very recent nonce could theoretically
// replay - accepted as proportionate for a first pass.
const TENKI_PROXY_SIGNATURE_WINDOW_MS: u64 = 60_000;
// A pseudo-method on the same /tenki-proxy/<method> route - never forwarded
// to Tenki, answered locally instead. Deliberately kebab-case, unlike every
// real Tenki method (WhoAmI, CreateSession, ...), so it can never collide
// with or be mistaken for a real upstream RPC name.
const TENKI_CHECK_WHITELIST_METHOD: &str = "chassis-check-whitelist";
const TENKI_BUDGET_USD_ENV: &str = "BOTTOM_UP_TENKI_BUDGET_USD";
const TENKI_MODEL_ENV: &str = "BOTTOM_UP_TENKI_MODEL";
const TENKI_POLL_INTERVAL_SECS_ENV: &str = "BOTTOM_UP_TENKI_POLL_INTERVAL_SECS";
// The harness now ships as a prebuilt Tenki Template (git-context checkout +
// `pip install` baked into the snapshot at build time, `ready_when` on port
// 8080) rather than being cloned fresh every session - confirmed live
// 2026-09-18 to cut session boot from ~60s to ~11s. Updating harness.py
// requires rebuilding this template (BuildTemplate) before a new commit
// takes effect - it's no longer picked up automatically per session.
const TENKI_TEMPLATE_ID_ENV: &str = "BOTTOM_UP_TENKI_TEMPLATE_ID";
const TENKI_DEFAULT_BUDGET_USD: f64 = 1.00;
const TENKI_DEFAULT_MODEL: &str = "claude-sonnet-5";
const TENKI_DEFAULT_POLL_INTERVAL_SECS: u64 = 3;
// Memory-snapshot template (runAt: build, snapshotMode: memory) - built with
// BUDGET_USD/MODEL baked in, and ANTHROPIC_API_KEY baked in as the literal
// placeholder "secrets://CLAUDE_KEY" (see CLAUDE_SECRET_POLICY - chassis
// itself never holds this key) - see run_create_app_session, which launches
// it via registry_ref rather than this id directly. Boots in ~1-3s versus
// the filesystem-snapshot template's ~11-14s.
//
// 2026-09-21: switched from the 1 CPU/1024MB build
// (01a0c14e-4497-79c8-ab9a-3969f3b48d4a, "app-creator-harness-bound-test")
// to a 1 CPU/4096MB one of the same spec ("app-creator-harness-bound-4gb")
// - the harness kept hitting memory pressure on real multi-turn sessions.
// A memory-snapshot session's resources can never be reduced below the
// shape captured at build time (confirmed via a real failed_precondition
// error), so CREATE_SESSION_MEMORY_MB below must be bumped in lockstep
// with whichever template this points at, not left at the old default.
//
// Rollback chain, oldest first: the original filesystem-snapshot template
// (01a0b20e-ebff-7af0-add4-b7227316f9a3, no captured-shape restriction,
// still launchable via template_spec_id/registry_ref alike) and the first
// 1024MB memory-snapshot build (01a0c14e-4497-79c8-ab9a-3969f3b48d4a) are
// both kept as documented fallbacks: set BOTTOM_UP_TENKI_TEMPLATE_ID to
// either if this one misbehaves (and CREATE_SESSION_MEMORY_MB back to
// 1024 for the memory-snapshot one specifically).
const TENKI_DEFAULT_TEMPLATE_ID: &str = "01a0c663-9b8c-78e1-a515-f19b94f5c075";
// Must be >= whatever memoryMb the current TENKI_DEFAULT_TEMPLATE_ID build
// captured - see the comment above.
const CREATE_SESSION_MEMORY_MB: u32 = 4096;
const TENKI_API_BASE: &str = "https://api.tenki.cloud/tenki.sandbox.v1.SandboxService";
// Hard safety-net cap against runaway billing if chassis itself crashes
// mid-session - enforced cooperatively inside run_create_app_session_inner's
// own polling loops, not via an external cancelling timeout, so the
// guaranteed TerminateSession cleanup in run_create_app_session still runs
// on expiry rather than being dropped mid-flight.
const TENKI_SESSION_MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);
/// Every HTTP call this process makes to Tenki's own control-plane API or
/// to a harness's `/status`/`/export` inside a sandbox goes through a
/// client built with this timeout - confirmed live that a wedged harness
/// (or a stalled edge route) can otherwise hang `reqwest::Client::new()`'s
/// unbounded `.send().await` forever, which blocks the *entire* enclosing
/// loop iteration - including the next checks against
/// `TENKI_SESSION_MAX_LIFETIME` and the user's own Stop button - rather
/// than surfacing as the ordinary, already-handled transient failure
/// `MAX_CONSECUTIVE_POLL_FAILURES` exists for. This is what actually makes
/// that retry/timeout machinery reachable at all.
const TENKI_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

fn tenki_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(TENKI_HTTP_TIMEOUT)
        .build()
        .expect("building Tenki HTTP client")
}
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

/// Read fresh per request from this shared handle rather than reloaded from
/// a JSON file on every request - a request-path read never touches disk.
/// The struct itself also doubles as the on-disk format for the standalone
/// receiver CLI tools (`import_doc_index`, `watch_namespace_directory_command`),
/// which stay file-backed via `load_provider_info`/`persist_provider_info`
/// on their own separate schedule (load at start, persist at shutdown),
/// since they're one-shot processes with their own store, not the
/// long-running host's request path.
///
/// The host itself persists too as of 2026-09-18 (see `update_provider`) -
/// every mutation is immediately written to `PROVIDER_INFO_PATH`, and it's
/// loaded back at startup (`serve_document_host`). Before this, a locally
/// `/doc`-imported-but-never-published namespace was pure in-memory state:
/// invisible to any persistence, and silently forgotten (vanishing from the
/// landing page's Imported list) on every restart, with no way to tell
/// "unpublished but still known" apart from "never seen." A published app's
/// entry doesn't strictly need this - the apps/ root-document watch already
/// rebuilds it from scratch on every restart - but persisting unconditionally
/// is simpler than tracking which entries came from where, and costs nothing
/// extra on the read path either way.
type SharedProviderInfo = Arc<std::sync::RwLock<ProviderInfo>>;

fn provider_snapshot(provider: &SharedProviderInfo) -> ProviderInfo {
    provider.read().expect("provider lock poisoned").clone()
}

/// Where the host persists `ProviderInfo` - set once in `serve_document_host`
/// right after loading it, `None` for the standalone receiver CLI tools
/// (which manage their own separate file via `load_provider_info`/
/// `persist_provider_info` and never set this).
static PROVIDER_INFO_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Mutates `ProviderInfo` and, for the host (see `PROVIDER_INFO_PATH`),
/// immediately persists the result - so an import or a delete survives the
/// next restart instead of only ever living in memory. A blocking
/// `std::fs::write` here, not an async one: `update_provider` is called from
/// many places, both sync and async, and this file is tiny (a handful of
/// names/tickets/namespaces) and only written on a structural change
/// (import, publish-discovery, delete) - never per request - so a brief
/// blocking write is a non-issue in practice and far simpler than plumbing
/// an async write through every call site.
fn update_provider<R>(provider: &SharedProviderInfo, f: impl FnOnce(&mut ProviderInfo) -> R) -> R {
    let result = {
        let mut guard = provider.write().expect("provider lock poisoned");
        f(&mut guard)
    };
    if let Some(path) = PROVIDER_INFO_PATH.get() {
        let snapshot = provider_snapshot(provider);
        if let Err(error) = persist_provider_info_sync(path, &snapshot) {
            eprintln!("failed to persist provider info to {}: {error:?}", path.display());
        }
    }
    result
}

/// EndpointIds of other sidecars seen in the root document's `presence/`
/// prefix (see `supervise_presence`). Used as a fallback bootstrap source for
/// every namespace's own live-sync task, alongside whatever a namespace's own
/// DocTicket embeds - critical for a namespace's own origin sidecar, whose
/// stored ticket can end up listing no one but itself (self-fetched via
/// `/doc`, see vendor/README-patch.md's iroh-gossip incident writeup),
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
///
/// That "wait for a strictly newer heartbeat" rule has its own gap, though:
/// two mutually-isolated peers can never produce the newer heartbeat each is
/// waiting on from the other, since the same stalled channel carries both
/// (confirmed live - see project_presence_suppression_deadlock memory).
/// `retry_backoff` closes it without reintroducing the time-based "assume
/// alive" cutoff rejected above - it paces a periodic *real* dial attempt
/// (see `retry_suppressed_candidates`) against each suppressed id, doubling
/// the wait on every failure, capped, independent of its heartbeat. A dial
/// succeeding is hard evidence, same standard `failed_at` already holds
/// unsuppression to - this just stops that evidence from being the only
/// path ever checked again.
#[derive(Default)]
struct PresenceState {
    candidates: HashMap<EndpointId, u64>,
    failed_at: HashMap<EndpointId, u64>,
    retry_backoff: HashMap<EndpointId, (Instant, Duration)>,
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

const SUPPRESSED_RETRY_BASE: Duration = Duration::from_secs(60);
const SUPPRESSED_RETRY_CAP: Duration = Duration::from_secs(600);

/// Periodically re-attempts a real connectivity check (a bare docs-ALPN
/// dial, by id only - never a stale ticket-embedded address, see
/// `merged_peer_addrs`) against every currently-suppressed presence
/// candidate, paced by its own exponential backoff rather than gated on a
/// newer heartbeat - see the `retry_backoff` doc comment on `PresenceState`
/// for why that's needed. Called once per presence tick in
/// `run_presence_once`; every other consumer of `candidates` (every
/// namespace's own `merged_peer_addrs` call) benefits immediately since
/// `PresenceState` is shared.
async fn retry_suppressed_candidates(endpoint: &Endpoint, presence_peers: &SharedPresencePeers) {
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
struct PresenceEntry {
    last_seen_ms: u64,
}

/// Guards against double-spawning `supervise_namespace_directory` for the
/// same namespace - a self-declared `TOPICS_WATCH_KEY` marker can be
/// (re)confirmed more than once (e.g. every time an app's `apps/` registry
/// entry is republished with a new description), but the permanent watcher
/// it authorizes must only ever start once.
struct TopicsWatchConfig {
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
/// deduplicated by id. Every result is address-less (`EndpointAddr::new`,
/// id only) regardless of source - `Docs` discovery/relay resolves live
/// addresses by id, already proven for `refreshed_sync_peers`'s own
/// fallback case. A ticket's *embedded* direct-socket hint is deliberately
/// discarded here, not just supplemented: it's frozen at ticket-mint time
/// (often self-referential on these sidecars, see `root_doc_presence_ids`),
/// never refreshed the way `refreshed_sync_peers` refreshes it via
/// `remote_info`, and used to silently shadow a fresher presence-derived
/// entry for the same id (dedup kept whichever source listed the id first).
/// Relay-based resolution has since been confirmed reliable
/// (project_iroh_services_relay_preset memory) where stale embedded
/// addresses have not - prefer it unconditionally rather than racing a
/// live lookup against a potentially-dead cached one.
fn merged_peer_addrs(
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
/// root tickets are all self-referential (list only themselves - see
/// session history/reference_chassis_git_remote memory), so
/// `docs_alpn_self_skip` throws away the ticket's only node on every
/// restart, and reconnection has been surviving purely on incidental luck
/// (whichever `apps/*` entry was last republished happening to embed a
/// live peer address, or presence's own five-minute tick eventually
/// finding one). Seeding `start_sync` with this instead makes that
/// recovery deliberate rather than incidental, using data this process
/// already has, not a re-minted ticket.
async fn root_doc_presence_ids(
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

/// Everything `main` needs to finish setting up the root document, from
/// whichever source `join_root_document` used.
struct RootJoin {
    namespace: iroh_docs::NamespaceId,
    /// `Some` when this join came from `BOTTOM_UP_ROOT_TICKET` this run;
    /// `None` when it came from a namespace persisted by a past run's
    /// ticket-based join (see `ROOT_NAMESPACE_FILE`). Threaded through to
    /// `supervise_apps_directory`/`spawn_presence`, both of which fall back
    /// to reopening the document by id (no ticket needed - the capability
    /// is already durably held locally) wherever they'd otherwise reimport.
    ticket_text: Option<String>,
    ticket_nodes: Vec<EndpointAddr>,
    can_write: bool,
    doc: iroh_docs::api::Doc,
}

/// Joins the root document if configured either way: `BOTTOM_UP_ROOT_TICKET`
/// set (the normal path - also persists the namespace to
/// `ROOT_NAMESPACE_FILE` so a *later* restart can rejoin without it), or,
/// absent that, a namespace this same `DATA_DIR` persisted from some past
/// run's ticket-based join. The env var always wins when both are present -
/// pointing a sidecar at a different root document is just setting it once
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
/// a sidecar that never had either source set.
async fn join_root_document(bottom_up_dir: &Path, docs: &Docs) -> Result<Option<RootJoin>> {
    let namespace_file = bottom_up_dir.join(ROOT_NAMESPACE_FILE);
    if let Ok(raw_root_ticket_text) = std::env::var(ROOT_TICKET_ENV) {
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

async fn supervise_presence(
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
        // Merge in the root document's *current* live gossip neighbors
        // alongside the ticket's frozen node list before fetching anyone's
        // heartbeat content below. Presence's own bootstrap can't lean on
        // provider_ids_for_namespace's presence-augmentation the way every
        // other on-demand fetch does (that would be circular - presence
        // augmenting itself), so without this a peer only reachable this
        // way (e.g. after a self-fetch+reimport restart left
        // `root_provider_ids` effectively self-only, see
        // project_bottom_up_deployment_topology memory) could never surface
        // as a presence candidate at all, even while perfectly reachable -
        // confirmed live 2026-09-11 against `crosstest`'s stuck message.
        // `current_gossip_neighbors`'s ~300ms subscribe-and-drain cost is
        // exactly why `provider_ids_for_namespace` deliberately avoids it on
        // the hot per-request content-serving path (see
        // PROPOSAL-navigate-triggered-sync.md) - that tradeoff doesn't apply
        // here, since this only runs once per `PRESENCE_HEARTBEAT_INTERVAL`
        // (5 minutes), not per request.
        let mut heartbeat_provider_ids = root_provider_ids.clone();
        if let Ok(neighbors) = current_gossip_neighbors(gossip, root_namespace).await {
            for id in neighbors {
                if !heartbeat_provider_ids.contains(&id) {
                    heartbeat_provider_ids.push(id);
                }
            }
        }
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
            if ensure_local(store, endpoint, &heartbeat_provider_ids, entry.content_hash())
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
        // experiment (proving zero network traffic across a real sleep -
        // see project_chassis_sleep_traffic_experiment memory) and re-enabled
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

#[derive(Serialize, Deserialize)]
struct NamespaceDirectoryEntry {
    namespace: String,
    ticket: String,
}

/// The pointer shape stored under `PRIVATE_CHAT_TOPIC_KEY` - deliberately
/// the namespace's raw write secret, not a `NamespaceDirectoryEntry`'s
/// ticket (which also bundles a list of specific node addresses frozen at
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
struct PrivateChatTopicPointer {
    namespace: String,
    secret: String,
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
async fn mint_private_chat_topic(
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
/// chat write-ticket reform plan. Written by any sidecar that can reach
/// `administration` (every sidecar, by design - see the doc comment on
/// `request_chat_topic_registration`); consumed only by whichever sidecar
/// holds chat's real master ticket (`handle_administration_request`).
#[derive(Serialize, Deserialize)]
struct AdministrationTopicRequest {
    name: String,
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
async fn handle_directory_entry(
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
    /// Free-text, publisher-supplied, not covered by `proof` - see
    /// `apps_proof_message`. Defaults to `None` so entries published before
    /// this field existed keep deserializing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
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

async fn run_apps_directory_watch_once(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    root_ticket: Option<String>,
) -> Result<()> {
    // With a ticket: parse+import as always. Without one (this sidecar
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
    for addr in root_doc_presence_ids(&doc, endpoint.id()).await {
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
    // into the root document's local replica on two other sidecars, visible
    // to a direct get_many, but neither one's live event stream ever
    // delivered the InsertRemote for it, so ProviderInfo/the landing page
    // never saw it, on both sidecars, indefinitely). Rather than one more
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
struct FailedFetch {
    hash: Hash,
    next_retry: Instant,
    backoff: Duration,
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
        // sidecar that actually published this app (i.e. holds write
        // access to it, checked the same way the landing page's own
        // can_write gate does) - every other sidecar only ever knew about
        // this namespace because it discovered the apps/ entry, never
        // because anyone there deliberately imported it, so it should
        // disappear from that sidecar's landing page entirely instead of
        // silently reappearing under Imported. Confirmed requirement
        // 2026-09-19: an app must not auto-propagate into other sidecars'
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
    // nodes, captured when this watcher started - it never includes a
    // sidecar that joined or started publishing later. Widen with every
    // presence-known peer at fetch time, same fix as is_published_app's
    // identical self-referential/stale-provider gap: confirmed live
    // 2026-10-03 that this was silently dropping newly published apps
    // (apps/fun) from every other sidecar's Apps list forever, since the
    // publishing sidecar's own id was never in the frozen snapshot.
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
    // local request first hits it. `check_topics_watch_marker` is a
    // deliberate, bounded exception: it briefly opens/syncs this app's own
    // document (independent of any real local request) purely to check for
    // a self-declared `TOPICS_WATCH_KEY`. If absent, that sync is no
    // different from any other locally-known-but-idle document and gets
    // reclaimed by the normal idle sweep; if present, `spawn_topics_watch_once`
    // takes over and keeps this namespace permanently synced from here on -
    // the same promise `BOTTOM_UP_WATCH_TOPICS`'s hardcoded per-sidecar list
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

async fn hydrate_page_collection_hash(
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

async fn hydrate_pages_collection_hash(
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

enum DownloadOutcome {
    Completed,
    Stalled,
}

/// Consumes one download attempt's progress stream, treating a gap of
/// `ON_DEMAND_STALL_TIMEOUT` with no event at all (not just no byte progress -
/// a TryProvider/ProviderFailed cycle counts as alive) as a stall rather than
/// letting `stream.next()` sit unbounded, which is what let a single
/// unreachable-provider fetch block its caller forever (see
/// `ON_DEMAND_STALL_TIMEOUT`'s own comment).
async fn run_download_attempt(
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

async fn download_hash(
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

async fn load_downloaded_collection(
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

/// Walks every namespace this sidecar knows about locally and collects the
/// content hash every current (latest-per-key, non-superseded) doc entry
/// points at, plus - one level deep - every file hash a collection-shaped
/// entry's own manifest lists. This is chassis's own definition of "live,"
/// independent of iroh-blobs' tag system: a doc entry pointing at a hash is
/// what makes that content meaningful here, not whether some blob-store tag
/// happens to exist for it. See `make_blob_gc_protect_callback` for how this
/// feeds into GC.
async fn collect_live_hashes(
    store: &FsStore,
    docs: &Docs,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> Result<HashSet<Hash>> {
    // The root document (apps/ registry, etc.) is joined via a separate
    // mechanism (`join_root_document`) and is deliberately never inserted
    // into `provider.doc_namespace` - that map is for sidecar-local named
    // imports, not the one shared root every sidecar also joins. Without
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
async fn prune_stale_tags(store: &FsStore, live: &HashSet<Hash>) -> Result<usize> {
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
fn make_blob_gc_protect_callback(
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

/// `<app>.localhost` resolves to both 127.0.0.1 and ::1, and browsers try
/// ::1 first - with only the IPv4 socket open, every per-app origin pays a
/// connection-refused fallback (and some clients don't fall back at all; the
/// iroh-live spike's viewer failed at `localhost` but worked at
/// `127.0.0.1`). So with per-app origins on, an IPv4-loopback listen address
/// also gets an IPv6-loopback twin on the same port. Best-effort: a host
/// without IPv6 just keeps the IPv4 socket.
async fn bind_ipv6_loopback_twin(listen: &str) -> Option<tokio::net::TcpListener> {
    if !APP_ORIGINS_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let addr: std::net::SocketAddr = listen.parse().ok()?;
    if addr.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        return None;
    }
    let twin = std::net::SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), addr.port());
    match tokio::net::TcpListener::bind(twin).await {
        Ok(listener) => {
            println!("also listening on http://{twin}/");
            Some(listener)
        }
        Err(error) => {
            eprintln!("not listening on {twin} (IPv4 only): {error}");
            None
        }
    }
}

async fn accept_either(
    primary: &tokio::net::TcpListener,
    secondary: Option<&tokio::net::TcpListener>,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    match secondary {
        None => primary.accept().await,
        Some(secondary) => tokio::select! {
            result = primary.accept() => result,
            result = secondary.accept() => result,
        },
    }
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
    let ipv6_listener = bind_ipv6_loopback_twin(listen).await;
    let connection_limit = Arc::new(Semaphore::new(HOST_MAX_CONCURRENT_CONNECTIONS));
    loop {
        tokio::select! {
            result = accept_either(&listener, ipv6_listener.as_ref()) => {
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
            () = self_restart_notify().notified() => break,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Create app via an ephemeral Tenki sandbox agent
// ---------------------------------------------------------------------
//
// A user clicks "Create app"; chassis launches a Tenki
// (https://tenki.cloud) sandbox that clones a small chat-driven agent
// harness (github.com/brianebert/app_creator, private) and starts it
// automatically at boot via CreateSession's own runtime.start - no Tenki
// file-write/exec call is ever made, since those 404 over the plain-JSON
// transport this client uses (confirmed live during design; ExposePort,
// CreatePreviewUrl, and every session/template/volume lifecycle call do
// work over it). Chassis then polls the harness's own exposed HTTP
// server - never a Tenki call - until the user publishes or the budget
// runs out, pulls the finished files via the harness's `/export`
// endpoint, and publishes them as an ordinary chassis app.

fn read_tenki_secret_file(env_var: &str) -> Result<String> {
    let path = std::env::var_os(env_var)
        .with_context(|| format!("{env_var} not set; create-app is disabled"))?;
    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {env_var} ({})", Path::new(&path).display()))?;
    let trimmed = contents.trim().to_string();
    if trimmed.is_empty() {
        anyhow::bail!("{env_var} points to an empty file");
    }
    Ok(trimmed)
}

/// How a session authenticates to Tenki's API. `Direct` is today's original
/// behavior (this process holds the real key). `Proxied` is the new mode: no
/// real Tenki key held locally at all - every call is signed with this
/// sidecar's own iroh identity and sent to another chassis instance's
/// /tenki-proxy/<method> route, which holds the real key and forwards on
/// this caller's behalf once it verifies the signature and whitelist.
enum TenkiAuth {
    Direct {
        api_key: String,
    },
    Proxied {
        proxy_url: String,
        endpoint_id: EndpointId,
        endpoint_secret: SecretKey,
    },
}

struct TenkiConfig {
    auth: TenkiAuth,
    budget_usd: f64,
    model: String,
    poll_interval: Duration,
    template_id: String,
}

/// `endpoint` supplies the iroh identity used to sign proxied requests -
/// this sidecar always has one regardless of whether it holds any Tenki
/// secret at all, which is exactly what makes proxied mode possible without
/// a new credential to provision.
fn load_tenki_config(endpoint: &Endpoint) -> Result<TenkiConfig> {
    let auth = if let Ok(proxy_url) = std::env::var(TENKI_PROXY_URL_ENV) {
        TenkiAuth::Proxied {
            proxy_url,
            endpoint_id: endpoint.id(),
            endpoint_secret: endpoint.secret_key().clone(),
        }
    } else {
        TenkiAuth::Direct {
            api_key: read_tenki_secret_file(TENKI_API_KEY_FILE_ENV)?,
        }
    };
    Ok(TenkiConfig {
        auth,
        budget_usd: std::env::var(TENKI_BUDGET_USD_ENV)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(TENKI_DEFAULT_BUDGET_USD),
        model: std::env::var(TENKI_MODEL_ENV).unwrap_or_else(|_| TENKI_DEFAULT_MODEL.to_string()),
        poll_interval: std::env::var(TENKI_POLL_INTERVAL_SECS_ENV)
            .ok()
            .and_then(|value| value.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(Duration::from_secs(TENKI_DEFAULT_POLL_INTERVAL_SECS)),
        template_id: std::env::var(TENKI_TEMPLATE_ID_ENV)
            .unwrap_or_else(|_| TENKI_DEFAULT_TEMPLATE_ID.to_string()),
    })
}

/// Posts plain Connect-JSON to one Tenki `SandboxService` method - confirmed
/// live this session as sufficient for every call this feature needs
/// (`WhoAmI`, `CreateSession` including `template_spec_id`, `GetSession`,
/// `ExposePort`, `CreatePreviewUrl`, `DeletePreviewUrl`, `TerminateSession`).
/// Deliberately `serde_json::Value` in/out rather than strict structs:
/// Tenki's responses are `camelCase` while request fields were confirmed
/// working in `snake_case` (protojson's unmarshaler accepts both), so strict
/// structs would need per-direction renaming for little benefit at this
/// scale.
async fn tenki_call(
    http: &reqwest::Client,
    auth: &TenkiAuth,
    method: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let request = match auth {
        TenkiAuth::Direct { api_key } => {
            let url = format!("{TENKI_API_BASE}/{method}");
            http.post(&url)
                .bearer_auth(api_key)
                .header("Connect-Protocol-Version", "1")
                .json(body)
        }
        TenkiAuth::Proxied {
            proxy_url,
            endpoint_id,
            endpoint_secret,
        } => {
            let body_text =
                serde_json::to_string(body).context("serializing tenki proxy request body")?;
            let timestamp_ms = unix_now_ms();
            let nonce = mint_tenki_proxy_nonce();
            let message =
                tenki_proxy_signed_message(endpoint_id, method, &body_text, timestamp_ms, &nonce);
            let signature = endpoint_secret.sign(&message);
            let envelope = TenkiProxyEnvelope {
                endpoint_id: endpoint_id.to_string(),
                timestamp_ms,
                nonce: hex::encode(nonce),
                signature: hex::encode(signature.to_bytes()),
                body: body_text,
            };
            let url = format!("{}/{method}", proxy_url.trim_end_matches('/'));
            http.post(&url).json(&envelope)
        }
    };
    let response = request
        .send()
        .await
        .with_context(|| format!("calling Tenki {method}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .with_context(|| format!("reading Tenki {method} response"))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing Tenki {method} response: {text}"))?;
    if !status.is_success() {
        let message = value
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or(text.as_str());
        anyhow::bail!("Tenki {method} failed ({status}): {message}");
    }
    Ok(value)
}

/// Wire format for a proxied Tenki call (see `TenkiAuth::Proxied`). `body`
/// is carried as a raw JSON string, not a nested `serde_json::Value` field -
/// deliberately, so the signature covers the exact bytes the caller hashed,
/// with no risk of a parse/reserialize round-trip silently changing key
/// order or whitespace between what was signed and what gets verified.
#[derive(Serialize, Deserialize)]
struct TenkiProxyEnvelope {
    endpoint_id: String,
    timestamp_ms: u64,
    nonce: String,
    signature: String,
    body: String,
}

/// The exact bytes a proxied call signs and the proxy verifies - single
/// source of truth for both sides so they can never drift apart. Binds the
/// caller's own identity, which Tenki method is being invoked (so a captured
/// signature can't be replayed against a different method via the URL
/// path), the literal request body, and a timestamp+nonce for replay
/// protection.
fn tenki_proxy_signed_message(
    endpoint_id: &EndpointId,
    method: &str,
    body: &str,
    timestamp_ms: u64,
    nonce: &[u8; 16],
) -> Vec<u8> {
    let mut message =
        Vec::with_capacity(32 + method.len() + body.len() + 8 + nonce.len());
    message.extend_from_slice(endpoint_id.as_bytes());
    message.extend_from_slice(method.as_bytes());
    message.extend_from_slice(body.as_bytes());
    message.extend_from_slice(&timestamp_ms.to_be_bytes());
    message.extend_from_slice(nonce);
    message
}

static TENKI_PROXY_NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Not cryptographically random - doesn't need to be. It only needs to not
/// repeat from this same process within `TENKI_PROXY_SIGNATURE_WINDOW_MS`,
/// which a nanosecond timestamp plus a monotonic counter already guarantees,
/// matching the existing `mint_create_app_session_id` convention rather than
/// adding a `rand` dependency for this narrow purpose.
fn mint_tenki_proxy_nonce() -> [u8; 16] {
    let counter = TENKI_PROXY_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut nonce = [0u8; 16];
    nonce[..8].copy_from_slice(&nanos.to_be_bytes());
    nonce[8..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// In-memory only, deliberately not persisted - see
/// `TENKI_PROXY_SIGNATURE_WINDOW_MS`'s doc comment for the accepted
/// restart-window gap this implies. Keyed on the raw nonce bytes plus the
/// claimed endpoint id, since two different callers could otherwise
/// coincidentally mint the same nonce value with no security consequence,
/// but should not falsely collide with each other.
static TENKI_PROXY_SEEN_NONCES: OnceLock<StdMutex<HashMap<(EndpointId, [u8; 16]), u64>>> =
    OnceLock::new();

fn load_tenki_proxy_whitelist(path: &Path) -> Result<HashSet<EndpointId>> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("reading tenki proxy whitelist ({})", path.display()))?;
    let mut whitelist = HashSet::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let endpoint_id = EndpointId::from_str(line)
            .with_context(|| format!("parsing whitelisted endpoint id {line:?}"))?;
        whitelist.insert(endpoint_id);
    }
    Ok(whitelist)
}

/// Verifies the freshness/replay-protection/signature on a proxy envelope -
/// deliberately NOT whitelist membership, so the check-whitelist pseudo-
/// method can give an unlisted caller a definitive, non-error answer rather
/// than a rejection. Returns the verified endpoint id (the caller's real
/// identity, not just what it claimed) on success - a genuinely fresh,
/// correctly-signed request proves the caller controls that id's private
/// key, independent of whether it happens to be on any particular list.
fn verify_tenki_proxy_signature(envelope: &TenkiProxyEnvelope, method: &str) -> Result<EndpointId> {
    let endpoint_id = EndpointId::from_str(&envelope.endpoint_id)
        .context("parsing claimed endpoint id")?;
    let now = unix_now_ms();
    let age_ms = now.abs_diff(envelope.timestamp_ms);
    if age_ms > TENKI_PROXY_SIGNATURE_WINDOW_MS {
        anyhow::bail!("stale tenki proxy signature ({age_ms}ms old)");
    }
    let nonce_bytes = hex::decode(&envelope.nonce).context("decoding nonce")?;
    let nonce: [u8; 16] = nonce_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("nonce must be 16 bytes"))?;
    {
        let mut seen = TENKI_PROXY_SEEN_NONCES
            .get_or_init(|| StdMutex::new(HashMap::new()))
            .lock()
            .expect("tenki proxy nonce registry lock poisoned");
        seen.retain(|_, seen_at_ms| now.saturating_sub(*seen_at_ms) <= TENKI_PROXY_SIGNATURE_WINDOW_MS);
        let key = (endpoint_id, nonce);
        if seen.contains_key(&key) {
            anyhow::bail!("replayed tenki proxy nonce");
        }
        seen.insert(key, now);
    }
    let message = tenki_proxy_signed_message(
        &endpoint_id,
        method,
        &envelope.body,
        envelope.timestamp_ms,
        &nonce,
    );
    let signature_bytes = hex::decode(&envelope.signature).context("decoding signature")?;
    let signature_array: [u8; 64] = signature_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&signature_array);
    endpoint_id
        .verify(&message, &signature)
        .context("tenki proxy signature verification failed")?;
    Ok(endpoint_id)
}

/// Adds the whitelist requirement on top of `verify_tenki_proxy_signature` -
/// used for real Tenki-method forwarding, where an unlisted caller must be
/// rejected outright rather than given a plain answer.
fn verify_tenki_proxy_request(
    envelope: &TenkiProxyEnvelope,
    method: &str,
    whitelist: &HashSet<EndpointId>,
) -> Result<EndpointId> {
    let endpoint_id = verify_tenki_proxy_signature(envelope, method)?;
    if !whitelist.contains(&endpoint_id) {
        anyhow::bail!("endpoint {endpoint_id} is not whitelisted for the tenki proxy");
    }
    Ok(endpoint_id)
}

/// Serves `POST /tenki-proxy/<method>` - the resource-server half of the
/// design in [[project_ios_chassis_architecture]]. Only useful on whichever
/// sidecar actually holds the real Tenki key (today, that would be
/// nobody.news once reconfigured; the route itself has no hardcoded
/// awareness of which host it's running on, it just naturally does nothing
/// useful anywhere `load_tenki_config` resolves to `TenkiAuth::Proxied`
/// rather than `TenkiAuth::Direct`, and fails closed if the whitelist file
/// itself is missing/unreadable rather than defaulting to an empty,
/// silently-permissive list). `TENKI_CHECK_WHITELIST_METHOD` is answered
/// straight from the whitelist file, before any of that - it needs no real
/// Tenki key at all, only the signature check and the list itself.
async fn handle_tenki_proxy_request(
    endpoint: &Endpoint,
    method: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let whitelist_path = std::env::var_os(TENKI_PROXY_WHITELIST_FILE_ENV)
        .context("BOTTOM_UP_TENKI_PROXY_WHITELIST_FILE not set; tenki proxy is disabled")?;
    let whitelist = load_tenki_proxy_whitelist(Path::new(&whitelist_path))?;
    let envelope: TenkiProxyEnvelope =
        serde_json::from_slice(body).context("parsing tenki proxy envelope")?;

    if method == TENKI_CHECK_WHITELIST_METHOD {
        let caller = verify_tenki_proxy_signature(&envelope, method)?;
        let whitelisted = whitelist.contains(&caller);
        println!("{} tenki proxy: whitelist check for {caller} -> {whitelisted}", unix_now_ms());
        return serde_json::to_vec(&serde_json::json!({ "whitelisted": whitelisted }))
            .context("encoding tenki proxy whitelist-check response");
    }

    let config = load_tenki_config(endpoint)?;
    let TenkiAuth::Direct { api_key } = &config.auth else {
        anyhow::bail!("this sidecar is itself in proxied mode - it has no real Tenki key to forward with");
    };
    let caller = verify_tenki_proxy_request(&envelope, method, &whitelist)?;
    println!("{} tenki proxy: forwarding {method} for {caller}", unix_now_ms());
    let mut inner_body: serde_json::Value =
        serde_json::from_str(&envelope.body).context("parsing tenki proxy inner body")?;
    // A caller can claim anything about itself; the verified signer can't.
    if method == "CreateSession" {
        if let Some(body) = inner_body.as_object_mut() {
            let metadata = body
                .entry("metadata")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(metadata) = metadata.as_object_mut() {
                metadata.insert("chassis_endpoint".to_string(), caller.to_string().into());
            }
        }
    }
    let http = tenki_http_client();
    let auth = TenkiAuth::Direct {
        api_key: api_key.clone(),
    };
    let result = tenki_call(&http, &auth, method, &inner_body).await?;
    serde_json::to_vec(&result).context("encoding tenki proxy response")
}

/// Serves `GET /create-app/whitelist-status` - lets a sidecar (and the
/// create-app page's own JS) find out whether it's currently able to use
/// create-app at all: `mode` is `"direct"` (holds its own real Tenki key,
/// no whitelist question applies), `"proxied"` (relies on another chassis
/// instance's /tenki-proxy - `whitelisted` then reports the real answer, or
/// `null` if the proxy couldn't be reached to ask), or `"disabled"` (no
/// Tenki config at all). Deliberately does not go through
/// `load_tenki_config` - that requires an Anthropic key file too, which has
/// nothing to do with whether this sidecar can reach the proxy at all and
/// would make the status check fail for an unrelated reason.
async fn handle_whitelist_status_request(endpoint: &Endpoint) -> Result<Vec<u8>> {
    let endpoint_id = endpoint.id();
    // A proxy-only host's real Tenki key exists purely to forward already-
    // verified, whitelisted callers' requests - its own local /create-app is
    // hard-disabled (see start_create_app_session) regardless of this env
    // var, so report the same "disabled" the UI already knows how to render
    // rather than teaching it a fifth mode for one host's special case.
    if std::env::var_os(TENKI_PROXY_ONLY_ENV).is_some() {
        let message = std::env::var(CREATE_APP_DISABLED_MESSAGE_ENV).ok();
        return serde_json::to_vec(&serde_json::json!({
            "mode": "disabled",
            "endpoint_id": endpoint_id.to_string(),
            "whitelisted": serde_json::Value::Null,
            "message": message,
        }))
        .context("encoding whitelist status response");
    }
    if let Ok(proxy_url) = std::env::var(TENKI_PROXY_URL_ENV) {
        let auth = TenkiAuth::Proxied {
            proxy_url: proxy_url.clone(),
            endpoint_id,
            endpoint_secret: endpoint.secret_key().clone(),
        };
        let http = tenki_http_client();
        // The page only shows a generic "couldn't reach the proxy" for
        // `null`, so the real reason (e.g. an expired certificate, which
        // fails before any request reaches the proxy's own logs) has to
        // land in this host's log.
        let whitelisted = match tenki_call(&http, &auth, TENKI_CHECK_WHITELIST_METHOD, &serde_json::json!({})).await {
            Ok(value) => value.get("whitelisted").and_then(|v| v.as_bool()),
            Err(error) => {
                eprintln!("create-app whitelist check via {proxy_url} failed: {error:#}");
                None
            }
        };
        return serde_json::to_vec(&serde_json::json!({
            "mode": "proxied",
            "endpoint_id": endpoint_id.to_string(),
            "whitelisted": whitelisted,
        }))
        .context("encoding whitelist status response");
    }
    let mode = if std::env::var_os(TENKI_API_KEY_FILE_ENV).is_some() {
        "direct"
    } else {
        "disabled"
    };
    serde_json::to_vec(&serde_json::json!({
        "mode": mode,
        "endpoint_id": endpoint_id.to_string(),
        "whitelisted": serde_json::Value::Null,
    }))
    .context("encoding whitelist status response")
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CreateAppStatus {
    VerifyingPayment,
    Launching,
    Ready,
    Publishing,
    Published,
    BudgetExhausted,
    Stopped,
    Failed,
}

#[derive(Clone, Serialize)]
struct CreateAppSession {
    status: CreateAppStatus,
    preview_url: Option<String>,
    namespace: Option<String>,
    name: Option<String>,
    error: Option<String>,
    /// Unix ms of the last *successful* harness `/status` poll - lets the
    /// browser tell "slow but alive" from "wedged" even before
    /// `TENKI_HTTP_TIMEOUT`/`MAX_CONSECUTIVE_POLL_FAILURES` gives up and
    /// surfaces a real error.
    last_progress_at: Option<u64>,
    /// The harness's own most recent task-narration line (its `activity`
    /// field's text, when present) - the model's real-time, human-readable
    /// account of what it's doing, distinct from the coarse `status` enum.
    /// Kept across a tick where the harness reports no activity (it clears
    /// this between turns) rather than blanked, so the UI always shows the
    /// latest real one instead of flickering empty.
    last_message: Option<String>,
    /// Relayed from the harness's own `/status` on every poll tick - stale
    /// by at most one poll interval, and absent until the first successful
    /// poll lands (see `last_progress_at`'s own staleness note above).
    cost_usd: Option<f64>,
    budget_usd: Option<f64>,
    /// Raw Tenki ISO8601 timestamps from `CreateSession`'s own response
    /// (e.g. "2026-10-01T18:58:42.161077857Z") - the authoritative session
    /// window, independent of anything the sandbox itself reports. Passed
    /// through as strings rather than parsed here so the browser's native
    /// `Date` constructor does the arithmetic, not a new chrono/time dep.
    created_at: Option<String>,
    timeout_at: Option<String>,
    /// When the /create-app page last polled this session's status - the
    /// dead-man switch behind `create_app_page_gone`.
    #[serde(skip)]
    last_client_poll: Instant,
}

/// How long the /create-app page may go without polling before chassis
/// stops the sandbox on its own. The page polls every 3s; Chrome throttles
/// a long-hidden tab's timers to about once a minute, hence the margin.
const CREATE_APP_PAGE_GONE_AFTER: Duration = Duration::from_secs(180);

/// The page's pagehide beacon is the fast path for stopping a session when
/// its tab goes away, but a beacon can be lost (a crashed browser, a
/// machine that slept, a confirmed-live orphan on 4950 whose stop never
/// arrived), and a running sandbox bills until Tenki's own hard cutoff.
fn create_app_page_gone(session: &Arc<StdMutex<CreateAppSession>>) -> bool {
    session
        .lock()
        .expect("create-app session lock poisoned")
        .last_client_poll
        .elapsed()
        > CREATE_APP_PAGE_GONE_AFTER
}

static CREATE_APP_SESSIONS: OnceLock<StdMutex<HashMap<String, Arc<StdMutex<CreateAppSession>>>>> =
    OnceLock::new();

fn create_app_sessions() -> &'static StdMutex<HashMap<String, Arc<StdMutex<CreateAppSession>>>> {
    CREATE_APP_SESSIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn update_create_app_session(
    session: &Arc<StdMutex<CreateAppSession>>,
    f: impl FnOnce(&mut CreateAppSession),
) {
    f(&mut session.lock().expect("create-app session lock poisoned"));
}

/// Lets `POST /create-app/<id>/stop` interrupt a running session's own
/// background task early - e.g. when the browser tab is closed, via
/// `navigator.sendBeacon` on `pagehide` (see `CREATE_APP_PAGE`'s script).
/// A separate registry from `CREATE_APP_SESSIONS`, same rationale as
/// `NAMESPACE_ACTIVITY` being kept apart from `SyncRegistry`: this tracks
/// *whether a task can still be told to stop*, not the session's own
/// user-visible status.
static CREATE_APP_STOP_SIGNALS: OnceLock<StdMutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>> =
    OnceLock::new();

fn create_app_stop_signals() -> &'static StdMutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>
{
    CREATE_APP_STOP_SIGNALS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Fires (and forgets) the stop signal for a session, if one is still
/// registered - a session that already reached a terminal state has none
/// left, so this is a harmless no-op for it. Always returns success: this
/// is called from `navigator.sendBeacon`, which has no way to see a
/// response anyway, and "already finished" isn't an error from the
/// caller's point of view.
fn request_create_app_stop(session_id: &str) {
    if let Some(sender) = create_app_stop_signals()
        .lock()
        .expect("create-app stop-signal registry lock poisoned")
        .remove(session_id)
    {
        let _ = sender.send(());
    }
}

static CREATE_APP_SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn mint_create_app_session_id() -> String {
    let counter = CREATE_APP_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{counter:x}")
}

#[derive(Serialize)]
struct CreateAppStartResponse {
    session_id: String,
}

/// Mints a new create-app session and spawns its supervisor task
/// immediately - no payment check here. Both payment handlers below
/// (`handle_stellar_payment`/`handle_evm_payment`) call this the instant a
/// payment is *submitted*, before it's confirmed, then verify in the
/// background and kill the session (`kill_unpaid_create_app_session`) if
/// that verification doesn't pan out.
fn start_create_app_session(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
) -> Result<String> {
    if std::env::var_os(TENKI_PROXY_ONLY_ENV).is_some() {
        anyhow::bail!(
            "create-app is not available directly on this host - it only proxies \
             Tenki access for other, whitelisted chassis instances"
        );
    }
    let config = load_tenki_config(&endpoint)?;

    let session_id = mint_create_app_session_id();
    let session = Arc::new(StdMutex::new(CreateAppSession {
        status: CreateAppStatus::VerifyingPayment,
        preview_url: None,
        namespace: None,
        name: None,
        error: None,
        last_progress_at: None,
        last_message: None,
        cost_usd: None,
        budget_usd: None,
        created_at: None,
        timeout_at: None,
        last_client_poll: Instant::now(),
    }));
    create_app_sessions()
        .lock()
        .expect("create-app session registry lock poisoned")
        .insert(session_id.clone(), session.clone());

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    create_app_stop_signals()
        .lock()
        .expect("create-app stop-signal registry lock poisoned")
        .insert(session_id.clone(), stop_tx);

    tokio::spawn(supervise_create_app_session(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        config,
        session_id.clone(),
        session,
        stop_rx,
    ));

    Ok(session_id)
}

/// Kills an eagerly-started create-app session because the payment that
/// triggered it ultimately failed to verify - records a human-readable
/// reason on the session (surfaced by the client's poll() as "stopped -
/// <reason>", same display path a user-initiated stop uses) before firing
/// the same stop signal `/create-app/<id>/stop` does, which tears down the
/// real Tenki sandbox exactly as that path does.
fn kill_unpaid_create_app_session(session_id: &str, reason: String) {
    if let Some(session) = create_app_sessions()
        .lock()
        .expect("create-app session registry lock poisoned")
        .get(session_id)
        .cloned()
    {
        update_create_app_session(&session, |s| s.error = Some(reason));
    }
    request_create_app_stop(session_id);
}

/// Advances an eagerly-started session from `VerifyingPayment` to
/// `Launching` once its payment has actually been confirmed on-chain - the
/// session's real boot (GetTemplate/CreateSession, already under way in
/// parallel since `start_create_app_session`) doesn't wait on this, only
/// the status line shown to the user does. Guarded on the status still
/// being `VerifyingPayment` so this can never clobber a later state (e.g.
/// `Ready`) if boot somehow outraces payment verification.
fn mark_payment_confirmed(session_id: &str) {
    if let Some(session) = create_app_sessions()
        .lock()
        .expect("create-app session registry lock poisoned")
        .get(session_id)
        .cloned()
    {
        update_create_app_session(&session, |s| {
            if s.status == CreateAppStatus::VerifyingPayment {
                s.status = CreateAppStatus::Launching;
            }
        });
    }
}

fn create_app_status_json(session_id: &str) -> Result<Vec<u8>> {
    let sessions = create_app_sessions()
        .lock()
        .expect("create-app session registry lock poisoned");
    let session = sessions
        .get(session_id)
        .context("unknown create-app session id")?;
    let snapshot = {
        let mut session = session.lock().expect("create-app session lock poisoned");
        session.last_client_poll = Instant::now();
        session.clone()
    };
    serde_json::to_vec(&snapshot).context("encoding create-app status")
}

async fn supervise_create_app_session(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    config: TenkiConfig,
    session_id: String,
    session: Arc<StdMutex<CreateAppSession>>,
    stop_rx: tokio::sync::oneshot::Receiver<()>,
) {
    if let Err(error) = run_create_app_session(
        &store,
        &endpoint,
        &docs,
        &gossip,
        &presence_peers,
        &provider,
        &config,
        &session_id,
        &session,
        stop_rx,
    )
    .await
    {
        eprintln!("create-app session {session_id} failed: {error:?}");
        update_create_app_session(&session, |s| {
            // A user-initiated stop already set this to `Stopped` at the
            // point of detection (see run_create_app_session_inner) - don't
            // clobber that with a generic `Failed` just because bailing out
            // of the loop also produces an Err like any other exit path.
            if s.status != CreateAppStatus::Stopped {
                s.status = CreateAppStatus::Failed;
                s.error = Some(format!("{error:?}"));
            }
        });
    }
    // Whether this ran to completion or was stopped, the sender (if still
    // registered) is now useless - drop it so CREATE_APP_STOP_SIGNALS
    // doesn't grow forever with entries for finished sessions.
    create_app_stop_signals()
        .lock()
        .expect("create-app stop-signal registry lock poisoned")
        .remove(&session_id);
}

async fn run_create_app_session(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    config: &TenkiConfig,
    session_id: &str,
    session: &Arc<StdMutex<CreateAppSession>>,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let http = tenki_http_client();
    let deadline = Instant::now() + TENKI_SESSION_MAX_LIFETIME;

    let who = tenki_call(&http, &config.auth, "WhoAmI", &serde_json::json!({})).await?;
    let owner_id = who
        .get("ownerId")
        .and_then(|value| value.as_str())
        .context("Tenki WhoAmI response missing ownerId")?
        .to_string();

    // Resolved fresh on every session rather than cached: the digest ref
    // changes on every template rebuild, and CreateSession rejects
    // template_spec_id outright for a memory-snapshot template ("direct
    // template spec launch does not support build-time memory snapshots",
    // confirmed live 2026-09-20) - registry_ref is the only way to launch
    // one, and works equally well for a non-memory-snapshot template, so
    // this is now the one launch path for either kind.
    let template = tenki_call(
        &http,
        &config.auth,
        "GetTemplate",
        &serde_json::json!({"template_id": config.template_id}),
    )
    .await?;
    let registry_ref = template
        .get("template")
        .and_then(|value| value.get("latestBuild"))
        .and_then(|value| value.get("imageDigestRef"))
        .and_then(|value| value.as_str())
        .context("Tenki GetTemplate response missing latestBuild.imageDigestRef")?
        .to_string();

    // owner_type "WORKSPACE" (what WhoAmI itself reports) is rejected by
    // CreateSession - "USER"/"SERVICE" are the only accepted values, even
    // when the id supplied is actually a workspace id. Confirmed live.
    //
    // env is still sent for backward compatibility with the old
    // filesystem-snapshot template (BOTTOM_UP_TENKI_TEMPLATE_ID rollback) -
    // it's a confirmed no-op for the current memory-snapshot template,
    // which already has BUDGET_USD/MODEL baked in at build time (see
    // quiet-harbor-lantern.md's successor: the tuple was bound via
    // BuildTemplate's build_secrets, never persisted in the template/build
    // objects - confirmed absent from both live). ANTHROPIC_API_KEY is no
    // longer sent here at all - the template's own write-secret-env step
    // bakes in the literal placeholder "secrets://CLAUDE_KEY", and
    // secret_policies below is what lets this session's own outbound call
    // to api.anthropic.com get the real value substituted in.
    let endpoint_hex = endpoint.id().to_string();
    let create_body = serde_json::json!({
        "owner_id": owner_id,
        "owner_type": "USER",
        "cpu_cores": 1,
        "memory_mb": CREATE_SESSION_MEMORY_MB,
        "allow_inbound": true,
        "allow_outbound": true,
        "registry_ref": registry_ref,
        "secret_policies": [CLAUDE_SECRET_POLICY],
        // So a sandbox left running can be traced to the chassis and the
        // create-app session that started it (ListSessions shows all three;
        // tags are filterable). The Tenki proxy overwrites chassis_endpoint
        // with the caller it actually verified.
        "name": format!("create-app-{}-{session_id}", &endpoint_hex[..8]),
        "tags": ["create-app", format!("chassis-{}", &endpoint_hex[..8])],
        "metadata": {
            "chassis_endpoint": endpoint_hex,
            "chassis_session": session_id,
        },
        "env": {
            "BUDGET_USD": config.budget_usd.to_string(),
            "MODEL": config.model,
            "PORT": "8080",
        },
    });
    let created = tenki_call(&http, &config.auth, "CreateSession", &create_body).await?;
    let tenki_session_id = created
        .get("session")
        .and_then(|value| value.get("id"))
        .and_then(|value| value.as_str())
        .context("Tenki CreateSession response missing session.id")?
        .to_string();
    let created_at = created
        .get("session")
        .and_then(|value| value.get("createdAt"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let timeout_at = created
        .get("session")
        .and_then(|value| value.get("timeoutAt"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    update_create_app_session(session, |s| {
        s.created_at = created_at;
        s.timeout_at = timeout_at;
    });

    let result = run_create_app_session_inner(
        &http,
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        config,
        session_id,
        session,
        &tenki_session_id,
        deadline,
        &mut stop_rx,
    )
    .await;

    // Always attempt to close the Tenki session, regardless of how the
    // inner logic ended - the safety net against runaway billing, not a
    // fix for a chassis crash mid-session (see TENKI_SESSION_MAX_LIFETIME,
    // enforced cooperatively above rather than via a cancelling timeout,
    // precisely so this cleanup still runs on expiry).
    match tenki_call(
        &http,
        &config.auth,
        "TerminateSession",
        &serde_json::json!({"session_id": tenki_session_id}),
    )
    .await
    {
        Ok(_) => println!(
            "create-app session {session_id}: terminated Tenki session {tenki_session_id}"
        ),
        Err(error) => eprintln!(
            "create-app session {session_id}: failed to terminate Tenki session {tenki_session_id}: {error:?}"
        ),
    }

    result
}

#[allow(clippy::too_many_arguments)]
async fn run_create_app_session_inner(
    http: &reqwest::Client,
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    config: &TenkiConfig,
    session_id: &str,
    session: &Arc<StdMutex<CreateAppSession>>,
    tenki_session_id: &str,
    deadline: Instant,
    stop_rx: &mut tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    // Wait for the runtime to actually be ready before exposing its port -
    // calling ExposePort any earlier silently registers a route that 404s
    // forever afterward, even once the session does become ready
    // (confirmed live during design).
    loop {
        if Instant::now() >= deadline {
            anyhow::bail!("session exceeded its max lifetime while booting");
        }
        let snapshot = tenki_call(
            http,
            &config.auth,
            "GetSession",
            &serde_json::json!({"session_id": tenki_session_id}),
        )
        .await?;
        let runtime_state = snapshot
            .get("session")
            .and_then(|value| value.get("runtimeState"))
            .and_then(|value| value.as_str())
            .unwrap_or_default();
        if runtime_state == "TEMPLATE_RUNTIME_STATE_READY" {
            break;
        }
        tokio::select! {
            _ = &mut *stop_rx => {
                update_create_app_session(session, |s| s.status = CreateAppStatus::Stopped);
                anyhow::bail!("stopped by user");
            }
            _ = tokio::time::sleep(config.poll_interval) => {}
        }
        if create_app_page_gone(session) {
            update_create_app_session(session, |s| s.status = CreateAppStatus::Stopped);
            anyhow::bail!("the /create-app page stopped checking in (closed without a stop request)");
        }
    }

    let exposed = tenki_call(
        http,
        &config.auth,
        "ExposePort",
        &serde_json::json!({"session_id": tenki_session_id, "port": 8080}),
    )
    .await?;
    let preview_url = exposed
        .get("previewUrl")
        .and_then(|value| value.as_str())
        .context("Tenki ExposePort response missing previewUrl")?
        .to_string();

    // Deliberately NOT exposed to the client yet (session.preview_url stays
    // None, status stays Launching) - see the first-successful-poll branch
    // below, where it's set instead. Publishing it here, immediately after
    // ExposePort, used to hand the browser a URL before Tenki's edge route
    // had actually finished propagating (a confirmed few-second gap even
    // after ExposePort succeeds - see [[reference-tenki-api-gotchas]]).
    // The browser's own iframe had no way to detect a bad load (cross-
    // origin), so it blindly reloaded the iframe on a fixed schedule for
    // the first ~30s as a workaround - which also nuked the input field's
    // focus/typed text every time it fired, confirmed live as the cause of
    // "requires many clicks before typing sticks." Waiting here until this
    // function's own retry-tolerant poll loop below has already confirmed
    // the URL is live means the browser only ever sees a URL once, and
    // never needs to touch the iframe's src a second time.

    // Poll the harness's OWN /status endpoint - never a Tenki call - until
    // the user publishes or the budget runs out. Tolerates a bounded run of
    // failures right after ExposePort: confirmed live that Tenki's preview
    // URL can 404 (or return a body that isn't even valid JSON) for a few
    // seconds after GetSession already reports the runtime READY and
    // ExposePort has already succeeded - the edge route evidently needs a
    // moment to actually propagate. A real, persistent problem still
    // surfaces - just after MAX_CONSECUTIVE_POLL_FAILURES failed attempts
    // in a row, not on the first one.
    const MAX_CONSECUTIVE_POLL_FAILURES: u32 = 20;
    let mut consecutive_poll_failures = 0u32;
    let mut preview_confirmed = false;
    let (final_harness_status, harness_app_name) = loop {
        if Instant::now() >= deadline {
            anyhow::bail!("session exceeded its max lifetime while building");
        }
        tokio::select! {
            _ = &mut *stop_rx => {
                update_create_app_session(session, |s| s.status = CreateAppStatus::Stopped);
                anyhow::bail!("stopped by user");
            }
            _ = tokio::time::sleep(config.poll_interval) => {}
        }
        if create_app_page_gone(session) {
            update_create_app_session(session, |s| s.status = CreateAppStatus::Stopped);
            anyhow::bail!("the /create-app page stopped checking in (closed without a stop request)");
        }

        let response = match http.get(format!("{preview_url}/status")).send().await {
            Ok(response) => response,
            Err(error) => {
                consecutive_poll_failures += 1;
                if consecutive_poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                    return Err(error).context("polling harness status");
                }
                continue;
            }
        };
        if !response.status().is_success() {
            consecutive_poll_failures += 1;
            if consecutive_poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                anyhow::bail!(
                    "harness status endpoint kept failing (last: HTTP {})",
                    response.status()
                );
            }
            continue;
        }
        let status: serde_json::Value = match response.json().await {
            Ok(value) => value,
            Err(_) => {
                consecutive_poll_failures += 1;
                if consecutive_poll_failures >= MAX_CONSECUTIVE_POLL_FAILURES {
                    anyhow::bail!("harness status endpoint kept returning unparseable responses");
                }
                continue;
            }
        };
        consecutive_poll_failures = 0;
        if !preview_confirmed {
            preview_confirmed = true;
            update_create_app_session(session, |s| {
                s.status = CreateAppStatus::Ready;
                s.preview_url = Some(preview_url.clone());
            });
        }

        // The harness clears `activity` between turns (see harness.py's
        // `_state["activity"] = None` at its own turn boundaries) - only
        // overwrite `last_message` when it actually has a fresh one, so
        // the UI keeps showing the latest real narration instead of
        // flickering blank every time the harness pauses between turns.
        // `last_progress_at` always advances, independent of that - it's
        // a bare "we're still hearing from the harness" heartbeat, not a
        // narration.
        let activity_text = status
            .get("activity")
            .and_then(|value| value.get("text"))
            .and_then(|value| value.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string);
        let cost_usd = status.get("cost_usd").and_then(|value| value.as_f64());
        let budget_usd = status.get("budget_usd").and_then(|value| value.as_f64());
        update_create_app_session(session, |s| {
            s.last_progress_at = Some(unix_now_ms());
            if let Some(text) = activity_text {
                s.last_message = Some(text);
            }
            s.cost_usd = cost_usd;
            s.budget_usd = budget_usd;
        });

        let harness_status = status
            .get("status")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        if harness_status == "published" || harness_status == "budget_exhausted" {
            // The harness only ever sets a name via /publish - a session
            // that hits budget_exhausted without the user ever clicking
            // Import (the button disables itself once status leaves
            // "building") reaches here with no name at all, hence the
            // fallback to session_id below rather than requiring one here.
            let harness_app_name = status
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            break (harness_status, harness_app_name);
        }
    };

    update_create_app_session(session, |s| {
        s.status = CreateAppStatus::Publishing;
    });

    let export: serde_json::Value = http
        .get(format!("{preview_url}/export"))
        .send()
        .await
        .context("fetching harness export")?
        .json()
        .await
        .context("parsing harness export response")?;
    let files: Vec<(String, Vec<u8>)> = export
        .get("files")
        .and_then(|value| value.as_array())
        .context("harness export response missing files array")?
        .iter()
        .map(|entry| -> Result<(String, Vec<u8>)> {
            let path = entry
                .get("path")
                .and_then(|value| value.as_str())
                .context("export file entry missing path")?
                .to_string();
            let content_base64 = entry
                .get("content_base64")
                .and_then(|value| value.as_str())
                .context("export file entry missing content_base64")?;
            let bytes = BASE64_STANDARD
                .decode(content_base64)
                .context("decoding exported file")?;
            Ok((path, bytes))
        })
        .collect::<Result<Vec<_>>>()?;

    let app_hash = build_app_collection_from_files(store, files).await?;

    // Prefer the name the user actually typed into the harness's Import
    // row; only fall back to the opaque session id for the
    // budget-exhausted-before-ever-publishing case, where none exists.
    let app_name = harness_app_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| session_id.to_string());
    let doc_response = handle_doc_request(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        &format!("name={}", percent_encode_form(&app_name)),
    )
    .await
    .context("creating chassis document for generated app")?;
    let doc: DocResponse =
        serde_json::from_slice(&doc_response).context("parsing chassis document response")?;
    let namespace =
        iroh_docs::NamespaceId::from_str(&doc.namespace).context("parsing new app namespace")?;
    let app_doc = docs
        .open(namespace)
        .await?
        .context("newly created document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    set_collection_hash(store, &app_doc, author, "app.collection", app_hash).await?;
    // Set unconditionally, same posture as ProviderInfo persistence: it's
    // free for an app that never creates a topic (other sidecars just find
    // an empty topics/ prefix once, per TOPICS_WATCH_KEY's own discovery
    // design), and it means CHASSIS_REFERENCE's multi-room pattern - which
    // this generated app may or may not actually use - works fleet-wide the
    // moment the user publishes, with no separate step. This only takes
    // effect once the app is published via the landing page's own Publish
    // button (apps/ directory discovery is what reads this key on other
    // sidecars); create-app itself only ever lands the result in Imported.
    let topics_watch_hash =
        add_raw_blob(store, Bytes::from_static(b"true"), TOPICS_WATCH_KEY).await?;
    set_collection_hash(store, &app_doc, author, TOPICS_WATCH_KEY, topics_watch_hash).await?;

    // Unlike the administration-topic request below, this works regardless
    // of publish state - it never touches apps/ or chat's own document, so
    // it's safe (and useful) to do unconditionally here, before this app
    // has ever been published.
    if let Err(error) = mint_private_chat_topic(store, docs, &app_doc, author).await {
        eprintln!(
            "create-app session {session_id}: could not mint private chat topic: {error:?}"
        );
    }

    // NOTE: requesting a chat topic does NOT happen here - confirmed live
    // that it can't, by design: at this point the app has only ever landed
    // in this sidecar's own Imported state (its own document exists, but
    // nothing has told the fleet's `apps/` registry about it yet - that's a
    // separate, later, user-initiated action from the landing page's own
    // Publish button). A request fired here would fail validation every
    // single time. See `handle_publish_app` instead, where the app is
    // genuinely, verifiably published at the moment the request fires.
    println!(
        "create-app session {session_id}: published as {} ({}) - closing Tenki session {tenki_session_id}",
        doc.name, doc.namespace
    );

    update_create_app_session(session, |s| {
        s.status = if final_harness_status == "budget_exhausted" {
            CreateAppStatus::BudgetExhausted
        } else {
            CreateAppStatus::Published
        };
        s.namespace = Some(doc.namespace.clone());
        s.name = Some(doc.name.clone());
    });

    Ok(())
}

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
async fn join_administration_topic(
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
async fn mint_dedicated_chat_topic(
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

async fn request_chat_topic_registration(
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
struct AdministrationTopicRemoval {
    name: String,
}

/// Posts a removal request into `administration`'s own `removals/` prefix -
/// the write side of the mirror image of `request_chat_topic_registration`.
/// Fired from `handle_delete_app`, right after its own tombstone write
/// succeeds, same posture as the registration request's call site in
/// `handle_publish_app`: always fire after the real state change actually
/// landed, never from a path that could run before or without it.
async fn request_chat_topic_removal(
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
async fn is_published_app(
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
async fn supervise_administration_requests(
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

async fn run_administration_requests_watch_once(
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
async fn handle_administration_request(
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
async fn handle_administration_removal(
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
async fn maybe_spawn_administration_watcher(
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

const CREATE_APP_PRICE_USD_WHOLE: u64 = 1;
const USDC_DECIMALS: u32 = 6;

struct StellarNetworkConfig {
    horizon_base: &'static str,
    usdc_issuer: &'static str,
}

const STELLAR_TESTNET: StellarNetworkConfig = StellarNetworkConfig {
    horizon_base: "https://horizon-testnet.stellar.org",
    usdc_issuer: "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
};
// Where to be paid. Deliberately a plain constant, not a secrets file -
// these are public receiving addresses, not credentials.
const STELLAR_PAYMENT_DESTINATION: &str = "GCLYEKS37OTHS3LIOZOUR2SNQBZVFBP6UEAEKTX6VWD6FVIQK6YZSLV3";

struct EvmNetworkConfig {
    key: &'static str,
    label: &'static str,
    chain_id_hex: &'static str,
    rpc_url: &'static str,
    usdc_contract: &'static str,
}

const EVM_NETWORKS: &[EvmNetworkConfig] = &[
    EvmNetworkConfig {
        key: "sepolia",
        label: "Ethereum Sepolia",
        chain_id_hex: "0xaa36a7",
        rpc_url: "https://ethereum-sepolia-rpc.publicnode.com",
        usdc_contract: "0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238",
    },
    EvmNetworkConfig {
        key: "amoy",
        label: "Polygon Amoy",
        chain_id_hex: "0x13882",
        rpc_url: "https://polygon-amoy-bor-rpc.publicnode.com",
        usdc_contract: "0x41E94Eb019C0762f9Bfcf9Fb1E58725BfB0e7582",
    },
];
const EVM_PAYMENT_DESTINATION: &str = "0xDA4F8bed3c0BD6a18Fe7Da8b22b3664C7f2ccfa1";

#[derive(Serialize)]
struct PaymentNetworkOption {
    key: &'static str,
    chain: &'static str,
    label: &'static str,
    // Where the client sends the payment - public receiving addresses, not
    // secrets, so safe to hand out here. The client needs these to build
    // (Stellar) or encode (EVM) the payment itself.
    destination: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    chain_id_hex: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usdc_issuer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usdc_contract: Option<&'static str>,
    tokens: &'static [&'static str],
}

#[derive(Serialize)]
struct PaymentOptionsResponse {
    price_usd: u64,
    networks: Vec<PaymentNetworkOption>,
    /// This chassis's own wallet can pay (see `handle_create_app_wallet`).
    chassis_wallet: bool,
}

fn handle_payment_options(chassis_wallet: bool) -> Result<Vec<u8>> {
    let mut networks = vec![PaymentNetworkOption {
        key: "stellar-testnet",
        chain: "stellar",
        label: "Stellar Testnet",
        destination: STELLAR_PAYMENT_DESTINATION,
        chain_id_hex: None,
        usdc_issuer: Some(STELLAR_TESTNET.usdc_issuer),
        usdc_contract: None,
        tokens: &["USDC"],
    }];
    for network in EVM_NETWORKS {
        networks.push(PaymentNetworkOption {
            key: network.key,
            chain: "evm",
            label: network.label,
            destination: EVM_PAYMENT_DESTINATION,
            chain_id_hex: Some(network.chain_id_hex),
            usdc_issuer: None,
            usdc_contract: Some(network.usdc_contract),
            tokens: &["USDC"],
        });
    }
    serde_json::to_vec(&PaymentOptionsResponse {
        price_usd: CREATE_APP_PRICE_USD_WHOLE,
        networks,
        chassis_wallet,
    })
    .context("encoding payment options")
}

/// Every on-chain payment `context` (e.g. `stellar:<hash>`,
/// `stellar-xdr:<xdr>`, or `evm:<network>:<tx_hash>`) that has ever been
/// claimed - kept for the process's lifetime, since a real transaction
/// hash (or signed blob) is unique forever and the whole point is to make
/// sure it's only ever redeemed once. Confirmed live this was actually
/// necessary, not just defensive: verifying the same already-paid
/// transaction a second time (nothing stops a client from POSTing the same
/// tx_hash/xdr twice) could otherwise start two sandbox sessions off one
/// real $1 payment.
fn payment_sources() -> &'static StdMutex<HashSet<String>> {
    static REGISTRY: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashSet::new()))
}

/// Atomically checks whether `context` has already been redeemed and, if
/// not, claims it - true means this is the first time, false means it was
/// already spent.
fn claim_payment_source(context: &str) -> bool {
    payment_sources()
        .lock()
        .expect("payment source registry lock poisoned")
        .insert(context.to_string())
}

#[derive(Deserialize)]
struct StellarPaymentRequest {
    xdr: String,
}

#[derive(Deserialize)]
struct EvmPaymentRequest {
    network: String,
    tx_hash: String,
}

/// Submits a signed transaction to Horizon and waits for its result.
/// Returns the hash only if Horizon says the transaction succeeded.
async fn submit_stellar_transaction(http: &reqwest::Client, xdr: &str) -> Result<String> {
    let submit_url = format!("{}/transactions", STELLAR_TESTNET.horizon_base);
    let response = http
        .post(&submit_url)
        .form(&[("tx", xdr)])
        .send()
        .await
        .context("submitting transaction to Horizon")?;
    let body_text = response
        .text()
        .await
        .context("reading Horizon submit response")?;
    let parsed: serde_json::Value =
        serde_json::from_str(&body_text).context("parsing Horizon submit response as JSON")?;
    if parsed.get("successful").and_then(|v| v.as_bool()) != Some(true) {
        anyhow::bail!("Stellar transaction did not succeed: {body_text}");
    }
    Ok(parsed
        .get("hash")
        .and_then(|v| v.as_str())
        .context("Horizon response missing transaction hash")?
        .to_string())
}

/// Submits a user-signed Stellar payment transaction to Horizon and, only
/// once Horizon itself confirms it actually succeeded, independently checks
/// Horizon's own decoded operation list (not the client's claim) for a
/// `payment` operation of at least `min_amount` of `asset_code`/
/// `asset_issuer` to `destination`. Returns the confirmed transaction hash.
/// Shared by /create-app's fixed-destination flow below and the generic
/// payment-widget flow further down, which supplies its own destination/
/// amount instead of `STELLAR_PAYMENT_DESTINATION`/`CREATE_APP_PRICE_USD_WHOLE`.
async fn verify_stellar_payment(
    destination: &str,
    asset_code: &str,
    asset_issuer: &str,
    min_amount: f64,
    xdr: &str,
) -> Result<String> {
    let http = reqwest::Client::new();
    let hash = submit_stellar_transaction(&http, xdr).await?;

    let ops_url = format!(
        "{}/transactions/{hash}/operations",
        STELLAR_TESTNET.horizon_base
    );
    let ops_response: serde_json::Value = http
        .get(&ops_url)
        .send()
        .await
        .context("fetching transaction operations from Horizon")?
        .error_for_status()
        .context("Horizon operations request failed")?
        .json()
        .await
        .context("parsing Horizon operations response")?;
    let records = ops_response
        .get("_embedded")
        .and_then(|v| v.get("records"))
        .and_then(|v| v.as_array())
        .context("Horizon operations response missing records")?;

    // A path payment (what the chassis wallet sends: XLM in, exactly the
    // priced USDC out) reports the same to/asset_*/amount fields for what
    // the destination actually received, so both shapes check identically.
    let paid_enough = records.iter().any(|op| {
        matches!(
            op.get("type").and_then(|v| v.as_str()),
            Some("payment") | Some("path_payment_strict_receive")
        )
            && op.get("to").and_then(|v| v.as_str()) == Some(destination)
            && op.get("asset_code").and_then(|v| v.as_str()) == Some(asset_code)
            && op.get("asset_issuer").and_then(|v| v.as_str()) == Some(asset_issuer)
            && op
                .get("amount")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .map(|amount| amount >= min_amount)
                .unwrap_or(false)
    });
    if !paid_enough {
        anyhow::bail!(
            "confirmed transaction {hash} does not include a payment of at least {min_amount} {asset_code} to {destination}"
        );
    }
    Ok(hash)
}

async fn handle_stellar_payment(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: StellarPaymentRequest =
        serde_json::from_slice(body).context("parsing stellar payment request")?;

    // Dedup on the raw signed blob itself, before anything else - Horizon
    // doesn't confirm this one succeeded until the background task below
    // runs, so this is what stops two rapid submissions of the exact same
    // signed transaction from each eagerly starting their own sandbox.
    if !claim_payment_source(&format!("stellar-xdr:{}", request.xdr)) {
        anyhow::bail!("this payment has already been submitted");
    }

    let session_id =
        start_create_app_session(store, endpoint, docs, gossip, presence_peers, provider)?;

    let xdr = request.xdr;
    let session_id_for_task = session_id.clone();
    tokio::spawn(async move {
        match verify_stellar_payment(
            STELLAR_PAYMENT_DESTINATION,
            "USDC",
            STELLAR_TESTNET.usdc_issuer,
            CREATE_APP_PRICE_USD_WHOLE as f64,
            &xdr,
        )
        .await
        {
            Ok(hash) => {
                if claim_payment_source(&format!("stellar:{hash}")) {
                    mark_payment_confirmed(&session_id_for_task);
                } else {
                    kill_unpaid_create_app_session(
                        &session_id_for_task,
                        format!(
                            "transaction {hash} has already been redeemed for a different session"
                        ),
                    );
                }
            }
            Err(error) => {
                kill_unpaid_create_app_session(
                    &session_id_for_task,
                    format!("payment did not complete: {error:?}"),
                );
            }
        }
    });

    serde_json::to_vec(&CreateAppStartResponse { session_id })
        .context("encoding create-app response")
}

/// `POST /create-app/pay/wallet` asks the chassis wallet to pay for one
/// app-creation session; `POST /create-app/pay/wallet/<id>` reports that
/// request's state and, the first time it's seen paid, starts the sandbox.
/// Unlike the external-wallet flows above, the sandbox starts only after
/// the payment is verified: the wallet already waits for Horizon's result
/// before marking the request paid, so there's nothing left to overlap.
#[allow(clippy::too_many_arguments)]
fn handle_create_app_wallet(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    local: &LocalRequest,
    headers: &RequestHeaders,
    rest: &str,
) -> (&'static str, Vec<u8>) {
    // Same-origin only: the landing page's own origin, which no app can
    // script under per-app origins.
    let Some(origin) = headers
        .origin
        .clone()
        .filter(|origin| origin_header_kind(origin, &local.port) == Some(LocalOrigin::Bare))
    else {
        return json_error("403 Forbidden", "create-app wallet requests must come from the /create-app page itself");
    };
    if rest.is_empty() {
        if std::env::var_os(TENKI_PROXY_ONLY_ENV).is_some() {
            return json_error("400 Bad Request", "create-app is not available directly on this host");
        }
        // Fail before the user pays, not after.
        if let Err(error) = load_tenki_config(&endpoint) {
            return json_error("400 Bad Request", format!("create-app is not configured here: {error:#}"));
        }
        let id = match wallet::generate_entropy() {
            Ok(bytes) => hex::encode(&bytes[..16]),
            Err(error) => return json_error("500 Internal Server Error", format!("{error:#}")),
        };
        wallet_requests().insert(
            id.clone(),
            WalletPayRequest {
                namespace: String::new(),
                app_name: "Create Yours".to_string(),
                app_origin: origin,
                item_id: "create-app".to_string(),
                description: Some("One app-building session in a Tenki sandbox.".to_string()),
                amount_usd: CREATE_APP_PRICE_USD_WHOLE as f64,
                destination: STELLAR_PAYMENT_DESTINATION.to_string(),
                created: Instant::now(),
                state: WalletRequestState::Pending,
                create_app: true,
                create_app_session: None,
            },
        );
        return (
            "200 OK",
            json_body(serde_json::json!({
                "request_id": id,
                "approve_url": format!("{}/approve/{id}", wallet_origin_url(&local.port)),
            })),
        );
    }
    let Some(id) = rest.strip_prefix('/').filter(|id| !id.is_empty()) else {
        return json_error("404 Not Found", "not found");
    };
    let mut requests = wallet_requests();
    let Some(request) = requests.get_mut(id).filter(|request| request.create_app) else {
        return json_error("404 Not Found", "no such pay request (they expire after 15 minutes)");
    };
    let mut value = serde_json::to_value(&request.state).unwrap_or_default();
    if matches!(request.state, WalletRequestState::Paid { .. }) {
        if request.create_app_session.is_none() {
            // Under the requests lock, so two polls can't both start one.
            match start_create_app_session(store, endpoint, docs, gossip, presence_peers, provider) {
                Ok(session_id) => {
                    mark_payment_confirmed(&session_id);
                    request.create_app_session = Some(session_id);
                }
                Err(error) => {
                    eprintln!("create-app session for paid wallet request {id} failed to start: {error:#}");
                    value["error"] = format!("paid, but the sandbox failed to start: {error:#}").into();
                }
            }
        }
        value["session_id"] = request.create_app_session.clone().into();
    }
    ("200 OK", json_body(value))
}

/// Polls the given EVM network's own RPC for `tx_hash`'s receipt until it's
/// mined (or this call times out), then independently decodes the actual
/// transaction's own calldata (not the client's claim) to confirm it's a
/// `transfer(address,uint256)` call paying at least `min_units` to
/// `destination` on `contract`. Returns the confirmed amount, in the
/// token's smallest unit. Shared by /create-app's fixed-destination flow
/// below and the generic payment-widget flow further down, which supplies
/// its own destination/amount instead of `EVM_PAYMENT_DESTINATION`/
/// `CREATE_APP_PRICE_USD_WHOLE`.
async fn verify_evm_payment(
    network: &EvmNetworkConfig,
    contract: &str,
    destination: &str,
    min_units: u128,
    tx_hash: &str,
) -> Result<u128> {
    let http = reqwest::Client::new();

    let deadline = Instant::now() + Duration::from_secs(90);
    let receipt = loop {
        let rpc_response: serde_json::Value = http
            .post(network.rpc_url)
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_getTransactionReceipt",
                "params": [tx_hash],
            }))
            .send()
            .await
            .context("calling eth_getTransactionReceipt")?
            .json()
            .await
            .context("parsing eth_getTransactionReceipt response")?;
        match rpc_response.get("result") {
            Some(result) if !result.is_null() => break result.clone(),
            _ => {
                if Instant::now() >= deadline {
                    anyhow::bail!("timed out waiting for transaction {tx_hash} to be mined");
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    };

    let receipt_status = receipt.get("status").and_then(|v| v.as_str());
    if receipt_status != Some("0x1") {
        anyhow::bail!(
            "transaction {tx_hash} did not succeed on-chain (status {:?})",
            receipt_status
        );
    }
    let receipt_to = receipt
        .get("to")
        .and_then(|v| v.as_str())
        .context("receipt missing 'to' field")?;
    if !receipt_to.eq_ignore_ascii_case(contract) {
        anyhow::bail!("transaction {tx_hash} was not sent to the USDC contract");
    }

    let tx_response: serde_json::Value = http
        .post(network.rpc_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_getTransactionByHash",
            "params": [tx_hash],
        }))
        .send()
        .await
        .context("calling eth_getTransactionByHash")?
        .json()
        .await
        .context("parsing eth_getTransactionByHash response")?;
    let input = tx_response
        .get("result")
        .and_then(|v| v.get("input"))
        .and_then(|v| v.as_str())
        .context("transaction response missing input data")?;
    let input = input.strip_prefix("0x").unwrap_or(input);
    // transfer(address,uint256): 4-byte selector + two 32-byte (64 hex
    // char) words - the address is right-aligned in its word, so only its
    // last 40 hex chars (20 bytes) are the actual address.
    if input.len() < 8 + 64 + 64 || &input[0..8] != "a9059cbb" {
        anyhow::bail!("transaction {tx_hash} is not an ERC-20 transfer() call");
    }
    let recipient = format!("0x{}", &input[8 + 24..8 + 64]);
    if !recipient.eq_ignore_ascii_case(destination) {
        anyhow::bail!("transaction {tx_hash} does not pay {destination}");
    }
    let amount_hex = &input[8 + 64..8 + 128];
    let amount = u128::from_str_radix(amount_hex, 16).context("parsing transfer amount")?;
    if amount < min_units {
        anyhow::bail!(
            "transaction {tx_hash} pays {amount} units, less than the required {min_units}"
        );
    }
    Ok(amount)
}

async fn handle_evm_payment(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: EvmPaymentRequest =
        serde_json::from_slice(body).context("parsing evm payment request")?;
    let network = EVM_NETWORKS
        .iter()
        .find(|n| n.key == request.network)
        .with_context(|| format!("unknown network {:?}", request.network))?;

    // Unlike Stellar's XDR, an EVM tx_hash is already the permanent, unique
    // identity of this exact submitted transaction (MetaMask both signs and
    // broadcasts in one step) - claim it directly, before starting
    // anything, so two rapid submissions of the same hash can't each
    // eagerly start their own sandbox.
    let source = format!("evm:{}:{}", network.key, request.tx_hash);
    if !claim_payment_source(&source) {
        anyhow::bail!(
            "transaction {} has already been redeemed for a create-app session",
            request.tx_hash
        );
    }

    let session_id =
        start_create_app_session(store, endpoint, docs, gossip, presence_peers, provider)?;

    let required = 10u128.pow(USDC_DECIMALS) * CREATE_APP_PRICE_USD_WHOLE as u128;
    let tx_hash = request.tx_hash;
    let session_id_for_task = session_id.clone();
    tokio::spawn(async move {
        match verify_evm_payment(
            network,
            network.usdc_contract,
            EVM_PAYMENT_DESTINATION,
            required,
            &tx_hash,
        )
        .await
        {
            Ok(_) => mark_payment_confirmed(&session_id_for_task),
            Err(error) => kill_unpaid_create_app_session(
                &session_id_for_task,
                format!("payment did not complete: {error:?}"),
            ),
        }
    });

    serde_json::to_vec(&CreateAppStartResponse { session_id })
        .context("encoding create-app response")
}

// --- Generic payment-acceptance component (for the app creator) ---
//
// Everything above is /create-app's own fixed-price, fixed-destination
// flow. These generic siblings power `payment-widget.js` in the
// app-creator harness so a *generated* app (e.g. a shop) can accept
// payments to its own wallet for a flexible amount, reusing
// verify_stellar_payment/verify_evm_payment above so the on-chain
// verification logic is identical, proven code - only the destination and
// USD amount are caller-supplied. The token/network/asset list stays
// scoped to the same configured testnet USDC contracts as /create-app,
// not an arbitrary asset a generated app could name.

#[derive(Serialize)]
struct GenericPaymentNetworkOption {
    key: &'static str,
    chain: &'static str,
    label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    chain_id_hex: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usdc_issuer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usdc_contract: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    horizon_base: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rpc_url: Option<&'static str>,
    tokens: &'static [&'static str],
}

#[derive(Serialize)]
struct GenericPaymentNetworksResponse {
    networks: Vec<GenericPaymentNetworkOption>,
}

/// `GET /payment/networks` - like `GET /create-app/payment-options` but
/// with no destination or price baked in (those are the caller's own, per
/// use), so any generated app's `payment-widget.js` can build a transaction
/// without hardcoding a chain, issuer, or contract address.
fn handle_payment_networks() -> Result<Vec<u8>> {
    let mut networks = vec![GenericPaymentNetworkOption {
        key: "stellar-testnet",
        chain: "stellar",
        label: "Stellar Testnet",
        chain_id_hex: None,
        usdc_issuer: Some(STELLAR_TESTNET.usdc_issuer),
        usdc_contract: None,
        horizon_base: Some(STELLAR_TESTNET.horizon_base),
        rpc_url: None,
        tokens: &["USDC"],
    }];
    for network in EVM_NETWORKS {
        networks.push(GenericPaymentNetworkOption {
            key: network.key,
            chain: "evm",
            label: network.label,
            chain_id_hex: Some(network.chain_id_hex),
            usdc_issuer: None,
            usdc_contract: Some(network.usdc_contract),
            horizon_base: None,
            rpc_url: Some(network.rpc_url),
            tokens: &["USDC"],
        });
    }
    serde_json::to_vec(&GenericPaymentNetworksResponse { networks })
        .context("encoding payment networks")
}

/// Signs proof that `context` (a specific, already-independently-verified
/// on-chain payment) really happened - a bearer receipt for a generated
/// app's own client-side code to act on or store. Deliberately separate
/// from /create-app's own payment flow above (which starts a sandbox
/// directly rather than minting anything the caller could replay) so a
/// generic payment receipt can never be reused to start a free create-app
/// session.
fn sign_payment_receipt(endpoint: &Endpoint, context: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let message = format!("payment-receipt|{context}|{nanos}");
    let signature = endpoint.secret_key().sign(message.as_bytes());
    hex::encode(signature.to_bytes())
}

/// What an app's publisher put at `pricing/<item-id>` on their own
/// document - the authoritative price and destination for that item,
/// readable by anyone (same trust model as `app.collection`) but writable
/// only by whoever holds write access to the namespace. This is what
/// `/<app>/payment/verify/<chain>/<item-id>` actually charges and pays out
/// to; it is never taken from the paying client's own request.
#[derive(Deserialize)]
struct PricingEntry {
    // Shown on the chassis wallet's approval page.
    #[serde(default)]
    description: Option<String>,
    amount_usd: f64,
    destination: PricingDestination,
}

#[derive(Deserialize, Default)]
struct PricingDestination {
    stellar: Option<String>,
    evm: Option<String>,
}

/// Reads and parses `pricing/<item_id>` from `namespace_text`'s own
/// document - the server-side source of truth for a generic payment's
/// amount and destination, mirroring how `handle_generic_doc_list` reads
/// any other doc key. Deliberately bounded to the document's own synced
/// state via `ensure_local` (an on-demand fetch, same as every other
/// generic doc read) rather than requiring the item to already be local.
async fn read_pricing_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    namespace_text: &str,
    item_id: &str,
) -> Result<PricingEntry> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let key = format!("pricing/{item_id}");
    let entry = doc
        .get_one(Query::single_latest_per_key().key_exact(key.as_bytes()))
        .await
        .context("reading pricing entry")?
        .with_context(|| format!("no pricing configured for item {item_id:?} on this app"))?;
    ensure_local(store, endpoint, provider_ids, entry.content_hash()).await?;
    let bytes = store
        .get_bytes(entry.content_hash())
        .await
        .context("reading pricing entry content")?;
    serde_json::from_slice(&bytes).context("parsing pricing entry")
}

/// Client-supplied, advisory only - compared against the server-resolved
/// `pricing/<item_id>` entry purely to give a publisher a clear error when
/// their widget's own `destination`/price option drifts from what's
/// actually registered. Never trusted as the real destination or amount:
/// see `read_pricing_entry` for what chassis actually charges and pays to.
#[derive(Deserialize)]
struct GenericStellarPaymentRequest {
    xdr: String,
    #[serde(default)]
    destination: Option<String>,
    #[serde(default)]
    min_amount: Option<f64>,
}

#[derive(Deserialize)]
struct GenericEvmPaymentRequest {
    network: String,
    tx_hash: String,
    #[serde(default)]
    destination: Option<String>,
    #[serde(default)]
    min_amount: Option<f64>,
}

#[derive(Serialize)]
struct PaymentReceiptResponse {
    verified: bool,
    chain: &'static str,
    network: String,
    destination: String,
    asset: &'static str,
    amount_usd: f64,
    tx_hash: String,
    receipt: String,
}

/// `POST /<app>/payment/verify/stellar/<item_id>` - the generic counterpart
/// to `handle_stellar_payment`, charging whatever `pricing/<item_id>` says
/// on the app's own document instead of /create-app's fixed constants, and
/// instead of trusting the caller's own `destination`/`min_amount` (the
/// real security fix - see [[project_payment_destination_spoofing_todo]]).
async fn handle_generic_stellar_payment(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    namespace_text: &str,
    item_id: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: GenericStellarPaymentRequest =
        serde_json::from_slice(body).context("parsing stellar payment request")?;
    let pricing = read_pricing_entry(store, endpoint, provider_ids, docs, namespace_text, item_id)
        .await?;
    let destination = pricing.destination.stellar.as_deref().with_context(|| {
        format!("item {item_id:?} has no stellar destination configured in pricing/{item_id}")
    })?;
    if let Some(claimed) = request.destination.as_deref() {
        if claimed != destination {
            anyhow::bail!(
                "this app's registered stellar destination for {item_id:?} ({destination}) \
                 doesn't match what the client expected ({claimed}) - check \
                 mountPaymentWidget's destination option against pricing/{item_id}"
            );
        }
    }
    if let Some(claimed) = request.min_amount {
        if (claimed - pricing.amount_usd).abs() > f64::EPSILON {
            anyhow::bail!(
                "this app's registered price for {item_id:?} (${}) doesn't match what the \
                 client expected (${claimed}) - check mountPaymentWidget's amountUsd option \
                 against pricing/{item_id}",
                pricing.amount_usd
            );
        }
    }
    let hash = verify_stellar_payment(
        destination,
        "USDC",
        STELLAR_TESTNET.usdc_issuer,
        pricing.amount_usd,
        &request.xdr,
    )
    .await?;
    serde_json::to_vec(&stellar_payment_receipt(endpoint, destination, pricing.amount_usd, hash)?)
        .context("encoding payment receipt response")
}

/// Redeems a verified Stellar payment exactly once and signs its receipt -
/// shared by the external-wallet route above and the chassis wallet.
fn stellar_payment_receipt(
    endpoint: &Endpoint,
    destination: &str,
    amount_usd: f64,
    hash: String,
) -> Result<PaymentReceiptResponse> {
    let source = format!("stellar:{hash}");
    if !claim_payment_source(&source) {
        anyhow::bail!("transaction {hash} has already been redeemed elsewhere");
    }
    let receipt = sign_payment_receipt(endpoint, &source);
    Ok(PaymentReceiptResponse {
        verified: true,
        chain: "stellar",
        network: "stellar-testnet".to_string(),
        destination: destination.to_string(),
        asset: "USDC",
        amount_usd,
        tx_hash: hash,
        receipt,
    })
}

/// `POST /<app>/payment/verify/evm/<item_id>` - the generic counterpart to
/// `handle_evm_payment`, charging whatever `pricing/<item_id>` says on the
/// app's own document instead of /create-app's fixed constants, and instead
/// of trusting the caller's own `destination`/`min_amount`.
async fn handle_generic_evm_payment(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    namespace_text: &str,
    item_id: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: GenericEvmPaymentRequest =
        serde_json::from_slice(body).context("parsing evm payment request")?;
    let pricing = read_pricing_entry(store, endpoint, provider_ids, docs, namespace_text, item_id)
        .await?;
    let destination = pricing.destination.evm.as_deref().with_context(|| {
        format!("item {item_id:?} has no evm destination configured in pricing/{item_id}")
    })?;
    if let Some(claimed) = request.destination.as_deref() {
        if claimed != destination {
            anyhow::bail!(
                "this app's registered evm destination for {item_id:?} ({destination}) \
                 doesn't match what the client expected ({claimed}) - check \
                 mountPaymentWidget's destination option against pricing/{item_id}"
            );
        }
    }
    if let Some(claimed) = request.min_amount {
        if (claimed - pricing.amount_usd).abs() > f64::EPSILON {
            anyhow::bail!(
                "this app's registered price for {item_id:?} (${}) doesn't match what the \
                 client expected (${claimed}) - check mountPaymentWidget's amountUsd option \
                 against pricing/{item_id}",
                pricing.amount_usd
            );
        }
    }
    let network = EVM_NETWORKS
        .iter()
        .find(|n| n.key == request.network)
        .with_context(|| format!("unknown network {:?}", request.network))?;
    let min_units = (pricing.amount_usd * 10f64.powi(USDC_DECIMALS as i32)).round() as u128;
    let amount = verify_evm_payment(
        network,
        network.usdc_contract,
        destination,
        min_units,
        &request.tx_hash,
    )
    .await?;

    let source = format!("evm:{}:{}", network.key, request.tx_hash);
    if !claim_payment_source(&source) {
        anyhow::bail!(
            "transaction {} has already been redeemed elsewhere",
            request.tx_hash
        );
    }
    let receipt = sign_payment_receipt(endpoint, &source);
    let amount_usd = amount as f64 / 10f64.powi(USDC_DECIMALS as i32);
    serde_json::to_vec(&PaymentReceiptResponse {
        verified: true,
        chain: "evm",
        network: network.key.to_string(),
        destination: destination.to_string(),
        asset: "USDC",
        amount_usd,
        tx_hash: request.tx_hash,
        receipt,
    })
    .context("encoding payment receipt response")
}

/// Namespace-scoped admin page at `/pricing` (`/<name>/pricing` or
/// `/documents/<ns>/pricing`) - a copy-paste-free alternative to the raw
/// curl commands in API.md's "Charging for something" pattern. Does not
/// introduce any new write path: the form's JS calls the same `/blob` +
/// `/doc/pricing/<item-id>` primitives any client already could, gated by
/// the same `can_write` check every other write already goes through -
/// this page is purely a convenience wrapper, not a new capability.
const PRICING_ADMIN_PAGE: &str = r#"<!doctype html>
<title>Set pricing</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 560px; margin: 3rem auto; padding: 0 1rem; }
  .subtext { color: #555; }
  label { display: block; margin: 0.75rem 0 0.25rem; font-weight: 600; font-size: 14px; }
  input { width: 100%; padding: 6px; font: inherit; box-sizing: border-box; }
  button { padding: 8px 16px; margin-top: 1rem; }
  #status { color: #666; font-size: 14px; min-height: 1.2em; margin-top: 0.75rem; }
  #status.error { color: #a4231b; }
  #status.ok { color: #1a7a33; }
  #readonly { background: #fff3cd; border: 1px solid #e0c46c; border-radius: 4px; padding: 0.75rem 1rem; margin-top: 1rem; }
  #existing { font-size: 14px; color: #444; margin-top: 1rem; }
  #existing code { user-select: all; }
  #existing ul { padding-left: 1.2rem; }
  #drafts { background: #eef6ff; border: 1px solid #b6d4f5; border-radius: 4px; padding: 0.75rem 1rem; margin-top: 1rem; font-size: 14px; }
  #drafts ul { padding-left: 1.2rem; }
  #drafts button { padding: 2px 8px; margin-top: 0; font-size: 13px; }
</style>
<h1>Set pricing</h1>
<p class="subtext">Writes a <code>pricing/&lt;item id&gt;</code> entry directly on this app's own document - the same thing the curl commands in API.md do, without a terminal. Re-submitting the same item id overwrites its price/destination.</p>
<div id="readonly" hidden>This sidecar doesn't hold write access to this app - pricing can only be set from wherever the app was created or imported with its write ticket.</div>
<div id="drafts" hidden></div>
<div id="existing"></div>
<form id="form" hidden>
  <label for="item-id">Item id</label>
  <input id="item-id" placeholder="e.g. premium">
  <label for="amount">Amount (USD)</label>
  <input id="amount" type="number" step="0.01" min="0" placeholder="0.10">
  <label for="description">Description (optional)</label>
  <input id="description" placeholder="e.g. One run of the simulation">
  <label for="stellar">Stellar destination (optional)</label>
  <input id="stellar" placeholder="G...">
  <label for="evm">EVM destination (optional)</label>
  <input id="evm" placeholder="0x...">
  <button type="submit">Save pricing</button>
  <p id="status"></p>
</form>
<script>
// Same position-based prefix as payment-widget.js/chat-widget.js, fixed
// here for a bug that turned out to live in both of those too: for a
// /documents/<namespace>/... URL, the mount root is 'documents' PLUS the
// namespace segment (two segments, not zero) - slicing to just docsIndex
// drops the namespace entirely, silently routing every call to this
// sidecar's bare root instead of the right document. The /<name>/... form
// was already correct (one segment short of its own URL, hence -1).
// Confirmed live: this page's own /ticket check 404'd 100% of the time
// under /documents/, not intermittently - never a timing issue.
function pathPrefix() {
  const segments = window.location.pathname.split('/').filter(Boolean);
  const docsIndex = segments.indexOf('documents');
  const prefixSegments = docsIndex !== -1 ? segments.slice(0, docsIndex + 2) : segments.slice(0, -1);
  return prefixSegments.length ? `/${prefixSegments.join('/')}` : '';
}
function absoluteUrl(path) {
  return new URL(`${pathPrefix()}/${path}`, window.location.origin).toString();
}
async function fetchJson(url, opts) {
  const response = await fetch(url, opts);
  if (!response.ok) throw new Error(await response.text());
  return response.json();
}

// Fills the form from one draft entry (the app-creator model's own
// pricing_draft.json, written via its write_file tool - see
// CHASSIS_REFERENCE) without submitting anything. The actual write still
// needs a real click on "Save pricing" below.
function fillForm(entry) {
  document.getElementById('item-id').value = entry.item_id || '';
  document.getElementById('amount').value = entry.amount_usd ?? '';
  document.getElementById('description').value = entry.description || '';
  document.getElementById('stellar').value = (entry.destination || {}).stellar || '';
  document.getElementById('evm').value = (entry.destination || {}).evm || '';
}

// A namespace this sidecar only just created (e.g. a create-app session
// that published moments ago) can transiently 404/error for a short
// window before it's fully settled here - the same pattern documented
// for Tenki's own preview URLs elsewhere in this codebase. Retry a
// handful of times before concluding this sidecar genuinely doesn't have
// write access, rather than failing on the very first attempt.
async function fetchJsonWithRetry(url, attempts, delayMs) {
  for (let i = 0; i < attempts; i++) {
    try {
      return await fetchJson(url);
    } catch (err) {
      if (i === attempts - 1) throw err;
      await new Promise((resolve) => setTimeout(resolve, delayMs));
    }
  }
}

(async () => {
  try {
    const ticket = await fetchJsonWithRetry(absoluteUrl('ticket'), 6, 1500);
    if (!ticket.write_ticket) {
      document.getElementById('readonly').hidden = false;
      return;
    }
    document.getElementById('form').hidden = false;
  } catch (err) {
    document.getElementById('readonly').hidden = false;
    document.getElementById('readonly').textContent = 'Could not check write access: ' + err.message;
    return;
  }

  // pricing_draft.json is an ordinary site asset (same route as
  // index.html/client.js) written by the app-creator model, not
  // chassis - plain 404 if the model never wrote one, which is the
  // normal case for most apps and not an error.
  try {
    const drafts = await fetchJson(absoluteUrl('pricing_draft.json'));
    if (Array.isArray(drafts) && drafts.length > 0) {
      const el = document.getElementById('drafts');
      el.hidden = false;
      el.innerHTML = '<p>The app-building agent drafted ' +
        (drafts.length === 1 ? 'this pricing' : 'these pricing entries') +
        ' for your review - nothing is saved until you click Save pricing below:</p><ul>' +
        drafts.map((d, i) =>
          `<li><code>${d.item_id}</code> - $${d.amount_usd}${d.description ? ' - ' + d.description : ''} ` +
          `<button type="button" data-draft-index="${i}">Load into form</button></li>`
        ).join('') + '</ul>';
      el.querySelectorAll('button[data-draft-index]').forEach((btn) => {
        btn.addEventListener('click', () => fillForm(drafts[Number(btn.dataset.draftIndex)]));
      });
      fillForm(drafts[0]);
    }
  } catch (err) {
    // No draft file, or it doesn't parse - the form still works empty.
  }

  try {
    const entries = await fetchJson(absoluteUrl('doc?prefix=pricing/&inline=1'));
    const el = document.getElementById('existing');
    if (entries.length === 0) {
      el.textContent = 'No pricing entries set yet.';
    } else {
      el.innerHTML = '<p>Existing entries (re-enter an id below to edit it):</p><ul>' +
        entries.map((e) => {
          let parsed = {};
          try { parsed = JSON.parse(e.content); } catch (err) {}
          const id = e.key.slice('pricing/'.length);
          return `<li><code>${id}</code> - $${parsed.amount_usd ?? '?'}${parsed.description ? ' - ' + parsed.description : ''}</li>`;
        }).join('') + '</ul>';
    }
  } catch (err) {
    // Non-fatal - the form still works without the listing.
  }
})();

document.getElementById('form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const statusEl = document.getElementById('status');
  statusEl.className = '';
  statusEl.textContent = 'Saving...';
  try {
    const itemId = document.getElementById('item-id').value.trim();
    const amountUsd = parseFloat(document.getElementById('amount').value);
    const description = document.getElementById('description').value.trim();
    const stellar = document.getElementById('stellar').value.trim();
    const evm = document.getElementById('evm').value.trim();
    if (!itemId) throw new Error('item id is required');
    if (!Number.isFinite(amountUsd) || amountUsd <= 0) throw new Error('amount must be a positive number');
    if (!stellar && !evm) throw new Error('at least one destination (Stellar or EVM) is required');
    const destination = {};
    if (stellar) destination.stellar = stellar;
    if (evm) destination.evm = evm;
    const pricing = { amount_usd: amountUsd, destination };
    if (description) pricing.description = description;
    const blob = await fetchJson(absoluteUrl('blob'), {
      method: 'POST',
      body: JSON.stringify(pricing),
    });
    await fetchJson(absoluteUrl(`doc/pricing/${encodeURIComponent(itemId)}`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ hash: blob.hash, size: blob.size }),
    });
    statusEl.className = 'ok';
    statusEl.textContent = `Saved pricing/${itemId}.`;
  } catch (err) {
    statusEl.className = 'error';
    statusEl.textContent = 'Could not save: ' + err.message;
  }
});
</script>
"#;

const CREATE_APP_PAGE: &str = r#"<!doctype html>
<title>Create Yours</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 640px; margin: 3rem auto; padding: 0 1rem; }
  .subtext { color: #555; margin-top: -0.5rem; }
  #status-line { color: #666; font-size: 14px; margin-top: 1rem; }
  #last-message { display: block; color: #222; font-weight: 600; font-size: 15px; margin-top: 0.35rem; min-height: 1.2em; }
  #last-message.stale { color: #a15c00; }
  #preview { width: 100%; height: 70vh; border: 1px solid #ccc; margin-top: 1rem; }
  button { padding: 8px 16px; }
  #whitelist-status { background: #fff3cd; border: 1px solid #e0c46c; padding: 0.75rem 1rem; border-radius: 4px; margin-top: 1rem; }
  #whitelist-status code { user-select: all; }
  #pay label { display: block; margin: 0.75rem 0 0.25rem; font-weight: 600; font-size: 14px; }
  #pay select { padding: 6px; font: inherit; }
  #pay-status { color: #666; font-size: 14px; min-height: 1.2em; margin-top: 0.75rem; }
  #toast { font-size: 12px; background: #fff3cd; border: 1px solid #e0c46c; border-radius: 4px; padding: 6px 10px; margin-top: 0.75rem; display: none; }
</style>
<h1>Create Yours</h1>
<p class="subtext">Spend a half hour and a dollar to build your own bespoke app. You can charge users for goods and services and negotiate with in app peer to peer chat.</p>
<div id="whitelist-status" hidden></div>
<div id="form">
  <div id="pay">
    <label for="network">Pay with</label>
    <select id="network"></select>
    <select id="token"></select>
    <p><button id="pay-button" disabled>Loading payment options...</button></p>
    <p id="pay-status"></p>
  </div>
</div>
<div id="working" hidden>
  <div id="status-line">status: <span id="status">submitting payment...</span></div>
  <span id="last-message"></span>
  <div id="toast"></div>
  <iframe id="preview" hidden></iframe>
</div>
<script>
// This page is served unchanged regardless of which sidecar or reverse-
// proxy prefix loaded it (e.g. nobody.news fronts chassis at /apps/...),
// so a hardcoded absolute path like '/create-app' silently breaks under
// any such prefix - exactly the bug that already broke chat's Send button
// on nobody.news once (see chat.js's own pathPrefix()). This page is always
// mounted at a fixed, known trailing segment ('/create-app'), so the prefix
// is just whatever comes before that in the current URL.
function pathPrefix() {
  const path = window.location.pathname;
  const idx = path.indexOf('/create-app');
  return idx > 0 ? path.slice(0, idx) : '';
}

// Checked once on load, not polled - whitelist status doesn't change while
// this tab is open, and an admin adding this endpoint id happens entirely
// out of band (see [[project_ios_chassis_architecture]]).
(async () => {
  try {
    const r = await fetch(pathPrefix() + '/create-app/whitelist-status');
    const j = await r.json();
    const el = document.getElementById('whitelist-status');
    if (j.mode === 'disabled') {
      el.hidden = false;
      el.textContent = j.message || 'App creation is not configured on this sidecar.';
      document.getElementById('form').hidden = true;
    } else if (j.mode === 'proxied' && j.whitelisted === false) {
      el.hidden = false;
      el.innerHTML = 'Not yet whitelisted for app creation. Post this ID on the '
        + '<b>chassis</b> chat topic to request access: <code>' + j.endpoint_id + '</code>';
      document.getElementById('form').hidden = true;
    } else if (j.mode === 'proxied' && j.whitelisted === null) {
      el.hidden = false;
      el.textContent = 'Could not reach the app-creation proxy to check whitelist status - try again shortly.';
    }
    // mode === 'direct', or mode === 'proxied' with whitelisted === true:
    // no message needed, the form stays visible as normal.
  } catch (err) {
    // Fail open - a broken status check shouldn't block the form itself.
  }
})();

// The session id of a sandbox this tab is responsible for, if any - used
// to stop it on pagehide (see below). Cleared once the session reaches a
// terminal state on its own, since chassis has already closed the Tenki
// session by then and there is nothing left to stop.
let activeSessionId = null;

// Pay-with-crypto: entirely data-driven off GET /create-app/payment-options
// so a new token or network is a server-side constants change only -
// nothing here names a specific chain or token, everything is populated
// from whatever the server advertises. Users pay their own network fee on
// every chain for now (no sponsorship yet).
let paymentOptions = null;

const networkSelect = document.getElementById('network');
const tokenSelect = document.getElementById('token');
const payButton = document.getElementById('pay-button');
const payStatusEl = document.getElementById('pay-status');

function setPayStatus(message) {
  payStatusEl.textContent = message || '';
}

function currentNetwork() {
  return paymentOptions.networks.find((n) => n.key === networkSelect.value);
}

function populateTokens() {
  const network = currentNetwork();
  tokenSelect.innerHTML = '';
  for (const token of network.tokens) {
    const opt = document.createElement('option');
    opt.value = token;
    opt.textContent = token;
    tokenSelect.appendChild(opt);
  }
}

(async () => {
  try {
    const r = await fetch(pathPrefix() + '/create-app/payment-options');
    paymentOptions = await r.json();
    // This chassis's own wallet, when it has one, comes first: no browser
    // extension needed.
    if (paymentOptions.chassis_wallet) {
      paymentOptions.networks.unshift({
        key: 'chassis-wallet', chain: 'chassis-wallet', label: 'Chassis wallet (Stellar Testnet)', tokens: ['USDC'],
      });
    }
    networkSelect.innerHTML = '';
    for (const network of paymentOptions.networks) {
      const opt = document.createElement('option');
      opt.value = network.key;
      opt.textContent = network.label;
      networkSelect.appendChild(opt);
    }
    populateTokens();
    updatePayButton();
    payButton.disabled = false;
  } catch (err) {
    setPayStatus('Could not load payment options - reload the page to try again.');
  }
})();
networkSelect.addEventListener('change', () => { populateTokens(); updatePayButton(); });

function updatePayButton() {
  payButton.textContent = (currentNetwork().chain === 'chassis-wallet' ? 'Pay $' : 'Connect wallet and pay $')
    + paymentOptions.price_usd;
}

// The approval page lives on the wallet's own origin (wallet.localhost),
// isolated from this page, so the outcome comes only from chassis itself.
// Chassis starts the sandbox the first time it sees the request paid.
async function payWithChassisWallet(popup) {
  try {
    setPayStatus('Asking your chassis wallet...');
    const r = await fetch(pathPrefix() + '/create-app/pay/wallet', { method: 'POST' });
    const request = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(request.error || r.statusText);
    if (popup) {
      popup.location.href = request.approve_url;
      setPayStatus('Approve the payment in the chassis wallet window...');
    } else {
      payStatusEl.replaceChildren('Your browser blocked the wallet window. ',
        Object.assign(document.createElement('a'), {
          href: request.approve_url, target: 'chassis-wallet', textContent: 'Open it to approve the payment',
        }));
    }
    const deadline = Date.now() + 15 * 60 * 1000;
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 1500));
      const pr = await fetch(pathPrefix() + '/create-app/pay/wallet/' + request.request_id, { method: 'POST' });
      const state = await pr.json().catch(() => ({}));
      if (!pr.ok) throw new Error(state.error || pr.statusText);
      if (state.status === 'processing') setPayStatus('Paying...');
      if (state.status === 'paid') {
        if (state.session_id) return state.session_id;
        throw new Error(state.error || 'paid, but no sandbox was started');
      }
      if (state.status === 'rejected') throw new Error('you rejected it in the wallet');
      if (state.status === 'failed') throw new Error(state.error);
    }
    throw new Error('the request expired before it was approved');
  } catch (err) {
    if (popup && !popup.closed) {
      try { popup.close(); } catch (_) {}
    }
    throw err;
  }
}

// Loaded from a CDN as real ES modules, not bundled - this page is a plain
// static string with no build step. Stellar Wallets Kit (the multi-wallet
// abstraction) was tried first and rejected: its own published package
// currently fails to load through every CDN ES-module resolver tested
// (jsdelivr, esm.sh) because its per-wallet submodules (e.g. the Freighter
// one) were built against an older @stellar/freighter-api export shape
// than what those resolvers pull in as "latest" - a real, reproducible
// upstream version-compatibility bug, not a guess. Freighter's own package
// loads cleanly on its own, so this talks to it directly for now; revisit
// Stellar Wallets Kit once that's fixed upstream or this is vendored
// properly instead of CDN-resolved.
async function payOnStellar(network) {
  setPayStatus('Loading Stellar libraries...');
  const [sdk, freighterModule] = await Promise.all([
    import('https://cdn.jsdelivr.net/npm/@stellar/stellar-sdk@latest/+esm'),
    import('https://cdn.jsdelivr.net/npm/@stellar/freighter-api@latest/+esm'),
  ]);
  const { TransactionBuilder, Account, Asset, Operation, Networks, BASE_FEE } = sdk;
  const freighter = freighterModule.default;

  setPayStatus('Connecting to Freighter...');
  const access = await freighter.requestAccess();
  if (access.error) throw new Error(access.error.message || String(access.error));
  const address = access.address;

  setPayStatus('Building the payment transaction...');
  const horizonBase = 'https://horizon-testnet.stellar.org';
  const accountResp = await fetch(horizonBase + '/accounts/' + address);
  if (!accountResp.ok) {
    throw new Error('could not load your Stellar testnet account - does it have a balance and a USDC trustline?');
  }
  const accountJson = await accountResp.json();
  const account = new Account(address, accountJson.sequence);
  const usdcAsset = new Asset('USDC', network.usdc_issuer);
  const tx = new TransactionBuilder(account, {
    fee: BASE_FEE,
    networkPassphrase: Networks.TESTNET,
  })
    .addOperation(Operation.payment({
      destination: network.destination,
      asset: usdcAsset,
      amount: String(paymentOptions.price_usd),
    }))
    .setTimeout(180)
    .build();

  setPayStatus('Approve the payment in Freighter...');
  const signed = await freighter.signTransaction(tx.toXDR(), {
    networkPassphrase: Networks.TESTNET,
    address,
  });
  if (signed.error) throw new Error(signed.error.message || String(signed.error));

  // Starts the sandbox immediately, before Horizon has even been asked
  // whether this transaction succeeded - chassis verifies in the
  // background and kills the sandbox if it turns out not to have paid, so
  // there's no need to wait here first.
  setPayStatus('Submitting payment and starting your sandbox...');
  const payResp = await fetch(pathPrefix() + '/create-app/pay/stellar', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({xdr: signed.signedTxXdr}),
  });
  if (!payResp.ok) throw new Error(await payResp.text());
  const started = await payResp.json();
  return started.session_id;
}

async function payOnEvm(network) {
  if (!window.ethereum) throw new Error('MetaMask is not available');
  setPayStatus('Connecting to MetaMask...');
  const [account] = await window.ethereum.request({ method: 'eth_requestAccounts' });

  setPayStatus('Switching network...');
  try {
    await window.ethereum.request({
      method: 'wallet_switchEthereumChain',
      params: [{ chainId: network.chain_id_hex }],
    });
  } catch (switchError) {
    if (switchError && switchError.code === 4902) {
      throw new Error('Add ' + network.label + ' to MetaMask first, then try again.');
    }
    throw switchError;
  }

  // ERC-20 transfer(address,uint256), encoded by hand - one fixed call
  // shape doesn't need a whole ABI-encoding library.
  const selector = 'a9059cbb';
  const destinationWord = network.destination.replace(/^0x/, '').toLowerCase().padStart(64, '0');
  const amountUnits = BigInt(paymentOptions.price_usd) * 1000000n; // USDC: 6 decimals
  const amountWord = amountUnits.toString(16).padStart(64, '0');
  const data = '0x' + selector + destinationWord + amountWord;

  setPayStatus('Approve the payment in MetaMask...');
  const txHash = await window.ethereum.request({
    method: 'eth_sendTransaction',
    params: [{ from: account, to: network.usdc_contract, data, value: '0x0' }],
  });

  // Starts the sandbox immediately, before the transaction has even been
  // mined (which can take the better part of a minute) - chassis polls for
  // the receipt in the background and kills the sandbox if it never mines
  // or doesn't turn out to be a qualifying payment.
  setPayStatus('Starting your sandbox while the payment confirms...');
  const payResp = await fetch(pathPrefix() + '/create-app/pay/evm', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify({ network: network.key, tx_hash: txHash }),
  });
  if (!payResp.ok) throw new Error(await payResp.text());
  const started = await payResp.json();
  return started.session_id;
}

function enterSandboxUi(sessionId) {
  activeSessionId = sessionId;
  document.getElementById('form').hidden = true;
  document.getElementById('working').hidden = false;
  poll(sessionId);
}

payButton.addEventListener('click', async () => {
  payButton.disabled = true;
  try {
    const network = currentNetwork();
    // Opened before any await, while the click still counts as a user
    // gesture, or the browser blocks it.
    const sessionId = network.chain === 'chassis-wallet'
      ? await payWithChassisWallet(window.open('', 'chassis-wallet', 'popup,width=460,height=700'))
      : network.chain === 'stellar' ? await payOnStellar(network) : await payOnEvm(network);
    enterSandboxUi(sessionId);
  } catch (err) {
    setPayStatus('Payment failed: ' + (err && err.message ? err.message : String(err)));
    payButton.disabled = false;
  }
});

// Stops the sandbox (and tells the harness, running in the iframe below,
// to close any preview window it opened) when this tab is closed,
// reloaded, or navigated away from. sendBeacon is used rather than fetch
// because a regular request started during pagehide/unload is not
// reliably delivered - the page may finish tearing down before it goes
// out - while sendBeacon is specifically designed to survive that.
window.addEventListener('pagehide', () => {
  if (activeSessionId) {
    navigator.sendBeacon(pathPrefix() + '/create-app/' + activeSessionId + '/stop');
  }
});

// Chassis itself now withholds preview_url from this status response until
// its own server-side poll of the harness has already confirmed the URL is
// live (see supervise_create_app_session's preview_confirmed guard) - so by
// the time this ever sees a non-null preview_url, it's already safe to load
// exactly once. Previously this reloaded the iframe on a fixed schedule
// (with a changing cache-bust param) for the first several ticks as a
// blind workaround for Tenki's edge-route propagation delay - confirmed
// live to be the cause of a real bug: each reload wiped the input field's
// focus and any text the user had already typed, requiring several clicks
// before typing would actually stick.
let previewUrlSet = null;

// Ported from harness.py's own INDEX_PAGE (the in-sandbox chat UI) - same
// thresholds, same one-shot-per-threshold behavior, so both surfaces warn
// the user the same way. Tracked separately from the harness's own copy
// (different DOM, different page lifetime) rather than shared, so this is
// deliberately a duplicate, not a dependency.
const toastEl = document.getElementById('toast');
const THRESHOLDS = [50, 25, 10];
const tokenThresholdsShown = new Set();
const timeThresholdsShown = new Set();
let toastTimer = null;

function showToast(message) {
  toastEl.textContent = message;
  toastEl.style.display = 'block';
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toastEl.style.display = 'none'; }, 10000);
}

function checkThresholds(costUsd, budgetUsd, timeRemainingPct) {
  if (!budgetUsd) return;
  const tokenPct = Math.max(0, Math.round(100 * (1 - costUsd / budgetUsd)));
  const timePct = Math.max(0, Math.round(timeRemainingPct));
  let crossed = false;
  for (const threshold of THRESHOLDS) {
    if (tokenPct <= threshold && !tokenThresholdsShown.has(threshold)) {
      tokenThresholdsShown.add(threshold);
      crossed = true;
    }
    if (timePct <= threshold && !timeThresholdsShown.has(threshold)) {
      timeThresholdsShown.add(threshold);
      crossed = true;
    }
  }
  if (crossed) {
    showToast(`Heads up - about ${tokenPct}% of tokens and ${timePct}% of time remain.`);
  }
}

// Friendlier than the raw snake_case status value for the two states a
// user is most likely to actually read while waiting: everything else
// (ready/publishing/published/budget_exhausted/stopped/failed) is left
// as-is, already clear enough on its own.
const STATUS_LABELS = {
  verifying_payment: 'submitting payment - waiting for on-chain confirmation...',
  launching: 'payment confirmed - launching sandbox...',
};
function statusLabel(status) {
  return STATUS_LABELS[status] || status;
}

async function poll(id) {
  let statusText, j = null;
  try {
    const r = await fetch(pathPrefix() + '/create-app/' + id + '/status');
    if (!r.ok) {
      statusText = 'error: ' + await r.text();
    } else {
      j = await r.json();
      statusText = statusLabel(j.status) + (j.error ? (' - ' + j.error) : '');
    }
  } catch (err) {
    statusText = 'error checking status: ' + err;
  }
  document.getElementById('status').textContent = statusText;
  const lastMessageEl = document.getElementById('last-message');
  if (j && j.last_message) {
    lastMessageEl.textContent = j.last_message;
    const ageMs = j.last_progress_at ? (Date.now() - j.last_progress_at) : 0;
    // No update from the harness in a while - still showing its last real
    // narration (never blanked, see CreateAppSession.last_message), just
    // flagged so a genuine stall is visible before any hard failure fires.
    lastMessageEl.classList.toggle('stale', ageMs > 15000);
  } else {
    lastMessageEl.textContent = '';
    lastMessageEl.classList.remove('stale');
  }
  if (j && j.cost_usd != null && j.budget_usd != null && j.created_at && j.timeout_at) {
    const totalMs = new Date(j.timeout_at) - new Date(j.created_at);
    const elapsedMs = Date.now() - new Date(j.created_at);
    const timePct = 100 * (1 - elapsedMs / totalMs);
    checkThresholds(j.cost_usd, j.budget_usd, timePct);
  }
  const preview = document.getElementById('preview');
  if (j && j.preview_url && j.preview_url !== previewUrlSet) {
    preview.hidden = false;
    preview.src = j.preview_url;
    previewUrlSet = j.preview_url;
  }
  if (j && (j.status === 'published' || j.status === 'budget_exhausted')) {
    activeSessionId = null;
    let statusLine = statusText + ' - reload the home page to see it under Imported';
    if (j.namespace) {
      const pricingUrl = pathPrefix() + '/documents/' + j.namespace + '/pricing';
      statusLine += '. If it charges for anything, set its price here (no terminal needed): '
        + '<a href="' + pricingUrl + '">' + pricingUrl + '</a>';
    }
    document.getElementById('status').innerHTML = statusLine;
    return;
  }
  if (j && (j.status === 'failed' || j.status === 'stopped')) {
    activeSessionId = null;
    return;
  }
  setTimeout(() => poll(id), 3000);
}
</script>
"#;

// ---------------------------------------------------------------------
// Per-app browser origins and the chassis wallet
// ---------------------------------------------------------------------
//
// Every app on a chassis used to share one browser origin
// (http://127.0.0.1:<port>), so every app could read every other app's
// localStorage/cookies/IndexedDB, and a wallet extension's per-site
// permission covered all of them at once. Browsers resolve any
// `*.localhost` name to loopback on their own (no DNS, no certificates, and
// still a secure context), so with BOTTOM_UP_APP_ORIGINS=1 each app is
// served at the root of http://<label>.localhost:<port>/. What changes:
//
// - On its own origin, an app's namespace-scoped routes are at `/`, so an
//   app that derives its API prefix from location.pathname gets '' and
//   works unchanged. The old prefixed paths still answer for fetches.
// - Top-level navigations to an app page (`/<name>/x`, `/documents/<ns>/x`,
//   on any host) are redirected to `/x` on that app's own origin. Fetches
//   are never redirected: apps read other namespaces' documents (tss reads
//   the root registry, chat reads each topic's document) and data access
//   stays capability-based, as before.
// - POSTs carrying a foreign Origin are refused, and the landing page's
//   admin routes refuse POSTs from any app origin.
// - The browser-set Origin header is now an unforgeable app identity, which
//   is what the chassis wallet's per-app permission is keyed on.
//
// The chassis wallet: a BIP-39 wallet held by this process (src/wallet.rs),
// sealed in DATA_DIR under a key kept in the macOS Keychain. Apps never see
// keys or sign anything. An app asks to pay a pricing/<item> entry; the user
// approves on http://wallet.localhost:<port>/, a separate origin apps can
// neither script nor frame; chassis builds, signs and submits the payment,
// then runs the same verification and receipt path an external wallet's
// payment goes through. Stellar testnet only for now. Never active behind a
// reverse proxy (any Forwarded/X-Forwarded-* header) or on a non-loopback
// Host, so a public sidecar can't expose its operator's funds.

const APP_ORIGIN_RESERVED_LABELS: &[&str] = &["wallet", "www"];
const WALLET_KEYCHAIN_SERVICE: &str = "engineering.chassis.wallet";
// Holds the sealed BIP-39 seed. (Before 2026-10-28 it was
// stellar-wallet.sealed holding the phrase's entropy - no longer read.)
const WALLET_SEALED_FILE: &str = "stellar-wallet-seed.sealed";
const WALLET_KEY_FILE: &str = "wallet-sealing.key";
const WALLET_CONNECTED_APPS_FILE: &str = "connected-apps.json";
const WALLET_REQUEST_TTL: Duration = Duration::from_secs(15 * 60);
// How far the XLM cost may move between the quote and the ledger closing
// before the payment fails instead of overpaying.
const WALLET_SLIPPAGE: f64 = 1.02;
const WALLET_MAX_FEE_STROOPS: u32 = 10_000;
const WALLET_TX_VALID_SECS: u64 = 180;
const FRIENDBOT_URL: &str = "https://friendbot.stellar.org/?addr=";
// Circle's own faucet; it sends testnet USDC only to accounts that already
// trust USDC, which is why every new wallet adds that trustline.
const USDC_FAUCET_URL: &str = "https://faucet.circle.com/";
// What one click of the wallet page's "Get test USDC" button delivers.
const WALLET_TOPUP_USDC: f64 = 10.0;
// XLM the wallet keeps beyond a top-up's cost - its minimum balance
// (base reserve plus the USDC trustline) and fees - before it asks
// Friendbot for more.
const WALLET_XLM_RESERVE_MARGIN: f64 = 5.0;
// Horizon is load-balanced and can briefly fail, or 404 an account it
// already has (a node a ledger or two behind, or just after Friendbot).
// Treating either as "not funded" once showed a funded wallet as unfunded.
const HORIZON_ATTEMPTS: u32 = 3;
const HORIZON_RETRY_DELAY: Duration = Duration::from_secs(1);
// How long to keep re-asking about an account that should exist before
// believing a 404: briefly for a status check, longer right after Friendbot.
const WALLET_ACCOUNT_SETTLE: Duration = Duration::from_secs(10);
const WALLET_STATUS_SETTLE: Duration = Duration::from_secs(2);
// Friendbot waits for its transaction to close, normally ~5s.
const FRIENDBOT_TIMEOUT: Duration = Duration::from_secs(60);
const WALLET_ORIGIN_SECURITY_HEADERS: &str = "content-security-policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\nx-frame-options: DENY\r\ncross-origin-opener-policy: same-origin\r\nreferrer-policy: no-referrer\r\ncache-control: no-store\r\n";

static APP_ORIGINS_ENABLED: AtomicBool = AtomicBool::new(false);
/// Set only when the wallet is enabled - `None` means "no wallet here".
static WALLET_CONFIG: OnceLock<WalletConfig> = OnceLock::new();
static WALLET_REQUESTS: OnceLock<StdMutex<HashMap<String, WalletPayRequest>>> = OnceLock::new();
/// Serializes everything that reads-then-writes the wallet: creation and
/// restore (so two can't race), and payments (so two can't reuse one
/// account sequence number).
static WALLET_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Debug)]
enum WalletKeyStore {
    Keychain,
    File,
}

struct WalletConfig {
    dir: PathBuf,
    key_store: WalletKeyStore,
}

fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1") | Ok("true"))
}

fn configure_app_origins(bottom_up_dir: &Path) {
    if !env_flag(APP_ORIGINS_ENV) {
        println!("per-app origins: disabled (set {APP_ORIGINS_ENV}=1 on a local install)");
        return;
    }
    APP_ORIGINS_ENABLED.store(true, Ordering::Relaxed);
    println!("per-app origins: enabled - each app at http://<app>.localhost:<port>/");
    if std::env::var(WALLET_ENV).as_deref() == Ok("0") {
        println!("chassis wallet: disabled ({WALLET_ENV}=0)");
        return;
    }
    let key_store = match std::env::var(WALLET_KEY_STORE_ENV).as_deref() {
        Ok("file") => WalletKeyStore::File,
        Ok("keychain") if cfg!(target_os = "macos") => WalletKeyStore::Keychain,
        Err(_) if cfg!(target_os = "macos") => WalletKeyStore::Keychain,
        Err(_) => WalletKeyStore::File,
        Ok(other) => {
            eprintln!("chassis wallet: disabled ({WALLET_KEY_STORE_ENV}={other:?} isn't usable here)");
            return;
        }
    };
    // Absolute and symlink-free, because the Keychain item is named after
    // it: a relative DATA_DIR would let two chassis started from different
    // directories share one sealing key.
    let dir = std::fs::canonicalize(bottom_up_dir)
        .or_else(|_| std::path::absolute(bottom_up_dir))
        .unwrap_or_else(|_| bottom_up_dir.to_path_buf())
        .join("wallet");
    println!(
        "chassis wallet: enabled (Stellar testnet, key in {}) at http://wallet.localhost:<port>/",
        match key_store {
            WalletKeyStore::Keychain => "the login Keychain",
            WalletKeyStore::File => "a file in DATA_DIR",
        }
    );
    let _ = WALLET_CONFIG.set(WalletConfig { dir, key_store });
}

#[derive(Default)]
struct RequestHeaders {
    host: Option<String>,
    origin: Option<String>,
    sec_fetch_dest: Option<String>,
    accept: Option<String>,
    forwarded: bool,
}

#[derive(Clone, PartialEq, Debug)]
enum LocalOrigin {
    /// 127.0.0.1, localhost or [::1] - the landing page and admin routes.
    Bare,
    App(String),
    Wallet,
}

struct LocalRequest {
    kind: LocalOrigin,
    /// ":4939", or "" when the Host header had no port.
    port: String,
}

fn split_host_port(host: &str) -> (&str, &str) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let (name, port) = host.split_at(end + 2);
            return (name, port);
        }
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (name, &host[name.len()..])
        }
        _ => (host, ""),
    }
}

fn classify_local_host(host: &str) -> Option<LocalRequest> {
    let (name, port) = split_host_port(host);
    let kind = match name {
        "127.0.0.1" | "localhost" | "[::1]" => LocalOrigin::Bare,
        "wallet.localhost" => LocalOrigin::Wallet,
        _ => {
            let label = name.strip_suffix(".localhost")?;
            if label.is_empty() || !label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return None;
            }
            LocalOrigin::App(label.to_string())
        }
    };
    Some(LocalRequest {
        kind,
        port: port.to_string(),
    })
}

/// `None` whenever per-app origins are off, the request came through a
/// proxy, or its Host isn't a loopback name - every such request is served
/// exactly as before this feature existed.
fn local_request(headers: &RequestHeaders) -> Option<LocalRequest> {
    if !APP_ORIGINS_ENABLED.load(Ordering::Relaxed) || headers.forwarded {
        return None;
    }
    classify_local_host(headers.host.as_deref()?)
}

fn app_origin_url(label: &str, port: &str) -> String {
    format!("http://{label}.localhost{port}")
}

fn wallet_origin_url(port: &str) -> String {
    format!("http://wallet.localhost{port}")
}

/// Which local origin (on this same port) an Origin header names, if any.
fn origin_header_kind(origin: &str, port: &str) -> Option<LocalOrigin> {
    let host = origin.strip_prefix("http://")?;
    let request = classify_local_host(host)?;
    (request.port == port).then_some(request.kind)
}

fn is_admin_post_path(path: &str) -> bool {
    path == "/apps"
        || path.starts_with("/create-app/")
        || (path.starts_with("/apps/") && path.ends_with("/delete"))
        || (path.starts_with("/imports/") && path.ends_with("/delete"))
}

/// Cross-site request forgery guard. No Origin header (curl, the installer,
/// other sidecars' server-side calls) is allowed through unchanged.
fn local_post_refusal(local: &LocalRequest, headers: &RequestHeaders, path: &str) -> Option<String> {
    let origin = headers.origin.as_deref()?;
    match origin_header_kind(origin, &local.port) {
        None => Some(format!("cross-site request from {origin} refused")),
        Some(LocalOrigin::Bare) => None,
        Some(_) if is_admin_post_path(path) => Some(format!(
            "{path} is a chassis admin route; it only accepts requests from the landing page, not from an app ({origin})"
        )),
        Some(_) => None,
    }
}

fn is_navigation(method: &str, headers: &RequestHeaders) -> bool {
    if method != "GET" && method != "HEAD" {
        return false;
    }
    match headers.sec_fetch_dest.as_deref() {
        Some(dest) => dest == "document",
        None => headers.accept.as_deref().is_some_and(|accept| accept.contains("text/html")),
    }
}

fn slug_label(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    slug[..slug.len().min(40)].trim_end_matches('-').to_string()
}

/// namespace -> origin label for every app this chassis knows. A name's
/// slug (`nobody.news` -> `nobody-news`) when that's unambiguous, otherwise
/// the slug plus the namespace's first 8 hex digits. Recomputed per request
/// from the provider snapshot, so it always matches the current app list.
fn app_origin_labels(info: &ProviderInfo) -> HashMap<String, String> {
    let mut by_slug: HashMap<String, Vec<&String>> = HashMap::new();
    for (namespace, doc) in &info.doc_namespace {
        by_slug.entry(slug_label(&doc.name)).or_default().push(namespace);
    }
    let mut labels = HashMap::new();
    for (slug, namespaces) in by_slug {
        let unique = namespaces.len() == 1
            && !slug.is_empty()
            && !APP_ORIGIN_RESERVED_LABELS.contains(&slug.as_str());
        for namespace in namespaces {
            let short = namespace.get(..8).unwrap_or(namespace);
            let label = if unique {
                slug.clone()
            } else if slug.is_empty() {
                format!("ns-{short}")
            } else {
                format!("{slug}-{short}")
            };
            labels.insert(namespace.clone(), label);
        }
    }
    labels
}

/// The namespace whose own origin this request is on, if it's on one.
fn app_origin_namespace(info: &ProviderInfo, local: &LocalRequest) -> Option<String> {
    let LocalOrigin::App(label) = &local.kind else {
        return None;
    };
    app_origin_labels(info)
        .into_iter()
        .find_map(|(namespace, candidate)| (&candidate == label).then_some(namespace))
}

/// A path that names its app explicitly - `/documents/<ns>/...` or
/// `/<name>/...` - split into (namespace, suffix). On an app's own origin
/// the app lives at `/`, so a single-segment path there (`/chat.js`) is
/// that app's own asset, never another app that happens to be named
/// `chat.js`: the named form needs its trailing slash to count.
fn explicit_app_route(info: &ProviderInfo, path: &str, on_app_origin: bool) -> Option<(String, String)> {
    if let Some((namespace, suffix)) = document_route_path(path) {
        return Some((namespace.to_string(), suffix.to_string()));
    }
    if on_app_origin && !path[1..].contains('/') {
        return None;
    }
    let (name, suffix) = top_level_named_path(path)?;
    // The raw request path is still percent-encoded here (e.g. a space in
    // a create-app-assigned name becomes %20) while registered names in
    // `ProviderInfo` are plain decoded text - decode before matching, or
    // any name with a space or other reserved character (previously
    // impossible; now routine since create-app lets a user type an
    // arbitrary name) 404s even though the app exists and its own href
    // already points here. `percent_decode_form`'s `+`-means-space rule is
    // technically form/query semantics, not path semantics, but no browser
    // encodes a literal `+` in a path as bare `+`, so this is safe in
    // practice without a separate path-decoder.
    let namespace = resolve_document_name(info, &percent_decode_form(name).ok()?).ok()?;
    Some((namespace, suffix.to_string()))
}

/// Where a top-level navigation should go instead. An app lives at the
/// root of its own origin, so its old prefixed URLs (`/<name>/x`,
/// `/documents/<ns>/x`) go to `/x` there - from any host, its own included.
fn app_origin_redirect(info: &ProviderInfo, local: &LocalRequest, path: &str, raw_target: &str) -> Option<String> {
    let query = raw_target.split_once('?').map(|(_, query)| format!("?{query}")).unwrap_or_default();
    let own_namespace = app_origin_namespace(info, local);
    if let Some((namespace, suffix)) = explicit_app_route(info, path, own_namespace.is_some()) {
        let label = app_origin_labels(info).remove(&namespace)?;
        return Some(format!("{}{suffix}{query}", app_origin_url(&label, &local.port)));
    }
    // The landing page and create-app are admin pages: keep them off app
    // origins. (`/` on an app's own origin is that app.)
    let admin_page = path == "/create-app" || (path == "/" && own_namespace.is_none());
    (matches!(local.kind, LocalOrigin::App(_)) && admin_page)
        .then(|| format!("http://127.0.0.1{}{raw_target}", local.port))
}

async fn write_async_http_redirect(stream: &mut tokio::net::TcpStream, location: &str) -> Result<()> {
    record_http_response("302 Found", 0);
    let headers = format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncache-control: no-store\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing redirect")
}

async fn write_async_http_response_with_headers(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> Result<()> {
    record_http_response(status, body.len() as u64);
    let headers = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing async response headers")?;
    stream.write_all(body).await.context("writing async response body")
}

// ----- wallet key storage -----

fn wallet_config() -> Option<&'static WalletConfig> {
    WALLET_CONFIG.get()
}

fn wallet_lock() -> &'static tokio::sync::Mutex<()> {
    WALLET_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))
}

/// The 32-byte key the wallet file is sealed under. Blocking: the Keychain
/// may show the user an access prompt (e.g. after an unsigned binary
/// update), so callers run this on a blocking thread, and only when the
/// user is actively using the wallet.
fn wallet_sealing_key_blocking(config: &WalletConfig, create: bool) -> Result<Option<[u8; 32]>> {
    match config.key_store {
        WalletKeyStore::File => {
            let path = config.dir.join(WALLET_KEY_FILE);
            match std::fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes.as_slice().try_into().map_err(|_| {
                    anyhow::anyhow!("{} is not a 32-byte key", path.display())
                })?)),
                Err(error) if error.kind() == ErrorKind::NotFound && create => {
                    let key = wallet::generate_entropy()?;
                    write_private_file(&path, &key)?;
                    Ok(Some(key))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
            }
        }
        WalletKeyStore::Keychain => wallet_keychain_key(config, create),
    }
}

#[cfg(target_os = "macos")]
fn wallet_keychain_key(config: &WalletConfig, create: bool) -> Result<Option<[u8; 32]>> {
    use security_framework::passwords::{get_generic_password, set_generic_password};
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    // One item per chassis install, keyed by its own wallet directory.
    let account = config.dir.display().to_string();
    match get_generic_password(WALLET_KEYCHAIN_SERVICE, &account) {
        Ok(bytes) => Ok(Some(bytes.as_slice().try_into().map_err(|_| {
            anyhow::anyhow!("the Keychain's chassis wallet key is not 32 bytes")
        })?)),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND && create => {
            let key = wallet::generate_entropy()?;
            set_generic_password(WALLET_KEYCHAIN_SERVICE, &account, &key)
                .map_err(|error| anyhow::anyhow!("saving the wallet key to the Keychain: {error}"))?;
            Ok(Some(key))
        }
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(anyhow::anyhow!("reading the wallet key from the Keychain: {error}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn wallet_keychain_key(_config: &WalletConfig, _create: bool) -> Result<Option<[u8; 32]>> {
    anyhow::bail!("the Keychain key store is only available on macOS")
}

fn wallet_exists(config: &WalletConfig) -> bool {
    config.dir.join(WALLET_SEALED_FILE).exists()
}

async fn load_wallet_seed(config: &'static WalletConfig) -> Result<wallet::Seed> {
    tokio::task::spawn_blocking(move || {
        let sealed = std::fs::read(config.dir.join(WALLET_SEALED_FILE)).context("reading the wallet file")?;
        let key = wallet_sealing_key_blocking(config, false)?
            .context("the wallet file exists but its key is missing from the key store")?;
        let seed = wallet::open(&key, &sealed)?;
        seed.as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("wallet file holds the wrong amount of key material"))
    })
    .await
    .context("wallet key task panicked")?
}

async fn store_new_wallet(config: &'static WalletConfig, seed: wallet::Seed) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.dir)
            .with_context(|| format!("creating {}", config.dir.display()))?;
        if wallet_exists(config) {
            anyhow::bail!("this chassis already has a wallet");
        }
        let key = wallet_sealing_key_blocking(config, true)?.context("no wallet key")?;
        write_private_file(&config.dir.join(WALLET_SEALED_FILE), &wallet::seal(&key, &seed)?)
    })
    .await
    .context("wallet key task panicked")?
}

fn wallet_account_id(seed: &wallet::Seed) -> String {
    wallet::stellar_account_id(&wallet::stellar_public(&wallet::stellar_secret(seed, 0)))
}

// ----- connected apps (the per-app permission) -----

#[derive(Clone, Serialize, Deserialize)]
struct ConnectedApp {
    name: String,
    origin: String,
    connected_at: u64,
}

fn load_connected_apps(config: &WalletConfig) -> BTreeMap<String, ConnectedApp> {
    std::fs::read(config.dir.join(WALLET_CONNECTED_APPS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_connected_apps(config: &WalletConfig, apps: &BTreeMap<String, ConnectedApp>) -> Result<()> {
    let path = config.dir.join(WALLET_CONNECTED_APPS_FILE);
    let temp = config.dir.join(format!("{WALLET_CONNECTED_APPS_FILE}.tmp"));
    std::fs::write(&temp, serde_json::to_vec_pretty(apps)?).context("writing connected apps")?;
    std::fs::rename(&temp, &path).context("saving connected apps")
}

// ----- pay requests -----

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum WalletRequestState {
    Pending,
    Processing,
    Paid { receipt: serde_json::Value },
    Rejected,
    Failed { error: String },
}

#[derive(Clone)]
struct WalletPayRequest {
    namespace: String,
    app_name: String,
    app_origin: String,
    item_id: String,
    description: Option<String>,
    amount_usd: f64,
    destination: String,
    created: Instant,
    state: WalletRequestState,
    /// Paying for /create-app itself rather than an app's pricing entry.
    create_app: bool,
    /// The sandbox session a paid /create-app request was redeemed for, so
    /// one payment can only ever start one session.
    create_app_session: Option<String>,
}

fn wallet_requests() -> std::sync::MutexGuard<'static, HashMap<String, WalletPayRequest>> {
    let mut requests = WALLET_REQUESTS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .expect("wallet requests lock poisoned");
    requests.retain(|_, request| {
        request.created.elapsed() < WALLET_REQUEST_TTL
            || matches!(request.state, WalletRequestState::Processing)
    });
    requests
}

fn set_wallet_request_state(id: &str, state: WalletRequestState) {
    if let Some(request) = wallet_requests().get_mut(id) {
        request.state = state;
    }
}

fn json_body(value: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&value).unwrap_or_default()
}

fn json_error(status: &'static str, message: impl std::fmt::Display) -> (&'static str, Vec<u8>) {
    (status, json_body(serde_json::json!({ "error": message.to_string() })))
}

/// `/<app>/wallet/...` on an app's own origin: availability, creating a pay
/// request for one of this app's own pricing entries, and polling it.
#[allow(clippy::too_many_arguments)]
async fn handle_app_wallet_request(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    info: &ProviderInfo,
    local: Option<&LocalRequest>,
    headers: &RequestHeaders,
    method: &str,
    route_namespace: &str,
    document_path: &str,
) -> (&'static str, Vec<u8>) {
    let (Some(_), Some(local)) = (wallet_config(), local) else {
        return if document_path == "/wallet/available" {
            ("200 OK", json_body(serde_json::json!({ "available": false })))
        } else {
            json_error("404 Not Found", "this chassis has no wallet")
        };
    };
    let Some(label) = app_origin_labels(info).remove(route_namespace) else {
        return json_error("403 Forbidden", "only an app registered on this chassis can use its wallet");
    };
    let app_origin = app_origin_url(&label, &local.port);
    if local.kind != LocalOrigin::App(label.clone()) {
        return json_error(
            "403 Forbidden",
            format!("wallet requests for this app must come from its own origin, {app_origin}"),
        );
    }
    if method == "GET" && document_path == "/wallet/available" {
        return (
            "200 OK",
            json_body(serde_json::json!({
                "available": true,
                "wallet_origin": wallet_origin_url(&local.port),
                "networks": ["stellar-testnet"],
            })),
        );
    }
    if let Some(id) = document_path.strip_prefix("/wallet/requests/") {
        if method != "GET" {
            return json_error("405 Method Not Allowed", "GET only");
        }
        return match wallet_requests().get(id) {
            Some(request) if request.namespace == route_namespace => {
                let mut value = serde_json::to_value(&request.state).unwrap_or_default();
                value["request_id"] = id.into();
                ("200 OK", json_body(value))
            }
            _ => json_error("404 Not Found", "no such pay request (they expire after 15 minutes)"),
        };
    }
    if let Some(item_id) = document_path.strip_prefix("/wallet/pay/") {
        if method != "POST" {
            return json_error("405 Method Not Allowed", "POST only");
        }
        // The browser sets Origin and page script can't forge it: this is
        // what stops one app from spending in another app's name.
        if headers.origin.as_deref() != Some(app_origin.as_str()) {
            return json_error("403 Forbidden", format!("pay requests must come from {app_origin}"));
        }
        let item_id = match percent_decode_form(item_id) {
            Ok(item_id) if !item_id.is_empty() => item_id,
            _ => return json_error("400 Bad Request", "missing item id"),
        };
        let pricing = match read_pricing_entry(store, endpoint, provider_ids, docs, route_namespace, &item_id).await {
            Ok(pricing) => pricing,
            Err(error) => return json_error("400 Bad Request", format!("{error:#}")),
        };
        let Some(destination) = pricing.destination.stellar.clone() else {
            return json_error(
                "400 Bad Request",
                format!("pricing/{item_id} has no Stellar destination, and the chassis wallet only pays on Stellar"),
            );
        };
        if wallet::decode_stellar_account_id(&destination).is_err() {
            return json_error("400 Bad Request", format!("pricing/{item_id}'s Stellar destination is not a valid account"));
        }
        let id = match wallet::generate_entropy() {
            Ok(bytes) => hex::encode(&bytes[..16]),
            Err(error) => return json_error("500 Internal Server Error", format!("{error:#}")),
        };
        let app_name = info
            .doc_namespace
            .get(route_namespace)
            .map(|doc| doc.name.clone())
            .unwrap_or_else(|| label.clone());
        wallet_requests().insert(
            id.clone(),
            WalletPayRequest {
                namespace: route_namespace.to_string(),
                app_name,
                app_origin: app_origin.clone(),
                item_id,
                description: pricing.description.clone(),
                amount_usd: pricing.amount_usd,
                destination,
                created: Instant::now(),
                state: WalletRequestState::Pending,
                create_app: false,
                create_app_session: None,
            },
        );
        return (
            "200 OK",
            json_body(serde_json::json!({
                "request_id": id,
                "approve_url": format!("{}/approve/{id}", wallet_origin_url(&local.port)),
                "status_path": format!("wallet/requests/{id}"),
            })),
        );
    }
    json_error("404 Not Found", "no such wallet route")
}

struct WalletOriginResponse {
    status: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl WalletOriginResponse {
    fn json(status: &'static str, value: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: json_body(value),
        }
    }
    fn error(status: &'static str, message: impl std::fmt::Display) -> Self {
        Self::json(status, serde_json::json!({ "error": message.to_string() }))
    }
}

/// Everything on http://wallet.localhost:<port>/: the wallet page, the
/// approval page, and their API. Every API call is a POST that must carry
/// this exact origin, so neither another site nor an app can drive it.
async fn handle_wallet_origin_request(
    endpoint: &Endpoint,
    local: &LocalRequest,
    headers: &RequestHeaders,
    method: &str,
    path: &str,
    body: &[u8],
) -> WalletOriginResponse {
    let Some(config) = wallet_config() else {
        return WalletOriginResponse::error("404 Not Found", "this chassis has no wallet");
    };
    if method == "GET" || method == "HEAD" {
        return if path == "/" || path.starts_with("/approve/") {
            WalletOriginResponse {
                status: "200 OK",
                content_type: "text/html; charset=utf-8",
                body: WALLET_PAGE.as_bytes().to_vec(),
            }
        } else {
            WalletOriginResponse::error("404 Not Found", "not found")
        };
    }
    if method != "POST" {
        return WalletOriginResponse::error("405 Method Not Allowed", "not allowed");
    }
    if headers.origin.as_deref() != Some(wallet_origin_url(&local.port).as_str()) {
        return WalletOriginResponse::error("403 Forbidden", "wallet requests must come from the wallet page itself");
    }
    let Some(route) = path.strip_prefix("/api/") else {
        return WalletOriginResponse::error("404 Not Found", "not found");
    };
    let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    match wallet_api(endpoint, config, route, &request).await {
        Ok(value) => WalletOriginResponse::json("200 OK", value),
        Err(error) => {
            eprintln!("chassis wallet API {route} failed: {error:#}");
            WalletOriginResponse::error("400 Bad Request", format!("{error:#}"))
        }
    }
}

async fn wallet_api(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    route: &str,
    request: &serde_json::Value,
) -> Result<serde_json::Value> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("building HTTP client")?;
    match route {
        "status" => {
            if !wallet_exists(config) {
                return Ok(serde_json::json!({ "exists": false, "network": "stellar-testnet" }));
            }
            let account_id = wallet_account_id(&load_wallet_seed(config).await?);
            let account = stellar_account_settled(&http, &account_id, WALLET_STATUS_SETTLE).await;
            let ledger = account.as_ref().ok().and_then(Option::as_ref);
            // Unknown, not unfunded: the page must not offer Friendbot for
            // a wallet it just couldn't look up.
            let horizon_error = account.as_ref().err().map(|error| format!("{error:#}"));
            let connected: Vec<serde_json::Value> = load_connected_apps(config)
                .into_iter()
                .map(|(namespace, app)| {
                    serde_json::json!({ "namespace": namespace, "name": app.name, "origin": app.origin, "connected_at": app.connected_at })
                })
                .collect();
            Ok(serde_json::json!({
                "exists": true,
                "network": "stellar-testnet",
                "account_id": account_id,
                "funded": if horizon_error.is_some() { serde_json::Value::Null } else { ledger.is_some().into() },
                "horizon_error": horizon_error,
                "xlm_balance": ledger.and_then(xlm_balance),
                "usdc_balance": ledger.and_then(usdc_balance),
                "usdc_issuer": STELLAR_TESTNET.usdc_issuer,
                "usdc_faucet": USDC_FAUCET_URL,
                "usdc_topup": WALLET_TOPUP_USDC,
                "connected_apps": connected,
            }))
        }
        "create" | "restore" => {
            let passphrase = request.get("passphrase").and_then(|v| v.as_str()).unwrap_or_default();
            let (phrase, seed) = {
                let _guard = wallet_lock().lock().await;
                if wallet_exists(config) {
                    anyhow::bail!("this chassis already has a wallet");
                }
                let phrase = if route == "create" {
                    wallet::new_phrase()?
                } else {
                    request.get("phrase").and_then(|v| v.as_str()).unwrap_or_default().to_string()
                };
                let seed = wallet::seed_from_phrase(&phrase, passphrase)?;
                store_new_wallet(config, seed).await?;
                (phrase, seed)
            };
            let mut response = serde_json::json!({ "account_id": wallet_account_id(&seed) });
            prepare_wallet_account(&http, &seed, &mut response).await;
            if route == "create" {
                // The only time the words ever leave chassis: only the seed
                // is stored, and it can't be turned back into them.
                response["phrase"] = phrase.into();
            }
            Ok(response)
        }
        "fund" => {
            let seed = load_wallet_seed(config).await?;
            let mut response = serde_json::json!({});
            prepare_wallet_account(&http, &seed, &mut response).await;
            if let Some(error) = response.get("fund_error").or_else(|| response.get("trust_error")) {
                anyhow::bail!("{}", error.as_str().unwrap_or_default());
            }
            Ok(response)
        }
        "topup" => {
            let seed = load_wallet_seed(config).await?;
            let mut response = serde_json::json!({});
            prepare_wallet_account(&http, &seed, &mut response).await;
            if let Some(error) = response.get("fund_error").or_else(|| response.get("trust_error")) {
                anyhow::bail!("{}", error.as_str().unwrap_or_default());
            }
            let hash = top_up_usdc(&http, &seed, WALLET_TOPUP_USDC).await?;
            Ok(serde_json::json!({ "usdc_added": WALLET_TOPUP_USDC, "hash": hash }))
        }
        "disconnect" => {
            let namespace = request.get("namespace").and_then(|v| v.as_str()).unwrap_or_default();
            let _guard = wallet_lock().lock().await;
            let mut apps = load_connected_apps(config);
            apps.remove(namespace);
            save_connected_apps(config, &apps)?;
            Ok(serde_json::json!({ "disconnected": namespace }))
        }
        _ => {
            let Some(rest) = route.strip_prefix("request/") else {
                anyhow::bail!("no such wallet API route");
            };
            let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
            let request_snapshot = wallet_requests()
                .get(id)
                .cloned()
                .context("no such pay request (they expire after 15 minutes)")?;
            // /create-app is chassis's own page, not an app, so it needs no
            // standing permission - only the per-payment approval.
            let connected = request_snapshot.create_app
                || load_connected_apps(config).contains_key(&request_snapshot.namespace);
            match action {
                "" => {
                    let account = match load_wallet_seed(config).await {
                        Ok(seed) => stellar_account(&http, &wallet_account_id(&seed)).await.ok().flatten(),
                        Err(_) => None,
                    };
                    let pays_with_usdc = account.as_ref().is_some_and(|a| usdc_covers(a, request_snapshot.amount_usd));
                    let mut value = serde_json::to_value(&request_snapshot.state)?;
                    value["request_id"] = id.into();
                    value["app_name"] = request_snapshot.app_name.clone().into();
                    value["app_origin"] = request_snapshot.app_origin.clone().into();
                    value["item_id"] = request_snapshot.item_id.clone().into();
                    value["description"] = request_snapshot.description.clone().into();
                    value["amount_usd"] = request_snapshot.amount_usd.into();
                    value["asset"] = "USDC".into();
                    value["destination"] = request_snapshot.destination.clone().into();
                    value["connected"] = connected.into();
                    value["wallet_exists"] = wallet_exists(config).into();
                    value["usdc_balance"] = account.as_ref().and_then(usdc_balance).into();
                    value["pays_with"] = if pays_with_usdc { "USDC" } else { "XLM" }.into();
                    if !pays_with_usdc {
                        match quote_xlm_for_usdc(&http, request_snapshot.amount_usd).await {
                            Ok(xlm) => {
                                value["quote_xlm"] = xlm.into();
                                value["max_xlm"] = (xlm * WALLET_SLIPPAGE).into();
                            }
                            Err(error) => value["quote_error"] = format!("{error:#}").into(),
                        }
                    }
                    Ok(value)
                }
                "reject" => {
                    let mut requests = wallet_requests();
                    if let Some(request) = requests.get_mut(id) {
                        if matches!(request.state, WalletRequestState::Pending) {
                            request.state = WalletRequestState::Rejected;
                        }
                    }
                    Ok(serde_json::json!({ "status": "rejected" }))
                }
                "approve" => {
                    if !wallet_exists(config) {
                        anyhow::bail!("create or restore a wallet first");
                    }
                    if !connected {
                        if request.get("connect").and_then(|v| v.as_bool()) != Some(true) {
                            anyhow::bail!("{} isn't allowed to request payments yet", request_snapshot.app_name);
                        }
                        let _guard = wallet_lock().lock().await;
                        let mut apps = load_connected_apps(config);
                        apps.insert(
                            request_snapshot.namespace.clone(),
                            ConnectedApp {
                                name: request_snapshot.app_name.clone(),
                                origin: request_snapshot.app_origin.clone(),
                                connected_at: SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_secs(),
                            },
                        );
                        save_connected_apps(config, &apps)?;
                    }
                    {
                        let mut requests = wallet_requests();
                        let pending = requests.get_mut(id).context("pay request expired")?;
                        if !matches!(pending.state, WalletRequestState::Pending) {
                            anyhow::bail!("this pay request was already handled");
                        }
                        pending.state = WalletRequestState::Processing;
                    }
                    let endpoint = endpoint.clone();
                    let id = id.to_string();
                    tokio::spawn(async move {
                        let state = match pay_from_wallet(&endpoint, config, &request_snapshot).await {
                            Ok(receipt) => WalletRequestState::Paid { receipt },
                            Err(error) => {
                                eprintln!("chassis wallet payment {id} failed: {error:#}");
                                WalletRequestState::Failed {
                                    error: format!("{error:#}"),
                                }
                            }
                        };
                        set_wallet_request_state(&id, state);
                    });
                    Ok(serde_json::json!({ "status": "processing" }))
                }
                _ => anyhow::bail!("no such pay request action"),
            }
        }
    }
}

/// The wallet account as Horizon reports it. `Ok(None)`: it doesn't exist
/// on the ledger yet (unfunded).
async fn stellar_account(http: &reqwest::Client, account_id: &str) -> Result<Option<serde_json::Value>> {
    let mut attempt = 1;
    loop {
        match stellar_account_once(http, account_id).await {
            Err(error) if attempt < HORIZON_ATTEMPTS => {
                eprintln!("Horizon account {account_id}, attempt {attempt} failed, retrying: {error:#}");
                attempt += 1;
                tokio::time::sleep(HORIZON_RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

/// Like `stellar_account`, but keeps asking for up to `settle` before
/// believing a 404, for an account that should already exist.
async fn stellar_account_settled(
    http: &reqwest::Client,
    account_id: &str,
    settle: Duration,
) -> Result<Option<serde_json::Value>> {
    let deadline = tokio::time::Instant::now() + settle;
    loop {
        match stellar_account(http, account_id).await? {
            None if tokio::time::Instant::now() < deadline => tokio::time::sleep(HORIZON_RETRY_DELAY).await,
            account => return Ok(account),
        }
    }
}

async fn stellar_account_once(http: &reqwest::Client, account_id: &str) -> Result<Option<serde_json::Value>> {
    let response = http
        .get(format!("{}/accounts/{account_id}", STELLAR_TESTNET.horizon_base))
        .send()
        .await
        .context("loading the wallet account from Horizon")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let account = response
        .error_for_status()
        .context("Horizon account request failed")?
        .json()
        .await
        .context("parsing Horizon account")?;
    Ok(Some(account))
}

fn xlm_balance(account: &serde_json::Value) -> Option<String> {
    account["balances"]
        .as_array()?
        .iter()
        .find(|b| b["asset_type"] == "native")?["balance"]
        .as_str()
        .map(str::to_string)
}

/// `None`: the account has no trustline to Circle's testnet USDC, so it
/// can't hold any.
fn usdc_balance(account: &serde_json::Value) -> Option<String> {
    account["balances"]
        .as_array()?
        .iter()
        .find(|b| b["asset_code"] == "USDC" && b["asset_issuer"] == STELLAR_TESTNET.usdc_issuer)?["balance"]
        .as_str()
        .map(str::to_string)
}

fn wallet_usdc_asset() -> wallet::StellarAsset {
    wallet::StellarAsset::Credit4 {
        code: "USDC".to_string(),
        issuer: STELLAR_TESTNET.usdc_issuer.to_string(),
    }
}

/// Testnet only: Friendbot creates and funds a brand-new account with
/// 10,000 XLM. A no-op for an account that already exists.
async fn fund_wallet_if_new(http: &reqwest::Client, account_id: &str) -> Result<()> {
    if stellar_account(http, account_id).await?.is_some() {
        return Ok(());
    }
    call_friendbot(http, account_id).await?;
    stellar_account_settled(http, account_id, WALLET_ACCOUNT_SETTLE)
        .await?
        .with_context(|| format!("Friendbot funded {account_id}, but Horizon doesn't show it yet - try again shortly"))?;
    Ok(())
}

/// Testnet only: 10,000 XLM from Friendbot - creating the account if it
/// doesn't exist yet, or as a plain payment if it does.
async fn call_friendbot(http: &reqwest::Client, account_id: &str) -> Result<()> {
    let response = http
        .get(format!("{FRIENDBOT_URL}{account_id}"))
        .timeout(FRIENDBOT_TIMEOUT)
        .send()
        .await
        .context("calling Friendbot")?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("Friendbot funding failed ({status}): {body}");
    }
    Ok(())
}

/// The wallet's key and its live ledger account, ready to sign one
/// transaction against the account's current sequence number.
struct WalletAccount {
    secret: [u8; 32],
    public: [u8; 32],
    account_id: String,
    ledger: serde_json::Value,
}

impl WalletAccount {
    async fn load(http: &reqwest::Client, seed: &wallet::Seed) -> Result<Self> {
        let secret = wallet::stellar_secret(seed, 0);
        let public = wallet::stellar_public(&secret);
        let account_id = wallet::stellar_account_id(&public);
        let ledger = stellar_account_settled(http, &account_id, WALLET_ACCOUNT_SETTLE)
            .await?
            .with_context(|| format!("the wallet account {account_id} isn't funded yet"))?;
        Ok(Self { secret, public, account_id, ledger })
    }

    fn sign(&self, operation: wallet::StellarOperation) -> Result<String> {
        let sequence: i64 = self.ledger["sequence"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .context("Horizon account has no sequence number")?;
        let max_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + WALLET_TX_VALID_SECS;
        wallet::StellarTransaction {
            source_public: self.public,
            fee_stroops: WALLET_MAX_FEE_STROOPS,
            sequence: sequence + 1,
            max_time,
            memo_text: None,
            operation,
        }
        .sign_to_envelope_base64(&self.secret, wallet::STELLAR_TESTNET_PASSPHRASE)
    }
}

/// Adds the trustline that lets the wallet hold Circle's testnet USDC (and
/// so receive it from Circle's faucet). True if it was just added, false if
/// the account already had it.
async fn ensure_usdc_trustline(http: &reqwest::Client, seed: &wallet::Seed) -> Result<bool> {
    let _guard = wallet_lock().lock().await;
    let account = WalletAccount::load(http, seed).await?;
    if usdc_balance(&account.ledger).is_some() {
        return Ok(false);
    }
    let xdr = account.sign(wallet::StellarOperation::ChangeTrust {
        asset: wallet_usdc_asset(),
        limit_stroops: i64::MAX,
    })?;
    let hash = submit_stellar_transaction(http, &xdr).await?;
    println!("chassis wallet {} now trusts USDC ({}): {hash}", account.account_id, STELLAR_TESTNET.usdc_issuer);
    Ok(true)
}

/// Funds a new account and adds its USDC trustline, reporting either
/// step's failure in `response` rather than failing the whole call - the
/// wallet itself already exists by then, and both steps can be retried
/// from the wallet page.
async fn prepare_wallet_account(http: &reqwest::Client, seed: &wallet::Seed, response: &mut serde_json::Value) {
    let account_id = wallet_account_id(seed);
    if let Err(error) = fund_wallet_if_new(http, &account_id).await {
        eprintln!("chassis wallet {account_id} funding failed: {error:#}");
        response["funded"] = false.into();
        response["fund_error"] = format!("{error:#}").into();
        return;
    }
    response["funded"] = true.into();
    match ensure_usdc_trustline(http, seed).await {
        Ok(_) => response["usdc_trusted"] = true.into(),
        Err(error) => {
            eprintln!("chassis wallet {account_id} USDC trustline failed: {error:#}");
            response["usdc_trusted"] = false.into();
            response["trust_error"] = format!("{error:#}").into();
        }
    }
}

/// Testnet only, in place of Circle's captcha-gated faucet: the wallet
/// swaps its own XLM for exactly `amount_usd` USDC on the exchange (a path
/// payment to itself), asking Friendbot for more XLM first if it's running
/// low.
async fn top_up_usdc(http: &reqwest::Client, seed: &wallet::Seed, amount_usd: f64) -> Result<String> {
    let _guard = wallet_lock().lock().await;
    let quote = quote_xlm_for_usdc(http, amount_usd).await?;
    let send_max = quote * WALLET_SLIPPAGE;
    let mut account = WalletAccount::load(http, seed).await?;
    let xlm = xlm_balance(&account.ledger).and_then(|b| b.parse::<f64>().ok()).unwrap_or(0.0);
    if xlm < send_max + WALLET_XLM_RESERVE_MARGIN {
        call_friendbot(http, &account.account_id).await?;
        account = WalletAccount::load(http, seed).await?;
    }
    let xdr = account.sign(wallet::StellarOperation::PathPaymentStrictReceive {
        send_asset: wallet::StellarAsset::Native,
        send_max_stroops: wallet::to_stroops(send_max)?,
        destination: account.account_id.clone(),
        dest_asset: wallet_usdc_asset(),
        dest_amount_stroops: wallet::to_stroops(amount_usd)?,
    })?;
    let hash = submit_stellar_transaction(http, &xdr).await?;
    println!("chassis wallet {} swapped XLM for {amount_usd} test USDC: {hash}", account.account_id);
    Ok(hash)
}

/// What `amount_usd` USDC costs in XLM right now, over a direct XLM->USDC
/// market (the only route the wallet's transaction uses).
async fn quote_xlm_for_usdc(http: &reqwest::Client, amount_usd: f64) -> Result<f64> {
    let amount = format!("{:.7}", wallet::to_stroops(amount_usd)? as f64 / 10_000_000.0);
    let paths: serde_json::Value = http
        .get(format!("{}/paths/strict-receive", STELLAR_TESTNET.horizon_base))
        .query(&[
            ("source_assets", "native"),
            ("destination_asset_type", "credit_alphanum4"),
            ("destination_asset_code", "USDC"),
            ("destination_asset_issuer", STELLAR_TESTNET.usdc_issuer),
            ("destination_amount", amount.as_str()),
        ])
        .send()
        .await
        .context("asking Horizon for an XLM->USDC quote")?
        .error_for_status()
        .context("Horizon quote request failed")?
        .json()
        .await
        .context("parsing Horizon quote")?;
    paths["_embedded"]["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|record| record["source_asset_type"] == "native")
        .filter(|record| record["path"].as_array().is_some_and(|path| path.is_empty()))
        .filter_map(|record| record["source_amount"].as_str()?.parse::<f64>().ok())
        .reduce(f64::min)
        .context("there is no direct XLM->USDC market on Stellar testnet for this amount right now")
}

/// Whether the wallet's own USDC covers `amount_usd`; if not, it pays in XLM
/// converted on the exchange instead.
fn usdc_covers(account: &serde_json::Value, amount_usd: f64) -> bool {
    usdc_balance(account)
        .and_then(|balance| balance.parse::<f64>().ok())
        .is_some_and(|balance| balance >= amount_usd)
}

/// Builds, signs and submits one payment of exactly the priced USDC - from
/// the wallet's own USDC when it has enough, otherwise a path payment from
/// XLM - then verifies and redeems it through the same code an external
/// wallet's payment goes through.
async fn pay_from_wallet(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    request: &WalletPayRequest,
) -> Result<serde_json::Value> {
    let _guard = wallet_lock().lock().await;
    let seed = load_wallet_seed(config).await?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("building HTTP client")?;
    let account = WalletAccount::load(&http, &seed).await?;
    let amount_stroops = wallet::to_stroops(request.amount_usd)?;
    let operation = if usdc_covers(&account.ledger, request.amount_usd) {
        wallet::StellarOperation::Payment {
            destination: request.destination.clone(),
            asset: wallet_usdc_asset(),
            amount_stroops,
        }
    } else {
        let quote = quote_xlm_for_usdc(&http, request.amount_usd).await?;
        wallet::StellarOperation::PathPaymentStrictReceive {
            send_asset: wallet::StellarAsset::Native,
            send_max_stroops: wallet::to_stroops(quote * WALLET_SLIPPAGE)?,
            destination: request.destination.clone(),
            dest_asset: wallet_usdc_asset(),
            dest_amount_stroops: amount_stroops,
        }
    };
    let xdr = account.sign(operation)?;
    let hash = verify_stellar_payment(
        &request.destination,
        "USDC",
        STELLAR_TESTNET.usdc_issuer,
        request.amount_usd,
        &xdr,
    )
    .await?;
    println!(
        "chassis wallet paid {} USDC to {} for {} ({}): {hash}",
        request.amount_usd, request.destination, request.app_name, request.item_id
    );
    serde_json::to_value(stellar_payment_receipt(endpoint, &request.destination, request.amount_usd, hash)?)
        .context("encoding receipt")
}

/// http://wallet.localhost:<port>/ (the wallet itself) and /approve/<id>
/// (one app's pay request, opened as a popup by payment-widget.js). Every
/// app-supplied string is rendered with textContent, never as HTML.
const WALLET_PAGE: &str = r##"<!doctype html>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Chassis wallet</title>
<style>
  :root { color-scheme: light dark; --muted: #666; --line: #ccc; --ok: #1a7f37; --bad: #b42318; }
  @media (prefers-color-scheme: dark) { :root { --muted: #aaa; --line: #444; --ok: #4ac26b; --bad: #ff7b72; } }
  body { font-family: system-ui, sans-serif; max-width: 540px; margin: 2rem auto; padding: 0 1rem; line-height: 1.45; }
  h1 { font-size: 1.3rem; margin: 0 0 0.25rem; }
  .net { color: var(--muted); font-size: 0.85rem; margin: 0 0 1.5rem; }
  .card { border: 1px solid var(--line); border-radius: 8px; padding: 1rem; margin: 0 0 1rem; }
  .muted { color: var(--muted); font-size: 0.9rem; }
  code, .mono { font-family: ui-monospace, monospace; font-size: 0.85rem; word-break: break-all; }
  .mono.address { word-break: normal; white-space: nowrap; overflow-x: auto; }
  .amount { font-size: 1.6rem; font-weight: 600; margin: 0.25rem 0; }
  .phrase { display: grid; grid-template-columns: repeat(3, 1fr); gap: 0.25rem 0.75rem; font-family: ui-monospace, monospace; font-size: 0.9rem; margin: 0.75rem 0; }
  button { padding: 8px 16px; font: inherit; margin: 0.25rem 0.5rem 0.25rem 0; cursor: pointer; }
  button.primary { font-weight: 600; }
  textarea { width: 100%; box-sizing: border-box; font-family: ui-monospace, monospace; }
  input[type=password] { width: 100%; box-sizing: border-box; padding: 6px; font: inherit; }
  label { display: block; margin: 0.75rem 0; }
  ul { padding-left: 1.2rem; }
  .ok { color: var(--ok); } .bad { color: var(--bad); overflow-wrap: anywhere; }
  [hidden] { display: none !important; }
</style>
<h1>Chassis wallet</h1>
<p class="net">Stellar testnet - test money only. Keys stay inside this chassis.</p>
<div id="main"><p class="muted">Loading...</p></div>
<script>
'use strict';
const main = document.getElementById('main');
const approveId = (location.pathname.match(/^\/approve\/([0-9a-f]+)$/) || [])[1];
let decided = false;

async function api(route, body) {
  const response = await fetch('/api/' + route, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body || {}),
  });
  const json = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(json.error || response.statusText);
  return json;
}

function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs || {})) {
    if (key === 'class') node.className = value;
    else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value);
  }
  for (const child of children) node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  return node;
}

function show(...nodes) { main.replaceChildren(...nodes); }
function fail(where, error) { where.replaceChildren(el('span', { class: 'bad' }, error.message || String(error))); }

function phraseCard(phrase, withPassphrase, onDone) {
  const words = phrase.split(' ');
  return el('div', { class: 'card' },
    el('p', {}, el('strong', {}, 'Write down these 24 words, in order. This is the only time they will be shown.')),
    el('p', { class: 'muted' }, 'Chassis does not keep them, so it can never show them again. They' +
      (withPassphrase ? ', together with your passphrase,' : '') +
      ' are the only way to recover this wallet, and anyone who has them can spend from it. Freighter and other Stellar wallets accept the same words' +
      (withPassphrase ? ' and passphrase' : '') + ', so you can move to one any time.'),
    el('div', { class: 'phrase' }, ...words.map((w, i) => el('span', {}, (i + 1) + '. ' + w))),
    el('button', { class: 'primary', onclick: onDone }, "I've written them down"));
}

function passphraseField() {
  const input = el('input', { type: 'password', autocomplete: 'off', placeholder: 'BIP-39 passphrase (optional)' });
  const label = el('label', {}, input, el('br'),
    el('span', { class: 'muted' }, 'Leave empty unless you want one. It is used exactly as typed, and a different passphrase opens a different, empty wallet. Chassis does not store it, so write it down too.'));
  return { input, label };
}

function setupCard(onReady) {
  const status = el('p', { class: 'muted' });
  const createPass = passphraseField();
  const restoreBox = el('textarea', { rows: '3', placeholder: '24 recovery words' });
  const restorePass = passphraseField();
  const restoreArea = el('div', { hidden: '' }, restoreBox, restorePass.label,
    el('button', { onclick: async () => {
      status.textContent = 'Restoring...';
      try { const r = await api('restore', { phrase: restoreBox.value, passphrase: restorePass.input.value }); onReady(r); }
      catch (e) { fail(status, e); }
    } }, 'Restore'));
  return el('div', { class: 'card' },
    el('p', {}, 'This chassis has no wallet yet.'),
    createPass.label,
    el('button', { class: 'primary', onclick: async () => {
      status.textContent = 'Creating your wallet, getting test XLM and adding USDC...';
      try {
        const r = await api('create', { passphrase: createPass.input.value });
        const card = phraseCard(r.phrase, createPass.input.value !== '', () => onReady(r));
        const setupError = r.fund_error || r.trust_error;
        if (setupError) card.prepend(el('p', { class: 'bad' }, 'Your wallet was created, but setting it up did not finish: ' +
          setupError + '. Write down the words first; the wallet page can finish setup afterwards.'));
        show(card);
      } catch (e) { fail(status, e); }
    } }, 'Create wallet'),
    el('button', { onclick: () => { restoreArea.hidden = false; } }, 'Restore from recovery words'),
    restoreArea, status);
}

async function walletHome() {
  let s;
  try { s = await api('status'); } catch (e) { return fail(main, e); }
  if (!s.exists) return show(setupCard(walletHome));
  const status = el('p', { class: 'muted' });
  const trusted = s.usdc_balance !== null && s.usdc_balance !== undefined;
  const balance = s.horizon_error
    ? el('span', {}, el('span', { class: 'bad' }, 'Could not reach Stellar testnet: ' + s.horizon_error + ' '),
        el('button', { onclick: walletHome }, 'Retry'))
    : !s.funded ? 'not funded yet'
    : s.xlm_balance + ' XLM' + (trusted ? ', ' + s.usdc_balance + ' USDC' : '');
  const copy = el('button', { onclick: async () => {
    try { await navigator.clipboard.writeText(s.account_id); copy.textContent = 'Copied'; }
    catch (e) { fail(status, e); }
  } }, 'Copy address');
  const topup = el('button', { onclick: async () => {
    topup.disabled = true;
    status.textContent = 'Getting ' + s.usdc_topup + ' test USDC...';
    try { await api('topup'); walletHome(); } catch (e) { topup.disabled = false; fail(status, e); }
  } }, 'Get ' + s.usdc_topup + ' test USDC');
  const usdc = !s.funded ? ''
    : trusted ? el('p', {}, topup)
    : el('p', { class: 'muted' }, 'This wallet can\'t hold USDC yet. ',
        el('button', { onclick: async () => {
          status.textContent = 'Adding the USDC trustline...';
          try { await api('fund'); walletHome(); } catch (e) { fail(status, e); }
        } }, 'Add USDC'));
  const apps = s.connected_apps.length
    ? el('ul', {}, ...s.connected_apps.map((app) => el('li', {},
        app.name + ' ', el('span', { class: 'muted' }, app.origin), ' ',
        el('button', { onclick: async () => { await api('disconnect', { namespace: app.namespace }); walletHome(); } }, 'Disconnect'))))
    : el('p', { class: 'muted' }, 'No apps can request payments yet. An app asks the first time it needs to.');
  show(
    el('div', { class: 'card' },
      el('p', { class: 'muted' }, 'Address'), el('p', { class: 'mono address' }, s.account_id), copy,
      el('p', { class: 'muted' }, 'Balance'), el('p', {}, balance),
      usdc,
      s.funded || s.horizon_error ? '' : el('button', { onclick: async () => {
        status.textContent = 'Asking Friendbot for test XLM...';
        try { await api('fund'); walletHome(); } catch (e) { fail(status, e); }
      } }, 'Get test XLM'),
      status),
    el('div', { class: 'card' }, el('p', {}, el('strong', {}, 'Apps allowed to request payments')), apps));
}

async function approvePage() {
  let r;
  try { r = await api('request/' + approveId); } catch (e) { decided = true; return fail(main, e); }
  if (r.status !== 'pending') return finished(r);
  if (!r.wallet_exists) return show(setupCard(approvePage));
  const status = el('p', { class: 'muted' });
  const connect = el('input', { type: 'checkbox' });
  const approve = el('button', { class: 'primary', onclick: async () => {
    if (!r.connected && !connect.checked) { status.textContent = 'Tick the box to allow ' + r.app_name + ' first.'; return; }
    decided = true;
    approve.disabled = reject.disabled = true;
    status.textContent = 'Paying...';
    try { await api('request/' + approveId + '/approve', { connect: connect.checked }); poll(); }
    catch (e) { decided = false; approve.disabled = reject.disabled = false; fail(status, e); }
  } }, 'Approve payment');
  const reject = el('button', { onclick: async () => {
    decided = true;
    await api('request/' + approveId + '/reject').catch(() => {});
    show(el('div', { class: 'card' }, el('p', {}, 'Payment rejected. You can close this window.')));
  } }, 'Reject');
  const cost = r.pays_with === 'USDC'
    ? 'Paid from your USDC (' + r.usdc_balance + ' USDC available).'
    : r.quote_xlm !== undefined
    ? 'Paid from your XLM: about ' + r.quote_xlm.toFixed(2) + ' XLM (at most ' + r.max_xlm.toFixed(2) + '), converted on the Stellar exchange.'
    : 'Could not get an XLM price right now: ' + r.quote_error;
  show(el('div', { class: 'card' },
    el('p', {}, el('strong', {}, r.app_name), ' ', el('span', { class: 'muted' }, r.app_origin)),
    el('p', { class: 'muted' }, 'is asking you to pay'),
    el('p', { class: 'amount' }, r.amount_usd + ' ' + r.asset),
    r.description ? el('p', {}, r.description) : '',
    el('p', { class: 'muted' }, 'For item ', el('code', {}, r.item_id), ', to'),
    el('p', { class: 'mono address' }, r.destination),
    el('p', { class: 'muted' }, cost),
    r.connected ? '' : el('label', {}, connect, ' Allow ', el('strong', {}, r.app_name), ' to request payments from this wallet. You will still approve each one.'),
    approve, reject, status));
}

async function poll() {
  for (;;) {
    let r;
    try { r = await api('request/' + approveId); } catch (e) { return fail(main, e); }
    if (r.status !== 'processing' && r.status !== 'pending') return finished(r);
    await new Promise((resolve) => setTimeout(resolve, 1500));
  }
}

function finished(r) {
  decided = true;
  if (r.status === 'paid') {
    show(el('div', { class: 'card' }, el('p', { class: 'ok' }, el('strong', {}, 'Paid.')),
      el('p', { class: 'muted' }, 'Transaction'), el('p', { class: 'mono' }, r.receipt.tx_hash),
      el('p', { class: 'muted' }, 'You can close this window.')));
    setTimeout(() => window.close(), 2500);
  } else if (r.status === 'failed') {
    show(el('div', { class: 'card' }, el('p', { class: 'bad' }, 'Payment failed: ' + r.error)));
  } else {
    show(el('div', { class: 'card' }, el('p', {}, 'This request was ' + r.status + '.')));
  }
}

// Closing the popup without deciding counts as a rejection, so the app
// isn't left waiting out the request's 15-minute expiry.
addEventListener('pagehide', () => {
  if (approveId && !decided) {
    navigator.sendBeacon('/api/request/' + approveId + '/reject', new Blob(['{}'], { type: 'application/json' }));
  }
});

approveId ? approvePage() : walletHome();
</script>
"##;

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
    let mut headers = RequestHeaders::default();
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
        let Some((name, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.parse().unwrap_or(0),
            "host" => headers.host = Some(value.to_ascii_lowercase()),
            "origin" => headers.origin = Some(value.to_ascii_lowercase()),
            "sec-fetch-dest" => headers.sec_fetch_dest = Some(value.to_ascii_lowercase()),
            "accept" => headers.accept = Some(value.to_ascii_lowercase()),
            "forwarded" | "x-forwarded-for" | "x-forwarded-host" | "x-forwarded-proto" => {
                headers.forwarded = true
            }
            _ => {}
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

    let local = local_request(&headers);
    if let Some(local) = &local {
        if local.kind == LocalOrigin::Wallet {
            let response =
                handle_wallet_origin_request(&endpoint, local, &headers, &method, &path, &body).await;
            return write_async_http_response_with_headers(
                &mut stream,
                response.status,
                response.content_type,
                WALLET_ORIGIN_SECURITY_HEADERS,
                &response.body,
            )
            .await;
        }
        if method == "POST" {
            if let Some(refusal) = local_post_refusal(local, &headers, &path) {
                return write_async_http_response(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    format!("{refusal}\n").as_bytes(),
                )
                .await;
            }
        }
        if is_navigation(&method, &headers) {
            let info = provider_snapshot(&provider);
            if let Some(location) = app_origin_redirect(&info, local, &path, &raw_target) {
                return write_async_http_redirect(&mut stream, &location).await;
            }
        }
    }
    // Which app's own origin this is, if any. The fixed routes below still
    // win on an app origin (/stats.json, /payment/networks, chat's
    // topic-minting POST /doc, ...) - except `/`, which is the app itself.
    let app_namespace = local
        .as_ref()
        .and_then(|local| app_origin_namespace(&provider_snapshot(&provider), local));

    if (method == "GET" || method == "HEAD") && path == "/stats.json" {
        let body =
            serde_json::to_vec_pretty(&stats_snapshot()).context("encoding host stats snapshot")?;
        return write_async_http_response(&mut stream, "200 OK", "application/json", &body).await;
    }

    // Lets a caller (install-sidecar.sh, chiefly) discover which root
    // document THIS sidecar actually joined, over HTTP, instead of reaching
    // onto its filesystem for `.iroh-root-namespace` - the only way to make
    // "fetch a root ticket from some other sidecar" genuinely host-
    // independent rather than assuming a shared local disk.
    if (method == "GET" || method == "HEAD") && path == "/root-namespace" {
        let body = serde_json::to_vec(&serde_json::json!({
            "namespace": root_namespace.map(|ns| ns.to_string()),
        }))
        .context("encoding root namespace response")?;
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

    // The from-scratch app creation flow (as opposed to importing an
    // existing app's ticket, which the landing page's "import app" button
    // already handles) - see the design plan for the full Tenki sandbox
    // architecture this drives.
    if (method == "GET" || method == "HEAD") && path == "/create-app" {
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            CREATE_APP_PAGE.as_bytes(),
        )
        .await;
    }

    // Resource-server half of the Tenki-proxy design (see
    // [[project_ios_chassis_architecture]]): only ever does anything useful
    // on whichever sidecar holds the real Tenki key and a configured
    // whitelist file - everywhere else this 400s the same way create-app
    // itself does when unconfigured, no special-casing by hostname needed.
    if method == "POST" && path.starts_with("/tenki-proxy/") {
        let tenki_method = path.strip_prefix("/tenki-proxy/").unwrap_or("");
        let response = handle_tenki_proxy_request(&endpoint, tenki_method, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }

    // Only offered on the bare loopback origin: the wallet itself is never
    // reachable through a proxy or from another host.
    let create_app_wallet_origin = local.as_ref().filter(|local| {
        local.kind == LocalOrigin::Bare && wallet_config().is_some()
    });
    if let Some(rest) = path.strip_prefix("/create-app/pay/wallet") {
        let (status, body) = match create_app_wallet_origin {
            None => json_error("404 Not Found", "this chassis has no wallet"),
            Some(_) if method != "POST" => json_error("405 Method Not Allowed", "POST only"),
            Some(local) => handle_create_app_wallet(
                store.clone(),
                endpoint.clone(),
                docs.clone(),
                gossip.clone(),
                presence_peers.clone(),
                provider.clone(),
                local,
                &headers,
                rest,
            ),
        };
        return write_async_http_response(&mut stream, status, "application/json", &body).await;
    }

    if (method == "GET" || method == "HEAD") && path == "/create-app/payment-options" {
        return match handle_payment_options(create_app_wallet_origin.is_some()) {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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

    if method == "POST" && path == "/create-app/pay/stellar" {
        return match handle_stellar_payment(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            gossip.clone(),
            presence_peers.clone(),
            provider.clone(),
            &body,
        )
        .await
        {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }

    if method == "POST" && path == "/create-app/pay/evm" {
        return match handle_evm_payment(
            store.clone(),
            endpoint.clone(),
            docs.clone(),
            gossip.clone(),
            presence_peers.clone(),
            provider.clone(),
            &body,
        )
        .await
        {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }

    // Generic payment-acceptance component for the app creator (see the
    // "Generic payment-acceptance component" block above /create-app's
    // page) - available on every sidecar, unlike /create-app itself, since
    // any generated app anywhere can embed payment-widget.js and pay to its
    // own wallet. Bare top-level paths, not under any /documents/<ns>/ or
    // /<name>/ prefix, so a generated app's own pathPrefix()-relative fetch
    // reaches this regardless of which app is currently mounted.
    if (method == "GET" || method == "HEAD") && path == "/payment/networks" {
        return match handle_payment_networks() {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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

    if (method == "GET" || method == "HEAD") && path == "/create-app/whitelist-status" {
        return match handle_whitelist_status_request(&endpoint).await {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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

    if (method == "GET" || method == "HEAD") && path.starts_with("/create-app/") {
        if let Some(session_id) = path
            .strip_prefix("/create-app/")
            .and_then(|rest| rest.strip_suffix("/status"))
        {
            return match create_app_status_json(session_id) {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let body = format!("{:?}\n", error);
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
    }

    if method == "POST" && path.starts_with("/create-app/") {
        if let Some(session_id) = path
            .strip_prefix("/create-app/")
            .and_then(|rest| rest.strip_suffix("/stop"))
        {
            // navigator.sendBeacon (see CREATE_APP_PAGE, fired on the
            // browser tab's pagehide) has no way to see a response and no
            // need for one - stopping an already-finished session is not
            // an error, so this always just returns 200.
            println!("create-app session {session_id}: stop requested");
            request_create_app_stop(session_id);
            return write_async_http_response(&mut stream, "200 OK", "application/json", b"{}")
                .await;
        }
    }

    if (method == "GET" || method == "HEAD") && path == "/" && app_namespace.is_none() {
        let info = provider_snapshot(&provider);
        let body = landing_page(&info, &store, &docs, root_namespace).await;
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            body.as_bytes(),
        )
        .await;
    }

    if method == "POST" && path == "/doc" {
        if !check_doc_create_rate_limit() {
            return write_async_http_response(
                &mut stream,
                "429 Too Many Requests",
                "text/plain; charset=utf-8",
                b"too many document creation/import requests - try again shortly\n",
            )
            .await;
        }
        let response = handle_doc_request(
            &store,
            &endpoint,
            &docs,
            &gossip,
            &presence_peers,
            &provider,
            &query,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
        let response = handle_publish_app(
            &store,
            &endpoint,
            &docs,
            &gossip,
            &presence_peers,
            &provider,
            root_namespace,
            &body,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
        if let Some(raw_name) = path
            .strip_prefix("/apps/")
            .and_then(|rest| rest.strip_suffix("/delete"))
        {
            // Same percent-decode need as the named-route resolution above:
            // the JS client `encodeURIComponent`s the name into this URL,
            // and a create-app-assigned name can contain characters (a
            // space, an `&`) that make the raw path segment not
            // byte-for-byte equal to the plain `apps/<name>` key `/apps`
            // originally published under.
            let response = match percent_decode_form(raw_name) {
                Ok(name) => {
                    handle_delete_app(
                        &store,
                        &endpoint,
                        &docs,
                        &gossip,
                        &presence_peers,
                        &provider,
                        root_namespace,
                        &name,
                    )
                    .await
                }
                Err(error) => Err(error).context("decoding app name"),
            };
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
                    let body = format!("{:?}\n", error);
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
        if let Some(namespace) = path
            .strip_prefix("/imports/")
            .and_then(|rest| rest.strip_suffix("/delete"))
        {
            let response = handle_forget_import(&provider, namespace);
            return match response {
                Ok(body) => {
                    write_async_http_response(&mut stream, "200 OK", "application/json", &body)
                        .await
                }
                Err(error) => {
                    let body = format!("{:?}\n", error);
                    write_async_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }

    let info = provider_snapshot(&provider);
    // Every app is reachable by its stable namespace hash
    // (/documents/<namespace>/...), or - if it's registered under a name -
    // directly at /<name>/..., served with no redirect hop. On an app's own
    // origin it is ALSO at the root: any path not naming an app explicitly
    // is that app's own (`/` is its index, `/doc?prefix=` lists its own
    // document), which is what lets an app that computes its API prefix
    // from location.pathname work unchanged at `/`.
    let resolved = explicit_app_route(&info, &path, app_namespace.is_some())
        .or_else(|| app_namespace.clone().map(|namespace| (namespace, path.clone())));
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
    let document_path = document_path.as_str();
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
    if document_path.starts_with("/wallet/") {
        let (status, body) = handle_app_wallet_request(
            &store,
            &endpoint,
            &provider_ids,
            &docs,
            &info,
            local.as_ref(),
            &headers,
            &method,
            route_namespace,
            document_path,
        )
        .await;
        return write_async_http_response(&mut stream, status, "application/json", &body).await;
    }
    // Namespace-scoped, not write-gated - verifying a payment never writes
    // to this app's document, it only reads the publisher's own already-
    // written pricing/<item_id> entry (see read_pricing_entry) and the
    // caller's own on-chain transaction. No app-agnostic flat route exists
    // for this anymore - see [[project_payment_destination_spoofing_todo]]
    // for why a client-supplied destination/amount was never safe to trust.
    if method == "POST" && document_path.starts_with("/payment/verify/stellar/") {
        let item_id = &document_path["/payment/verify/stellar/".len()..];
        let response = handle_generic_stellar_payment(
            &store,
            &endpoint,
            &provider_ids,
            &docs,
            route_namespace,
            item_id,
            &body,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if method == "POST" && document_path.starts_with("/payment/verify/evm/") {
        let item_id = &document_path["/payment/verify/evm/".len()..];
        let response = handle_generic_evm_payment(
            &store,
            &endpoint,
            &provider_ids,
            &docs,
            route_namespace,
            item_id,
            &body,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    // Copy-paste-free alternative to API.md's curl-based pricing setup -
    // see PRICING_ADMIN_PAGE's own doc comment. Served regardless of
    // can_write (the page itself checks /ticket and shows a clear
    // read-only message), same posture as any other page that degrades
    // gracefully rather than 404ing outright.
    if (method == "GET" || method == "HEAD") && document_path == "/pricing" {
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            PRICING_ADMIN_PAGE.as_bytes(),
        )
        .await;
    }
    if method == "POST" && can_write && document_path == "/blob" {
        let response = handle_generic_blob_upload(&store, &body).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
                let body = format!("{:?}\n", error);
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
                    let body = format!("{:?}\n", error);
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
                    let body = format!("{:?}\n", error);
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
    if (method == "GET" || method == "HEAD") && document_path == "/neighbors" {
        let response = handle_generic_neighbors(&gossip, route_namespace).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
        let response = handle_generic_ticket(&docs, &provider, route_namespace).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
        let before = query_value(&query, "before");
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
            before.as_deref(),
            last,
        )
        .await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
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
                let body = format!("{:?}\n", error);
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
                let body = format!("{:?}\n", error);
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
                    let body = format!("{:?}\n", error);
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
        // (or the app can't be resolved), fall through to the final 404
        // below rather than failing immediately.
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
    // Every route this namespace could serve is generic and already handled
    // above (neighbors/ticket/doc/collection/blob/index/bare-asset); nothing
    // reaches here except a genuinely unknown path.
    write_async_http_response(
        &mut stream,
        "404 Not Found",
        "text/plain; charset=utf-8",
        b"not found\n",
    )
    .await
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

/// Same payload as iroh-docs' own `DocTicket` (a `Capability` plus the
/// nodes to contact), with one addition: this sidecar's locally-registered
/// name for the namespace, if it has one. Implements the same
/// `iroh_tickets::Ticket` trait `DocTicket` does - postcard bytes, then
/// base32-no-padding with a `KIND` prefix - just under its own `"app"`
/// prefix rather than `"doc"`, so an `AppTicket` string can never collide
/// with or be mistaken for a plain `DocTicket` string. That lets a single
/// copy-pasted string carry a name, instead of the caller needing a
/// separate JSON wrapper around a nameless ticket. Anything already holding
/// or emitting a bare `DocTicket` string keeps working unchanged - importing
/// always tries `AppTicket` first and falls back to plain `DocTicket`.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct AppTicket {
    name: Option<String>,
    capability: Capability,
    nodes: Vec<EndpointAddr>,
}

/// Wire format for `AppTicket`, mirroring `DocTicket`'s own single-variant
/// enum (forces postcard to add a discriminator byte, leaving room for a
/// future second variant without breaking already-issued tickets).
#[derive(Serialize, Deserialize)]
enum AppTicketWireFormat {
    Variant0(AppTicket),
}

impl Ticket for AppTicket {
    const KIND: &'static str = "app";

    fn encode_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&AppTicketWireFormat::Variant0(self.clone()))
            .expect("postcard serialization failed")
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, TicketParseError> {
        let AppTicketWireFormat::Variant0(res) = postcard::from_bytes(bytes)?;
        Ok(res)
    }
}

impl FromStr for AppTicket {
    type Err = TicketParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ticket::decode_string(s)
    }
}

impl std::fmt::Display for AppTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", Ticket::encode_string(self))
    }
}

impl AppTicket {
    fn from_doc_ticket(ticket: &DocTicket, name: Option<String>) -> Self {
        Self {
            name,
            capability: ticket.capability.clone(),
            nodes: ticket.nodes.clone(),
        }
    }

    fn into_doc_ticket(self) -> DocTicket {
        DocTicket {
            capability: self.capability,
            nodes: self.nodes,
        }
    }
}

#[derive(Serialize)]
struct TicketResponse {
    /// This sidecar's own name for the namespace, if it has one - i.e. an
    /// entry exists for it in `ProviderInfo` (via `/doc` create/import, or
    /// discovered through the apps/topics directory watchers). `None` for a
    /// namespace only ever reached directly (`/documents/<ns>/ticket`)
    /// without ever being locally registered under a name. Together with
    /// `namespace` and the ticket fields below, this response is a
    /// self-contained "app ticket" - portable and safe to hand to
    /// `POST /doc?name=&ticket=` later, on this sidecar or any other, to
    /// rebind the same name to the same document. Chassis never persists
    /// this itself; storing (or not, for an ephemeral app) is entirely the
    /// caller's call.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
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
/// tss's page-tree client builds each level of its page tree - and its flat
/// page-name index - out of exactly this primitive, client-side.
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

async fn handle_generic_ticket(
    docs: &Docs,
    provider: &SharedProviderInfo,
    namespace_text: &str,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let name = provider_snapshot(provider)
        .doc_namespace
        .get(namespace_text)
        .map(|doc| doc.name.clone());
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
        .map(|ticket| AppTicket::from_doc_ticket(&ticket, name.clone()).to_string());
    let read_ticket = AppTicket::from_doc_ticket(&read_ticket, name.clone()).to_string();
    serde_json::to_vec_pretty(&TicketResponse {
        name,
        namespace: namespace.to_string(),
        read_ticket,
        write_ticket,
    })
    .context("encoding ticket response")
}

#[derive(Deserialize)]
struct PublishAppRequest {
    namespace: String,
    #[serde(default)]
    name: Option<String>,
    /// Taken literally, not merged with any prior entry - republishing
    /// without this field clears a previously-set description. Callers
    /// that want to preserve an existing description on an unrelated
    /// republish must resend it explicitly.
    #[serde(default)]
    description: Option<String>,
}

#[derive(Serialize)]
struct PublishAppResponse {
    name: String,
    namespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

/// Best-effort scan of the root document's `apps/` prefix for a *different*
/// key already publishing `namespace` - nothing about the key-value model
/// stops the same namespace being claimed under two names (unlike the same
/// name being claimed by two namespaces, which the doc's own CRDT resolution
/// already makes structurally impossible: `apps/<name>` is one key, so it
/// can only ever have one current value). Both proof verification and this
/// scan are keyed on already-authenticated `AppsDirectoryEntry` values, so a
/// forged claim can't trigger a false collision. Deliberately local-only -
/// it reads from `store` without forcing a fetch for anything not already
/// hydrated, since this sidecar's own apps/ directory watch normally keeps
/// every live entry local already, and a publish shouldn't block on a
/// network round-trip for a courtesy check. That makes this a good-faith
/// guard against accidental aliasing, not an authoritative fleet-wide
/// guarantee - true uniqueness in an eventually-consistent P2P store would
/// need real coordination, which is out of scope here.
async fn find_other_name_for_namespace(
    store: &FsStore,
    root_doc: &iroh_docs::api::Doc,
    namespace: iroh_docs::NamespaceId,
    name: &str,
) -> Result<Option<String>> {
    let entries = root_doc
        .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
        .await
        .context("listing apps directory entries")?;
    tokio::pin!(entries);
    while let Some(entry) = entries.next().await {
        let entry = entry.context("reading apps directory entry")?;
        if entry.content_len() == 0 {
            continue; // tombstone
        }
        let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
            continue; // not locally hydrated - best-effort, skip rather than fetch
        };
        let Ok(existing) = serde_json::from_slice::<AppsDirectoryEntry>(&bytes) else {
            continue;
        };
        if existing.namespace == namespace.to_string() && existing.name != name {
            return Ok(Some(existing.name));
        }
    }
    Ok(None)
}

/// Publishes `apps/<name>` on the root document, proving this sidecar holds
/// write access to `namespace` without ever putting that write secret on
/// the wire: it looks the namespace up in what this process already knows
/// locally (via `provider`, populated by prior `/doc` import-or-create calls), and
/// if that entry has a write ticket, signs `namespace`'s own bytes with the
/// secret extracted from it. The signature (`proof`) is what gets published,
/// never the secret or the write ticket itself.
#[allow(clippy::too_many_arguments)]
async fn handle_publish_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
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
        .context("namespace is not known locally on this sidecar; create or import it via /doc first")?;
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
    let root_doc = docs
        .open(root_namespace)
        .await?
        .context("root document is not local")?;
    if let Some(other_name) = find_other_name_for_namespace(store, &root_doc, namespace, &name).await? {
        anyhow::bail!(
            "namespace {namespace} is already published as {other_name:?}; publish under that name instead, or delete it first"
        );
    }
    let proof = secret.sign(&apps_proof_message(&name, namespace));

    // Deliberately not app_info.read_ticket: that field only records
    // whichever ticket string this sidecar was most recently imported via
    // /doc with for this namespace, which can itself be a write ticket
    // (e.g. after recovering this sidecar's own write access via /doc). The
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
        description: request.description.clone(),
    };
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

    // Best-effort, fired right here rather than from create-app's own
    // publish flow - confirmed live that calling this any earlier (e.g.
    // from inside create-app, when the app has only ever reached this
    // sidecar's own Imported state) fails validation every time, since
    // nothing has published it to `apps/` yet at that point. Here, the app
    // genuinely is published - this call's own write above already landed -
    // so `is_published_app`'s check against `apps/` can actually succeed.
    // Applies to any app published this way, not just create-app's own
    // generated ones - a deliberate generalization, not scope creep: there
    // was never a reason to restrict "get offered a chat topic on publish"
    // to one particular path that produces published apps.
    if let Err(error) = request_chat_topic_registration(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        namespace,
        &name,
    )
    .await
    {
        eprintln!("publish {name:?}: could not request a chat topic: {error:?}");
    }

    serde_json::to_vec(&PublishAppResponse {
        name,
        namespace: namespace.to_string(),
        description: request.description,
    })
    .context("encoding publish-app response")
}

#[derive(Serialize)]
struct DeleteAppResponse {
    name: String,
    deleted: bool,
}

/// Deletes `apps/<name>` from the root document - only the same author that
/// published the entry can remove it (`delete_doc_entry_as_owner`).
#[allow(clippy::too_many_arguments)]
async fn handle_delete_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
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
    // Best-effort, fired right here (mirroring handle_publish_app's own
    // call site) rather than anywhere earlier - the tombstone write above
    // has already landed, so a removal request posted now is guaranteed to
    // find the app genuinely unpublished when the watcher processes it.
    // Only on an actual deletion: a no-op call (name was already gone)
    // shouldn't spam a removal request for a topic that was never touched.
    if deleted {
        if let Err(error) =
            request_chat_topic_removal(store, endpoint, docs, gossip, presence_peers, provider, name)
                .await
        {
            eprintln!("delete {name:?}: could not request a chat topic removal: {error:?}");
        }
    }
    serde_json::to_vec(&DeleteAppResponse {
        name: name.to_string(),
        deleted,
    })
    .context("encoding delete-app response")
}

#[derive(Serialize)]
struct ForgetImportResponse {
    namespace: String,
    forgotten: bool,
}

/// Removes an Imported (not-published) namespace from this sidecar's own
/// `ProviderInfo` - the landing page's "Imported" list is driven entirely by
/// `provider.doc_namespace`, so this is what actually makes an entry
/// disappear from it. Deliberately local-only, same posture as unpublish
/// ("delete" never destroys shared data, only this sidecar's own knowledge
/// of it - see RESTART_CHECKLIST.md's "Write-capability leaks are not
/// revocable" section): the underlying document is untouched and anyone
/// still holding its ticket (including this same sidecar, later) can
/// re-import it. Unlike `handle_delete_app`, this has no author gate - it
/// doesn't need one, since it can't affect any other sidecar's state, only
/// this process's own bookkeeping.
fn handle_forget_import(provider: &SharedProviderInfo, namespace: &str) -> Result<Vec<u8>> {
    if namespace.is_empty() {
        anyhow::bail!("namespace must not be empty");
    }
    sync_registry().abort_task(namespace);
    let forgotten = update_provider(provider, |p| p.doc_namespace.remove(namespace).is_some());
    serde_json::to_vec(&ForgetImportResponse {
        namespace: namespace.to_string(),
        forgotten,
    })
    .context("encoding forget-import response")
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
    before: Option<&str>,
    last: Option<usize>,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    // Query::single_latest_per_key() sorts ascending by key by default, which
    // `after`/`before` rely on: keys like `msg/<Date.now()>-<rand>` sort in
    // time order because the epoch-millis segment is a fixed width (until
    // some time in the year 2286, when it gains a 14th digit).
    let query = Query::single_latest_per_key().key_prefix(prefix).build();
    let entries = doc.get_many(query).await.context("listing doc entries")?;
    tokio::pin!(entries);
    let after = after.map(str::as_bytes);
    let before = before.map(str::as_bytes);
    // `last` keeps only the newest N matching entries. Walking the whole
    // ascending stream to find them is cheap - it's local index metadata,
    // not per-message content - but the `inline` hydration below (an
    // on-demand blob fetch for anything not already local) is not, so a
    // ring buffer here is what actually matters: entries that fall out the
    // front are dropped before that expensive step ever runs on them.
    // Without this, opening a large topic like chat's `general` pulls and
    // hydrates its entire history on every fresh page load.
    //
    // `before`, unlike `after`, lets the walk stop early (`break` rather
    // than `continue`) the moment it reaches the boundary - a backward
    // pagination page only ever needs entries strictly older than `before`,
    // so nothing past that point is worth reading. Combined with the ring
    // buffer, this makes "give me the `last` N entries older than this key"
    // cost proportional to how far back that page is, not to the size of
    // everything newer than it.
    let mut kept: VecDeque<_> = VecDeque::new();
    while let Some(entry) = entries.next().await {
        let entry = entry.context("reading doc entry")?;
        if after.is_some_and(|after| entry.key() <= after) {
            continue;
        }
        if before.is_some_and(|before| entry.key() >= before) {
            break;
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
/// own UI. Doesn't require `root-page.collection`/`pages.collection` -
/// those are tss-specific (tss's client reads them itself, generically, via
/// `GET /doc?prefix=...`) - so any app (e.g. chat, which only ever sets
/// `app.collection`) can serve its own client.js through this alone.
async fn resolve_app_hash(docs: &Docs, namespace_text: &str) -> Result<Hash> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).context("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    get_doc_entry_hash(&doc, "app.collection").await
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

#[derive(Serialize, Deserialize)]
struct DocResponse {
    /// Together with the fields below, this is a self-contained "app
    /// ticket" - the same shape `GET /ticket` returns later for anything
    /// registered here. See `TicketResponse` for the full rationale.
    name: String,
    namespace: String,
    read_ticket: String,
    write_ticket: Option<String>,
}

/// Best-effort, local-only read of a doc's self-declared `APP_NAME_KEY`
/// entry - no network fetch, so it only succeeds if the name happened to
/// already sync in alongside whatever else this document already
/// exchanged with peers. Returns `None` (never an error) for anything
/// short of a valid, present, non-empty UTF-8 name, since this is purely a
/// nicer default - a caller with no explicit name falls back to the usual
/// namespace-hash name regardless.
async fn read_self_declared_name(store: &FsStore, doc: &iroh_docs::api::Doc) -> Option<String> {
    let entry = doc
        .get_one(Query::single_latest_per_key().key_exact(APP_NAME_KEY))
        .await
        .ok()??;
    let bytes = store.get_bytes(entry.content_hash()).await.ok()?;
    let name = String::from_utf8(bytes.to_vec()).ok()?;
    (!name.trim().is_empty()).then_some(name)
}

/// Writes a doc's self-declared `APP_NAME_KEY` entry. Called exactly once,
/// right after a brand-new document is created (`handle_doc_request`'s
/// no-ticket branch) - never on import or rename, so two write-capable
/// sidecars calling the same doc different local names can't make this
/// value flap. Failure is logged, not propagated - this is a nice-to-have
/// default for future importers, not something the create itself should
/// fail over.
async fn write_self_declared_name(docs: &Docs, doc: &iroh_docs::api::Doc, name: &str) -> Result<()> {
    let author = docs
        .author_default()
        .await
        .context("getting default author for self-declared name")?;
    doc.set_bytes(author, APP_NAME_KEY, name.as_bytes().to_vec())
        .await
        .context("writing self-declared name")?;
    Ok(())
}

/// Spawned once per newly-discovered app (never for a tombstone or a
/// repeat of unchanged content - see `handle_apps_directory_entry`'s `seen`
/// map), independent of that namespace's own on-demand provider live-sync
/// task. Briefly imports and starts sync on the app's own document just
/// long enough to check for a self-declared `TOPICS_WATCH_KEY` marker, then
/// gets out of the way - `docs` multiplexes many concurrent handles onto
/// the same underlying replica safely, so this doesn't compete with
/// whatever `ensure_namespace_syncing` does for the same namespace later.
///
/// If the marker isn't present, this was a one-time, bounded cost: the doc
/// this briefly synced is exactly like any other locally-known-but-unused
/// namespace and gets reclaimed by the normal idle sweep - no different
/// from a document nobody happens to have browsed yet. If it is present,
/// `spawn_topics_watch_once` takes over and keeps the namespace
/// permanently synced from here on, watching its `TOPICS_KEY_PREFIX` for
/// child documents - the same promise `BOTTOM_UP_WATCH_TOPICS`'s hardcoded,
/// manually-kept-in-sync-across-every-sidecar namespace list used to make,
/// now discovered automatically from the app's own content instead.
///
/// Deliberately does not attempt to bound how many topics stay
/// individually synced once discovered - `ensure_namespace_syncing` (spawns
/// on first local request) and `spawn_namespace_idle_sweep` (reclaims one
/// after `NAMESPACE_IDLE_TIMEOUT` unused) already give exactly the right
/// invariant: however many topics are actually in current use, no more, no
/// less. A hard "only one synced at a time" cap was considered and
/// rejected: it would tear down a still-open topic the moment a second one
/// is opened (in another tab, or by another user hitting this same
/// sidecar), and would thrash on every switch between two topics someone
/// is legitimately going back and forth between - a real regression with
/// no resource saving beyond what the idle timeout already provides.
async fn check_topics_watch_marker(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    namespace: String,
    read_ticket: String,
) {
    let Ok(ticket) = DocTicket::from_str(&read_ticket) else {
        return;
    };
    let provider_addrs = ticket.nodes.clone();
    let Ok(doc) = docs.import(ticket).await else {
        return;
    };
    let peers = refreshed_sync_peers(&endpoint, &provider_addrs, Some(&presence_peers)).await;
    if doc.start_sync(peers).await.is_err() {
        return;
    }
    // A single immediate query would race the sync that `start_sync` just
    // kicked off and reliably lose - `key_exists_soon` is this project's
    // own established fix for exactly that (see its doc comment; already
    // used for app/tss shape detection on every fresh import).
    if key_exists_soon(&doc, TOPICS_WATCH_KEY).await.unwrap_or(false) {
        spawn_topics_watch_once(
            &store,
            &endpoint,
            &docs,
            &presence_peers,
            &provider,
            &topics_watch,
            &namespace,
            read_ticket,
        );
    }
}

/// Global, coarse rate limit on `POST /doc` - the one unauthenticated
/// route that lets anyone mint a brand-new iroh-docs document, or import an
/// arbitrary ticket, with no ticket or capability of their own required.
/// Deliberately a single global window, not per-caller: chassis listens
/// only on 127.0.0.1 behind Apache, so every real caller already looks
/// like the same peer here unless `X-Forwarded-For` is parsed and trusted,
/// which isn't worth the added complexity for a first line of defense.
/// Deliberately generous (comfortably covers a real admin burst - e.g.
/// reimporting a dozen topic tickets in a loop, see
/// RESTART_CHECKLIST.md's step 4) while still capping sustained abuse to a
/// small fraction of what an unlimited endpoint could otherwise absorb.
const DOC_CREATE_RATE_LIMIT: usize = 30;
const DOC_CREATE_RATE_WINDOW: Duration = Duration::from_secs(60);

fn doc_create_rate_limiter() -> &'static StdMutex<VecDeque<Instant>> {
    static LIMITER: OnceLock<StdMutex<VecDeque<Instant>>> = OnceLock::new();
    LIMITER.get_or_init(|| StdMutex::new(VecDeque::new()))
}

/// Returns true if this call is allowed (and records it against the
/// window), false if the caller should be rejected with 429 before ever
/// touching the docs/blob store.
fn check_doc_create_rate_limit() -> bool {
    let mut recent = doc_create_rate_limiter()
        .lock()
        .expect("doc create rate limiter lock poisoned");
    let now = Instant::now();
    while let Some(&oldest) = recent.front() {
        if now.duration_since(oldest) > DOC_CREATE_RATE_WINDOW {
            recent.pop_front();
        } else {
            break;
        }
    }
    if recent.len() >= DOC_CREATE_RATE_LIMIT {
        false
    } else {
        recent.push_back(now);
        true
    }
}

/// Merged create-or-import entry point for `POST /doc?name=&ticket=&listed=&skip_shape_detection=`,
/// replacing what used to be two separate routes (`/import` and
/// `/document/<name>`). With `ticket`: imports an existing document (read or
/// write capability) under `name`, joining its sync swarm if not already
/// known - the same job `/import` used to do. Without `ticket`: mints a
/// brand-new empty document and registers it under `name` - what
/// `/document/<name>` used to do. Both paths converge immediately after:
/// validate/reserve the name, record it in this sidecar's own `ProviderInfo`,
/// spawn its live-sync task, and respond with what was resolved or minted.
/// Parameters are read from the query string, not the body - this is purely
/// a control-plane action with no document content of its own to upload.
async fn handle_doc_request(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    query: &str,
) -> Result<Vec<u8>> {
    let mut requested_name = query_value(query, "name").unwrap_or_default();
    let listed = query_value(query, "listed")
        .map(|value| value != "0")
        .unwrap_or(true);

    let (namespace, read_ticket, write_ticket, skip_hydration) =
        if let Some(raw_ticket) = query_value(query, "ticket") {
            // A ticket pasted from the ticket-button UI may be either kind:
            // a self-describing AppTicket (carries its own name) or a plain
            // DocTicket (no name). Normalize to a DocTicket string either
            // way, since that's what hydrate_doc_index_ticket_into and
            // everything below already expects - AppTicket support is
            // purely additive at this one entry point.
            let app_ticket = AppTicket::from_str(&raw_ticket).ok();
            let ticket = app_ticket
                .as_ref()
                .map(|app| app.clone().into_doc_ticket().to_string())
                .unwrap_or(raw_ticket);
            let app_ticket_name = app_ticket.and_then(|app| app.name);
            // Opt-in: a caller that already knows structurally what it's
            // importing (chat.js, for topics) can skip
            // hydrate_doc_index_ticket_into's app/tss-shape probing
            // outright. Left unset, every ticket still gets probed as
            // before - this only saves the ~9s cost when the caller can
            // already guarantee the answer.
            let skip_shape_detection = query_value(query, "skip_shape_detection").is_some();
            // If this ticket's namespace is already open locally, this is a
            // repeat import of a document already fully known to this
            // process - e.g. a chat topic being re-opened, which chat.js
            // does unconditionally on every click rather than tracking
            // what's already imported. Skip hydrate_doc_index_ticket_into
            // entirely in that case: for a document that will never be
            // app-shaped (a topic), its two key_exists_soon checks always
            // exhaust their full ~4.5s budget each (since the answer "no
            // app.collection" never changes), costing ~9s on every single
            // re-open for no benefit - the namespace's own
            // spawn_provider_live_sync task (started below) already keeps
            // its content fresh independent of this handler.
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
            // No explicit name given - prefer the name carried by an
            // AppTicket, if the pasted ticket was one; otherwise fall back
            // to whatever this document declared for itself (see
            // APP_NAME_KEY), if it happened to already sync in, rather than
            // the generic namespace-hash name below. Both are best-effort:
            // a name that hasn't arrived yet just means this import gets
            // today's fallback, same as before.
            if requested_name.trim().is_empty() {
                if let Some(name) = app_ticket_name.filter(|name| !name.trim().is_empty()) {
                    requested_name = name;
                } else if let Ok(Some(doc)) = docs.open(parsed_ticket.capability.id()).await {
                    if let Some(declared) = read_self_declared_name(store, &doc).await {
                        requested_name = declared;
                    }
                }
            }
            let write_ticket = is_write_ticket.then_some(ticket.clone());
            (namespace, ticket, write_ticket, skip_shape_detection)
        } else if let Some(raw_secret) = query_value(query, "secret") {
            // Joins a document purely from its raw write secret - no
            // ticket, no stored node-address list at all. This is the
            // join-side counterpart to PrivateChatTopicPointer: a generated
            // app reads {namespace, secret} back out of its own document
            // and hands the raw secret here to get back an ordinary
            // DocResponse (including a write ticket), exactly like any
            // other /doc call - it can pass that straight into
            // mountChatTopic. Deliberately no embedded address list to go
            // stale: this fleet's relay-based dialing already resolves a
            // live peer from its endpoint id alone (the same reasoning
            // behind every presence-id-widened ensure_local call in this
            // file), so sync is seeded purely from presence instead of
            // trusting any address that might be months old.
            let secret_bytes = hex::decode(raw_secret.trim()).context("secret is not valid hex")?;
            let secret_array: [u8; 32] = secret_bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("secret must decode to exactly 32 bytes"))?;
            let secret = iroh_docs::NamespaceSecret::from_bytes(&secret_array);
            let namespace_id = secret.id();
            // Always (re-)import with the write capability, even if this
            // namespace is already locally known - confirmed live this
            // matters, not just defensive: a sidecar that already discovered
            // this namespace read-only via apps/ (ordinary fleet-wide
            // discovery, unrelated to this feature) stays stuck on
            // "Replica allows read access only" forever if opening it is
            // treated as sufficient. Re-importing the same namespace under a
            // stronger capability upgrades it in place - the same recovery
            // mechanism tss/chat's own self-fetch+reimport already relies on
            // after a restart - rather than erroring or silently staying
            // read-only.
            let doc = docs
                .import_namespace(Capability::Write(secret))
                .await
                .context("importing document from secret")?;
            let presence_addrs: Vec<EndpointAddr> = presence_peers
                .read()
                .expect("presence peers lock poisoned")
                .candidates
                .keys()
                .map(|id| EndpointAddr::new(*id))
                .collect();
            doc.start_sync(refreshed_sync_peers(endpoint, &presence_addrs, Some(presence_peers)).await)
                .await
                .context("starting document sync")?;
            let namespace = namespace_id.to_string();
            let read_ticket = doc
                .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing read ticket")?
                .to_string();
            let write_ticket = doc
                .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing write ticket")?
                .to_string();
            (namespace, read_ticket, Some(write_ticket), true)
        } else {
            // No shape to probe - a document this process just created is
            // trivially empty - so hydration is always skipped outright.
            let doc = docs.create().await.context("creating document")?;
            doc.start_sync(Vec::new())
                .await
                .context("starting document sync")?;
            let read_ticket = doc
                .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing read ticket")?
                .to_string();
            let write_ticket = doc
                .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing write ticket")?
                .to_string();
            let namespace = doc.id().to_string();
            let declared_name = if requested_name.trim().is_empty() {
                format!("document-{}", &namespace[..namespace.len().min(12)])
            } else {
                requested_name.trim().to_string()
            };
            if let Err(error) = write_self_declared_name(docs, &doc, &declared_name).await {
                eprintln!("could not write self-declared name for {namespace}: {error:?}");
            }
            (namespace, read_ticket, Some(write_ticket), true)
        };

    let name = if requested_name.trim().is_empty() {
        format!("document-{}", &namespace[..namespace.len().min(12)])
    } else {
        requested_name.trim().to_string()
    };
    if name.contains('/') || RESERVED_DOCUMENT_NAMES.contains(&name.as_str()) {
        anyhow::bail!("document name {name:?} is invalid or reserved");
    }

    // Disambiguate rather than silently colliding: claiming an already-used
    // name for a *different* namespace doesn't error here, it corrupts name
    // resolution for both entries from then on - confirmed live (2026-10
    // chat rekey testing): each keeps reporting its own name when queried
    // directly by namespace, but name-based lookup (resolve_document_name,
    // which requires exactly one match) 404s for both. This has already
    // bitten this project once before for a different code path
    // (topics.watch auto-discovery vs. a same-named app); this is the same
    // bug class in the one place a name is actually assigned, so it's fixed
    // here once rather than wherever it might recur next. A numeric suffix
    // keeps every existing caller's contract intact - e.g. chat-widget.js's
    // own ensureTopic() only ever reads back {namespace, write_ticket} from
    // this response, never the name it asked for - while guaranteeing the
    // name actually assigned still contains the one originally requested.
    let name = {
        let snapshot = provider_snapshot(provider);
        let mut candidate = name.clone();
        let mut suffix = 2u32;
        while snapshot
            .doc_namespace
            .iter()
            .any(|(existing_namespace, doc)| doc.name == candidate && *existing_namespace != namespace)
        {
            candidate = format!("{name}-{suffix}");
            suffix += 1;
        }
        candidate
    };

    update_provider(provider, |p| {
        p.doc_namespace.insert(
            namespace.clone(),
            ProviderDocumentInfo {
                name: name.clone(),
                read_ticket: read_ticket.clone(),
                write_ticket: write_ticket.clone(),
                listed,
            },
        );
    });
    spawn_provider_live_sync(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        gossip.clone(),
        presence_peers.clone(),
        namespace.clone(),
        read_ticket.clone(),
        skip_hydration,
    );

    serde_json::to_vec(&DocResponse {
        name,
        namespace,
        read_ticket,
        write_ticket,
    })
    .context("encoding doc response")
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

/// Inverse of `percent_decode_form` - used to safely embed arbitrary text
/// (e.g. a user-typed app name, which may contain spaces, `&`, `=`, `%`,
/// or non-ASCII characters) into an internally-constructed query string
/// destined for `form_value`/`query_value`. Percent-encodes everything but
/// unreserved characters, matching the decode side byte-for-byte.
fn percent_encode_form(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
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

/// Blocking sibling of `persist_provider_info`, used by `update_provider`
/// (a sync fn called from both sync and async call sites - see its own
/// doc comment for why a blocking write here is fine).
fn persist_provider_info_sync(path: &Path, provider: &ProviderInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(provider).context("encoding provider info")?;
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

/// Scans the root document's `apps/` prefix for every currently-published
/// entry, keyed by namespace - used by `landing_page` to split known
/// documents into published ("apps") vs merely locally-known ("Imported").
/// Same local-only, best-effort posture as `find_other_name_for_namespace`:
/// skips anything not already hydrated rather than forcing a fetch. Returns
/// an empty map if there's no root document configured or it isn't local
/// yet - the landing page still renders fine, everything just falls into
/// Imported, matching today's behavior with no `BOTTOM_UP_ROOT_TICKET` set.
async fn published_apps_by_namespace(
    store: &FsStore,
    docs: &Docs,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> HashMap<String, AppsDirectoryEntry> {
    let mut result = HashMap::new();
    let Some(root_namespace) = root_namespace else {
        return result;
    };
    let Ok(Some(root_doc)) = docs.open(root_namespace).await else {
        return result;
    };
    let Ok(entries) = root_doc
        .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
        .await
    else {
        return result;
    };
    tokio::pin!(entries);
    while let Some(Ok(entry)) = entries.next().await {
        if entry.content_len() == 0 {
            continue; // tombstone
        }
        let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
            continue;
        };
        let Ok(published) = serde_json::from_slice::<AppsDirectoryEntry>(&bytes) else {
            continue;
        };
        result.insert(published.namespace.clone(), published);
    }
    result
}

/// Read-ticket button always shown; write-ticket button only when this
/// sidecar actually holds a `NamespaceSecret` for the namespace (i.e.
/// `can_write`) - there's nothing to write-ticket otherwise. Both fetch the
/// same `GET .../ticket` response and each displays only its own field
/// client-side (see the click handler below), so copying one never hands
/// out more access than it says it does.
fn ticket_buttons_html(name: &str, can_write: bool) -> String {
    if can_write {
        format!(
            r#"<button class="ticket-read-btn" data-name="{name}">Read ticket</button> <button class="ticket-write-btn" data-name="{name}">Write ticket</button>"#
        )
    } else {
        format!(r#"<button class="ticket-read-btn" data-name="{name}">Read ticket</button>"#)
    }
}

async fn landing_page(
    provider: &ProviderInfo,
    store: &FsStore,
    docs: &Docs,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> String {
    let prefix = path_prefix();
    let published = published_apps_by_namespace(store, docs, root_namespace).await;

    let mut app_rows = String::new();
    let mut imported_rows = String::new();
    for (namespace, doc) in &provider.doc_namespace {
        if !doc.listed {
            continue;
        }
        // write_ticket presence is what actually gates whether this
        // sidecar's own /apps calls (publish, delete, edit-description) can
        // succeed - see handle_publish_app/handle_delete_app - so it's also
        // the right signal for which controls to even show. Best-effort,
        // not exact: delete is really gated on root-doc entry authorship,
        // which usually but not always tracks write-ticket possession (same
        // caveat already documented on find_other_name_for_namespace).
        let can_write = doc.write_ticket.is_some();
        // Named route, not the raw /documents/<ns>/ one: that route serves
        // the same app-shell HTML (index.html, including this same
        // app.collection's asset files), but this app's own relative asset
        // references (e.g. index.html's `<script src="./chat.js">`) only
        // resolve correctly from the URL depth the named route sits at -
        // from /documents/<ns>/ instead, ./chat.js resolves to
        // /documents/<ns>/chat.js, a route this app doesn't serve, 404ing.
        let name = escape_html(&doc.name);
        let ns = escape_html(namespace);
        if let Some(entry) = published.get(namespace) {
            let description = entry.description.clone().unwrap_or_default();
            let name_line = if can_write {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> <input class="desc-input" type="text" value="{d}" placeholder="description"> <button class="save-desc-btn" data-name="{name}" data-namespace="{ns}" disabled>Save</button>"#,
                    d = escape_html(&description),
                )
            } else if !description.is_empty() {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> {d}"#,
                    d = escape_html(&description)
                )
            } else {
                format!(r#"<a href="{prefix}/{name}/">{name}</a>"#)
            };
            let delete_html = if can_write {
                format!(r#" <button class="delete-btn" data-name="{name}">Delete</button>"#)
            } else {
                String::new()
            };
            let ticket_buttons = ticket_buttons_html(&name, can_write);
            app_rows.push_str(&format!(
                r#"<li data-name="{name}">
<p>{name_line}</p>
<p><code>{ns}</code></p>
<p>{ticket_buttons}{delete_html}</p>
<pre class="ticket-out" hidden></pre></li>"#
            ));
        } else {
            let name_line = if can_write {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> <input class="publish-desc" type="text" placeholder="description (optional)"> <button class="publish-btn" data-name="{name}" data-namespace="{ns}">Publish</button>"#
                )
            } else {
                format!(r#"<a href="{prefix}/{name}/">{name}</a>"#)
            };
            let ticket_buttons = ticket_buttons_html(&name, can_write);
            imported_rows.push_str(&format!(
                r#"<li data-name="{name}">
<p>{name_line}</p>
<p><code>{ns}</code></p>
<p>{ticket_buttons} <button class="forget-btn" data-name="{name}" data-namespace="{ns}">Delete</button></p>
<pre class="ticket-out" hidden></pre></li>"#
            ));
        }
    }
    if app_rows.is_empty() {
        app_rows.push_str("<li>No apps are currently published.</li>");
    }
    if imported_rows.is_empty() {
        imported_rows.push_str("<li>No imported apps are pending publication.</li>");
    }
    // The wallet lives on its own origin, on whatever port the browser used
    // to reach this page - which only the page itself knows.
    let wallet_link = if wallet_config().is_some() {
        r#"
    <p><a class="btn-link" id="walletLink" href="/">Wallet</a></p>
    <script>document.getElementById('walletLink').href = 'http://wallet.localhost' + (location.port ? ':' + location.port : '') + '/';</script>"#
    } else {
        ""
    };
    format!(
        r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>bottom_up apps</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem; max-width: 70rem; }}
    li {{ margin: 0 0 1rem; }}
    li p {{ margin: 0.2rem 0; }}
    code {{ overflow-wrap: anywhere; }}
    .ticket-out {{ background: #f4f4f4; padding: 0.5rem; overflow-wrap: anywhere; white-space: pre-wrap; }}
    .desc-input, .publish-desc {{ border: 1px solid #ccc; }}
    .desc-input:focus, .publish-desc:focus {{ outline: none; border-color: #ccc; }}
    button, .btn-link {{ background: none; border: none; padding: 0; font: inherit; cursor: pointer; text-transform: lowercase; text-decoration: underline; text-decoration-thickness: 1px; }}
    button:disabled {{ cursor: default; }}
    .btn-link {{ color: inherit; display: inline-block; }}
  </style>
</head>
<body>
  <h2>Published apps</h2>
  <ul>{app_rows}</ul>
  <h2>Imported apps</h2>
  <ul>{imported_rows}</ul>
  <form id="importForm">
    <p><button type="submit" id="importSubmit">Import app</button></p>
    <p id="ticketField" hidden>
      <label for="ticket">App ticket (paste an "appaaa..." string from a "Read ticket"/"Write ticket" button above)</label><br>
      <textarea id="ticket" name="ticket" rows="6" style="box-sizing:border-box;width:100%;"></textarea>
    </p>
    <p><a class="btn-link" id="createAppLink" href="{prefix}/create-app">Create app</a> <span id="createAppStatus"></span></p>{wallet_link}
  </form>
  <script>
    const ticketField = document.getElementById('ticketField');

    // POST /doc responds with JSON, not a redirect (it's the same generic
    // endpoint programmatic callers use), so this form submits via fetch and
    // navigates on success itself, rather than relying on a native
    // form-encoded POST + server-side redirect the way this used to work
    // against the old /import route. First submit just reveals the ticket
    // field instead of importing anything - that only happens once a
    // ticket has actually been pasted in.
    document.getElementById('importForm').addEventListener('submit', async (event) => {{
      event.preventDefault();
      if (ticketField.hidden) {{
        ticketField.hidden = false;
        return;
      }}
      const ticket = document.getElementById('ticket').value.trim();
      if (!ticket) return;
      const params = new URLSearchParams({{ ticket }});
      const response = await fetch('{prefix}/doc?' + params.toString(), {{ method: 'POST' }});
      if (!response.ok) {{
        alert('Import failed: ' + (await response.text()));
        return;
      }}
      const {{ namespace }} = await response.json();
      window.location.href = '{prefix}/documents/' + namespace + '/';
    }});

    // Save only makes sense once the description has actually changed -
    // defaultValue reflects the server-rendered original and is unaffected
    // by user edits, so comparing against it needs no extra bookkeeping.
    document.addEventListener('input', (event) => {{
      if (!event.target.classList.contains('desc-input')) return;
      const btn = event.target.closest('li').querySelector('.save-desc-btn');
      btn.disabled = event.target.value === event.target.defaultValue;
    }});

    // Delegated handler for every per-app button on both lists.
    document.addEventListener('click', async (event) => {{
      const btn = event.target.closest('button');
      if (!btn) return;
      const name = btn.dataset.name;
      if (btn.classList.contains('ticket-read-btn') || btn.classList.contains('ticket-write-btn')) {{
        const kind = btn.classList.contains('ticket-write-btn') ? 'write_ticket' : 'read_ticket';
        const out = btn.closest('li').querySelector('.ticket-out');
        if (!out.hidden) {{ out.hidden = true; return; }}
        const response = await fetch('{prefix}/' + encodeURIComponent(name) + '/ticket');
        if (!response.ok) {{
          alert('Could not fetch ticket: ' + (await response.text()));
          return;
        }}
        const full = await response.json();
        // Show only the requested field's raw ticket string - copying a
        // "read ticket" should never also hand along a write ticket buried
        // in the same blob. The ticket string is self-describing (name
        // included), so no surrounding JSON wrapper is needed here.
        out.textContent = full[kind];
        out.hidden = false;
        return;
      }}
      if (btn.classList.contains('delete-btn')) {{
        if (!confirm('Delete ' + name + ' from the apps registry?')) return;
        const response = await fetch(
          '{prefix}/apps/' + encodeURIComponent(name) + '/delete',
          {{ method: 'POST' }}
        );
        if (!response.ok) {{
          alert('Delete failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('forget-btn')) {{
        const namespace = btn.dataset.namespace;
        if (!confirm('Remove ' + name + ' from this sidecar\'s Imported list? (Its data is untouched - anyone with its ticket, including this sidecar later, can re-import it.)')) return;
        const response = await fetch(
          '{prefix}/imports/' + encodeURIComponent(namespace) + '/delete',
          {{ method: 'POST' }}
        );
        if (!response.ok) {{
          alert('Delete failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('save-desc-btn')) {{
        const namespace = btn.dataset.namespace;
        const input = btn.closest('li').querySelector('.desc-input');
        const response = await fetch('{prefix}/apps', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ namespace, name, description: input.value }}),
        }});
        if (!response.ok) {{
          alert('Save failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('publish-btn')) {{
        const namespace = btn.dataset.namespace;
        const input = btn.closest('li').querySelector('.publish-desc');
        const description = input && input.value ? input.value : undefined;
        const response = await fetch('{prefix}/apps', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ namespace, name, description }}),
        }});
        if (!response.ok) {{
          alert('Publish failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
    }});

    // Check whitelist status as soon as "Create app" is clicked, rather
    // than waiting for the create-app page's own on-load check (which
    // still runs too, for anyone who lands there directly) - lets someone
    // who isn't whitelisted see why right here, without a page navigation
    // that just leads to the same message anyway. Fails open: any error
    // checking status just lets the click through normally rather than
    // blocking real usage over a broken check.
    document.getElementById('createAppLink').addEventListener('click', async (event) => {{
      const link = event.currentTarget;
      event.preventDefault();
      const statusEl = document.getElementById('createAppStatus');
      try {{
        const response = await fetch('{prefix}/create-app/whitelist-status');
        const status = await response.json();
        if (status.mode === 'proxied' && status.whitelisted === false) {{
          statusEl.innerHTML = 'Not yet whitelisted. Post this ID on the <b>chassis</b> '
            + 'chat topic to request access: <code>' + status.endpoint_id + '</code>';
          return;
        }}
      }} catch (err) {{
        // fall through to navigating normally
      }}
      window.location.href = link.href;
    }});
  </script>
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

    let response = route_presenter_request(store, endpoint, &[], app_hash, path).await;
    match response {
        Ok((status, content_type, body)) => {
            write_http_response(&mut stream, status, content_type, &body)
        }
        Err(error) => {
            let body = format!("{:?}\n", error);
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
    path: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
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
    // Not load_collection: that's a purely local read, and on a sidecar
    // that hasn't fetched this app's content before, the collection's
    // metadata blob (referenced by app_hash's hash sequence but not fetched
    // by the ensure_local call above, which only ensures app_hash itself)
    // may not be local yet - confirmed live 2026-09-19 as a real "loading
    // app collection" 500 on a sidecar's first visit to a just-discovered
    // app. load_downloaded_collection explicitly fetches the metadata blob
    // first, matching hydrate_app_collection_hash's already-working pattern.
    let downloader = store.downloader(endpoint);
    let collection =
        load_downloaded_collection(store, endpoint, &downloader, provider_ids, "app", app_hash)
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

async fn read_iroh_services_key(runtime_dir: &Path) -> Result<Option<String>> {
    let key_path = runtime_dir.join(IROH_SERVICES_API_KEY_FILE);
    let key = match tokio::fs::read_to_string(&key_path).await {
        Ok(key) => key.trim().to_string(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", key_path.display())),
    };
    Ok((!key.is_empty()).then_some(key))
}

async fn start_iroh_services_client(
    runtime_dir: &Path,
    endpoint: &Endpoint,
    endpoint_name: &str,
) -> Result<Option<iroh_services::Client>> {
    let Some(key) = read_iroh_services_key(runtime_dir).await? else {
        return Ok(None);
    };

    println!(
        "waiting up to {}s for Iroh endpoint to report online before starting iroh-services client",
        IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
    );
    if timeout(IROH_SERVICES_ONLINE_TIMEOUT, endpoint.online())
        .await
        .is_err()
    {
        eprintln!(
            "iroh-services relay not reachable after {}s - continuing without the iroh-services client",
            IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
        );
        return Ok(None);
    }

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

/// Binds this sidecar's Iroh endpoint. When iroh_api_key.txt is present,
/// uses an iroh-services relay preset - the same persisted endpoint_secret
/// carried over explicitly (so this sidecar's EndpointId never changes),
/// plus an authenticated relay and a ready-made telemetry client sharing
/// the preset's own api_secret. Falls back to the plain N0 preset with no
/// telemetry when the key file is absent - exactly as optional as
/// telemetry was before this, just wired in at bind time instead of
/// tacked on after via a separate start_iroh_services_client call.
/// The client and the preset it was built from - kept together since
/// setting up net-diagnostics (`setup_net_diagnostics`) needs both: the
/// client to grant the capability, the preset to know who to grant it to
/// (`preset.api_secret().addr().id`).
type IrohServicesHandle = (iroh_services::Client, iroh_services::IrohServicesPreset);

async fn bind_endpoint_with_services(
    runtime_dir: &Path,
    endpoint_secret: SecretKey,
    endpoint_name: &str,
) -> Result<(Endpoint, Option<IrohServicesHandle>)> {
    let Some(key) = read_iroh_services_key(runtime_dir).await? else {
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(endpoint_secret)
            .bind()
            .await
            .context("binding Iroh endpoint")?;
        return Ok((endpoint, None));
    };

    let preset = iroh_services::preset()
        .secret_key(endpoint_secret)
        .relays([IROH_SERVICES_RELAY_URL])?
        .api_secret_from_str(&key)?
        .build()?;
    let endpoint = Endpoint::bind(preset.clone())
        .await
        .context("binding Iroh endpoint with iroh-services preset")?;

    println!(
        "waiting up to {}s for Iroh endpoint to report online before starting iroh-services client",
        IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
    );
    if timeout(IROH_SERVICES_ONLINE_TIMEOUT, endpoint.online())
        .await
        .is_err()
    {
        // Unbounded before 2026-10-26: with the relay unreachable, startup
        // never got as far as binding the HTTP port. Keep the same endpoint
        // (and its authenticated relay, which the fleet's peers home on -
        // falling back to N0 here would leave them unreachable) and let the
        // client come up whenever the relay does.
        eprintln!(
            "iroh-services relay not reachable after {}s - continuing startup; the iroh-services client will start in the background once it is",
            IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
        );
        let background_endpoint = endpoint.clone();
        let endpoint_name = endpoint_name.to_string();
        tokio::spawn(async move {
            background_endpoint.online().await;
            let services =
                match start_services_preset_client(preset, &background_endpoint, &endpoint_name)
                    .await
                {
                    Ok(services) => services,
                    Err(error) => {
                        eprintln!("background iroh-services client startup failed: {error:?}");
                        return;
                    }
                };
            if let Err(error) = setup_net_diagnostics(Some(&services)).await {
                eprintln!("setting up iroh-services net diagnostics failed: {error:?}");
            }
            // Hold the client for the life of the process, as the
            // foreground path's caller does.
            let _services = services;
            std::future::pending::<()>().await;
        });
        return Ok((endpoint, None));
    }
    let services = start_services_preset_client(preset, &endpoint, endpoint_name).await?;
    Ok((endpoint, Some(services)))
}

async fn start_services_preset_client(
    preset: iroh_services::IrohServicesPreset,
    endpoint: &Endpoint,
    endpoint_name: &str,
) -> Result<IrohServicesHandle> {
    let client = preset
        .client_builder(endpoint)
        .name(endpoint_name)?
        .build()
        .await
        .context("starting iroh-services client")?;
    client
        .ping()
        .await
        .context("pinging iroh-services after client startup")?;
    println!("iroh-services metrics client started as {endpoint_name}");
    Ok((client, preset))
}

/// Grants iroh-services' own platform endpoint (derived from the API
/// secret's own address) permission to request a network diagnostics
/// report from this endpoint on demand, and registers the ClientHost
/// protocol handler so the platform can actually dial back in to ask for
/// one. Reuses the already-built telemetry client rather than starting a
/// second one - a no-op (returns Ok(()) immediately) when telemetry isn't
/// configured for this sidecar, matching every other iroh-services piece's
/// optionality.
async fn setup_net_diagnostics(services: Option<&IrohServicesHandle>) -> Result<()> {
    let Some((client, preset)) = services else {
        return Ok(());
    };
    let remote_id = preset.api_secret().addr().id;
    let client = client.clone();
    tokio::spawn(async move {
        match client
            .grant_capability(remote_id, vec![iroh_services::caps::NetDiagnosticsCap::GetAny])
            .await
        {
            Ok(()) => println!("granted net-diagnostics capability to iroh-services ({remote_id})"),
            Err(error) => {
                eprintln!("failed to grant net-diagnostics capability to iroh-services: {error:?}")
            }
        }
    });
    Ok(())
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
    } else if path == "/doc" {
        "/doc"
    } else if document_route_path(path).is_some() {
        "/documents/*"
    } else if top_level_named_path(path).is_some() {
        "/<name>/*"
    } else {
        "other"
    }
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
    /// `/doc`); false for documents discovered dynamically as a directory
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

