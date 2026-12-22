use super::*;

pub(crate) fn json_body(value: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&value).unwrap_or_default()
}

pub(crate) fn json_error(status: &'static str, message: impl std::fmt::Display) -> (&'static str, Vec<u8>) {
    (status, json_body(serde_json::json!({ "error": message.to_string() })))
}

/// `/<app>/wallet/...` on an app's own origin: availability, creating a pay
/// request for one of this app's own pricing entries, and polling it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_app_wallet_request(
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
    body: &[u8],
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
                "networks": [stellar().key],
                // Pay requests may carry `memo_hash` (older chassis ignore it).
                "memo_hash": true,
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
            _ => json_error("404 Not Found", "no such pay request (they expire after 15 minutes, and don't survive chassis restarting or switching networks)"),
        };
    }
    if let Some(item_id) = document_path.strip_prefix("/wallet/pay/") {
        if method != "POST" {
            return json_error("405 Method Not Allowed", "POST only");
        }
        if let Some(refusal) = pay_network_refusal(body) {
            return json_error("409 Conflict", refusal);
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
        let memo_hash = match pay_request_memo_hash(body) {
            Ok(memo_hash) => memo_hash,
            Err(error) => return json_error("400 Bad Request", error),
        };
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
                memo_hash,
                chassis_page: false,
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

/// Why a pay request can't go ahead on this network, if it can't. The
/// payment widget sends the network its page loaded with; a page loaded
/// before the owner switched networks is refused instead of paying on a
/// network its user didn't see. Requests without `network` (older widgets,
/// hand-written pages) are still served.
/// The optional `memo_hash` of an app's pay request: 64 hex digits, put on
/// the transaction as a hash memo.
fn pay_request_memo_hash(body: &[u8]) -> Result<Option<[u8; 32]>, String> {
    let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    match request.get("memo_hash") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => {
            let mut memo = [0u8; 32];
            hex::decode_to_slice(text, &mut memo)
                .map_err(|_| "memo_hash must be 64 hex digits (32 bytes)".to_string())?;
            Ok(Some(memo))
        }
        Some(_) => Err("memo_hash must be a string of 64 hex digits".to_string()),
    }
}

pub(crate) fn pay_network_refusal(body: &[u8]) -> Option<String> {
    if NETWORK_SWITCHING.load(Ordering::Relaxed) {
        return Some("this chassis is restarting onto another network; reload the page to pay".to_string());
    }
    let request: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let sent = request.get("network").and_then(|v| v.as_str())?;
    (sent != stellar().key).then(|| {
        format!("this chassis switched to {}; reload the page to pay", stellar().label)
    })
}

pub(crate) struct WalletOriginResponse {
    pub(crate) status: &'static str,
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
}

impl WalletOriginResponse {
    pub(crate) fn json(status: &'static str, value: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: json_body(value),
        }
    }
    pub(crate) fn error(status: &'static str, message: impl std::fmt::Display) -> Self {
        Self::json(status, serde_json::json!({ "error": message.to_string() }))
    }
}

