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
// BDK keeps the wallet. It sees the chain through an Esplora server
// (Blockstream's or mempool.space's), or through a bitcoind of your own
// when BOTTOM_UP_BITCOIN_RPC_URL is set (src/bitcoin_rpc.rs) - the only way
// to reach regtest. Either way nothing runs in the background and a
// sleeping Mac misses nothing: every look is a fresh query. An Esplora
// server learns this wallet's addresses; BOTTOM_UP_BITCOIN_ESPLORA_URL
// points it at your own.
//
// The wallet held in memory has only public keys. Signing derives the
// private keys from the seed for that one transaction and drops them.
//
// BOTTOM_UP_BITCOIN_NETWORK picks mainnet, signet, testnet4 or regtest. It
// must match the Stellar network (src/stellar_network.rs): mainnet with
// mainnet, a test network with testnet. Left unset, it follows Stellar:
// mainnet on a mainnet chassis, testnet4 otherwise.

use std::str::FromStr;

use bdk_esplora::{esplora_client, EsploraAsyncExt};
use bdk_wallet::{
    bitcoin::{bip32::Xpriv, secp256k1::Secp256k1, Address, Amount, BlockHash, FeeRate, Network, ScriptBuf, Transaction, Txid},
    descriptor::IntoWalletDescriptor,
    miniscript::descriptor::KeyMapWrapper,
    chain::Merge,
    ChangeSet, KeychainKind, SignOptions, Wallet,
};

pub(crate) const BITCOIN_NETWORK_ENV: &str = "BOTTOM_UP_BITCOIN_NETWORK";
pub(crate) const BITCOIN_ESPLORA_URL_ENV: &str = "BOTTOM_UP_BITCOIN_ESPLORA_URL";
// Addresses past the last used one to check before deciding none further on
// were ever used (BIP-44's gap limit is 20; this wallet only ever hands out
// the next unused one, so a small gap is enough and far fewer queries).
const BITCOIN_STOP_GAP: usize = 10;
const BITCOIN_PARALLEL_REQUESTS: usize = 4;
// Confirmation target for the fee estimate, in blocks.
const BITCOIN_FEE_TARGET_BLOCKS: u16 = 6;
const BITCOIN_RECENT_TXS: usize = 10;
// When nothing gives an estimate (regtest), in sat/vB.
const BITCOIN_FALLBACK_FEE_RATE: f64 = 2.0;

#[derive(Clone, Copy)]
pub(crate) struct BitcoinNetwork {
    pub(crate) network: Network,
    pub(crate) name: &'static str,
    /// Empty: no public Esplora server, so a bitcoind is required.
    esplora: &'static str,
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
    esplora: "https://blockstream.info/api",
    rpc_chain: "main",
    explorer_tx: "https://mempool.space/tx/",
    faucet: "",
    coin_type: 0,
    test_money: false,
};

const SIGNET: BitcoinNetwork = BitcoinNetwork {
    network: Network::Signet,
    name: "signet",
    // Blockstream's, not mempool.space's: mempool.space was seen stalling
    // every request from this client for minutes after one full scan.
    esplora: "https://blockstream.info/signet/api",
    rpc_chain: "signet",
    explorer_tx: "https://blockstream.info/signet/tx/",
    faucet: "https://bitcoinsignetfaucet.com/",
    coin_type: 1,
    test_money: true,
};
const TESTNET4: BitcoinNetwork = BitcoinNetwork {
    network: Network::Testnet4,
    name: "testnet4",
    esplora: "https://mempool.space/testnet4/api",
    rpc_chain: "testnet4",
    explorer_tx: "https://mempool.space/testnet4/tx/",
    faucet: "https://mempool.space/testnet4/faucet",
    coin_type: 1,
    test_money: true,
};
const REGTEST: BitcoinNetwork = BitcoinNetwork {
    network: Network::Regtest,
    name: "regtest",
    esplora: "",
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
    bitcoin_network_for(std::env::var(BITCOIN_NETWORK_ENV).ok().as_deref(), stellar())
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
            "{BITCOIN_NETWORK_ENV} is {} but {STELLAR_NETWORK_ENV} is {}: use mainnet for both, or test networks for both",
            net.name,
            stellar.name
        );
    }
    Ok(net)
}

fn esplora_url(net: &BitcoinNetwork) -> String {
    std::env::var(BITCOIN_ESPLORA_URL_ENV)
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| net.esplora.to_string())
}

