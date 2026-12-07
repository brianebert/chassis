use super::*;

// ---------------------------------------------------------------------
// Which Stellar network this chassis uses
// ---------------------------------------------------------------------
//
// One network per chassis. The wallet page's picker offers three, each a
// Stellar network and a bitcoin network together (`WalletNetwork`):
// mainnet (both mainnets, real money), testnet4 (Stellar testnet and
// bitcoin testnet4) and regtest (Stellar testnet and a private bitcoin
// regtest chain). It saves the owner's choice to DATA_DIR/wallet/network,
// and that choice wins over BOTTOM_UP_STELLAR_NETWORK and
// BOTTOM_UP_BITCOIN_NETWORK, which are only the default for a chassis
// whose owner has never picked. It's read once at startup, so switching
// saves the choice and restarts chassis. Everything Stellar - the wallet,
// app payments, create-app payments, swaps - goes through `stellar()` and
// `horizon_base()` here, never a network constant directly.
// BOTTOM_UP_STELLAR_HORIZON_URL points it at another Horizon for the same
// network.
//
// The bitcoin network has to match: mainnet with mainnet, test networks
// with test networks (`bitcoin_network` enforces it). Swap messages carry
// the bitcoin network, so two chassis on different networks never swap.

use std::sync::OnceLock;

pub(crate) const STELLAR_NETWORK_ENV: &str = "BOTTOM_UP_STELLAR_NETWORK";
pub(crate) const STELLAR_HORIZON_URL_ENV: &str = "BOTTOM_UP_STELLAR_HORIZON_URL";
/// In the wallet directory: the network the owner picked on the wallet page.
pub(crate) const STELLAR_NETWORK_FILE: &str = "network";

/// One choice on the wallet page's network picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WalletNetwork {
    /// What DATA_DIR/wallet/network holds.
    pub(crate) name: &'static str,
    pub(crate) label: &'static str,
    pub(crate) stellar: StellarNetworkConfig,
    /// A bitcoin network name, as in BOTTOM_UP_BITCOIN_NETWORK.
    pub(crate) bitcoin: &'static str,
}

pub(crate) const WALLET_MAINNET: WalletNetwork = WalletNetwork { name: "mainnet", label: "Mainnet", stellar: STELLAR_MAINNET, bitcoin: "mainnet" };
pub(crate) const WALLET_TESTNET4: WalletNetwork = WalletNetwork { name: "testnet4", label: "Testnet4", stellar: STELLAR_TESTNET, bitcoin: "testnet4" };
pub(crate) const WALLET_REGTEST: WalletNetwork = WalletNetwork { name: "regtest", label: "Regtest", stellar: STELLAR_TESTNET, bitcoin: "regtest" };
pub(crate) const WALLET_NETWORKS: [WalletNetwork; 3] = [WALLET_MAINNET, WALLET_TESTNET4, WALLET_REGTEST];

