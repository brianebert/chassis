use super::*;

// --- create-app payment: pay with USDC on Stellar ---------------------
//
// Users pay their own network fee on every chain (no fee sponsorship
// yet). The UI is entirely data-driven
// off GET /create-app/payment-options, so adding a token or network later
// is a change to the constants below only - CREATE_APP_PAGE's markup/JS
// never names a specific chain or token.
//
// The wallet only signs (Stellar Wallets Kit's signTransaction does not
// submit) - chassis itself submits the signed XDR to Horizon. Horizon
// answers a resubmission of an already-applied transaction with the
// original success (confirmed live). The network applies it only once -
// its sequence number can't be reused - so the payer pays once, but
// resubmitting doesn't fail either: the only thing stopping a second
// redemption is `claim_payment_source`, which is in memory and per process. (EVM chains were dropped: their only proof
// was a public transaction hash, which anyone could redeem.)
//
// The handlers below start the Tenki sandbox the moment a payment is
// *submitted* - not once it's confirmed - then independently verify the
// actual on-chain effect (destination, asset, amount) from the chain's own
// data (Horizon's decoded operation list) in the background, rather than trusting the client's claim of
// having paid. If that verification doesn't pan out - the transaction
// fails, never mines, or has already been redeemed - the session just
// started is killed the same way a user-initiated stop is
// (kill_unpaid_create_app_session). This trades a small window of free
// compute (the time it takes verification to fail) for not making a
// paying user wait out Horizon latency before they can start working -
// a deliberate choice, not an oversight.

pub(crate) const CREATE_APP_PRICE_USD_WHOLE: u64 = 1;

// Where create-app sessions are paid, per network. Deliberately plain
// constants, not a secrets file - public receiving addresses, not
// credentials. The testnet one has no mainnet account, hence two.
// CREATE_APP_STELLAR_DESTINATION_ENV overrides either.
pub(crate) const STELLAR_PAYMENT_DESTINATION: &str = "GCLYEKS37OTHS3LIOZOUR2SNQBZVFBP6UEAEKTX6VWD6FVIQK6YZSLV3";
// Checked live 2026-12-03: exists on mainnet and trusts Circle's USDC.
pub(crate) const STELLAR_MAINNET_PAYMENT_DESTINATION: &str = "GD5U3GDC7B4FSLKOSLZ5QAOTPYBSTZIQOPN7DK6X4QUKHCCILBHNDZ5J";
pub(crate) const CREATE_APP_STELLAR_DESTINATION_ENV: &str = "BOTTOM_UP_CREATE_APP_STELLAR_DESTINATION";

/// Where this chassis's create-app sessions are paid, on its network.
pub(crate) fn create_app_destination() -> Result<&'static str> {
    static DESTINATION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let configured = DESTINATION.get_or_init(|| {
        std::env::var(CREATE_APP_STELLAR_DESTINATION_ENV)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    });
    Ok(match configured {
        Some(destination) => destination.as_str(),
        None if stellar().test_money => STELLAR_PAYMENT_DESTINATION,
        None => STELLAR_MAINNET_PAYMENT_DESTINATION,
    })
}

#[derive(Serialize)]
pub(crate) struct PaymentNetworkOption {
    pub(crate) key: &'static str,
    pub(crate) chain: &'static str,
    pub(crate) label: &'static str,
    // Where the client sends the payment - a public receiving address, not
    // a secret, so safe to hand out here. The client needs it to build the
    // payment itself.
    pub(crate) destination: &'static str,
    /// What the client signs for (Freighter's networkPassphrase).
    pub(crate) passphrase: &'static str,
    pub(crate) horizon_base: &'static str,
    pub(crate) usdc_issuer: &'static str,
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
    let networks = vec![PaymentNetworkOption {
        key: stellar().key,
        chain: "stellar",
        label: stellar().label,
        destination: create_app_destination()?,
        passphrase: stellar().passphrase,
        horizon_base: horizon_base(),
        usdc_issuer: stellar().usdc_issuer,
        tokens: &["USDC"],
    }];
    serde_json::to_vec(&PaymentOptionsResponse {
        price_usd: CREATE_APP_PRICE_USD_WHOLE,
        networks,
        chassis_wallet,
    })
    .context("encoding payment options")
}

