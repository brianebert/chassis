use super::*;

// ---------------------------------------------------------------------
// The bitcoin half of a BTC/USDC swap: a hash time locked P2WSH output
// ---------------------------------------------------------------------
//
//   OP_IF
//       OP_SHA256 <hash> OP_EQUALVERIFY <maker key>    redeem: the secret + the maker
//   OP_ELSE
//       <refund time> OP_CHECKLOCKTIMEVERIFY OP_DROP <taker key>    refund: after the time, the taker
//   OP_ENDIF
//   OP_CHECKSIG
//
// The same hash locks the Stellar escrow (src/swap_escrow.rs), so the
// maker's redeem here publishes the secret the taker then claims the USDC
// with. Both arms name a key, so whoever sees the secret in the mempool
// can't take the coins. The refund time is absolute (median time past),
// so it compares directly with the Stellar escrow's wall-clock bounds.
//
// Each swap gets its own ECDSA key, derived from the wallet seed at
// m/7700'/1'/<index>' with the index taken from the swap id, so the words
// alone can always re-derive it.

use bdk_wallet::bitcoin::{
    absolute::LockTime,
    bip32::{ChildNumber, Xpriv},
    ecdsa,
    hashes::{sha256, Hash},
    opcodes::all::*,
    script::Builder,
    secp256k1::{Message, PublicKey, Secp256k1, SecretKey},
    sighash::{EcdsaSighashType, SighashCache},
    transaction::Version,
    Amount, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness,
};

const SWAP_KEY_PURPOSE: u32 = 7700;
// Generous upper bound on a redeem/refund spend's virtual size (one P2WSH
// input with this script, one output).
pub(crate) const HTLC_SPEND_VBYTES: u64 = 180;
const DUST_SATS: u64 = 330;

/// The swap's own key on this chassis.
pub(crate) fn swap_key(seed: &wallet::Seed, network: bdk_wallet::bitcoin::Network, swap_id: &str) -> Result<SecretKey> {
    let digest = sha256::Hash::hash(format!("chassis-swap:{swap_id}").as_bytes()).to_byte_array();
    let index = u32::from_be_bytes(digest[..4].try_into().expect("4 bytes")) & 0x7fff_ffff;
    let secp = Secp256k1::new();
    let path = [
        ChildNumber::from_hardened_idx(SWAP_KEY_PURPOSE)?,
        // Coin type, as in the wallet's own paths: 0 on mainnet, 1 on the
        // test networks.
        ChildNumber::from_hardened_idx(if network == bdk_wallet::bitcoin::Network::Bitcoin { 0 } else { 1 })?,
        ChildNumber::from_hardened_idx(index)?,
    ];
    let key = Xpriv::new_master(network, seed)?.derive_priv(&secp, &path).context("deriving the swap key")?;
    Ok(key.private_key)
}

pub(crate) fn public_hex(key: &SecretKey) -> String {
    hex::encode(PublicKey::from_secret_key(&Secp256k1::new(), key).serialize())
}

pub(crate) fn parse_public(hex_key: &str) -> Result<PublicKey> {
    PublicKey::from_slice(&hex::decode(hex_key).context("public key isn't hex")?).context("not a secp256k1 public key")
}

pub(crate) fn htlc_script(hash: &[u8; 32], maker: &PublicKey, refund_after: u64, taker: &PublicKey) -> Result<ScriptBuf> {
    let lock_time = LockTime::from_time(u32::try_from(refund_after).context("refund time out of range")?)
        .context("refund time must be a unix time")?;
    Ok(Builder::new()
        .push_opcode(OP_IF)
        .push_opcode(OP_SHA256)
        .push_slice(hash)
        .push_opcode(OP_EQUALVERIFY)
        .push_slice(maker.serialize())
        .push_opcode(OP_ELSE)
        .push_lock_time(lock_time)
        .push_opcode(OP_CLTV)
        .push_opcode(OP_DROP)
        .push_slice(taker.serialize())
        .push_opcode(OP_ENDIF)
        .push_opcode(OP_CHECKSIG)
        .into_script())
}

pub(crate) enum HtlcPath<'a> {
    Redeem { preimage: &'a [u8; 32] },
    Refund { refund_after: u64 },
}

/// The fee, in sats, of an HTLC spend at `fee_rate` sat/vB.
pub(crate) fn spend_fee(fee_rate: f64) -> u64 {
    (fee_rate.max(1.0) * HTLC_SPEND_VBYTES as f64).ceil() as u64
}

