use super::*;

// ---------------------------------------------------------------------
// BTC/USDC swaps between two chassis, over iroh
// ---------------------------------------------------------------------
//
// The maker has USDC and wants bitcoin; the taker has bitcoin and wants
// USDC. Settlement is the pair of hash time locks in src/swap_escrow.rs
// (Stellar) and src/swap_htlc.rs (bitcoin), locked to the same sha256:
//
//   maker                                         taker
//   Hello  ------------------------------------>  (its Stellar account)
//   escrow the USDC, locked to sha256(secret)
//   Offer  ------------------------------------>  shown on the wallet page;
//                                                 checked against Horizon
//                                                 [owner clicks Accept]
//                                                 lock the BTC in the HTLC
//          <------------------------------------  Locked
//   wait for confirmations, redeem the BTC
//   (publishes the secret on bitcoin)
//   Redeemed ---------------------------------->  read the secret from the
//                                                 redeem; claim the USDC
//   after reclaim_after: close the escrow
//
// Timing is what keeps it fair. With W = the swap window:
//   reclaim_after = offer + W         the maker can take the USDC back
//   refund_after  = reclaim_after - W/3   the taker can take the BTC back
//   the maker redeems only before refund_after - W/6, so its redeem lands
//   before any refund can, and the taker then has at least W/2 to claim
//   the USDC before the maker could reclaim it.
//
// After the owner's Accept, everything runs on its own from the swap's
// saved record (DATA_DIR wallet dir, swaps/<id>.json), across restarts.
// Messages are only accepted from the swap's counterparty; nothing a peer
// sends is trusted until it's checked on-chain or on Horizon.
//
// Bitcoin side needs a bitcoind backend (BOTTOM_UP_BITCOIN_RPC_URL): finding
// the transaction that spends the HTLC is a bitcoind query here.

use bdk_wallet::bitcoin::{
    hashes::{sha256, Hash},
    OutPoint, ScriptBuf, Txid,
};
use iroh::EndpointId;