/// Blocks fetched and applied at a time when scanning with bitcoind.
const RPC_SYNC_CHUNK: u32 = 100;

/// How this chassis sees the bitcoin chain.
pub(crate) enum BitcoinBackend {
    Esplora(esplora_client::AsyncClient),
    Rpc(BitcoinRpc),
}

pub(crate) async fn bitcoin_backend(net: &BitcoinNetwork) -> Result<BitcoinBackend> {
    if let Some(rpc) = BitcoinRpc::from_settings()? {
        let chain = rpc.chain().await?;
        if chain != net.rpc_chain {
            anyhow::bail!("{BITCOIN_RPC_URL_ENV} is a {chain} bitcoind, but {BITCOIN_NETWORK_ENV} is {}", net.name);
        }
        return Ok(BitcoinBackend::Rpc(rpc));
    }
    let url = esplora_url(net);
    if url.is_empty() {
        anyhow::bail!("{} has no public Esplora server: set {BITCOIN_RPC_URL_ENV} and {BITCOIN_RPC_AUTH_FILE_ENV}", net.name);
    }
    Ok(BitcoinBackend::Esplora(
        esplora_client::Builder::new(&url).timeout(20).build_async().context("building the Esplora client")?,
    ))
}

impl BitcoinBackend {
    pub(crate) async fn broadcast(&self, tx: &Transaction) -> Result<Txid> {
        match self {
            Self::Esplora(client) => {
                client.broadcast(tx).await.context("broadcasting the transaction")?;
                Ok(tx.compute_txid())
            }
            Self::Rpc(rpc) => rpc.broadcast(tx).await.context("broadcasting the transaction"),
        }
    }