/// A picker choice by name. `testnet` is what v15 saved for testnet4.
pub(crate) fn wallet_network_named(name: &str) -> Option<WalletNetwork> {
    match name.trim() {
        "testnet" => Some(WALLET_TESTNET4),
        name => WALLET_NETWORKS.into_iter().find(|net| net.name == name),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StellarNetworkConfig {
    /// `testnet` or `mainnet`, as in BOTTOM_UP_STELLAR_NETWORK.
    pub(crate) name: &'static str,
    /// The payment network key apps and receipts see.
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    /// Signatures commit to it, so a transaction signed for one network
    /// is invalid on the other.
    pub(crate) passphrase: &'static str,
    pub(crate) horizon_base: &'static str,
    /// Circle's USDC on this network.
    pub(crate) usdc_issuer: &'static str,
    /// Friendbot, the test USDC top-up and other free-money helpers only
    /// exist where the money is fake.
    pub(crate) test_money: bool,
}

pub(crate) const STELLAR_TESTNET: StellarNetworkConfig = StellarNetworkConfig {
    name: "testnet",
    key: "stellar-testnet",
    label: "Stellar testnet",
    passphrase: wallet::STELLAR_TESTNET_PASSPHRASE,
    horizon_base: "https://horizon-testnet.stellar.org",
    usdc_issuer: "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
    test_money: true,
};

// Issuer checked live on Horizon (home domain circle.com), 2026-12-03.
pub(crate) const STELLAR_MAINNET: StellarNetworkConfig = StellarNetworkConfig {
    name: "mainnet",
    key: "stellar-mainnet",
    label: "Stellar mainnet",
    passphrase: wallet::STELLAR_MAINNET_PASSPHRASE,
    horizon_base: "https://horizon.stellar.org",
    usdc_issuer: "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN",
    test_money: false,
};

pub(crate) fn parse_stellar_network(value: Option<&str>) -> Result<StellarNetworkConfig> {
    match value.map(str::trim) {
        None | Some("") | Some("testnet") => Ok(STELLAR_TESTNET),
        Some("mainnet") => Ok(STELLAR_MAINNET),
        Some(other) => anyhow::bail!("{STELLAR_NETWORK_ENV}={other:?}: use testnet or mainnet"),
    }
}

/// Where this chassis's network came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StellarNetworkSource {
    /// Picked on the wallet page (DATA_DIR/wallet/network).
    Saved,
    /// BOTTOM_UP_STELLAR_NETWORK, the job's default.
    Environment,
    Default,
}

impl StellarNetworkSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::Environment => "environment",
            Self::Default => "default",
        }
    }
}

struct StellarSettings {
    config: StellarNetworkConfig,
    source: StellarNetworkSource,
    /// The bitcoin network the owner picked, if they picked one.
    saved_bitcoin: Option<&'static str>,
    horizon_base: String,
}

static SETTINGS: OnceLock<StellarSettings> = OnceLock::new();

/// The saved choice, if there is one. A file that doesn't name a network
/// is reported and ignored rather than stopping startup: under launchd a
/// chassis that can't start just restarts forever.
pub(crate) fn read_saved_wallet_network(wallet_dir: &Path) -> Option<WalletNetwork> {
    let path = wallet_dir.join(STELLAR_NETWORK_FILE);
    let text = std::fs::read_to_string(&path).ok()?;
    let network = wallet_network_named(&text);
    if network.is_none() {
        eprintln!("ignoring {}: {:?} is not mainnet, testnet4 or regtest", path.display(), text.trim());
    }
    network
}

/// Saves the owner's pick for the next start: written beside and renamed
/// over, so a crash never leaves half a file.
pub(crate) fn save_wallet_network(wallet_dir: &Path, network: &WalletNetwork) -> Result<()> {
    std::fs::create_dir_all(wallet_dir).with_context(|| format!("creating {}", wallet_dir.display()))?;
    let path = wallet_dir.join(STELLAR_NETWORK_FILE);
    let temp = wallet_dir.join(format!("{STELLAR_NETWORK_FILE}.tmp"));
    std::fs::write(&temp, format!("{}\n", network.name)).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("saving {}", path.display()))
}

/// The network a start would use: the saved choice, else the environment,
/// else testnet.
pub(crate) fn choose_stellar_network(
    saved: Option<WalletNetwork>,
    env: Option<&str>,
) -> Result<(StellarNetworkConfig, StellarNetworkSource)> {
    if let Some(saved) = saved {
        return Ok((saved.stellar, StellarNetworkSource::Saved));
    }
    let source = match env.map(str::trim) {
        None | Some("") => StellarNetworkSource::Default,
        Some(_) => StellarNetworkSource::Environment,
    };
    Ok((parse_stellar_network(env)?, source))
}

fn build_settings(wallet_dir: Option<&Path>) -> StellarSettings {
    let saved = wallet_dir.and_then(read_saved_wallet_network);
    let (config, source) = choose_stellar_network(saved, std::env::var(STELLAR_NETWORK_ENV).ok().as_deref())
        .unwrap_or_else(|error| {
            // Called first thing in main, so a bad setting stops startup
            // rather than a request.
            eprintln!("{error:#}");
            std::process::exit(2);
        });
    let horizon_base = std::env::var(STELLAR_HORIZON_URL_ENV)
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| config.horizon_base.to_string());
    StellarSettings { config, source, saved_bitcoin: saved.map(|net| net.bitcoin), horizon_base }
}

