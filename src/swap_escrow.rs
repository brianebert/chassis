use super::*;

// ---------------------------------------------------------------------
// The Stellar half of a BTC/USDC swap: a hash time locked escrow account
// ---------------------------------------------------------------------
//
// Built from Stellar "classic" signers only (no smart contract):
//
// 1. The maker creates a fresh account E, gives it a USDC trustline, and
//    pays the swap's USDC into it - one transaction, signed by the maker and
//    E's throwaway key.
// 2. E seals itself: thresholds 2/2/2, master key weight 0, and four
//    signers:
//      the taker's own key            weight 1  } together: the buyer
//      sha256(secret) (hash(x))       weight 1  } transaction
//      pre-authorized reclaim tx      weight 2
//      pre-authorized close tx        weight 2
//    E's key can't sign anything after this, and is dropped.
// 3. Three transactions are fixed in advance:
//      buyer    seq s+2  pays the USDC to the taker - needs the taker's
//                        signature AND the secret, so a watcher who sees
//                        the secret on bitcoin still can't take it
//      reclaim  seq s+2  pays the USDC back to the maker, valid only from
//                        `reclaim_after`
//      close    seq s+3  removes the trustline and merges E back into the
//                        maker (its XLM), valid from `reclaim_after`
//    Buyer and reclaim share a sequence number, so only one can ever
//    apply; close works after either.
//
// The taker checks all of this against Horizon before locking any bitcoin
// (`validate_escrow`): it must be impossible for anyone but the taker to
// take the USDC before `reclaim_after`.

use wallet::{StellarMultiTx, StellarOp, StellarSignature, StellarSignerKey};

const ESCROW_STARTING_XLM_STROOPS: i64 = 50_000_000; // 5 XLM: reserves for 1 trustline + 4 signers, plus fees
const ESCROW_FEE_PER_OP_STROOPS: u32 = 10_000;
const ESCROW_SETUP_VALID_SECS: u64 = 180;
const ESCROW_MEMO: &str = "chassis swap escrow";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct EscrowOffer {
    /// E's account id.
    pub(crate) account: String,
    pub(crate) buyer_tx: String,
    pub(crate) reclaim_tx: String,
    pub(crate) close_tx: String,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn tx(source: [u8; 32], sequence: i64, min_time: u64, max_time: u64, operations: Vec<(Option<[u8; 32]>, StellarOp)>) -> StellarMultiTx {
    StellarMultiTx {
        source_public: source,
        fee_stroops: ESCROW_FEE_PER_OP_STROOPS * operations.len() as u32,
        sequence,
        min_time,
        max_time,
        min_seq_num: None,
        min_seq_age: 0,
        min_ledger: 0,
        max_ledger: 0,
        extra_signer: None,
        memo_text: Some(ESCROW_MEMO.to_string()),
        operations,
    }
}

fn sequence_of(account: &serde_json::Value) -> Result<i64> {
    account["sequence"].as_str().and_then(|s| s.parse().ok()).context("Horizon account has no sequence number")
}

/// USDC amount in stroops from Horizon's decimal balance string.
pub(crate) fn stroops_from_decimal(text: &str) -> Result<i64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 7 {
        anyhow::bail!("{text} has more than 7 decimals");
    }
    let whole: i64 = whole.parse().with_context(|| format!("{text} isn't an amount"))?;
    let fraction: i64 = if fraction.is_empty() { 0 } else { format!("{fraction:0<7}").parse()? };
    Ok(whole * 10_000_000 + fraction)
}

fn escrow_transactions(
    escrow: [u8; 32],
    escrow_sequence: i64,
    maker_account: &str,
    taker_account: &str,
    usdc_stroops: i64,
    reclaim_after: u64,
) -> (StellarMultiTx, StellarMultiTx, StellarMultiTx) {
    let usdc = wallet_usdc_asset();
    let buyer = tx(
        escrow,
        escrow_sequence + 2,
        0,
        0,
        vec![(None, StellarOp::Payment { destination: taker_account.to_string(), asset: usdc.clone(), amount_stroops: usdc_stroops })],
    );
    let reclaim = tx(
        escrow,
        escrow_sequence + 2,
        reclaim_after,
        0,
        vec![(None, StellarOp::Payment { destination: maker_account.to_string(), asset: usdc.clone(), amount_stroops: usdc_stroops })],
    );
    let close = tx(
        escrow,
        escrow_sequence + 3,
        reclaim_after,
        0,
        vec![
            (None, StellarOp::ChangeTrust { asset: usdc, limit_stroops: 0 }),
            (None, StellarOp::AccountMerge { destination: maker_account.to_string() }),
        ],
    );
    (buyer, reclaim, close)
}

/// Creates, funds and seals the escrow (maker side), locked to `hash`.
pub(crate) async fn create_escrow(
    http: &reqwest::Client,
    seed: &wallet::Seed,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
    reclaim_after: u64,
) -> Result<EscrowOffer> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let taker_public = wallet::decode_stellar_account_id(taker_account)?;
    let _guard = wallet_lock().lock().await;
    let maker = WalletAccount::load(http, seed).await?;
    let have = usdc_balance(&maker.ledger).map(|b| stroops_from_decimal(&b)).transpose()?.unwrap_or(0);
    if have < usdc_stroops {
        anyhow::bail!("this wallet has {} USDC, not enough to offer {}", have as f64 / 1e7, usdc_stroops as f64 / 1e7);
    }
    let mut escrow_secret = [0u8; 32];
    getrandom::getrandom(&mut escrow_secret).map_err(|e| anyhow::anyhow!("random escrow key: {e}"))?;
    let escrow_public = wallet::stellar_public(&escrow_secret);
    let escrow_account = wallet::stellar_account_id(&escrow_public);
    let usdc = wallet_usdc_asset();

    // 1. Create and fund E.
    let fund = tx(
        maker.public,
        sequence_of(&maker.ledger)? + 1,
        0,
        now_secs() + ESCROW_SETUP_VALID_SECS,
        vec![
            (None, StellarOp::CreateAccount { destination: escrow_account.clone(), starting_balance_stroops: ESCROW_STARTING_XLM_STROOPS }),
            (Some(escrow_public), StellarOp::ChangeTrust { asset: usdc.clone(), limit_stroops: i64::MAX }),
            (None, StellarOp::Payment { destination: escrow_account.clone(), asset: usdc.clone(), amount_stroops: usdc_stroops }),
        ],
    );
    let xdr = fund.envelope_base64(passphrase, &[StellarSignature::Ed25519(&maker.secret), StellarSignature::Ed25519(&escrow_secret)])?;
    let hash_fund = submit_stellar_transaction(http, &xdr).await.context("creating the escrow account")?;
    println!("chassis swap: escrow {escrow_account} created and funded with {} USDC ({hash_fund})", usdc_stroops as f64 / 1e7);

    // 2. Seal it.
    let escrow_ledger = stellar_account_settled(http, &escrow_account, WALLET_ACCOUNT_SETTLE)
        .await?
        .context("the new escrow account doesn't show on Horizon")?;
    let escrow_sequence = sequence_of(&escrow_ledger)?;
    let (buyer, reclaim, close) =
        escrow_transactions(escrow_public, escrow_sequence, &maker.account_id, taker_account, usdc_stroops, reclaim_after);
    let seal = tx(
        escrow_public,
        escrow_sequence + 1,
        0,
        now_secs() + ESCROW_SETUP_VALID_SECS,
        vec![
            (None, StellarOp::SetOptions { master_weight: None, thresholds: Some((2, 2, 2)), signer: Some((StellarSignerKey::Ed25519(taker_public), 1)) }),
            (None, StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::HashX(hash), 1)) }),
            (None, StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::PreAuthTx(reclaim.hash(passphrase)?), 2)) }),
            (None, StellarOp::SetOptions { master_weight: Some(0), thresholds: None, signer: Some((StellarSignerKey::PreAuthTx(close.hash(passphrase)?), 2)) }),
        ],
    );
    let sealed = match seal.envelope_base64(passphrase, &[StellarSignature::Ed25519(&escrow_secret)]) {
        Ok(xdr) => submit_stellar_transaction(http, &xdr).await,
        Err(error) => Err(error),
    };
    if let Err(error) = sealed {
        // E is funded but not locked, and its key still works: give
        // everything back rather than leave it stranded.
        let undo = tx(
            escrow_public,
            escrow_sequence + 1,
            0,
            now_secs() + ESCROW_SETUP_VALID_SECS,
            vec![
                (None, StellarOp::Payment { destination: maker.account_id.clone(), asset: usdc.clone(), amount_stroops: usdc_stroops }),
                (None, StellarOp::ChangeTrust { asset: usdc, limit_stroops: 0 }),
                (None, StellarOp::AccountMerge { destination: maker.account_id.clone() }),
            ],
        );
        let undone = submit_stellar_transaction(http, &undo.envelope_base64(passphrase, &[StellarSignature::Ed25519(&escrow_secret)])?).await;
        return Err(error.context(match undone {
            Ok(_) => "sealing the escrow failed; its USDC and XLM went back to this wallet".to_string(),
            Err(undo_error) => format!("sealing the escrow failed, and so did returning its funds ({undo_error:#}); escrow {escrow_account}"),
        }));
    }
    println!("chassis swap: escrow {escrow_account} sealed; reclaimable from {reclaim_after}");
    Ok(EscrowOffer {
        account: escrow_account,
        buyer_tx: buyer.envelope_base64(passphrase, &[])?,
        reclaim_tx: reclaim.envelope_base64(passphrase, &[])?,
        close_tx: close.envelope_base64(passphrase, &[])?,
    })
}

