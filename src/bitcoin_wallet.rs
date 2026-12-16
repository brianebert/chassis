use super::*;

// ---------------------------------------------------------------------
// Bitcoin in the chassis wallet (on-chain)
// ---------------------------------------------------------------------
//
// The same wallet seed the Stellar account comes from (src/wallet.rs: a
// BIP-39 seed, sealed on disk) also gives a standard BIP-86 Taproot wallet:
// m/86'/c'/0'/0/* to receive, m/86'/c'/0'/1/* for change, where the coin
// type c is 0 on mainnet and 1 on the test networks. Any BIP-86 wallet
// (Sparrow, for one) shows the same addresses from the same words and
// passphrase, so the recovery words still cover everything.
//
// BDK keeps the wallet. It sees the chain only through a bitcoind
// (src/bitcoin_rpc.rs): another chassis serving one over iroh
// (BOTTOM_UP_BITCOIN_RPC_PEER), or your own (BOTTOM_UP_BITCOIN_RPC_URL). It
// reads whole blocks and finds its own transactions in them, so the
// bitcoind learns nothing about which addresses are this wallet's. There
// is deliberately no fallback to a public Esplora server: one wallet file
// built from two sources can't be continued (a scan's blocks no longer
// connect to the tip an Esplora sync added), and a busy or away bitcoind
// is better waited for than worked around.
//
// The wallet held in memory has only public keys. Signing derives the
// private keys from the seed for that one transaction and drops them.
//
// The network: the wallet page's saved choice (mainnet, testnet4 or
// regtest; src/stellar_network.rs), else BOTTOM_UP_BITCOIN_NETWORK
// (mainnet, signet, testnet4 or regtest), which must match the Stellar
// network: mainnet with mainnet, a test network with testnet. Left unset,
// it follows Stellar: mainnet on a mainnet chassis, testnet4 otherwise.

use std::str::FromStr;

use bdk_wallet::{
    bitcoin::{bip32::Xpriv, secp256k1::Secp256k1, Address, Amount, BlockHash, FeeRate, Network, ScriptBuf, Transaction, Block},
    descriptor::IntoWalletDescriptor,
    miniscript::descriptor::KeyMapWrapper,
    chain::Merge,
    ChangeSet, KeychainKind, SignOptions, Wallet,
};

pub(crate) const BITCOIN_NETWORK_ENV: &str = "BOTTOM_UP_BITCOIN_NETWORK";
// Confirmation target for the fee estimate, in blocks.
const BITCOIN_FEE_TARGET_BLOCKS: u16 = 6;
const BITCOIN_RECENT_TXS: usize = 10;
// When nothing gives an estimate (regtest), in sat/vB.
const BITCOIN_FALLBACK_FEE_RATE: f64 = 2.0;

#[derive(Clone, Copy)]
pub(crate) struct BitcoinNetwork {
    pub(crate) network: Network,
    pub(crate) name: &'static str,
    /// bitcoind's name for the chain (getblockchaininfo), to catch a URL
    /// pointing at the wrong daemon.
    pub(crate) rpc_chain: &'static str,
    pub(crate) explorer_tx: &'static str,
    /// Empty where coins aren't free.
    pub(crate) faucet: &'static str,
    /// BIP-44 coin type in derivation paths: 0 on mainnet, 1 on the test
    /// networks.
    pub(crate) coin_type: u32,
    pub(crate) test_money: bool,
}

const MAINNET: BitcoinNetwork = BitcoinNetwork {
    network: Network::Bitcoin,
    name: "mainnet",
    rpc_chain: "main",
    explorer_tx: "https://mempool.space/tx/",
    faucet: "",
    coin_type: 0,
    test_money: false,
};

const SIGNET: BitcoinNetwork = BitcoinNetwork {
    network: Network::Signet,
    name: "signet",
    rpc_chain: "signet",
    explorer_tx: "https://blockstream.info/signet/tx/",
    faucet: "https://bitcoinsignetfaucet.com/",
    coin_type: 1,
    test_money: true,
};
const TESTNET4: BitcoinNetwork = BitcoinNetwork {
    network: Network::Testnet4,
    name: "testnet4",
    rpc_chain: "testnet4",
    explorer_tx: "https://mempool.space/testnet4/tx/",
    faucet: "https://mempool.space/testnet4/faucet",
    coin_type: 1,
    test_money: true,
};
const REGTEST: BitcoinNetwork = BitcoinNetwork {
    network: Network::Regtest,
    name: "regtest",
    rpc_chain: "regtest",
    explorer_tx: "",
    faucet: "",
    coin_type: 1,
    test_money: true,
};

/// A network by its BOTTOM_UP_BITCOIN_NETWORK name, whatever this chassis's
/// own network is (a chassis can serve bitcoinds for other networks).
pub(crate) fn bitcoin_network_named(name: &str) -> Option<BitcoinNetwork> {
    [MAINNET, SIGNET, TESTNET4, REGTEST].into_iter().find(|net| net.name == name.trim())
}

pub(crate) fn bitcoin_network() -> Result<BitcoinNetwork> {
    let picked = saved_bitcoin_network();
    let value = picked.map(str::to_string).or_else(|| std::env::var(BITCOIN_NETWORK_ENV).ok());
    bitcoin_network_for(value.as_deref(), stellar())
}

/// A job that names its own bitcoind keeps it on either network, and
/// chassis can't change a job's settings, so the picker says so.
pub(crate) fn bitcoin_rpc_url_note() -> Option<String> {
    std::env::var(BITCOIN_RPC_URL_ENV).ok().filter(|url| !url.trim().is_empty()).map(|_| {
        format!("bitcoin reads from the bitcoind this chassis's job names ({BITCOIN_RPC_URL_ENV}); if it runs another network, the bitcoin card says so and stays off until the job is changed")
    })
}

/// The bitcoin network for a BOTTOM_UP_BITCOIN_NETWORK value, which must
/// agree with the Stellar network about whether money is real.
fn bitcoin_network_for(value: Option<&str>, stellar: &StellarNetworkConfig) -> Result<BitcoinNetwork> {
    let net = match value.map(str::trim) {
        None | Some("") => if stellar.test_money { TESTNET4 } else { MAINNET },
        Some("mainnet") => MAINNET,
        Some("signet") => SIGNET,
        Some("testnet4") => TESTNET4,
        Some("regtest") => REGTEST,
        Some(other) => anyhow::bail!("{BITCOIN_NETWORK_ENV}={other:?}: use mainnet, signet, testnet4 or regtest"),
    };
    if net.test_money != stellar.test_money {
        anyhow::bail!(
            "this chassis's job pins bitcoin to {} ({BITCOIN_NETWORK_ENV}), which doesn't go with Stellar {}: bitcoin stays off until the job's setting is changed or removed",
            net.name,
            stellar.name
        );
    }
    Ok(net)
}


