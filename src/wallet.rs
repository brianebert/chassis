// Chassis-held wallet: key material, derivation, Stellar transaction
// encoding, and sealed storage. Deliberately free of any HTTP, iroh-docs or
// chassis-state concerns - main.rs owns the request flow (per-app origins,
// the wallet.localhost approval page, pricing lookup, verification) and only
// calls in here for the parts that must be exactly right and are unit-tested
// against published vectors below.
//
// Keys follow the same standards external wallets use, on purpose, so a
// user can always leave: one 24-word BIP-39 phrase plus an optional BIP-39
// passphrase, the FULL 64-byte BIP-39 seed (not a truncated 32 bytes), and
// SEP-0005's SLIP-0010 ed25519 path m/44'/148'/<account>' for Stellar - the
// same derivation Freighter, Lobstr etc. use, so typing the same 24 words
// (and passphrase) into Freighter shows the same account.
//
// Chassis keeps only the seed, never the phrase or its entropy. PBKDF2 is
// one-way, so nothing chassis stores can give the words back: they're shown
// once, at creation, and a stolen wallet file can't reveal them (or open any
// wallet behind a different passphrase).

use anyhow::{Context, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};

pub const STELLAR_TESTNET_PASSPHRASE: &str = "Test SDF Network ; September 2015";
const HARDENED: u32 = 0x8000_0000;

/// The 64-byte BIP-39 seed - everything chassis stores about a wallet.
pub type Seed = [u8; 64];

/// 256 bits of fresh OS randomness.
pub fn generate_entropy() -> Result<[u8; 32]> {
    let mut entropy = [0u8; 32];
    getrandom::getrandom(&mut entropy).map_err(|error| anyhow::anyhow!("reading OS randomness: {error}"))?;
    Ok(entropy)
}

/// A brand-new random 24-word phrase. Its entropy is dropped here; the
/// caller turns the phrase into a seed and shows the words to the user once.
pub fn new_phrase() -> Result<String> {
    Ok(bip39::Mnemonic::from_entropy(&generate_entropy()?)
        .expect("32 bytes is valid BIP-39 entropy")
        .to_string())
}

/// The BIP-39 seed for a user-supplied 24-word English phrase and
/// passphrase (empty for none). The words are case- and spacing-
/// insensitive; the passphrase is used exactly as typed (NFKD-normalized,
/// per BIP-39), since any difference opens a different, valid wallet. 12-word
/// phrases are rejected rather than silently accepted with less security
/// than a freshly generated wallet would have.
pub fn seed_from_phrase(phrase: &str, passphrase: &str) -> Result<Seed> {
    let normalized = phrase.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let mnemonic = bip39::Mnemonic::parse_in_normalized(bip39::Language::English, &normalized)
        .map_err(|error| anyhow::anyhow!("not a valid BIP-39 phrase: {error}"))?;
    if mnemonic.word_count() != 24 {
        anyhow::bail!("expected a 24-word phrase, got {} words", mnemonic.word_count());
    }
    Ok(mnemonic.to_seed(passphrase))
}

/// SLIP-0010 ed25519 derivation. ed25519 only supports hardened children,
/// so every index here is hardened regardless of how it's passed in.
fn slip10_ed25519(seed: &[u8], path: &[u32]) -> [u8; 32] {
    let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(b"ed25519 seed").expect("hmac accepts any key");
    mac.update(seed);
    let mut node = mac.finalize().into_bytes();
    for index in path {
        let (key, chain_code) = node.split_at(32);
        let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(chain_code).expect("hmac accepts any key");
        mac.update(&[0u8]);
        mac.update(key);
        mac.update(&(index | HARDENED).to_be_bytes());
        node = mac.finalize().into_bytes();
    }
    node[..32].try_into().expect("32-byte slice")
}

/// The ed25519 secret for SEP-0005 Stellar account `account`
/// (m/44'/148'/<account>').
pub fn stellar_secret(seed: &Seed, account: u32) -> [u8; 32] {
    slip10_ed25519(seed, &[44, 148, account])
}

