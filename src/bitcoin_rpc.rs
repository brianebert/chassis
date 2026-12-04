use super::*;

// ---------------------------------------------------------------------
// bitcoind JSON-RPC, for networks with no public Esplora server (regtest)
// ---------------------------------------------------------------------
//
// BOTTOM_UP_BITCOIN_RPC_URL (e.g. http://127.0.0.1:18443, regtest's default port) picks this
// backend over Esplora. BOTTOM_UP_BITCOIN_RPC_AUTH_FILE names a file holding
// `user:password` - the same shape as bitcoind's own .cookie file, which
// works as is - so the credential never sits in chassis.conf, a plist or a
// log line. Only the calls the wallet and swaps need, over chassis's own
// reqwest client; batched where a sync would otherwise make one round trip
// per block.
//
// Or over iroh: BOTTOM_UP_BITCOIN_RPC_PEER names another chassis that serves
// a bitcoind for this chassis's network (BOTTOM_UP_BITCOIN_RPC_SERVE), so a
// chassis with no route to that bitcoind - no VPN, no open port - still gets
// a full backend. Each request names its network. A serving chassis can
// serve several networks, each from its own bitcoind and each with its own
// access list; it keeps the credentials and forwards only the read and
// broadcast calls below; everything else (wallet calls, stop, generate...)
// is refused. See SWAPS.md.

use bdk_wallet::bitcoin::{consensus::encode::deserialize_hex, Block, BlockHash, OutPoint, Transaction, Txid};

pub(crate) const BITCOIN_RPC_URL_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_URL";
pub(crate) const BITCOIN_RPC_AUTH_FILE_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_AUTH_FILE";
pub(crate) const BITCOIN_RPC_PEER_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_PEER";
pub(crate) const BITCOIN_RPC_SERVE_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_SERVE";
/// Version 2: each request names its network (`{"network", "request"}`).
pub(crate) const BITCOIN_RPC_ALPN: &[u8] = b"chassis/bitcoin-rpc/2";
/// Version 1, still served for chassis built before version 2: a bare
/// JSON-RPC body, taken to be for the serving chassis's own network.
pub(crate) const BITCOIN_RPC_V1_ALPN: &[u8] = b"chassis/bitcoin-rpc/1";
const RPC_BATCH: usize = 50;
/// Smaller over iroh, so one reply of whole blocks stays well under the cap.
const RPC_IROH_BATCH: usize = 10;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const RPC_IROH_TIMEOUT: Duration = Duration::from_secs(120);
/// The only calls a serving chassis forwards: what the wallet and swaps use.
pub(crate) const RPC_SERVED_METHODS: &[&str] = &[
    "getblockchaininfo",
    "getblockhash",
    "getblock",
    "getrawtransaction",
    "getrawmempool",
    "estimatesmartfee",
    "sendrawtransaction",
];
const RPC_REQUEST_MAX: usize = 4 * 1024 * 1024;
const RPC_REPLY_MAX: usize = 64 * 1024 * 1024;
const RPC_SERVE_BATCH_MAX: usize = 100;
const RPC_SERVE_PER_PEER_PER_MINUTE: u32 = 1200;
const RPC_SERVE_CONCURRENCY: usize = 4;

static RPC_ENDPOINT: OnceLock<Endpoint> = OnceLock::new();

/// Called once at startup, so the iroh transport can dial out.
pub(crate) fn set_bitcoin_rpc_endpoint(endpoint: &Endpoint) {
    let _ = RPC_ENDPOINT.set(endpoint.clone());
}

#[derive(Clone)]
enum RpcTransport {
    Http { url: String, user: String, password: String, http: reqwest::Client },
    Iroh { peer: EndpointId, network: &'static str },
}

#[derive(Clone)]
pub(crate) struct BitcoinRpc {
    transport: RpcTransport,
}

impl std::fmt::Debug for BitcoinRpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.transport {
            RpcTransport::Http { url, .. } => f.debug_struct("BitcoinRpc").field("url", url).finish_non_exhaustive(),
            RpcTransport::Iroh { peer, network } => {
                f.debug_struct("BitcoinRpc").field("peer", &peer.fmt_short().to_string()).field("network", network).finish()
            }
        }
    }
}