/// Blocks fetched and applied at a time when scanning with bitcoind.
const RPC_SYNC_CHUNK: u32 = 100;
/// When the wallet's words were made (or, for restored words, the date the
/// user gave), as Unix seconds, in the wallet directory. A bitcoind scan
/// starts there instead of at block 1.
const BITCOIN_BIRTHDAY_FILE: &str = "bitcoin-birthday";
/// How far before the birthday the scan starts: block times can be hours
/// off, and median time past (what the search goes by) lags behind them.
const BITCOIN_BIRTHDAY_MARGIN_SECS: u64 = 24 * 3600;
/// How long one request reads blocks before answering with its progress.
const BITCOIN_REQUEST_SCAN_BUDGET: Duration = Duration::from_secs(15);
/// The background scanner reads in slices this long, letting requests in
/// between, and checks this often when there's nothing to scan.
const BITCOIN_BACKGROUND_SCAN_SLICE: Duration = Duration::from_secs(10);
const BITCOIN_BACKGROUND_SCAN_IDLE: Duration = Duration::from_secs(30);

/// Records the wallet's birthday (or removes it: restored words with no
/// date given scan from block 1).
pub(crate) fn save_wallet_birthday(config: &WalletConfig, unix: Option<u64>) -> Result<()> {
    let path = config.dir.join(BITCOIN_BIRTHDAY_FILE);
    let _ = std::fs::remove_file(&path);
    match unix {
        Some(unix) => write_private_file(&path, unix.to_string().as_bytes()),
        None => Ok(()),
    }
}

fn wallet_birthday() -> Option<u64> {
    let config = wallet_config()?;
    std::fs::read_to_string(config.dir.join(BITCOIN_BIRTHDAY_FILE)).ok()?.trim().parse().ok()
}

/// The first block's time: no wallet is older.
const BITCOIN_GENESIS_TIME: u64 = 1_231_006_505;

/// When this chassis's wallet file was made: the wallet page offers it as
/// the birthday of a wallet that has none (wallets made before birthdays
/// were recorded). Right for words made here; for restored words, the
/// owner corrects it.
fn wallet_created_at(config: &WalletConfig) -> Option<u64> {
    let metadata = std::fs::metadata(config.dir.join(WALLET_SEALED_FILE)).ok()?;
    let at = metadata.created().or_else(|_| metadata.modified()).ok()?;
    Some(at.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Sets the birthday of a wallet that has none, from the wallet page, so
/// its first scan can start. Refused once a scan has started from block 1
/// or from an earlier birthday (it would skip blocks already read).
pub(crate) async fn set_bitcoin_birthday(config: &WalletConfig, since: u64) -> Result<serde_json::Value> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    if !(BITCOIN_GENESIS_TIME..=now).contains(&since) {
        anyhow::bail!("pick a date between January 2009 and today");
    }
    let net = bitcoin_network()?;
    let state = bitcoin_state().lock().await;
    if !needs_birthday(&state, &net) {
        anyhow::bail!("this wallet's bitcoin scan has already started");
    }
    save_wallet_birthday(config, Some(since))?;
    println!("chassis wallet: bitcoin birthday set from the wallet page; scanning from then");
    Ok(serde_json::json!({ "birthday": since }))
}

/// A first scan can't start without knowing where: every network but
/// regtest (whose chains are short) asks the owner for a birthday rather
/// than reading the whole chain, which on mainnet through a serving chassis
/// would take weeks.
#[derive(Debug)]
pub(crate) struct NeedsBirthday;

impl std::fmt::Display for NeedsBirthday {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the bitcoin wallet needs to know when it was first used before it reads the chain")
    }
}

impl std::error::Error for NeedsBirthday {}

/// True while a wallet with no birthday hasn't started its first scan.
fn needs_birthday(state: &Option<BitcoinState>, net: &BitcoinNetwork) -> bool {
    if net.name == REGTEST.name || wallet_birthday().is_some() {
        return false;
    }
    match state.as_ref() {
        Some(current) if current.key.1 == net.name => current.rpc_tip.is_none() && current.scan_from.is_none(),
        _ => saved_state_path(net.name)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_none_or(|saved| saved["rpc_tip"].is_null()),
    }
}

/// A scan that ran out of time before reaching the tip; it carries on with
/// the next request or the background scanner.
#[derive(Debug)]
pub(crate) struct StillScanning {
    pub(crate) height: u32,
    pub(crate) tip: u32,
}

impl std::fmt::Display for StillScanning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the bitcoin wallet is still reading the chain (block {} of {}); try again shortly", self.height, self.tip)
    }
}

impl std::error::Error for StillScanning {}

