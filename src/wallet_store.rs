use super::*;

// ----- wallet key storage -----

pub(crate) const WALLET_KEYCHAIN_SERVICE: &str = "engineering.chassis.wallet";
// Holds the sealed BIP-39 seed. (Before 2026-10-28 it was
// stellar-wallet.sealed holding the phrase's entropy - no longer read.)
pub(crate) const WALLET_SEALED_FILE: &str = "stellar-wallet-seed.sealed";
pub(crate) const WALLET_KEY_FILE: &str = "wallet-sealing.key";
pub(crate) const WALLET_CONNECTED_APPS_FILE: &str = "connected-apps.json";
pub(crate) const WALLET_REQUEST_TTL: Duration = Duration::from_secs(15 * 60);
// How far the XLM cost may move between the quote and the ledger closing
// before the payment fails instead of overpaying.
pub(crate) const WALLET_SLIPPAGE: f64 = 1.02;
pub(crate) const WALLET_MAX_FEE_STROOPS: u32 = 10_000;
pub(crate) const WALLET_TX_VALID_SECS: u64 = 180;
pub(crate) const FRIENDBOT_URL: &str = "https://friendbot.stellar.org/?addr=";
// Circle's own faucet; it sends testnet USDC only to accounts that already
// trust USDC, which is why every new wallet adds that trustline.
pub(crate) const USDC_FAUCET_URL: &str = "https://faucet.circle.com/";
// What one click of the wallet page's "Get test USDC" button delivers.
pub(crate) const WALLET_TOPUP_USDC: f64 = 10.0;
// XLM the wallet keeps beyond a top-up's cost - its minimum balance
// (base reserve plus the USDC trustline) and fees - before it asks
// Friendbot for more.
pub(crate) const WALLET_XLM_RESERVE_MARGIN: f64 = 5.0;
// Horizon is load-balanced and can briefly fail, or 404 an account it
// already has (a chassis a ledger or two behind, or just after Friendbot).
// Treating either as "not funded" once showed a funded wallet as unfunded.
pub(crate) const HORIZON_ATTEMPTS: u32 = 3;
pub(crate) const HORIZON_RETRY_DELAY: Duration = Duration::from_secs(1);
// How long to keep re-asking about an account that should exist before
// believing a 404: briefly for a status check, longer right after Friendbot.
pub(crate) const WALLET_ACCOUNT_SETTLE: Duration = Duration::from_secs(10);
pub(crate) const WALLET_STATUS_SETTLE: Duration = Duration::from_secs(2);
// Friendbot waits for its transaction to close, normally ~5s.
pub(crate) const FRIENDBOT_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const WALLET_ORIGIN_SECURITY_HEADERS: &str = "content-security-policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\nx-frame-options: DENY\r\ncross-origin-opener-policy: same-origin\r\nreferrer-policy: no-referrer\r\ncache-control: no-store\r\n";

/// Set only when the wallet is enabled - `None` means "no wallet here".
pub(crate) static WALLET_CONFIG: OnceLock<WalletConfig> = OnceLock::new();
pub(crate) static WALLET_REQUESTS: OnceLock<StdMutex<HashMap<String, WalletPayRequest>>> = OnceLock::new();
/// Serializes everything that reads-then-writes the wallet: creation and
/// restore (so two can't race), and payments (so two can't reuse one
/// account sequence number).
pub(crate) static WALLET_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum WalletKeyStore {
    Keychain,
    File,
}

pub(crate) struct WalletConfig {
    pub(crate) dir: PathBuf,
    pub(crate) key_store: WalletKeyStore,
}

pub(crate) fn wallet_config() -> Option<&'static WalletConfig> {
    WALLET_CONFIG.get()
}

pub(crate) fn wallet_lock() -> &'static tokio::sync::Mutex<()> {
    WALLET_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) fn write_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))
}