/// Settles the network for this run, first thing in main. `data_dir` is
/// DATA_DIR; the saved choice lives in its wallet directory.
pub(crate) fn init_stellar(data_dir: &Path) {
    let _ = SETTINGS.set(build_settings(Some(&data_dir.join("wallet"))));
}

fn settings() -> &'static StellarSettings {
    SETTINGS.get_or_init(|| build_settings(None))
}

/// The bitcoin network the owner picked on the wallet page, which wins
/// over BOTTOM_UP_BITCOIN_NETWORK.
pub(crate) fn saved_bitcoin_network() -> Option<&'static str> {
    settings().saved_bitcoin
}

/// Where this run's network came from.
pub(crate) fn stellar_network_source() -> StellarNetworkSource {
    settings().source
}

/// This chassis's Stellar network.
pub(crate) fn stellar() -> &'static StellarNetworkConfig {
    &settings().config
}

/// The Horizon this chassis talks to, without a trailing slash.
pub(crate) fn horizon_base() -> &'static str {
    &settings().horizon_base
}

/// Refuses a free-money helper (Friendbot, the test USDC top-up) on a
/// network where the money is real.
pub(crate) fn require_test_money(what: &str) -> Result<()> {
    if !stellar().test_money {
        anyhow::bail!(
            "{what} only exists on Stellar testnet; this chassis is on {}. Send this wallet XLM (and USDC) from another wallet or an exchange",
            stellar().label
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_networks() {
        assert_eq!(parse_stellar_network(None).unwrap(), STELLAR_TESTNET);
        assert_eq!(parse_stellar_network(Some(" testnet ")).unwrap(), STELLAR_TESTNET);
        assert_eq!(parse_stellar_network(Some("mainnet")).unwrap(), STELLAR_MAINNET);
        assert!(parse_stellar_network(Some("pubnet")).is_err());
    }

    #[test]
    fn saved_choice_beats_the_environment() {
        let (net, source) = choose_stellar_network(Some(WALLET_MAINNET), Some("testnet")).unwrap();
        assert_eq!((net, source), (STELLAR_MAINNET, StellarNetworkSource::Saved));
        let (net, source) = choose_stellar_network(None, Some("mainnet")).unwrap();
        assert_eq!((net, source), (STELLAR_MAINNET, StellarNetworkSource::Environment));
        let (net, source) = choose_stellar_network(None, None).unwrap();
        assert_eq!((net, source), (STELLAR_TESTNET, StellarNetworkSource::Default));
        // A saved choice even outlives a bad environment value.
        assert!(choose_stellar_network(Some(WALLET_REGTEST), Some("pubnet")).is_ok());
    }

    #[test]
    fn saved_choice_round_trips() {
        let dir = std::env::temp_dir().join(format!("chassis-network-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_saved_wallet_network(&dir), None);
        for net in WALLET_NETWORKS {
            save_wallet_network(&dir, &net).unwrap();
            assert_eq!(read_saved_wallet_network(&dir), Some(net));
        }
        // What v15 saved for testnet.
        std::fs::write(dir.join(STELLAR_NETWORK_FILE), "testnet\n").unwrap();
        assert_eq!(read_saved_wallet_network(&dir), Some(WALLET_TESTNET4));
        std::fs::write(dir.join(STELLAR_NETWORK_FILE), "pubnet").unwrap();
        assert_eq!(read_saved_wallet_network(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn networks_differ_where_it_matters() {
        assert_ne!(STELLAR_TESTNET.passphrase, STELLAR_MAINNET.passphrase);
        assert_ne!(STELLAR_TESTNET.usdc_issuer, STELLAR_MAINNET.usdc_issuer);
        assert_eq!(STELLAR_MAINNET.passphrase, "Public Global Stellar Network ; September 2015");
    }
}