/// Spends the HTLC output to `to`, paying `fee_rate` sat/vB. Both paths
/// signal replace-by-fee, so a spend that doesn't confirm can be replaced
/// with a higher fee (`tend_spend` in swap.rs).
pub(crate) fn spend_htlc(
    outpoint: OutPoint,
    value_sats: u64,
    script: &ScriptBuf,
    to: ScriptBuf,
    fee_rate: f64,
    key: &SecretKey,
    path: HtlcPath,
) -> Result<Transaction> {
    let fee = spend_fee(fee_rate);
    let out = value_sats.checked_sub(fee).filter(|out| *out >= DUST_SATS).context("the locked amount doesn't cover the fee")?;
    let (lock_time, sequence) = match path {
        HtlcPath::Redeem { .. } => (LockTime::ZERO, Sequence::ENABLE_RBF_NO_LOCKTIME),
        HtlcPath::Refund { refund_after } => (
            LockTime::from_time(refund_after as u32).context("refund time")?,
            // 0xfffffffd: below 0xffffffff, so nLockTime (and with it
            // CHECKLOCKTIMEVERIFY) is still enforced, and it signals
            // replace-by-fee. "NO_LOCKTIME" in the name means no BIP68
            // relative lock time.
            Sequence::ENABLE_RBF_NO_LOCKTIME,
        ),
    };
    let mut tx = Transaction {
        version: Version::TWO,
        lock_time,
        input: vec![TxIn { previous_output: outpoint, script_sig: ScriptBuf::new(), sequence, witness: Witness::new() }],
        output: vec![TxOut { value: Amount::from_sat(out), script_pubkey: to }],
    };
    let sighash = SighashCache::new(&tx)
        .p2wsh_signature_hash(0, script, Amount::from_sat(value_sats), EcdsaSighashType::All)
        .context("computing the signature hash")?;
    let signature = ecdsa::Signature {
        signature: Secp256k1::new().sign_ecdsa(&Message::from_digest(sighash.to_byte_array()), key),
        sighash_type: EcdsaSighashType::All,
    };
    let mut witness = Witness::new();
    witness.push(signature.serialize());
    match path {
        HtlcPath::Redeem { preimage } => {
            witness.push(preimage);
            // Exactly 0x01: segwit's MINIMALIF rule rejects any other "true"
            // (0x51, OP_TRUE's opcode, included - bitcoind refused it).
            witness.push([1u8]);
        }
        HtlcPath::Refund { .. } => witness.push([]),
    }
    witness.push(script.as_bytes());
    tx.input[0].witness = witness;
    Ok(tx)
}

/// The secret, if `spender` spends `outpoint` through the redeem arm.
pub(crate) fn preimage_from_spend(spender: &Transaction, outpoint: &OutPoint, hash: &[u8; 32]) -> Option<[u8; 32]> {
    let input = spender.input.iter().find(|input| input.previous_output == *outpoint)?;
    let items: Vec<&[u8]> = input.witness.iter().collect();
    if items.len() != 4 {
        return None; // the refund arm has three items
    }
    let preimage: [u8; 32] = items[1].try_into().ok()?;
    (sha256::Hash::hash(&preimage).to_byte_array() == *hash).then_some(preimage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bdk_wallet::bitcoin::{Network, Txid};

    fn keys() -> (SecretKey, SecretKey) {
        (SecretKey::from_slice(&[1u8; 32]).unwrap(), SecretKey::from_slice(&[2u8; 32]).unwrap())
    }

    #[test]
    fn redeem_reveals_the_preimage_and_refund_does_not() {
        let (maker, taker) = keys();
        let secp = Secp256k1::new();
        let preimage = [7u8; 32];
        let hash = sha256::Hash::hash(&preimage).to_byte_array();
        let script = htlc_script(&hash, &PublicKey::from_secret_key(&secp, &maker), 1_800_000_000, &PublicKey::from_secret_key(&secp, &taker)).unwrap();
        let outpoint = OutPoint { txid: Txid::all_zeros(), vout: 0 };
        let to = ScriptBuf::new_p2wsh(&script.wscript_hash());
        let redeem = spend_htlc(outpoint, 100_000, &script, to.clone(), 2.0, &maker, HtlcPath::Redeem { preimage: &preimage }).unwrap();
        assert_eq!(preimage_from_spend(&redeem, &outpoint, &hash), Some(preimage));
        assert_eq!(redeem.input[0].witness.nth(2), Some(&[1u8][..]), "MINIMALIF wants exactly 0x01");
        assert_eq!(redeem.output[0].value.to_sat(), 100_000 - 360);
        let refund = spend_htlc(outpoint, 100_000, &script, to, 2.0, &taker, HtlcPath::Refund { refund_after: 1_800_000_000 }).unwrap();
        assert_eq!(preimage_from_spend(&refund, &outpoint, &hash), None);
        assert_eq!(refund.lock_time.to_consensus_u32(), 1_800_000_000);
        assert!(refund.vsize() as u64 <= HTLC_SPEND_VBYTES, "{}", refund.vsize());
        assert!(redeem.vsize() as u64 <= HTLC_SPEND_VBYTES, "{}", redeem.vsize());
    }

    #[test]
    fn swap_keys_differ_per_swap_and_repeat_per_id() {
        let seed = [3u8; 64];
        let a = swap_key(&seed, Network::Regtest, "a").unwrap();
        assert_eq!(a, swap_key(&seed, Network::Regtest, "a").unwrap());
        assert_ne!(a, swap_key(&seed, Network::Regtest, "b").unwrap());
    }
}
