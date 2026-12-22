use super::*;

#[derive(Serialize)]
pub(crate) struct StatsSnapshot {
    /// This build's version (Cargo.toml's), e.g. "0.0.25".
    pub(crate) version: &'static str,
    pub(crate) endpoint_id: String,
    pub(crate) uptime_ms: u64,
    pub(crate) started_at_unix_ms: u64,
    pub(crate) docs_alpn: DocsAlpnStatsSnapshot,
    pub(crate) document_sync: DocumentSyncStatsSnapshot,
    pub(crate) content_hydration: ContentHydrationStatsSnapshot,
    pub(crate) http: HttpStatsSnapshot,
    pub(crate) transport: TransportStatsSnapshot,
}

#[derive(Serialize)]
pub(crate) struct DocsAlpnStatsSnapshot {
    pub(crate) attempts: u64,
    pub(crate) successes: u64,
    pub(crate) failures: u64,
    pub(crate) timeouts: u64,
    pub(crate) self_skips: u64,
}

#[derive(Serialize)]
pub(crate) struct DocumentSyncStatsSnapshot {
    pub(crate) resyncs: u64,
    pub(crate) restarts: u64,
    pub(crate) insert_local: u64,
    pub(crate) insert_remote: u64,
    pub(crate) content_ready: u64,
    pub(crate) pending_content_ready: u64,
    pub(crate) neighbor_up: u64,
    pub(crate) neighbor_down: u64,
}

#[derive(Serialize)]
pub(crate) struct ContentHydrationStatsSnapshot {
    pub(crate) downloaded_blobs: u64,
    pub(crate) downloaded_bytes: u64,
    pub(crate) download_duration_ms: u64,
    pub(crate) bytes_per_second: u64,
    pub(crate) already_local: u64,
    pub(crate) download_failures: u64,
    pub(crate) provider_attempts: u64,
    pub(crate) provider_failures: u64,
}

#[derive(Serialize)]
pub(crate) struct HttpStatsSnapshot {
    pub(crate) requests: u64,
    pub(crate) responses: u64,
    pub(crate) response_body_bytes: u64,
    pub(crate) requests_by_route: BTreeMap<String, u64>,
    pub(crate) responses_by_status: BTreeMap<String, u64>,
}

#[derive(Serialize)]
pub(crate) struct TransportStatsSnapshot {
    pub(crate) transport_metrics_available: bool,
    // Cumulative byte counters since process start, read straight from
    // `Endpoint::metrics()` (real AtomicU64 counters in this build - iroh's
    // "metrics" feature, which gates iroh-metrics' Counter type, is on by
    // default and confirmed enabled via `cargo metadata`'s resolved feature
    // list; this is unrelated to iroh-gossip's own separate "metrics"
    // feature, which is NOT enabled and makes that crate's own counters
    // permanent no-ops).
    pub(crate) send_direct_bytes: Option<u64>,
    pub(crate) send_relay_bytes: Option<u64>,
    pub(crate) recv_direct_bytes: Option<u64>,
    pub(crate) recv_relay_bytes: Option<u64>,
    // Rate since the previous time this snapshot was taken (any caller,
    // any interval) - null on the first snapshot after startup, since
    // there's no prior sample to diff against.
    pub(crate) send_direct_bytes_per_sec: Option<f64>,
    pub(crate) send_relay_bytes_per_sec: Option<f64>,
    pub(crate) recv_direct_bytes_per_sec: Option<f64>,
    pub(crate) recv_relay_bytes_per_sec: Option<f64>,
    pub(crate) rate_interval_ms: Option<u64>,
    // Fixed-cadence rate history (see TRANSPORT_SAMPLE_INTERVAL), oldest
    // first, for driving a live rate chart. The four *_bytes_per_sec/
    // rate_interval_ms fields above always mirror history's last element -
    // duplicated at the top level so a consumer that only wants "the
    // current rate" doesn't have to reach into the array.
    pub(crate) history: Vec<TransportRateSample>,
    pub(crate) note: &'static str,
}