    async fn fee_rate_sat_vb(&self) -> f64 {
        let estimate = match self {
            Self::Esplora(client) => client
                .get_fee_estimates()
                .await
                .ok()
                .and_then(|estimates| esplora_client::convert_fee_rate(BITCOIN_FEE_TARGET_BLOCKS as usize, estimates))
                .map(f64::from),
            Self::Rpc(rpc) => rpc.fee_rate(BITCOIN_FEE_TARGET_BLOCKS).await,
        };
        estimate.unwrap_or(BITCOIN_FALLBACK_FEE_RATE).max(1.0)
    }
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

impl BitcoinState {
    fn fresh(key: (String, &'static str), seed: &wallet::Seed, net: &BitcoinNetwork) -> Result<Self> {
        let mut wallet = watch_only_wallet(seed, net)?;
        // A new wallet stages its descriptors, network and genesis block.
        let changeset = wallet.take_staged().unwrap_or_default();
        Ok(Self { key, wallet, scanned: false, rpc_tip: None, changeset })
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
        let [(receive, _), (change, _)] = descriptors_with_keys(seed, net).ok()?;
        let loaded = Wallet::load()
            .descriptor(KeychainKind::External, Some(receive))
            .descriptor(KeychainKind::Internal, Some(change))
            .check_network(net.network)
            .load_wallet_no_persist(saved.changeset.clone());
        match loaded {
            Ok(Some(wallet)) => {
                println!("chassis wallet: loaded the bitcoin {} wallet, last block applied {:?}", net.name, saved.rpc_tip.map(|(h, _)| h));
                Some(Self { key: key.clone(), wallet, scanned: saved.scanned, rpc_tip: saved.rpc_tip, changeset: saved.changeset })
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
        let Some(staged) = self.wallet.take_staged() else { return };
        self.changeset.merge(staged);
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

/// Brings the in-memory wallet up to date with the chain. Esplora: a full
/// scan the first time (finds every address ever used from these words),
/// then just the addresses already known. bitcoind: every block since the
/// last one applied (all of them the first time, which is fine for regtest
/// and nothing else), then the mempool.
async fn synced<'a>(
    state: &'a mut Option<BitcoinState>,
    seed: &wallet::Seed,
    net: &BitcoinNetwork,
    backend: &BitcoinBackend,
) -> Result<&'a mut Wallet> {
    let key = (wallet_account_id(seed), net.name);
    if state.as_ref().is_none_or(|s| s.key != key) {
        *state = Some(match BitcoinState::load(&key, seed, net) {
            Some(loaded) => loaded,
            None => BitcoinState::fresh(key.clone(), seed, net)?,
        });
    }
    let current = state.as_mut().expect("just set");
    match backend {
        BitcoinBackend::Esplora(client) => {
            if current.scanned {
                let request = current.wallet.start_sync_with_revealed_spks();
                let update = client.sync(request, BITCOIN_PARALLEL_REQUESTS).await.context("syncing with the Esplora server")?;
                current.wallet.apply_update(update).context("applying the bitcoin sync")?;
                current.persist();
            } else {
                let request = current.wallet.start_full_scan();
                let update = client
                    .full_scan(request, BITCOIN_STOP_GAP, BITCOIN_PARALLEL_REQUESTS)
                    .await
                    .context("scanning with the Esplora server")?;
                current.wallet.apply_update(update).context("applying the bitcoin scan")?;
                current.scanned = true;
                current.persist();
            }
        }
        BitcoinBackend::Rpc(rpc) => {
            let (tip, _) = rpc.tip().await?;
            if let Some((height, hash)) = current.rpc_tip {
                if height > tip || rpc.block_hash(height).await? != hash {
                    // The chain changed under the last block applied: start over.
                    println!("chassis wallet: bitcoin chain reorganized below height {height}; rescanning");
                    *current = BitcoinState::fresh(key, seed, net)?;
                }
            }
            // In chunks, each applied as soon as it arrives: the scan can
            // outlast the page's request (which the host cancels after
            // HOST_REQUEST_TIMEOUT), and progress kept in the shared state
            // lets the next request carry on instead of starting over -
            // which, once the chain took longer than one request to read
            // through a serving chassis, meant it never finished.
            let mut from = current.rpc_tip.map_or(1, |(height, _)| height + 1);
            while from <= tip {
                let to = (from + RPC_SYNC_CHUNK - 1).min(tip);
                for (height, block) in rpc.blocks(from, to).await? {
                    current.wallet.apply_block(&block, height).context("applying a block")?;
                    current.rpc_tip = Some((height, block.block_hash()));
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
        }
    }
    Ok(&mut current.wallet)
}

/// GET-like status for the wallet page: the next unused receive address,
/// the balance, and recent transactions.
pub(crate) async fn bitcoin_status(seed: &wallet::Seed) -> Result<serde_json::Value> {
    let net = bitcoin_network()?;
    let backend = bitcoin_backend(&net).await?;
    let mut state = bitcoin_state().lock().await;
    let wallet = synced(&mut state, seed, &net, &backend).await?;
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
    Ok(serde_json::json!({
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
    }))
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
        None => backend.fee_rate_sat_vb().await,
    });
    let mut state = bitcoin_state().lock().await;
    let wallet = synced(&mut state, seed, &net, &backend).await?;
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
    let wallet = synced(&mut state, seed, &net, &backend).await?;
    let script = wallet.reveal_next_address(KeychainKind::External).address.script_pubkey();
    if let Some(current) = state.as_mut() {
        current.persist();
    }
    Ok(script)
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

    // Talks to the default signet Esplora server, with a throwaway random seed:
    // cargo test --release live_signet -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_signet() {
        let phrase = wallet::new_phrase().unwrap();
        let seed = wallet::seed_from_phrase(&phrase, "").unwrap();
        let status = bitcoin_status(&seed).await.unwrap();
        println!("{status:#}");
        assert_eq!(status["network"], "signet");
        assert_eq!(status["confirmed_sats"], 0);
        // A second look syncs only the known addresses.
        let again = bitcoin_status(&seed).await.unwrap();
        assert_eq!(again["address"], status["address"]);
        // An empty wallet can't pay: the builder must say so, nothing is broadcast.
        let to = status["address"].as_str().unwrap();
        let error = bitcoin_send(&seed, to, 1_000, None).await.unwrap_err();
        println!("send from an empty wallet: {error:#}");
        assert!(format!("{error:#}").to_lowercase().contains("insufficient"), "{error:#}");
        // A mainnet address is refused before anything is built.
        let error = bitcoin_send(&seed, "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr", 1_000, None).await.unwrap_err();
        println!("mainnet address: {error:#}");
    }


    #[test]
    fn mainnet_is_refused() {
        // SAFETY: tests in this module don't read the variable concurrently.
        unsafe { std::env::set_var(BITCOIN_NETWORK_ENV, "bitcoin") };
        assert!(bitcoin_network().is_err());
        unsafe { std::env::remove_var(BITCOIN_NETWORK_ENV) };
    }
}