/// Everything on http://wallet.localhost:<port>/: the wallet page, the
/// approval page, and their API. Every API call is a POST that must carry
/// this exact origin, so neither another site nor an app can drive it.
pub(crate) async fn handle_wallet_origin_request(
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

/// The picker choice this chassis runs on now.
pub(crate) fn current_wallet_network_name() -> String {
    if !stellar().test_money {
        return WALLET_MAINNET.name.to_string();
    }
    bitcoin_network().map(|net| net.name.to_string()).unwrap_or_else(|_| stellar().name.to_string())
}

/// GET-like with no `network`: what this chassis runs on, what's saved for
/// the next start, and the choices. With `network` (mainnet, testnet4 or
/// regtest): saves it and, under launchd or systemd, restarts chassis onto
/// it. Mainnet needs `real_money: true`, which the page sends only after
/// the owner confirms.
fn wallet_network(config: &WalletConfig, request: &serde_json::Value) -> Result<serde_json::Value> {
    let supervisor = self_restart_supervisor();
    let saved = read_saved_wallet_network(&config.dir);
    let current = current_wallet_network_name();
    let describe = |net: &WalletNetwork| {
        serde_json::json!({
            "name": net.name,
            "label": net.label,
            "stellar_key": net.stellar.key,
            "stellar_label": net.stellar.label,
            "bitcoin": net.bitcoin,
            "test_money": net.stellar.test_money,
            "bitcoin_note": bitcoin_rpc_url_note(),
        })
    };
    let Some(wanted) = request.get("network").and_then(|v| v.as_str()) else {
        return Ok(serde_json::json!({
            "network": current,
            "stellar_key": stellar().key,
            "source": stellar_network_source().as_str(),
            "saved": saved.map(|net| net.name),
            "can_restart": supervisor.is_some(),
            "choices": WALLET_NETWORKS.iter().map(describe).collect::<Vec<_>>(),
        }));
    };
    let target = wallet_network_named(wanted)
        .filter(|net| net.name == wanted.trim())
        .with_context(|| format!("{wanted:?} is not a network: pick mainnet, testnet4 or regtest"))?;
    if !target.stellar.test_money && request.get("real_money").and_then(|v| v.as_bool()) != Some(true) {
        anyhow::bail!("switching to mainnet needs confirming that this wallet will hold real money");
    }
    save_wallet_network(&config.dir, &target)?;
    println!("network switch: the wallet page saved {} for the next start", target.name);
    let switching = target.name != current;
    let restarting = switching && supervisor.is_some();
    if restarting {
        // After this response has gone out.
        let name = target.name;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            request_network_switch_restart(name);
        });
    }
    Ok(serde_json::json!({
        "saved": target.name,
        "switching": switching,
        "restarting": restarting,
    }))
}

