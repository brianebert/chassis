use super::*;

/// How often the chassis-level blob GC cycle runs - see
/// `make_blob_gc_protect_callback`. Deliberately coarse (hours, not
/// minutes): the only real race this interval needs to outlast is a blob
/// uploaded in one HTTP request that a *separate*, later HTTP request
/// (e.g. deploy.py's blob-then-collection-then-publish sequence) hasn't
/// referenced from a doc yet - a gap measured in seconds for any real
/// client, never hours.
pub(crate) const BLOB_GC_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

pub(crate) const STORE_DIR: &str = ".iroh-blobs";
pub(crate) const DOCS_DIR: &str = ".iroh-docs";
pub(crate) const RECEIVER_DIR: &str = ".iroh-receiver";
pub(crate) const ENDPOINT_KEY_FILE: &str = ".iroh-endpoint.key";
pub(crate) const PROVIDER_INFO_FILE: &str = ".iroh-doc-index-provider.json";
/// The root document's namespace id, persisted here the moment a
/// `BOTTOM_UP_ROOT_TICKET` join succeeds, so a *later* restart can rejoin
/// without the env var - see `join_root_document`. Plain text, one line: no
/// secret ever lives here, only the public namespace id, since the actual
/// capability (read or write) is already durably held by the local
/// `iroh-docs` store from whatever import originally granted it.
pub(crate) const ROOT_NAMESPACE_FILE: &str = ".iroh-root-namespace";
pub(crate) const IROH_SERVICES_API_KEY_FILE: &str = "iroh_api_key.txt";
// Authenticated relay for iroh-services: the auth token minted from this
// chassis's own iroh_api_key.txt is attached to this one relay URL (see
// bind_endpoint_with_services), not layered onto the default n0 relay map.
pub(crate) const IROH_SERVICES_RELAY_URL: &str = "https://ervr76tpngmrs5erx.usw1.relay.iroh-svc.com";
pub(crate) const DATA_DIR_ENV: &str = "DATA_DIR";
pub(crate) const LISTEN_ENV: &str = "BOTTOM_UP_LISTEN";
// Must be "1" or "true" for BOTTOM_UP_LISTEN to name anything but a loopback
// address. A chassis can use every write capability it holds on behalf of
// anyone who reaches its HTTP port, in cleartext, so only set this when a
// reverse proxy or firewall decides who reaches it (see HARDENING.md).
pub(crate) const ALLOW_NON_LOOPBACK_LISTEN_ENV: &str = "BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN";
pub(crate) const PATH_PREFIX_ENV: &str = "BOTTOM_UP_PATH_PREFIX";
pub(crate) const ROOT_TICKET_ENV: &str = "BOTTOM_UP_ROOT_TICKET";
pub(crate) const SLEEP_AWARE_SYNC_ENV: &str = "BOTTOM_UP_SLEEP_AWARE_SYNC";
// Local installs only (see "Per-app browser origins" below): serve each app
// on its own http://<app>.localhost:<port> origin. Never set on a
// reverse-proxied public chassis - it also gates the chassis wallet.
pub(crate) const APP_ORIGINS_ENV: &str = "BOTTOM_UP_APP_ORIGINS";
// "0" turns the chassis wallet off even with per-app origins on.
pub(crate) const WALLET_ENV: &str = "BOTTOM_UP_WALLET";
// "keychain" (macOS default) or "file" (a 0600 key file in DATA_DIR - no
// better than DATA_DIR's own protection; for tests and non-macOS).
pub(crate) const WALLET_KEY_STORE_ENV: &str = "BOTTOM_UP_WALLET_KEY_STORE";
pub(crate) const IDLE_SYNC_TIMEOUT_ENV: &str = "BOTTOM_UP_IDLE_SYNC_TIMEOUT";
pub(crate) const CLAMSHELL_POLL_INTERVAL: Duration = Duration::from_secs(4);
pub(crate) const APPS_KEY_PREFIX: &str = "apps/";
/// A well-known doc key, alongside `app.collection`/`root-page.collection`/
/// `pages.collection`, holding the app's own self-declared name as plain
/// UTF-8 bytes. Written once, at doc-creation time only (see
/// `handle_doc_request`'s no-ticket branch) - never overwritten on a later
/// import or rename, so it can't flap between whatever different local
/// names different write-capable chassis happen to call it. Read
/// best-effort (local-only, no network fetch) on import when the caller
/// supplied no explicit name, as a more meaningful default than the
/// namespace-hash fallback. Advisory only, same trust level as any other
/// doc content - unlike `apps/<name>`'s proof-of-possession binding, this
/// carries no cryptographic claim on the name.
pub(crate) const APP_NAME_KEY: &str = "name";
/// A well-known doc key, same posture as `APP_NAME_KEY`: presence of any
/// non-empty value means this app's own document has a `topics/`-style
/// child-document directory worth proactively watching (see
/// `spawn_topics_watch_once`) - i.e. it wants the same eager, permanent
/// discovery `BOTTOM_UP_WATCH_TOPICS` used to grant only to a hardcoded,
/// per-process namespace list, set identically on every chassis by hand.
/// Self-declared and advisory; a fleet member discovers it automatically
/// via the same apps/ registry pipeline that already carries names and
/// descriptions, so a newly-published topic-bearing app needs no
/// launch-config change on any chassis to be picked up.
pub(crate) const TOPICS_WATCH_KEY: &str = "topics.watch";
pub(crate) const TOPICS_KEY_PREFIX: &str = "topics/";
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
pub(crate) const PRIVATE_CHAT_TOPIC_KEY: &str = "chat.private-topic";
pub(crate) const PRESENCE_KEY_PREFIX: &str = "presence/";
/// The root document's pointer to the presence document: a write ticket
/// every chassis uses to write its heartbeat. Absent, presence stays in the
/// root itself, as before. See `open_presence_document`.
pub(crate) const PRESENCE_TICKET_KEY: &str = "presence.ticket";
// Every tick, run_presence_once writes a fresh PresenceEntry{last_seen_ms}
// under this chassis's own key - a new content hash every time, since the
// timestamp always differs - and every other chassis's live-sync engine
// then re-fetches it via ensure_local. At 60s this was measured (2026-09-06,
// via the new /stats-chart.html transport history) as a precise, permanent
// ~250-300KB direct-channel burst every 60 seconds across the fleet, purely
// from heartbeat churn. Presence's only real consumers (PresenceState's
// candidates/failed_at maps in run_presence_once) just need "has a newer
// heartbeat shown up since the last failed dial" - they don't need
// minute-level resolution. Widened 5x to collapse that steady-state
// chatter; lower this again only if 5 minutes proves too slow to notice a
// newly-appeared peer.
pub(crate) const PRESENCE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(300);
// How long startup waits for the iroh-services relay before carrying on
// without it (see bind_endpoint_with_services).
pub(crate) const IROH_SERVICES_ONLINE_TIMEOUT: Duration = Duration::from_secs(30);
// Fixed-cadence transport-rate sampling for the /stats.json history buffer,
// independent of how often (or whether) anything actually polls /stats.json
// - see spawn_transport_sampler.
pub(crate) const TRANSPORT_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
// 10s * 360 = 1 hour of history retained.
pub(crate) const TRANSPORT_HISTORY_CAPACITY: usize = 360;
pub(crate) const MAX_HOST_BODY_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const HOST_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const HOST_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const HOST_MAX_CONCURRENT_CONNECTIONS: usize = 256;
// How long download_hash will wait for *any* progress event (not just bytes -
// a TryProvider/ProviderFailed cycling through candidates counts as alive)
// before treating a blob fetch as stalled. iroh-blobs' own downloader has no
// such bound: a fetch whose providers are all unreachable can otherwise sit
// in its progress stream forever, silently starving whatever task called it
// (a namespace's own live-sync setup, presence's per-tick merge loop, or an
// HTTP handler serving content on demand) - see the comment on
// `pause_presence` for a real, already-documented case of exactly this.
pub(crate) const ON_DEMAND_STALL_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const DEFAULT_APP_COLLECTION_HASH: &str =
    "55fdcd9242b25a2b8ae9943e32407995ba5adffcbd030595f1e7d41009bde0c4";
pub(crate) const DEFAULT_CKEDITOR_HASH: &str =
    "7fdc9cbd4e91adea8315239a3cbc61a5367a06a8c180f3480f57846dbaab575b";
// Reserved so a registered document can never shadow a fixed top-level route
// (those are matched before the by-name lookup, so a colliding name would
// just be permanently unreachable rather than causing a conflict).
pub(crate) const RESERVED_DOCUMENT_NAMES: [&str; 5] = [
    "stats.json",
    "stats-chart.html",
    "doc",
    "documents",
    "apps",
];

pub(crate) static APP_STATS: OnceLock<Arc<AppStats>> = OnceLock::new();

/// External mount prefix (e.g. "/apps" when reverse-proxied under
/// nobody.news/apps/), used only for the handful of absolute URLs this
/// server generates itself (redirect Location headers, landing-page links).
/// Client-side JS never needs this - it resolves everything relative to
/// window.location.href, which already reflects whatever prefix the proxy
/// exposed it under.
pub(crate) static PATH_PREFIX: OnceLock<String> = OnceLock::new();

pub(crate) fn path_prefix() -> &'static str {
    PATH_PREFIX.get().map(String::as_str).unwrap_or("")
}
