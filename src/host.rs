use super::*;

/// `<app>.localhost` resolves to both 127.0.0.1 and ::1, and browsers try
/// ::1 first - with only the IPv4 socket open, every per-app origin pays a
/// connection-refused fallback (and some clients don't fall back at all; the
/// iroh-live spike's viewer failed at `localhost` but worked at
/// `127.0.0.1`). So with per-app origins on, an IPv4-loopback listen address
/// also gets an IPv6-loopback twin on the same port. Best-effort: a host
/// without IPv6 just keeps the IPv4 socket.
pub(crate) async fn bind_ipv6_loopback_twin(listen: &str) -> Option<tokio::net::TcpListener> {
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

pub(crate) async fn accept_either(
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

pub(crate) async fn serve_empty_host_until_ctrl_c(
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