pub(crate) async fn wallet_api(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    route: &str,
    request: &serde_json::Value,
) -> Result<serde_json::Value> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("building HTTP client")?;
    if NETWORK_SWITCHING.load(Ordering::Relaxed) && !matches!(route, "status" | "network") {
        anyhow::bail!("chassis is restarting onto another network; try again in a moment");
    }
    match route {
        "network" => wallet_network(config, request),
        "status" => {
            if !wallet_exists(config) {
                return Ok(serde_json::json!({
                    "exists": false,
                    "network": stellar().key,
                    "network_label": stellar().label,
                    "test_money": stellar().test_money,
                }));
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
                "network": stellar().key,
                "network_label": stellar().label,
                "test_money": stellar().test_money,
                "account_id": account_id,
                "funded": if horizon_error.is_some() { serde_json::Value::Null } else { ledger.is_some().into() },
                "horizon_error": horizon_error,
                "xlm_balance": ledger.and_then(xlm_balance),
                "usdc_balance": ledger.and_then(usdc_balance),
                "usdc_issuer": stellar().usdc_issuer,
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
                // New words have no history before now; restored ones go
                // back to the date given, or to block 1.
                let birthday = if route == "create" {
                    Some(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
                } else {
                    request.get("since").and_then(|v| v.as_u64())
                };
                store_new_wallet(config, seed).await?;
                save_wallet_birthday(config, birthday)?;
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
        "bitcoin" => {
            let seed = load_wallet_seed(config).await?;
            let mut status = bitcoin_status(&seed).await?;
            status["bitcoind"] = bitcoind_summary(endpoint.id());
            Ok(status)
        }
        "bitcoin/bitcoind" => {
            if request.as_object().is_none_or(|fields| fields.is_empty()) {
                Ok(bitcoind_summary(endpoint.id()))
            } else {
                set_bitcoind(endpoint.id(), request).await
            }
        }
        "bitcoin/birthday" => {
            let since = request.get("since").and_then(|v| v.as_u64()).context("pick the date this wallet was first used")?;
            set_bitcoin_birthday(config, since).await
        }
        "send" => {
            let destination = request.get("destination").and_then(|v| v.as_str()).unwrap_or_default();
            // `asset` is "XLM" (the default) or "USDC"; the amount is `amount`,
            // or `xlm` as before for XLM.
            let asset = request.get("asset").and_then(|v| v.as_str()).unwrap_or("XLM");
            let amount = request
                .get("amount")
                .or_else(|| if asset == "XLM" { request.get("xlm") } else { None })
                .and_then(|v| v.as_f64());
            let memo = request.get("memo").and_then(|v| v.as_str());
            if !stellar().test_money && request.get("real_money").and_then(|v| v.as_bool()) != Some(true) {
                anyhow::bail!("sending on mainnet needs confirming");
            }
            match asset {
                "XLM" => {
                    let amount = amount.context("enter an amount of XLM")?;
                    let seed = load_wallet_seed(config).await?;
                    send_xlm(&http, &seed, destination, wallet::to_stroops(amount)?, memo).await
                }
                "USDC" => {
                    let amount = amount.context("enter an amount of USDC")?;
                    let seed = load_wallet_seed(config).await?;
                    send_usdc(&http, &seed, destination, wallet::to_stroops(amount)?, memo).await
                }
                other => anyhow::bail!("can't send {other}: pick XLM or USDC"),
            }
        }
        "bitcoin/send" => {
            let to = request.get("address").and_then(|v| v.as_str()).unwrap_or_default();
            let sats = request.get("sats").and_then(|v| v.as_u64()).context("enter a whole number of sats")?;
            let fee_rate = request.get("fee_rate").and_then(|v| v.as_f64());
            let seed = load_wallet_seed(config).await?;
            bitcoin_send(&seed, to, sats, fee_rate).await
        }
        "swap/list" => Ok(swap_list(endpoint, config)),
        // Offer and accept move money in several steps (Stellar escrow,
        // bitcoin lock) and can outlast the HTTP request, which the host
        // cancels after HOST_REQUEST_TIMEOUT. So they run as their own
        // tasks, which finish (and save the swap) whatever happens to the
        // request; the page sees the outcome in the swap list.
        "swap/offer" => {
            let peer = request.get("peer").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let btc_sats = request.get("btc_sats").and_then(|v| v.as_u64()).context("enter the bitcoin amount in sats")?;
            let usdc = request.get("usdc").and_then(|v| v.as_f64()).context("enter the USDC amount")?;
            let usdc_stroops = wallet::to_stroops(usdc)?;
            let window = match request.get("window_secs") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_u64().context("window_secs must be a whole number of seconds")?),
            };
            let endpoint = endpoint.clone();
            swap_task(tokio::spawn(async move { swap_offer(&endpoint, config, &peer, btc_sats, usdc_stroops, window).await })).await
        }
        "swap/accept" => {
            let id = request.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let endpoint = endpoint.clone();
            swap_task(tokio::spawn(async move { swap_accept(&endpoint, config, &id).await })).await
        }
        "swap/request" => {
            let peer = request.get("peer").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let btc_sats = request.get("btc_sats").and_then(|v| v.as_u64()).context("enter the bitcoin amount in sats")?;
            let usdc = request.get("usdc").and_then(|v| v.as_f64()).context("enter the USDC amount")?;
            let usdc_stroops = wallet::to_stroops(usdc)?;
            let window = match request.get("window_secs") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_u64().context("window_secs must be a whole number of seconds")?),
            };
            swap_request(endpoint, config, &peer, btc_sats, usdc_stroops, window).await
        }
        "swap/quote" => {
            let id = request.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let endpoint = endpoint.clone();
            swap_task(tokio::spawn(async move { swap_quote(&endpoint, config, &id).await })).await
        }
        "swap/decline" => swap_decline(endpoint, config, request.get("id").and_then(|v| v.as_str()).unwrap_or_default()).await,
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
                .context("no such pay request (they expire after 15 minutes, and don't survive chassis restarting or switching networks)")?;
            // /create-app is chassis's own page, not an app, so it needs no
            // standing permission - only the per-payment approval.
            let connected = request_snapshot.chassis_page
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
                    value["memo_hash"] = request_snapshot.memo_hash.map(hex::encode).into();
                    value["connected"] = connected.into();
                    value["wallet_exists"] = wallet_exists(config).into();
                    // The approval page says which network the money is on.
                    value["network_label"] = stellar().label.into();
                    value["test_money"] = stellar().test_money.into();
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