/// The lowest height whose median time past is at or after `since` (median
/// time past never goes down, so it can be searched), or `tip` + 1.
async fn first_height_since(rpc: &BitcoinRpc, since: u64, tip: u32) -> Result<u32> {
    let (mut low, mut high) = (1u32, tip + 1);
    while low < high {
        let middle = low + (high - low) / 2;
        let hash = rpc.block_hash(middle).await?;
        let info = rpc.call("getblock", serde_json::json!([hash.to_string(), 1])).await?;
        let median_time = info["mediantime"].as_u64().context("getblock has no mediantime")?;
        if median_time >= since {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(low)
}

/// How long a chassis serving bitcoind over iroh gets to answer the first
/// call of a lookup before the wallet reports it away.
const BITCOIN_PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// The bitcoind this chassis sees the chain through, checked to be on `net`.
/// None configured, or the serving chassis away or busy: an error the
/// bitcoin card shows, and the next look tries again.
pub(crate) async fn bitcoin_backend(net: &BitcoinNetwork) -> Result<BitcoinRpc> {
    let rpc = BitcoinRpc::from_settings()?.context(
        "bitcoin is off: this chassis has no bitcoind yet. Choose one in the wallet's Bitcoin card: a chassis that serves one, or your own",
    )?;
    checked_backend(rpc, net).await
}

/// `rpc`, once it has answered and is on `net`.
async fn checked_backend(rpc: BitcoinRpc, net: &BitcoinNetwork) -> Result<BitcoinRpc> {
    let chain = if rpc.is_peer() {
        match tokio::time::timeout(BITCOIN_PEER_PROBE_TIMEOUT, rpc.chain()).await {
            // A refusal is an answer, not an absence: say it as it is.
            Ok(chain) => chain.map_err(|error| {
                let text = format!("{error:#}");
                if text.contains("refused") || text.contains("doesn't serve bitcoin") {
                    error
                } else {
                    error.context("waiting for the bitcoind chassis")
                }
            })?,
            Err(_) => anyhow::bail!(
                "waiting for the bitcoind chassis: it didn't answer within {}s",
                BITCOIN_PEER_PROBE_TIMEOUT.as_secs()
            ),
        }
    } else {
        rpc.chain().await?
    };
    if chain != net.rpc_chain {
        if bitcoind_set_by_job() {
            anyhow::bail!("{BITCOIN_RPC_URL_ENV} is a {chain} bitcoind, but this chassis is on bitcoin {}: point the job at a {} bitcoind, or switch the wallet's network back", net.name, net.name);
        }
        anyhow::bail!("that bitcoind runs {chain}, but this wallet is on bitcoin {}: choose a {} bitcoind, or switch the wallet's network", net.name, net.name);
    }
    Ok(rpc)
}

/// The bitcoind the Bitcoin card shows and changes: where it comes from
/// (`job`, `saved` or `none`), what it is, and this chassis's own endpoint
/// id, which a serving chassis's owner adds to its access list.
pub(crate) fn bitcoind_summary(endpoint_id: EndpointId) -> serde_json::Value {
    let mut summary = serde_json::json!({
        "endpoint_id": endpoint_id.to_string(),
        "network": bitcoin_network().map(|net| net.name).ok(),
    });
    if bitcoind_set_by_job() {
        summary["source"] = "job".into();
        if let Ok(peer) = std::env::var(BITCOIN_RPC_PEER_ENV) {
            summary["peer"] = peer.trim().into();
        }
        return summary;
    }
    match saved_bitcoind() {
        Some(SavedBitcoind::Peer { peer }) => {
            summary["source"] = "saved".into();
            summary["peer"] = peer.into();
        }
        Some(SavedBitcoind::Url { url }) => {
            summary["source"] = "saved".into();
            summary["url"] = url.into();
        }
        None => summary["source"] = "none".into(),
    }
    summary
}

/// Choose the wallet's bitcoind from the page: `{"peer"}` (a chassis that
/// serves one), `{"url", "auth"}` (your own, with its `user:password`), or
/// `{"forget": true}`. The choice is tried first and saved only if it
/// answers on this wallet's network; the next lookup uses it, no restart.
/// Refused when the job names a bitcoind: change it there.
pub(crate) async fn set_bitcoind(endpoint_id: EndpointId, request: &serde_json::Value) -> Result<serde_json::Value> {
    if bitcoind_set_by_job() {
        anyhow::bail!("this chassis's job names its bitcoind ({BITCOIN_RPC_URL_ENV} or {BITCOIN_RPC_PEER_ENV}): change it there");
    }
    let text = |key: &str| request.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty());
    let net = bitcoin_network()?;
    if request.get("forget").and_then(|v| v.as_bool()) == Some(true) {
        save_bitcoind(None, None)?;
        note_problem(net.name, None);
        println!("chassis wallet: the wallet page forgot its bitcoind");
        return Ok(bitcoind_summary(endpoint_id));
    }
    let (saved, auth) = match (text("peer"), text("url")) {
        (Some(peer), None) => {
            let id: EndpointId = peer.parse().context("that isn't a chassis endpoint id (64 hex characters)")?;
            if id == endpoint_id {
                anyhow::bail!("that's this chassis's own endpoint id: enter the id of the chassis that serves bitcoind");
            }
            (SavedBitcoind::Peer { peer: id.to_string() }, None)
        }
        (None, Some(url)) => {
            let parsed = reqwest::Url::parse(url).context("enter the bitcoind's URL, e.g. http://192.168.1.20:8332")?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
                anyhow::bail!("enter the bitcoind's URL, e.g. http://192.168.1.20:8332");
            }
            let auth = text("auth").context("enter the bitcoind's user:password (or its .cookie file's contents)")?;
            if !auth.contains(':') || auth.contains('\n') {
                anyhow::bail!("the credentials must be one line of user:password (a .cookie file holds exactly that)");
            }
            (SavedBitcoind::Url { url: url.to_string() }, Some(auth))
        }
        _ => anyhow::bail!("enter a chassis endpoint id, or a bitcoind URL and its user:password"),
    };
    let rpc = match (&saved, auth) {
        (SavedBitcoind::Url { url }, Some(auth)) => {
            let (user, password) = auth.split_once(':').expect("checked above");
            BitcoinRpc::http_with(url, user, password)?
        }
        _ => BitcoinRpc::from_saved(&saved)?,
    };
    checked_backend(rpc, &net).await.context("not saved")?;
    save_bitcoind(Some(&saved), auth)?;
    note_problem(net.name, None);
    println!("chassis wallet: the wallet page chose a bitcoind ({})", match &saved {
        SavedBitcoind::Peer { peer } => format!("chassis {}", &peer[..8]),
        SavedBitcoind::Url { .. } => "its own, by URL".to_string(),
    });
    Ok(bitcoind_summary(endpoint_id))
}

async fn fee_rate_sat_vb(rpc: &BitcoinRpc) -> f64 {
    rpc.fee_rate(BITCOIN_FEE_TARGET_BLOCKS).await.unwrap_or(BITCOIN_FALLBACK_FEE_RATE).max(1.0)
}

pub(crate) fn fee_rate_from_sat_vb(sat_vb: f64) -> FeeRate {
    FeeRate::from_sat_per_kwu((sat_vb.max(1.0) * 250.0).ceil() as u64)
}

/// The receive and change descriptors, with their private keys (BIP-86,
/// coin type 1: every network this supports is a test network).
fn descriptors_with_keys(
    seed: &wallet::Seed,
    net: &BitcoinNetwork,
) -> Result<[(bdk_wallet::descriptor::ExtendedDescriptor, bdk_wallet::keys::KeyMap); 2]> {
    let secp = Secp256k1::new();
    let master = Xpriv::new_master(net.network, seed).context("deriving the bitcoin master key")?;
    let describe = |branch: u32| {
        format!("tr({master}/86'/{}'/0'/{branch}/*)", net.coin_type)
            .into_wallet_descriptor(&secp, net.network.into())
            .map_err(|error| anyhow::anyhow!("bitcoin descriptor: {error}"))
    };
    Ok([describe(0)?, describe(1)?])
}

/// A wallet that knows only public keys.
fn watch_only_wallet(seed: &wallet::Seed, net: &BitcoinNetwork) -> Result<Wallet> {
    let [(receive, _), (change, _)] = descriptors_with_keys(seed, net)?;
    Wallet::create(receive, change)
        .network(net.network)
        .create_wallet_no_persist()
        .map_err(|error| anyhow::anyhow!("creating the bitcoin wallet: {error}"))
}