/// Every on-chain payment `context` (e.g. `stellar:<hash>`,
/// or `stellar-xdr:<xdr>`) that has ever been
/// claimed. `stellar:<hash>` claims are also written to
/// `REDEEMED_PAYMENTS_FILE` in DATA_DIR and loaded back at startup
/// (`load_redeemed_payments`), so a restart doesn't forget them: a
/// transaction hash is unique forever, because the network never applies a
/// sequence number twice, and the whole point is to make sure it's only
/// ever redeemed once. `stellar-xdr:` claims only stop two concurrent
/// submissions of one envelope, so they stay in memory. Confirmed live this was actually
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
///
/// A durable claim is written to disk before it counts, so a failed write
/// refuses the redemption rather than risking a second one later.
pub(crate) fn claim_payment_source(context: &str) -> Result<bool> {
    let mut sources = payment_sources().lock().expect("payment source registry lock poisoned");
    if sources.contains(context) {
        return Ok(false);
    }
    if context.starts_with(DURABLE_PAYMENT_PREFIX) {
        if let Some(path) = REDEEMED_PAYMENTS_PATH.get() {
            append_redeemed_payment(path, context)?;
        }
    }
    sources.insert(context.to_string());
    Ok(true)
}

pub(crate) const REDEEMED_PAYMENTS_FILE: &str = "redeemed-payments.txt";
const DURABLE_PAYMENT_PREFIX: &str = "stellar:";
static REDEEMED_PAYMENTS_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Called once at startup: loads every payment this chassis has ever redeemed
/// from DATA_DIR, and makes later claims append to the same file.
pub(crate) fn load_redeemed_payments(data_dir: &Path) -> Result<usize> {
    let path = data_dir.join(REDEEMED_PAYMENTS_FILE);
    let recorded = read_redeemed_payments(&path)?;
    let mut sources = payment_sources().lock().expect("payment source registry lock poisoned");
    let before = sources.len();
    sources.extend(recorded);
    let loaded = sources.len() - before;
    drop(sources);
    let _ = REDEEMED_PAYMENTS_PATH.set(path);
    Ok(loaded)
}

fn read_redeemed_payments(path: &Path) -> Result<Vec<String>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    Ok(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect())
}

fn append_redeemed_payment(path: &Path, context: &str) -> Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).with_context(|| format!("opening {}", path.display()))?;
    file.write_all(format!("{context}\n").as_bytes())
        .and_then(|()| file.sync_data())
        .with_context(|| format!("recording a redeemed payment in {}", path.display()))
}

