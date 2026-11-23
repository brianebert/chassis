use super::*;

// "Create app" via an ephemeral Tenki (https://tenki.cloud) sandbox agent
// (the transport split is explained in the "Create app" comment
// block in src/host.rs). Every secret
// here is file-based (env var holds a path, not the value), extending the
// existing IROH_SERVICES_API_KEY_FILE convention to credentials that, unlike
// that one, aren't per-chassis-provisioned.
pub(crate) const TENKI_API_KEY_FILE_ENV: &str = "BOTTOM_UP_TENKI_API_KEY_FILE";
// The Anthropic key is no longer read by chassis at all - the template's
// own write-secret-env build step bakes in the literal placeholder
// "secrets://CLAUDE_KEY", and Tenki's own Secrets/Policies mechanism
// substitutes the real value only on an outbound call to api.anthropic.com
// that matches the "claude-api" request policy. See CLAUDE_SECRET_POLICY
// below for the session-time opt-in this requires.
pub(crate) const CLAUDE_SECRET_POLICY: &str = "claude-api";
// Reverse-proxy mode: when set, this chassis never holds the real Tenki API
// key at all - it signs every Tenki call with its own iroh identity key
// (which it already has unconditionally) and sends it to another chassis
// instance's /tenki-proxy/<method> route instead of api.tenki.cloud
// directly. That instance (e.g. nobody.news) holds the real key, checks the
// caller's EndpointId against TENKI_PROXY_WHITELIST_FILE_ENV, verifies the
// signature, then forwards to the real Tenki API on the caller's behalf.
// Mutually exclusive with TENKI_API_KEY_FILE_ENV in practice - if both are
// set, proxied mode wins (see load_tenki_config).
pub(crate) const TENKI_PROXY_URL_ENV: &str = "BOTTOM_UP_TENKI_PROXY_URL";
// Overrides the message /create-app's page shows in "disabled" mode (see
// handle_whitelist_status_request) in place of the default "App creation
// is not configured on this chassis." - set only on nobody.news, where
// create-app is permanently disabled (BOTTOM_UP_TENKI_PROXY_ONLY) and
// visitors should be told to self-host their own chassis instead. Every
// other chassis keeps the default, unset. Rendered via the page's own
// `textContent` assignment, so this is always plain text - deliberately
// not turned into a real link yet, since there is no installer download to
// point it at.
pub(crate) const CREATE_APP_DISABLED_MESSAGE_ENV: &str = "BOTTOM_UP_CREATE_APP_DISABLED_MESSAGE";
// Set on whichever chassis holds the real Tenki key purely to serve
// /tenki-proxy/<method> on other, whitelisted chassis' behalf (nobody.news)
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
pub(crate) const TENKI_PROXY_ONLY_ENV: &str = "BOTTOM_UP_TENKI_PROXY_ONLY";
// Only meaningful on the chassis acting as the proxy (holds the real key).
// Plain newline-delimited file, one hex EndpointId per line, '#' comments -
// deliberately not a chassis doc: every other piece of shared state in this
// project (presence/, topics/, apps/) is meant to replicate to peers, but a
// proxy whitelist is chassis-local security config that should NOT be more
// widely readable/writable than the one process enforcing it. Maintained by
// hand for now, no dynamic provisioning.
pub(crate) const TENKI_PROXY_WHITELIST_FILE_ENV: &str = "BOTTOM_UP_TENKI_PROXY_WHITELIST_FILE";
// Replay-protection window for a proxied request's signature: timestamp_ms
// must be within this many ms of the proxy's own clock, and (endpoint_id,
// nonce) must not have been seen before within the same window - tracked
// in-memory only (see TENKI_PROXY_SEEN_NONCES), not persisted. A proxy
// restart has a brief window where a very recent nonce could theoretically
// replay - accepted as proportionate for a first pass.
pub(crate) const TENKI_PROXY_SIGNATURE_WINDOW_MS: u64 = 60_000;
// A pseudo-method on the same /tenki-proxy/<method> route - never forwarded
// to Tenki, answered locally instead. Deliberately kebab-case, unlike every
// real Tenki method (WhoAmI, CreateSession, ...), so it can never collide
// with or be mistaken for a real upstream RPC name.
pub(crate) const TENKI_CHECK_WHITELIST_METHOD: &str = "chassis-check-whitelist";
pub(crate) const TENKI_BUDGET_USD_ENV: &str = "BOTTOM_UP_TENKI_BUDGET_USD";
pub(crate) const TENKI_MODEL_ENV: &str = "BOTTOM_UP_TENKI_MODEL";
pub(crate) const TENKI_POLL_INTERVAL_SECS_ENV: &str = "BOTTOM_UP_TENKI_POLL_INTERVAL_SECS";
// The harness now ships as a prebuilt Tenki Template (git-context checkout +
// `pip install` baked into the snapshot at build time, `ready_when` on port
// 8080) rather than being cloned fresh every session - confirmed live
// 2026-09-18 to cut session boot from ~60s to ~11s. Updating harness.py
// requires rebuilding this template (BuildTemplate) before a new commit
// takes effect - it's no longer picked up automatically per session.
pub(crate) const TENKI_TEMPLATE_ID_ENV: &str = "BOTTOM_UP_TENKI_TEMPLATE_ID";
pub(crate) const TENKI_DEFAULT_BUDGET_USD: f64 = 1.00;
pub(crate) const TENKI_DEFAULT_MODEL: &str = "claude-sonnet-5";
pub(crate) const TENKI_DEFAULT_POLL_INTERVAL_SECS: u64 = 3;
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
pub(crate) const TENKI_DEFAULT_TEMPLATE_ID: &str = "01a0c663-9b8c-78e1-a515-f19b94f5c075";
// Must be >= whatever memoryMb the current TENKI_DEFAULT_TEMPLATE_ID build
// captured - see the comment above.
pub(crate) const CREATE_SESSION_MEMORY_MB: u32 = 4096;
pub(crate) const TENKI_API_BASE: &str = "https://api.tenki.cloud/tenki.sandbox.v1.SandboxService";
// Hard safety-net cap against runaway billing if chassis itself crashes
// mid-session - enforced cooperatively inside run_create_app_session_inner's
// own polling loops, not via an external cancelling timeout, so the
// guaranteed TerminateSession cleanup in run_create_app_session still runs
// on expiry rather than being dropped mid-flight.
pub(crate) const TENKI_SESSION_MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);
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
pub(crate) const TENKI_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn tenki_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(TENKI_HTTP_TIMEOUT)
        .build()
        .expect("building Tenki HTTP client")
}