impl BitcoinRpc {
    /// The configured bitcoind: BOTTOM_UP_BITCOIN_RPC_URL directly, or
    /// BOTTOM_UP_BITCOIN_RPC_PEER through another chassis over iroh.
    pub(crate) fn from_settings() -> Result<Option<Self>> {
        let url = std::env::var(BITCOIN_RPC_URL_ENV).ok().filter(|u| !u.trim().is_empty());
        let peer = std::env::var(BITCOIN_RPC_PEER_ENV).ok().filter(|p| !p.trim().is_empty());
        if url.is_some() && peer.is_some() {
            anyhow::bail!("set {BITCOIN_RPC_URL_ENV} or {BITCOIN_RPC_PEER_ENV}, not both");
        }
        if let Some(peer) = peer {
            let peer: EndpointId = peer.trim().parse().with_context(|| format!("{BITCOIN_RPC_PEER_ENV} isn't a chassis endpoint id"))?;
            let network = bitcoin_network()?.name;
            return Ok(Some(Self { transport: RpcTransport::Iroh { peer, network } }));
        }
        let Some(url) = url else {
            return Ok(None);
        };
        let path = std::env::var(BITCOIN_RPC_AUTH_FILE_ENV).ok().filter(|p| !p.trim().is_empty());
        Self::http(&url, path.as_deref(), BITCOIN_RPC_URL_ENV, BITCOIN_RPC_AUTH_FILE_ENV).map(Some)
    }

    /// A direct client for `url`, with `user:password` (or bitcoind's
    /// .cookie) read from `auth_path`; the env names are for error messages.
    fn http(url: &str, auth_path: Option<&str>, url_env: &str, auth_env: &str) -> Result<Self> {
        let path = auth_path.with_context(|| format!("{url_env} is set, so {auth_env} must name a file holding user:password"))?;
        let auth = std::fs::read_to_string(path).with_context(|| format!("reading {auth_env} ({path})"))?;
        let (user, password) = auth
            .trim()
            .split_once(':')
            .with_context(|| format!("{path} must hold user:password"))?;
        let http = reqwest::Client::builder().timeout(RPC_TIMEOUT).build().context("building the bitcoind client")?;
        Ok(Self {
            transport: RpcTransport::Http { url: url.trim().to_string(), user: user.to_string(), password: password.to_string(), http },
        })
    }

    /// A direct bitcoind client for tests against a local node.
    #[cfg(test)]
    pub(crate) fn http_for_test(url: &str, user: &str, password: &str) -> Self {
        let http = reqwest::Client::builder().timeout(RPC_TIMEOUT).build().unwrap();
        Self { transport: RpcTransport::Http { url: url.to_string(), user: user.to_string(), password: password.to_string(), http } }
    }

    fn batch_size(&self) -> usize {
        match self.transport {
            RpcTransport::Http { .. } => RPC_BATCH,
            RpcTransport::Iroh { .. } => RPC_IROH_BATCH,
        }
    }

