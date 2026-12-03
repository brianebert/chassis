use super::*;

// ---------------------------------------------------------------------
// Which Stellar network this chassis uses
// ---------------------------------------------------------------------
//
// One network per chassis, chosen by BOTTOM_UP_STELLAR_NETWORK: `testnet`
// (the default for now) or `mainnet`. Everything Stellar - the wallet,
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

struct StellarSettings {
    config: StellarNetworkConfig,
    horizon_base: String,
}

fn settings() -> &'static StellarSettings {
    static SETTINGS: OnceLock<StellarSettings> = OnceLock::new();
    SETTINGS.get_or_init(|| {
        let config = parse_stellar_network(std::env::var(STELLAR_NETWORK_ENV).ok().as_deref()).unwrap_or_else(|error| {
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
        StellarSettings { config, horizon_base }
    })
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
    fn networks_differ_where_it_matters() {
        assert_ne!(STELLAR_TESTNET.passphrase, STELLAR_MAINNET.passphrase);
        assert_ne!(STELLAR_TESTNET.usdc_issuer, STELLAR_MAINNET.usdc_issuer);
        assert_eq!(STELLAR_MAINNET.passphrase, "Public Global Stellar Network ; September 2015");
    }
}
