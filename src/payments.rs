use super::*;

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

pub(crate) const CREATE_APP_PRICE_USD_WHOLE: u64 = 1;
pub(crate) const USDC_DECIMALS: u32 = 6;

pub(crate) struct StellarNetworkConfig {
    pub(crate) horizon_base: &'static str,
    pub(crate) usdc_issuer: &'static str,
}

pub(crate) const STELLAR_TESTNET: StellarNetworkConfig = StellarNetworkConfig {
    horizon_base: "https://horizon-testnet.stellar.org",
    usdc_issuer: "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
};
// Where to be paid. Deliberately a plain constant, not a secrets file -
// these are public receiving addresses, not credentials.
pub(crate) const STELLAR_PAYMENT_DESTINATION: &str = "GCLYEKS37OTHS3LIOZOUR2SNQBZVFBP6UEAEKTX6VWD6FVIQK6YZSLV3";

pub(crate) struct EvmNetworkConfig {
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    pub(crate) chain_id_hex: &'static str,
    pub(crate) rpc_url: &'static str,
    pub(crate) usdc_contract: &'static str,
}

pub(crate) const EVM_NETWORKS: &[EvmNetworkConfig] = &[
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
pub(crate) const EVM_PAYMENT_DESTINATION: &str = "0xDA4F8bed3c0BD6a18Fe7Da8b22b3664C7f2ccfa1";

#[derive(Serialize)]
pub(crate) struct PaymentNetworkOption {
    pub(crate) key: &'static str,
    pub(crate) chain: &'static str,
    pub(crate) label: &'static str,
    // Where the client sends the payment - public receiving addresses, not
    // secrets, so safe to hand out here. The client needs these to build
    // (Stellar) or encode (EVM) the payment itself.
    pub(crate) destination: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chain_id_hex: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usdc_issuer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usdc_contract: Option<&'static str>,
    pub(crate) tokens: &'static [&'static str],
}

#[derive(Serialize)]
pub(crate) struct PaymentOptionsResponse {
    pub(crate) price_usd: u64,
    pub(crate) networks: Vec<PaymentNetworkOption>,
    /// This chassis's own wallet can pay (see `handle_create_app_wallet`).
    pub(crate) chassis_wallet: bool,
}

pub(crate) fn handle_payment_options(chassis_wallet: bool) -> Result<Vec<u8>> {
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
pub(crate) fn payment_sources() -> &'static StdMutex<HashSet<String>> {
    static REGISTRY: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashSet::new()))
}

/// Atomically checks whether `context` has already been redeemed and, if
/// not, claims it - true means this is the first time, false means it was
/// already spent.
pub(crate) fn claim_payment_source(context: &str) -> bool {
    payment_sources()
        .lock()
        .expect("payment source registry lock poisoned")
        .insert(context.to_string())
}

#[derive(Deserialize)]
pub(crate) struct StellarPaymentRequest {
    pub(crate) xdr: String,
}

#[derive(Deserialize)]
pub(crate) struct EvmPaymentRequest {
    pub(crate) network: String,
    pub(crate) tx_hash: String,
}

/// Submits a signed transaction to Horizon and waits for its result.
/// Returns the hash only if Horizon says the transaction succeeded.
pub(crate) async fn submit_stellar_transaction(http: &reqwest::Client, xdr: &str) -> Result<String> {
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
pub(crate) async fn verify_stellar_payment(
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

pub(crate) async fn handle_stellar_payment(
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
pub(crate) fn handle_create_app_wallet(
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
pub(crate) async fn verify_evm_payment(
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

pub(crate) async fn handle_evm_payment(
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
pub(crate) struct GenericPaymentNetworkOption {
    pub(crate) key: &'static str,
    pub(crate) chain: &'static str,
    pub(crate) label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chain_id_hex: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usdc_issuer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usdc_contract: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) horizon_base: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rpc_url: Option<&'static str>,
    pub(crate) tokens: &'static [&'static str],
}

#[derive(Serialize)]
pub(crate) struct GenericPaymentNetworksResponse {
    pub(crate) networks: Vec<GenericPaymentNetworkOption>,
}

/// `GET /payment/networks` - like `GET /create-app/payment-options` but
/// with no destination or price baked in (those are the caller's own, per
/// use), so any generated app's `payment-widget.js` can build a transaction
/// without hardcoding a chain, issuer, or contract address.
pub(crate) fn handle_payment_networks() -> Result<Vec<u8>> {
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
pub(crate) fn sign_payment_receipt(endpoint: &Endpoint, context: &str) -> String {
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
pub(crate) struct PricingEntry {
    // Shown on the chassis wallet's approval page.
    #[serde(default)]
    pub(crate) description: Option<String>,
    pub(crate) amount_usd: f64,
    pub(crate) destination: PricingDestination,
}

#[derive(Deserialize, Default)]
pub(crate) struct PricingDestination {
    pub(crate) stellar: Option<String>,
    pub(crate) evm: Option<String>,
}

/// Reads and parses `pricing/<item_id>` from `namespace_text`'s own
/// document - the server-side source of truth for a generic payment's
/// amount and destination, mirroring how `handle_generic_doc_list` reads
/// any other doc key. Deliberately bounded to the document's own synced
/// state via `ensure_local` (an on-demand fetch, same as every other
/// generic doc read) rather than requiring the item to already be local.
pub(crate) async fn read_pricing_entry(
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
pub(crate) struct GenericStellarPaymentRequest {
    pub(crate) xdr: String,
    #[serde(default)]
    pub(crate) destination: Option<String>,
    #[serde(default)]
    pub(crate) min_amount: Option<f64>,
}

#[derive(Deserialize)]
pub(crate) struct GenericEvmPaymentRequest {
    pub(crate) network: String,
    pub(crate) tx_hash: String,
    #[serde(default)]
    pub(crate) destination: Option<String>,
    #[serde(default)]
    pub(crate) min_amount: Option<f64>,
}

#[derive(Serialize)]
pub(crate) struct PaymentReceiptResponse {
    pub(crate) verified: bool,
    pub(crate) chain: &'static str,
    pub(crate) network: String,
    pub(crate) destination: String,
    pub(crate) asset: &'static str,
    pub(crate) amount_usd: f64,
    pub(crate) tx_hash: String,
    pub(crate) receipt: String,
}

/// `POST /<app>/payment/verify/stellar/<item_id>` - the generic counterpart
/// to `handle_stellar_payment`, charging whatever `pricing/<item_id>` says
/// on the app's own document instead of /create-app's fixed constants, and
/// instead of trusting the caller's own `destination`/`min_amount` (the
/// real security fix - see [[project_payment_destination_spoofing_todo]]).
pub(crate) async fn handle_generic_stellar_payment(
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
pub(crate) fn stellar_payment_receipt(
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
pub(crate) async fn handle_generic_evm_payment(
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
pub(crate) const PRICING_ADMIN_PAGE: &str = include_str!("pages/pricing_admin.html");