/// Last-observed transport byte counters, kept to derive a rate on the next
/// periodic sample. Counters are endpoint-wide totals across all peers, not
/// per-peer.
pub(crate) struct TransportSample {
    pub(crate) at: Instant,
    pub(crate) send_direct: u64,
    pub(crate) send_relay: u64,
    pub(crate) recv_direct: u64,
    pub(crate) recv_relay: u64,
}

/// One fixed-interval transport-rate observation, retained in a rolling
/// buffer for charting.
#[derive(Clone, Serialize)]
pub(crate) struct TransportRateSample {
    pub(crate) at_unix_ms: u64,
    pub(crate) interval_ms: u64,
    pub(crate) send_direct_bytes_per_sec: f64,
    pub(crate) send_relay_bytes_per_sec: f64,
    pub(crate) recv_direct_bytes_per_sec: f64,
    pub(crate) recv_relay_bytes_per_sec: f64,
}

pub(crate) struct AppStats {
    pub(crate) endpoint_id: String,
    // Present once the real Iroh endpoint is bound (serve_document_host);
    // absent in the `stats_snapshot()` "uninitialized" fallback path, where
    // transport stats simply report unavailable rather than panicking.
    pub(crate) endpoint: Option<Endpoint>,
    pub(crate) transport_prev: StdMutex<Option<TransportSample>>,
    pub(crate) transport_history: StdMutex<VecDeque<TransportRateSample>>,
    pub(crate) started: Instant,
    pub(crate) started_at_unix_ms: u64,
    pub(crate) docs_alpn_attempts: AtomicU64,
    pub(crate) docs_alpn_successes: AtomicU64,
    pub(crate) docs_alpn_failures: AtomicU64,
    pub(crate) docs_alpn_timeouts: AtomicU64,
    pub(crate) docs_alpn_self_skips: AtomicU64,
    pub(crate) doc_resyncs: AtomicU64,
    pub(crate) doc_restarts: AtomicU64,
    pub(crate) doc_insert_local: AtomicU64,
    pub(crate) doc_insert_remote: AtomicU64,
    pub(crate) doc_content_ready: AtomicU64,
    pub(crate) doc_pending_content_ready: AtomicU64,
    pub(crate) doc_neighbor_up: AtomicU64,
    pub(crate) doc_neighbor_down: AtomicU64,
    pub(crate) blob_downloaded_count: AtomicU64,
    pub(crate) blob_downloaded_bytes: AtomicU64,
    pub(crate) blob_download_duration_ms: AtomicU64,
    pub(crate) blob_already_local: AtomicU64,
    pub(crate) blob_download_failures: AtomicU64,
    pub(crate) blob_provider_attempts: AtomicU64,
    pub(crate) blob_provider_failures: AtomicU64,
    pub(crate) http_requests: AtomicU64,
    pub(crate) http_responses: AtomicU64,
    pub(crate) http_response_body_bytes: AtomicU64,
    pub(crate) http_requests_by_route: StdMutex<BTreeMap<String, u64>>,
    pub(crate) http_responses_by_status: StdMutex<BTreeMap<String, u64>>,
}