struct BitcoinState {
    /// Which seed and network this wallet was made for, so a restored
    /// wallet or a changed network starts over.
    key: (String, &'static str),
    wallet: Wallet,
    scanned: bool,
    /// bitcoind backend: the last block applied, to continue from (and to
    /// notice a reorg under it).
    rpc_tip: Option<(u32, BlockHash)>,
    /// bitcoind backend: where the first scan starts, once the birthday
    /// search has found it (kept so a scan cut short doesn't search again).
    scan_from: Option<u32>,
    /// Everything the wallet has learned, kept so it can be saved
    /// (`persist`) and loaded after a restart instead of rescanned.
    changeset: ChangeSet,
}

/// What `bitcoin-<network>.json` in the wallet directory holds: the
/// wallet's public descriptors, addresses handed out, its transactions and
/// the blocks applied, but no keys.
#[derive(Serialize, Deserialize)]
struct SavedBitcoinState {
    /// The wallet's Stellar account id, which identifies the words.
    account: String,
    network: String,
    scanned: bool,
    rpc_tip: Option<(u32, BlockHash)>,
    changeset: ChangeSet,
}

fn saved_state_path(network: &str) -> Option<PathBuf> {
    wallet_config().map(|config| config.dir.join(format!("bitcoin-{network}.json")))
}

/// Why a saved wallet can't be continued with bitcoind, if it can't: it
/// holds blocks a bitcoind scan didn't apply, which an Esplora sync (before
/// chassis used bitcoind only) put there. The next block from bitcoind
/// would never connect to them.
fn mixed_chain(saved: &SavedBitcoinState) -> Option<String> {
    let applied = saved.rpc_tip.map_or(0, |(height, _)| height);
    let highest = saved
        .changeset
        .local_chain
        .blocks
        .iter()
        .filter(|(_, hash)| hash.is_some())
        .map(|(height, _)| *height)
        .max()
        .unwrap_or(0);
    if highest > applied {
        return Some(format!("it holds block {highest}, but bitcoind only gave it up to block {applied}"));
    }
    if saved.scanned && saved.rpc_tip.is_none() {
        return Some("an Esplora server scanned it".to_string());
    }
    None
}

impl BitcoinState {
    fn fresh(key: (String, &'static str), seed: &wallet::Seed, net: &BitcoinNetwork) -> Result<Self> {
        let mut wallet = watch_only_wallet(seed, net)?;
        // A new wallet stages its descriptors, network and genesis block.
        let changeset = wallet.take_staged().unwrap_or_default();
        Ok(Self { key, wallet, scanned: false, rpc_tip: None, scan_from: None, changeset })
    }

    /// The saved state for these words and this network, if there is one
    /// that loads and matches the descriptors these words give.
    fn load(key: &(String, &'static str), seed: &wallet::Seed, net: &BitcoinNetwork) -> Option<Self> {
        let path = saved_state_path(net.name)?;
        let bytes = std::fs::read(&path).ok()?;
        let saved: SavedBitcoinState = match serde_json::from_slice(&bytes) {
            Ok(saved) => saved,
            Err(error) => {
                eprintln!("chassis wallet: ignoring {} ({error}); rescanning", path.display());
                return None;
            }
        };
        Self::from_saved(saved, key, seed, net)
    }

    fn from_saved(saved: SavedBitcoinState, key: &(String, &'static str), seed: &wallet::Seed, net: &BitcoinNetwork) -> Option<Self> {
        if saved.account != key.0 || saved.network != key.1 {
            return None;
        }
        if let Some(reason) = mixed_chain(&saved) {
            eprintln!("chassis wallet: discarding the saved bitcoin {} wallet ({reason}); rescanning from the wallet's birthday", net.name);
            return None;
        }
        let [(receive, _), (change, _)] = descriptors_with_keys(seed, net).ok()?;
        let loaded = Wallet::load()
            .descriptor(KeychainKind::External, Some(receive))
            .descriptor(KeychainKind::Internal, Some(change))
            .check_network(net.network)
            .load_wallet_no_persist(saved.changeset.clone());
        match loaded {
            Ok(Some(wallet)) => {
                println!("chassis wallet: loaded the bitcoin {} wallet, last block applied {:?}", net.name, saved.rpc_tip.map(|(h, _)| h));
                Some(Self { key: key.clone(), wallet, scanned: saved.scanned, rpc_tip: saved.rpc_tip, scan_from: None, changeset: saved.changeset })
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!("chassis wallet: couldn't load the saved bitcoin {} wallet ({error}); rescanning", net.name);
                None
            }
        }
    }

    /// Folds in what the wallet learned since the last call and saves the
    /// whole state, whole-file-then-rename so a crash never leaves half of
    /// it. A failed save only costs a rescan after the next restart.
    fn persist(&mut self) {
        // Saved even with nothing staged: the bitcoind tip and `scanned` can
        // move on their own (blocks with nothing of this wallet's in them
        // can stage nothing), and skipping the save meant reading those
        // blocks again after every restart.
        if let Some(staged) = self.wallet.take_staged() {
            self.changeset.merge(staged);
        }
        let Some(path) = saved_state_path(self.key.1) else { return };
        let saved = SavedBitcoinState {
            account: self.key.0.clone(),
            network: self.key.1.to_string(),
            scanned: self.scanned,
            rpc_tip: self.rpc_tip,
            changeset: self.changeset.clone(),
        };
        let write = || -> Result<()> {
            let temporary = path.with_extension("json.new");
            let _ = std::fs::remove_file(&temporary);
            write_private_file(&temporary, &serde_json::to_vec(&saved)?)?;
            std::fs::rename(&temporary, &path).with_context(|| format!("saving {}", path.display()))
        };
        if let Err(error) = write() {
            eprintln!("chassis wallet: {error:#}");
        }
    }
}

static BITCOIN_STATE: OnceLock<tokio::sync::Mutex<Option<BitcoinState>>> = OnceLock::new();

fn bitcoin_state() -> &'static tokio::sync::Mutex<Option<BitcoinState>> {
    BITCOIN_STATE.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// What the wallet page sees while the wallet is busy (the background scan
/// or another request holds it): the last scan progress, and the last full
/// status, per network. Kept outside BITCOIN_STATE so reading them never
/// waits on a scan.
static SCAN_PROGRESS: std::sync::Mutex<Option<(&'static str, u32, u32)>> = std::sync::Mutex::new(None);
static LAST_STATUS: std::sync::Mutex<Option<(&'static str, serde_json::Value)>> = std::sync::Mutex::new(None);
/// Why the last lookup failed, if it did (the bitcoind chassis away, say),
/// so a page answered while the next lookup runs still says what's wrong.
static LAST_PROBLEM: std::sync::Mutex<Option<(&'static str, String)>> = std::sync::Mutex::new(None);

fn note_problem(network: &'static str, problem: Option<String>) {
    if let Ok(mut last) = LAST_PROBLEM.lock() {
        *last = problem.map(|problem| (network, problem));
    }
}
/// How long a status request waits for the lookup before answering from
/// what it saw last.
const BITCOIN_STATUS_WAIT: Duration = Duration::from_secs(5);

/// Whether the wallet has read the chain from bitcoind up to some tip: in
/// memory, or (nothing in memory yet) in its saved state, read without the
/// seed.
fn rpc_scan_finished(state: &Option<BitcoinState>, network: &str) -> bool {
    match state.as_ref() {
        Some(current) if current.key.1 == network => current.scanned && current.rpc_tip.is_some(),
        _ => saved_state_path(network)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|saved| saved["scanned"] == true && !saved["rpc_tip"].is_null()),
    }
}

fn note_scan_progress(network: &'static str, height: u32, tip: u32) {
    if let Ok(mut progress) = SCAN_PROGRESS.lock() {
        *progress = Some((network, height, tip));
    }
}

/// The page's answer while the wallet is busy or its first scan is running.
fn busy_bitcoin_status(net: &BitcoinNetwork) -> serde_json::Value {
    if let Some((_, status)) = LAST_STATUS.lock().ok().and_then(|last| last.clone()).filter(|(name, _)| *name == net.name) {
        let mut status = status;
        status["updating"] = serde_json::json!(true);
        if let Some((_, problem)) = LAST_PROBLEM.lock().ok().and_then(|p| p.clone()).filter(|(name, _)| *name == net.name) {
            status["problem"] = problem.into();
        }
        return status;
    }
    let progress = SCAN_PROGRESS.lock().ok().and_then(|p| *p).filter(|(name, _, _)| *name == net.name);
    let problem = LAST_PROBLEM.lock().ok().and_then(|p| p.clone()).filter(|(name, _)| *name == net.name).map(|(_, p)| p);
    serde_json::json!({
        "network": net.name,
        "problem": problem,
        "scanning": progress.map(|(_, height, tip)| serde_json::json!({ "height": height, "tip": tip })).unwrap_or(serde_json::json!({})),
        "explorer_tx": net.explorer_tx,
        "faucet": net.faucet,
        "test_money": net.test_money,
    })
}

/// Brings the in-memory wallet up to date with the chain: every block since
/// the last one applied - the first time, from the wallet's birthday (or
/// block 1 on regtest) - then the mempool. With a `deadline`, a scan that
/// hasn't reached the tip by then stops with `StillScanning`; its progress
/// is kept. A wallet with no birthday stops with `NeedsBirthday`.
async fn synced<'a>(
    state: &'a mut Option<BitcoinState>,
    seed: &wallet::Seed,
    net: &BitcoinNetwork,
    rpc: &BitcoinRpc,
    deadline: Option<Instant>,
) -> Result<&'a mut Wallet> {
    let key = (wallet_account_id(seed), net.name);
    if state.as_ref().is_none_or(|s| s.key != key) {
        *state = Some(match BitcoinState::load(&key, seed, net) {
            Some(loaded) => loaded,
            None => BitcoinState::fresh(key.clone(), seed, net)?,
        });
    }
    let current = state.as_mut().expect("just set");
    let (tip, _) = rpc.tip().await?;
    if let Some((height, hash)) = current.rpc_tip {
        if height > tip || rpc.block_hash(height).await? != hash {
            // The chain changed under the last block applied: start over.
            println!("chassis wallet: bitcoin chain reorganized below height {height}; rescanning");
            *current = BitcoinState::fresh(key.clone(), seed, net)?;
        }
    }
    // In chunks, each applied as soon as it arrives: the scan can
    // outlast the page's request (which the host cancels after
    // HOST_REQUEST_TIMEOUT), and progress kept in the shared state
    // lets the next request carry on instead of starting over -
    // which, once the chain took longer than one request to read
    // through a serving chassis, meant it never finished.
    let mut from = match (current.rpc_tip, current.scan_from) {
        (Some((height, _)), _) => height + 1,
        (None, Some(start)) => start,
        (None, None) => {
            let start = match wallet_birthday() {
                Some(birthday) => {
                    let start = first_height_since(rpc, birthday.saturating_sub(BITCOIN_BIRTHDAY_MARGIN_SECS), tip).await?.max(1);
                    println!("chassis wallet: scanning bitcoin {} from block {start}, the wallet's birthday", net.name);
                    start
                }
                None if net.name == REGTEST.name => 1,
                None => return Err(NeedsBirthday.into()),
            };
            current.scan_from = Some(start);
            start
        }
    };
    // At least one chunk per call, even past the deadline (the
    // birthday search can use it all up), so every call progresses.
    // With block filters, a chunk is RPC_FILTER_CHUNK blocks' filters and
    // only the blocks that match; without, whole blocks, and over iroh one
    // batch at a time: a chunk is read whole before the deadline is looked
    // at, and a serving chassis is slower.
    let mut first_chunk = true;
    while from <= tip {
        note_scan_progress(net.name, from - 1, tip);
        if !first_chunk && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(StillScanning { height: from - 1, tip }.into());
        }
        first_chunk = false;
        if filters_usable(rpc) {
            let to = (from + RPC_FILTER_CHUNK - 1).min(tip);
            match scan_with_filters(current, rpc, from, to).await {
                Ok(()) => {
                    current.persist();
                    from = to + 1;
                    continue;
                }
                Err(error) if is_filter_unavailable(&error) => {
                    println!("chassis wallet: no block filters from this bitcoind ({error:#}); reading whole blocks");
                    note_filters_unavailable(rpc);
                }
                Err(error) => return Err(reset_if_disconnected(current, &key, seed, net, error)),
            }
        }
        let chunk = if rpc.is_peer() { rpc.batch_size() as u32 } else { RPC_SYNC_CHUNK };
        let to = (from + chunk - 1).min(tip);
        for (height, block) in rpc.blocks(from, to).await? {
            apply_scanned_block(current, &block, height).map_err(|error| reset_if_disconnected(current, &key, seed, net, error))?;
        }
        // Saved chunk by chunk, so a restart mid-scan resumes too.
        current.persist();
        from = to + 1;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mempool = rpc.mempool().await?;
    current.wallet.apply_unconfirmed_txs(mempool.into_iter().map(|tx| (tx, now)));
    current.scanned = true;
    current.persist();
    Ok(&mut current.wallet)
}

/// Blocks whose filters one step of a filter scan reads.
const RPC_FILTER_CHUNK: u32 = 500;

/// A block failed to connect to the saved wallet: marks the error so
/// `reset_if_disconnected` starts the wallet over.
#[derive(Debug)]
struct Disconnected(String);

impl std::fmt::Display for Disconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Disconnected {}

/// Applies one block from bitcoind to the wallet and moves the scan's place
/// to it: straight on from the last block applied, or (the first block of a
/// scan from the birthday, a block a filter picked out, or a header marking
/// a chunk's end) joined to the wallet's latest checkpoint.
fn apply_scanned_block(current: &mut BitcoinState, block: &Block, height: u32) -> Result<()> {
    let follows = match current.rpc_tip {
        Some((last, _)) => last + 1 == height,
        None => height == 1,
    };
    let applied = if follows {
        current.wallet.apply_block(block, height).map_err(|error| error.to_string())
    } else {
        let base = current.wallet.latest_checkpoint().block_id();
        current.wallet.apply_block_connected_to(block, height, base).map_err(|error| error.to_string())
    };
    applied.map_err(|error| Disconnected(format!("block {height}: {error}")))?;
    current.rpc_tip = Some((height, block.block_hash()));
    Ok(())
}

/// The saved chain and bitcoind's no longer agree, and no later block
/// will connect either: start again, rather than fail the same way on
/// every look. Other errors pass through.
fn reset_if_disconnected(
    current: &mut BitcoinState,
    key: &(String, &'static str),
    seed: &wallet::Seed,
    net: &BitcoinNetwork,
    error: anyhow::Error,
) -> anyhow::Error {
    let Some(disconnected) = error.downcast_ref::<Disconnected>() else { return error };
    eprintln!("chassis wallet: bitcoin {disconnected} doesn't connect to the saved wallet; rescanning from the wallet's birthday");
    match BitcoinState::fresh(key.clone(), seed, net) {
        Ok(fresh) => {
            *current = fresh;
            current.persist();
            anyhow::anyhow!("the saved bitcoin wallet didn't match the chain, so it's reading the chain again from the wallet's birthday")
        }
        Err(fresh_error) => fresh_error,
    }
}

/// Every script the wallet watches: addresses handed out and the lookahead
/// past them.
fn watched_scripts(wallet: &Wallet) -> Vec<ScriptBuf> {
    wallet.spk_index().inner().all_spks().values().cloned().collect()
}

/// Reads blocks `from..=to` through their BIP 158 filters: each block's
/// filter (about 20 KB on mainnet) says whether it might hold one of the
/// wallet's scripts, and only those blocks are fetched whole. A block that
/// pays the wallet can reveal addresses past the lookahead, so the scripts
/// are refreshed after each block applied. The chunk's last block is then
/// recorded by its header alone, so the wallet knows the chain got there.
async fn scan_with_filters(current: &mut BitcoinState, rpc: &BitcoinRpc, from: u32, to: u32) -> Result<()> {
    let hashes = rpc.block_hashes(from, to).await?;
    let filters = rpc.block_filters(&hashes).await?;
    let mut scripts = watched_scripts(&current.wallet);
    for (offset, (hash, filter)) in hashes.iter().zip(&filters).enumerate() {
        let height = from + offset as u32;
        let matched = bdk_wallet::bitcoin::bip158::BlockFilter::new(filter)
            .match_any(hash, scripts.iter().map(|script| script.as_bytes()))
            .map_err(|error| anyhow::anyhow!("reading block {height}'s filter: {error}"))?;
        if !matched {
            continue;
        }
        let block = rpc.block(hash).await?;
        apply_scanned_block(current, &block, height)?;
        scripts = watched_scripts(&current.wallet);
    }
    if current.rpc_tip.map(|(height, _)| height) != Some(to) {
        let last = hashes.last().context("no blocks in the chunk")?;
        let header = rpc.block_header(last).await?;
        apply_scanned_block(current, &Block { header, txdata: Vec::new() }, to)?;
    }
    Ok(())
}

/// Bitcoinds found to keep no filters, and when: their scans read whole
/// blocks, and look again after FILTER_RECHECK (an index can be added).
static FILTERS_UNAVAILABLE: std::sync::Mutex<Option<HashMap<String, Instant>>> = std::sync::Mutex::new(None);
const FILTER_RECHECK: Duration = Duration::from_secs(30 * 60);

fn filters_usable(rpc: &BitcoinRpc) -> bool {
    let key = format!("{rpc:?}");
    let mut map = FILTERS_UNAVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    match map.get(&key) {
        Some(at) if at.elapsed() < FILTER_RECHECK => false,
        Some(_) => {
            map.remove(&key);
            true
        }
        None => true,
    }
}

fn note_filters_unavailable(rpc: &BitcoinRpc) {
    let mut map = FILTERS_UNAVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_with(HashMap::new).insert(format!("{rpc:?}"), Instant::now());
}

/// GET-like status for the wallet page: the next unused receive address,
/// the balance, and recent transactions. The lookup runs as its own task:
/// catching up on blocks through a serving chassis can outlast the page's
/// request, so the page waits BITCOIN_STATUS_WAIT and then gets the last
/// status (marked `updating`) or the scan's progress, while the lookup
/// carries on and the next refresh sees its result. One lookup at a time.
pub(crate) async fn bitcoin_status(seed: &wallet::Seed) -> Result<serde_json::Value> {
    static LOOKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering;
    let net = bitcoin_network()?;
    if LOOKING.swap(true, Ordering::AcqRel) {
        return Ok(busy_bitcoin_status(&net));
    }
    let seed = *seed;
    let mut lookup = tokio::spawn(async move {
        let result = bitcoin_status_now(&seed, net).await;
        note_problem(net.name, result.as_ref().err().map(|error| format!("{error:#}")));
        LOOKING.store(false, Ordering::Release);
        result
    });
    match tokio::time::timeout(BITCOIN_STATUS_WAIT, &mut lookup).await {
        Ok(joined) => joined.context("the bitcoin lookup stopped")?,
        Err(_) => {
            // Reported when it finishes, since nobody is waiting for it.
            tokio::spawn(async move {
                if let Ok(Err(error)) = lookup.await {
                    eprintln!("chassis wallet: bitcoin status: {error:#}");
                }
            });
            Ok(busy_bitcoin_status(&net))
        }
    }
}

async fn bitcoin_status_now(seed: &wallet::Seed, net: BitcoinNetwork) -> Result<serde_json::Value> {
    // No bitcoind yet: the card offers to choose one.
    if BitcoinRpc::from_settings()?.is_none() {
        return Ok(serde_json::json!({
            "network": net.name,
            "needs_bitcoind": true,
            "test_money": net.test_money,
        }));
    }
    let mut state = bitcoin_state().lock().await;
    if needs_birthday(&state, &net) {
        let suggested = wallet_config().and_then(wallet_created_at);
        return Ok(serde_json::json!({
            "network": net.name,
            "needs_birthday": true,
            "suggested_birthday": suggested,
            "explorer_tx": net.explorer_tx,
            "faucet": net.faucet,
            "test_money": net.test_money,
        }));
    }
    let backend = bitcoin_backend(&net).await?;
    // The first scan is the background scanner's job; the page only
    // reports how far it has got.
    if !rpc_scan_finished(&state, net.name) {
        return Ok(busy_bitcoin_status(&net));
    }
    let wallet = match synced(&mut state, seed, &net, &backend, Some(Instant::now() + BITCOIN_REQUEST_SCAN_BUDGET)).await {
        Ok(wallet) => wallet,
        Err(error) => {
            let Some(progress) = error.downcast_ref::<StillScanning>() else { return Err(error) };
            note_scan_progress(net.name, progress.height, progress.tip);
            return Ok(busy_bitcoin_status(&net));
        }
    };
    let address = wallet.next_unused_address(KeychainKind::External);
    let balance = wallet.balance();
    let mut recent: Vec<_> = wallet
        .transactions()
        .map(|tx| {
            let (sent, received) = wallet.sent_and_received(&tx.tx_node.tx);
            let confirmed_at = match tx.chain_position {
                bdk_wallet::chain::ChainPosition::Confirmed { anchor, .. } => Some(anchor.confirmation_time),
                _ => None,
            };
            (confirmed_at, tx.tx_node.txid, received.to_sat() as i64 - sent.to_sat() as i64)
        })
        .collect();
    // Unconfirmed first, then newest confirmed.
    recent.sort_by_key(|(at, _, _)| std::cmp::Reverse(at.unwrap_or(u64::MAX)));
    let recent: Vec<_> = recent
        .into_iter()
        .take(BITCOIN_RECENT_TXS)
        .map(|(at, txid, net_sats)| {
            serde_json::json!({ "txid": txid.to_string(), "net_sats": net_sats, "confirmed_at": at })
        })
        .collect();
    // Handing out an address is part of the wallet's state.
    if let Some(current) = state.as_mut() {
        current.persist();
    }
    let status = serde_json::json!({
        "network": net.name,
        "address": address.address.to_string(),
        "address_index": address.index,
        "confirmed_sats": balance.confirmed.to_sat(),
        "pending_sats": (balance.trusted_pending + balance.untrusted_pending).to_sat(),
        "spendable_sats": (balance.confirmed + balance.trusted_pending).to_sat(),
        "recent": recent,
        "explorer_tx": net.explorer_tx,
        "faucet": net.faucet,
        "test_money": net.test_money,
    });
    if let Ok(mut last) = LAST_STATUS.lock() {
        *last = Some((net.name, status.clone()));
    }
    Ok(status)
}

/// Builds, signs and broadcasts a payment of `sats` to `script_pubkey` from
/// this wallet (change comes back to it), at `fee_rate` sat/vB or the
/// backend's estimate. Returns the transaction and its fee in sats.
pub(crate) async fn bitcoin_pay_to_script(
    seed: &wallet::Seed,
    script_pubkey: ScriptBuf,
    sats: u64,
    fee_rate: Option<f64>,
) -> Result<(Transaction, u64)> {
    if sats == 0 {
        anyhow::bail!("enter an amount in sats");
    }
    let net = bitcoin_network()?;
    let backend = bitcoin_backend(&net).await?;
    let fee_rate = fee_rate_from_sat_vb(match fee_rate {
        Some(rate) => rate,
        None => fee_rate_sat_vb(&backend).await,
    });
    let mut state = bitcoin_state().lock().await;
    let wallet = synced(&mut state, seed, &net, &backend, Some(Instant::now() + BITCOIN_REQUEST_SCAN_BUDGET)).await?;
    let mut psbt = {
        let mut builder = wallet.build_tx();
        builder.add_recipient(script_pubkey, Amount::from_sat(sats)).fee_rate(fee_rate);
        builder.finish().map_err(|error| anyhow::anyhow!("building the transaction: {error}"))?
    };
    {
        let [(_, mut keys), (_, change_keys)] = descriptors_with_keys(seed, &net)?;
        keys.extend(change_keys);
        let signer = KeyMapWrapper::from(keys);
        psbt.sign(&signer, wallet.secp_ctx())
            .map_err(|(_, errors)| anyhow::anyhow!("signing: {errors:?}"))?;
    }
    if !wallet.finalize_psbt(&mut psbt, SignOptions::default()).context("finalizing the transaction")? {
        anyhow::bail!("couldn't sign every input of the transaction");
    }
    let fee = psbt.fee().context("reading the fee")?;
    let tx = psbt.extract_tx().context("extracting the transaction")?;
    let txid = backend.broadcast(&tx).await?;
    println!("chassis wallet: sent {sats} sats on bitcoin {} in {txid} (fee {} sats)", net.name, fee.to_sat());
    // Record it locally so the balance moves before the next sync sees it.
    wallet.apply_unconfirmed_txs([(tx.clone(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())]);
    if let Some(current) = state.as_mut() {
        current.persist();
    }
    Ok((tx, fee.to_sat()))
}

/// Sends `sats` to the address `to`.
pub(crate) async fn bitcoin_send(seed: &wallet::Seed, to: &str, sats: u64, fee_rate: Option<f64>) -> Result<serde_json::Value> {
    let net = bitcoin_network()?;
    let to = Address::from_str(to.trim())
        .context("that isn't a bitcoin address")?
        .require_network(net.network)
        .with_context(|| format!("that address isn't a {} address", net.name))?;
    let (tx, fee_sats) = bitcoin_pay_to_script(seed, to.script_pubkey(), sats, fee_rate).await?;
    Ok(serde_json::json!({ "txid": tx.compute_txid().to_string(), "fee_sats": fee_sats, "explorer_tx": net.explorer_tx }))
}

/// A fresh receive address of this wallet (for swap payouts).
pub(crate) async fn bitcoin_receive_script(seed: &wallet::Seed) -> Result<ScriptBuf> {
    let net = bitcoin_network()?;
    let backend = bitcoin_backend(&net).await?;
    let mut state = bitcoin_state().lock().await;
    let wallet = synced(&mut state, seed, &net, &backend, Some(Instant::now() + BITCOIN_REQUEST_SCAN_BUDGET)).await?;
    let script = wallet.reveal_next_address(KeychainKind::External).address.script_pubkey();
    if let Some(current) = state.as_mut() {
        current.persist();
    }
    Ok(script)
}

/// Carries a bitcoind wallet's first scan on in the background, a slice at
/// a time, so it finishes whether or not the wallet page is open. It holds
/// the words' seed only while a scan is unfinished (one Keychain read per
/// scan), and stops once the scan reaches the tip; requests keep the wallet
/// current after that.
pub(crate) fn spawn_bitcoin_scanner() {
    tokio::spawn(async move {
        let mut seed: Option<wallet::Seed> = None;
        let mut last_error = String::new();
        loop {
            let busy = match scan_in_background(&mut seed).await {
                Ok(busy) => busy,
                Err(error) => {
                    let error = format!("{error:#}");
                    if error != last_error {
                        eprintln!("chassis wallet: background bitcoin scan: {error}");
                        last_error = error;
                    }
                    false
                }
            };
            if !busy {
                seed = None;
            }
            // Yield between slices so a waiting request gets the wallet.
            tokio::time::sleep(if busy { Duration::from_millis(200) } else { BITCOIN_BACKGROUND_SCAN_IDLE }).await;
        }
    });
}

/// One slice of the background scan; true while there is more to read.
async fn scan_in_background(seed: &mut Option<wallet::Seed>) -> Result<bool> {
    let Some(config) = wallet_config() else { return Ok(false) };
    if !wallet_exists(config) || BitcoinRpc::from_settings()?.is_none() {
        return Ok(false);
    }
    let net = bitcoin_network()?;
    {
        let state = bitcoin_state().lock().await;
        if rpc_scan_finished(&state, net.name) || needs_birthday(&state, &net) {
            return Ok(false);
        }
    }
    let backend = match bitcoin_backend(&net).await {
        Ok(backend) => backend,
        Err(error) => {
            note_problem(net.name, Some(format!("{error:#}")));
            return Err(error);
        }
    };
    note_problem(net.name, None);
    if seed.is_none() {
        *seed = Some(load_wallet_seed(config).await?);
    }
    let words = seed.as_ref().expect("just loaded");
    let mut state = bitcoin_state().lock().await;
    match synced(&mut state, words, &net, &backend, Some(Instant::now() + BITCOIN_BACKGROUND_SCAN_SLICE)).await {
        Ok(_) => {
            println!("chassis wallet: bitcoin {} scan reached the tip", net.name);
            Ok(false)
        }
        Err(error) if error.downcast_ref::<StillScanning>().is_some() => Ok(true),
        // The wallet page asks the owner; nothing to do until then.
        Err(error) if error.downcast_ref::<NeedsBirthday>().is_some() => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bdk_wallet::bitcoin::hashes::Hash;

    // BIP-86's vector is 12 words, which the wallet itself refuses (it wants
    // 24), so the seed comes straight from BIP-39 here.
    fn abandon_about_seed() -> wallet::Seed {
        bip39::Mnemonic::parse("abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about")
            .unwrap()
            .to_seed("")
    }

    // BIP-86's own test vector: this mnemonic, no passphrase, mainnet coin
    // type, gives bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr
    // at m/86'/0'/0'/0/0. Checked through the wallet's own descriptors on
    // mainnet, so a mainnet wallet shows the same addresses as Sparrow.
    #[test]
    fn bip86_test_vector() {
        let seed = abandon_about_seed();
        let [(receive, _), _] = descriptors_with_keys(&seed, &MAINNET).unwrap();
        let address = receive.at_derivation_index(0).unwrap().address(Network::Bitcoin).unwrap();
        assert_eq!(address.to_string(), "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr");
    }

    #[test]
    fn bitcoin_network_must_match_stellar() {
        let pick = |value, stellar| bitcoin_network_for(value, stellar).map(|net| net.name);
        assert_eq!(pick(None, &STELLAR_TESTNET).unwrap(), "testnet4");
        assert_eq!(pick(None, &STELLAR_MAINNET).unwrap(), "mainnet");
        assert_eq!(pick(Some("regtest"), &STELLAR_TESTNET).unwrap(), "regtest");
        assert_eq!(pick(Some("mainnet"), &STELLAR_MAINNET).unwrap(), "mainnet");
        assert!(pick(Some("mainnet"), &STELLAR_TESTNET).is_err());
        assert!(pick(Some("signet"), &STELLAR_MAINNET).is_err());
        assert!(pick(Some("bitcoin"), &STELLAR_MAINNET).is_err());
    }

    #[test]
    fn saved_state_loads_back_and_only_for_the_same_words() {
        let seed = abandon_about_seed();
        let key = (wallet_account_id(&seed), REGTEST.name);
        let mut state = BitcoinState::fresh(key.clone(), &seed, &REGTEST).unwrap();
        for _ in 0..3 {
            state.wallet.reveal_next_address(KeychainKind::External);
        }
        state.rpc_tip = Some((7, BlockHash::all_zeros()));
        state.scanned = true;
        state.persist(); // no wallet directory in tests: folds in, writes nothing
        let saved = SavedBitcoinState {
            account: key.0.clone(),
            network: key.1.to_string(),
            scanned: state.scanned,
            rpc_tip: state.rpc_tip,
            changeset: state.changeset.clone(),
        };
        let json = serde_json::to_vec(&saved).unwrap();
        let back: SavedBitcoinState = serde_json::from_slice(&json).unwrap();
        let mut loaded = BitcoinState::from_saved(back, &key, &seed, &REGTEST).expect("loads");
        assert_eq!(loaded.rpc_tip, Some((7, BlockHash::all_zeros())));
        assert!(loaded.scanned);
        // The three handed-out addresses are remembered: the next is the fourth.
        assert_eq!(loaded.wallet.reveal_next_address(KeychainKind::External).index, 3);
        // Other words, or another network, start fresh.
        let other = wallet::seed_from_phrase(&wallet::new_phrase().unwrap(), "").unwrap();
        let again: SavedBitcoinState = serde_json::from_slice(&json).unwrap();
        assert!(BitcoinState::from_saved(again, &(wallet_account_id(&other), REGTEST.name), &other, &REGTEST).is_none());
        let again: SavedBitcoinState = serde_json::from_slice(&json).unwrap();
        assert!(BitcoinState::from_saved(again, &(key.0.clone(), SIGNET.name), &seed, &SIGNET).is_none());
    }

    #[test]
    fn signet_wallet_hands_out_test_addresses() {
        let seed = abandon_about_seed();
        let mut wallet = watch_only_wallet(&seed, &SIGNET).unwrap();
        let address = wallet.next_unused_address(KeychainKind::External).address.to_string();
        assert!(address.starts_with("tb1p"), "{address}");
    }

    // 4919's mainnet file, 2026-12-07: a bitcoind scan had applied blocks
    // up to 5470 when an Esplora sync added the tip, 979204. Block 5471
    // then never connected. Such a file is discarded, not continued.
    #[test]
    fn a_chain_from_two_sources_is_discarded() {
        let seed = abandon_about_seed();
        let key = (wallet_account_id(&seed), REGTEST.name);
        let state = BitcoinState::fresh(key.clone(), &seed, &REGTEST).unwrap();
        let saved = |rpc_tip: Option<u32>, scanned: bool, extra: Option<u32>| {
            let mut changeset = state.changeset.clone();
            let hash = |n: u32| BlockHash::from_byte_array([n as u8 + 1; 32]);
            if let Some(height) = rpc_tip {
                changeset.local_chain.blocks.insert(height, Some(hash(height)));
            }
            if let Some(height) = extra {
                changeset.local_chain.blocks.insert(height, Some(hash(height)));
            }
            SavedBitcoinState {
                account: key.0.clone(),
                network: key.1.to_string(),
                scanned,
                rpc_tip: rpc_tip.map(|height| (height, hash(height))),
                changeset,
            }
        };
        // Only blocks bitcoind gave it: kept.
        assert!(mixed_chain(&saved(Some(5470), false, None)).is_none());
        assert!(mixed_chain(&saved(Some(5470), true, None)).is_none());
        assert!(mixed_chain(&saved(None, false, None)).is_none());
        // A tip past what bitcoind applied, or an Esplora-only scan: discarded.
        assert!(mixed_chain(&saved(Some(5470), true, Some(979204))).is_some());
        assert!(mixed_chain(&saved(None, true, None)).is_some());
        assert!(mixed_chain(&saved(None, false, Some(165181))).is_some());
        assert!(BitcoinState::from_saved(saved(Some(5470), true, Some(979204)), &key, &seed, &REGTEST).is_none());
    }

    #[test]
    fn mainnet_is_refused() {
        // SAFETY: tests in this module don't read the variable concurrently.
        unsafe { std::env::set_var(BITCOIN_NETWORK_ENV, "bitcoin") };
        assert!(bitcoin_network().is_err());
        unsafe { std::env::remove_var(BITCOIN_NETWORK_ENV) };
    }
}