pub fn stellar_public(secret: &[u8; 32]) -> [u8; 32] {
    *iroh::SecretKey::from_bytes(secret).public().as_bytes()
}

// ----- StrKey (G.../S... addresses) -----

const STRKEY_ACCOUNT: u8 = 6 << 3; // 'G'
#[cfg(test)]
const STRKEY_SEED: u8 = 18 << 3; // 'S'

fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for byte in data {
        crc ^= (*byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn strkey_encode(version: u8, key: &[u8; 32]) -> String {
    let mut bytes = Vec::with_capacity(35);
    bytes.push(version);
    bytes.extend_from_slice(key);
    let crc = crc16_xmodem(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    data_encoding::BASE32_NOPAD.encode(&bytes)
}

fn strkey_decode(version: u8, text: &str) -> Result<[u8; 32]> {
    let bytes = data_encoding::BASE32_NOPAD
        .decode(text.as_bytes())
        .with_context(|| format!("{text:?} is not a Stellar key"))?;
    if bytes.len() != 35 || bytes[0] != version {
        anyhow::bail!("{text:?} is not the expected kind of Stellar key");
    }
    let crc = u16::from_le_bytes([bytes[33], bytes[34]]);
    if crc != crc16_xmodem(&bytes[..33]) {
        anyhow::bail!("{text:?} has a bad checksum");
    }
    Ok(bytes[1..33].try_into().expect("32-byte slice"))
}

pub fn stellar_account_id(public: &[u8; 32]) -> String {
    strkey_encode(STRKEY_ACCOUNT, public)
}

pub fn decode_stellar_account_id(account_id: &str) -> Result<[u8; 32]> {
    strkey_decode(STRKEY_ACCOUNT, account_id)
}

#[cfg(test)]
fn stellar_secret_seed(secret: &[u8; 32]) -> String {
    strkey_encode(STRKEY_SEED, secret)
}

// ----- Stellar XDR, hand-encoded -----
//
// Exactly one transaction shape is ever built here (a single
// path_payment_strict_receive), so a handful of
// fixed-layout writers is far less surface than pulling in the full
// generated stellar-xdr crate. Field order and discriminants follow
// Stellar-transaction.x / Stellar-ledger-entries.x (protocol 20+, which is
// still current for these types).

const ENVELOPE_TYPE_TX: u32 = 2;
const KEY_TYPE_ED25519: u32 = 0;
const PRECOND_TIME: u32 = 1;
const MEMO_NONE: u32 = 0;
const MEMO_TEXT: u32 = 1;
const OP_PAYMENT: u32 = 1;
const OP_PATH_PAYMENT_STRICT_RECEIVE: u32 = 2;
const OP_CHANGE_TRUST: u32 = 6;
const ASSET_TYPE_NATIVE: u32 = 0;
const ASSET_TYPE_CREDIT_ALPHANUM4: u32 = 1;

#[derive(Clone, Debug, PartialEq)]
pub enum StellarAsset {
    Native,
    /// Code of 1-4 ASCII characters, issuer as a G... account id.
    Credit4 { code: String, issuer: String },
}

#[derive(Clone, Debug)]
pub enum StellarOperation {
    /// `destination` receives exactly `amount_stroops` of `asset`, paid from
    /// the same asset.
    Payment {
        destination: String,
        asset: StellarAsset,
        amount_stroops: i64,
    },
    /// Spend at most `send_max_stroops` of `send_asset`; `destination`
    /// receives exactly `dest_amount_stroops` of `dest_asset`, converted
    /// through Stellar's own order books.
    PathPaymentStrictReceive {
        send_asset: StellarAsset,
        send_max_stroops: i64,
        destination: String,
        dest_asset: StellarAsset,
        dest_amount_stroops: i64,
    },
    /// Creates (or resizes) a trustline so the account can hold `asset`;
    /// `i64::MAX` is the conventional "no limit".
    ChangeTrust { asset: StellarAsset, limit_stroops: i64 },
}

#[derive(Clone, Debug)]
pub struct StellarTransaction {
    pub source_public: [u8; 32],
    pub fee_stroops: u32,
    pub sequence: i64,
    /// Unix seconds; the transaction is invalid after this.
    pub max_time: u64,
    pub memo_text: Option<String>,
    pub operation: StellarOperation,
}

struct Xdr(Vec<u8>);

impl Xdr {
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn i64(&mut self, value: i64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_be_bytes());
    }
    fn fixed(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
        let pad = (4 - bytes.len() % 4) % 4;
        self.0.extend(std::iter::repeat(0u8).take(pad));
    }
    fn var(&mut self, bytes: &[u8]) {
        self.u32(bytes.len() as u32);
        self.fixed(bytes);
    }
    fn account(&mut self, public: &[u8; 32]) {
        self.u32(KEY_TYPE_ED25519);
        self.fixed(public);
    }
    fn account_id(&mut self, account_id: &str) -> Result<()> {
        let public = decode_stellar_account_id(account_id)?;
        self.account(&public);
        Ok(())
    }
    fn asset(&mut self, asset: &StellarAsset) -> Result<()> {
        match asset {
            StellarAsset::Native => self.u32(ASSET_TYPE_NATIVE),
            StellarAsset::Credit4 { code, issuer } => {
                if code.is_empty() || code.len() > 4 || !code.is_ascii() {
                    anyhow::bail!("asset code {code:?} is not a 1-4 character code");
                }
                self.u32(ASSET_TYPE_CREDIT_ALPHANUM4);
                let mut padded = [0u8; 4];
                padded[..code.len()].copy_from_slice(code.as_bytes());
                self.fixed(&padded);
                self.account_id(issuer)?;
            }
        }
        Ok(())
    }
}

impl StellarTransaction {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut xdr = Xdr(Vec::new());
        xdr.account(&self.source_public); // MuxedAccount, ed25519 arm
        xdr.u32(self.fee_stroops);
        xdr.i64(self.sequence);
        xdr.u32(PRECOND_TIME);
        xdr.u64(0);
        xdr.u64(self.max_time);
        match &self.memo_text {
            None => xdr.u32(MEMO_NONE),
            Some(text) => {
                if text.len() > 28 {
                    anyhow::bail!("memo text {text:?} is longer than 28 bytes");
                }
                xdr.u32(MEMO_TEXT);
                xdr.var(text.as_bytes());
            }
        }
        xdr.u32(1); // one operation
        xdr.u32(0); // no per-operation source account
        match &self.operation {
            StellarOperation::Payment {
                destination,
                asset,
                amount_stroops,
            } => {
                xdr.u32(OP_PAYMENT);
                xdr.account_id(destination)?;
                xdr.asset(asset)?;
                xdr.i64(*amount_stroops);
            }
            StellarOperation::ChangeTrust { asset, limit_stroops } => {
                if matches!(asset, StellarAsset::Native) {
                    anyhow::bail!("an account can't add a trustline to XLM");
                }
                xdr.u32(OP_CHANGE_TRUST);
                // ChangeTrustAsset shares Asset's arms for credit assets.
                xdr.asset(asset)?;
                xdr.i64(*limit_stroops);
            }
            StellarOperation::PathPaymentStrictReceive {
                send_asset,
                send_max_stroops,
                destination,
                dest_asset,
                dest_amount_stroops,
            } => {
                xdr.u32(OP_PATH_PAYMENT_STRICT_RECEIVE);
                xdr.asset(send_asset)?;
                xdr.i64(*send_max_stroops);
                xdr.account_id(destination)?;
                xdr.asset(dest_asset)?;
                xdr.i64(*dest_amount_stroops);
                xdr.u32(0); // empty path - let the order book route it directly
            }
        }
        xdr.u32(0); // ext v0
        Ok(xdr.0)
    }

    /// Signs with `secret` (which must be `source_public`'s key) and returns
    /// the base64 TransactionEnvelope Horizon's POST /transactions expects.
    pub fn sign_to_envelope_base64(&self, secret: &[u8; 32], network_passphrase: &str) -> Result<String> {
        let key = iroh::SecretKey::from_bytes(secret);
        if key.public().as_bytes() != &self.source_public {
            anyhow::bail!("signing key does not match the transaction's source account");
        }
        let tx = self.encode()?;
        let mut payload = Vec::with_capacity(32 + 4 + tx.len());
        payload.extend_from_slice(&Sha256::digest(network_passphrase.as_bytes()));
        payload.extend_from_slice(&ENVELOPE_TYPE_TX.to_be_bytes());
        payload.extend_from_slice(&tx);
        let signature = key.sign(&Sha256::digest(&payload)).to_bytes();

        let mut envelope = Xdr(Vec::new());
        envelope.u32(ENVELOPE_TYPE_TX);
        envelope.0.extend_from_slice(&tx);
        envelope.u32(1); // one signature
        envelope.fixed(&self.source_public[28..32]); // signature hint
        envelope.var(&signature);
        use base64::Engine as _;
        Ok(base64::engine::general_purpose::STANDARD.encode(envelope.0))
    }
}

/// Decimal amount (e.g. USD price, 7-decimal Stellar asset) to stroops,
/// rounding up so a payment never lands a fraction of a stroop short.
pub fn to_stroops(amount: f64) -> Result<i64> {
    if !amount.is_finite() || amount <= 0.0 {
        anyhow::bail!("amount {amount} is not a positive number");
    }
    let stroops = (amount * 10_000_000.0).ceil();
    if stroops > i64::MAX as f64 {
        anyhow::bail!("amount {amount} is too large");
    }
    Ok(stroops as i64)
}

// ----- Sealed storage -----
//
// The wallet file holds only the 64-byte BIP-39 seed, sealed with
// XChaCha20-Poly1305 under a 32-byte key that lives somewhere else (the
// macOS login Keychain, or a separate 0600 file - see main.rs's key store).
// Format: version byte 1 || 24-byte random nonce || ciphertext+tag.

const SEAL_VERSION: u8 = 1;

pub fn seal(key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).map_err(|error| anyhow::anyhow!("reading OS randomness for a nonce: {error}"))?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let ciphertext = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext)
        .map_err(|_| anyhow::anyhow!("encrypting wallet"))?;
    let mut sealed = Vec::with_capacity(1 + 24 + ciphertext.len());
    sealed.push(SEAL_VERSION);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

