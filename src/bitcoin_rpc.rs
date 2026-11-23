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

use bdk_wallet::bitcoin::{consensus::encode::deserialize_hex, Block, BlockHash, OutPoint, Transaction, Txid};

pub(crate) const BITCOIN_RPC_URL_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_URL";
pub(crate) const BITCOIN_RPC_AUTH_FILE_ENV: &str = "BOTTOM_UP_BITCOIN_RPC_AUTH_FILE";
const RPC_BATCH: usize = 50;
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(crate) struct BitcoinRpc {
    url: String,
    user: String,
    password: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for BitcoinRpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BitcoinRpc").field("url", &self.url).finish_non_exhaustive()
    }
}

impl BitcoinRpc {
    /// The configured bitcoind, if BOTTOM_UP_BITCOIN_RPC_URL is set.
    pub(crate) fn from_settings() -> Result<Option<Self>> {
        let Some(url) = std::env::var(BITCOIN_RPC_URL_ENV).ok().filter(|u| !u.trim().is_empty()) else {
            return Ok(None);
        };
        let path = std::env::var(BITCOIN_RPC_AUTH_FILE_ENV)
            .ok()
            .filter(|p| !p.trim().is_empty())
            .with_context(|| format!("{BITCOIN_RPC_URL_ENV} is set, so {BITCOIN_RPC_AUTH_FILE_ENV} must name a file holding user:password"))?;
        let auth = std::fs::read_to_string(&path).with_context(|| format!("reading {BITCOIN_RPC_AUTH_FILE_ENV} ({path})"))?;
        let (user, password) = auth
            .trim()
            .split_once(':')
            .with_context(|| format!("{path} must hold user:password"))?;
        let http = reqwest::Client::builder().timeout(RPC_TIMEOUT).build().context("building the bitcoind client")?;
        Ok(Some(Self { url: url.trim().to_string(), user: user.to_string(), password: password.to_string(), http }))
    }

    async fn post(&self, body: serde_json::Value) -> Result<serde_json::Value> {
        let response = self
            .http
            .post(&self.url)
            .basic_auth(&self.user, Some(&self.password))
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
            let last = (height + RPC_BATCH as u32 - 1).min(to);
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
        for chunk in txids.chunks(RPC_BATCH) {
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