/// Taker side: proves from Horizon that the escrow holds exactly
/// `usdc_stroops` that only the taker (with the secret behind `hash`) can
/// take before `reclaim_after`, and that the buyer transaction pays it to
/// the taker.
pub(crate) async fn validate_escrow(
    http: &reqwest::Client,
    offer: &EscrowOffer,
    maker_account: &str,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
    reclaim_after: u64,
) -> Result<()> {
    let escrow_public = wallet::decode_stellar_account_id(&offer.account)?;
    let buyer = StellarMultiTx::decode_envelope_base64(&offer.buyer_tx).context("buyer transaction")?;
    let reclaim = StellarMultiTx::decode_envelope_base64(&offer.reclaim_tx).context("reclaim transaction")?;
    let close = StellarMultiTx::decode_envelope_base64(&offer.close_tx).context("close transaction")?;
    let ledger = stellar_account(http, &offer.account).await?.context("the escrow account doesn't exist")?;
    let escrow_sequence = sequence_of(&ledger)?;

    // The three transactions must be exactly the ones this code would build.
    let (want_buyer, want_reclaim, want_close) =
        escrow_transactions(escrow_public, escrow_sequence - 1, maker_account, taker_account, usdc_stroops, reclaim_after);
    if buyer != want_buyer {
        anyhow::bail!("the buyer transaction isn't a plain payment of the agreed USDC to this wallet at the escrow's next sequence");
    }
    if reclaim != want_reclaim {
        anyhow::bail!("the reclaim transaction isn't the agreed one (same sequence as the buyer's, valid only from the agreed time)");
    }
    if close != want_close {
        anyhow::bail!("the close transaction isn't the agreed one");
    }

    check_sealed_escrow(http, &ledger, offer, taker_account, usdc_stroops, hash).await
}

/// The Horizon checks on a sealed escrow: thresholds 2/2/2, exactly the
/// agreed signers (E's own key at 0, the taker's key and the hash at 1,
/// the pre-authorized reclaim and close at 2), exactly the agreed USDC, no
/// sponsorships, and a USDC trustline on the taker to receive it.
async fn check_sealed_escrow(
    http: &reqwest::Client,
    ledger: &serde_json::Value,
    offer: &EscrowOffer,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
) -> Result<()> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let taker_public = wallet::decode_stellar_account_id(taker_account)?;
    let reclaim = StellarMultiTx::decode_envelope_base64(&offer.reclaim_tx).context("reclaim transaction")?;
    let close = StellarMultiTx::decode_envelope_base64(&offer.close_tx).context("close transaction")?;
    // Thresholds 2/2/2, and exactly these signers.
    for (name, want) in [("low_threshold", 2), ("med_threshold", 2), ("high_threshold", 2)] {
        if ledger["thresholds"][name].as_u64() != Some(want) {
            anyhow::bail!("escrow {name} is {}, not {want}", ledger["thresholds"][name]);
        }
    }
    let mut want_signers = vec![
        (offer.account.clone(), 0),
        (wallet::stellar_signer_strkey(&StellarSignerKey::Ed25519(taker_public)), 1),
        (wallet::stellar_signer_strkey(&StellarSignerKey::HashX(hash)), 1),
        (wallet::stellar_signer_strkey(&StellarSignerKey::PreAuthTx(reclaim.hash(passphrase)?)), 2),
        (wallet::stellar_signer_strkey(&StellarSignerKey::PreAuthTx(close.hash(passphrase)?)), 2),
    ];
    let mut signers: Vec<(String, u64)> = ledger["signers"]
        .as_array()
        .context("escrow has no signer list")?
        .iter()
        .map(|s| (s["key"].as_str().unwrap_or_default().to_string(), s["weight"].as_u64().unwrap_or(u64::MAX)))
        .collect();
    want_signers.sort();
    signers.sort();
    if signers != want_signers {
        anyhow::bail!("the escrow's signers aren't exactly the agreed ones: {signers:?}");
    }

    // Exactly the agreed USDC, held where only these transactions reach it.
    let held = usdc_balance(&ledger).context("the escrow can't hold USDC")?;
    if stroops_from_decimal(&held)? != usdc_stroops {
        anyhow::bail!("the escrow holds {held} USDC, not {}", usdc_stroops as f64 / 1e7);
    }
    if ledger["sponsor"].is_string() || ledger["num_sponsoring"].as_u64().unwrap_or(0) != 0 {
        anyhow::bail!("the escrow has sponsorships, which this swap doesn't expect");
    }
    // The buyer transaction can only land if this wallet can hold the USDC.
    let taker = stellar_account(http, taker_account).await?.context("this wallet's Stellar account isn't funded")?;
    if usdc_balance(&taker).is_none() {
        anyhow::bail!("this wallet has no USDC trustline yet");
    }
    Ok(())
}

/// Taker side: signs the buyer transaction with the taker's key and the
/// secret, and submits it. Returns the Stellar transaction hash.
pub(crate) async fn redeem_escrow(http: &reqwest::Client, seed: &wallet::Seed, offer: &EscrowOffer, preimage: &[u8; 32]) -> Result<String> {
    let buyer = StellarMultiTx::decode_envelope_base64(&offer.buyer_tx)?;
    let secret = wallet::stellar_secret(seed, 0);
    let xdr = buyer.envelope_base64(
        wallet::STELLAR_TESTNET_PASSPHRASE,
        &[StellarSignature::Ed25519(&secret), StellarSignature::HashXPreimage(preimage)],
    )?;
    submit_stellar_transaction(http, &xdr).await
}

/// Taker side, at Accept: this wallet's signature over the buyer
/// transaction, hex. It is half of what the claim needs; the other half is
/// the secret. Handing it to the maker lets the maker deliver the USDC in
/// the same step as its bitcoin redeem, so the taker doesn't have to be
/// online for the claim. The transaction is fixed (it pays only the taker),
/// so the signature can't be used for anything else.
pub(crate) fn taker_claim_signature(seed: &wallet::Seed, offer: &EscrowOffer) -> Result<String> {
    let buyer = StellarMultiTx::decode_envelope_base64(&offer.buyer_tx)?;
    let secret = wallet::stellar_secret(seed, 0);
    Ok(hex::encode(buyer.ed25519_signature(wallet::STELLAR_TESTNET_PASSPHRASE, &secret)?))
}

/// Maker side: whether `signature_hex` is the taker's signature over the
/// buyer transaction.
pub(crate) fn claim_signature_valid(offer: &EscrowOffer, taker_account: &str, signature_hex: &str) -> bool {
    let (Ok(buyer), Ok(public), Some(signature)) = (
        StellarMultiTx::decode_envelope_base64(&offer.buyer_tx),
        wallet::decode_stellar_account_id(taker_account),
        hex::decode(signature_hex).ok().and_then(|s| <[u8; 64]>::try_from(s).ok()),
    ) else {
        return false;
    };
    buyer.ed25519_signature_valid(wallet::STELLAR_TESTNET_PASSPHRASE, &public, &signature)
}

/// Maker side: submits the buyer transaction for the taker, with the
/// taker's signature from `Locked` and the secret. The USDC goes to the
/// taker; the maker only pays nothing and gains nothing but a finished swap.
pub(crate) async fn claim_for_taker(
    http: &reqwest::Client,
    offer: &EscrowOffer,
    taker_account: &str,
    signature_hex: &str,
    preimage: &[u8; 32],
) -> Result<String> {
    let buyer = StellarMultiTx::decode_envelope_base64(&offer.buyer_tx)?;
    let public = wallet::decode_stellar_account_id(taker_account)?;
    let signature: [u8; 64] = hex::decode(signature_hex)?.try_into().map_err(|_| anyhow::anyhow!("the taker's claim signature isn't 64 bytes"))?;
    let xdr = buyer.envelope_base64(
        wallet::STELLAR_TESTNET_PASSPHRASE,
        &[StellarSignature::Ed25519Made { public: &public, signature: &signature }, StellarSignature::HashXPreimage(preimage)],
    )?;
    submit_stellar_transaction(http, &xdr).await
}

/// Submits one of the escrow's pre-authorized transactions (reclaim or
/// close); they need no signature.
pub(crate) async fn submit_preauthorized(http: &reqwest::Client, envelope: &str) -> Result<String> {
    submit_stellar_transaction(http, envelope).await
}

/// Which of the escrow's two USDC transactions Stellar applied, if either.
/// They share a sequence number, so at most one ever can.
#[derive(Debug, PartialEq)]
pub(crate) enum EscrowOutcome {
    /// The buyer transaction: the taker has the USDC.
    Claimed(String),
    /// The reclaim transaction: the USDC went back to the maker.
    Reclaimed(String),
    Neither,
}

/// Looks both transactions up on Horizon by hash. Their hashes are fixed
/// (signatures aren't part of a Stellar transaction hash), so this answers
/// even after the escrow account is gone.
pub(crate) async fn escrow_outcome(http: &reqwest::Client, offer: &EscrowOffer) -> Result<EscrowOutcome> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let buyer = hex::encode(StellarMultiTx::decode_envelope_base64(&offer.buyer_tx)?.hash(passphrase)?);
    let reclaim = hex::encode(StellarMultiTx::decode_envelope_base64(&offer.reclaim_tx)?.hash(passphrase)?);
    if stellar_transaction_succeeded(http, &buyer).await? {
        return Ok(EscrowOutcome::Claimed(buyer));
    }
    if stellar_transaction_succeeded(http, &reclaim).await? {
        return Ok(EscrowOutcome::Reclaimed(reclaim));
    }
    Ok(EscrowOutcome::Neither)
}