pub(crate) const SWAP_ALPN: &[u8] = b"chassis/swap/1";
pub(crate) const SWAP_WINDOW_ENV: &str = "BOTTOM_UP_SWAP_WINDOW_SECS";
const SWAP_WINDOW_DEFAULT: u64 = 6 * 3600;
const SWAP_WINDOW_MIN: u64 = 300;
/// The shortest window either side accepts on mainnet, signet and testnet4. Bitcoin
/// judges the refund's time lock by median time past, which runs about an
/// hour behind the clock with 10-minute blocks, so the taker's refund
/// becomes valid about an hour after `refund_after`. A maker running
/// changed code could redeem during that hour; W/3 (the time from
/// `refund_after` to `reclaim_after`) has to leave the taker room to claim
/// after it. Regtest keeps SWAP_WINDOW_MIN for quick tests.
const SWAP_WINDOW_FLOOR_PUBLIC: u64 = 6 * 3600;
/// The longest window either side accepts: a maker that never redeems ties
/// up the taker's bitcoin for 2W/3.
const SWAP_WINDOW_MAX: u64 = 48 * 3600;
/// Windows the wallet page offers besides this chassis's default.
const SWAP_WINDOW_PRESETS: [u64; 3] = [6 * 3600, 12 * 3600, 24 * 3600];
/// How far an offer's `reclaim_after` may sit past now + its window, for
/// the two chassis's clocks and the time the offer spent in transit.
const SWAP_OFFER_CLOCK_SLACK: u64 = 600;
const SWAP_CONFIRMATIONS: u32 = 1;
const SWAP_TICK: Duration = Duration::from_secs(10);
const SWAP_MESSAGE_MAX: usize = 64 * 1024;
const SWAP_DIAL_TIMEOUT: Duration = Duration::from_secs(30);
/// After a send to a peer fails, wait this long before the next try, then
/// twice as long after each further failure, up to SWAP_BACKOFF_MAX. Any
/// message from that peer ends the wait.
const SWAP_BACKOFF_MIN: Duration = Duration::from_secs(30);
const SWAP_BACKOFF_MAX: Duration = Duration::from_secs(600);
const SWAP_MAX_INCOMING: usize = 20;
/// How long a request waits for a quote (taker) or a decision (maker).
const REQUEST_SECS: u64 = 15 * 60;
const SWAPS_DIR: &str = "swaps";
/// Stellar checks a transaction's earliest time against the last ledger's
/// close time, which runs a few seconds behind the wall clock; submitting
/// the reclaim or close the moment `reclaim_after` passes got tx_too_early.
const STELLAR_CLOCK_MARGIN: u64 = 30;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// This chassis's default window: BOTTOM_UP_SWAP_WINDOW_SECS, kept within
/// the network's limits.
pub(crate) fn swap_window() -> u64 {
    let (floor, max) = swap_window_limits(&current_network_name());
    std::env::var(SWAP_WINDOW_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(SWAP_WINDOW_DEFAULT)
        .clamp(floor, max)
}

fn current_network_name() -> String {
    bitcoin_network().map(|n| n.name.to_string()).unwrap_or_default()
}

/// The shortest and longest window accepted on a bitcoin network.
fn swap_window_limits(network: &str) -> (u64, u64) {
    let floor = if network == "regtest" { SWAP_WINDOW_MIN } else { SWAP_WINDOW_FLOOR_PUBLIC };
    (floor, SWAP_WINDOW_MAX)
}

/// The windows the offer form lists: the default and the presets that fit
/// the network's limits.
fn swap_window_choices() -> Vec<u64> {
    let (floor, max) = swap_window_limits(&current_network_name());
    let mut choices: Vec<u64> = SWAP_WINDOW_PRESETS.iter().copied().filter(|w| (floor..=max).contains(w)).collect();
    choices.push(swap_window());
    choices.sort_unstable();
    choices.dedup();
    choices
}

/// Why an offer's window or reclaim time isn't acceptable, if it isn't.
fn offer_timing_problem(network: &str, window: u64, reclaim_after: u64, now: u64) -> Option<String> {
    let (floor, max) = swap_window_limits(network);
    if window < floor {
        return Some(format!("the offer's window is {window} s; on {network} this chassis needs at least {floor} s"));
    }
    if window > max {
        return Some(format!("the offer's window is {window} s; this chassis accepts at most {max} s"));
    }
    if reclaim_after > now + window + SWAP_OFFER_CLOCK_SLACK {
        return Some("the offer's escrow runs longer than its window says".into());
    }
    None
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SwapRole {
    Maker,
    Taker,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SwapState {
    /// Taker: asked a maker for a quote, waiting for it.
    Requested,
    /// Maker: a taker's request waiting for the owner's decision.
    RequestIn,
    /// Maker: quoted; waiting for the taker to create the escrow.
    Quoted,
    /// Maker: the quote's time ran out unused; nothing was escrowed.
    Lapsed,
    /// Maker: escrow sealed and offered, waiting for the taker's BTC.
    Offered,
    /// Taker: an offer waiting for the owner's decision.
    Incoming,
    /// Taker: the owner said no.
    Declined,
    /// Taker: BTC locked, waiting for the maker to redeem it.
    Locked,
    /// Maker: BTC redeemed; waits for the redeem to confirm and closes the escrow
    /// (a quoted one once its USDC is claimed, an offered one after reclaim_after).
    BtcRedeemed,
    /// Maker: the taker never locked in time; taking the USDC back.
    Reclaiming,
    /// Taker: the maker never redeemed; the refund is broadcast and is
    /// rebroadcast with a higher fee until it confirms.
    Refunding,
    /// Taker: the maker never redeemed; BTC refunded.
    Refunded,
    /// Taker: USDC claimed. Maker: escrow closed.
    Done,
    /// Taker: the offer's time ran out before acceptance.
    Expired,
    /// Taker: the maker took the bitcoin, but the USDC went back to the
    /// maker (the reclaim landed) before this chassis claimed it.
    Lost,
}

impl SwapState {
    fn finished(self) -> bool {
        matches!(self, Self::Declined | Self::Refunded | Self::Done | Self::Expired | Self::Lost | Self::Lapsed)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SwapLock {
    pub(crate) txid: String,
    pub(crate) vout: u32,
    /// Chain height around the time it was made, where a search for its
    /// spender starts.
    pub(crate) from_height: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SwapRecord {
    pub(crate) id: String,
    pub(crate) role: SwapRole,
    /// The counterparty chassis's endpoint id.
    pub(crate) peer: String,
    pub(crate) state: SwapState,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    pub(crate) btc_network: String,
    pub(crate) btc_sats: u64,
    pub(crate) usdc_stroops: i64,
    pub(crate) hash: String,
    /// The maker's from the start; the taker's once read off bitcoin.
    #[serde(default)]
    pub(crate) preimage: Option<String>,
    pub(crate) maker_stellar: String,
    pub(crate) taker_stellar: String,
    pub(crate) maker_btc_key: String,
    #[serde(default)]
    pub(crate) taker_btc_key: Option<String>,
    pub(crate) escrow: EscrowOffer,
    pub(crate) reclaim_after: u64,
    pub(crate) window: u64,
    #[serde(default)]
    pub(crate) refund_after: Option<u64>,
    pub(crate) confirmations: u32,
    #[serde(default)]
    pub(crate) lock: Option<SwapLock>,
    #[serde(default)]
    pub(crate) btc_redeem_txid: Option<String>,
    #[serde(default)]
    pub(crate) btc_refund_txid: Option<String>,
    #[serde(default)]
    pub(crate) stellar_txs: Vec<String>,
    /// A message for the counterparty that hasn't been acknowledged yet.
    #[serde(default)]
    pub(crate) outbox: Option<SwapMessage>,
    /// Taker: the escrow check's verdict ("ok" or why not).
    #[serde(default)]
    pub(crate) validation: Option<String>,
    /// The taker's signature over the escrow's buyer transaction (hex), sent
    /// in `Locked`. With the secret, the maker can deliver the USDC itself.
    #[serde(default)]
    pub(crate) taker_claim_signature: Option<String>,
    /// Maker: the USDC has reached the taker (whoever submitted the claim).
    #[serde(default)]
    pub(crate) taker_paid: bool,
    /// Maker: the taker said no, so the escrow only waits for its reclaim.
    #[serde(default)]
    pub(crate) taker_declined: bool,
    /// This side's spend of the lock (the maker's redeem or the taker's
    /// refund), tended until it confirms.
    #[serde(default)]
    pub(crate) btc_spend: Option<BtcSpend>,
    /// A quoted swap's creation transaction, limits and fees (absent for an
    /// offered swap, whose maker created the escrow itself).
    #[serde(default)]
    pub(crate) quote: Option<QuoteInfo>,
    /// The latest thing worth telling the owner.
    #[serde(default)]
    pub(crate) note: String,
}

/// A spend of the bitcoin lock that `tend_spend` replaces with a higher fee
/// until it confirms.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct BtcSpend {
    /// The version last broadcast.
    pub(crate) txid: String,
    /// Where it pays (script hex), so every replacement pays the same place.
    pub(crate) to: String,
    /// Its fee rate, sat/vB.
    pub(crate) fee_rate: f64,
    /// The chain tip when it was broadcast.
    pub(crate) height: u32,
    #[serde(default)]
    pub(crate) confirmed: bool,
}

/// What `tend_spend` found.
#[derive(Debug)]
pub(crate) enum SpendStatus {
    Confirmed,
    /// Still unconfirmed; why, for the note.
    Pending(String),
    /// Something else spent the lock (the other side's redeem or refund).
    SpentElsewhere(bdk_wallet::bitcoin::Transaction),
}

/// The fee rate for replacing an unconfirmed spend that paid `old` sat/vB:
/// bitcoind's next-block estimate or a quarter more than before, whichever
/// is higher, and always at least 1 sat/vB more (what a replacement must
/// add). None once the fee would pass half the locked coins: past that the
/// spend is left as it is.
pub(crate) fn bumped_fee_rate(old: f64, estimate: Option<f64>, value_sats: u64) -> Option<f64> {
    let rate = estimate.unwrap_or(0.0).max(old * 1.25).max(old + 1.0);
    let cap = (value_sats / 2) as f64 / swap_htlc::HTLC_SPEND_VBYTES as f64;
    let rate = rate.min(cap.floor());
    (rate >= old + 1.0).then_some(rate)
}

/// Keeps a broadcast spend of the lock moving. Confirmed once bitcoind
/// shows it in a block. Otherwise, once a block has passed since it was
/// broadcast (or bitcoind no longer knows it), it is rebuilt at
/// `bumped_fee_rate` and broadcast again, replacing the earlier version.
pub(crate) async fn tend_spend(
    rpc: &bitcoin_rpc::BitcoinRpc,
    spend: &mut BtcSpend,
    outpoint: OutPoint,
    from_height: u32,
    value_sats: u64,
    rebuild: impl Fn(f64, ScriptBuf) -> Result<bdk_wallet::bitcoin::Transaction>,
) -> Result<SpendStatus> {
    if spend.confirmed {
        return Ok(SpendStatus::Confirmed);
    }
    let to = ScriptBuf::from_hex(&spend.to).context("bad spend script")?;
    let txid: Txid = spend.txid.parse().context("bad spend txid")?;
    let (tip, _) = rpc.tip().await?;
    match rpc.transaction(&txid).await? {
        Some((_, confirmations)) if confirmations > 0 => {
            spend.confirmed = true;
            return Ok(SpendStatus::Confirmed);
        }
        Some(_) if tip <= spend.height => {
            return Ok(SpendStatus::Pending(format!("in the mempool at {} sat/vB", spend.fee_rate)));
        }
        Some(_) => {}
        None => {
            // Gone from bitcoind's view: another spend may have taken the
            // lock, perhaps an earlier version of this one.
            if let Some(spender) = rpc.spender(&outpoint, from_height).await? {
                if spender.output.first().is_some_and(|out| out.script_pubkey == to) {
                    spend.txid = spender.compute_txid().to_string();
                    let confirmed = rpc.transaction(&spender.compute_txid()).await?.is_some_and(|(_, c)| c > 0);
                    spend.confirmed = confirmed;
                    return Ok(if confirmed { SpendStatus::Confirmed } else { SpendStatus::Pending("in the mempool".into()) });
                }
                return Ok(SpendStatus::SpentElsewhere(spender));
            }
        }
    }
    let Some(rate) = bumped_fee_rate(spend.fee_rate, rpc.fee_rate(1).await, value_sats) else {
        // At the cap: make sure the current version is still out there.
        let _ = rpc.broadcast(&rebuild(spend.fee_rate, to)?).await;
        return Ok(SpendStatus::Pending(format!("unconfirmed at {} sat/vB, the most this swap will pay", spend.fee_rate)));
    };
    let replacement = rebuild(rate, to)?;
    match rpc.broadcast(&replacement).await {
        Ok(new_txid) => {
            println!("chassis: bitcoin spend {} replaced by {new_txid} at {rate} sat/vB", spend.txid);
            *spend = BtcSpend { txid: new_txid.to_string(), to: spend.to.clone(), fee_rate: rate, height: tip, confirmed: false };
            Ok(SpendStatus::Pending(format!("rebroadcast at {rate} sat/vB")))
        }
        Err(error) => Ok(SpendStatus::Pending(format!("raising the fee to {rate} sat/vB failed (will retry): {error:#}"))),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum SwapMessage {
    Hello,
    Offer {
        swap_id: String,
        btc_network: String,
        btc_sats: u64,
        usdc_stroops: i64,
        hash: String,
        maker_stellar: String,
        taker_stellar: String,
        maker_btc_key: String,
        escrow: EscrowOffer,
        reclaim_after: u64,
        window: u64,
        confirmations: u32,
    },
    Locked {
        swap_id: String,
        txid: String,
        vout: u32,
        refund_after: u64,
        taker_btc_key: String,
        /// The taker's signature over the buyer transaction; absent from
        /// chassis built before the maker could deliver the claim.
        #[serde(default)]
        claim_signature: Option<String>,
    },
    Redeemed {
        swap_id: String,
        txid: String,
    },
    Declined {
        swap_id: String,
    },
    /// Taker to maker: please quote these terms. The owner agreed to them
    /// by sending it, so a matching quote is taken without asking again.
    Request {
        swap_id: String,
        btc_network: String,
        btc_sats: u64,
        usdc_stroops: i64,
        taker_stellar: String,
        window: u64,
    },
    /// Maker to taker: the escrow as one pre-signed transaction, for the
    /// taker to check and submit within the quote's time limit.
    Quote {
        swap_id: String,
        hash: String,
        maker_stellar: String,
        maker_btc_key: String,
        escrow: EscrowOffer,
        quote: QuoteInfo,
        confirmations: u32,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct SwapReply {
    pub(crate) ok: bool,
    #[serde(default)]
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) stellar_account: Option<String>,
    #[serde(default)]
    pub(crate) btc_network: Option<String>,
}

// ---------------------------------------------------------------- storage

static SWAPS_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static SWAP_ENDPOINT: OnceLock<Endpoint> = OnceLock::new();

fn swaps_lock() -> &'static tokio::sync::Mutex<()> {
    SWAPS_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn swaps_dir(config: &WalletConfig) -> PathBuf {
    config.dir.join(SWAPS_DIR)
}

fn valid_swap_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn load_swaps(config: &WalletConfig) -> Vec<SwapRecord> {
    let Ok(entries) = std::fs::read_dir(swaps_dir(config)) else {
        return Vec::new();
    };
    let mut swaps: Vec<SwapRecord> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    swaps.sort_by_key(|s| std::cmp::Reverse(s.created_at));
    swaps
}

fn load_swap(config: &WalletConfig, id: &str) -> Result<SwapRecord> {
    if !valid_swap_id(id) {
        anyhow::bail!("no such swap");
    }
    let bytes = std::fs::read(swaps_dir(config).join(format!("{id}.json"))).context("no such swap")?;
    serde_json::from_slice(&bytes).context("reading the swap record")
}

fn save_swap(config: &WalletConfig, swap: &mut SwapRecord) -> Result<()> {
    swap.updated_at = now_secs();
    let dir = swaps_dir(config);
    std::fs::create_dir_all(&dir).context("creating the swaps directory")?;
    // Written whole to a new file, then renamed over the old one, so a
    // crash never leaves a half-written record.
    let path = dir.join(format!("{}.json", swap.id));
    let temporary = dir.join(format!("{}.json.new", swap.id));
    let _ = std::fs::remove_file(&temporary);
    write_private_file(&temporary, &serde_json::to_vec_pretty(swap)?)?;
    std::fs::rename(&temporary, &path).with_context(|| format!("saving {}", path.display()))
}

/// What the wallet page shows: everything but the secret.
fn public_view(swap: &SwapRecord) -> serde_json::Value {
    let mut value = serde_json::to_value(swap).unwrap_or_default();
    if let Some(object) = value.as_object_mut() {
        object.remove("preimage");
        object.remove("outbox");
        object.insert("finished".into(), swap.state.finished().into());
    }
    value
}

// ---------------------------------------------------------------- transport

async fn send_message(endpoint: &Endpoint, peer: &str, message: &SwapMessage) -> Result<SwapReply> {
    let peer: EndpointId = peer.parse().context("that isn't a chassis endpoint id")?;
    let exchange = async {
        let connection = endpoint.connect(peer, SWAP_ALPN).await.context("connecting to the other chassis")?;
        let (mut send, mut recv) = connection.open_bi().await.context("opening a stream")?;
        send.write_all(&serde_json::to_vec(message)?).await.context("sending")?;
        send.finish().context("finishing the request")?;
        let reply = recv.read_to_end(SWAP_MESSAGE_MAX).await.context("reading the reply")?;
        connection.close(0u32.into(), b"done");
        serde_json::from_slice::<SwapReply>(&reply).context("parsing the reply")
    };
    tokio::time::timeout(SWAP_DIAL_TIMEOUT, exchange).await.context("the other chassis didn't answer in time")?
}

// Delivering the outbox. A send to a chassis that's down waits out
// SWAP_DIAL_TIMEOUT, so sends never happen under swaps_lock (which would
// hold up every other swap, the owner's clicks and incoming messages), run
// one task per message, and back off from peers that don't answer.

/// Per peer: when the next send may be tried, and the current wait.
fn peer_backoff() -> &'static std::sync::Mutex<HashMap<String, (Instant, Duration)>> {
    static BACKOFF: OnceLock<std::sync::Mutex<HashMap<String, (Instant, Duration)>>> = OnceLock::new();
    BACKOFF.get_or_init(Default::default)
}

fn backoff_waiting(peer: &str) -> bool {
    let backoff = peer_backoff().lock().unwrap_or_else(|e| e.into_inner());
    backoff.get(peer).is_some_and(|(next, _)| Instant::now() < *next)
}

/// Records a failed send; returns how long until the next try.
fn backoff_failed(peer: &str) -> Duration {
    let mut backoff = peer_backoff().lock().unwrap_or_else(|e| e.into_inner());
    let wait = backoff.get(peer).map_or(SWAP_BACKOFF_MIN, |(_, wait)| (*wait * 2).min(SWAP_BACKOFF_MAX));
    backoff.insert(peer.to_string(), (Instant::now() + wait, wait));
    wait
}

/// The peer answered or got in touch: it's up, so stop waiting.
fn backoff_reset(peer: &str) {
    peer_backoff().lock().unwrap_or_else(|e| e.into_inner()).remove(peer);
}

/// Swaps whose message is being sent right now, so one isn't sent twice at
/// once by the driver and an owner action.
fn deliveries_in_flight() -> &'static std::sync::Mutex<HashSet<String>> {
    static IN_FLIGHT: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Sends swap `id`'s pending message, if any, and clears it once the peer
/// acknowledges it. Holds swaps_lock only to read and to record the result,
/// never during the send.
async fn deliver_outbox(endpoint: &Endpoint, config: &'static WalletConfig, id: &str) {
    if !deliveries_in_flight().lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_string()) {
        return; // already on its way
    }
    let pending = {
        let _guard = swaps_lock().lock().await;
        load_swap(config, id).ok().and_then(|swap| swap.outbox.clone().map(|message| (swap.peer, message)))
    };
    if let Some((peer, message)) = pending {
        if !backoff_waiting(&peer) {
            let result = send_message(endpoint, &peer, &message).await;
            let _guard = swaps_lock().lock().await;
            if let Ok(mut swap) = load_swap(config, id) {
                // Only the message that was sent; a newer one waits its turn.
                if swap.outbox.as_ref() == Some(&message) {
                    match result {
                        Ok(reply) if reply.ok => {
                            backoff_reset(&peer);
                            swap.outbox = None;
                            if matches!(message, SwapMessage::Offer { .. }) {
                                swap.note = "offered; waiting for the other chassis to accept and lock its bitcoin".into();
                            }
                        }
                        Ok(reply) => {
                            backoff_reset(&peer);
                            swap.note = format!("the other chassis refused a message: {}", reply.error.unwrap_or_default());
                            swap.outbox = None;
                        }
                        Err(error) => {
                            let wait = backoff_failed(&peer);
                            eprintln!("chassis swap {id}: couldn't reach {peer} (next try in {}s): {error:#}", wait.as_secs());
                            // Until the offer arrives, reaching the peer is
                            // what the swap waits on. Later messages only
                            // keep the peer informed; the swap moves on what
                            // the chains show, so its note stays.
                            if matches!(message, SwapMessage::Offer { .. }) {
                                swap.note = format!("couldn't reach the other chassis yet; trying again in {}s", wait.as_secs());
                            }
                        }
                    }
                    if let Err(error) = save_swap(config, &mut swap) {
                        eprintln!("chassis swap {id}: saving: {error:#}");
                    }
                }
            }
        }
    }
    deliveries_in_flight().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
}

#[derive(Debug, Clone)]
pub(crate) struct SwapProtocol;

impl iroh::protocol::ProtocolHandler for SwapProtocol {
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), iroh::protocol::AcceptError> {
        let peer = connection.remote_id().to_string();
        // It's up: anything waiting for it goes out on the driver's next pass.
        backoff_reset(&peer);
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let reply = match recv.read_to_end(SWAP_MESSAGE_MAX).await {
                Ok(bytes) => match serde_json::from_slice::<SwapMessage>(&bytes) {
                    Ok(message) => handle_message(&peer, message).await.unwrap_or_else(|error| SwapReply {
                        ok: false,
                        error: Some(format!("{error:#}")),
                        ..Default::default()
                    }),
                    Err(error) => SwapReply { ok: false, error: Some(format!("not a swap message: {error}")), ..Default::default() },
                },
                Err(error) => SwapReply { ok: false, error: Some(format!("reading: {error}")), ..Default::default() },
            };
            let _ = send.write_all(&serde_json::to_vec(&reply).unwrap_or_default()).await;
            let _ = send.finish();
        }
        Ok(())
    }
}

async fn handle_message(peer: &str, message: SwapMessage) -> Result<SwapReply> {
    let config = wallet_config().context("this chassis has no wallet")?;
    if !wallet_exists(config) {
        anyhow::bail!("this chassis has no wallet yet");
    }
    let seed = load_wallet_seed(config).await?;
    let net = bitcoin_network()?;
    let ok = SwapReply { ok: true, ..Default::default() };
    let _guard = swaps_lock().lock().await;
    match message {
        SwapMessage::Hello => Ok(SwapReply {
            ok: true,
            stellar_account: Some(wallet_account_id(&seed)),
            btc_network: Some(net.name.to_string()),
            ..Default::default()
        }),
        SwapMessage::Offer {
            swap_id,
            btc_network,
            btc_sats,
            usdc_stroops,
            hash,
            maker_stellar,
            taker_stellar,
            maker_btc_key,
            escrow,
            reclaim_after,
            window,
            confirmations,
        } => {
            if !valid_swap_id(&swap_id) || load_swap(config, &swap_id).is_ok() {
                if load_swap(config, &swap_id).is_ok_and(|s| s.peer == peer) {
                    return Ok(ok); // a resend
                }
                anyhow::bail!("bad or duplicate swap id");
            }
            if btc_network != net.name {
                anyhow::bail!("this chassis swaps on bitcoin {}, not {btc_network}", net.name);
            }
            if taker_stellar != wallet_account_id(&seed) {
                anyhow::bail!("the offer names a different Stellar account");
            }
            let pending = load_swaps(config).iter().filter(|s| s.state == SwapState::Incoming).count();
            if pending >= SWAP_MAX_INCOMING {
                anyhow::bail!("this chassis has too many offers waiting");
            }
            let hash_bytes: [u8; 32] = hex::decode(&hash).ok().and_then(|h| h.try_into().ok()).context("bad hash")?;
            swap_htlc::parse_public(&maker_btc_key)?;
            if btc_sats == 0 || usdc_stroops <= 0 || confirmations == 0 || confirmations > 6 {
                anyhow::bail!("the offer's terms don't make sense");
            }
            let now = now_secs();
            if let Some(problem) = offer_timing_problem(net.name, window, reclaim_after, now) {
                anyhow::bail!(problem);
            }
            let mut swap = SwapRecord {
                id: swap_id,
                role: SwapRole::Taker,
                peer: peer.to_string(),
                state: SwapState::Incoming,
                created_at: now,
                updated_at: now,
                btc_network,
                btc_sats,
                usdc_stroops,
                hash,
                preimage: None,
                maker_stellar,
                taker_stellar,
                maker_btc_key,
                taker_btc_key: None,
                escrow,
                reclaim_after,
                window,
                refund_after: None,
                confirmations,
                lock: None,
                btc_redeem_txid: None,
                btc_refund_txid: None,
                stellar_txs: Vec::new(),
                outbox: None,
                validation: None,
                taker_claim_signature: None,
                taker_paid: false,
                taker_declined: false,
                btc_spend: None,
                quote: None,
                note: "offer received; checking the escrow on Stellar".into(),
            };
            let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
            swap.validation = Some(
                match validate_escrow(&http, &swap.escrow, &swap.maker_stellar, &swap.taker_stellar, usdc_stroops, hash_bytes, reclaim_after).await {
                    Ok(()) => "ok".to_string(),
                    Err(error) => format!("{error:#}"),
                },
            );
            swap.note = if swap.validation.as_deref() == Some("ok") {
                "offer received; the escrow checks out - accept or decline it".into()
            } else {
                "offer received, but the escrow doesn't check out".into()
            };
            println!("chassis swap: offer {} from {peer}: {}", swap.id, swap.validation.as_deref().unwrap_or_default());
            save_swap(config, &mut swap)?;
            Ok(ok)
        }
        SwapMessage::Locked { swap_id, txid, vout, refund_after, taker_btc_key, claim_signature } => {
            let mut swap = load_swap(config, &swap_id)?;
            if swap.peer != peer || swap.role != SwapRole::Maker {
                anyhow::bail!("no such swap with this chassis");
            }
            if swap.lock.is_some() {
                return Ok(ok); // a resend
            }
            if swap.state != SwapState::Offered && swap.state != SwapState::Quoted {
                anyhow::bail!("this swap is no longer waiting for bitcoin");
            }
            txid.parse::<Txid>().context("bad txid")?;
            swap_htlc::parse_public(&taker_btc_key)?;
            swap.lock = Some(SwapLock { txid, vout, from_height: 0 });
            swap.refund_after = Some(refund_after);
            swap.taker_btc_key = Some(taker_btc_key);
            // Kept only if it really is the taker's signature over the buyer
            // transaction; otherwise the taker claims for itself, as before.
            swap.taker_claim_signature =
                claim_signature.filter(|signature| claim_signature_valid(&swap.escrow, &swap.taker_stellar, signature));
            swap.note = "the taker says it locked the bitcoin; checking".into();
            save_swap(config, &mut swap)?;
            Ok(ok)
        }
        SwapMessage::Redeemed { swap_id, .. } => {
            let mut swap = load_swap(config, &swap_id)?;
            if swap.peer != peer || swap.role != SwapRole::Taker {
                anyhow::bail!("no such swap with this chassis");
            }
            // Only news while still waiting; the maker may already have
            // delivered the USDC, and this arrives after the swap is done.
            if swap.state == SwapState::Locked {
                swap.note = "the maker says it redeemed the bitcoin; looking for the secret".into();
                save_swap(config, &mut swap)?;
            }
            Ok(ok)
        }
        SwapMessage::Declined { swap_id } => {
            let mut swap = load_swap(config, &swap_id)?;
            if swap.peer != peer {
                anyhow::bail!("no such swap with this chassis");
            }
            match (swap.role, swap.state) {
                (SwapRole::Taker, SwapState::Requested) => {
                    swap.state = SwapState::Declined;
                    swap.note = "the maker declined the request".into();
                }
                (SwapRole::Taker, _) => return Ok(ok),
                (SwapRole::Maker, SwapState::RequestIn) => {
                    swap.state = SwapState::Declined;
                    swap.note = "the taker withdrew the request".into();
                }
                (SwapRole::Maker, SwapState::Quoted) => {
                    // The quote can't be withdrawn; it lapses at its time limit.
                    swap.taker_declined = true;
                    swap.note = "the taker didn't take the quote; it lapses at its time limit".into();
                }
                (SwapRole::Maker, _) => {
                    swap.taker_declined = true;
                    swap.note = "the taker declined; the USDC comes back when the swap window ends (the escrow can't release it sooner)".into();
                }
            }
            save_swap(config, &mut swap)?;
            Ok(ok)
        }
        SwapMessage::Request { swap_id, btc_network, btc_sats, usdc_stroops, taker_stellar, window } => {
            if !valid_swap_id(&swap_id) || load_swap(config, &swap_id).is_ok() {
                if load_swap(config, &swap_id).is_ok_and(|s| s.peer == peer) {
                    return Ok(ok); // a resend
                }
                anyhow::bail!("bad or duplicate swap id");
            }
            if btc_network != net.name {
                anyhow::bail!("this chassis swaps on bitcoin {}, not {btc_network}", net.name);
            }
            if btc_sats == 0 || usdc_stroops <= 0 {
                anyhow::bail!("the request's amounts don't make sense");
            }
            let (floor, max) = swap_window_limits(net.name);
            if !(floor..=max).contains(&window) {
                anyhow::bail!("the request's window is {window} s; this chassis takes {floor} to {max} s");
            }
            wallet::decode_stellar_account_id(&taker_stellar).context("the request's Stellar account")?;
            let pending = load_swaps(config).iter().filter(|s| s.state == SwapState::RequestIn).count();
            if pending >= SWAP_MAX_INCOMING {
                anyhow::bail!("this chassis has too many requests waiting");
            }
            let mut swap = new_record(&swap_id, SwapRole::Maker, SwapState::RequestIn, peer, net.name, btc_sats, usdc_stroops, window);
            swap.maker_stellar = wallet_account_id(&seed);
            swap.taker_stellar = taker_stellar;
            swap.note = "a request for a quote; quote or decline it".into();
            save_swap(config, &mut swap)?;
            Ok(ok)
        }
        SwapMessage::Quote { swap_id, hash, maker_stellar, maker_btc_key, escrow, quote, confirmations } => {
            let mut swap = load_swap(config, &swap_id)?;
            if swap.peer != peer || swap.role != SwapRole::Taker {
                anyhow::bail!("no such swap with this chassis");
            }
            if swap.state != SwapState::Requested || swap.quote.is_some() {
                return Ok(ok); // a resend, or too late
            }
            let checked = (|| -> Result<()> {
                if confirmations == 0 || confirmations > 6 {
                    anyhow::bail!("{confirmations} confirmations");
                }
                swap_htlc::parse_public(&maker_btc_key)?;
                let hash_bytes: [u8; 32] = hex::decode(&hash).ok().and_then(|h| h.try_into().ok()).context("bad hash")?;
                check_quote(&escrow, &quote, &maker_stellar, &swap.taker_stellar, swap.usdc_stroops, hash_bytes, swap.window, now_secs())
            })();
            match checked {
                Ok(()) => {
                    swap.hash = hash;
                    swap.maker_stellar = maker_stellar;
                    swap.maker_btc_key = maker_btc_key;
                    swap.escrow = escrow;
                    swap.quote = Some(quote);
                    swap.confirmations = confirmations;
                    swap.note = "quote received and checked; creating the escrow".into();
                    save_swap(config, &mut swap)?;
                    // Taken at once: the quote is good for seconds.
                    tokio::spawn(take_quote(config, swap_id));
                }
                Err(error) => {
                    swap.state = SwapState::Declined;
                    swap.note = format!("refused the maker's quote: {error:#}");
                    swap.outbox = Some(SwapMessage::Declined { swap_id: swap.id.clone() });
                    save_swap(config, &mut swap)?;
                }
            }
            Ok(ok)
        }
    }
}

/// A swap record with only its terms filled in.
#[allow(clippy::too_many_arguments)]
fn new_record(id: &str, role: SwapRole, state: SwapState, peer: &str, btc_network: &str, btc_sats: u64, usdc_stroops: i64, window: u64) -> SwapRecord {
    let now = now_secs();
    SwapRecord {
        id: id.to_string(),
        role,
        peer: peer.to_string(),
        state,
        created_at: now,
        updated_at: now,
        btc_network: btc_network.to_string(),
        btc_sats,
        usdc_stroops,
        hash: String::new(),
        preimage: None,
        maker_stellar: String::new(),
        taker_stellar: String::new(),
        maker_btc_key: String::new(),
        taker_btc_key: None,
        escrow: EscrowOffer::default(),
        reclaim_after: 0,
        window,
        refund_after: None,
        confirmations: SWAP_CONFIRMATIONS,
        lock: None,
        btc_redeem_txid: None,
        btc_refund_txid: None,
        stellar_txs: Vec::new(),
        outbox: None,
        validation: None,
        taker_claim_signature: None,
        taker_paid: false,
        taker_declined: false,
        btc_spend: None,
        quote: None,
        note: String::new(),
    }
}

// ---------------------------------------------------------------- owner actions

async fn bitcoind() -> Result<(BitcoinNetwork, BitcoinRpc)> {
    let net = bitcoin_network()?;
    match bitcoin_backend(&net).await? {
        BitcoinBackend::Rpc(rpc) => Ok((net, rpc)),
        BitcoinBackend::Esplora(_) if std::env::var_os(BITCOIN_RPC_PEER_ENV).is_some() => {
            anyhow::bail!("swaps need a bitcoind, and the chassis serving it ({BITCOIN_RPC_PEER_ENV}) isn't answering")
        }
        BitcoinBackend::Esplora(_) => anyhow::bail!("swaps need a bitcoind backend: set {BITCOIN_RPC_URL_ENV} and {BITCOIN_RPC_AUTH_FILE_ENV}"),
    }
}

/// Maker: escrows `usdc_stroops` and offers it to `peer` for `btc_sats`.
pub(crate) async fn swap_offer(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    peer: &str,
    btc_sats: u64,
    usdc_stroops: i64,
    window: Option<u64>,
) -> Result<serde_json::Value> {
    if btc_sats == 0 || usdc_stroops <= 0 {
        anyhow::bail!("enter both amounts");
    }
    let window = window.unwrap_or_else(swap_window);
    let (floor, max) = swap_window_limits(&current_network_name());
    if !(floor..=max).contains(&window) {
        anyhow::bail!("the swap window must be between {floor} and {max} seconds on this network");
    }
    let peer = peer.trim();
    if peer.parse::<EndpointId>().is_err() {
        anyhow::bail!("that isn't a chassis endpoint id");
    }
    if peer == endpoint.id().to_string() {
        anyhow::bail!("that's this chassis");
    }
    let (net, _) = bitcoind().await?;
    let seed = load_wallet_seed(config).await?;
    let hello = send_message(endpoint, peer, &SwapMessage::Hello).await?;
    let taker_stellar = hello.stellar_account.context(hello.error.unwrap_or_else(|| "the other chassis has no wallet".into()))?;
    if hello.btc_network.as_deref() != Some(net.name) {
        anyhow::bail!("the other chassis is on bitcoin {}, this one on {}", hello.btc_network.unwrap_or_default(), net.name);
    }
    let mut id_bytes = [0u8; 16];
    let mut preimage = [0u8; 32];
    getrandom::getrandom(&mut id_bytes).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    getrandom::getrandom(&mut preimage).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    let id = hex::encode(id_bytes);
    let hash = sha256::Hash::hash(&preimage).to_byte_array();
    let reclaim_after = now_secs() + window;
    let maker_key = swap_htlc::swap_key(&seed, net.network, &id)?;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;
    let escrow = create_escrow(&http, &seed, &taker_stellar, usdc_stroops, hash, reclaim_after).await?;
    let now = now_secs();
    let mut swap = SwapRecord {
        id: id.clone(),
        role: SwapRole::Maker,
        peer: peer.to_string(),
        state: SwapState::Offered,
        created_at: now,
        updated_at: now,
        btc_network: net.name.to_string(),
        btc_sats,
        usdc_stroops,
        hash: hex::encode(hash),
        preimage: Some(hex::encode(preimage)),
        maker_stellar: wallet_account_id(&seed),
        taker_stellar,
        maker_btc_key: swap_htlc::public_hex(&maker_key),
        taker_btc_key: None,
        escrow,
        reclaim_after,
        window,
        refund_after: None,
        confirmations: SWAP_CONFIRMATIONS,
        lock: None,
        btc_redeem_txid: None,
        btc_refund_txid: None,
        stellar_txs: Vec::new(),
        outbox: None,
        validation: None,
        taker_claim_signature: None,
        taker_paid: false,
        taker_declined: false,
        btc_spend: None,
        quote: None,
        note: "escrow sealed; offering it".into(),
    };
    swap.outbox = Some(SwapMessage::Offer {
        swap_id: swap.id.clone(),
        btc_network: swap.btc_network.clone(),
        btc_sats,
        usdc_stroops,
        hash: swap.hash.clone(),
        maker_stellar: swap.maker_stellar.clone(),
        taker_stellar: swap.taker_stellar.clone(),
        maker_btc_key: swap.maker_btc_key.clone(),
        escrow: swap.escrow.clone(),
        reclaim_after,
        window,
        confirmations: swap.confirmations,
    });
    {
        let _guard = swaps_lock().lock().await;
        save_swap(config, &mut swap)?;
    }
    deliver_outbox(endpoint, config, &id).await;
    Ok(public_view(&load_swap(config, &id)?))
}

/// Taker: locks the bitcoin for an incoming offer the owner accepted.
pub(crate) async fn swap_accept(endpoint: &Endpoint, config: &'static WalletConfig, id: &str) -> Result<serde_json::Value> {
    let (net, rpc) = bitcoind().await?;
    let seed = load_wallet_seed(config).await?;
    let _guard = swaps_lock().lock().await;
    let mut swap = load_swap(config, id)?;
    if swap.role != SwapRole::Taker || swap.state != SwapState::Incoming {
        anyhow::bail!("this swap isn't waiting for acceptance");
    }
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    // Check the escrow again now, not just when the offer arrived.
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    validate_escrow(&http, &swap.escrow, &swap.maker_stellar, &swap.taker_stellar, swap.usdc_stroops, hash, swap.reclaim_after).await?;
    lock_bitcoin(config, &seed, &net, &rpc, &mut swap, hash).await?;
    drop(_guard);
    deliver_outbox(endpoint, config, id).await;
    Ok(public_view(&load_swap(config, id)?))
}

/// Taker: locks the bitcoin for an escrow already checked, and queues
/// `Locked`. Refuses when too little of the window is left.
async fn lock_bitcoin(
    config: &'static WalletConfig,
    seed: &wallet::Seed,
    net: &BitcoinNetwork,
    rpc: &bitcoin_rpc::BitcoinRpc,
    swap: &mut SwapRecord,
    hash: [u8; 32],
) -> Result<()> {
    let seed = *seed;
    let refund_after = swap.reclaim_after - swap.window / 3;
    let now = now_secs();
    if refund_after < now + swap.window / 3 {
        swap.state = SwapState::Expired;
        swap.note = "too late to accept safely: the escrow's time is running out".into();
        save_swap(config, swap)?;
        anyhow::bail!("too late to accept this offer safely");
    }
    let taker_key = swap_htlc::swap_key(&seed, net.network, &swap.id)?;
    let maker_key = swap_htlc::parse_public(&swap.maker_btc_key)?;
    let script = swap_htlc::htlc_script(&hash, &maker_key, refund_after, &bdk_wallet::bitcoin::secp256k1::PublicKey::from_secret_key(&bdk_wallet::bitcoin::secp256k1::Secp256k1::new(), &taker_key))?;
    let script_pubkey = ScriptBuf::new_p2wsh(&script.wscript_hash());
    let (from_height, _) = rpc.tip().await?;
    // Saved before the bitcoin moves, so a crash mid-way still knows the
    // refund terms.
    swap.refund_after = Some(refund_after);
    swap.taker_btc_key = Some(swap_htlc::public_hex(&taker_key));
    swap.taker_claim_signature = Some(taker_claim_signature(&seed, &swap.escrow)?);
    save_swap(config, swap)?;
    let (tx, _) = bitcoin_pay_to_script(&seed, script_pubkey.clone(), swap.btc_sats, None).await?;
    let vout = tx.output.iter().position(|o| o.script_pubkey == script_pubkey).context("lock output missing")? as u32;
    let txid = tx.compute_txid().to_string();
    println!("chassis swap {}: locked {} sats in {txid}:{vout}, refundable after {refund_after}", swap.id, swap.btc_sats);
    swap.lock = Some(SwapLock { txid: txid.clone(), vout, from_height });
    swap.state = SwapState::Locked;
    swap.note = "bitcoin locked; waiting for the maker to redeem it".into();
    swap.outbox = Some(SwapMessage::Locked {
        swap_id: swap.id.clone(),
        txid,
        vout,
        refund_after,
        taker_btc_key: swap.taker_btc_key.clone().unwrap_or_default(),
        claim_signature: swap.taker_claim_signature.clone(),
    });
    save_swap(config, swap)
}

/// Taker: asks `peer` for a quote: `usdc_stroops` for `btc_sats`, escrowed
/// for `window`. Sending it is the owner's agreement: a quote matching it
/// is checked and taken without asking again.
pub(crate) async fn swap_request(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    peer: &str,
    btc_sats: u64,
    usdc_stroops: i64,
    window: Option<u64>,
) -> Result<serde_json::Value> {
    if btc_sats == 0 || usdc_stroops <= 0 {
        anyhow::bail!("enter both amounts");
    }
    let window = window.unwrap_or_else(swap_window);
    let net = bitcoin_network()?;
    let (floor, max) = swap_window_limits(net.name);
    if !(floor..=max).contains(&window) {
        anyhow::bail!("the swap window must be between {floor} and {max} seconds on this network");
    }
    let peer = peer.trim();
    if peer.parse::<EndpointId>().is_err() {
        anyhow::bail!("that isn't a chassis endpoint id");
    }
    if peer == endpoint.id().to_string() {
        anyhow::bail!("that's this chassis");
    }
    // Taking the quote needs bitcoind; find out now, not after the maker
    // has quoted and the quote has lapsed.
    bitcoind().await?;
    let seed = load_wallet_seed(config).await?;
    let taker_stellar = wallet_account_id(&seed);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    let account = stellar_account(&http, &taker_stellar).await?.context("this wallet's Stellar account isn't funded yet")?;
    if usdc_balance(&account).is_none() {
        anyhow::bail!("this wallet has no USDC trustline yet");
    }
    let mut id_bytes = [0u8; 16];
    getrandom::getrandom(&mut id_bytes).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    let id = hex::encode(id_bytes);
    let mut swap = new_record(&id, SwapRole::Taker, SwapState::Requested, peer, net.name, btc_sats, usdc_stroops, window);
    swap.taker_stellar = taker_stellar.clone();
    swap.note = "asked for a quote; waiting for the maker".into();
    swap.outbox = Some(SwapMessage::Request { swap_id: id.clone(), btc_network: net.name.to_string(), btc_sats, usdc_stroops, taker_stellar, window });
    {
        let _guard = swaps_lock().lock().await;
        save_swap(config, &mut swap)?;
    }
    deliver_outbox(endpoint, config, &id).await;
    Ok(public_view(&load_swap(config, &id)?))
}

/// Maker: quotes a request - signs the escrow as one transaction and sends
/// it. Nothing is on Stellar until the taker submits it, within QUOTE_SECS.
pub(crate) async fn swap_quote(endpoint: &Endpoint, config: &'static WalletConfig, id: &str) -> Result<serde_json::Value> {
    // Watching for the taker's lock and redeeming it needs bitcoind.
    bitcoind().await?;
    let net = bitcoin_network()?;
    let seed = load_wallet_seed(config).await?;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    {
        let _guard = swaps_lock().lock().await;
        let mut swap = load_swap(config, id)?;
        if swap.role != SwapRole::Maker || swap.state != SwapState::RequestIn {
            anyhow::bail!("this swap isn't a request waiting for a quote");
        }
        let mut preimage = [0u8; 32];
        getrandom::getrandom(&mut preimage).map_err(|e| anyhow::anyhow!("random: {e}"))?;
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let maker_key = swap_htlc::swap_key(&seed, net.network, &swap.id)?;
        let (escrow, quote) = make_quote(&http, &seed, &swap.taker_stellar, swap.usdc_stroops, hash, swap.window).await?;
        swap.hash = hex::encode(hash);
        swap.preimage = Some(hex::encode(preimage));
        swap.maker_btc_key = swap_htlc::public_hex(&maker_key);
        swap.escrow = escrow.clone();
        swap.quote = Some(quote.clone());
        swap.state = SwapState::Quoted;
        swap.note = "quoted; waiting for the taker to create the escrow".into();
        swap.outbox = Some(SwapMessage::Quote {
            swap_id: swap.id.clone(),
            hash: swap.hash.clone(),
            maker_stellar: swap.maker_stellar.clone(),
            maker_btc_key: swap.maker_btc_key.clone(),
            escrow,
            quote,
            confirmations: swap.confirmations,
        });
        save_swap(config, &mut swap)?;
        // The quote is good for seconds: send it now, not after a backoff.
        backoff_reset(&swap.peer);
    }
    deliver_outbox(endpoint, config, id).await;
    Ok(public_view(&load_swap(config, id)?))
}

/// Taker: submits a checked quote, creating the escrow, checks the escrow
/// on Horizon, and locks the bitcoin. Run as its own task as soon as the
/// quote arrives.
async fn take_quote(config: &'static WalletConfig, id: String) {
    if let Err(error) = take_quote_now(config, &id).await {
        let error = stellar_failure(&error);
        eprintln!("chassis swap {id}: taking the quote failed: {error}");
        let _guard = swaps_lock().lock().await;
        if let Ok(mut swap) = load_swap(config, &id) {
            if swap.state == SwapState::Requested {
                swap.state = SwapState::Expired;
                swap.note = format!("couldn't take the quote: {error}");
                swap.outbox = Some(SwapMessage::Declined { swap_id: swap.id.clone() });
                let _ = save_swap(config, &mut swap);
            }
        }
    }
    if let Some(endpoint) = SWAP_ENDPOINT.get() {
        deliver_outbox(endpoint, config, &id).await;
    }
}

async fn take_quote_now(config: &'static WalletConfig, id: &str) -> Result<()> {
    let (net, rpc) = bitcoind().await?;
    let seed = load_wallet_seed(config).await?;
    // Read under the swaps lock, but submit and check without it: a quote
    // is good for seconds, and the lock can be held far longer by another
    // swap locking its bitcoin (two quotes taken back to back starved the
    // second until its time ran out).
    let swap = {
        let _guard = swaps_lock().lock().await;
        load_swap(config, id)?
    };
    let Some(quote) = swap.quote.clone() else { return Ok(()) };
    if swap.state != SwapState::Requested {
        return Ok(());
    }
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    let created = match submit_quote(&http, &seed, &swap.escrow, &quote, &swap.maker_stellar).await {
        Ok(hash) => Some(hash),
        Err(error) => {
            // A submit that timed out may still land, until the quote's time
            // limit. Once that has passed, the escrow either exists or never
            // will: if it does, carry on as if the submit had answered.
            let wait = (quote.max_time + 10).saturating_sub(now_secs());
            tokio::time::sleep(Duration::from_secs(wait)).await;
            if escrow_state(&http, &swap.escrow).await?.is_none() {
                return Err(error.context("creating the escrow"));
            }
            println!("chassis swap {}: the quote landed after all ({})", swap.id, stellar_failure(&error));
            None
        }
    };
    println!("chassis swap {}: created escrow {} from the maker's quote ({created:?})", swap.id, swap.escrow.account);
    let created_at = validate_quote_escrow(&http, &swap.escrow, &quote, &swap.taker_stellar, swap.usdc_stroops, hash)
        .await
        .context("checking the new escrow")?;
    let _guard = swaps_lock().lock().await;
    let mut swap = load_swap(config, id)?;
    if swap.state != SwapState::Requested {
        return Ok(());
    }
    swap.stellar_txs.extend(created);
    swap.reclaim_after = created_at + swap.window;
    swap.validation = Some("ok".into());
    save_swap(config, &mut swap)?;
    lock_bitcoin(config, &seed, &net, &rpc, &mut swap, hash).await
}

pub(crate) async fn swap_decline(endpoint: &Endpoint, config: &'static WalletConfig, id: &str) -> Result<serde_json::Value> {
    let _guard = swaps_lock().lock().await;
    let mut swap = load_swap(config, id)?;
    let waiting = matches!((swap.role, swap.state), (SwapRole::Taker, SwapState::Incoming) | (SwapRole::Maker, SwapState::RequestIn));
    if !waiting {
        anyhow::bail!("this swap isn't waiting for a decision");
    }
    swap.state = SwapState::Declined;
    swap.note = "declined".into();
    swap.outbox = Some(SwapMessage::Declined { swap_id: swap.id.clone() });
    save_swap(config, &mut swap)?;
    drop(_guard);
    deliver_outbox(endpoint, config, id).await;
    Ok(public_view(&load_swap(config, id)?))
}

pub(crate) fn swap_list(endpoint: &Endpoint, config: &'static WalletConfig) -> serde_json::Value {
    serde_json::json!({
        "endpoint_id": endpoint.id().to_string(),
        "window_secs": swap_window(),
        "window_choices": swap_window_choices(),
        "swaps": load_swaps(config).iter().map(public_view).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------- the driver

/// Runs every unfinished swap forward, every SWAP_TICK, for as long as
/// chassis runs.
pub(crate) fn spawn_swap_driver(endpoint: Endpoint) {
    let _ = SWAP_ENDPOINT.set(endpoint.clone());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWAP_TICK).await;
            let Some(config) = wallet_config() else { continue };
            if !wallet_exists(config) {
                continue;
            }
            let active: Vec<String> = load_swaps(config).into_iter().filter(|s| !s.state.finished()).map(|s| s.id).collect();
            if !active.is_empty() {
                step_swaps(config, &active).await;
            }
            // Then every pending message, finished swaps' included (a
            // Declined still has to reach the maker), each in its own task so
            // a peer that's down holds up only its own message.
            for swap in load_swaps(config).into_iter().filter(|s| s.outbox.is_some()) {
                let endpoint = endpoint.clone();
                tokio::spawn(async move { deliver_outbox(&endpoint, config, &swap.id).await });
            }
        }
    });
}

/// Moves each swap one step on, under swaps_lock. Sends nothing: messages
/// a step queues go out from the driver right after.
async fn step_swaps(config: &'static WalletConfig, active: &[String]) {
    let seed = match load_wallet_seed(config).await {
        Ok(seed) => seed,
        Err(error) => {
            eprintln!("chassis swap driver: {error:#}");
            return;
        }
    };
    let current_network = current_network_name();
    for id in active {
        let _guard = swaps_lock().lock().await;
        let Ok(mut swap) = load_swap(config, id) else { continue };
        let before = serde_json::to_string(&swap).unwrap_or_default();
        // A swap started on another network (the chassis's networks were
        // changed since) is left alone: every chain lookup would be on the
        // wrong network, where its escrow and lock don't exist. It resumes
        // when the chassis runs on its network again.
        let result = if swap.btc_network != current_network {
            Err(anyhow::anyhow!(
                "paused: this swap is on bitcoin {}, and this chassis now runs on {}. Switch back to finish it",
                swap.btc_network,
                if current_network.is_empty() { "no bitcoin network" } else { current_network.as_str() }
            ))
        } else {
            step(&seed, &mut swap).await
        };
        if let Err(error) = result {
            let message = format!("{error:#}");
            if swap.note != message {
                eprintln!("chassis swap {id}: {message}");
            }
            swap.note = message;
        }
        if serde_json::to_string(&swap).unwrap_or_default() != before {
            if let Err(error) = save_swap(config, &mut swap) {
                eprintln!("chassis swap {id}: saving: {error:#}");
            }
        }
    }
}

async fn step(seed: &wallet::Seed, swap: &mut SwapRecord) -> Result<()> {
    let now = now_secs();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    match (swap.role, swap.state) {
        (SwapRole::Taker, SwapState::Incoming) => {
            if now + swap.window / 3 > swap.reclaim_after - swap.window / 3 {
                swap.state = SwapState::Expired;
                swap.note = "the offer expired before it was accepted".into();
            }
        }
        (SwapRole::Taker, SwapState::Locked) => taker_watch(seed, swap, &http).await?,
        (SwapRole::Taker, SwapState::Requested) => {
            if swap.quote.is_none() && now > swap.created_at + REQUEST_SECS {
                swap.state = SwapState::Expired;
                swap.note = "no quote came in time".into();
            }
        }
        (SwapRole::Maker, SwapState::RequestIn) => {
            if now > swap.created_at + REQUEST_SECS {
                swap.state = SwapState::Expired;
                swap.note = "the request expired unanswered".into();
            }
        }
        (SwapRole::Maker, SwapState::Quoted) => {
            let max_time = swap.quote.as_ref().map_or(0, |q| q.max_time);
            match escrow_state(&http, &swap.escrow).await? {
                Some(account) => {
                    // W counts from E's creation (the reclaim's min_seq_age).
                    let created: u64 = account["sequence_time"].as_str().and_then(|t| t.parse().ok()).context("no sequence time for the escrow")?;
                    swap.reclaim_after = created + swap.window;
                    swap.state = SwapState::Offered;
                    swap.note = "the taker created the escrow; waiting for its bitcoin".into();
                }
                None if now > max_time + 60 => {
                    swap.state = SwapState::Lapsed;
                    swap.note = "the quote wasn't taken in time; nothing was escrowed".into();
                }
                None => {}
            }
        }
        (SwapRole::Taker, SwapState::Refunding) => taker_refunding(seed, swap, &http).await?,
        (SwapRole::Maker, SwapState::Offered) => maker_watch(seed, swap, &http).await?,
        (SwapRole::Maker, SwapState::BtcRedeemed) => {
            if !swap.taker_paid {
                deliver_claim(swap, &http).await;
            }
            // A quoted escrow's close has no time bound, only a ledger bound
            // long past, so once the taker's claim has taken the escrow's
            // next sequence number it closes at once: only the reclaim waits
            // for reclaim_after. An offered escrow's close carries
            // reclaim_after as its earliest time, so it still waits.
            let close_ready = swap.quote.is_some() || now >= swap.reclaim_after + STELLAR_CLOCK_MARGIN;
            let escrow_closed = match escrow_state(&http, &swap.escrow).await? {
                None => true,
                Some(account) if close_ready && usdc_balance(&account).is_some_and(|b| stroops_from_decimal(&b).unwrap_or(-1) == 0) => {
                    let hash = submit_preauthorized(&http, &swap.escrow.close_tx).await.context("closing the escrow")?;
                    println!("chassis swap {}: closed the escrow ({hash})", swap.id);
                    swap.stellar_txs.push(hash);
                    true
                }
                Some(_) => false,
            };
            let redeem_confirmed = tend_redeem(seed, swap, escrow_closed).await?;
            if redeem_confirmed {
                if escrow_closed {
                    swap.state = SwapState::Done;
                    swap.note = "done: bitcoin received, escrow closed and its XLM returned".into();
                } else if now >= swap.reclaim_after + STELLAR_CLOCK_MARGIN {
                    // The taker hasn't claimed the USDC. This chassis already has
                    // the bitcoin, so it leaves the USDC for the taker.
                    swap.note = "bitcoin received; the taker hasn't claimed the USDC yet, so the escrow stays open for it".into();
                } else if swap.quote.is_some() {
                    swap.note = "bitcoin received; the escrow closes once the taker's USDC claim lands".into();
                } else if swap.taker_paid {
                    swap.note = "bitcoin received and the USDC delivered; the escrow closes once its time is up".into();
                } else {
                    swap.note = "bitcoin received; the escrow closes once the taker's USDC claim lands".into();
                }
            }
        }
        (SwapRole::Maker, SwapState::Reclaiming) => {
            let account = escrow_state(&http, &swap.escrow).await?;
            match account {
                None => {
                    swap.state = SwapState::Done;
                    swap.note = if swap.taker_declined { "the taker declined; USDC and XLM returned" } else { "no bitcoin came in time; USDC and XLM returned" }.into();
                }
                Some(account) => {
                    let still_held = usdc_balance(&account).is_some_and(|b| stroops_from_decimal(&b).unwrap_or(0) > 0);
                    if still_held {
                        let hash = submit_preauthorized(&http, &swap.escrow.reclaim_tx).await.context("reclaiming the USDC")?;
                        swap.stellar_txs.push(hash);
                    }
                    let hash = submit_preauthorized(&http, &swap.escrow.close_tx).await.context("closing the escrow")?;
                    swap.stellar_txs.push(hash);
                    swap.state = SwapState::Done;
                    swap.note = if swap.taker_declined { "the taker declined; USDC and XLM returned" } else { "no bitcoin came in time; USDC and XLM returned" }.into();
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn lock_outpoint(lock: &SwapLock) -> Result<OutPoint> {
    Ok(OutPoint { txid: lock.txid.parse().context("bad lock txid")?, vout: lock.vout })
}

async fn maker_watch(seed: &wallet::Seed, swap: &mut SwapRecord, _http: &reqwest::Client) -> Result<()> {
    let now = now_secs();
    let Some(lock) = swap.lock.clone() else {
        if now >= swap.reclaim_after + STELLAR_CLOCK_MARGIN {
            swap.state = SwapState::Reclaiming;
            swap.note = if swap.taker_declined { "the taker declined; taking the USDC back" } else { "no bitcoin came in time; taking the USDC back" }.into();
        }
        return Ok(());
    };
    let (net, rpc) = bitcoind().await?;
    let refund_after = swap.refund_after.context("lock without a refund time")?;
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    let maker_key = swap_htlc::swap_key(seed, net.network, &swap.id)?;
    let taker_key = swap_htlc::parse_public(swap.taker_btc_key.as_deref().unwrap_or_default())?;
    let script = swap_htlc::htlc_script(&hash, &bdk_wallet::bitcoin::secp256k1::PublicKey::from_secret_key(&bdk_wallet::bitcoin::secp256k1::Secp256k1::new(), &maker_key), refund_after, &taker_key)?;
    let outpoint = lock_outpoint(&lock)?;
    let Some((tx, confirmations)) = rpc.transaction(&outpoint.txid).await? else {
        swap.note = "the taker's lock transaction isn't on bitcoin (yet)".into();
        return Ok(());
    };
    // Nothing can spend the lock before the block it confirmed in, so the
    // search for a spender starts there (one block early, in case the tip
    // moved between the two calls); while it's unconfirmed, only the
    // mempool can hold a spender. Locked doesn't carry this height: it would
    // be the taker's word, and the chain already says.
    let (tip, _) = rpc.tip().await?;
    let search_from = if confirmations > 0 { tip.saturating_sub(confirmations) } else { tip + 1 };
    if confirmations > 0 && lock.from_height != search_from {
        if let Some(saved) = swap.lock.as_mut() {
            saved.from_height = search_from;
        }
    }
    // Already redeemed (say, before a restart)?
    if let Some(spender) = rpc.spender(&outpoint, search_from).await? {
        if swap_htlc::preimage_from_spend(&spender, &outpoint, &hash).is_some() {
            swap.btc_redeem_txid = Some(spender.compute_txid().to_string());
            swap.state = SwapState::BtcRedeemed;
            swap.note = "bitcoin redeemed; waiting for the USDC claim and the redeem to confirm".into();
        } else {
            swap.note = "the taker refunded its bitcoin; taking the USDC back when the escrow allows".into();
            swap.lock = None;
        }
        return Ok(());
    }
    let output = tx.output.get(outpoint.vout as usize).context("the lock transaction has no such output")?;
    if output.script_pubkey != ScriptBuf::new_p2wsh(&script.wscript_hash()) || output.value.to_sat() != swap.btc_sats {
        swap.note = "the taker's lock doesn't pay the agreed amount to the agreed script; ignoring it".into();
        swap.lock = None;
        return Ok(());
    }
    if confirmations < swap.confirmations {
        swap.note = format!("bitcoin locked, {confirmations} of {} confirmations", swap.confirmations);
        return Ok(());
    }
    if now + swap.window / 6 >= refund_after {
        swap.note = "the bitcoin arrived too close to its refund time to redeem safely; waiting to take the USDC back".into();
        if now >= swap.reclaim_after + STELLAR_CLOCK_MARGIN {
            swap.state = SwapState::Reclaiming;
        }
        return Ok(());
    }
    let preimage: [u8; 32] = hex::decode(swap.preimage.as_deref().context("the maker lost its secret")?)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad secret"))?;
    let to = bitcoin_receive_script(seed).await?;
    let fee_rate = rpc.fee_rate(2).await.unwrap_or(2.0);
    let redeem = swap_htlc::spend_htlc(outpoint, swap.btc_sats, &script, to.clone(), fee_rate, &maker_key, swap_htlc::HtlcPath::Redeem { preimage: &preimage })?;
    let txid = rpc.broadcast(&redeem).await.context("broadcasting the redeem")?;
    println!("chassis swap {}: redeemed the bitcoin in {txid}", swap.id);
    swap.btc_redeem_txid = Some(txid.to_string());
    swap.btc_spend = Some(BtcSpend { txid: txid.to_string(), to: to.to_hex_string(), fee_rate, height: tip, confirmed: false });
    swap.state = SwapState::BtcRedeemed;
    swap.note = "bitcoin redeemed; waiting for the USDC claim and the redeem to confirm".into();
    swap.outbox = Some(SwapMessage::Redeemed { swap_id: swap.id.clone(), txid: txid.to_string() });
    // Deliver the USDC now, in the same step, so the taker needn't be online.
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    deliver_claim(swap, &http).await;
    Ok(())
}

/// Maker, after redeeming: submits the taker's claim if the taker signed it
/// and it hasn't landed yet. Failures only go in the note; the next pass
/// tries again, and the taker can still claim for itself.
async fn deliver_claim(swap: &mut SwapRecord, http: &reqwest::Client) {
    let Some(signature) = swap.taker_claim_signature.clone() else { return };
    let Some(preimage) = swap.preimage.as_deref().and_then(|p| hex::decode(p).ok()).and_then(|p| <[u8; 32]>::try_from(p).ok()) else {
        return;
    };
    match escrow_outcome(http, &swap.escrow).await {
        Ok(EscrowOutcome::Claimed(hash)) => {
            if !swap.stellar_txs.contains(&hash) {
                swap.stellar_txs.push(hash);
            }
            swap.taker_paid = true;
            swap.note = "bitcoin redeemed and the USDC delivered to the taker".into();
        }
        Ok(EscrowOutcome::Reclaimed(_)) => {
            // This code never reclaims after redeeming; nothing left to deliver.
            swap.taker_paid = true;
        }
        Ok(EscrowOutcome::Neither) => match claim_for_taker(http, &swap.escrow, &swap.taker_stellar, &signature, &preimage).await {
            Ok(hash) => {
                println!("chassis swap {}: delivered {} USDC to the taker ({hash})", swap.id, swap.usdc_stroops as f64 / 1e7);
                swap.stellar_txs.push(hash);
                swap.taker_paid = true;
                swap.note = "bitcoin redeemed and the USDC delivered to the taker".into();
            }
            Err(error) => swap.note = format!("bitcoin redeemed; delivering the USDC to the taker failed (will retry): {error:#}"),
        },
        Err(error) => swap.note = format!("bitcoin redeemed; couldn't check the escrow on Stellar (will retry): {error:#}"),
    }
}

async fn taker_watch(seed: &wallet::Seed, swap: &mut SwapRecord, http: &reqwest::Client) -> Result<()> {
    let (net, rpc) = bitcoind().await?;
    let lock = swap.lock.clone().context("locked without a lock")?;
    let outpoint = lock_outpoint(&lock)?;
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    if swap.preimage.is_none() {
        if let Some(spender) = rpc.spender(&outpoint, lock.from_height).await? {
            match swap_htlc::preimage_from_spend(&spender, &outpoint, &hash) {
                Some(preimage) => {
                    println!("chassis swap {}: the maker's redeem {} revealed the secret", swap.id, spender.compute_txid());
                    swap.btc_redeem_txid = Some(spender.compute_txid().to_string());
                    swap.preimage = Some(hex::encode(preimage));
                }
                None => {
                    swap.btc_refund_txid = Some(spender.compute_txid().to_string());
                    swap.state = SwapState::Refunded;
                    swap.note = "bitcoin refunded".into();
                    return Ok(());
                }
            }
        }
    }
    if let Some(preimage) = swap.preimage.clone() {
        // Settle it from Stellar first: the claim may already have landed
        // (a crash before the save), or the reclaim may have, in which case
        // the claim can never succeed and retrying would go on forever.
        match escrow_outcome(http, &swap.escrow).await? {
            EscrowOutcome::Claimed(hash) => {
                if !swap.stellar_txs.contains(&hash) {
                    swap.stellar_txs.push(hash);
                }
                swap.state = SwapState::Done;
                swap.note = "done: USDC received".into();
                return Ok(());
            }
            EscrowOutcome::Reclaimed(hash) => {
                println!("chassis swap {}: the maker reclaimed the USDC ({hash}) after redeeming the bitcoin", swap.id);
                swap.stellar_txs.push(hash);
                swap.state = SwapState::Lost;
                swap.note = "the maker took the bitcoin, and the USDC went back to the maker before this chassis claimed it".into();
                return Ok(());
            }
            EscrowOutcome::Neither => {}
        }
        let preimage: [u8; 32] = hex::decode(preimage)?.try_into().map_err(|_| anyhow::anyhow!("bad secret"))?;
        let hash = redeem_escrow(http, seed, &swap.escrow, &preimage).await.context("claiming the USDC")?;
        println!("chassis swap {}: claimed {} USDC ({hash})", swap.id, swap.usdc_stroops as f64 / 1e7);
        swap.stellar_txs.push(hash);
        swap.state = SwapState::Done;
        swap.note = "done: USDC received".into();
        return Ok(());
    }
    let refund_after = swap.refund_after.context("no refund time")?;
    let (tip, median_time) = rpc.tip().await?;
    if median_time <= refund_after {
        let confirmations = rpc.transaction(&outpoint.txid).await?.map(|(_, c)| c).unwrap_or(0);
        swap.note = format!("bitcoin locked ({confirmations} confirmations); waiting for the maker to redeem it");
        return Ok(());
    }
    // Past the refund time with no redeem: take the bitcoin back.
    let taker_key = swap_htlc::swap_key(seed, net.network, &swap.id)?;
    let maker_key = swap_htlc::parse_public(&swap.maker_btc_key)?;
    let script = swap_htlc::htlc_script(&hash, &maker_key, refund_after, &bdk_wallet::bitcoin::secp256k1::PublicKey::from_secret_key(&bdk_wallet::bitcoin::secp256k1::Secp256k1::new(), &taker_key))?;
    let to = bitcoin_receive_script(seed).await?;
    let fee_rate = rpc.fee_rate(2).await.unwrap_or(2.0);
    let refund = swap_htlc::spend_htlc(outpoint, swap.btc_sats, &script, to.clone(), fee_rate, &taker_key, swap_htlc::HtlcPath::Refund { refund_after })?;
    let txid = rpc.broadcast(&refund).await.context("broadcasting the refund")?;
    println!("chassis swap {}: refunding the bitcoin in {txid}", swap.id);
    swap.btc_refund_txid = Some(txid.to_string());
    swap.btc_spend = Some(BtcSpend { txid: txid.to_string(), to: to.to_hex_string(), fee_rate, height: tip, confirmed: false });
    swap.state = SwapState::Refunding;
    swap.note = "the maker never redeemed; refunding the bitcoin".into();
    Ok(())
}

/// Maker, after redeeming: tends the redeem until it confirms (true once it
/// has). A swap redeemed before spends were tended has no record of it, and
/// counts as confirmed.
async fn tend_redeem(seed: &wallet::Seed, swap: &mut SwapRecord, escrow_closed: bool) -> Result<bool> {
    let Some(mut spend) = swap.btc_spend.clone() else { return Ok(true) };
    if spend.confirmed {
        return Ok(true);
    }
    let (net, rpc) = bitcoind().await?;
    let lock = swap.lock.clone().context("redeemed without a lock")?;
    let outpoint = lock_outpoint(&lock)?;
    let refund_after = swap.refund_after.context("lock without a refund time")?;
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    let maker_key = swap_htlc::swap_key(seed, net.network, &swap.id)?;
    let taker_key = swap_htlc::parse_public(swap.taker_btc_key.as_deref().unwrap_or_default())?;
    let script = swap_htlc::htlc_script(&hash, &bdk_wallet::bitcoin::secp256k1::PublicKey::from_secret_key(&bdk_wallet::bitcoin::secp256k1::Secp256k1::new(), &maker_key), refund_after, &taker_key)?;
    let preimage: [u8; 32] = hex::decode(swap.preimage.as_deref().context("the maker lost its secret")?)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad secret"))?;
    let value = swap.btc_sats;
    let status = tend_spend(&rpc, &mut spend, outpoint, lock.from_height, value, |rate, to| {
        swap_htlc::spend_htlc(outpoint, value, &script, to, rate, &maker_key, swap_htlc::HtlcPath::Redeem { preimage: &preimage })
    })
    .await?;
    swap.btc_redeem_txid = Some(spend.txid.clone());
    swap.btc_spend = Some(spend);
    match status {
        SpendStatus::Confirmed => Ok(true),
        SpendStatus::Pending(why) => {
            if escrow_closed {
                swap.note = format!("bitcoin redeemed, the USDC delivered and the escrow closed; the redeem isn't confirmed yet: {why}");
            } else if swap.taker_paid {
                swap.note = format!("bitcoin redeemed and the USDC delivered; the redeem isn't confirmed yet: {why}");
            }
            Ok(false)
        }
        SpendStatus::SpentElsewhere(tx) => {
            // The taker refunded before the redeem confirmed. The secret is
            // public, so the taker can also claim the USDC: nothing to do.
            swap.note = format!("the taker's refund {} took the bitcoin before this chassis's redeem confirmed", tx.compute_txid());
            Ok(false)
        }
    }
}

/// Taker, after broadcasting its refund: tends it until it confirms. If the
/// maker's redeem takes the lock instead, its secret pays for the USDC.
async fn taker_refunding(seed: &wallet::Seed, swap: &mut SwapRecord, http: &reqwest::Client) -> Result<()> {
    let Some(mut spend) = swap.btc_spend.clone() else {
        swap.state = SwapState::Refunded;
        return Ok(());
    };
    let (net, rpc) = bitcoind().await?;
    let lock = swap.lock.clone().context("refunding without a lock")?;
    let outpoint = lock_outpoint(&lock)?;
    let refund_after = swap.refund_after.context("no refund time")?;
    let hash: [u8; 32] = hex::decode(&swap.hash)?.try_into().map_err(|_| anyhow::anyhow!("bad hash"))?;
    let taker_key = swap_htlc::swap_key(seed, net.network, &swap.id)?;
    let maker_key = swap_htlc::parse_public(&swap.maker_btc_key)?;
    let script = swap_htlc::htlc_script(&hash, &maker_key, refund_after, &bdk_wallet::bitcoin::secp256k1::PublicKey::from_secret_key(&bdk_wallet::bitcoin::secp256k1::Secp256k1::new(), &taker_key))?;
    let value = swap.btc_sats;
    let status = tend_spend(&rpc, &mut spend, outpoint, lock.from_height, value, |rate, to| {
        swap_htlc::spend_htlc(outpoint, value, &script, to, rate, &taker_key, swap_htlc::HtlcPath::Refund { refund_after })
    })
    .await?;
    swap.btc_refund_txid = Some(spend.txid.clone());
    swap.btc_spend = Some(spend);
    match status {
        SpendStatus::Confirmed => {
            swap.state = SwapState::Refunded;
            swap.note = "the maker never redeemed; bitcoin refunded".into();
        }
        SpendStatus::Pending(why) => swap.note = format!("refunding the bitcoin; not confirmed yet: {why}"),
        SpendStatus::SpentElsewhere(_) => {
            // The maker's redeem got there first: back to Locked, where the
            // secret in it claims the USDC.
            swap.state = SwapState::Locked;
            swap.btc_spend = None;
            swap.btc_refund_txid = None;
            swap.note = "the maker redeemed after all; claiming the USDC".into();
            taker_watch(seed, swap, http).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod delivery_tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_its_cap_and_resets_on_contact() {
        let peer = "backoff-test-peer";
        backoff_reset(peer);
        assert!(!backoff_waiting(peer));
        let waits: Vec<u64> = (0..7).map(|_| backoff_failed(peer).as_secs()).collect();
        assert_eq!(waits, vec![30, 60, 120, 240, 480, 600, 600]);
        assert!(backoff_waiting(peer));
        backoff_reset(peer);
        assert!(!backoff_waiting(peer));
        assert_eq!(backoff_failed(peer).as_secs(), 30);
        backoff_reset(peer);
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn regtest_allows_short_windows_and_public_networks_do_not() {
        assert_eq!(swap_window_limits("regtest"), (SWAP_WINDOW_MIN, SWAP_WINDOW_MAX));
        assert_eq!(swap_window_limits("signet"), (SWAP_WINDOW_FLOOR_PUBLIC, SWAP_WINDOW_MAX));
        assert_eq!(swap_window_limits("testnet4"), (SWAP_WINDOW_FLOOR_PUBLIC, SWAP_WINDOW_MAX));
    }

    #[test]
    fn the_taker_checks_an_offers_window_and_reclaim_time() {
        let now = 1_800_000_000;
        assert_eq!(offer_timing_problem("regtest", 300, now + 300, now), None);
        assert_eq!(offer_timing_problem("signet", 6 * 3600, now + 6 * 3600, now), None);
        // A short window that regtest allows is refused on signet.
        assert!(offer_timing_problem("signet", 300, now + 300, now).unwrap().contains("at least"));
        assert!(offer_timing_problem("regtest", SWAP_WINDOW_MAX + 1, now + SWAP_WINDOW_MAX + 1, now).unwrap().contains("at most"));
        // An escrow that runs past its stated window would lock the taker's
        // bitcoin longer than it agreed to.
        assert!(offer_timing_problem("regtest", 3600, now + 3600 + SWAP_OFFER_CLOCK_SLACK + 1, now).is_some());
        assert_eq!(offer_timing_problem("regtest", 3600, now + 3600 + SWAP_OFFER_CLOCK_SLACK, now), None);
    }
}

#[cfg(test)]
mod fee_bump_tests {
    use super::*;
    use bdk_wallet::bitcoin::{secp256k1::{PublicKey, Secp256k1, SecretKey}, Address, Network};

    #[test]
    fn a_bump_rises_by_a_quarter_or_to_the_estimate_and_stops_at_half_the_coins() {
        // No estimate (regtest): a quarter more, but at least 1 sat/vB more.
        assert_eq!(bumped_fee_rate(2.0, None, 1_000_000), Some(3.0));
        assert_eq!(bumped_fee_rate(10.0, None, 1_000_000), Some(12.5));
        // A higher estimate wins.
        assert_eq!(bumped_fee_rate(10.0, Some(30.0), 1_000_000), Some(30.0));
        // Half of 10,000 sats over 180 vbytes caps the rate at 27 sat/vB.
        assert_eq!(bumped_fee_rate(20.0, Some(100.0), 10_000), Some(27.0));
        assert_eq!(bumped_fee_rate(27.0, Some(100.0), 10_000), None);
    }

    /// Against a local regtest bitcoind with a wallet (it mines): set
    /// REGTEST_RPC_URL and REGTEST_RPC_AUTH (user:password), then
    /// `cargo test --release spends_are_replaced -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn spends_are_replaced_with_a_higher_fee_until_they_confirm() {
        let url = std::env::var("REGTEST_RPC_URL").expect("REGTEST_RPC_URL");
        let auth = std::env::var("REGTEST_RPC_AUTH").expect("REGTEST_RPC_AUTH");
        let (user, password) = auth.split_once(':').unwrap();
        let rpc = bitcoin_rpc::BitcoinRpc::http_for_test(&url, user, password);
        let _ = rpc.call("createwallet", serde_json::json!(["feebump"])).await;
        let mine_to = rpc.call("getnewaddress", serde_json::json!([])).await.unwrap().as_str().unwrap().to_string();
        rpc.call("generatetoaddress", serde_json::json!([101, mine_to])).await.unwrap();
        let to = Address::from_str(&mine_to).unwrap().assume_checked().script_pubkey();

        for redeem in [true, false] {
            let secp = Secp256k1::new();
            let (maker, taker) = (SecretKey::new(&mut rand_core_rng()), SecretKey::new(&mut rand_core_rng()));
            let preimage = [9u8; 32];
            let hash = sha256::Hash::hash(&preimage).to_byte_array();
            let (_, median_time) = rpc.tip().await.unwrap();
            // A refund time already passed, so the refund is valid now.
            let refund_after = median_time - 60;
            let script = swap_htlc::htlc_script(&hash, &PublicKey::from_secret_key(&secp, &maker), refund_after, &PublicKey::from_secret_key(&secp, &taker)).unwrap();
            let lock_address = Address::p2wsh(&script, Network::Regtest);
            let value = 100_000u64;
            let txid: Txid = rpc.call("sendtoaddress", serde_json::json!([lock_address.to_string(), 0.001])).await.unwrap().as_str().unwrap().parse().unwrap();
            rpc.call("generatetoaddress", serde_json::json!([1, mine_to])).await.unwrap();
            let (lock_tx, _) = rpc.transaction(&txid).await.unwrap().unwrap();
            let vout = lock_tx.output.iter().position(|o| o.script_pubkey == lock_address.script_pubkey()).unwrap() as u32;
            let outpoint = OutPoint { txid, vout };
            let (lock_height, _) = rpc.tip().await.unwrap();
            let build = |rate: f64, to: ScriptBuf| {
                if redeem {
                    swap_htlc::spend_htlc(outpoint, value, &script, to, rate, &maker, swap_htlc::HtlcPath::Redeem { preimage: &preimage })
                } else {
                    swap_htlc::spend_htlc(outpoint, value, &script, to, rate, &taker, swap_htlc::HtlcPath::Refund { refund_after })
                }
            };
            let what = if redeem { "redeem" } else { "refund" };
            let first = rpc.broadcast(&build(1.0, to.clone()).unwrap()).await.unwrap();
            let mut spend = BtcSpend { txid: first.to_string(), to: to.to_hex_string(), fee_rate: 1.0, height: lock_height, confirmed: false };
            let status = tend_spend(&rpc, &mut spend, outpoint, lock_height, value, &build).await.unwrap();
            println!("{what}: broadcast {first} at 1 sat/vB; same block -> {status:?}");
            assert!(matches!(status, SpendStatus::Pending(_)) && spend.txid == first.to_string());
            // A block that leaves it out.
            rpc.call("generateblock", serde_json::json!([mine_to, []])).await.unwrap();
            let status = tend_spend(&rpc, &mut spend, outpoint, lock_height, value, &build).await.unwrap();
            println!("{what}: after an empty block -> {status:?}, now {} at {} sat/vB", spend.txid, spend.fee_rate);
            assert!(spend.txid != first.to_string() && spend.fee_rate > 1.0);
            let mempool: Vec<String> = serde_json::from_value(rpc.call("getrawmempool", serde_json::json!([])).await.unwrap()).unwrap();
            println!("{what}: mempool holds the replacement {}, the original {}", mempool.contains(&spend.txid), mempool.contains(&first.to_string()));
            assert!(mempool.contains(&spend.txid) && !mempool.contains(&first.to_string()));
            rpc.call("generatetoaddress", serde_json::json!([1, mine_to])).await.unwrap();
            let status = tend_spend(&rpc, &mut spend, outpoint, lock_height, value, &build).await.unwrap();
            println!("{what}: after a block that includes it -> {status:?}");
            assert!(matches!(status, SpendStatus::Confirmed));
        }
    }

    fn rand_core_rng() -> impl bdk_wallet::bitcoin::secp256k1::rand::RngCore {
        bdk_wallet::bitcoin::secp256k1::rand::thread_rng()
    }
}