/// How long after a transaction is applied it can still be redeemed. A
/// payer's page submits its signed envelope for verification at once, and
/// chassis submits it to Horizon itself, so a genuine payment is seconds
/// old. Horizon answers a resubmitted envelope with the original success,
/// so without this an old payment could be redeemed again on any chassis that
/// hasn't seen it; this narrows that to a few minutes.
pub(crate) const PAYMENT_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// Unix seconds for Horizon's `created_at` (always `YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn horizon_time(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() != 20 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T'
        || bytes[13] != b':' || bytes[16] != b':' || bytes[19] != b'Z'
    {
        return None;
    }
    let field = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days from 1970-01-01 to the date (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

#[derive(Deserialize)]
pub(crate) struct StellarPaymentRequest {
    pub(crate) xdr: String,
}

/// Submits a signed transaction to Horizon and waits for its result.
/// Returns the hash only if Horizon says the transaction succeeded.
pub(crate) async fn submit_stellar_transaction(http: &reqwest::Client, xdr: &str) -> Result<String> {
    let submit_url = format!("{}/transactions", horizon_base());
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
        horizon_base()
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

    // Horizon answers a resubmission of an already-applied transaction with
    // its original success, so an old envelope "verifies" again. Refuse
    // anything applied too long ago to be this submission.
    let applied_at = records
        .first()
        .and_then(|op| op.get("created_at"))
        .and_then(|v| v.as_str())
        .and_then(horizon_time)
        .context("Horizon operations response missing created_at")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    if now.saturating_sub(applied_at) > PAYMENT_MAX_AGE.as_secs() {
        anyhow::bail!(
            "transaction {hash} was applied {} minutes ago, too long ago to redeem now",
            now.saturating_sub(applied_at) / 60
        );
    }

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
        serde_json::from_slice(body).bad_request("parsing stellar payment request")?;

    // Dedup on the raw signed blob itself, before anything else - Horizon
    // doesn't confirm this one succeeded until the background task below
    // runs, so this is what stops two rapid submissions of the exact same
    // signed transaction from each eagerly starting their own sandbox.
    if !claim_payment_source(&format!("stellar-xdr:{}", request.xdr))? {
        anyhow::bail!("this payment has already been submitted");
    }

    // Before the session starts: no destination, no session.
    let destination = create_app_destination()?;
    let session_id =
        start_create_app_session(store, endpoint, docs, gossip, presence_peers, provider)?;

    let xdr = request.xdr;
    let session_id_for_task = session_id.clone();
    tokio::spawn(async move {
        match verify_stellar_payment(
            destination,
            "USDC",
            stellar().usdc_issuer,
            CREATE_APP_PRICE_USD_WHOLE as f64,
            &xdr,
        )
        .await
        {
            Ok(hash) => match claim_payment_source(&format!("stellar:{hash}")) {
                Ok(true) => mark_payment_confirmed(&session_id_for_task),
                Ok(false) => kill_unpaid_create_app_session(
                    &session_id_for_task,
                    format!("transaction {hash} has already been redeemed for a different session"),
                ),
                Err(error) => kill_unpaid_create_app_session(
                    &session_id_for_task,
                    format!("couldn't record payment {hash}: {error:#}"),
                ),
            },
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
        let destination = match create_app_destination() {
            Ok(destination) => destination.to_string(),
            Err(error) => return json_error("400 Bad Request", format!("{error:#}")),
        };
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
                destination,
                created: Instant::now(),
                state: WalletRequestState::Pending,
                create_app: true,
                create_app_session: None,
                memo_hash: None,
                chassis_page: true,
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

// --- Generic payment-acceptance component (for the app creator) ---
//
// Everything above is /create-app's own fixed-price, fixed-destination
// flow. These generic siblings power `payment-widget.js` in the
// app-creator harness so a *generated* app (e.g. a shop) can accept
// payments to its own wallet for a flexible amount, reusing
// verify_stellar_payment above so the on-chain
// verification logic is identical, proven code - only the destination and
// USD amount are caller-supplied. The token/network/asset list stays
// scoped to the same USDC as /create-app, on this chassis's network,
// not an arbitrary asset a generated app could name.

#[derive(Serialize)]
pub(crate) struct GenericPaymentNetworkOption {
    pub(crate) key: &'static str,
    pub(crate) chain: &'static str,
    pub(crate) label: &'static str,
    pub(crate) usdc_issuer: &'static str,
    pub(crate) horizon_base: &'static str,
    /// What the client signs for (Freighter's networkPassphrase).
    pub(crate) passphrase: &'static str,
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
    let networks = vec![GenericPaymentNetworkOption {
        key: stellar().key,
        chain: "stellar",
        label: stellar().label,
        usdc_issuer: stellar().usdc_issuer,
        horizon_base: horizon_base(),
        passphrase: stellar().passphrase,
        tokens: &["USDC"],
    }];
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
/// Returns the signed message and the hex signature, so anyone holding the
/// signer's endpoint id can check the receipt.
pub(crate) fn sign_payment_receipt(endpoint: &Endpoint, context: &str) -> (String, String) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let message = format!("payment-receipt|{context}|{nanos}");
    let signature = endpoint.secret_key().sign(message.as_bytes());
    (message, hex::encode(signature.to_bytes()))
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
    // Older entries may also carry an `evm` address; serde ignores it.
    pub(crate) stellar: Option<String>,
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
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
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

#[derive(Serialize)]
pub(crate) struct PaymentReceiptResponse {
    pub(crate) verified: bool,
    pub(crate) chain: &'static str,
    pub(crate) network: String,
    pub(crate) destination: String,
    pub(crate) asset: &'static str,
    pub(crate) amount_usd: f64,
    pub(crate) tx_hash: String,
    /// Hex ed25519 signature by `receipt_signer` over `receipt_message`.
    pub(crate) receipt: String,
    /// `payment-receipt|stellar:<tx hash>|<unix nanos>`.
    pub(crate) receipt_message: String,
    /// The signing chassis's endpoint id: its ed25519 public key, hex.
    pub(crate) receipt_signer: String,
}

/// `POST /<app>/payment/verify/stellar/<item_id>` - the generic counterpart
/// to `handle_stellar_payment`, charging whatever `pricing/<item_id>` says
/// on the app's own document instead of /create-app's fixed constants, and
/// instead of trusting the caller's own `destination`/`min_amount` (the
/// fix for a copied page redirecting payments - see PAYMENTS.md).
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
        serde_json::from_slice(body).bad_request("parsing stellar payment request")?;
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
        stellar().usdc_issuer,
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
    if !claim_payment_source(&source)? {
        anyhow::bail!("transaction {hash} has already been redeemed elsewhere");
    }
    let (receipt_message, receipt) = sign_payment_receipt(endpoint, &source);
    Ok(PaymentReceiptResponse {
        verified: true,
        chain: "stellar",
        network: stellar().key.to_string(),
        destination: destination.to_string(),
        asset: "USDC",
        amount_usd,
        tx_hash: hash,
        receipt,
        receipt_message,
        receipt_signer: endpoint.id().to_string(),
    })
}

/// Namespace-scoped admin page at `/pricing` (`/<name>/pricing` or
/// `/documents/<ns>/pricing`) - a copy-paste-free alternative to the raw
/// curl commands in API.md's "Charging for something" pattern. Does not
/// introduce any new write path: the form's JS calls the same `/blob` +
/// `/doc/pricing/<item-id>` primitives any client already could, gated by
/// the same `can_write` check every other write already goes through -
/// this page is purely a convenience wrapper, not a new capability.
pub(crate) const PRICING_ADMIN_PAGE: &str = include_str!("pages/pricing_admin.html");

#[cfg(test)]
mod redemption_tests {
    use super::*;

    #[test]
    fn horizon_times_parse_to_unix_seconds() {
        assert_eq!(horizon_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(horizon_time("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(horizon_time("2026-11-22T03:04:05Z"), Some(1_795_316_645));
        for bad in ["", "2026-11-22 03:04:05Z", "2026-13-01T00:00:00Z", "2026-11-22T03:04:05", "x026-11-22T03:04:05Z"] {
            assert_eq!(horizon_time(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn redeemed_payments_survive_a_reload() {
        let dir = std::env::temp_dir().join(format!("chassis-redeemed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(REDEEMED_PAYMENTS_FILE);
        let _ = std::fs::remove_file(&path);
        assert!(read_redeemed_payments(&path).unwrap().is_empty());
        append_redeemed_payment(&path, "stellar:aa").unwrap();
        append_redeemed_payment(&path, "stellar:bb").unwrap();
        assert_eq!(read_redeemed_payments(&path).unwrap(), ["stellar:aa", "stellar:bb"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
