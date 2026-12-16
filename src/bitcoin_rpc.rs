use super::*;

// ---------------------------------------------------------------------
// bitcoind JSON-RPC: the wallet's only view of the bitcoin chain
// ---------------------------------------------------------------------
//
// BOTTOM_UP_BITCOIN_RPC_URL (e.g. http://127.0.0.1:18443, regtest's default port)
// names your own bitcoind. BOTTOM_UP_BITCOIN_RPC_AUTH_FILE names a file holding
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
/// Block requests in flight at once over iroh: two, so the next block is
/// on its way while one is read. More bought nothing on a link-limited path
/// and queued replies long enough to trip RPC_FIRST_BYTE_TIMEOUT.
const RPC_IROH_IN_FLIGHT: usize = 2;
/// getblockhash and getblockfilter calls in one request: within a serving
/// chassis's RPC_SERVE_BATCH_MAX, and about 2 MB of mainnet filters.
const RPC_FILTER_BATCH: usize = 100;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const RPC_IROH_TIMEOUT: Duration = Duration::from_secs(120);
/// See BitcoinRpc::mempool.
const MEMPOOL_INTERVAL: Duration = Duration::from_secs(60);
const MEMPOOL_FIRST_READ_MAX: usize = 1000;
const MEMPOOL_READ_MAX: usize = 2000;
/// The only calls a serving chassis forwards: what the wallet and swaps use.
pub(crate) const RPC_SERVED_METHODS: &[&str] = &[
    "getblockchaininfo",
    "getblockhash",
    "getblock",
    "getrawtransaction",
    "getrawmempool",
    "gettxspendingprevout",
    "estimatesmartfee",
    "sendrawtransaction",
    "getblockheader",
    "getblockfilter",
];
const RPC_REQUEST_MAX: usize = 4 * 1024 * 1024;
const RPC_REPLY_MAX: usize = 64 * 1024 * 1024;
const RPC_SERVE_BATCH_MAX: usize = 100;
/// Calls whose replies are large - `getblock`, and a verbose
/// `getrawtransaction` - allowed in one request. Ten mainnet blocks are
/// about 40 MB of hex, under RPC_REPLY_MAX.
const RPC_SERVE_HEAVY_MAX: usize = 10;
/// Outpoints one `gettxspendingprevout` may ask about.
const RPC_SERVE_OUTPOINTS_MAX: usize = 100;
/// Calls (not requests: a batch counts each of its calls) per client per
/// minute. A first scan of a few thousand regtest blocks, or a mempool read,
/// fits.
const RPC_SERVE_CALLS_PER_PEER_PER_MINUTE: u32 = 6000;
const RPC_SERVE_CONCURRENCY: usize = 4;

static RPC_ENDPOINT: OnceLock<Endpoint> = OnceLock::new();

// A bitcoind saved from the wallet page, for a chassis whose job names none
// (the phone has no job to edit): in the wallet folder, the choice in
// bitcoind.json and, for a URL, its `user:password` in bitcoind-auth (0600),
// so the credential never sits next to anything else. The job's settings,
// when it has any, win and the page can't change them.
pub(crate) const SAVED_BITCOIND_FILE: &str = "bitcoind.json";
pub(crate) const SAVED_BITCOIND_AUTH_FILE: &str = "bitcoind-auth";

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum SavedBitcoind {
    Peer { peer: String },
    Url { url: String },
}

/// Outer None: not read from disk yet.
static SAVED_BITCOIND: std::sync::Mutex<Option<Option<SavedBitcoind>>> = std::sync::Mutex::new(None);

pub(crate) fn saved_bitcoind_path(name: &str) -> Option<PathBuf> {
    wallet_config().map(|config| config.dir.join(name))
}

/// Whether the job (launchd, systemd, the environment) names a bitcoind.
pub(crate) fn bitcoind_set_by_job() -> bool {
    [BITCOIN_RPC_URL_ENV, BITCOIN_RPC_PEER_ENV]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
}

pub(crate) fn saved_bitcoind() -> Option<SavedBitcoind> {
    let mut saved = SAVED_BITCOIND.lock().expect("saved bitcoind lock poisoned");
    saved
        .get_or_insert_with(|| {
            let path = saved_bitcoind_path(SAVED_BITCOIND_FILE)?;
            let bytes = std::fs::read(&path).ok()?;
            serde_json::from_slice(&bytes)
                .map_err(|error| eprintln!("chassis wallet: ignoring {}: {error}", path.display()))
                .ok()
        })
        .clone()
}

/// Replace a private file's contents in one step (a temporary file, then a
/// rename), or remove it.
fn replace_private_file(path: &Path, contents: Option<&[u8]>) -> Result<()> {
    let Some(contents) = contents else {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error).with_context(|| format!("removing {}", path.display())),
            _ => Ok(()),
        };
    };
    let temporary = path.with_extension("new");
    let _ = std::fs::remove_file(&temporary);
    write_private_file(&temporary, contents)?;
    std::fs::rename(&temporary, path).with_context(|| format!("saving {}", path.display()))
}

