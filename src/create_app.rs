use super::*;

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CreateAppStatus {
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
pub(crate) struct CreateAppSession {
    pub(crate) status: CreateAppStatus,
    pub(crate) preview_url: Option<String>,
    pub(crate) namespace: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) error: Option<String>,
    /// Unix ms of the last *successful* harness `/status` poll - lets the
    /// browser tell "slow but alive" from "wedged" even before
    /// `TENKI_HTTP_TIMEOUT`/`MAX_CONSECUTIVE_POLL_FAILURES` gives up and
    /// surfaces a real error.
    pub(crate) last_progress_at: Option<u64>,
    /// The harness's own most recent task-narration line (its `activity`
    /// field's text, when present) - the model's real-time, human-readable
    /// account of what it's doing, distinct from the coarse `status` enum.
    /// Kept across a tick where the harness reports no activity (it clears
    /// this between turns) rather than blanked, so the UI always shows the
    /// latest real one instead of flickering empty.
    pub(crate) last_message: Option<String>,
    /// Relayed from the harness's own `/status` on every poll tick - stale
    /// by at most one poll interval, and absent until the first successful
    /// poll lands (see `last_progress_at`'s own staleness note above).
    pub(crate) cost_usd: Option<f64>,
    pub(crate) budget_usd: Option<f64>,
    /// Raw Tenki ISO8601 timestamps from `CreateSession`'s own response
    /// (e.g. "2026-10-01T18:58:42.161077857Z") - the authoritative session
    /// window, independent of anything the sandbox itself reports. Passed
    /// through as strings rather than parsed here so the browser's native
    /// `Date` constructor does the arithmetic, not a new chrono/time dep.
    pub(crate) created_at: Option<String>,
    pub(crate) timeout_at: Option<String>,
    /// When the /create-app page last polled this session's status - the
    /// dead-man switch behind `create_app_page_gone`.
    #[serde(skip)]
    pub(crate) last_client_poll: Instant,
}

/// How long the /create-app page may go without polling before chassis
/// stops the sandbox on its own. The page polls every 3s; Chrome throttles
/// a long-hidden tab's timers to about once a minute, hence the margin.
pub(crate) const CREATE_APP_PAGE_GONE_AFTER: Duration = Duration::from_secs(180);

/// The page's pagehide beacon is the fast path for stopping a session when
/// its tab goes away, but a beacon can be lost (a crashed browser, a
/// machine that slept, a confirmed-live orphan on 4950 whose stop never
/// arrived), and a running sandbox bills until Tenki's own hard cutoff.
pub(crate) fn create_app_page_gone(session: &Arc<StdMutex<CreateAppSession>>) -> bool {
    session
        .lock()
        .expect("create-app session lock poisoned")
        .last_client_poll
        .elapsed()
        > CREATE_APP_PAGE_GONE_AFTER
}

pub(crate) static CREATE_APP_SESSIONS: OnceLock<StdMutex<HashMap<String, Arc<StdMutex<CreateAppSession>>>>> =
    OnceLock::new();

pub(crate) fn create_app_sessions() -> &'static StdMutex<HashMap<String, Arc<StdMutex<CreateAppSession>>>> {
    CREATE_APP_SESSIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub(crate) fn update_create_app_session(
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
pub(crate) static CREATE_APP_STOP_SIGNALS: OnceLock<StdMutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>> =
    OnceLock::new();

pub(crate) fn create_app_stop_signals() -> &'static StdMutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>
{
    CREATE_APP_STOP_SIGNALS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Fires (and forgets) the stop signal for a session, if one is still
/// registered - a session that already reached a terminal state has none
/// left, so this is a harmless no-op for it. Always returns success: this
/// is called from `navigator.sendBeacon`, which has no way to see a
/// response anyway, and "already finished" isn't an error from the
/// caller's point of view.
pub(crate) fn request_create_app_stop(session_id: &str) {
    if let Some(sender) = create_app_stop_signals()
        .lock()
        .expect("create-app stop-signal registry lock poisoned")
        .remove(session_id)
    {
        let _ = sender.send(());
    }
}

pub(crate) static CREATE_APP_SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn mint_create_app_session_id() -> String {
    let counter = CREATE_APP_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:x}-{counter:x}")
}

#[derive(Serialize)]
pub(crate) struct CreateAppStartResponse {
    pub(crate) session_id: String,
}

/// Mints a new create-app session and spawns its supervisor task
/// immediately - no payment check here. Both payment handlers below
/// (`handle_stellar_payment`/`handle_evm_payment`) call this the instant a
/// payment is *submitted*, before it's confirmed, then verify in the
/// background and kill the session (`kill_unpaid_create_app_session`) if
/// that verification doesn't pan out.
pub(crate) fn start_create_app_session(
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
pub(crate) fn kill_unpaid_create_app_session(session_id: &str, reason: String) {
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
pub(crate) fn mark_payment_confirmed(session_id: &str) {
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

pub(crate) fn create_app_status_json(session_id: &str) -> Result<Vec<u8>> {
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

pub(crate) async fn supervise_create_app_session(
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

pub(crate) async fn run_create_app_session(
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
pub(crate) async fn run_create_app_session_inner(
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

pub(crate) const CREATE_APP_PAGE: &str = include_str!("pages/create_app.html");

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