/// The 32-byte key the wallet file is sealed under. Blocking: the Keychain
/// may show the user an access prompt (e.g. after an unsigned binary
/// update), so callers run this on a blocking thread, and only when the
/// user is actively using the wallet.
pub(crate) fn wallet_sealing_key_blocking(config: &WalletConfig, create: bool) -> Result<Option<[u8; 32]>> {
    match config.key_store {
        WalletKeyStore::File => {
            let path = config.dir.join(WALLET_KEY_FILE);
            match std::fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes.as_slice().try_into().map_err(|_| {
                    anyhow::anyhow!("{} is not a 32-byte key", path.display())
                })?)),
                Err(error) if error.kind() == ErrorKind::NotFound && create => {
                    let key = wallet::generate_entropy()?;
                    write_private_file(&path, &key)?;
                    Ok(Some(key))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
            }
        }
        WalletKeyStore::Keychain => wallet_keychain_key(config, create),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn wallet_keychain_key(config: &WalletConfig, create: bool) -> Result<Option<[u8; 32]>> {
    use security_framework::passwords::{get_generic_password, set_generic_password};
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    // One item per chassis install, keyed by its own wallet directory.
    let account = config.dir.display().to_string();
    match get_generic_password(WALLET_KEYCHAIN_SERVICE, &account) {
        Ok(bytes) => Ok(Some(bytes.as_slice().try_into().map_err(|_| {
            anyhow::anyhow!("the Keychain's chassis wallet key is not 32 bytes")
        })?)),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND && create => {
            let key = wallet::generate_entropy()?;
            set_generic_password(WALLET_KEYCHAIN_SERVICE, &account, &key)
                .map_err(|error| anyhow::anyhow!("saving the wallet key to the Keychain: {error}"))?;
            Ok(Some(key))
        }
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(anyhow::anyhow!("reading the wallet key from the Keychain: {error}")),
    }
}

/// iOS: the app's own Keychain, as an item that never leaves this phone
/// (not synced, not in backups) and is readable only while the phone is
/// unlocked. One chassis per app, so the item has a fixed name - an iOS
/// app's data path can change across app updates, so it can't be named
/// after the wallet directory as on macOS. A key an earlier build left in
/// a file (the file key store) moves into the Keychain, and the file goes.
#[cfg(target_os = "ios")]
pub(crate) fn wallet_keychain_key(config: &WalletConfig, create: bool) -> Result<Option<[u8; 32]>> {
    use security_framework::access_control::{ProtectionMode, SecAccessControl};
    use security_framework::passwords::{generic_password, set_generic_password_options, PasswordOptions};
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ACCOUNT: &str = "wallet";
    let options = || {
        let mut options = PasswordOptions::new_generic_password(WALLET_KEYCHAIN_SERVICE, ACCOUNT);
        options.set_access_synchronized(Some(false));
        options
    };
    let save = |key: &[u8; 32]| -> Result<()> {
        let mut options = options();
        let access = SecAccessControl::create_with_protection(Some(ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly), 0)
            .map_err(|error| anyhow::anyhow!("making the Keychain access rule: {error}"))?;
        options.set_access_control(access);
        set_generic_password_options(key, options)
            .map_err(|error| anyhow::anyhow!("saving the wallet key to the Keychain: {error}"))
    };
    match generic_password(options()) {
        Ok(bytes) => Ok(Some(bytes.as_slice().try_into().map_err(|_| {
            anyhow::anyhow!("the Keychain's chassis wallet key is not 32 bytes")
        })?)),
        Err(error) if error.code() == ERR_SEC_ITEM_NOT_FOUND => {
            let file = config.dir.join(WALLET_KEY_FILE);
            match std::fs::read(&file) {
                Ok(bytes) => {
                    let key: [u8; 32] = bytes
                        .as_slice()
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("{} is not a 32-byte key", file.display()))?;
                    save(&key)?;
                    std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
                    println!("chassis wallet: moved the wallet key from a file into the Keychain");
                    Ok(Some(key))
                }
                Err(error) if error.kind() == ErrorKind::NotFound && create => {
                    let key = wallet::generate_entropy()?;
                    save(&key)?;
                    Ok(Some(key))
                }
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error).with_context(|| format!("reading {}", file.display())),
            }
        }
        Err(error) => Err(anyhow::anyhow!("reading the wallet key from the Keychain: {error}")),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub(crate) fn wallet_keychain_key(_config: &WalletConfig, _create: bool) -> Result<Option<[u8; 32]>> {
    anyhow::bail!("the Keychain key store is only available on macOS and iOS")
}