/// Save (or, with None, forget) the wallet page's bitcoind. `auth` is the
/// URL's `user:password`.
pub(crate) fn save_bitcoind(saved: Option<&SavedBitcoind>, auth: Option<&str>) -> Result<()> {
    let file = saved_bitcoind_path(SAVED_BITCOIND_FILE).context("this chassis has no wallet folder")?;
    let auth_file = saved_bitcoind_path(SAVED_BITCOIND_AUTH_FILE).context("this chassis has no wallet folder")?;
    if let Some(dir) = file.parent() {
        use std::os::unix::fs::DirBuilderExt;
        // The wallet folder, private as when a wallet is made in it.
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut current = SAVED_BITCOIND.lock().expect("saved bitcoind lock poisoned");
    replace_private_file(&auth_file, auth.map(str::as_bytes))?;
    replace_private_file(&file, saved.map(serde_json::to_vec).transpose()?.as_deref())?;
    *current = Some(saved.cloned());
    Ok(())
}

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
    /// Reached through another chassis over iroh.
    pub(crate) fn is_peer(&self) -> bool {
        matches!(self.transport, RpcTransport::Iroh { .. })
    }

    /// The configured bitcoind: BOTTOM_UP_BITCOIN_RPC_URL directly, or
    /// BOTTOM_UP_BITCOIN_RPC_PEER through another chassis over iroh. When the
    /// job names neither, the one saved from the wallet page, if any.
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
            return match saved_bitcoind() {
                Some(saved) => Self::from_saved(&saved).map(Some),
                None => Ok(None),
            };
        };
        let path = std::env::var(BITCOIN_RPC_AUTH_FILE_ENV).ok().filter(|p| !p.trim().is_empty());
        Self::http(&url, path.as_deref(), BITCOIN_RPC_URL_ENV, BITCOIN_RPC_AUTH_FILE_ENV).map(Some)
    }

    /// A client for a bitcoind saved from the wallet page: a serving chassis,
    /// or a URL whose `user:password` sits in the private credentials file.
    pub(crate) fn from_saved(saved: &SavedBitcoind) -> Result<Self> {
        match saved {
            SavedBitcoind::Peer { peer } => {
                let peer: EndpointId = peer.trim().parse().context("that isn't a chassis endpoint id")?;
                Ok(Self { transport: RpcTransport::Iroh { peer, network: bitcoin_network()?.name } })
            }
            SavedBitcoind::Url { url } => {
                let path = saved_bitcoind_path(SAVED_BITCOIND_AUTH_FILE).context("this chassis has no wallet folder")?;
                Self::http(url, path.to_str(), "the saved bitcoind URL", "the saved bitcoind credentials")
            }
        }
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
        Self::http_with(url, user, password)
    }

    /// A direct bitcoind client with credentials in hand.
    pub(crate) fn http_with(url: &str, user: &str, password: &str) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(RPC_TIMEOUT).build().context("building the bitcoind client")?;
        Ok(Self { transport: RpcTransport::Http { url: url.trim().to_string(), user: user.to_string(), password: password.to_string(), http } })
    }

    /// A direct bitcoind client for tests against a local node.
    #[cfg(test)]
    pub(crate) fn http_for_test(url: &str, user: &str, password: &str) -> Self {
        Self::http_with(url, user, password).unwrap()
    }

    pub(crate) fn batch_size(&self) -> usize {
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
            anyhow::bail!("bitcoind refused the credentials (user:password)");
        }
        // bitcoind answers RPC errors with 500 and a JSON body; keep it.
        response.json().await.with_context(|| format!("bitcoind answered {status} with no JSON"))
    }

    /// `post` for a serving chassis: bitcoind's reply is read as a stream and
    /// refused once it passes `max` bytes, before any of it is parsed. A
    /// limit checked after parsing protected nothing: a batch of blocks was
    /// already in memory, twice.
    async fn post_capped(&self, body: serde_json::Value, max: usize) -> Result<serde_json::Value> {
        let RpcTransport::Http { url, user, password, http } = &self.transport else {
            anyhow::bail!("a serving chassis reaches its bitcoind over HTTP");
        };
        let mut response = http
            .post(url)
            .basic_auth(user, Some(password))
            .json(&body)
            .send()
            .await
            .context("reaching bitcoind")?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            anyhow::bail!("bitcoind refused this chassis's credentials");
        }
        if response.content_length().is_some_and(|length| length as usize > max) {
            anyhow::bail!("the reply is over {} MiB; ask for fewer blocks at once", max / (1024 * 1024));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.context("reading bitcoind's reply")? {
            if bytes.len() + chunk.len() > max {
                anyhow::bail!("the reply is over {} MiB; ask for fewer blocks at once", max / (1024 * 1024));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).with_context(|| format!("bitcoind answered {status} with no JSON"))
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

    /// Blocks `from..=to` in order, fetched in batches. Over iroh, one block
    /// per request (finer progress, and a slow reply holds up less), with
    /// RPC_IROH_IN_FLIGHT on their own streams.
    pub(crate) async fn blocks(&self, from: u32, to: u32) -> Result<Vec<(u32, Block)>> {
        use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};
        let (group, in_flight) = match self.transport {
            RpcTransport::Http { .. } => (self.batch_size(), 1),
            RpcTransport::Iroh { .. } => (1, RPC_IROH_IN_FLIGHT),
        };
        let mut blocks = Vec::new();
        let mut height = from;
        while height <= to {
            let last = (height + self.batch_size() as u32 - 1).min(to);
            let hash_calls: Vec<_> = (height..=last).map(|h| ("getblockhash", serde_json::json!([h]))).collect();
            let hashes = self.batch(&hash_calls).await?;
            // Owned futures: borrowed ones make the whole scan !Send.
            let requests: Vec<_> = hashes
                .chunks(group)
                .map(|chunk| {
                    let calls: Vec<(&'static str, serde_json::Value)> =
                        chunk.iter().map(|hash| ("getblock", serde_json::json!([hash, 0]))).collect();
                    let rpc = self.clone();
                    Box::pin(async move { rpc.batch(&calls).await })
                        as std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<serde_json::Value>>> + Send>>
                })
                .collect();
            let fetched: Vec<Vec<serde_json::Value>> = stream::iter(requests).buffered(in_flight).try_collect().await?;
            for (offset, raw) in fetched.into_iter().flatten().enumerate() {
                let block: Block = deserialize_hex(raw.as_str().context("getblock didn't return hex")?).context("decoding a block")?;
                blocks.push((height + offset as u32, block));
            }
            height = last + 1;
        }
        Ok(blocks)
    }

    /// The hashes of blocks `from..=to`, in batches.
    pub(crate) async fn block_hashes(&self, from: u32, to: u32) -> Result<Vec<BlockHash>> {
        let mut hashes = Vec::new();
        let heights: Vec<u32> = (from..=to).collect();
        for group in heights.chunks(RPC_FILTER_BATCH) {
            let calls: Vec<_> = group.iter().map(|h| ("getblockhash", serde_json::json!([h]))).collect();
            for hash in self.batch(&calls).await? {
                hashes.push(hash.as_str().context("getblockhash didn't return a hash")?.parse().context("parsing a block hash")?);
            }
        }
        Ok(hashes)
    }

    /// The BIP 158 basic filters of these blocks, in order. An error
    /// `is_filter_unavailable` recognizes means the bitcoind keeps none
    /// (no blockfilterindex) or the serving chassis predates them.
    pub(crate) async fn block_filters(&self, hashes: &[BlockHash]) -> Result<Vec<Vec<u8>>> {
        let mut filters = Vec::new();
        for group in hashes.chunks(RPC_FILTER_BATCH) {
            let calls: Vec<_> = group.iter().map(|h| ("getblockfilter", serde_json::json!([h.to_string(), "basic"]))).collect();
            for reply in self.batch(&calls).await? {
                let filter = reply["filter"].as_str().context("getblockfilter has no filter")?;
                filters.push(hex::decode(filter).context("getblockfilter's filter isn't hex")?);
            }
        }
        Ok(filters)
    }

    /// One whole block, checked against its hash.
    pub(crate) async fn block(&self, hash: &BlockHash) -> Result<Block> {
        let raw = self.call("getblock", serde_json::json!([hash.to_string(), 0])).await?;
        let block: Block = deserialize_hex(raw.as_str().context("getblock didn't return hex")?).context("decoding a block")?;
        if block.block_hash() != *hash {
            anyhow::bail!("bitcoind returned a different block than {hash}");
        }
        Ok(block)
    }

    /// A block's header, checked against its hash.
    pub(crate) async fn block_header(&self, hash: &BlockHash) -> Result<bdk_wallet::bitcoin::block::Header> {
        let raw = self.call("getblockheader", serde_json::json!([hash.to_string(), false])).await?;
        let header: bdk_wallet::bitcoin::block::Header =
            deserialize_hex(raw.as_str().context("getblockheader didn't return hex")?).context("decoding a block header")?;
        if header.block_hash() != *hash {
            anyhow::bail!("bitcoind returned a different header than {hash}");
        }
        Ok(header)
    }

    pub(crate) async fn block_hash(&self, height: u32) -> Result<BlockHash> {
        let hash = self.call("getblockhash", serde_json::json!([height])).await?;
        hash.as_str().context("getblockhash didn't return a hash")?.parse().context("parsing a block hash")
    }

    /// Every transaction in the mempool.
    /// Transactions that entered the mempool since the last call (per
    /// bitcoind or serving chassis), at most once a MEMPOOL_INTERVAL. The
    /// first call, if the mempool is big (mainnet's holds tens of thousands),
    /// only notes what is there: reading it all through a serving chassis
    /// took thousands of requests on every sync. An unconfirmed payment that
    /// was already waiting then shows once it confirms.
    pub(crate) async fn mempool(&self) -> Result<Vec<Transaction>> {
        static SEEN: OnceLock<std::sync::Mutex<HashMap<String, (Instant, std::collections::HashSet<String>)>>> = OnceLock::new();
        let seen = SEEN.get_or_init(Default::default);
        let key = format!("{:?}", self);
        let first = {
            let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            match seen.get(&key) {
                Some((at, _)) if at.elapsed() < MEMPOOL_INTERVAL => return Ok(Vec::new()),
                Some(_) => false,
                None => true,
            }
        };
        let txids: Vec<String> = serde_json::from_value(self.call("getrawmempool", serde_json::json!([])).await?).context("getrawmempool")?;
        let known = seen.lock().unwrap_or_else(|e| e.into_inner()).get(&key).map(|(_, known)| known.clone()).unwrap_or_default();
        let mut fresh: Vec<String> = txids.iter().filter(|txid| !known.contains(*txid)).cloned().collect();
        let mut noted: std::collections::HashSet<String> = txids.iter().filter(|txid| known.contains(*txid)).cloned().collect();
        if first && fresh.len() > MEMPOOL_FIRST_READ_MAX {
            noted.extend(fresh.drain(..));
        }
        // The rest waits for the next call, still unseen.
        fresh.truncate(MEMPOOL_READ_MAX);
        let txs = self.raw_transactions(&fresh).await?;
        noted.extend(fresh);
        seen.lock().unwrap_or_else(|e| e.into_inner()).insert(key, (Instant::now(), noted));
        Ok(txs)
    }

    /// The transactions with these ids that are still in the mempool.
    async fn raw_transactions(&self, txids: &[String]) -> Result<Vec<Transaction>> {
        let mut txs = Vec::new();
        for chunk in txids.chunks(self.batch_size()) {
            // A transaction can leave the mempool between the two calls.
            let body: Vec<_> = chunk
                .iter()
                .enumerate()
                .map(|(id, txid)| serde_json::json!({ "jsonrpc": "1.0", "id": id, "method": "getrawtransaction", "params": [txid, false] }))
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

    /// The mempool transaction spending `outpoint`: one call to bitcoind's
    /// gettxspendingprevout, or, where that isn't available (bitcoind before
    /// 24, a serving chassis that doesn't forward it), the whole mempool.
    async fn mempool_spender(&self, outpoint: &OutPoint) -> Result<Option<Transaction>> {
        let query = serde_json::json!([[{ "txid": outpoint.txid.to_string(), "vout": outpoint.vout }]]);
        match self.call("gettxspendingprevout", query).await {
            Ok(found) => {
                let Some(txid) = found.get(0).and_then(|entry| entry["spendingtxid"].as_str()) else { return Ok(None) };
                Ok(self.raw_transactions(&[txid.to_string()]).await?.into_iter().next())
            }
            Err(_) => {
                let txids: Vec<String> =
                    serde_json::from_value(self.call("getrawmempool", serde_json::json!([])).await?).context("getrawmempool")?;
                let spends = |tx: &Transaction| tx.input.iter().any(|input| input.previous_output == *outpoint);
                Ok(self.raw_transactions(&txids).await?.into_iter().find(spends))
            }
        }
    }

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
        if let Some(tx) = self.mempool_spender(outpoint).await? {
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

/// How long a request waits for the first byte of the reply. The serving
/// chassis answers once bitcoind has (well under a second for a batch of
/// blocks), so a longer silence on a reused connection means the other end
/// is gone - it restarted, or the path died - and the request is sent again
/// on a new connection instead of waiting out the idle timeout.
const RPC_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(20);

/// One connection per serving chassis, kept and reused: iroh starts every
/// connection on the relay and moves it to a direct path once hole punching
/// succeeds, which a connection that lasts one request never gets to. A
/// block scan over the relay ran at under 100 KiB/s.
fn rpc_connections() -> &'static tokio::sync::Mutex<HashMap<EndpointId, iroh::endpoint::Connection>> {
    static CONNECTIONS: OnceLock<tokio::sync::Mutex<HashMap<EndpointId, iroh::endpoint::Connection>>> = OnceLock::new();
    CONNECTIONS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

/// The kept connection to `peer`, or a new one; true when it was kept.
/// `fresh` drops the kept one first.
async fn rpc_connection(endpoint: &Endpoint, peer: EndpointId, fresh: bool) -> Result<(iroh::endpoint::Connection, bool)> {
    let mut connections = rpc_connections().lock().await;
    if let Some(kept) = connections.remove(&peer) {
        if !fresh && kept.close_reason().is_none() {
            connections.insert(peer, kept.clone());
            return Ok((kept, true));
        }
        kept.close(0u32.into(), b"replaced");
    }
    let connection = tokio::time::timeout(RPC_FIRST_BYTE_TIMEOUT, endpoint.connect(peer, BITCOIN_RPC_ALPN))
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))
        .and_then(|connected| connected.map_err(anyhow::Error::from))
        .with_context(|| format!("connecting to {} for bitcoind ({BITCOIN_RPC_PEER_ENV})", peer.fmt_short()))?;
    log_rpc_paths(connection.clone(), peer);
    connections.insert(peer, connection.clone());
    Ok((connection, false))
}

/// Logs whether a kept connection runs over the relay or directly, each time
/// that changes, so a slow scan can be told apart from a relayed one.
fn log_rpc_paths(connection: iroh::endpoint::Connection, peer: EndpointId) {
    tokio::spawn(async move {
        let mut last: Option<bool> = None;
        let mut paths = connection.paths_stream();
        while let Some(list) = paths.next().await {
            let Some(selected) = list.iter().find(|path| path.is_selected()) else { continue };
            let relayed = selected.is_relay();
            if last != Some(relayed) {
                let how = if relayed { "over the relay".to_string() } else { format!("direct ({:?})", selected.remote_addr()) };
                println!("bitcoind: connection to {} is {how}", peer.fmt_short());
                last = Some(relayed);
            }
        }
    });
}

/// One request on one stream. Up to the first byte of the reply it fails
/// fast (see RPC_FIRST_BYTE_TIMEOUT); after that it has RPC_IROH_TIMEOUT.
async fn rpc_exchange(connection: &iroh::endpoint::Connection, envelope: &[u8]) -> Result<Vec<u8>> {
    let started = async {
        let (mut send, mut recv) = connection.open_bi().await.context("opening a stream to the bitcoind chassis")?;
        send.write_all(envelope).await.context("sending to the bitcoind chassis")?;
        send.finish().context("finishing the request")?;
        let mut first = vec![0u8; 64 * 1024];
        let n = recv.read(&mut first).await.context("reading the bitcoind chassis's reply")?.unwrap_or(0);
        first.truncate(n);
        anyhow::Ok((recv, first, n == 0))
    };
    let (mut recv, mut bytes, ended) = tokio::time::timeout(RPC_FIRST_BYTE_TIMEOUT, started)
        .await
        .map_err(|_| anyhow::anyhow!("no answer in {}s", RPC_FIRST_BYTE_TIMEOUT.as_secs()))??;
    // The rest with read(), not read_to_end(): from noq 1.7, read_to_end()
    // after a read() that already reached the end of the stream fails with
    // "closed stream" instead of returning nothing.
    if !ended {
        let rest = async {
            let mut chunk = vec![0u8; 64 * 1024];
            while let Some(n) = recv.read(&mut chunk).await.context("reading the bitcoind chassis's reply")? {
                if bytes.len() + n > RPC_REPLY_MAX {
                    anyhow::bail!("the bitcoind chassis's reply is over {} MiB", RPC_REPLY_MAX / (1024 * 1024));
                }
                bytes.extend_from_slice(&chunk[..n]);
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(RPC_IROH_TIMEOUT, rest)
            .await
            .map_err(|_| anyhow::anyhow!("the reply took more than {}s", RPC_IROH_TIMEOUT.as_secs()))??;
    }
    Ok(bytes)
}

/// Whether an error from `block_filters` means filters can't be had here
/// (as opposed to a passing failure): bitcoind without blockfilterindex
/// ("Index is not enabled") or still building it, or a serving chassis that
/// doesn't serve getblockfilter yet.
pub(crate) fn is_filter_unavailable(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("Index is not enabled")
        || text.contains("still in the process of being indexed")
        || text.contains("getblockfilter isn't served")
        || text.contains("Method not found")
}

// ---- Raw bytes over iroh -------------------------------------------------
//
// bitcoind sends a block as hex, twice its size. A client that asks
// (`"binary": true` in its request envelope) gets each long hex result -
// whole blocks, raw transactions - as raw bytes after a JSON header instead:
// BINARY_REPLY_MAGIC, the JSON's length (4 bytes, big-endian), the JSON with
// each such result replaced by {"chassis_bin": [offset, length]}, then the
// bytes. The client turns them back into hex, so nothing past
// `post_over_iroh` changes. A serving chassis that predates this ignores the
// field and answers in JSON, which the client still reads.

const BINARY_REPLY_MAGIC: &[u8; 4] = b"CHB1";
/// Results shorter than this stay hex: not worth it.
const BINARY_MIN_HEX: usize = 1024;

/// Encodes a JSON-RPC reply (one call's, or a batch's) with its long hex
/// results as raw bytes.
pub(crate) fn encode_binary_reply(mut reply: serde_json::Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut convert = |item: &mut serde_json::Value| {
        let Some(text) = item.get("result").and_then(|r| r.as_str()) else { return };
        if text.len() < BINARY_MIN_HEX || text.len() % 2 != 0 {
            return;
        }
        let Ok(raw) = hex::decode(text) else { return };
        item["result"] = serde_json::json!({ "chassis_bin": [bytes.len(), raw.len()] });
        bytes.extend_from_slice(&raw);
    };
    match &mut reply {
        serde_json::Value::Array(items) => items.iter_mut().for_each(&mut convert),
        item => convert(item),
    }
    let json = serde_json::to_vec(&reply).unwrap_or_default();
    let mut out = Vec::with_capacity(8 + json.len() + bytes.len());
    out.extend_from_slice(BINARY_REPLY_MAGIC);
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(&bytes);
    out
}

/// Reads a reply from a serving chassis: plain JSON, or the binary form,
/// whose raw results become hex again.
pub(crate) fn decode_reply(bytes: &[u8]) -> Result<serde_json::Value> {
    let Some(rest) = bytes.strip_prefix(BINARY_REPLY_MAGIC.as_slice()) else {
        return serde_json::from_slice(bytes).context("the bitcoind chassis's reply isn't JSON");
    };
    let len = u32::from_be_bytes(rest.get(..4).context("a binary reply too short")?.try_into()?) as usize;
    let json = rest.get(4..4 + len).context("a binary reply shorter than its header says")?;
    let raw = &rest[4 + len..];
    let mut reply: serde_json::Value = serde_json::from_slice(json).context("a binary reply's header isn't JSON")?;
    let mut restore = |item: &mut serde_json::Value| -> Result<()> {
        let Some(span) = item.get("result").and_then(|r| r.get("chassis_bin")).and_then(|b| b.as_array()) else { return Ok(()) };
        let (offset, length) = match (span.first().and_then(|v| v.as_u64()), span.get(1).and_then(|v| v.as_u64())) {
            (Some(offset), Some(length)) => (offset as usize, length as usize),
            _ => anyhow::bail!("a binary result's span isn't two numbers"),
        };
        let slice = raw.get(offset..offset.checked_add(length).context("a binary span overflows")?).context("a binary span past the end")?;
        item["result"] = hex::encode(slice).into();
        Ok(())
    };
    match &mut reply {
        serde_json::Value::Array(items) => items.iter_mut().try_for_each(&mut restore)?,
        item => restore(item)?,
    }
    Ok(reply)
}

/// The most calls this chassis sends a serving chassis in a minute: under
/// what a serving chassis allows (RPC_SERVE_CALLS_PER_PEER_PER_MINUTE), so a
/// fast scan (small early blocks go quickly) waits its turn instead of
/// being refused.
const RPC_CLIENT_CALLS_PER_MINUTE: u32 = RPC_SERVE_CALLS_PER_PEER_PER_MINUTE * 5 / 6;

/// Waits until `calls` more fit in this minute's allowance for `peer`.
async fn pace_calls(peer: EndpointId, calls: u32) {
    static WINDOWS: OnceLock<std::sync::Mutex<HashMap<EndpointId, (Instant, u32)>>> = OnceLock::new();
    loop {
        let wait = {
            let mut windows = WINDOWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let (start, count) = windows.entry(peer).or_insert((now, 0));
            if now.duration_since(*start) >= Duration::from_secs(60) {
                *start = now;
                *count = 0;
            }
            if *count == 0 || *count + calls <= RPC_CLIENT_CALLS_PER_MINUTE {
                *count += calls;
                return;
            }
            Duration::from_secs(60).saturating_sub(now.duration_since(*start))
        };
        println!("bitcoind: pacing calls to {} ({RPC_CLIENT_CALLS_PER_MINUTE} a minute); waiting {}s", peer.fmt_short(), wait.as_secs());
        tokio::time::sleep(wait).await;
    }
}

async fn post_over_iroh(peer: EndpointId, network: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let endpoint = RPC_ENDPOINT.get().context("the iroh endpoint isn't up yet")?;
    pace_calls(peer, body.as_array().map_or(1, |calls| calls.len().max(1)) as u32).await;
    let envelope = serde_json::to_vec(&serde_json::json!({ "network": network, "request": body, "binary": true }))?;
    let (connection, kept) = rpc_connection(endpoint, peer, false).await?;
    let bytes = match rpc_exchange(&connection, &envelope).await {
        Ok(bytes) => bytes,
        // A kept connection can be dead without knowing it yet: once more,
        // on a new one.
        Err(error) if kept => {
            println!("bitcoind: a request on the kept connection to {} failed ({error:#}); reconnecting", peer.fmt_short());
            let (connection, _) = rpc_connection(endpoint, peer, true).await?;
            rpc_exchange(&connection, &envelope).await
        }
        .with_context(|| format!("asking the bitcoind chassis {}", peer.fmt_short()))?,
        Err(error) => return Err(error.context(format!("asking the bitcoind chassis {}", peer.fmt_short()))),
    };
    let reply = decode_reply(&bytes)?;
    if let Some(error) = reply.get("chassis_error").and_then(|e| e.as_str()) {
        // An access refusal reads as a sentence about that chassis; any
        // other refusal is quoted after "refused:".
        if error.starts_with("doesn't serve") {
            anyhow::bail!("the bitcoind chassis {} {error}", peer.fmt_short());
        }
        anyhow::bail!("the bitcoind chassis {} refused: {error}", peer.fmt_short());
    }
    Ok(reply)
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
/// An optional `contact <text>` line is added to every refusal, so a chassis
/// that isn't on a list learns whom to ask.
pub(crate) fn parse_serve_file(text: &str) -> Result<(Vec<ServeEntry>, Option<String>)> {
    let mut entries: Vec<ServeEntry> = Vec::new();
    let mut contact: Option<String> = None;
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("contact").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)) {
            let rest = rest.trim();
            if rest.is_empty() || contact.is_some() {
                anyhow::bail!("line {}: contact needs text, once (who to ask for access)", number + 1);
            }
            contact = Some(rest.to_string());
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
    Ok((entries, contact))
}

struct ServedNetwork {
    net: BitcoinNetwork,
    access: RpcAccess,
    /// The serve file's contact line, told to a chassis it refuses.
    contact: Option<String>,
    rpc: BitcoinRpc,
    /// Set once bitcoind has said it's on this network.
    chain_checked: tokio::sync::OnceCell<()>,
}

fn build_served(path: &str) -> Result<Vec<ServedNetwork>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {BITCOIN_RPC_SERVE_ENV} ({path})"))?;
    let (entries, contact) = parse_serve_file(&text).with_context(|| format!("{BITCOIN_RPC_SERVE_ENV} ({path})"))?;
    entries
        .into_iter()
        .map(|entry| {
            let net = bitcoin_network_named(entry.network).expect("parsed network");
            let what = format!("{BITCOIN_RPC_SERVE_ENV}'s {} bitcoind", net.name);
            let rpc = BitcoinRpc::http(&entry.url, Some(&entry.auth_file), &what, &format!("{what}'s auth file"))?;
            Ok(ServedNetwork { net, access: entry.access, contact: contact.clone(), rpc, chain_checked: tokio::sync::OnceCell::new() })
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

/// A request reduced to allowed calls only, each rebuilt from its method
/// and params in exactly the shape this chassis's own clients send, so
/// nothing else reaches bitcoind: `getblock` as raw hex or verbosity 1,
/// never 2 (about ten times larger), `getrawmempool` as bare ids. Also returns
/// how many calls it holds, for the rate limit.
pub(crate) fn sanitize_rpc_request(body: &serde_json::Value) -> Result<(serde_json::Value, usize)> {
    fn param(params: &[serde_json::Value], i: usize, method: &str) -> Result<serde_json::Value> {
        params.get(i).cloned().with_context(|| format!("{method}: missing parameter {}", i + 1))
    }
    fn hex_param(params: &[serde_json::Value], i: usize, method: &str, len: Option<usize>) -> Result<serde_json::Value> {
        let value = param(params, i, method)?;
        let text = value.as_str().with_context(|| format!("{method}: parameter {} must be hex", i + 1))?;
        if !text.bytes().all(|b| b.is_ascii_hexdigit()) || len.is_some_and(|len| text.len() != len) {
            anyhow::bail!("{method}: parameter {} must be hex", i + 1);
        }
        Ok(value)
    }
    fn number_param(params: &[serde_json::Value], i: usize, method: &str) -> Result<serde_json::Value> {
        let value = param(params, i, method)?;
        value.as_u64().with_context(|| format!("{method}: parameter {} must be a whole number", i + 1))?;
        Ok(value)
    }
    /// The call rebuilt, and whether its reply is large.
    fn one(call: &serde_json::Value, id: usize) -> Result<(serde_json::Value, bool)> {
        let method = call.get("method").and_then(|m| m.as_str()).context("a call has no method")?;
        if !RPC_SERVED_METHODS.contains(&method) {
            anyhow::bail!("{method} isn't served");
        }
        let params = match call.get("params") {
            None => Vec::new(),
            Some(serde_json::Value::Array(params)) => params.clone(),
            Some(_) => anyhow::bail!("{method}: params must be a list"),
        };
        let (params, heavy) = match method {
            "getblockchaininfo" => (serde_json::json!([]), false),
            "getblockhash" => (serde_json::json!([number_param(&params, 0, method)?]), false),
            // Raw hex (0) for scans, or 1 (header fields and transaction ids)
            // for the wallet's birthday search; never 2, which decodes every
            // transaction and is about ten times the size.
            "getblock" => {
                let verbosity = if params.get(1).and_then(|v| v.as_u64()) == Some(1) { 1 } else { 0 };
                (serde_json::json!([hex_param(&params, 0, method, Some(64))?, verbosity]), true)
            }
            "getrawtransaction" => {
                let verbose = matches!(params.get(1), Some(serde_json::Value::Bool(true)))
                    || params.get(1).and_then(|v| v.as_u64()).is_some_and(|v| v > 0);
                (serde_json::json!([hex_param(&params, 0, method, Some(64))?, verbose]), verbose)
            }
            "getrawmempool" => (serde_json::json!([false]), false),
            "gettxspendingprevout" => {
                let outpoints = param(&params, 0, method)?;
                let outpoints = outpoints.as_array().context("gettxspendingprevout: parameter 1 must be a list")?;
                if outpoints.is_empty() || outpoints.len() > RPC_SERVE_OUTPOINTS_MAX {
                    anyhow::bail!("gettxspendingprevout: 1 to {RPC_SERVE_OUTPOINTS_MAX} outpoints");
                }
                let rebuilt = outpoints
                    .iter()
                    .map(|o| {
                        let txid = o.get("txid").and_then(|t| t.as_str()).filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()));
                        let vout = o.get("vout").and_then(|v| v.as_u64());
                        match (txid, vout) {
                            (Some(txid), Some(vout)) => Ok(serde_json::json!({ "txid": txid, "vout": vout })),
                            _ => anyhow::bail!("gettxspendingprevout: each outpoint needs a txid and a vout"),
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                (serde_json::json!([rebuilt]), false)
            }
            "estimatesmartfee" => (serde_json::json!([number_param(&params, 0, method)?]), false),
            // 80 bytes, as hex.
            "getblockheader" => (serde_json::json!([hex_param(&params, 0, method, Some(64))?, false]), false),
            // A block's BIP 158 filter, about 20 KB on mainnet. Needs
            // blockfilterindex=1 on the bitcoind; without it bitcoind says so
            // and the client reads whole blocks instead.
            "getblockfilter" => (serde_json::json!([hex_param(&params, 0, method, Some(64))?, "basic"]), false),
            "sendrawtransaction" => (serde_json::json!([hex_param(&params, 0, method, None)?]), false),
            _ => anyhow::bail!("{method} isn't served"),
        };
        let id = call.get("id").cloned().unwrap_or_else(|| id.into());
        Ok((serde_json::json!({ "jsonrpc": "1.0", "id": id, "method": method, "params": params }), heavy))
    }
    let calls: Vec<(serde_json::Value, bool)> = match body {
        serde_json::Value::Array(calls) => {
            if calls.is_empty() || calls.len() > RPC_SERVE_BATCH_MAX {
                anyhow::bail!("a batch holds 1 to {RPC_SERVE_BATCH_MAX} calls");
            }
            calls.iter().enumerate().map(|(i, c)| one(c, i)).collect::<Result<_>>()?
        }
        serde_json::Value::Object(_) => vec![one(body, 0)?],
        _ => anyhow::bail!("not a JSON-RPC request"),
    };
    if calls.iter().filter(|(_, heavy)| *heavy).count() > RPC_SERVE_HEAVY_MAX {
        anyhow::bail!("at most {RPC_SERVE_HEAVY_MAX} blocks or verbose transactions in one request");
    }
    let count = calls.len();
    let rebuilt = if body.is_array() {
        serde_json::Value::Array(calls.into_iter().map(|(call, _)| call).collect())
    } else {
        calls.into_iter().next().map(|(call, _)| call).expect("one call")
    };
    Ok((rebuilt, count))
}

/// Counts `calls` against the client's per-minute allowance.
fn rate_limited(peer: EndpointId, calls: usize) -> bool {
    static WINDOWS: OnceLock<std::sync::Mutex<HashMap<EndpointId, (Instant, u32)>>> = OnceLock::new();
    let mut windows = WINDOWS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    windows.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(60));
    let (_, count) = windows.entry(peer).or_insert((now, 0));
    *count = count.saturating_add(calls as u32);
    *count > RPC_SERVE_CALLS_PER_PEER_PER_MINUTE
}

/// Logs the first request from each chassis for each network, served or
/// refused, so the log shows who reached this chassis. Only the endpoint id,
/// network and outcome: never which blocks, transactions or outpoints a
/// wallet asks about. A chassis is logged again if its outcome changes (an
/// access list edit) or after this chassis restarts; past
/// `RPC_SERVE_LOGGED_CLIENTS` the record starts over.
fn note_client(peer: EndpointId, network: &'static str, allowed: bool) {
    static SEEN: OnceLock<std::sync::Mutex<HashSet<(EndpointId, &'static str, bool)>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= RPC_SERVE_LOGGED_CLIENTS {
        seen.clear();
    }
    if seen.insert((peer, network, allowed)) {
        if allowed {
            println!("bitcoind serving: {network} to {peer} (on the list)");
        } else {
            println!("bitcoind serving: refused {network} to {peer} (not on the list)");
        }
    }
}

/// How many (chassis, network, outcome) records `note_client` keeps.
const RPC_SERVE_LOGGED_CLIENTS: usize = 4096;

/// The reply's bytes: JSON, or the binary form when the client asked.
async fn serve_rpc_request(peer: EndpointId, bytes: &[u8], v1: bool) -> Result<Vec<u8>> {
    let envelope: serde_json::Value = serde_json::from_slice(bytes).context("not JSON")?;
    let envelope = if v1 { serde_json::json!({ "network": bitcoin_network()?.name, "request": envelope }) } else { envelope };
    let network = envelope.get("network").and_then(|n| n.as_str()).context("the request doesn't name a bitcoin network")?;
    let all = served_networks();
    let served = all
        .iter()
        .find(|s| s.net.name == network)
        .with_context(|| format!("this chassis doesn't serve a bitcoin {network} bitcoind"))?;
    let allowed = served.access.allows(&peer);
    note_client(peer, served.net.name, allowed);
    if !allowed {
        match &served.contact {
            Some(contact) => {
                anyhow::bail!("doesn't serve bitcoin {network} to you, write to {contact} to request access for your endpoint id\n{peer}")
            }
            None => anyhow::bail!("doesn't serve bitcoin {network} to you"),
        }
    }
    let (request, calls) = sanitize_rpc_request(envelope.get("request").context("the request has no JSON-RPC body")?)?;
    if rate_limited(peer, calls) {
        anyhow::bail!("too many calls; try again in a minute");
    }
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
    let reply = rpc.post_capped(request, RPC_REPLY_MAX).await?;
    if envelope.get("binary").and_then(|b| b.as_bool()) == Some(true) {
        return Ok(encode_binary_reply(reply));
    }
    Ok(serde_json::to_vec(&reply)?)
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
                let reply = reply.unwrap_or_else(|error| {
                    serde_json::to_vec(&serde_json::json!({ "chassis_error": format!("{error:#}") })).unwrap_or_default()
                });
                let _ = send.write_all(&reply).await;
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
    fn saved_bitcoind_file_shape() {
        let peer = SavedBitcoind::Peer { peer: "dd676b1d".into() };
        assert_eq!(serde_json::to_value(&peer).unwrap(), serde_json::json!({ "kind": "peer", "peer": "dd676b1d" }));
        let url: SavedBitcoind = serde_json::from_str(r#"{"kind":"url","url":"http://127.0.0.1:18443"}"#).unwrap();
        assert_eq!(url, SavedBitcoind::Url { url: "http://127.0.0.1:18443".into() });
        // The credential never goes in this file.
        assert!(serde_json::from_str::<SavedBitcoind>(r#"{"kind":"url"}"#).is_err());
    }

    #[test]
    fn private_file_replace_and_remove() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("chassis-bitcoind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SAVED_BITCOIND_AUTH_FILE);
        replace_private_file(&path, Some(b"user:one")).unwrap();
        replace_private_file(&path, Some(b"user:two")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "user:two");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        replace_private_file(&path, None).unwrap();
        assert!(!path.exists());
        replace_private_file(&path, None).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn binary_replies_round_trip() {
        let block_hex = "ab".repeat(2000);
        let batch = serde_json::json!([
            { "id": 0, "result": block_hex, "error": null },
            { "id": 1, "result": "00ff", "error": null },
            { "id": 2, "result": { "filter": "0102" }, "error": null },
            { "id": 3, "result": "cd".repeat(600), "error": null },
        ]);
        let encoded = encode_binary_reply(batch.clone());
        assert!(encoded.starts_with(BINARY_REPLY_MAGIC));
        // The block travels as 2,000 bytes, not 4,000 characters.
        assert!(encoded.len() < 2000 + 1200 + 300, "{}", encoded.len());
        assert_eq!(decode_reply(&encoded).unwrap(), batch);
        let single = serde_json::json!({ "id": 0, "result": block_hex, "error": null });
        assert_eq!(decode_reply(&encode_binary_reply(single.clone())).unwrap(), single);
        // Plain JSON, from a serving chassis that predates this, still reads.
        assert_eq!(decode_reply(&serde_json::to_vec(&batch).unwrap()).unwrap(), batch);
        // A span past the end is refused, not read.
        let mut bad = encode_binary_reply(serde_json::json!({ "id": 0, "result": block_hex }));
        bad.truncate(bad.len() - 10);
        assert!(decode_reply(&bad).is_err());
    }

    #[test]
    fn filter_calls_are_rebuilt() {
        let hash = "00".repeat(32);
        let (call, calls) = sanitize_rpc_request(&serde_json::json!({ "method": "getblockfilter", "params": [hash, "extended"], "id": 1 })).unwrap();
        assert_eq!(call["params"], serde_json::json!([hash, "basic"]));
        assert_eq!(calls, 1);
        let (call, _) = sanitize_rpc_request(&serde_json::json!({ "method": "getblockheader", "params": [hash, true] })).unwrap();
        assert_eq!(call["params"], serde_json::json!([hash, false]));
        assert!(sanitize_rpc_request(&serde_json::json!({ "method": "getblockfilter", "params": ["xyz"] })).is_err());
        assert!(is_filter_unavailable(&anyhow::anyhow!("getblockfilter: Index is not enabled for filtertype basic")));
        assert!(is_filter_unavailable(&anyhow::anyhow!("the bitcoind chassis x refused: getblockfilter isn't served")));
        assert!(is_filter_unavailable(&anyhow::anyhow!("Filter not found. Block filters are still in the process of being indexed.")));
        assert!(!is_filter_unavailable(&anyhow::anyhow!("no answer in 20s")));
    }

    #[test]
    fn only_served_methods_pass() {
        let (ok, calls) = sanitize_rpc_request(&serde_json::json!({ "method": "getblockhash", "params": [1], "id": 7, "extra": "dropped" })).unwrap();
        assert_eq!(ok, serde_json::json!({ "jsonrpc": "1.0", "id": 7, "method": "getblockhash", "params": [1] }));
        assert_eq!(calls, 1);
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
    fn served_params_are_rebuilt_and_bounded() {
        let hash = "00".repeat(32);
        let rebuilt = |call: serde_json::Value| sanitize_rpc_request(&call).map(|(r, _)| r["params"].clone());
        // Blocks only as raw hex, whatever verbosity is asked for.
        assert_eq!(rebuilt(serde_json::json!({ "method": "getblock", "params": [hash, 2] })).unwrap(), serde_json::json!([hash, 0]));
        assert_eq!(rebuilt(serde_json::json!({ "method": "getblock", "params": [hash, true] })).unwrap(), serde_json::json!([hash, 0]));
        // Verbosity 1 is what the birthday search reads median times from.
        assert_eq!(rebuilt(serde_json::json!({ "method": "getblock", "params": [hash, 1] })).unwrap(), serde_json::json!([hash, 1]));
        // Extra parameters are dropped; the mempool only as ids.
        assert_eq!(rebuilt(serde_json::json!({ "method": "getrawmempool", "params": [true, true] })).unwrap(), serde_json::json!([false]));
        assert_eq!(rebuilt(serde_json::json!({ "method": "getrawtransaction", "params": [hash, 2, "x"] })).unwrap(), serde_json::json!([hash, true]));
        assert_eq!(rebuilt(serde_json::json!({ "method": "getrawtransaction", "params": [hash, false] })).unwrap(), serde_json::json!([hash, false]));
        assert_eq!(rebuilt(serde_json::json!({ "method": "sendrawtransaction", "params": ["0200", 0.5] })).unwrap(), serde_json::json!(["0200"]));
        // Wrong shapes are refused, not passed through.
        assert!(rebuilt(serde_json::json!({ "method": "getblock", "params": ["not hex"] })).is_err());
        assert!(rebuilt(serde_json::json!({ "method": "getblockhash", "params": ["1"] })).is_err());
        assert!(rebuilt(serde_json::json!({ "method": "gettxspendingprevout", "params": [[{ "txid": hash }]] })).is_err());
        assert_eq!(
            rebuilt(serde_json::json!({ "method": "gettxspendingprevout", "params": [[{ "txid": hash, "vout": 1, "x": 2 }]] })).unwrap(),
            serde_json::json!([[{ "txid": hash, "vout": 1 }]])
        );
        // At most RPC_SERVE_HEAVY_MAX blocks or verbose transactions a request;
        // cheap calls up to the batch limit, each counted.
        let blocks = |n: usize| serde_json::Value::Array((0..n).map(|_| serde_json::json!({ "method": "getblock", "params": [hash] })).collect());
        assert!(sanitize_rpc_request(&blocks(RPC_SERVE_HEAVY_MAX)).is_ok());
        assert!(sanitize_rpc_request(&blocks(RPC_SERVE_HEAVY_MAX + 1)).is_err());
        let hashes = serde_json::Value::Array((0..RPC_SERVE_BATCH_MAX).map(|h| serde_json::json!({ "method": "getblockhash", "params": [h] })).collect());
        assert_eq!(sanitize_rpc_request(&hashes).unwrap().1, RPC_SERVE_BATCH_MAX);
    }

    /// A bitcoind stand-in that answers every request with `body`, either
    /// with a Content-Length or chunked (no length up front).
    async fn oversized_bitcoind(body: Vec<u8>, chunked: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            if chunked {
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n").await;
                for piece in body.chunks(64 * 1024) {
                    if socket.write_all(format!("{:x}\r\n", piece.len()).as_bytes()).await.is_err() { return; }
                    if socket.write_all(piece).await.is_err() { return; }
                    if socket.write_all(b"\r\n").await.is_err() { return; }
                }
                let _ = socket.write_all(b"0\r\n\r\n").await;
            } else {
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn serving_reply_cap_stops_reading() {
        let big = format!("{{\"result\":\"{}\",\"error\":null,\"id\":0}}", "ab".repeat(1024 * 1024)).into_bytes();
        for chunked in [false, true] {
            let rpc = BitcoinRpc::http_for_test(&oversized_bitcoind(big.clone(), chunked).await, "u", "p");
            let error = rpc.post_capped(serde_json::json!({ "method": "getblockchaininfo" }), 1024 * 1024).await.unwrap_err();
            assert!(format!("{error:#}").contains("over 1 MiB"), "chunked={chunked}: {error:#}");
        }
        // Under the cap it parses.
        let rpc = BitcoinRpc::http_for_test(&oversized_bitcoind(br#"{"result":1,"error":null,"id":0}"#.to_vec(), true).await, "u", "p");
        assert_eq!(rpc.post_capped(serde_json::json!({}), 1024).await.unwrap()["result"], 1);
    }

    #[test]
    fn rate_limit_counts_calls() {
        let peer = iroh::SecretKey::from_bytes(&[9; 32]).public();
        assert!(!rate_limited(peer, RPC_SERVE_CALLS_PER_PEER_PER_MINUTE as usize));
        assert!(rate_limited(peer, 1));
    }

    #[test]
    fn serve_file_parses() {
        let a = iroh::SecretKey::generate().public();
        let b = iroh::SecretKey::generate().public();
        assert!(parse_serve_file("").unwrap().0.is_empty());
        assert!(parse_serve_file("# nothing served\n\n").unwrap().0.is_empty());
        let text = format!(
            "# network url auth access\nregtest http://127.0.0.1:18440 /r.auth ANY\n  testnet4  http://127.0.0.1:18542  /t.auth  {a},{b}  # two chassis\n"
        );
        let (entries, contact) = parse_serve_file(&text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(contact, None);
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
        // An optional contact line, once, with text.
        let (entries, contact) = parse_serve_file("contact  anybody@example.com # who to ask\nregtest u /a any").unwrap();
        assert_eq!((entries.len(), contact.as_deref()), (1, Some("anybody@example.com")));
        assert!(parse_serve_file("contact").is_err());
        assert!(parse_serve_file("contact a\ncontact b").is_err());
        assert!(parse_serve_file("contacts u /a any").is_err());
    }
}