impl AppStats {
    pub(crate) fn new(endpoint_id: String) -> Self {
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

    pub(crate) fn with_endpoint(endpoint: Endpoint) -> Self {
        let mut stats = Self::new(endpoint.id().to_string());
        stats.endpoint = Some(endpoint);
        stats
    }

    /// Called on a fixed `TRANSPORT_SAMPLE_INTERVAL` cadence by
    /// `spawn_transport_sampler`, independent of any `/stats.json` request.
    /// Diffs the live counters against the previous tick and appends one
    /// evenly-spaced sample to the rolling history buffer.
    pub(crate) fn record_transport_sample(&self) {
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

    pub(crate) fn transport_snapshot(&self) -> TransportStatsSnapshot {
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

    pub(crate) fn snapshot(&self) -> StatsSnapshot {
        let downloaded_bytes = load_atomic(&self.blob_downloaded_bytes);
        let download_duration_ms = load_atomic(&self.blob_download_duration_ms);
        let bytes_per_second = if download_duration_ms == 0 {
            0
        } else {
            downloaded_bytes.saturating_mul(1000) / download_duration_ms
        };
        StatsSnapshot {
            version: env!("CARGO_PKG_VERSION"),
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

pub(crate) fn load_atomic(value: &AtomicU64) -> u64 {
    value.load(Ordering::Relaxed)
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

pub(crate) fn stats_snapshot() -> StatsSnapshot {
    APP_STATS
        .get()
        .map(|stats| stats.snapshot())
        .unwrap_or_else(|| AppStats::new("uninitialized".to_string()).snapshot())
}

pub(crate) fn with_stats(action: impl FnOnce(&AppStats)) {
    if let Some(stats) = APP_STATS.get() {
        action(stats);
    }
}

pub(crate) fn increment(value: &AtomicU64) {
    value.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn record_docs_alpn_attempt() {
    with_stats(|stats| increment(&stats.docs_alpn_attempts));
}

pub(crate) fn record_docs_alpn_success() {
    with_stats(|stats| increment(&stats.docs_alpn_successes));
}

pub(crate) fn record_docs_alpn_failure() {
    with_stats(|stats| increment(&stats.docs_alpn_failures));
}

pub(crate) fn record_docs_alpn_timeout() {
    with_stats(|stats| increment(&stats.docs_alpn_timeouts));
}

pub(crate) fn record_docs_alpn_self_skip() {
    with_stats(|stats| increment(&stats.docs_alpn_self_skips));
}

pub(crate) fn record_live_sync_restart() {
    with_stats(|stats| increment(&stats.doc_restarts));
}

pub(crate) fn record_doc_resync() {
    with_stats(|stats| increment(&stats.doc_resyncs));
}

pub(crate) fn record_doc_insert_local() {
    with_stats(|stats| increment(&stats.doc_insert_local));
}

pub(crate) fn record_doc_insert_remote() {
    with_stats(|stats| increment(&stats.doc_insert_remote));
}

pub(crate) fn record_doc_content_ready() {
    with_stats(|stats| increment(&stats.doc_content_ready));
}

pub(crate) fn record_doc_pending_content_ready() {
    with_stats(|stats| increment(&stats.doc_pending_content_ready));
}

pub(crate) fn record_doc_neighbor_up() {
    with_stats(|stats| increment(&stats.doc_neighbor_up));
}

pub(crate) fn record_doc_neighbor_down() {
    with_stats(|stats| increment(&stats.doc_neighbor_down));
}

pub(crate) fn record_blob_already_local() {
    with_stats(|stats| increment(&stats.blob_already_local));
}

pub(crate) fn record_blob_provider_attempt() {
    with_stats(|stats| increment(&stats.blob_provider_attempts));
}

pub(crate) fn record_blob_provider_failure() {
    with_stats(|stats| increment(&stats.blob_provider_failures));
}

pub(crate) fn record_blob_download_failure() {
    with_stats(|stats| increment(&stats.blob_download_failures));
}

pub(crate) fn record_blob_download_success(bytes: u64, duration_ms: u64) {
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

pub(crate) fn record_http_request(method: &str, path: &str) {
    with_stats(|stats| {
        increment(&stats.http_requests);
        let key = format!("{} {}", method, normalized_route(path));
        if let Ok(mut routes) = stats.http_requests_by_route.lock() {
            *routes.entry(key).or_default() += 1;
        }
    });
}

pub(crate) fn record_http_response(status: &str, body_bytes: u64) {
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

pub(crate) fn normalized_route(path: &str) -> &'static str {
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