async fn stellar_transaction_succeeded(http: &reqwest::Client, hash: &str) -> Result<bool> {
    let response = http
        .get(format!("{}/transactions/{hash}", STELLAR_TESTNET.horizon_base))
        .send()
        .await
        .context("looking up an escrow transaction on Horizon")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    let transaction: serde_json::Value = response
        .error_for_status()
        .context("Horizon transaction lookup failed")?
        .json()
        .await
        .context("parsing a Horizon transaction")?;
    Ok(transaction["successful"].as_bool() == Some(true))
}

/// The escrow account as Horizon sees it now, if it still exists.
pub(crate) async fn escrow_state(http: &reqwest::Client, offer: &EscrowOffer) -> Result<Option<serde_json::Value>> {
    stellar_account(http, &offer.account).await
}

// ---------------------------------------------------------------- quotes
//
// The escrow as one transaction (SWAPS-DESIGN.md, "Quotes"). The maker
// signs, in advance, a single transaction that creates E, funds it, bumps
// its sequence to a fixed value and seals it; the taker submits it. Nothing
// is on Stellar until the taker does, and the quote expires after
// QUOTE_SECS. The reclaim counts W from E's creation (min_seq_age), the
// close waits for the quote's last ledger to pass (min_ledger), and the
// claim pays the taker the USDC less the swap fee and the maker the fee.

/// How long a quote may be submitted for. Stellar judges the limit by the
/// close time of the ledger the quote would land in, so in practice the
/// taker has about 20 of these seconds; it submits as soon as it has checked.
pub(crate) const QUOTE_SECS: u64 = 30;
/// The quote's last ledger, past the time limit (a ledger closes about
/// every 5 s). E bumps its sequence to exactly `last_ledger << 32`: above
/// any sequence E can start with if created in time, and low enough that E
/// can be merged once that ledger has passed.
const QUOTE_LEDGERS: i64 = 10;
/// The escrow fee, 0.1 XLM, paid by the taker when E is created and kept by
/// the maker whatever happens next. Also the most a taker accepts.
pub(crate) const ESCROW_FEE_XLM_STROOPS: i64 = 1_000_000;
/// The swap fee, 1% of the USDC, paid out of the escrow when the taker
/// claims. Also the most a taker accepts.
pub(crate) const SWAP_FEE_BPS: i64 = 100;
/// A quote's sequence number is the maker's current one plus this: every
/// quote signed from the same maker sequence shares it, so at most one of
/// them can ever be submitted.
const QUOTE_SEQ_STEP: i64 = 1_000_000;

/// What a quote carries besides E's account and its three transactions.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct QuoteInfo {
    /// The creation transaction, as an envelope without signatures.
    pub(crate) creation_tx: String,
    /// The maker's and E's ed25519 signatures over it, hex.
    pub(crate) maker_signature: String,
    pub(crate) escrow_signature: String,
    /// Unix time after which it can't be submitted.
    pub(crate) max_time: u64,
    /// The last ledger it can land in.
    pub(crate) last_ledger: u32,
    /// XLM stroops the taker pays the maker when E is created.
    pub(crate) escrow_fee_xlm: i64,
    /// USDC stroops the claim pays the maker.
    pub(crate) swap_fee: i64,
}

/// The network fees the maker pays for one quoted escrow, in XLM stroops,
/// in the worst case: the creation (nine operations), then the claim (two)
/// or the reclaim (one), then the close (two). The claim, reclaim and close
/// are paid from E's XLM, which would otherwise come back to the maker.
fn maker_network_fees() -> i64 {
    (9 + 2 + 2) * ESCROW_FEE_PER_OP_STROOPS as i64
}

struct QuoteTransactions {
    creation: StellarMultiTx,
    buyer: StellarMultiTx,
    reclaim: StellarMultiTx,
    close: StellarMultiTx,
}

/// The four transactions of a quote. The maker builds them to sign; the
/// taker builds them again from the quote's free values and requires the
/// quote to be exactly these.
#[allow(clippy::too_many_arguments)]
fn quote_transactions(
    maker: [u8; 32],
    taker: [u8; 32],
    escrow: [u8; 32],
    usdc_stroops: i64,
    hash: [u8; 32],
    window: u64,
    info: &QuoteInfo,
    min_seq: i64,
    offer_seq: i64,
) -> Result<QuoteTransactions> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let usdc = wallet_usdc_asset();
    let maker_account = wallet::stellar_account_id(&maker);
    let taker_account = wallet::stellar_account_id(&taker);
    let escrow_account = wallet::stellar_account_id(&escrow);
    let bump_to = (info.last_ledger as i64) << 32;
    let mut claim = vec![(None, StellarOp::Payment { destination: taker_account, asset: usdc.clone(), amount_stroops: usdc_stroops - info.swap_fee })];
    if info.swap_fee > 0 {
        claim.push((None, StellarOp::Payment { destination: maker_account.clone(), asset: usdc.clone(), amount_stroops: info.swap_fee }));
    }
    let buyer = tx(escrow, bump_to + 1, 0, 0, claim);
    let mut reclaim = tx(escrow, bump_to + 1, 0, 0, vec![(None, StellarOp::Payment { destination: maker_account.clone(), asset: usdc.clone(), amount_stroops: usdc_stroops })]);
    reclaim.min_seq_age = window;
    let mut close = tx(
        escrow,
        bump_to + 2,
        0,
        0,
        vec![
            (None, StellarOp::ChangeTrust { asset: usdc.clone(), limit_stroops: 0 }),
            (None, StellarOp::AccountMerge { destination: maker_account.clone() }),
        ],
    );
    // A failed pre-authorized transaction still uses up its sequence number
    // and its signer, so the close must be invalid, not failing, until the
    // merge is allowed (after the quote's last ledger).
    close.min_ledger = info.last_ledger + 1;
    let mut ops = vec![
        (None, StellarOp::CreateAccount { destination: escrow_account.clone(), starting_balance_stroops: ESCROW_STARTING_XLM_STROOPS }),
        (Some(escrow), StellarOp::ChangeTrust { asset: usdc.clone(), limit_stroops: i64::MAX }),
        (None, StellarOp::Payment { destination: escrow_account, asset: usdc, amount_stroops: usdc_stroops }),
        (Some(escrow), StellarOp::BumpSequence { bump_to }),
        (Some(escrow), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::Ed25519(taker), 1)) }),
        (Some(escrow), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::HashX(hash), 1)) }),
        (Some(escrow), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::PreAuthTx(reclaim.hash(passphrase)?), 2)) }),
        (
            Some(escrow),
            StellarOp::SetOptions { master_weight: Some(0), thresholds: Some((2, 2, 2)), signer: Some((StellarSignerKey::PreAuthTx(close.hash(passphrase)?), 2)) },
        ),
    ];
    if info.escrow_fee_xlm > 0 {
        ops.push((Some(taker), StellarOp::Payment { destination: maker_account, asset: wallet::StellarAsset::Native, amount_stroops: info.escrow_fee_xlm }));
    }
    let mut creation = tx(maker, offer_seq, 0, info.max_time, ops);
    creation.min_seq_num = Some(min_seq);
    creation.max_ledger = info.last_ledger;
    if info.escrow_fee_xlm == 0 {
        // No operation needs the taker's signature, so require it anyway:
        // only the named taker can submit the quote.
        creation.extra_signer = Some(taker);
    }
    Ok(QuoteTransactions { creation, buyer, reclaim, close })
}

/// An error with Horizon's JSON reply cut down to Stellar's result codes,
/// for a note: "creating the escrow: Stellar transaction did not succeed
/// (tx_bad_seq)".
pub(crate) fn stellar_failure(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let Some(at) = text.find('{') else { return text };
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&text[at..]) else { return text };
    let codes = &body["extras"]["result_codes"];
    let Some(transaction) = codes["transaction"].as_str() else { return text };
    let failed_ops: Vec<&str> = codes["operations"].as_array().into_iter().flatten().filter_map(|op| op.as_str()).filter(|op| *op != "op_success").collect();
    let prefix = text[..at].trim_end_matches([':', ' ']);
    if failed_ops.is_empty() {
        format!("{prefix} ({transaction})")
    } else {
        format!("{prefix} ({transaction}: {})", failed_ops.join(", "))
    }
}

async fn latest_ledger(http: &reqwest::Client) -> Result<i64> {
    let ledgers: serde_json::Value = http
        .get(format!("{}/ledgers?order=desc&limit=1", STELLAR_TESTNET.horizon_base))
        .send()
        .await
        .context("asking Horizon for the latest ledger")?
        .json()
        .await
        .context("reading the latest ledger")?;
    ledgers["_embedded"]["records"][0]["sequence"].as_i64().context("Horizon gave no latest ledger")
}