    async fn post(&self, body: serde_json::Value) -> Result<serde_json::Value> {
        let (url, user, password, http) = match &self.transport {
            RpcTransport::Http { url, user, password, http } => (url, user, password, http),
            RpcTransport::Iroh { peer, network } => return post_over_iroh(*peer, network, &body).await,
        };
        let response = http
            .post(url)
            .basic_auth(user, Some(password))
            .json(&body)
            .send()
            .await
            .context("reaching bitcoind")?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!("bitcoind refused the credentials in {BITCOIN_RPC_AUTH_FILE_ENV}");
        }
        // bitcoind answers RPC errors with 500 and a JSON body; keep it.
        response.json().await.with_context(|| format!("bitcoind answered {status} with no JSON"))
    }

    fn result(reply: serde_json::Value) -> Result<serde_json::Value> {
        if !reply["error"].is_null() {
            anyhow::bail!(
                "bitcoind: {} (code {})",
                reply["error"]["message"].as_str().unwrap_or("error"),
                reply["error"]["code"]
            );
        }
        Ok(reply["result"].clone())
    }

    pub(crate) async fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        let reply = self.post(serde_json::json!({ "jsonrpc": "1.0", "id": 0, "method": method, "params": params })).await?;
        Self::result(reply).with_context(|| format!("{method}"))
    }

    /// Several calls in one request; results in the same order.
    pub(crate) async fn batch(&self, calls: &[(&str, serde_json::Value)]) -> Result<Vec<serde_json::Value>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let body: Vec<_> = calls
            .iter()
            .enumerate()
            .map(|(id, (method, params))| serde_json::json!({ "jsonrpc": "1.0", "id": id, "method": method, "params": params }))
            .collect();
        let replies = self.post(serde_json::Value::Array(body)).await?;
        let mut replies = replies.as_array().cloned().context("bitcoind didn't answer the batch with a list")?;
        replies.sort_by_key(|r| r["id"].as_u64().unwrap_or(u64::MAX));
        if replies.len() != calls.len() {
            anyhow::bail!("bitcoind answered {} of {} batched calls", replies.len(), calls.len());
        }
        replies.into_iter().zip(calls).map(|(reply, (method, _))| Self::result(reply).with_context(|| method.to_string())).collect()
    }

    pub(crate) async fn chain(&self) -> Result<String> {
        Ok(self.call("getblockchaininfo", serde_json::json!([])).await?["chain"].as_str().unwrap_or_default().to_string())
    }

    /// Tip height and the tip's median time past (what absolute time locks
    /// are checked against).
    pub(crate) async fn tip(&self) -> Result<(u32, u64)> {
        let info = self.call("getblockchaininfo", serde_json::json!([])).await?;
        Ok((info["blocks"].as_u64().unwrap_or(0) as u32, info["mediantime"].as_u64().unwrap_or(0)))
    }

    /// Blocks `from..=to` in order, fetched in batches.
    pub(crate) async fn blocks(&self, from: u32, to: u32) -> Result<Vec<(u32, Block)>> {
        let mut blocks = Vec::new();
        let mut height = from;
        while height <= to {
            let last = (height + self.batch_size() as u32 - 1).min(to);
            let hash_calls: Vec<_> = (height..=last).map(|h| ("getblockhash", serde_json::json!([h]))).collect();
            let hashes = self.batch(&hash_calls).await?;
            let block_calls: Vec<_> = hashes.iter().map(|hash| ("getblock", serde_json::json!([hash, 0]))).collect();
            for (offset, raw) in self.batch(&block_calls).await?.into_iter().enumerate() {
                let block: Block = deserialize_hex(raw.as_str().context("getblock didn't return hex")?).context("decoding a block")?;
                blocks.push((height + offset as u32, block));
            }
            height = last + 1;
        }
        Ok(blocks)
    }

    pub(crate) async fn block_hash(&self, height: u32) -> Result<BlockHash> {
        let hash = self.call("getblockhash", serde_json::json!([height])).await?;
        hash.as_str().context("getblockhash didn't return a hash")?.parse().context("parsing a block hash")
    }

    /// Every transaction in the mempool.
    pub(crate) async fn mempool(&self) -> Result<Vec<Transaction>> {
        let txids = self.call("getrawmempool", serde_json::json!([])).await?;
        let txids: Vec<String> = serde_json::from_value(txids).context("getrawmempool")?;
        let mut txs = Vec::new();
        for chunk in txids.chunks(self.batch_size()) {
            let calls: Vec<_> = chunk.iter().map(|txid| ("getrawtransaction", serde_json::json!([txid, false]))).collect();
            // A transaction can leave the mempool between the two calls.
            let body: Vec<_> = calls
                .iter()
                .enumerate()
                .map(|(id, (method, params))| serde_json::json!({ "jsonrpc": "1.0", "id": id, "method": method, "params": params }))
                .collect();
            let replies = self.post(serde_json::Value::Array(body)).await?;
            for reply in replies.as_array().into_iter().flatten() {
                if let Some(hex) = reply["result"].as_str() {
                    txs.push(deserialize_hex(hex).context("decoding a mempool transaction")?);
                }
            }
        }
        Ok(txs)
    }

    /// A transaction and its confirmations (0 = in the mempool), if bitcoind
    /// knows it (txindex, or the mempool).
    pub(crate) async fn transaction(&self, txid: &Txid) -> Result<Option<(Transaction, u32)>> {
        let reply = self
            .post(serde_json::json!({ "jsonrpc": "1.0", "id": 0, "method": "getrawtransaction", "params": [txid.to_string(), true] }))
            .await?;
        if reply["error"]["code"].as_i64() == Some(-5) {
            return Ok(None); // no such transaction
        }
        let result = Self::result(reply)?;
        let tx = deserialize_hex(result["hex"].as_str().context("getrawtransaction has no hex")?).context("decoding a transaction")?;
        Ok(Some((tx, result["confirmations"].as_u64().unwrap_or(0) as u32)))
    }

    pub(crate) async fn broadcast(&self, tx: &Transaction) -> Result<Txid> {
        let hex = bdk_wallet::bitcoin::consensus::encode::serialize_hex(tx);
        let txid = self.call("sendrawtransaction", serde_json::json!([hex])).await?;
        txid.as_str().context("sendrawtransaction didn't return a txid")?.parse().context("parsing a txid")
    }

    /// Fee rate in sat/vB for confirmation within `blocks`, if bitcoind has
    /// an estimate (regtest usually doesn't).
    pub(crate) async fn fee_rate(&self, blocks: u16) -> Option<f64> {
        let estimate = self.call("estimatesmartfee", serde_json::json!([blocks])).await.ok()?;
        estimate["feerate"].as_f64().map(|btc_per_kvb| btc_per_kvb * 100_000.0)
    }

    /// The transaction spending `outpoint`, looking in the mempool and then
    /// in blocks from `from_height` on.
    pub(crate) async fn spender(&self, outpoint: &OutPoint, from_height: u32) -> Result<Option<Transaction>> {
        let spends = |tx: &Transaction| tx.input.iter().any(|input| input.previous_output == *outpoint);
        if let Some(tx) = self.mempool().await?.into_iter().find(spends) {
            return Ok(Some(tx));
        }
        let (tip, _) = self.tip().await?;
        if from_height > tip {
            return Ok(None);
        }
        for (_, block) in self.blocks(from_height, tip).await? {
            if let Some(tx) = block.txdata.into_iter().find(spends) {
                return Ok(Some(tx));
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------- over iroh

/// One connection per request, like the swap messages: a reused connection
/// to a serving chassis that has since restarted can sit unanswered until
/// its idle timeout, which stalled clients for minutes in testing.
async fn post_over_iroh(peer: EndpointId, network: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let endpoint = RPC_ENDPOINT.get().context("the iroh endpoint isn't up yet")?;
    let exchange = async {
        let connection = endpoint
            .connect(peer, BITCOIN_RPC_ALPN)
            .await
            .with_context(|| format!("connecting to {} for bitcoind ({BITCOIN_RPC_PEER_ENV})", peer.fmt_short()))?;
        let (mut send, mut recv) = connection.open_bi().await.context("opening a stream to the bitcoind chassis")?;
        let envelope = serde_json::json!({ "network": network, "request": body });
        send.write_all(&serde_json::to_vec(&envelope)?).await.context("sending to the bitcoind chassis")?;
        send.finish().context("finishing the request")?;
        let bytes = recv.read_to_end(RPC_REPLY_MAX).await.context("reading the bitcoind chassis's reply")?;
        connection.close(0u32.into(), b"done");
        let reply: serde_json::Value = serde_json::from_slice(&bytes).context("the bitcoind chassis's reply isn't JSON")?;
        if let Some(error) = reply.get("chassis_error").and_then(|e| e.as_str()) {
            anyhow::bail!("the bitcoind chassis {} refused: {error}", peer.fmt_short());
        }
        Ok(reply)
    };
    tokio::time::timeout(RPC_IROH_TIMEOUT, exchange)
        .await
        .with_context(|| format!("the bitcoind chassis {} didn't answer in {}s", peer.fmt_short(), RPC_IROH_TIMEOUT.as_secs()))?
}

/// Who may use one served network: any chassis that can reach this one, or
/// only the listed endpoint ids.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RpcAccess {
    Any,
    Only(Vec<EndpointId>),
}

impl RpcAccess {
    fn allows(&self, peer: &EndpointId) -> bool {
        match self {
            Self::Any => true,
            Self::Only(ids) => ids.contains(peer),
        }
    }
}

/// One line of the serve file: a network, its bitcoind, and who may use it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServeEntry {
    pub(crate) network: &'static str,
    pub(crate) url: String,
    pub(crate) auth_file: String,
    pub(crate) access: RpcAccess,
}

/// Parses the file BOTTOM_UP_BITCOIN_RPC_SERVE names: one line per network
/// served, `<network> <bitcoind url> <auth file> <access>`, where access is
/// `any` or a comma-separated list of endpoint ids. `#` starts a comment.
/// Every network needs all four, so none is served without an access list.
pub(crate) fn parse_serve_file(text: &str) -> Result<Vec<ServeEntry>> {
    let mut entries: Vec<ServeEntry> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [name, url, auth_file, access] = fields[..] else {
            anyhow::bail!(
                "line {}: needs a network, its bitcoind URL, its auth file and an access list (any, or endpoint ids)",
                number + 1
            );
        };
        let net = bitcoin_network_named(name)
            .with_context(|| format!("line {}: {name:?} isn't a network (mainnet, signet, testnet4 or regtest)", number + 1))?;
        if entries.iter().any(|e| e.network == net.name) {
            anyhow::bail!("line {}: {} is listed twice", number + 1, net.name);
        }
        let access = if access.eq_ignore_ascii_case("any") {
            RpcAccess::Any
        } else {
            let ids = access
                .split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| id.parse::<EndpointId>().with_context(|| format!("line {}: {id} isn't an endpoint id", number + 1)))
                .collect::<Result<Vec<_>>>()?;
            if ids.is_empty() {
                anyhow::bail!("line {}: {} needs an access list: any, or endpoint ids", number + 1, net.name);
            }
            RpcAccess::Only(ids)
        };
        entries.push(ServeEntry { network: net.name, url: url.to_string(), auth_file: auth_file.to_string(), access });
    }
    Ok(entries)
}