pub fn open(key: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < 1 + 24 + 16 || sealed[0] != SEAL_VERSION {
        anyhow::bail!("wallet file is not in a format this chassis understands");
    }
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(XNonce::from_slice(&sealed[1..25]), &sealed[25..])
        .map_err(|_| anyhow::anyhow!("wallet file could not be decrypted - wrong key, or the file was altered"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // SEP-0005 test 1 (12 words): exercises the full BIP-39 seed ->
    // SLIP-0010 -> StrKey chain against the standard's own published
    // values. seed_from_phrase rejects 12 words by design, so this goes
    // through bip39 directly.
    #[test]
    fn sep0005_vector_matches() {
        let mnemonic = bip39::Mnemonic::parse("illness spike retreat truth genius clock brain pass fit cave bargain toe").unwrap();
        let seed = mnemonic.to_seed("");
        let secret0 = slip10_ed25519(&seed, &[44, 148, 0]);
        assert_eq!(
            stellar_account_id(&stellar_public(&secret0)),
            "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6"
        );
        assert_eq!(
            stellar_secret_seed(&secret0),
            "SBGWSG6BTNCKCOB3DIFBGCVMUPQFYPA2G4O34RMTB343OYPXU5DJDVMN"
        );
    }

    // SLIP-0010 ed25519 test vector 1, chain m/0'.
    #[test]
    fn slip10_vector_matches() {
        let seed = hex::decode("000102030405060708090a0b0c0d0e0f").unwrap();
        assert_eq!(
            hex::encode(slip10_ed25519(&seed, &[])),
            "2b4be7f19ee27bbf30c667b642d5f4aa69fd169872f8fc3059c08ebae2eb19e7"
        );
        assert_eq!(
            hex::encode(slip10_ed25519(&seed, &[0])),
            "68e0fe46dfb67e368c75379acec591dad19df3cde26e63b93a8e704f1dade7a3"
        );
    }

    fn account0(seed: &Seed) -> String {
        stellar_account_id(&stellar_public(&stellar_secret(seed, 0)))
    }

    // SEP-0005 tests 3 (24 words) and 4 (24 words + passphrase), through
    // the same seed_from_phrase restore uses.
    #[test]
    fn sep0005_24_word_vectors_match() {
        let seed = seed_from_phrase(
            "bench hurt jump file august wise shallow faculty impulse spring exact slush thunder author capable act festival slice deposit sauce coconut afford frown better",
            "",
        )
        .unwrap();
        assert_eq!(hex::encode(seed), "937ae91f6ab6f12461d9936dfc1375ea5312d097f3f1eb6fed6a82fbe38c85824da8704389831482db0433e5f6c6c9700ff1946aa75ad8cc2654d6e40f567866");
        assert_eq!(account0(&seed), "GC3MMSXBWHL6CPOAVERSJITX7BH76YU252WGLUOM5CJX3E7UCYZBTPJQ");

        let seed = seed_from_phrase(
            "cable spray genius state float twenty onion head street palace net private method loan turn phrase state blanket interest dry amazing dress blast tube",
            "p4ssphr4se",
        )
        .unwrap();
        assert_eq!(hex::encode(seed), "d425d39998fb42ce4cf31425f0eaec2f0a68f47655ea030d6d26e70200d8ff8bd4326b4bdf562ea8640a1501ae93ccd0fd7992116da5dfa24900e570a742a489");
        assert_eq!(account0(&seed), "GDAHPZ2NSYIIHZXM56Y36SBVTV5QKFIZGYMMBHOU53ETUSWTP62B63EQ");
    }

    #[test]
    fn phrase_parsing_and_passphrase() {
        let phrase = new_phrase().unwrap();
        assert_eq!(phrase.split(' ').count(), 24);
        let seed = seed_from_phrase(&phrase, "").unwrap();
        assert_eq!(seed_from_phrase(&format!("  {}  ", phrase.to_uppercase()), "").unwrap(), seed);
        // Any passphrase difference, even case, is a different wallet.
        assert_ne!(seed_from_phrase(&phrase, "Secret").unwrap(), seed);
        assert_ne!(seed_from_phrase(&phrase, "Secret").unwrap(), seed_from_phrase(&phrase, "secret").unwrap());
        assert!(seed_from_phrase("illness spike retreat truth genius clock brain pass fit cave bargain toe", "").is_err());
        assert!(seed_from_phrase("not a phrase", "").is_err());
    }

    #[test]
    fn strkey_round_trips_and_checks_checksum() {
        let id = "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6";
        let public = decode_stellar_account_id(id).unwrap();
        assert_eq!(stellar_account_id(&public), id);
        assert!(decode_stellar_account_id("GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ7").is_err());
        assert!(decode_stellar_account_id("SBGWSG6BTNCKCOB3DIFBGCVMUPQFYPA2G4O34RMTB343OYPXU5DJDVMN").is_err());
    }

    #[test]
    fn seal_round_trips_and_detects_tampering() {
        let key = generate_entropy().unwrap();
        let sealed = seal(&key, b"secret").unwrap();
        assert_eq!(open(&key, &sealed).unwrap(), b"secret");
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(&key, &tampered).is_err());
        assert!(open(&generate_entropy().unwrap(), &sealed).is_err());
    }

    #[test]
    fn stroops_round_up() {
        assert_eq!(to_stroops(5.0).unwrap(), 50_000_000);
        assert_eq!(to_stroops(0.00000001).unwrap(), 1);
        assert!(to_stroops(0.0).is_err());
        assert!(to_stroops(f64::NAN).is_err());
    }
}