/// Maker: signs a quote escrowing `usdc_stroops` for `taker_account`, locked
/// to `hash`, reclaimable `window` seconds after the taker creates it. Only
/// quotes a taker that can take it: a Stellar account with a USDC trustline
/// and XLM to spare for the escrow fee.
pub(crate) async fn make_quote(
    http: &reqwest::Client,
    seed: &wallet::Seed,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
    window: u64,
) -> Result<(EscrowOffer, QuoteInfo)> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let taker_public = wallet::decode_stellar_account_id(taker_account)?;
    let escrow_fee_xlm = ESCROW_FEE_XLM_STROOPS;
    if escrow_fee_xlm < maker_network_fees() {
        anyhow::bail!("an escrow fee of {} XLM doesn't cover the network fees", escrow_fee_xlm as f64 / 1e7);
    }
    let Some(taker) = stellar_account(http, taker_account).await? else {
        anyhow::bail!("the taker has no Stellar account yet");
    };
    if usdc_balance(&taker).is_none() {
        anyhow::bail!("the taker's Stellar account has no USDC trustline");
    }
    let spare_xlm = xlm_balance(&taker).map(|b| stroops_from_decimal(&b)).transpose()?.unwrap_or(0)
        - 10_000_000
        - 5_000_000 * taker["subentry_count"].as_i64().unwrap_or(1);
    if spare_xlm < escrow_fee_xlm {
        anyhow::bail!("the taker has too little XLM for the {} XLM escrow fee", escrow_fee_xlm as f64 / 1e7);
    }
    let _guard = wallet_lock().lock().await;
    let maker = WalletAccount::load(http, seed).await?;
    let have = usdc_balance(&maker.ledger).map(|b| stroops_from_decimal(&b)).transpose()?.unwrap_or(0);
    if have < usdc_stroops {
        anyhow::bail!("this wallet has {} USDC, not enough to quote {}", have as f64 / 1e7, usdc_stroops as f64 / 1e7);
    }
    let mut escrow_secret = [0u8; 32];
    getrandom::getrandom(&mut escrow_secret).map_err(|e| anyhow::anyhow!("random escrow key: {e}"))?;
    let escrow_public = wallet::stellar_public(&escrow_secret);
    let maker_seq = sequence_of(&maker.ledger)?;
    let mut info = QuoteInfo {
        max_time: now_secs() + QUOTE_SECS,
        last_ledger: u32::try_from(latest_ledger(http).await? + QUOTE_LEDGERS).context("ledger number")?,
        escrow_fee_xlm,
        swap_fee: usdc_stroops * SWAP_FEE_BPS / 10_000,
        ..Default::default()
    };
    let txs = quote_transactions(maker.public, taker_public, escrow_public, usdc_stroops, hash, window, &info, maker_seq, maker_seq + QUOTE_SEQ_STEP)?;
    info.creation_tx = txs.creation.envelope_base64(passphrase, &[])?;
    info.maker_signature = hex::encode(txs.creation.ed25519_signature(passphrase, &maker.secret)?);
    info.escrow_signature = hex::encode(txs.creation.ed25519_signature(passphrase, &escrow_secret)?);
    let offer = EscrowOffer {
        account: wallet::stellar_account_id(&escrow_public),
        buyer_tx: txs.buyer.envelope_base64(passphrase, &[])?,
        reclaim_tx: txs.reclaim.envelope_base64(passphrase, &[])?,
        close_tx: txs.close.envelope_base64(passphrase, &[])?,
    };
    Ok((offer, info))
}

/// Taker, before submitting a quote: it must be exactly the quote this code
/// would build for these terms - the same four transactions, from E's
/// creation to its close - with only the sequence numbers, limits and fees
/// left to the maker, and those within bounds. The taker's signature on the
/// quote also pays the escrow fee, so nothing else may be in it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_quote(
    offer: &EscrowOffer,
    info: &QuoteInfo,
    maker_account: &str,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
    window: u64,
    now: u64,
) -> Result<()> {
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let maker = wallet::decode_stellar_account_id(maker_account)?;
    let taker = wallet::decode_stellar_account_id(taker_account)?;
    let escrow = wallet::decode_stellar_account_id(&offer.account)?;
    if info.escrow_fee_xlm > ESCROW_FEE_XLM_STROOPS || info.escrow_fee_xlm < 0 {
        anyhow::bail!("the escrow fee is {} XLM, more than {} XLM", info.escrow_fee_xlm as f64 / 1e7, ESCROW_FEE_XLM_STROOPS as f64 / 1e7);
    }
    if info.swap_fee > usdc_stroops * SWAP_FEE_BPS / 10_000 || info.swap_fee < 0 {
        anyhow::bail!("the swap fee is {} USDC, more than {}%", info.swap_fee as f64 / 1e7, SWAP_FEE_BPS as f64 / 100.0);
    }
    if info.max_time <= now {
        anyhow::bail!("the quote's time limit passed {} seconds ago", now - info.max_time);
    }
    if info.max_time > now + QUOTE_SECS + 60 {
        anyhow::bail!("the quote's time limit is {} seconds away, more than {}", info.max_time - now, QUOTE_SECS + 60);
    }
    let creation = StellarMultiTx::decode_envelope_base64(&info.creation_tx).context("the quote's creation transaction")?;
    let min_seq = creation.min_seq_num.context("the quote has no minimum sequence number")?;
    if creation.sequence <= min_seq {
        anyhow::bail!("the quote's sequence numbers don't make sense");
    }
    let want = quote_transactions(maker, taker, escrow, usdc_stroops, hash, window, info, min_seq, creation.sequence)?;
    if creation != want.creation {
        anyhow::bail!("the quote's creation transaction isn't exactly the agreed escrow");
    }
    for (name, envelope, want) in [("buyer", &offer.buyer_tx, &want.buyer), ("reclaim", &offer.reclaim_tx, &want.reclaim), ("close", &offer.close_tx, &want.close)] {
        if StellarMultiTx::decode_envelope_base64(envelope).with_context(|| format!("the quote's {name} transaction"))? != *want {
            anyhow::bail!("the quote's {name} transaction isn't the agreed one");
        }
    }
    let signature = |hex_sig: &str| hex::decode(hex_sig).ok().and_then(|s| <[u8; 64]>::try_from(s).ok());
    let (Some(maker_sig), Some(escrow_sig)) = (signature(&info.maker_signature), signature(&info.escrow_signature)) else {
        anyhow::bail!("the quote's signatures aren't hex");
    };
    if !creation.ed25519_signature_valid(passphrase, &maker, &maker_sig) || !creation.ed25519_signature_valid(passphrase, &escrow, &escrow_sig) {
        anyhow::bail!("the quote isn't signed by the maker and the escrow");
    }
    Ok(())
}

/// Taker: adds its signature to a checked quote and submits it, creating
/// the escrow. Returns the Stellar transaction hash.
pub(crate) async fn submit_quote(http: &reqwest::Client, seed: &wallet::Seed, offer: &EscrowOffer, info: &QuoteInfo, maker_account: &str) -> Result<String> {
    let creation = StellarMultiTx::decode_envelope_base64(&info.creation_tx)?;
    let maker = wallet::decode_stellar_account_id(maker_account)?;
    let escrow = wallet::decode_stellar_account_id(&offer.account)?;
    let maker_sig: [u8; 64] = hex::decode(&info.maker_signature)?.try_into().map_err(|_| anyhow::anyhow!("bad maker signature"))?;
    let escrow_sig: [u8; 64] = hex::decode(&info.escrow_signature)?.try_into().map_err(|_| anyhow::anyhow!("bad escrow signature"))?;
    let secret = wallet::stellar_secret(seed, 0);
    let xdr = creation.envelope_base64(
        wallet::STELLAR_TESTNET_PASSPHRASE,
        &[
            StellarSignature::Ed25519Made { public: &maker, signature: &maker_sig },
            StellarSignature::Ed25519Made { public: &escrow, signature: &escrow_sig },
            StellarSignature::Ed25519(&secret),
        ],
    )?;
    submit_stellar_transaction(http, &xdr).await
}

/// Taker, after submitting a quote: the same Horizon checks as
/// `validate_escrow` (exactly these signers and thresholds, exactly the
/// USDC, no sponsorships, a trustline to receive it), plus E's sequence at
/// the bump target. Returns when E was created (its sequence time), which
/// the reclaim's W counts from.
pub(crate) async fn validate_quote_escrow(
    http: &reqwest::Client,
    offer: &EscrowOffer,
    info: &QuoteInfo,
    taker_account: &str,
    usdc_stroops: i64,
    hash: [u8; 32],
) -> Result<u64> {
    let ledger = stellar_account(http, &offer.account).await?.context("the escrow account doesn't exist")?;
    if sequence_of(&ledger)? != (info.last_ledger as i64) << 32 {
        anyhow::bail!("the escrow's sequence number isn't the quote's");
    }
    check_sealed_escrow(http, &ledger, offer, taker_account, usdc_stroops, hash).await?;
    ledger["sequence_time"].as_str().and_then(|t| t.parse().ok()).context("Horizon gave no sequence time for the escrow")
}

#[cfg(test)]
mod quote_check_tests {
    use super::*;

    fn key() -> [u8; 32] {
        let mut k = [0u8; 32];
        getrandom::getrandom(&mut k).unwrap();
        k
    }

    struct Fixture {
        offer: EscrowOffer,
        info: QuoteInfo,
        maker: String,
        taker: String,
        hash: [u8; 32],
        maker_secret: [u8; 32],
        escrow_secret: [u8; 32],
    }

    const USDC: i64 = 10_000_000;
    const WINDOW: u64 = 6 * 3600;

    /// A quote as `make_quote` signs it, without Horizon.
    fn signed(now: u64, edit: impl Fn(&mut QuoteInfo)) -> Fixture {
        let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
        let (maker_secret, taker_secret, escrow_secret) = (key(), key(), key());
        let (maker, taker, escrow) = (wallet::stellar_public(&maker_secret), wallet::stellar_public(&taker_secret), wallet::stellar_public(&escrow_secret));
        let hash = key();
        let mut info = QuoteInfo { max_time: now + QUOTE_SECS, last_ledger: 5_000_010, escrow_fee_xlm: ESCROW_FEE_XLM_STROOPS, swap_fee: USDC / 100, ..Default::default() };
        edit(&mut info);
        let txs = quote_transactions(maker, taker, escrow, USDC, hash, WINDOW, &info, 77, 77 + QUOTE_SEQ_STEP).unwrap();
        info.creation_tx = txs.creation.envelope_base64(passphrase, &[]).unwrap();
        info.maker_signature = hex::encode(txs.creation.ed25519_signature(passphrase, &maker_secret).unwrap());
        info.escrow_signature = hex::encode(txs.creation.ed25519_signature(passphrase, &escrow_secret).unwrap());
        let offer = EscrowOffer {
            account: wallet::stellar_account_id(&escrow),
            buyer_tx: txs.buyer.envelope_base64(passphrase, &[]).unwrap(),
            reclaim_tx: txs.reclaim.envelope_base64(passphrase, &[]).unwrap(),
            close_tx: txs.close.envelope_base64(passphrase, &[]).unwrap(),
        };
        Fixture { offer, info, maker: wallet::stellar_account_id(&maker), taker: wallet::stellar_account_id(&taker), hash, maker_secret, escrow_secret }
    }

