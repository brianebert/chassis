use super::*;

/// `<app>.localhost` resolves to both 127.0.0.1 and ::1, and browsers try
/// ::1 first - with only the IPv4 socket open, every per-app origin pays a
/// connection-refused fallback (and some clients don't fall back at all; the
/// iroh-live spike's viewer failed at `localhost` but worked at
/// `127.0.0.1`). So with per-app origins on, an IPv4-loopback listen address
/// also gets an IPv6-loopback twin on the same port. Best-effort: a host
/// without IPv6 just keeps the IPv4 socket.
pub(crate) async fn bind_ipv6_loopback_twin(
    addresses: &[std::net::SocketAddr],
) -> Option<tokio::net::TcpListener> {
    if !APP_ORIGINS_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let twin = ipv6_loopback_twin(addresses)?;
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

/// The twin address for `bind_ipv6_loopback_twin`: `[::1]` on the port of a
/// 127.0.0.1 address, unless `[::1]` on that port is already being bound
/// (as when `localhost` resolves to both).
pub(crate) fn ipv6_loopback_twin(
    addresses: &[std::net::SocketAddr],
) -> Option<std::net::SocketAddr> {
    let ipv4 = addresses
        .iter()
        .find(|addr| addr.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))?;
    let twin = std::net::SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), ipv4.port());
    (!addresses.contains(&twin)).then_some(twin)
}

/// Waits for a connection on any of the host's listeners.
pub(crate) async fn accept_any(
    listeners: &[tokio::net::TcpListener],
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    let accepts = listeners.iter().map(|listener| Box::pin(listener.accept()));
    futures_util::future::select_all(accepts).await.0
}

/// Resolves `BOTTOM_UP_LISTEN` once and checks the result with
/// `validate_listen_addresses`. The host binds only the addresses returned
/// here, so the name is never resolved a second time between the check and
/// the bind.
pub(crate) fn resolve_listen_address(
    listen: &str,
    allow_non_loopback: bool,
) -> Result<Vec<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    let addresses = listen
        .to_socket_addrs()
        .with_context(|| format!("{LISTEN_ENV}={listen} is not a valid listen address"))?
        .collect();
    validate_listen_addresses(listen, addresses, allow_non_loopback)
}

/// Refuses a listen address that resolves to anything but loopback, unless
/// `allow_non_loopback` (from `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN`) says a
/// proxy or firewall is in front. Write access belongs to the chassis, not the
/// caller, so a chassis reachable from the network hands every write
/// capability it holds to whoever connects.
///
/// Returns every resolved address, deduplicated, in resolution order; the
/// host binds all of them (`localhost` gets both 127.0.0.1 and ::1). A set
/// mixing loopback and non-loopback addresses is refused as a whole without
/// the override, rather than silently trimmed to its loopback part.
pub(crate) fn validate_listen_addresses(
    original: &str,
    addresses: Vec<std::net::SocketAddr>,
    allow_non_loopback: bool,
) -> Result<Vec<std::net::SocketAddr>> {
    let mut validated = Vec::with_capacity(addresses.len());
    for address in addresses {
        if !validated.contains(&address) {
            validated.push(address);
        }
    }
    if validated.is_empty() {
        anyhow::bail!("{LISTEN_ENV}={original} resolves to no address");
    }
    let non_loopback = validated
        .iter()
        .filter(|addr| !addr.ip().is_loopback())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if non_loopback.is_empty() {
        return Ok(validated);
    }
    let non_loopback = non_loopback.join(", ");
    if allow_non_loopback {
        eprintln!(
            "WARNING: listening on non-loopback {original} ({non_loopback}) because \
             {ALLOW_NON_LOOPBACK_LISTEN_ENV} is set. Anyone who can reach this \
             port can use every write capability this chassis holds, over \
             plain HTTP."
        );
        return Ok(validated);
    }
    anyhow::bail!(
        "refusing to listen on {original}: {non_loopback} is not a loopback address, \
         and anyone who can reach it could use every write capability this chassis \
         holds, over plain HTTP. Use 127.0.0.1:<port>, or set \
         {ALLOW_NON_LOOPBACK_LISTEN_ENV}=1 if a reverse proxy or firewall \
         controls who reaches it"
    )
}