struct ServedNetwork {
    net: BitcoinNetwork,
    access: RpcAccess,
    rpc: BitcoinRpc,
    /// Set once bitcoind has said it's on this network.
    chain_checked: tokio::sync::OnceCell<()>,
}

fn build_served(path: &str) -> Result<Vec<ServedNetwork>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {BITCOIN_RPC_SERVE_ENV} ({path})"))?;
    parse_serve_file(&text)
        .with_context(|| format!("{BITCOIN_RPC_SERVE_ENV} ({path})"))?
        .into_iter()
        .map(|entry| {
            let net = bitcoin_network_named(entry.network).expect("parsed network");
            let what = format!("{BITCOIN_RPC_SERVE_ENV}'s {} bitcoind", net.name);
            let rpc = BitcoinRpc::http(&entry.url, Some(&entry.auth_file), &what, &format!("{what}'s auth file"))?;
            Ok(ServedNetwork { net, access: entry.access, rpc, chain_checked: tokio::sync::OnceCell::new() })
        })
        .collect()
}

/// What this chassis serves, from the file BOTTOM_UP_BITCOIN_RPC_SERVE
/// names. Reread whenever the file's modification time changes, so an edit
/// applies to the next request; an edit that doesn't parse is logged and
/// the last good version stays in use.
fn served_networks() -> Arc<Vec<ServedNetwork>> {
    struct Cache {
        modified: Option<std::time::SystemTime>,
        served: Arc<Vec<ServedNetwork>>,
        last_error: Option<String>,
    }
    static CACHE: OnceLock<std::sync::Mutex<Cache>> = OnceLock::new();
    let Some(path) = std::env::var(BITCOIN_RPC_SERVE_ENV).ok().filter(|p| !p.trim().is_empty()) else {
        return Arc::new(Vec::new());
    };
    let path = path.trim();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Cache { modified: None, served: Arc::new(Vec::new()), last_error: None }));
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if modified.is_some() && modified == cache.modified {
        return cache.served.clone();
    }
    match build_served(path) {
        Ok(served) => {
            cache.served = Arc::new(served);
            cache.modified = modified;
            cache.last_error = None;
        }
        Err(error) => {
            let error = format!("{error:#}");
            if cache.last_error.as_deref() != Some(error.as_str()) {
                eprintln!("bitcoind serving: {error}; still serving the last good version");
                cache.last_error = Some(error);
            }
        }
    }
    cache.served.clone()
}

