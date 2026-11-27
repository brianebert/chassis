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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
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
    let passphrase = wallet::STELLAR_TESTNET_PASSPHRASE;
    let escrow_public = wallet::decode_stellar_account_id(&offer.account)?;
    let taker_public = wallet::decode_stellar_account_id(taker_account)?;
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