/// Binds exactly the addresses `validate_listen_addresses` returned. `listen`
/// only labels errors; it is never resolved again.
pub(crate) async fn bind_listen_addresses(
    listen: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<Vec<tokio::net::TcpListener>> {
    if addresses.is_empty() {
        anyhow::bail!("{LISTEN_ENV}={listen} has no address to bind");
    }
    let mut listeners = Vec::with_capacity(addresses.len());
    for &address in addresses {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("binding {address} ({LISTEN_ENV}={listen})"))?;
        listeners.push(listener);
    }
    Ok(listeners)
}

/// Wakes the host loop to close and reopen its listening sockets.
pub(crate) fn host_rebind_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

/// Asks the host to reopen its listening sockets. iOS takes back a
/// suspended app's listening sockets (seen after the screen locks): the
/// socket stays open in this process but no connection reaches it again,
/// and accept() never reports an error, so the host can't tell by itself.
/// An app embedding chassis calls this when it comes back to the
/// foreground. Connections already accepted are unaffected.
#[allow(dead_code)] // called by apps that embed chassis, not by the binary
pub(crate) fn request_host_rebind() {
    host_rebind_notify().notify_one();
}

/// Binds every listen address, plus the IPv6 loopback twin.
async fn bind_host_listeners(
    listen: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<Vec<tokio::net::TcpListener>> {
    let mut listeners = bind_listen_addresses(listen, addresses).await?;
    listeners.extend(bind_ipv6_loopback_twin(addresses).await);
    Ok(listeners)
}

/// Waits for Ctrl-C (SIGINT) or SIGTERM. SIGTERM is how launchd, systemd
/// and `kill` stop a process; without a handler it kills chassis on the
/// spot, and the blob store loses whatever it hasn't committed yet (it
/// batches writes for up to a second), leaving document entries that point
/// at blobs that are gone. Both signals take the same graceful path.
pub(crate) async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).context("listening for SIGTERM")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("waiting for Ctrl-C")?,
            _ = terminate.recv() => println!("SIGTERM received; shutting down"),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")?;
    Ok(())
}