/// Startup line describing what this chassis serves, if anything.
pub(crate) fn describe_bitcoin_rpc_serving() -> Option<String> {
    let served = served_networks();
    if served.is_empty() {
        return None;
    }
    let parts: Vec<String> = served
        .iter()
        .map(|s| match &s.access {
            RpcAccess::Any => format!("{} to any chassis", s.net.name),
            RpcAccess::Only(ids) => format!("{} to {} chassis", s.net.name, ids.len()),
        })
        .collect();
    Some(format!("bitcoind: served over iroh: {} (from {})", parts.join(", "), std::env::var(BITCOIN_RPC_SERVE_ENV).unwrap_or_default()))
}

/// A request reduced to allowed calls only, rebuilt from method and params
/// so nothing else in it reaches bitcoind.
pub(crate) fn sanitize_rpc_request(body: &serde_json::Value) -> Result<serde_json::Value> {
    fn one(call: &serde_json::Value, id: usize) -> Result<serde_json::Value> {
        let method = call.get("method").and_then(|m| m.as_str()).context("a call has no method")?;
        if !RPC_SERVED_METHODS.contains(&method) {
            anyhow::bail!("{method} isn't served");
        }
        let params = call.get("params").cloned().unwrap_or_else(|| serde_json::json!([]));
        if !params.is_array() {
            anyhow::bail!("{method}: params must be a list");
        }
        let id = call.get("id").cloned().unwrap_or_else(|| id.into());
        Ok(serde_json::json!({ "jsonrpc": "1.0", "id": id, "method": method, "params": params }))
    }
    match body {
        serde_json::Value::Array(calls) => {
            if calls.is_empty() || calls.len() > RPC_SERVE_BATCH_MAX {
                anyhow::bail!("a batch holds 1 to {RPC_SERVE_BATCH_MAX} calls");
            }
            Ok(serde_json::Value::Array(calls.iter().enumerate().map(|(i, c)| one(c, i)).collect::<Result<_>>()?))
        }
        serde_json::Value::Object(_) => one(body, 0),
        _ => anyhow::bail!("not a JSON-RPC request"),
    }
}

