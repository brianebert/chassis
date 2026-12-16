use super::*;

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
// payment goes through, on the chassis's Stellar network
// (src/stellar_network.rs). Never active behind a
// reverse proxy (any Forwarded/X-Forwarded-* header) or on a non-loopback
// Host, so a public chassis can't expose its operator's funds.

pub(crate) const APP_ORIGIN_RESERVED_LABELS: &[&str] = &["wallet", "www"];

pub(crate) static APP_ORIGINS_ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1") | Ok("true"))
}

pub(crate) fn configure_app_origins(bottom_up_dir: &Path) {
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
        Ok("keychain") if cfg!(any(target_os = "macos", target_os = "ios")) => WalletKeyStore::Keychain,
        Err(_) if cfg!(any(target_os = "macos", target_os = "ios")) => WalletKeyStore::Keychain,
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
        "chassis wallet: enabled ({}, Horizon {}, key in {}) at http://wallet.localhost:<port>/",
        stellar().label,
        horizon_base(),
        match key_store {
            WalletKeyStore::Keychain if cfg!(target_os = "ios") => "the Keychain, this device only",
            WalletKeyStore::Keychain => "the login Keychain",
            WalletKeyStore::File => "a file in DATA_DIR",
        }
    );
    let _ = WALLET_CONFIG.set(WalletConfig { dir, key_store });
}

#[derive(Default)]
pub(crate) struct RequestHeaders {
    pub(crate) host: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) sec_fetch_dest: Option<String>,
    pub(crate) accept: Option<String>,
    pub(crate) forwarded: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) enum LocalOrigin {
    /// 127.0.0.1, localhost or [::1] - the landing page and admin routes.
    Bare,
    App(String),
    Wallet,
}

pub(crate) struct LocalRequest {
    pub(crate) kind: LocalOrigin,
    /// ":4939", or "" when the Host header had no port.
    pub(crate) port: String,
}

pub(crate) fn split_host_port(host: &str) -> (&str, &str) {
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

pub(crate) fn classify_local_host(host: &str) -> Option<LocalRequest> {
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
pub(crate) fn local_request(headers: &RequestHeaders) -> Option<LocalRequest> {
    if !APP_ORIGINS_ENABLED.load(Ordering::Relaxed) || headers.forwarded {
        return None;
    }
    classify_local_host(headers.host.as_deref()?)
}

pub(crate) fn app_origin_url(label: &str, port: &str) -> String {
    format!("http://{label}.localhost{port}")
}

pub(crate) fn wallet_origin_url(port: &str) -> String {
    format!("http://wallet.localhost{port}")
}

/// Which local origin (on this same port) an Origin header names, if any.
pub(crate) fn origin_header_kind(origin: &str, port: &str) -> Option<LocalOrigin> {
    let host = origin.strip_prefix("http://")?;
    let request = classify_local_host(host)?;
    (request.port == port).then_some(request.kind)
}

pub(crate) fn is_admin_post_path(path: &str) -> bool {
    path == "/apps"
        || path == "/upload-app"
        || path.starts_with("/create-app/")
        || (path.starts_with("/apps/") && path.ends_with("/delete"))
        || (path.starts_with("/imports/") && path.ends_with("/delete"))
}

/// Cross-site request forgery guard. No Origin header (curl, the installer,
/// other chassis' server-side calls) is allowed through unchanged.
pub(crate) fn local_post_refusal(local: &LocalRequest, headers: &RequestHeaders, path: &str) -> Option<String> {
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

pub(crate) fn is_navigation(method: &str, headers: &RequestHeaders) -> bool {
    if method != "GET" && method != "HEAD" {
        return false;
    }
    match headers.sec_fetch_dest.as_deref() {
        Some(dest) => dest == "document",
        None => headers.accept.as_deref().is_some_and(|accept| accept.contains("text/html")),
    }
}

pub(crate) fn slug_label(name: &str) -> String {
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
pub(crate) fn app_origin_labels(info: &ProviderInfo) -> HashMap<String, String> {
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
pub(crate) fn app_origin_namespace(info: &ProviderInfo, local: &LocalRequest) -> Option<String> {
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
pub(crate) fn explicit_app_route(info: &ProviderInfo, path: &str, on_app_origin: bool) -> Option<(String, String)> {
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

/// On an app's own origin, a path in folders (`/assets/logo.png`) is that
/// app's own file when its collection has one: otherwise a folder sharing a
/// name with another registered app would be routed, or redirected, to that
/// app instead.
pub(crate) async fn own_origin_folder_file(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    provider: &SharedProviderInfo,
    presence_peers: &SharedPresencePeers,
    local: &LocalRequest,
    path: &str,
) -> Option<(&'static str, &'static str, Vec<u8>)> {
    let name = path.strip_prefix('/')?;
    if !name.contains('/') || !app_file_path_ok(name) {
        return None;
    }
    let info = provider_snapshot(provider);
    let namespace = app_origin_namespace(&info, local)?;
    let app_hash = resolve_served_app_hash(docs, provider, &namespace).await.ok()?;
    let provider_ids = provider_ids_for_namespace(&info, presence_peers, &namespace);
    app_collection_entry(store, endpoint, &provider_ids, app_hash, name).await.ok()
}

/// Where a top-level navigation should go instead. An app lives at the
/// root of its own origin, so its old prefixed URLs (`/<name>/x`,
/// `/documents/<ns>/x`) go to `/x` there - from any host, its own included.
pub(crate) fn app_origin_redirect(info: &ProviderInfo, local: &LocalRequest, path: &str, raw_target: &str) -> Option<String> {
    let query = raw_target.split_once('?').map(|(_, query)| format!("?{query}")).unwrap_or_default();
    let own_namespace = app_origin_namespace(info, local);
    // The network view is an admin page, answered only on the bare origin
    // (src/presence.rs): keep it there even when the root has an app
    // origin of its own, and send it there from an app origin.
    let is_network = |suffix: &str| suffix == "/network" || suffix == "/network.html";
    let network_target = match explicit_app_route(info, path, own_namespace.is_some()) {
        Some((namespace, suffix)) if is_network(&suffix) => Some((namespace, suffix)),
        None if is_network(path) => own_namespace.clone().map(|namespace| (namespace, path.to_string())),
        _ => None,
    };
    if let Some((namespace, suffix)) = network_target {
        return matches!(local.kind, LocalOrigin::App(_))
            .then(|| format!("http://127.0.0.1{}/documents/{namespace}{suffix}{query}", local.port));
    }
    if let Some((namespace, suffix)) = explicit_app_route(info, path, own_namespace.is_some()) {
        let label = app_origin_labels(info).remove(&namespace)?;
        return Some(format!("{}{suffix}{query}", app_origin_url(&label, &local.port)));
    }
    // The landing page, create-app and import-ticket are admin pages: keep them off app
    // origins. (`/` on an app's own origin is that app.)
    let admin_page =
        path == "/create-app" || path == "/import-ticket" || (path == "/" && own_namespace.is_none());
    (matches!(local.kind, LocalOrigin::App(_)) && admin_page)
        .then(|| format!("http://127.0.0.1{}{raw_target}", local.port))
}

pub(crate) async fn write_async_http_redirect(stream: &mut tokio::net::TcpStream, location: &str) -> Result<()> {
    record_http_response("302 Found", 0);
    let headers = format!(
        "HTTP/1.1 302 Found\r\nlocation: {location}\r\ncache-control: no-store\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing redirect")
}

pub(crate) async fn write_async_http_response_with_headers(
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