/// Waits a while for a swap task; past that, tells the page it's still
/// running (it keeps going regardless).
async fn swap_task(task: tokio::task::JoinHandle<Result<serde_json::Value>>) -> Result<serde_json::Value> {
    match tokio::time::timeout(Duration::from_secs(20), task).await {
        Ok(Ok(result)) => result,
        Ok(Err(join_error)) => anyhow::bail!("the swap task stopped: {join_error}"),
        Err(_) => Ok(serde_json::json!({ "pending": true, "note": "still working; the swap list shows the outcome" })),
    }
}

/// http://wallet.localhost:<port>/ (the wallet itself) and /approve/<id>
/// (one app's pay request, opened as a popup by payment-widget.js). Every
/// app-supplied string is rendered with textContent, never as HTML.
pub(crate) const WALLET_PAGE: &str = include_str!("pages/wallet.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pay_requests_from_a_page_on_the_old_network_are_refused() {
        // Tests run on the default network, testnet.
        assert_eq!(stellar().key, "stellar-testnet");
        assert!(pay_network_refusal(br#"{"network":"stellar-testnet"}"#).is_none());
        assert!(pay_network_refusal(b"{}").is_none());
        assert!(pay_network_refusal(b"").is_none());
        let refusal = pay_network_refusal(br#"{"network":"stellar-mainnet"}"#).unwrap();
        assert!(refusal.contains("switched to Stellar testnet"), "{refusal}");
    }

    #[test]
    fn mainnet_needs_confirming() {
        let dir = std::env::temp_dir().join(format!("chassis-network-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = WalletConfig { dir: dir.clone(), key_store: WalletKeyStore::File };
        let error = wallet_network(&config, &serde_json::json!({ "network": "mainnet" })).unwrap_err();
        assert!(format!("{error:#}").contains("real money"));
        assert_eq!(read_saved_wallet_network(&dir), None);
        assert!(wallet_network(&config, &serde_json::json!({ "network": "pubnet" })).is_err());
        // Only the picker's own names, not v15's old "testnet".
        assert!(wallet_network(&config, &serde_json::json!({ "network": "testnet" })).is_err());
        // Testnet4 is what tests run on, so saving it switches nothing and
        // restarts nothing.
        let saved = wallet_network(&config, &serde_json::json!({ "network": "testnet4" })).unwrap();
        assert_eq!(saved["switching"], false);
        assert_eq!(saved["restarting"], false);
        assert_eq!(read_saved_wallet_network(&dir), Some(WALLET_TESTNET4));
        let current = wallet_network(&config, &serde_json::json!({})).unwrap();
        assert_eq!(current["network"], "testnet4");
        assert_eq!(current["saved"], "testnet4");
        let names: Vec<_> = current["choices"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["mainnet", "testnet4", "regtest"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pay_request_memo_hash_parses() {
        assert_eq!(super::pay_request_memo_hash(b"{}"), Ok(None));
        assert_eq!(super::pay_request_memo_hash(b""), Ok(None));
        assert_eq!(super::pay_request_memo_hash(br#"{"memo_hash":null}"#), Ok(None));
        let hex = "ab".repeat(32);
        let body = format!(r#"{{"memo_hash":"{hex}","network":"testnet"}}"#);
        assert_eq!(super::pay_request_memo_hash(body.as_bytes()), Ok(Some([0xab; 32])));
        assert_eq!(super::pay_request_memo_hash(format!(r#"{{"memo_hash":"{}"}}"#, "AB".repeat(32)).as_bytes()), Ok(Some([0xab; 32])));
        assert!(super::pay_request_memo_hash(br#"{"memo_hash":"abcd"}"#).is_err());
        assert!(super::pay_request_memo_hash(format!(r#"{{"memo_hash":"{}"}}"#, "zz".repeat(32)).as_bytes()).is_err());
        assert!(super::pay_request_memo_hash(format!(r#"{{"memo_hash":"{}"}}"#, "ab".repeat(33)).as_bytes()).is_err());
        assert!(super::pay_request_memo_hash(br#"{"memo_hash":12}"#).is_err());
    }
}