fn rate_limited(peer: EndpointId) -> bool {
    static WINDOWS: OnceLock<std::sync::Mutex<HashMap<EndpointId, (Instant, u32)>>> = OnceLock::new();
    let mut windows = WINDOWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    windows.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
    let (_, count) = windows.entry(peer).or_insert((now, 0));
    *count += 1;
    *count > RPC_SERVE_PER_PEER_PER_MINUTE
}

async fn serve_rpc_request(peer: EndpointId, bytes: &[u8], v1: bool) -> Result<serde_json::Value> {
    let envelope: serde_json::Value = serde_json::from_slice(bytes).context("not JSON")?;
    let envelope = if v1 { serde_json::json!({ "network": bitcoin_network()?.name, "request": envelope }) } else { envelope };
    let network = envelope.get("network").and_then(|n| n.as_str()).context("the request doesn't name a bitcoin network")?;
    let all = served_networks();
    let served = all
        .iter()
        .find(|s| s.net.name == network)
        .with_context(|| format!("this chassis doesn't serve a bitcoin {network} bitcoind"))?;
    if !served.access.allows(&peer) {
        anyhow::bail!("this chassis doesn't serve bitcoin {network} to you");
    }
    if rate_limited(peer) {
        anyhow::bail!("too many requests; try again in a minute");
    }
    let request = sanitize_rpc_request(envelope.get("request").context("the request has no JSON-RPC body")?)?;
    let rpc = &served.rpc;
    // Catches a URL pointing at the wrong daemon; retried until it passes.
    served
        .chain_checked
        .get_or_try_init(|| async {
            let chain = rpc.chain().await.with_context(|| format!("reaching this chassis's {network} bitcoind"))?;
            if chain != served.net.rpc_chain {
                anyhow::bail!("this chassis's {network} bitcoind is on {chain}");
            }
            anyhow::Ok(())
        })
        .await?;
    static SLOTS: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    let _slot = SLOTS.get_or_init(|| tokio::sync::Semaphore::new(RPC_SERVE_CONCURRENCY)).acquire().await?;
    let reply = rpc.post(request).await?;
    if serde_json::to_vec(&reply)?.len() > RPC_REPLY_MAX {
        anyhow::bail!("the reply is over {} MiB; ask for fewer blocks at once", RPC_REPLY_MAX / (1024 * 1024));
    }
    Ok(reply)
}