    fn check(f: &Fixture, now: u64) -> Result<()> {
        check_quote(&f.offer, &f.info, &f.maker, &f.taker, USDC, f.hash, WINDOW, now)
    }

    #[test]
    fn a_quote_built_as_agreed_passes() {
        let now = 1_800_000_000;
        check(&signed(now, |_| {}), now).unwrap();
    }

    #[test]
    fn fees_above_the_limits_are_refused() {
        let now = 1_800_000_000;
        let f = signed(now, |i| i.swap_fee = USDC / 50);
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("swap fee"));
        let f = signed(now, |i| i.escrow_fee_xlm = ESCROW_FEE_XLM_STROOPS * 2);
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("escrow fee"));
    }

    #[test]
    fn a_time_limit_too_far_ahead_or_past_is_refused() {
        let now = 1_800_000_000;
        assert!(check(&signed(now, |i| i.max_time = now + 3600), now).is_err());
        assert!(check(&signed(now, |_| {}), now + QUOTE_SECS + 1).is_err());
    }

    #[test]
    fn a_tampered_transaction_is_refused() {
        let now = 1_800_000_000;
        let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
        // A claim paying the taker less than agreed.
        let mut f = signed(now, |_| {});
        let mut buyer = StellarMultiTx::decode_envelope_base64(&f.offer.buyer_tx).unwrap();
        if let StellarOp::Payment { amount_stroops, .. } = &mut buyer.operations[0].1 {
            *amount_stroops -= 1;
        }
        f.offer.buyer_tx = buyer.envelope_base64(passphrase, &[]).unwrap();
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("buyer"));
        // A reclaim valid sooner than W: its hash no longer matches the
        // signer the creation transaction installs.
        let mut f = signed(now, |_| {});
        let mut reclaim = StellarMultiTx::decode_envelope_base64(&f.offer.reclaim_tx).unwrap();
        reclaim.min_seq_age = 60;
        f.offer.reclaim_tx = reclaim.envelope_base64(passphrase, &[]).unwrap();
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("reclaim"));
        // A creation transaction escrowing less USDC, re-signed by the maker.
        let mut f = signed(now, |_| {});
        let mut creation = StellarMultiTx::decode_envelope_base64(&f.info.creation_tx).unwrap();
        if let StellarOp::Payment { amount_stroops, .. } = &mut creation.operations[2].1 {
            *amount_stroops -= 1;
        }
        f.info.creation_tx = creation.envelope_base64(passphrase, &[]).unwrap();
        f.info.maker_signature = hex::encode(creation.ed25519_signature(passphrase, &f.maker_secret).unwrap());
        f.info.escrow_signature = hex::encode(creation.ed25519_signature(passphrase, &f.escrow_secret).unwrap());
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("creation"));
    }

    #[test]
    fn signatures_that_dont_verify_are_refused() {
        let now = 1_800_000_000;
        let mut f = signed(now, |_| {});
        let mut sig = hex::decode(&f.info.maker_signature).unwrap();
        sig[0] ^= 1;
        f.info.maker_signature = hex::encode(sig);
        assert!(format!("{:#}", check(&f, now).unwrap_err()).contains("signed"));
    }

    #[test]
    fn the_wrong_amount_is_refused() {
        let now = 1_800_000_000;
        let f = signed(now, |_| {});
        assert!(check_quote(&f.offer, &f.info, &f.maker, &f.taker, USDC + 1, f.hash, WINDOW, now).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_amounts() {
        assert_eq!(stroops_from_decimal("12.3400000").unwrap(), 123_400_000);
        assert_eq!(stroops_from_decimal("0.0000001").unwrap(), 1);
        assert_eq!(stroops_from_decimal("5").unwrap(), 50_000_000);
        assert!(stroops_from_decimal("1.00000001").is_err());
    }

    #[test]
    fn a_handed_over_claim_signature_makes_the_same_envelope() {
        let taker_secret = [9u8; 32];
        let taker = wallet::stellar_account_id(&wallet::stellar_public(&taker_secret));
        let maker = wallet::stellar_account_id(&[1u8; 32]);
        let (buyer, reclaim, close) = escrow_transactions([3u8; 32], 1000, &maker, &taker, 25_000_000, 1_900_000_000);
        let offer = EscrowOffer {
            account: wallet::stellar_account_id(&[3u8; 32]),
            buyer_tx: buyer.envelope_base64(wallet::STELLAR_TESTNET_PASSPHRASE, &[]).unwrap(),
            reclaim_tx: reclaim.envelope_base64(wallet::STELLAR_TESTNET_PASSPHRASE, &[]).unwrap(),
            close_tx: close.envelope_base64(wallet::STELLAR_TESTNET_PASSPHRASE, &[]).unwrap(),
        };
        let signature = hex::encode(buyer.ed25519_signature(wallet::STELLAR_TESTNET_PASSPHRASE, &taker_secret).unwrap());
        assert!(claim_signature_valid(&offer, &taker, &signature));
        // Not the taker's, or not over the buyer transaction: refused.
        assert!(!claim_signature_valid(&offer, &maker, &signature));
        let over_reclaim = hex::encode(reclaim.ed25519_signature(wallet::STELLAR_TESTNET_PASSPHRASE, &taker_secret).unwrap());
        assert!(!claim_signature_valid(&offer, &taker, &over_reclaim));
        assert!(!claim_signature_valid(&offer, &taker, "00"));
        // The maker's assembled envelope is byte for byte the taker's own.
        let preimage = [7u8; 32];
        let signature: [u8; 64] = hex::decode(&signature).unwrap().try_into().unwrap();
        let public = wallet::stellar_public(&taker_secret);
        let by_maker = buyer
            .envelope_base64(
                wallet::STELLAR_TESTNET_PASSPHRASE,
                &[StellarSignature::Ed25519Made { public: &public, signature: &signature }, StellarSignature::HashXPreimage(&preimage)],
            )
            .unwrap();
        let by_taker = buyer
            .envelope_base64(wallet::STELLAR_TESTNET_PASSPHRASE, &[StellarSignature::Ed25519(&taker_secret), StellarSignature::HashXPreimage(&preimage)])
            .unwrap();
        assert_eq!(by_maker, by_taker);
    }

    #[test]
    fn escrow_transactions_round_trip_and_share_a_sequence() {
        let maker = wallet::stellar_account_id(&[1u8; 32]);
        let taker = wallet::stellar_account_id(&[2u8; 32]);
        let (buyer, reclaim, close) = escrow_transactions([3u8; 32], 1000, &maker, &taker, 25_000_000, 1_900_000_000);
        assert_eq!(buyer.sequence, reclaim.sequence);
        assert_eq!(close.sequence, buyer.sequence + 1);
        for tx in [&buyer, &reclaim, &close] {
            let envelope = tx.envelope_base64(wallet::STELLAR_TESTNET_PASSPHRASE, &[]).unwrap();
            assert_eq!(&StellarMultiTx::decode_envelope_base64(&envelope).unwrap(), tx);
        }
    }
}

/// Spike (2026-11-28): can a maker sell its offer as ONE pre-signed Stellar
/// transaction that, when the taker submits it, creates, funds and seals
/// the escrow? Live on Stellar testnet with fresh Friendbot accounts:
/// `cargo test --release xdr_offer_spike -- --ignored --nocapture`.
#[cfg(test)]
mod xdr_offer_spike {
    use super::*;
    use sha2::{Digest, Sha256};

    const PASS: &str = wallet::STELLAR_TESTNET_PASSPHRASE;
    /// The spike's escrow window, measured by `min_seq_age` from creation.
    const W: u64 = 60;
    /// How many ledgers (about 5 s each) the taker has to submit the offer.
    /// The escrow's sequence is bumped to exactly (that last ledger << 32):
    /// above any sequence E can start with if created in time, and low
    /// enough that E can be merged (closed) once that ledger has passed.
    const OFFER_LEDGERS: i64 = 30;

    fn random32() -> [u8; 32] {
        let mut b = [0u8; 32];
        getrandom::getrandom(&mut b).unwrap();
        b
    }

    struct Party {
        seed: wallet::Seed,
        secret: [u8; 32],
        public: [u8; 32],
        id: String,
    }

    async fn party(http: &reqwest::Client, usdc: f64) -> Party {
        let mut seed = [0u8; 64];
        getrandom::getrandom(&mut seed).unwrap();
        let secret = wallet::stellar_secret(&seed, 0);
        let public = wallet::stellar_public(&secret);
        let id = wallet::stellar_account_id(&public);
        fund_wallet_if_new(http, &id).await.unwrap();
        assert!(ensure_usdc_trustline(http, &seed).await.unwrap());
        if usdc > 0.0 {
            top_up_usdc(http, &seed, usdc).await.unwrap();
        }
        Party { seed, secret, public, id }
    }

    async fn account(http: &reqwest::Client, id: &str) -> serde_json::Value {
        stellar_account_settled(http, id, Duration::from_secs(20)).await.unwrap().expect("account on Horizon")
    }

    async fn latest_ledger(http: &reqwest::Client) -> i64 {
        let v: serde_json::Value = http
            .get(format!("{}/ledgers?order=desc&limit=1", STELLAR_TESTNET.horizon_base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        v["_embedded"]["records"][0]["sequence"].as_i64().unwrap()
    }

    fn plain(source: [u8; 32], sequence: i64, ops: Vec<(Option<[u8; 32]>, StellarOp)>) -> StellarMultiTx {
        StellarMultiTx {
            source_public: source,
            fee_stroops: ESCROW_FEE_PER_OP_STROOPS * ops.len() as u32,
            sequence,
            min_time: 0,
            max_time: 0,
            min_seq_num: None,
            min_seq_age: 0,
            min_ledger: 0,
            max_ledger: 0,
            extra_signer: None,
            memo_text: Some(ESCROW_MEMO.to_string()),
            operations: ops,
        }
    }

    struct Offer {
        xdr: String,
        escrow_id: String,
        bump_to: i64,
        buyer: StellarMultiTx,
        reclaim: StellarMultiTx,
        close: StellarMultiTx,
        preimage: [u8; 32],
    }

    /// The maker signs everything up front, knowing only its own current
    /// sequence number and the latest ledger.
    fn sign_offer(maker: &Party, maker_seq: i64, offer_seq: i64, taker: &Party, usdc: i64, ledger: i64) -> Offer {
        let usdc_asset = wallet_usdc_asset();
        let escrow_secret = random32();
        let e = wallet::stellar_public(&escrow_secret);
        let escrow_id = wallet::stellar_account_id(&e);
        let preimage = random32();
        let hash: [u8; 32] = Sha256::digest(preimage).into();
        let last_ledger = ledger + OFFER_LEDGERS;
        let bump_to = last_ledger << 32;
        let buyer = plain(e, bump_to + 1, vec![(None, StellarOp::Payment { destination: taker.id.clone(), asset: usdc_asset.clone(), amount_stroops: usdc })]);
        let mut reclaim = plain(e, bump_to + 1, vec![(None, StellarOp::Payment { destination: maker.id.clone(), asset: usdc_asset.clone(), amount_stroops: usdc })]);
        reclaim.min_seq_age = W;
        let mut close = plain(
            e,
            bump_to + 2,
            vec![
                (None, StellarOp::ChangeTrust { asset: usdc_asset.clone(), limit_stroops: 0 }),
                (None, StellarOp::AccountMerge { destination: maker.id.clone() }),
            ],
        );
        // The merge fails (op_seq_num_too_far) while E's sequence is at or
        // above (ledger << 32), and a FAILED pre-authorized transaction still
        // uses up its sequence number and its signer: the close would be
        // gone for good. A ledger bound makes it merely invalid (not
        // applied, nothing used up) until the merge is allowed.
        close.min_ledger = (last_ledger + 1) as u32;
        let mut creation = plain(
            maker.public,
            offer_seq,
            vec![
                (None, StellarOp::CreateAccount { destination: escrow_id.clone(), starting_balance_stroops: ESCROW_STARTING_XLM_STROOPS }),
                (Some(e), StellarOp::ChangeTrust { asset: usdc_asset.clone(), limit_stroops: i64::MAX }),
                (None, StellarOp::Payment { destination: escrow_id.clone(), asset: usdc_asset, amount_stroops: usdc }),
                (Some(e), StellarOp::BumpSequence { bump_to }),
                (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::Ed25519(taker.public), 1)) }),
                (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::HashX(hash), 1)) }),
                (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::PreAuthTx(reclaim.hash(PASS).unwrap()), 2)) }),
                (
                    Some(e),
                    StellarOp::SetOptions { master_weight: Some(0), thresholds: Some((2, 2, 2)), signer: Some((StellarSignerKey::PreAuthTx(close.hash(PASS).unwrap()), 2)) },
                ),
            ],
        );
        creation.min_seq_num = Some(maker_seq);
        creation.max_ledger = last_ledger as u32;
        creation.max_time = now_secs() + 1800;
        let xdr = creation
            .envelope_base64(PASS, &[StellarSignature::Ed25519(&maker.secret), StellarSignature::Ed25519(&escrow_secret)])
            .unwrap();
        // The taker can decode and inspect what it would submit.
        let decoded = StellarMultiTx::decode_envelope_base64(&xdr).unwrap();
        assert_eq!(decoded, creation);
        Offer { xdr, escrow_id, bump_to, buyer, reclaim, close, preimage }
    }

    /// The close is invalid (tx_too_early) until the offer's last ledger
    /// has passed; retry until then.
    async fn close_when_allowed(http: &reqwest::Client, close: &StellarMultiTx) -> (String, u64) {
        let start = now_secs();
        loop {
            match submit_preauthorized(http, &close.envelope_base64(PASS, &[]).unwrap()).await {
                Ok(hash) => return (hash, now_secs() - start),
                Err(error) => {
                    let text = format!("{error:#}");
                    assert!(text.contains("tx_too_early"), "close failed otherwise: {text}");
                    assert!(now_secs() - start < 600, "close still refused after 10 minutes");
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        }
    }

    fn seq(account: &serde_json::Value) -> i64 {
        account["sequence"].as_str().unwrap().parse().unwrap()
    }

    /// A quote: the creation transaction with the maker's and E's
    /// signatures made in advance. Only the named taker can submit it,
    /// adding its own signature (needed for its own operations, or named as
    /// an extra signer when it has none).
    struct Quote {
        creation: StellarMultiTx,
        maker_sig: [u8; 64],
        escrow_public: [u8; 32],
        escrow_sig: [u8; 64],
        escrow_id: String,
        buyer: StellarMultiTx,
        close: StellarMultiTx,
        preimage: [u8; 32],
        signed_at: u64,
    }

    /// How long a quote may be submitted for, in seconds. Stellar judges
    /// it by the close time of the ledger the quote would land in, so in
    /// practice the taker has about 20 of them.
    const QUOTE_SECS: u64 = 30;
    /// The quote's last ledger, past the time limit (Stellar closes a ledger
    /// about every 5 s), so the time bound is what ends it; the ledger
    /// bound only guarantees the sequence bump.
    const QUOTE_LEDGERS: i64 = 10;

    /// What a maker charges and offers.
    struct QuotePolicy {
        /// The escrow fee, a flat amount of XLM (stroops) per escrow, paid by
        /// the taker when the escrow is created and kept whatever happens
        /// next. It must cover the maker's network fees for the escrow
        /// (`maker_network_fees`).
        escrow_fee_xlm: i64,
        /// The swap fee in hundredths of a percent of the USDC (100 = 1%),
        /// taken out of the escrow when the taker claims: paid only if the
        /// swap completes.
        swap_fee_bps: i64,
    }

    struct Fees {
        /// XLM stroops, from the taker to the maker, in the creation transaction.
        escrow_xlm: i64,
        /// USDC stroops, from the escrow to the maker, in the claim.
        swap_usdc: i64,
    }

    /// 0.1 XLM per escrow, for now.
    const ESCROW_FEE_XLM_STROOPS: i64 = 1_000_000;

    /// The network fees the maker pays for one escrow, in XLM stroops, in
    /// the worst case: the creation transaction, then the claim or the
    /// reclaim (whichever has more operations), then the close. The claim,
    /// reclaim and close are paid from the escrow's XLM, which would
    /// otherwise come back to the maker, so all of it is the maker's cost.
    fn maker_network_fees(swap_fee: bool) -> i64 {
        // Create E, its trustline, the USDC, the bump, four signer changes,
        // the taker's escrow-fee payment.
        let creation = 9;
        let claim_or_reclaim = if swap_fee { 2 } else { 1 };
        let close = 2;
        (creation + claim_or_reclaim + close) * ESCROW_FEE_PER_OP_STROOPS as i64
    }

    /// The fees for escrowing `usdc`: the policy's flat escrow fee, refused
    /// if it wouldn't cover the maker's network fees, and its swap fee.
    fn fees_for(policy: &QuotePolicy, usdc: i64) -> Result<Fees> {
        let swap_usdc = usdc * policy.swap_fee_bps / 10_000;
        let floor = maker_network_fees(swap_usdc > 0);
        if policy.escrow_fee_xlm < floor {
            anyhow::bail!("an escrow fee of {} XLM doesn't cover the maker's {} XLM of network fees", usd(policy.escrow_fee_xlm), usd(floor));
        }
        Ok(Fees { escrow_xlm: policy.escrow_fee_xlm, swap_usdc })
    }

    /// The taker already has a Stellar account with a USDC trustline
    /// (`quote_for` checks).
    fn sign_quote(maker: &Party, maker_seq: i64, offer_seq: i64, taker: &Party, usdc: i64, fees: &Fees, ledger: i64) -> Quote {
        let usdc_asset = wallet_usdc_asset();
        let escrow_secret = random32();
        let e = wallet::stellar_public(&escrow_secret);
        let escrow_id = wallet::stellar_account_id(&e);
        let preimage = random32();
        let hash: [u8; 32] = Sha256::digest(preimage).into();
        let last_ledger = ledger + QUOTE_LEDGERS;
        let bump_to = last_ledger << 32;
        // The claim pays the taker the USDC less the swap fee, and the maker the fee.
        let mut claim_ops = vec![(None, StellarOp::Payment { destination: taker.id.clone(), asset: usdc_asset.clone(), amount_stroops: usdc - fees.swap_usdc })];
        if fees.swap_usdc > 0 {
            claim_ops.push((None, StellarOp::Payment { destination: maker.id.clone(), asset: usdc_asset.clone(), amount_stroops: fees.swap_usdc }));
        }
        let buyer = plain(e, bump_to + 1, claim_ops);
        let mut reclaim = plain(e, bump_to + 1, vec![(None, StellarOp::Payment { destination: maker.id.clone(), asset: usdc_asset.clone(), amount_stroops: usdc })]);
        reclaim.min_seq_age = W;
        let mut close = plain(
            e,
            bump_to + 2,
            vec![
                (None, StellarOp::ChangeTrust { asset: usdc_asset.clone(), limit_stroops: 0 }),
                (None, StellarOp::AccountMerge { destination: maker.id.clone() }),
            ],
        );
        close.min_ledger = (last_ledger + 1) as u32;
        let mut ops = vec![
            (None, StellarOp::CreateAccount { destination: escrow_id.clone(), starting_balance_stroops: ESCROW_STARTING_XLM_STROOPS }),
            (Some(e), StellarOp::ChangeTrust { asset: usdc_asset.clone(), limit_stroops: i64::MAX }),
            (None, StellarOp::Payment { destination: escrow_id.clone(), asset: usdc_asset, amount_stroops: usdc }),
            (Some(e), StellarOp::BumpSequence { bump_to }),
            (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::Ed25519(taker.public), 1)) }),
            (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::HashX(hash), 1)) }),
            (Some(e), StellarOp::SetOptions { master_weight: None, thresholds: None, signer: Some((StellarSignerKey::PreAuthTx(reclaim.hash(PASS).unwrap()), 2)) }),
            (
                Some(e),
                StellarOp::SetOptions { master_weight: Some(0), thresholds: Some((2, 2, 2)), signer: Some((StellarSignerKey::PreAuthTx(close.hash(PASS).unwrap()), 2)) },
            ),
        ];
        if fees.escrow_xlm > 0 {
            // The escrow fee, kept by the maker whatever happens next.
            ops.push((Some(taker.public), StellarOp::Payment { destination: maker.id.clone(), asset: wallet::StellarAsset::Native, amount_stroops: fees.escrow_xlm }));
        }
        let taker_has_op = fees.escrow_xlm > 0;
        let mut creation = plain(maker.public, offer_seq, ops);
        let signed_at = now_secs();
        creation.min_seq_num = Some(maker_seq);
        creation.max_time = signed_at + QUOTE_SECS;
        creation.max_ledger = last_ledger as u32;
        if !taker_has_op {
            creation.extra_signer = Some(taker.public);
        }
        let maker_sig = creation.ed25519_signature(PASS, &maker.secret).unwrap();
        let escrow_sig = creation.ed25519_signature(PASS, &escrow_secret).unwrap();
        Quote { creation, maker_sig, escrow_public: e, escrow_sig, escrow_id, buyer, close, preimage, signed_at }
    }

    /// Signs a quote for a taker that can take it: one with a Stellar
    /// account holding a USDC trustline (to receive the USDC) and enough
    /// XLM above its reserve for the escrow fee. Otherwise no quote, and why.
    async fn quote_for(http: &reqwest::Client, policy: &QuotePolicy, maker: &Party, maker_seq: i64, offer_seq: i64, taker: &Party, usdc: i64) -> Result<(Quote, Fees)> {
        let Some(account) = stellar_account(http, &taker.id).await? else {
            anyhow::bail!("the taker has no Stellar account yet");
        };
        if usdc_balance(&account).is_none() {
            anyhow::bail!("the taker's Stellar account has no USDC trustline");
        }
        let fees = fees_for(policy, usdc)?;
        let spendable = account["balances"]
            .as_array()
            .and_then(|b| b.iter().find(|b| b["asset_type"] == "native"))
            .and_then(|b| b["balance"].as_str())
            .map(stroops_from_decimal)
            .transpose()?
            .unwrap_or(0)
            // 1 XLM base reserve plus 0.5 per subentry (the trustline at least).
            - 10_000_000
            - 5_000_000 * account["subentry_count"].as_i64().unwrap_or(1);
        if spendable < fees.escrow_xlm {
            anyhow::bail!("the taker has {} XLM to spare, less than the {} XLM escrow fee", usd(spendable), usd(fees.escrow_xlm));
        }
        let quote = sign_quote(maker, maker_seq, offer_seq, taker, usdc, &fees, latest_ledger(http).await);
        Ok((quote, fees))
    }

    /// What a taker submits: the maker's two signatures plus its own.
    fn taker_envelope(quote: &Quote, maker: &Party, taker: &Party) -> String {
        quote
            .creation
            .envelope_base64(
                PASS,
                &[
                    StellarSignature::Ed25519Made { public: &maker.public, signature: &quote.maker_sig },
                    StellarSignature::Ed25519Made { public: &quote.escrow_public, signature: &quote.escrow_sig },
                    StellarSignature::Ed25519(&taker.secret),
                ],
            )
            .unwrap()
    }

    fn claim_envelope(quote: &Quote, taker: &Party) -> String {
        quote.buyer.envelope_base64(PASS, &[StellarSignature::Ed25519(&taker.secret), StellarSignature::HashXPreimage(&quote.preimage)]).unwrap()
    }

    /// Stellar's result codes out of a failed submit, or the start of the text.
    fn codes(result: &Result<String>) -> String {
        match result {
            Ok(hash) => format!("SUCCEEDED {hash}"),
            Err(error) => {
                let text = format!("{error:#}");
                text.find('{')
                    .and_then(|at| serde_json::from_str::<serde_json::Value>(&text[at..]).ok())
                    .map(|body| body["extras"]["result_codes"].to_string())
                    .unwrap_or_else(|| text.chars().take(200).collect())
            }
        }
    }

    async fn usdc(http: &reqwest::Client, id: &str) -> i64 {
        usdc_balance(&account(http, id).await).map(|b| stroops_from_decimal(&b).unwrap()).unwrap_or(0)
    }

    async fn xlm(http: &reqwest::Client, id: &str) -> i64 {
        stroops_from_decimal(&xlm_balance(&account(http, id).await).unwrap()).unwrap()
    }

    async fn sleep_until(at: u64) {
        let now = now_secs();
        if at > now {
            tokio::time::sleep(Duration::from_secs(at - now)).await;
        }
    }

    fn usd(stroops: i64) -> f64 {
        stroops as f64 / 1e7
    }

    /// The quote market: a flat 0.1 XLM escrow fee when the escrow is created, a 1% swap fee out of the escrow when the taker
    /// claims, a 30-second limit, quotes only their named taker can submit,
    /// and one sequence number shared by competing quotes.
    /// `cargo test --release xdr_quote_spike -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn xdr_quote_spike() {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
        let maker = party(&http, 4.0).await;
        // Takers hold no USDC: neither fee needs any up front.
        let takers = [party(&http, 0.0).await, party(&http, 0.0).await, party(&http, 0.0).await];
        let one = 10_000_000i64;
        let policy = QuotePolicy { escrow_fee_xlm: ESCROW_FEE_XLM_STROOPS, swap_fee_bps: 100 };
        let fees = fees_for(&policy, one).unwrap();
        println!(
            "fees on 1 USDC: escrow {} XLM (the maker's network fees are {} XLM), swap {} USDC",
            usd(fees.escrow_xlm),
            usd(maker_network_fees(true)),
            usd(fees.swap_usdc)
        );
        let too_low = fees_for(&QuotePolicy { escrow_fee_xlm: 100_000, swap_fee_bps: 100 }, one);
        println!("an escrow fee of 0.01 XLM -> {}", match &too_low { Ok(_) => "accepted".to_string(), Err(e) => format!("refused: {e:#}") });
        assert!(too_low.is_err());

        // --- F: the escrow fee lands with the escrow; the swap fee with the claim.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let f = sign_quote(&maker, maker_seq, maker_seq + 1_000_000, &takers[0], one, &fees, latest_ledger(&http).await);
        assert_eq!(StellarMultiTx::decode_envelope_base64(&taker_envelope(&f, &maker, &takers[0])).unwrap(), f.creation);
        let stolen = submit_stellar_transaction(&http, &taker_envelope(&f, &maker, &takers[1])).await;
        println!("F: another taker submitting it -> {}", codes(&stolen));
        assert!(stolen.is_err());
        let (maker_usdc, taker_xlm) = (usdc(&http, &maker.id).await, xlm(&http, &takers[0].id).await);
        let landed = submit_stellar_transaction(&http, &taker_envelope(&f, &maker, &takers[0])).await;
        println!("F: submitted {}s after signing -> {}", now_secs() - f.signed_at, codes(&landed));
        landed.as_ref().unwrap();
        let taker_xlm_change = xlm(&http, &takers[0].id).await - taker_xlm;
        println!("F: escrow holds {} USDC; taker paid {} XLM escrow fee", usd(usdc(&http, &f.escrow_id).await), usd(-taker_xlm_change));
        assert_eq!(taker_xlm_change, -fees.escrow_xlm);
        println!("F: taker claimed {}", submit_stellar_transaction(&http, &claim_envelope(&f, &takers[0])).await.expect("claim F"));
        let (taker_got, maker_change) = (usdc(&http, &takers[0].id).await, usdc(&http, &maker.id).await - maker_usdc);
        println!("F: taker received {} USDC; maker USDC {:+} (escrowed -1, swap fee +{})", usd(taker_got), usd(maker_change), usd(fees.swap_usdc));
        assert_eq!(taker_got, one - fees.swap_usdc);
        assert_eq!(maker_change, fees.swap_usdc - one);
        let (closed, waited) = close_when_allowed(&http, &f.close).await;
        println!("F: escrow closed {closed} after waiting {waited}s for the ledger bound");

        // --- G: three quotes, one sequence number; the second taker submits
        // at about 15 s and wins, and the others are refused at no cost.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let ledger = latest_ledger(&http).await;
        let offer_seq = maker_seq + 1_000_000;
        let quotes: Vec<Quote> = takers.iter().map(|t| sign_quote(&maker, maker_seq, offer_seq, t, one, &fees, ledger)).collect();
        let mut before = Vec::new();
        for t in &takers {
            before.push(xlm(&http, &t.id).await);
        }
        sleep_until(quotes[1].signed_at + 15).await;
        let won = submit_stellar_transaction(&http, &taker_envelope(&quotes[1], &maker, &takers[1])).await;
        println!("G: taker 2 submitted {}s after signing -> {}", now_secs() - quotes[1].signed_at, codes(&won));
        won.as_ref().unwrap();
        for i in [0, 2] {
            let lost = submit_stellar_transaction(&http, &taker_envelope(&quotes[i], &maker, &takers[i])).await;
            println!("G: taker {} after that -> {}", i + 1, codes(&lost));
            assert!(lost.is_err());
        }
        let mut changes = Vec::new();
        for (t, b) in takers.iter().zip(&before) {
            changes.push(xlm(&http, &t.id).await - b);
        }
        println!("G: taker XLM changes {:?} stroops (only the winner paid the escrow fee)", changes);
        assert_eq!(changes, vec![0, -fees.escrow_xlm, 0]);
        println!("G: taker 2 claimed {}", submit_stellar_transaction(&http, &claim_envelope(&quotes[1], &takers[1])).await.expect("claim G"));
        let (closed, waited) = close_when_allowed(&http, &quotes[1].close).await;
        println!("G: escrow closed {closed} after waiting {waited}s");

        // --- H: past the 30 seconds, a quote is refused.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let h = sign_quote(&maker, maker_seq, maker_seq + 1_000_000, &takers[2], one, &fees, latest_ledger(&http).await);
        sleep_until(h.signed_at + QUOTE_SECS + 2).await;
        let late = submit_stellar_transaction(&http, &taker_envelope(&h, &maker, &takers[2])).await;
        println!("H: submitted {}s after signing -> {}", now_secs() - h.signed_at, codes(&late));
        assert!(late.is_err());
        let _ = (&maker.seed, &h.escrow_id);
    }

    /// `quote_for` quotes only takers that can take a quote: one with an
    /// account and a USDC trustline. Horizon reads only; nothing submitted.
    /// `cargo test --release xdr_quote_checks_spike -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn xdr_quote_checks_spike() {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
        let maker = party(&http, 1.0).await;
        let policy = QuotePolicy { escrow_fee_xlm: ESCROW_FEE_XLM_STROOPS, swap_fee_bps: 100 };
        let one = 10_000_000i64;
        let maker_seq = seq(&account(&http, &maker.id).await);
        let attempt = |taker: Party| {
            let (http, policy, maker) = (&http, &policy, &maker);
            async move {
                match quote_for(http, policy, maker, maker_seq, maker_seq + 1_000_000, &taker, one).await {
                    Ok((q, _)) => format!("QUOTED ({} operations)", q.creation.operations.len()),
                    Err(e) => format!("no quote: {e:#}"),
                }
            }
        };
        let mut seed = [0u8; 64];
        getrandom::getrandom(&mut seed).unwrap();
        let secret = wallet::stellar_secret(&seed, 0);
        let public = wallet::stellar_public(&secret);
        let id = wallet::stellar_account_id(&public);
        let fresh = || Party { seed, secret, public, id: id.clone() };
        let none = attempt(fresh()).await;
        println!("no account -> {none}");
        assert!(none.starts_with("no quote"));
        fund_wallet_if_new(&http, &id).await.unwrap();
        let untrusted = attempt(fresh()).await;
        println!("account, no USDC trustline -> {untrusted}");
        assert!(untrusted.starts_with("no quote"));
        assert!(ensure_usdc_trustline(&http, &seed).await.unwrap());
        let ready = attempt(fresh()).await;
        println!("account with a USDC trustline -> {ready}");
        assert!(ready.starts_with("QUOTED"));
    }

    #[tokio::test]
    #[ignore]
    async fn xdr_offer_spike() {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
        let maker = party(&http, 3.0).await;
        let taker = party(&http, 0.0).await;
        let one = 10_000_000i64;
        println!("maker {} taker {}", maker.id, taker.id);

        // --- A: the reclaim path, with the maker busy in between.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let a = sign_offer(&maker, maker_seq, maker_seq + 1_000_000, &taker, one, latest_ledger(&http).await);
        // The maker keeps using its account after signing (minSeqNum).
        let pay = plain(maker.public, maker_seq + 1, vec![(None, StellarOp::Payment { destination: taker.id.clone(), asset: wallet::StellarAsset::Native, amount_stroops: one })]);
        submit_stellar_transaction(&http, &pay.envelope_base64(PASS, &[StellarSignature::Ed25519(&maker.secret)]).unwrap()).await.expect("maker's own payment");
        println!("A: maker made an unrelated payment after signing");
        let created = submit_stellar_transaction(&http, &a.xdr).await.expect("taker submits offer A");
        println!("A: escrow {} created by the taker's submit {created}", a.escrow_id);
        let e = account(&http, &a.escrow_id).await;
        println!(
            "A: escrow sequence {} (bump_to {}), sequence_time {:?}, sequence_ledger {:?}, thresholds {}, signers {}",
            seq(&e), a.bump_to, e.get("sequence_time"), e.get("sequence_ledger"), e["thresholds"], e["signers"]
        );
        assert_eq!(seq(&e), a.bump_to);
        let created_at: u64 = e["sequence_time"].as_str().and_then(|s| s.parse().ok()).expect("sequence_time");
        let early = submit_preauthorized(&http, &a.reclaim.envelope_base64(PASS, &[]).unwrap()).await;
        println!("A: reclaim right away -> {}", match &early { Ok(h) => format!("SUCCEEDED {h}"), Err(e) => format!("{e:#}").chars().take(300).collect() });
        assert!(early.is_err(), "reclaim must not be valid before W");
        let reclaimed = loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Ok(h) = submit_preauthorized(&http, &a.reclaim.envelope_base64(PASS, &[]).unwrap()).await {
                break h;
            }
        };
        println!("A: reclaim landed {}s after creation ({reclaimed}); W = {W}", now_secs().saturating_sub(created_at));
        let (closed, waited) = close_when_allowed(&http, &a.close).await;
        println!("A: escrow closed {closed} after waiting {waited}s for the ledger bound");

        // --- B: the claim path.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let b = sign_offer(&maker, maker_seq, maker_seq + 1_000_000, &taker, one, latest_ledger(&http).await);
        submit_stellar_transaction(&http, &b.xdr).await.expect("taker submits offer B");
        let claim = b
            .buyer
            .envelope_base64(PASS, &[StellarSignature::Ed25519(&taker.secret), StellarSignature::HashXPreimage(&b.preimage)])
            .unwrap();
        println!("B: taker claimed {}", submit_stellar_transaction(&http, &claim).await.expect("claim B"));
        let (closed, waited) = close_when_allowed(&http, &b.close).await;
        println!("B: escrow closed {closed} after waiting {waited}s for the ledger bound");

        // --- C: the maker cancels by bumping its own sequence past the offer.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let c = sign_offer(&maker, maker_seq, maker_seq + 1_000_000, &taker, one, latest_ledger(&http).await);
        let cancel = plain(maker.public, maker_seq + 1, vec![(None, StellarOp::BumpSequence { bump_to: maker_seq + 1_000_000 })]);
        submit_stellar_transaction(&http, &cancel.envelope_base64(PASS, &[StellarSignature::Ed25519(&maker.secret)]).unwrap()).await.expect("cancel");
        let stale = submit_stellar_transaction(&http, &c.xdr).await;
        println!("C: offer after cancel -> {}", match &stale { Ok(h) => format!("SUCCEEDED {h}"), Err(e) => format!("{e:#}").chars().take(300).collect() });
        assert!(stale.is_err());

        // --- D: two outstanding offers; taking the later one voids the earlier.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let ledger = latest_ledger(&http).await;
        let d1 = sign_offer(&maker, maker_seq, maker_seq + 1_000_000, &taker, one, ledger);
        let d2 = sign_offer(&maker, maker_seq, maker_seq + 2_000_000, &taker, one, ledger);
        submit_stellar_transaction(&http, &d2.xdr).await.expect("taker submits D2");
        let d1_after = submit_stellar_transaction(&http, &d1.xdr).await;
        println!("D: D1 after D2 -> {}", match &d1_after { Ok(h) => format!("SUCCEEDED {h}"), Err(e) => format!("{e:#}").chars().take(300).collect() });
        let claim = d2
            .buyer
            .envelope_base64(PASS, &[StellarSignature::Ed25519(&taker.secret), StellarSignature::HashXPreimage(&d2.preimage)])
            .unwrap();
        println!("D: taker claimed D2 {}", submit_stellar_transaction(&http, &claim).await.expect("claim D2"));
        let (closed, waited) = close_when_allowed(&http, &d2.close).await;
        println!("D: escrow D2 closed {closed} after waiting {waited}s");

        // --- E: an offer submitted after its last ledger is refused, so an
        // escrow can never be created with its bump falling short.
        let maker_seq = seq(&account(&http, &maker.id).await);
        let ledger = latest_ledger(&http).await;
        let late = sign_offer(&maker, maker_seq, maker_seq + 1_000_000, &taker, one, ledger);
        while latest_ledger(&http).await < ledger + OFFER_LEDGERS {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        let refused = submit_stellar_transaction(&http, &late.xdr).await;
        println!("E: offer after its last ledger -> {}", match &refused { Ok(h) => format!("SUCCEEDED {h}"), Err(e) => format!("{e:#}").chars().take(300).collect() });
        assert!(refused.is_err());
        let _ = (&maker.seed, &taker.seed, &late.escrow_id, late.bump_to);
    }
}