pub(crate) fn read_tenki_secret_file(env_var: &str) -> Result<String> {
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
/// chassis's own iroh identity and sent to another chassis's
/// /tenki-proxy/<method> route, which holds the real key and forwards on
/// this caller's behalf once it verifies the signature and whitelist.
pub(crate) enum TenkiAuth {
    Direct {
        api_key: String,
    },
    Proxied {
        proxy_url: String,
        endpoint_id: EndpointId,
        endpoint_secret: SecretKey,
    },
}

pub(crate) struct TenkiConfig {
    pub(crate) auth: TenkiAuth,
    pub(crate) budget_usd: f64,
    pub(crate) model: String,
    pub(crate) poll_interval: Duration,
    pub(crate) template_id: String,
}

/// `endpoint` supplies the iroh identity used to sign proxied requests -
/// this chassis always has one regardless of whether it holds any Tenki
/// secret at all, which is exactly what makes proxied mode possible without
/// a new credential to provision.
pub(crate) fn load_tenki_config(endpoint: &Endpoint) -> Result<TenkiConfig> {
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
pub(crate) async fn tenki_call(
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
pub(crate) struct TenkiProxyEnvelope {
    pub(crate) endpoint_id: String,
    pub(crate) timestamp_ms: u64,
    pub(crate) nonce: String,
    pub(crate) signature: String,
    pub(crate) body: String,
}

/// The exact bytes a proxied call signs and the proxy verifies - single
/// source of truth for both sides so they can never drift apart. Binds the
/// caller's own identity, which Tenki method is being invoked (so a captured
/// signature can't be replayed against a different method via the URL
/// path), the literal request body, and a timestamp+nonce for replay
/// protection.
pub(crate) fn tenki_proxy_signed_message(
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

pub(crate) static TENKI_PROXY_NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Not cryptographically random - doesn't need to be. It only needs to not
/// repeat from this same process within `TENKI_PROXY_SIGNATURE_WINDOW_MS`,
/// which a nanosecond timestamp plus a monotonic counter already guarantees,
/// matching the existing `mint_create_app_session_id` convention rather than
/// adding a `rand` dependency for this narrow purpose.
pub(crate) fn mint_tenki_proxy_nonce() -> [u8; 16] {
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
pub(crate) static TENKI_PROXY_SEEN_NONCES: OnceLock<StdMutex<HashMap<(EndpointId, [u8; 16]), u64>>> =
    OnceLock::new();

pub(crate) fn load_tenki_proxy_whitelist(path: &Path) -> Result<HashSet<EndpointId>> {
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
pub(crate) fn verify_tenki_proxy_signature(envelope: &TenkiProxyEnvelope, method: &str) -> Result<EndpointId> {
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
pub(crate) fn verify_tenki_proxy_request(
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
/// Tenki-proxy design (see `TENKI_PROXY_URL_ENV`). Only useful on whichever
/// chassis actually holds the real Tenki key (today, that would be
/// nobody.news once reconfigured; the route itself has no hardcoded
/// awareness of which host it's running on, it just naturally does nothing
/// useful anywhere `load_tenki_config` resolves to `TenkiAuth::Proxied`
/// rather than `TenkiAuth::Direct`, and fails closed if the whitelist file
/// itself is missing/unreadable rather than defaulting to an empty,
/// silently-permissive list). `TENKI_CHECK_WHITELIST_METHOD` is answered
/// straight from the whitelist file, before any of that - it needs no real
/// Tenki key at all, only the signature check and the list itself.
pub(crate) async fn handle_tenki_proxy_request(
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
        anyhow::bail!("this chassis is itself in proxied mode - it has no real Tenki key to forward with");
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

/// Serves `GET /create-app/whitelist-status` - lets a chassis (and the
/// create-app page's own JS) find out whether it's currently able to use
/// create-app at all: `mode` is `"direct"` (holds its own real Tenki key,
/// no whitelist question applies), `"proxied"` (relies on another chassis
/// instance's /tenki-proxy - `whitelisted` then reports the real answer, or
/// `null` if the proxy couldn't be reached to ask), or `"disabled"` (no
/// Tenki config at all). Deliberately does not go through
/// `load_tenki_config` - that requires an Anthropic key file too, which has
/// nothing to do with whether this chassis can reach the proxy at all and
/// would make the status check fail for an unrelated reason.
pub(crate) async fn handle_whitelist_status_request(endpoint: &Endpoint) -> Result<Vec<u8>> {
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