/// `v1`: the connection came in on BITCOIN_RPC_V1_ALPN.
#[derive(Debug, Clone)]
pub(crate) struct BitcoinRpcProtocol {
    pub(crate) v1: bool,
}

impl iroh::protocol::ProtocolHandler for BitcoinRpcProtocol {
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), iroh::protocol::AcceptError> {
        // A refused peer still gets an answer (serve_rpc_request checks the
        // network and access list first), so it sees why rather than a
        // dropped connection.
        let peer = connection.remote_id();
        let v1 = self.v1;
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            tokio::spawn(async move {
                let reply = match recv.read_to_end(RPC_REQUEST_MAX).await {
                    Ok(bytes) => serve_rpc_request(peer, &bytes, v1).await,
                    Err(error) => Err(anyhow::anyhow!("reading the request: {error}")),
                };
                let reply = reply.unwrap_or_else(|error| serde_json::json!({ "chassis_error": format!("{error:#}") }));
                let _ = send.write_all(&serde_json::to_vec(&reply).unwrap_or_default()).await;
                let _ = send.finish();
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod rpc_serve_tests {
    use super::*;

    #[test]
    fn only_served_methods_pass() {
        let ok = sanitize_rpc_request(&serde_json::json!({ "method": "getblockhash", "params": [1], "id": 7, "extra": "dropped" })).unwrap();
        assert_eq!(ok, serde_json::json!({ "jsonrpc": "1.0", "id": 7, "method": "getblockhash", "params": [1] }));
        for method in ["stop", "generatetoaddress", "dumpprivkey", "sendtoaddress", "walletpassphrase", "importdescriptors"] {
            assert!(sanitize_rpc_request(&serde_json::json!({ "method": method, "params": [] })).is_err(), "{method} must be refused");
        }
        // One bad call refuses the whole batch.
        assert!(sanitize_rpc_request(&serde_json::json!([{ "method": "getblockhash", "params": [1] }, { "method": "stop" }])).is_err());
        assert!(sanitize_rpc_request(&serde_json::json!([])).is_err());
        assert!(sanitize_rpc_request(&serde_json::json!({ "method": "getblock", "params": "x" })).is_err());
        assert!(sanitize_rpc_request(&serde_json::json!("getblock")).is_err());
    }

    #[test]
    fn serve_file_parses() {
        let a = iroh::SecretKey::generate().public();
        let b = iroh::SecretKey::generate().public();
        assert!(parse_serve_file("").unwrap().is_empty());
        assert!(parse_serve_file("# nothing served\n\n").unwrap().is_empty());
        let text = format!(
            "# network url auth access\nregtest http://127.0.0.1:18440 /r.auth ANY\n  testnet4  http://127.0.0.1:18542  /t.auth  {a},{b}  # two chassis\n"
        );
        let entries = parse_serve_file(&text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], ServeEntry { network: "regtest", url: "http://127.0.0.1:18440".into(), auth_file: "/r.auth".into(), access: RpcAccess::Any });
        assert_eq!(entries[1].network, "testnet4");
        assert!(entries[1].access.allows(&a) && entries[1].access.allows(&b));
        assert!(!entries[1].access.allows(&iroh::SecretKey::generate().public()));
        // Every network needs its bitcoind, auth file and access list.
        assert!(parse_serve_file("regtest http://127.0.0.1:18440 /r.auth").is_err());
        assert!(parse_serve_file("regtest http://127.0.0.1:18440 /r.auth ,").is_err());
        assert!(parse_serve_file("regtest any").is_err());
        assert!(parse_serve_file("regtest u /a any extra").is_err());
        assert!(parse_serve_file("regtest u /a any\nregtest u /a any").is_err());
        assert!(parse_serve_file("pubnet u /a any").is_err());
        assert!(parse_serve_file("regtest u /a not-an-id").is_err());
    }
}