pub(crate) async fn serve_empty_host_until_ctrl_c(
    store: FsStore,
    provider: SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    listen: &'static str,
    listen_addresses: Vec<std::net::SocketAddr>,
) -> Result<()> {
    let mut listeners = bind_host_listeners(listen, &listen_addresses).await?;
    for address in &listen_addresses[1..] {
        println!("also listening on http://{address}/");
    }
    let connection_limit = Arc::new(Semaphore::new(HOST_MAX_CONCURRENT_CONNECTIONS));
    loop {
        tokio::select! {
            result = accept_any(&listeners) => {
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
            result = shutdown_signal() => {
                result?;
                break;
            }
            () = self_restart_notify().notified() => break,
            () = host_rebind_notify().notified() => {
                // Close the old sockets first: the new ones bind the same
                // ports. If binding fails (the port taken meanwhile), keep
                // trying for a while rather than serving nothing.
                listeners.clear();
                let mut attempt = 0;
                listeners = loop {
                    match bind_host_listeners(listen, &listen_addresses).await {
                        Ok(listeners) => break listeners,
                        Err(error) if attempt < 30 => {
                            attempt += 1;
                            eprintln!("host: reopening listening sockets failed, retrying: {error:#}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        Err(error) => return Err(error.context("reopening the host's listening sockets")),
                    }
                };
                println!("host: reopened listening sockets on http://{listen}/");
            }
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

/// What a request's `Content-Length` headers say about its body.
#[derive(Debug, PartialEq)]
pub(crate) enum ContentLength {
    Absent,
    Valid(usize),
    /// Not a plain run of ASCII digits (so also negative or signed values),
    /// or too large for `usize`.
    Invalid,
    /// More than one `Content-Length` header, even with identical values,
    /// so the framing is never ambiguous.
    Repeated,
}

pub(crate) struct ParsedRequestHeaders {
    pub(crate) content_length: ContentLength,
    /// Whether any `Transfer-Encoding` header was present, whatever its
    /// value. Only `Content-Length` bodies are supported.
    pub(crate) transfer_encoding: bool,
    /// A header line that can't be parsed unambiguously: no colon, an empty
    /// name or whitespace before the colon, an obsolete folded continuation
    /// line, or bytes that aren't UTF-8.
    pub(crate) malformed_header: bool,
    pub(crate) headers: RequestHeaders,
}

fn parse_content_length(value: &str) -> ContentLength {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return ContentLength::Invalid;
    }
    value
        .parse()
        .map(ContentLength::Valid)
        .unwrap_or(ContentLength::Invalid)
}

/// Reads header lines up to and including the blank line that ends them,
/// leaving any body unread in `reader`. Malformed client input is recorded
/// in the result, for `request_body_length` to answer with 400; only I/O
/// failures and timeouts are errors.
pub(crate) async fn read_request_headers<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<ParsedRequestHeaders> {
    let mut parsed = ParsedRequestHeaders {
        content_length: ContentLength::Absent,
        transfer_encoding: false,
        malformed_header: false,
        headers: RequestHeaders::default(),
    };
    loop {
        let mut line = String::new();
        let read = timeout(HOST_READ_TIMEOUT, reader.read_line(&mut line))
            .await
            .context("timed out reading host header")?;
        match read {
            Ok(_) => {}
            // Not UTF-8: the rest of the request can't be trusted either.
            Err(error) if error.kind() == ErrorKind::InvalidData => {
                parsed.malformed_header = true;
                break;
            }
            Err(error) => return Err(error).context("reading host header"),
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        // RFC 9112: no folded continuation lines, and no whitespace
        // between a field name and its colon.
        if line.starts_with([' ', '\t']) {
            parsed.malformed_header = true;
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            parsed.malformed_header = true;
            continue;
        };
        if name.is_empty() || name.contains(|c: char| c.is_ascii_whitespace()) {
            parsed.malformed_header = true;
            continue;
        }
        let value = value.trim();
        let headers = &mut parsed.headers;
        match name.to_ascii_lowercase().as_str() {
            "content-length" => {
                parsed.content_length = match parsed.content_length {
                    ContentLength::Absent => parse_content_length(value),
                    _ => ContentLength::Repeated,
                }
            }
            "transfer-encoding" => parsed.transfer_encoding = true,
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
    Ok(parsed)
}

/// The length of the body to read, or the response that refuses the request
/// on its headers alone, before any body is read. A `Transfer-Encoding`
/// header is refused whatever its value and whatever else is wrong: this
/// server only understands `Content-Length`, and quietly treating a chunked
/// body as empty is the classic setup for request smuggling behind a proxy
/// that does understand it. Anything else that leaves the body's length in
/// doubt is refused too, never read as zero.
pub(crate) fn request_body_length(
    parsed: &ParsedRequestHeaders,
) -> std::result::Result<usize, (&'static str, &'static [u8])> {
    const BAD_REQUEST: &str = "400 Bad Request";
    if parsed.transfer_encoding {
        return Err((
            BAD_REQUEST,
            b"Transfer-Encoding is not supported; send a Content-Length body\n",
        ));
    }
    if parsed.malformed_header {
        return Err((BAD_REQUEST, b"malformed header line\n"));
    }
    match parsed.content_length {
        ContentLength::Absent => Ok(0),
        ContentLength::Valid(length) if length > MAX_HOST_BODY_BYTES => {
            Err(("413 Payload Too Large", b"request body too large\n"))
        }
        ContentLength::Valid(length) => Ok(length),
        ContentLength::Invalid => Err((
            BAD_REQUEST,
            b"Content-Length must be a single non-negative integer\n",
        )),
        ContentLength::Repeated => Err((BAD_REQUEST, b"more than one Content-Length header\n")),
    }
}

pub(crate) async fn handle_empty_host_request(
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
    let parsed = read_request_headers(&mut reader).await?;
    let content_length = match request_body_length(&parsed) {
        Ok(length) => length,
        Err((status, message)) => {
            let mut stream = reader.into_inner();
            return write_async_http_response(
                &mut stream,
                status,
                "text/plain; charset=utf-8",
                message,
            )
            .await;
        }
    };
    let headers = parsed.headers;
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
        if method == "GET" || method == "HEAD" {
            if let Some((status, content_type, body)) =
                own_origin_folder_file(&store, &endpoint, &docs, &provider, &presence_peers, local, &path).await
            {
                return write_async_http_response(&mut stream, status, content_type, &body).await;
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

    // Lets a caller (install-chassis.sh, chiefly) discover which root
    // document THIS chassis actually joined, over HTTP, instead of reaching
    // onto its filesystem for `.iroh-root-namespace` - the only way to make
    // "fetch a root ticket from some other chassis" genuinely host-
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
    // existing app's ticket, which /import-ticket handles) - see the "Create app" comment block above
    // for the Tenki sandbox architecture this drives.
    if (method == "GET" || method == "HEAD") && path == "/create-app" {
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            CREATE_APP_PAGE.as_bytes(),
        )
        .await;
    }

    // Import an app from its ticket: a page that sends the pasted ticket to
    // POST /doc. Served wherever the landing page is.
    if (method == "GET" || method == "HEAD") && path == "/import-ticket" {
        return write_async_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            IMPORT_TICKET_PAGE.as_bytes(),
        )
        .await;
    }

    // Import an app from files (src/app_upload.rs). Only on the bare
    // loopback origin, which exists only with per-app origins on: there an
    // uploaded app runs on its own origin and can't reach this route (it's
    // an admin route, see is_admin_post_path). Never through a proxy.
    if path == "/upload-app" {
        let bare = local.as_ref().is_some_and(|local| local.kind == LocalOrigin::Bare);
        if !bare {
            return write_async_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"importing apps from files needs a local chassis with per-app origins on\n",
            )
            .await;
        }
        if method == "GET" || method == "HEAD" {
            return write_async_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                UPLOAD_APP_PAGE.as_bytes(),
            )
            .await;
        }
        if method == "POST" {
            let (status, body) =
                match handle_upload_app(&store, &endpoint, &docs, &gossip, &presence_peers, &provider, root_namespace, &body).await {
                    Ok(reply) => ("200 OK", serde_json::to_vec(&reply).unwrap_or_default()),
                    Err(error) => json_error("400 Bad Request", format!("{error:#}")),
                };
            return write_async_http_response(&mut stream, status, "application/json", &body).await;
        }
    }

    // Resource-server half of the Tenki-proxy design (see
    // `TENKI_PROXY_URL_ENV` in src/tenki.rs): only ever does anything useful
    // on whichever chassis holds the real Tenki key and a configured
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
                    error_status(&error),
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

    // Generic payment-acceptance component for the app creator (see the
    // "Generic payment-acceptance component" block above /create-app's
    // page) - available on every chassis, unlike /create-app itself, since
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
                    error_status(&error),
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
                    error_status(&error),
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
                    error_status(&error),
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
            local.as_ref(),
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
                    error_status(&error),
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
                    let status = error_status(&error);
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
    // The network view (src/presence.rs): every chassis in the root
    // network. Only on the bare loopback origin, never on an app origin or
    // through a proxy, since it lists the network's members and the probe
    // makes this chassis dial each one; handle_network_request also
    // requires root write.
    if (method == "GET" || method == "HEAD")
        && (document_path == "/network" || document_path == "/network.html")
    {
        let bare = local.as_ref().is_some_and(|local| local.kind == LocalOrigin::Bare);
        if !bare {
            return write_async_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                format!(
                    "the network view answers only on this chassis's own address with per-app origins on: \
                     http://127.0.0.1{}/documents/{route_namespace}/network.html\n",
                    local.as_ref().map(|local| local.port.as_str()).unwrap_or(":<port>")
                )
                .as_bytes(),
            )
            .await;
        }
        let probe = document_path == "/network" && query_value(&query, "probe").is_some_and(|value| value != "0");
        let (status, content_type, body) =
            handle_network_request(&store, &endpoint, &docs, &gossip, root_namespace, route_namespace, probe).await;
        if document_path == "/network.html" && status == "200 OK" {
            return write_async_http_response(&mut stream, status, "text/html; charset=utf-8", NETWORK_PAGE.as_bytes())
                .await;
        }
        return write_async_http_response(&mut stream, status, content_type, &body).await;
    }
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
            &body,
        )
        .await;
        return write_async_http_response(&mut stream, status, "application/json", &body).await;
    }
    // Namespace-scoped, not write-gated - verifying a payment never writes
    // to this app's document, it only reads the publisher's own already-
    // written pricing/<item_id> entry (see read_pricing_entry) and the
    // caller's own on-chain transaction. No app-agnostic flat route exists
    // for this anymore: a client-supplied destination/amount was never safe
    // to trust (see PAYMENTS.md).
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
                    error_status(&error),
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
                    error_status(&error),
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
                    let status = error_status(&error);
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
                        error_status(&error),
                        "text/plain; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            };
        }
    }
    if (method == "GET" || method == "HEAD") && document_path == "/neighbors" {
        let response = handle_generic_neighbors(&gossip, endpoint.id(), route_namespace).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    error_status(&error),
                    "text/plain; charset=utf-8",
                    body.as_bytes(),
                )
                .await
            }
        };
    }
    if (method == "GET" || method == "HEAD") && document_path == "/ticket" {
        // A write ticket is the document's write key, and write access can't
        // be revoked. Hand it out only to the owner: the bare loopback
        // origin, or an app's own origin for that app's own document. Never
        // through a proxy, nor to an app origin asking about another
        // document (the root's included). With per-app origins off every
        // app shares one origin anyway (HARDENING.md, open issue 1).
        let include_write = if headers.forwarded {
            false
        } else {
            match &local {
                Some(local) => match &local.kind {
                    LocalOrigin::Bare => true,
                    LocalOrigin::App(_) => app_namespace.as_deref() == Some(route_namespace),
                    LocalOrigin::Wallet => false,
                },
                None => !APP_ORIGINS_ENABLED.load(Ordering::Relaxed),
            }
        };
        let response = handle_generic_ticket(&docs, &provider, route_namespace, include_write).await;
        return match response {
            Ok(body) => {
                write_async_http_response(&mut stream, "200 OK", "application/json", &body).await
            }
            Err(error) => {
                let body = format!("{:?}\n", error);
                write_async_http_response(
                    &mut stream,
                    error_status(&error),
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
        let all_authors = query_value(&query, "authors").as_deref() == Some("all");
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
            all_authors,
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
                    error_status(&error),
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
            let response = match resolve_served_app_hash(&docs, &provider, route_namespace).await {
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
        // Any other file path is looked up generically in the app's own
        // app.collection (its own .css/.js under whatever name it likes,
        // images, files in folders) - not a fixed enumeration. If it's not
        // there (or the app can't be resolved), fall through to the final
        // 404 below rather than failing immediately.
        if let Some(name) = document_path.strip_prefix('/') {
            if app_file_path_ok(name) {
                if let Ok(app_hash) = resolve_served_app_hash(&docs, &provider, route_namespace).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn parse(raw: &str) -> (ParsedRequestHeaders, Vec<u8>) {
        let mut reader = TokioBufReader::new(raw.as_bytes());
        let parsed = read_request_headers(&mut reader).await.unwrap();
        let mut rest = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut reader, &mut rest)
            .await
            .unwrap();
        (parsed, rest)
    }

    async fn status_for(raw: &str) -> Option<&'static str> {
        outcome(raw).await.err()
    }

    // The body length to read, or the refusing status line.
    async fn outcome(raw: &str) -> Result<usize, &'static str> {
        let (parsed, _) = parse(raw).await;
        request_body_length(&parsed).map_err(|(status, _)| status)
    }

    async fn refusal_message(raw: &str) -> &'static [u8] {
        let (parsed, _) = parse(raw).await;
        request_body_length(&parsed).unwrap_err().1
    }

    const BAD_REQUEST: Result<usize, &str> = Err("400 Bad Request");
    const TRANSFER_ENCODING_REFUSAL: &[u8] =
        b"Transfer-Encoding is not supported; send a Content-Length body\n";

    #[tokio::test]
    async fn chunked_request_is_rejected() {
        let raw = "Host: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert_eq!(status_for(raw).await, Some("400 Bad Request"));
    }

    #[tokio::test]
    async fn any_transfer_encoding_value_is_rejected() {
        for value in ["chunked", "identity", "gzip, chunked", ""] {
            let raw = format!("Transfer-Encoding: {value}\r\n\r\n");
            assert_eq!(status_for(&raw).await, Some("400 Bad Request"), "{value:?}");
        }
    }

    #[tokio::test]
    async fn header_name_case_and_spacing_do_not_bypass_the_check() {
        for name in [
            "transfer-encoding",
            "TRANSFER-ENCODING",
            "Transfer-Encoding ",
        ] {
            let raw = format!("{name}: chunked\r\n\r\n");
            assert_eq!(status_for(&raw).await, Some("400 Bad Request"), "{name:?}");
        }
    }

    // The smuggling shape: both headers. Must be refused, not resolved in
    // favor of Content-Length.
    #[tokio::test]
    async fn transfer_encoding_with_content_length_is_rejected() {
        let raw = "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\nhello";
        assert_eq!(status_for(raw).await, Some("400 Bad Request"));
        let raw = "Transfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(status_for(raw).await, Some("400 Bad Request"));
    }

    // Refused even when Content-Length is over the limit too: the 400 for
    // the framing problem comes first.
    #[tokio::test]
    async fn transfer_encoding_is_checked_before_body_size() {
        let raw = format!(
            "Content-Length: {}\r\nTransfer-Encoding: chunked\r\n\r\n",
            MAX_HOST_BODY_BYTES + 1
        );
        assert_eq!(status_for(&raw).await, Some("400 Bad Request"));
    }

    #[tokio::test]
    async fn content_length_requests_still_pass() {
        let raw = "Host: 127.0.0.1:4939\r\nContent-Length: 5\r\n\r\nhello";
        let (parsed, rest) = parse(raw).await;
        assert_eq!(request_body_length(&parsed), Ok(5));
        assert_eq!(parsed.headers.host.as_deref(), Some("127.0.0.1:4939"));
        // The body is left in the reader for the caller.
        assert_eq!(rest, b"hello");
    }

    #[tokio::test]
    async fn zero_or_absent_content_length_means_no_body() {
        assert_eq!(outcome("Content-Length: 0\r\n\r\n").await, Ok(0));
        assert_eq!(outcome("Host: 127.0.0.1\r\n\r\n").await, Ok(0));
        // Leading zeros are still a plain run of digits.
        assert_eq!(outcome("Content-Length: 007\r\n\r\n").await, Ok(7));
    }

    #[tokio::test]
    async fn oversized_content_length_is_still_413() {
        let raw = format!("Content-Length: {}\r\n\r\n", MAX_HOST_BODY_BYTES + 1);
        assert_eq!(status_for(&raw).await, Some("413 Payload Too Large"));
        let raw = format!("Content-Length: {MAX_HOST_BODY_BYTES}\r\n\r\n");
        assert_eq!(outcome(&raw).await, Ok(MAX_HOST_BODY_BYTES));
    }

    #[tokio::test]
    async fn non_numeric_content_length_is_400_not_zero() {
        for value in ["abc", "5a", "0x10", "5.0", "5 5", "5,5", ""] {
            let raw = format!("Content-Length: {value}\r\n\r\n");
            assert_eq!(outcome(&raw).await, BAD_REQUEST, "{value:?}");
        }
    }

    #[tokio::test]
    async fn signed_content_length_is_400() {
        for value in ["-1", "-0", "+5"] {
            let raw = format!("Content-Length: {value}\r\n\r\n");
            assert_eq!(outcome(&raw).await, BAD_REQUEST, "{value:?}");
        }
    }

    #[tokio::test]
    async fn overflowing_content_length_is_400() {
        let just_over = (usize::MAX as u128 + 1).to_string();
        for value in [just_over.as_str(), "99999999999999999999999999999999"] {
            let raw = format!("Content-Length: {value}\r\n\r\n");
            assert_eq!(outcome(&raw).await, BAD_REQUEST, "{value:?}");
        }
    }

    #[tokio::test]
    async fn conflicting_content_lengths_are_400() {
        let raw = "Content-Length: 5\r\nContent-Length: 6\r\n\r\nhello!";
        assert_eq!(outcome(raw).await, BAD_REQUEST);
    }

    #[tokio::test]
    async fn identical_duplicate_content_lengths_are_400() {
        let raw = "Content-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(outcome(raw).await, BAD_REQUEST);
        // A duplicate counts even when spelled differently, or when the
        // first value was itself invalid.
        let raw = "Content-Length: 5\r\ncontent-length: 5\r\n\r\nhello";
        assert_eq!(outcome(raw).await, BAD_REQUEST);
        let raw = "Content-Length: x\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(outcome(raw).await, BAD_REQUEST);
    }

    #[tokio::test]
    async fn content_length_name_is_case_insensitive() {
        for name in ["content-length", "CONTENT-LENGTH", "CoNtEnT-LeNgTh"] {
            let raw = format!("{name}: 5\r\n\r\nhello");
            assert_eq!(outcome(&raw).await, Ok(5), "{name:?}");
        }
        // Whitespace around the value is allowed.
        assert_eq!(outcome("Content-Length:5\r\n\r\n").await, Ok(5));
        assert_eq!(outcome("Content-Length: \t 5 \t\r\n\r\n").await, Ok(5));
    }

    // RFC 9112: whitespace between a field name and its colon, and folded
    // continuation lines, must be refused, not guessed at.
    #[tokio::test]
    async fn whitespace_in_or_before_a_header_name_is_400() {
        for raw in [
            "Content-Length : 5\r\n\r\nhello",
            "Content-Length\t: 5\r\n\r\nhello",
            " Content-Length: 5\r\n\r\nhello",
            "Host: 127.0.0.1\r\n\tContent-Length: 5\r\n\r\nhello",
            "Content Length: 5\r\n\r\nhello",
        ] {
            assert_eq!(outcome(raw).await, BAD_REQUEST, "{raw:?}");
        }
    }

    #[tokio::test]
    async fn other_malformed_header_lines_are_400() {
        for raw in ["Host 127.0.0.1\r\n\r\n", ": 5\r\n\r\n"] {
            assert_eq!(outcome(raw).await, BAD_REQUEST, "{raw:?}");
        }
        let mut reader = TokioBufReader::new(&b"Host: \xff\xfe\r\n\r\n"[..]);
        let parsed = read_request_headers(&mut reader).await.unwrap();
        assert_eq!(
            request_body_length(&parsed).unwrap_err().0,
            "400 Bad Request"
        );
    }

    #[tokio::test]
    async fn transfer_encoding_wins_over_bad_content_length() {
        for raw in [
            "Content-Length: abc\r\nTransfer-Encoding: chunked\r\n\r\n",
            "Transfer-Encoding: chunked\r\nContent-Length: -1\r\n\r\n",
            "Content-Length: 5\r\nContent-Length: 6\r\nTransfer-Encoding: chunked\r\n\r\n",
            "Content-Length: 5\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n",
        ] {
            assert_eq!(outcome(raw).await, BAD_REQUEST, "{raw:?}");
            assert_eq!(
                refusal_message(raw).await,
                TRANSFER_ENCODING_REFUSAL,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn loopback_listen_addresses_are_accepted() {
        for listen in [
            "127.0.0.1:4939",
            "127.0.0.2:4939",
            "[::1]:4939",
            "localhost:4939",
        ] {
            assert!(resolve_listen_address(listen, false).is_ok(), "{listen}");
        }
    }

    #[test]
    fn non_loopback_listen_addresses_are_refused() {
        for listen in [
            "0.0.0.0:4939",
            "[::]:4939",
            "192.168.1.10:4939",
            "198.51.100.1:4919",
            "203.0.113.7:80",
            "[2001:db8::1]:4939",
            // IPv4-mapped loopback: refused, since the socket is IPv6.
            "[::ffff:127.0.0.1]:4939",
        ] {
            let error = resolve_listen_address(listen, false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("refusing to listen"), "{listen}: {error}");
            // The message names the override, so it is discoverable.
            assert!(
                error.contains(ALLOW_NON_LOOPBACK_LISTEN_ENV),
                "{listen}: {error}"
            );
        }
    }

    #[test]
    fn explicit_override_allows_non_loopback() {
        for listen in ["0.0.0.0:4939", "[::]:4939", "192.168.1.10:4939"] {
            assert!(resolve_listen_address(listen, true).is_ok(), "{listen}");
        }
    }

    #[test]
    fn invalid_listen_address_is_an_error_even_with_the_override() {
        for listen in ["not an address", "127.0.0.1", ":4939"] {
            assert!(resolve_listen_address(listen, false).is_err(), "{listen}");
            assert!(resolve_listen_address(listen, true).is_err(), "{listen}");
        }
    }

    fn socket(address: &str) -> std::net::SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    fn literal_loopback_addresses_validate_to_themselves() {
        for address in ["127.0.0.1:4939", "[::1]:4939"] {
            let validated = validate_listen_addresses(address, vec![socket(address)], false);
            assert_eq!(validated.unwrap(), vec![socket(address)], "{address}");
        }
    }

    #[test]
    fn localhost_keeps_every_loopback_address_in_order() {
        let resolved = vec![
            socket("[::1]:4939"),
            socket("127.0.0.1:4939"),
            socket("[::1]:4939"),
        ];
        let validated = validate_listen_addresses("localhost:4939", resolved, false).unwrap();
        assert_eq!(
            validated,
            vec![socket("[::1]:4939"), socket("127.0.0.1:4939")]
        );
    }

    #[test]
    fn mixed_loopback_and_non_loopback_is_refused_whole() {
        let resolved = vec![socket("127.0.0.1:4939"), socket("192.168.1.10:4939")];
        let error = validate_listen_addresses("example.test:4939", resolved.clone(), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("refusing to listen"), "{error}");
        assert!(error.contains("192.168.1.10:4939"), "{error}");
        assert!(error.contains(ALLOW_NON_LOOPBACK_LISTEN_ENV), "{error}");
        let validated = validate_listen_addresses("example.test:4939", resolved.clone(), true);
        assert_eq!(validated.unwrap(), resolved);
    }

    #[test]
    fn non_loopback_needs_the_override() {
        let resolved = vec![socket("0.0.0.0:4939"), socket("[2001:db8::1]:4939")];
        assert!(validate_listen_addresses("example.test:4939", resolved.clone(), false).is_err());
        let validated = validate_listen_addresses("example.test:4939", resolved.clone(), true);
        assert_eq!(validated.unwrap(), resolved);
    }

    #[test]
    fn empty_resolution_is_an_error_even_with_the_override() {
        for allow in [false, true] {
            let error = validate_listen_addresses("nothing.test:4939", Vec::new(), allow)
                .unwrap_err()
                .to_string();
            assert!(error.contains("resolves to no address"), "{error}");
        }
    }

    #[test]
    fn ipv6_twin_only_when_ipv4_loopback_lacks_one() {
        assert_eq!(
            ipv6_loopback_twin(&[socket("127.0.0.1:4939")]),
            Some(socket("[::1]:4939"))
        );
        for addresses in [
            vec![socket("127.0.0.1:4939"), socket("[::1]:4939")],
            vec![socket("[::1]:4939")],
            vec![socket("127.0.0.2:4939")],
            vec![socket("192.168.1.10:4939")],
        ] {
            assert_eq!(ipv6_loopback_twin(&addresses), None, "{addresses:?}");
        }
    }

    #[tokio::test]
    async fn binding_uses_the_validated_addresses_not_the_name() {
        // The name can't resolve and names another port: only the
        // already-validated address is bound.
        let listeners =
            bind_listen_addresses("does-not-resolve.invalid:4939", &[socket("127.0.0.1:0")])
                .await
                .unwrap();
        assert_eq!(listeners.len(), 1);
        let bound = listeners[0].local_addr().unwrap();
        assert_eq!(bound.ip(), socket("127.0.0.1:0").ip());
        assert_ne!(bound.port(), 4939);
    }

    #[tokio::test]
    async fn binding_nothing_or_a_taken_address_is_an_error() {
        assert!(bind_listen_addresses("127.0.0.1:0", &[]).await.is_err());
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = taken.local_addr().unwrap();
        let error = bind_listen_addresses("localhost", &[address])
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&address.to_string()), "{error}");
    }

    #[tokio::test]
    async fn host_listeners_reopen_on_the_same_port() {
        let first = bind_host_listeners("127.0.0.1:0", &[socket("127.0.0.1:0")]).await.unwrap();
        let address = first[0].local_addr().unwrap();
        drop(first);
        let again = bind_host_listeners("127.0.0.1:0", &[address]).await.unwrap();
        let _client = tokio::net::TcpStream::connect(address).await.unwrap();
        assert!(accept_any(&again).await.is_ok(), "{address}");
    }

    #[tokio::test]
    async fn accept_any_serves_every_listener() {
        let listeners = bind_listen_addresses(
            "127.0.0.1:0",
            &[socket("127.0.0.1:0"), socket("127.0.0.1:0")],
        )
        .await
        .unwrap();
        for listener in &listeners {
            let address = listener.local_addr().unwrap();
            let _client = tokio::net::TcpStream::connect(address).await.unwrap();
            assert!(accept_any(&listeners).await.is_ok(), "{address}");
        }
    }
}