pub(crate) fn wallet_exists(config: &WalletConfig) -> bool {
    config.dir.join(WALLET_SEALED_FILE).exists()
}

pub(crate) async fn load_wallet_seed(config: &'static WalletConfig) -> Result<wallet::Seed> {
    tokio::task::spawn_blocking(move || {
        let sealed = std::fs::read(config.dir.join(WALLET_SEALED_FILE)).context("reading the wallet file")?;
        let key = wallet_sealing_key_blocking(config, false)?
            .context("the wallet file exists but its key is missing from the key store")?;
        let seed = wallet::open(&key, &sealed)?;
        seed.as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("wallet file holds the wrong amount of key material"))
    })
    .await
    .context("wallet key task panicked")?
}

pub(crate) async fn store_new_wallet(config: &'static WalletConfig, seed: wallet::Seed) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.dir)
            .with_context(|| format!("creating {}", config.dir.display()))?;
        if wallet_exists(config) {
            anyhow::bail!("this chassis already has a wallet");
        }
        let key = wallet_sealing_key_blocking(config, true)?.context("no wallet key")?;
        write_private_file(&config.dir.join(WALLET_SEALED_FILE), &wallet::seal(&key, &seed)?)
    })
    .await
    .context("wallet key task panicked")?
}

pub(crate) fn wallet_account_id(seed: &wallet::Seed) -> String {
    wallet::stellar_account_id(&wallet::stellar_public(&wallet::stellar_secret(seed, 0)))
}

// ----- connected apps (the per-app permission) -----

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ConnectedApp {
    pub(crate) name: String,
    pub(crate) origin: String,
    pub(crate) connected_at: u64,
}

pub(crate) fn load_connected_apps(config: &WalletConfig) -> BTreeMap<String, ConnectedApp> {
    std::fs::read(config.dir.join(WALLET_CONNECTED_APPS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save_connected_apps(config: &WalletConfig, apps: &BTreeMap<String, ConnectedApp>) -> Result<()> {
    let path = config.dir.join(WALLET_CONNECTED_APPS_FILE);
    let temp = config.dir.join(format!("{WALLET_CONNECTED_APPS_FILE}.tmp"));
    std::fs::write(&temp, serde_json::to_vec_pretty(apps)?).context("writing connected apps")?;
    std::fs::rename(&temp, &path).context("saving connected apps")
}

// ----- pay requests -----

#[derive(Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum WalletRequestState {
    Pending,
    Processing,
    Paid { receipt: serde_json::Value },
    Rejected,
    Failed { error: String },
}

#[derive(Clone)]
pub(crate) struct WalletPayRequest {
    pub(crate) namespace: String,
    pub(crate) app_name: String,
    pub(crate) app_origin: String,
    pub(crate) item_id: String,
    pub(crate) description: Option<String>,
    pub(crate) amount_usd: f64,
    pub(crate) destination: String,
    pub(crate) created: Instant,
    pub(crate) state: WalletRequestState,
    /// Paying for /create-app itself rather than an app's pricing entry.
    pub(crate) create_app: bool,
    /// The sandbox session a paid /create-app request was redeemed for, so
    /// one payment can only ever start one session.
    pub(crate) create_app_session: Option<String>,
    /// A hash memo to put on the transaction: for a publication payment
    /// (PUBLISHING-DESIGN.md), the app, name and version paid for; for an
    /// app's pay request, whatever the app sent, so it can tie the payment
    /// to something of its own.
    pub(crate) memo_hash: Option<[u8; 32]>,
    /// Chassis's own page is asking (/create-app, publishing), not an app,
    /// so no connected app is needed - only the per-payment approval.
    pub(crate) chassis_page: bool,
}

pub(crate) fn wallet_requests() -> std::sync::MutexGuard<'static, HashMap<String, WalletPayRequest>> {
    let mut requests = WALLET_REQUESTS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .expect("wallet requests lock poisoned");
    requests.retain(|_, request| {
        request.created.elapsed() < WALLET_REQUEST_TTL
            || matches!(request.state, WalletRequestState::Processing)
    });
    requests
}

pub(crate) fn set_wallet_request_state(id: &str, state: WalletRequestState) {
    if let Some(request) = wallet_requests().get_mut(id) {
        request.state = state;
    }
}
