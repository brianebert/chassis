use super::*;

/// The wallet account as Horizon reports it. `Ok(None)`: it doesn't exist
/// on the ledger yet (unfunded).
pub(crate) async fn stellar_account(http: &reqwest::Client, account_id: &str) -> Result<Option<serde_json::Value>> {
    let mut attempt = 1;
    loop {
        match stellar_account_once(http, account_id).await {
            Err(error) if attempt < HORIZON_ATTEMPTS => {
                eprintln!("Horizon account {account_id}, attempt {attempt} failed, retrying: {error:#}");
                attempt += 1;
                tokio::time::sleep(HORIZON_RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

/// Like `stellar_account`, but keeps asking for up to `settle` before
/// believing a 404, for an account that should already exist.
pub(crate) async fn stellar_account_settled(
    http: &reqwest::Client,
    account_id: &str,
    settle: Duration,
) -> Result<Option<serde_json::Value>> {
    let deadline = tokio::time::Instant::now() + settle;
    loop {
        match stellar_account(http, account_id).await? {
            None if tokio::time::Instant::now() < deadline => tokio::time::sleep(HORIZON_RETRY_DELAY).await,
            account => return Ok(account),
        }
    }
}

pub(crate) async fn stellar_account_once(http: &reqwest::Client, account_id: &str) -> Result<Option<serde_json::Value>> {
    let response = http
        .get(format!("{}/accounts/{account_id}", horizon_base()))
        .send()
        .await
        .context("loading the wallet account from Horizon")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let account = response
        .error_for_status()
        .context("Horizon account request failed")?
        .json()
        .await
        .context("parsing Horizon account")?;
    Ok(Some(account))
}

pub(crate) fn xlm_balance(account: &serde_json::Value) -> Option<String> {
    account["balances"]
        .as_array()?
        .iter()
        .find(|b| b["asset_type"] == "native")?["balance"]
        .as_str()
        .map(str::to_string)
}

/// `None`: the account has no trustline to Circle's USDC, so it
/// can't hold any.
pub(crate) fn usdc_balance(account: &serde_json::Value) -> Option<String> {
    account["balances"]
        .as_array()?
        .iter()
        .find(|b| b["asset_code"] == "USDC" && b["asset_issuer"] == stellar().usdc_issuer)?["balance"]
        .as_str()
        .map(str::to_string)
}

pub(crate) fn wallet_usdc_asset() -> wallet::StellarAsset {
    wallet::StellarAsset::Credit4 {
        code: "USDC".to_string(),
        issuer: stellar().usdc_issuer.to_string(),
    }
}

/// Testnet only: Friendbot creates and funds a brand-new account with
/// 10,000 XLM. A no-op for an account that already exists.
pub(crate) async fn fund_wallet_if_new(http: &reqwest::Client, account_id: &str) -> Result<()> {
    if stellar_account(http, account_id).await?.is_some() {
        return Ok(());
    }
    if !stellar().test_money {
        anyhow::bail!(
            "{account_id} isn't open on {} yet. A Stellar account is opened by whoever first sends it XLM, with a Create Account payment of at least 2 XLM (1 for the account, 0.5 to hold USDC, and fees). Many wallets do that on their own for a new address; some exchanges can't send to one. Another chassis's wallet can: Send XLM opens it",
            stellar().label
        );
    }
    call_friendbot(http, account_id).await?;
    stellar_account_settled(http, account_id, WALLET_ACCOUNT_SETTLE)
        .await?
        .with_context(|| format!("Friendbot funded {account_id}, but Horizon doesn't show it yet - try again shortly"))?;
    Ok(())
}

/// Testnet only: 10,000 XLM from Friendbot - creating the account if it
/// doesn't exist yet, or as a plain payment if it does.
pub(crate) async fn call_friendbot(http: &reqwest::Client, account_id: &str) -> Result<()> {
    require_test_money("Friendbot")?;
    let response = http
        .get(format!("{FRIENDBOT_URL}{account_id}"))
        .timeout(FRIENDBOT_TIMEOUT)
        .send()
        .await
        .context("calling Friendbot")?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("Friendbot funding failed ({status}): {body}");
    }
    Ok(())
}

/// The wallet's key and its live ledger account, ready to sign one
/// transaction against the account's current sequence number.
pub(crate) struct WalletAccount {
    pub(crate) secret: [u8; 32],
    pub(crate) public: [u8; 32],
    pub(crate) account_id: String,
    pub(crate) ledger: serde_json::Value,
}

impl WalletAccount {
    pub(crate) async fn load(http: &reqwest::Client, seed: &wallet::Seed) -> Result<Self> {
        let secret = wallet::stellar_secret(seed, 0);
        let public = wallet::stellar_public(&secret);
        let account_id = wallet::stellar_account_id(&public);
        let ledger = stellar_account_settled(http, &account_id, WALLET_ACCOUNT_SETTLE)
            .await?
            .with_context(|| format!("the wallet account {account_id} isn't funded yet"))?;
        Ok(Self { secret, public, account_id, ledger })
    }

    pub(crate) fn sign(&self, operation: wallet::StellarOperation) -> Result<String> {
        self.sign_with_memo(operation, None)
    }

    pub(crate) fn sign_with_memo(&self, operation: wallet::StellarOperation, memo_hash: Option<[u8; 32]>) -> Result<String> {
        let sequence: i64 = self.ledger["sequence"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .context("Horizon account has no sequence number")?;
        let max_time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + WALLET_TX_VALID_SECS;
        wallet::StellarTransaction {
            source_public: self.public,
            fee_stroops: WALLET_MAX_FEE_STROOPS,
            sequence: sequence + 1,
            max_time,
            memo_text: None,
            memo_hash,
            operation,
        }
        .sign_to_envelope_base64(&self.secret, stellar().passphrase)
    }
}

/// Adds the trustline that lets the wallet hold Circle's USDC (and, on
/// testnet, receive it from Circle's faucet). True if it was just added, false if
/// the account already had it.
pub(crate) async fn ensure_usdc_trustline(http: &reqwest::Client, seed: &wallet::Seed) -> Result<bool> {
    let _guard = wallet_lock().lock().await;
    let account = WalletAccount::load(http, seed).await?;
    if usdc_balance(&account.ledger).is_some() {
        return Ok(false);
    }
    let xdr = account.sign(wallet::StellarOperation::ChangeTrust {
        asset: wallet_usdc_asset(),
        limit_stroops: i64::MAX,
    })?;
    let hash = submit_stellar_transaction(http, &xdr).await?;
    println!("chassis wallet {} now trusts USDC ({}): {hash}", account.account_id, stellar().usdc_issuer);
    Ok(true)
}

/// Funds a new account and adds its USDC trustline, reporting either
/// step's failure in `response` rather than failing the whole call - the
/// wallet itself already exists by then, and both steps can be retried
/// from the wallet page.
pub(crate) async fn prepare_wallet_account(http: &reqwest::Client, seed: &wallet::Seed, response: &mut serde_json::Value) {
    let account_id = wallet_account_id(seed);
    if let Err(error) = fund_wallet_if_new(http, &account_id).await {
        eprintln!("chassis wallet {account_id} funding failed: {error:#}");
        response["funded"] = false.into();
        response["fund_error"] = format!("{error:#}").into();
        return;
    }
    response["funded"] = true.into();
    match ensure_usdc_trustline(http, seed).await {
        Ok(_) => response["usdc_trusted"] = true.into(),
        Err(error) => {
            eprintln!("chassis wallet {account_id} USDC trustline failed: {error:#}");
            response["usdc_trusted"] = false.into();
            response["trust_error"] = format!("{error:#}").into();
        }
    }
}

/// Testnet only, in place of Circle's captcha-gated faucet: the wallet
/// swaps its own XLM for exactly `amount_usd` USDC on the exchange (a path
/// payment to itself), asking Friendbot for more XLM first if it's running
/// low.
pub(crate) async fn top_up_usdc(http: &reqwest::Client, seed: &wallet::Seed, amount_usd: f64) -> Result<String> {
    require_test_money("The test USDC top-up")?;
    let _guard = wallet_lock().lock().await;
    let quote = quote_xlm_for_usdc(http, amount_usd).await?;
    let send_max = quote * WALLET_SLIPPAGE;
    let mut account = WalletAccount::load(http, seed).await?;
    let xlm = xlm_balance(&account.ledger).and_then(|b| b.parse::<f64>().ok()).unwrap_or(0.0);
    if xlm < send_max + WALLET_XLM_RESERVE_MARGIN {
        call_friendbot(http, &account.account_id).await?;
        account = WalletAccount::load(http, seed).await?;
    }
    let xdr = account.sign(wallet::StellarOperation::PathPaymentStrictReceive {
        send_asset: wallet::StellarAsset::Native,
        send_max_stroops: wallet::to_stroops(send_max)?,
        destination: account.account_id.clone(),
        dest_asset: wallet_usdc_asset(),
        dest_amount_stroops: wallet::to_stroops(amount_usd)?,
    })?;
    let hash = submit_stellar_transaction(http, &xdr).await?;
    println!("chassis wallet {} swapped XLM for {amount_usd} test USDC: {hash}", account.account_id);
    Ok(hash)
}

/// What `amount_usd` USDC costs in XLM right now, over a direct XLM->USDC
/// market (the only route the wallet's transaction uses).
pub(crate) async fn quote_xlm_for_usdc(http: &reqwest::Client, amount_usd: f64) -> Result<f64> {
    let amount = format!("{:.7}", wallet::to_stroops(amount_usd)? as f64 / 10_000_000.0);
    let paths: serde_json::Value = http
        .get(format!("{}/paths/strict-receive", horizon_base()))
        .query(&[
            ("source_assets", "native"),
            ("destination_asset_type", "credit_alphanum4"),
            ("destination_asset_code", "USDC"),
            ("destination_asset_issuer", stellar().usdc_issuer),
            ("destination_amount", amount.as_str()),
        ])
        .send()
        .await
        .context("asking Horizon for an XLM->USDC quote")?
        .error_for_status()
        .context("Horizon quote request failed")?
        .json()
        .await
        .context("parsing Horizon quote")?;
    paths["_embedded"]["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|record| record["source_asset_type"] == "native")
        .filter(|record| record["path"].as_array().is_some_and(|path| path.is_empty()))
        .filter_map(|record| record["source_amount"].as_str()?.parse::<f64>().ok())
        .reduce(f64::min)
        .context("there is no direct XLM->USDC market on Stellar testnet for this amount right now")
}

/// XLM the account can spend, in stroops: its balance less Stellar's
/// minimum balance (two base reserves of 0.5 XLM, one more per subentry
/// and per entry it sponsors, one fewer per entry sponsored for it) and
/// XLM already promised to open offers.
pub(crate) fn spendable_xlm_stroops(account: &serde_json::Value) -> i64 {
    let Some(native) = account["balances"]
        .as_array()
        .and_then(|balances| balances.iter().find(|b| b["asset_type"] == "native"))
    else {
        return 0;
    };
    let amount = |key: &str| native[key].as_str().and_then(|text| stroops_from_decimal(text).ok()).unwrap_or(0);
    let count = |key: &str| account[key].as_i64().unwrap_or(0);
    let reserves = 2 + count("subentry_count") + count("num_sponsoring") - count("num_sponsored");
    (amount("balance") - reserves * 5_000_000 - amount("selling_liabilities")).max(0)
}

/// Whether the wallet's own USDC covers `amount_usd`; if not, it pays in XLM
/// converted on the exchange instead.
pub(crate) fn usdc_covers(account: &serde_json::Value, amount_usd: f64) -> bool {
    usdc_balance(account)
        .and_then(|balance| balance.parse::<f64>().ok())
        .is_some_and(|balance| balance >= amount_usd)
}

/// Builds, signs and submits one payment of exactly the priced USDC - from
/// the wallet's own USDC when it has enough, otherwise a path payment from
/// XLM - then verifies and redeems it through the same code an external
/// wallet's payment goes through.
pub(crate) async fn pay_from_wallet(
    endpoint: &Endpoint,
    config: &'static WalletConfig,
    request: &WalletPayRequest,
) -> Result<serde_json::Value> {
    let _guard = wallet_lock().lock().await;
    let seed = load_wallet_seed(config).await?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("building HTTP client")?;
    let account = WalletAccount::load(&http, &seed).await?;
    let amount_stroops = wallet::to_stroops(request.amount_usd)?;
    let operation = if usdc_covers(&account.ledger, request.amount_usd) {
        wallet::StellarOperation::Payment {
            destination: request.destination.clone(),
            asset: wallet_usdc_asset(),
            amount_stroops,
        }
    } else {
        let quote = quote_xlm_for_usdc(&http, request.amount_usd).await?;
        let send_max_stroops = wallet::to_stroops(quote * WALLET_SLIPPAGE)?;
        // Stellar would refuse it (op_underfunded); say why, and what to add.
        let spendable = spendable_xlm_stroops(&account.ledger);
        if spendable < send_max_stroops + i64::from(WALLET_MAX_FEE_STROOPS) {
            let usdc = usdc_balance(&account.ledger).unwrap_or_else(|| "0".to_string());
            anyhow::bail!(
                "the wallet has {} USDC and {:.4} XLM it can spend; this needs {} USDC, or about {:.2} XLM to exchange for it. Add USDC or XLM to {}",
                usdc.trim_end_matches('0').trim_end_matches('.'),
                spendable as f64 / 1e7,
                request.amount_usd,
                (send_max_stroops + i64::from(WALLET_MAX_FEE_STROOPS)) as f64 / 1e7,
                account.account_id
            );
        }
        wallet::StellarOperation::PathPaymentStrictReceive {
            send_asset: wallet::StellarAsset::Native,
            send_max_stroops,
            destination: request.destination.clone(),
            dest_asset: wallet_usdc_asset(),
            dest_amount_stroops: amount_stroops,
        }
    };
    let xdr = account.sign_with_memo(operation, request.memo_hash)?;
    let hash = verify_stellar_payment(
        &request.destination,
        "USDC",
        stellar().usdc_issuer,
        request.amount_usd,
        &xdr,
    )
    .await?;
    println!(
        "chassis wallet paid {} USDC to {} for {} ({}): {hash}",
        request.amount_usd, request.destination, request.app_name, request.item_id
    );
    serde_json::to_value(stellar_payment_receipt(endpoint, &request.destination, request.amount_usd, hash)?)
        .context("encoding receipt")
}

/// The least XLM that opens a new account: its own minimum balance, two
/// base reserves of 0.5 XLM.
pub(crate) const STELLAR_NEW_ACCOUNT_MIN_STROOPS: i64 = 10_000_000;

/// Sends `amount_stroops` of XLM from the wallet to `destination`. If the
/// destination has no account yet, a plain payment would fail, so this
/// opens it instead with Create Account and the XLM as its starting
/// balance. `memo` is a text memo, which exchanges need to credit a deposit.
pub(crate) async fn send_xlm(
    http: &reqwest::Client,
    seed: &wallet::Seed,
    destination: &str,
    amount_stroops: i64,
    memo: Option<&str>,
) -> Result<serde_json::Value> {
    let destination = destination.trim();
    wallet::decode_stellar_account_id(destination).context("that isn't a Stellar address (they start with G)")?;
    if amount_stroops <= 0 {
        anyhow::bail!("enter an amount of XLM");
    }
    let memo = memo.map(str::trim).filter(|memo| !memo.is_empty());
    if memo.is_some_and(|memo| memo.len() > 28) {
        anyhow::bail!("a Stellar text memo holds at most 28 bytes");
    }
    let _guard = wallet_lock().lock().await;
    let account = WalletAccount::load(http, seed).await?;
    if destination == account.account_id {
        anyhow::bail!("that's this wallet's own address");
    }
    let opening = stellar_account(http, destination).await?.is_none();
    if opening && amount_stroops < STELLAR_NEW_ACCOUNT_MIN_STROOPS {
        anyhow::bail!("{destination} isn't open yet, and opening it takes at least 1 XLM (2 if it will hold USDC)");
    }
    let operation = if opening {
        wallet::StellarOp::CreateAccount { destination: destination.to_string(), starting_balance_stroops: amount_stroops }
    } else {
        wallet::StellarOp::Payment { destination: destination.to_string(), asset: wallet::StellarAsset::Native, amount_stroops }
    };
    let sequence: i64 = account.ledger["sequence"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .context("Horizon account has no sequence number")?;
    let tx = wallet::StellarMultiTx {
        source_public: account.public,
        fee_stroops: WALLET_MAX_FEE_STROOPS,
        sequence: sequence + 1,
        min_time: 0,
        max_time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + WALLET_TX_VALID_SECS,
        min_seq_num: None,
        min_seq_age: 0,
        min_ledger: 0,
        max_ledger: 0,
        extra_signer: None,
        memo_text: memo.map(str::to_string),
        operations: vec![(None, operation)],
    };
    let xdr = tx.envelope_base64(stellar().passphrase, &[wallet::StellarSignature::Ed25519(&account.secret)])?;
    let hash = submit_stellar_transaction(http, &xdr).await.map_err(|error| {
        let text = format!("{error:#}");
        if text.contains("op_underfunded") || text.contains("op_low_reserve") && !opening {
            anyhow::anyhow!("this wallet doesn't have that much XLM to spare: it must keep its own minimum balance (1 XLM, plus 0.5 for USDC) and fees")
        } else if text.contains("op_low_reserve") {
            anyhow::anyhow!("that's less than a new account needs to open")
        } else if text.contains("op_already_exists") {
            anyhow::anyhow!("{destination} was opened by someone else just now; send again")
        } else {
            error
        }
    })?;
    println!(
        "chassis wallet {} {} {destination} with {} XLM: {hash}",
        account.account_id,
        if opening { "opened" } else { "paid" },
        amount_stroops as f64 / 10_000_000.0
    );
    Ok(serde_json::json!({ "hash": hash, "opened": opening, "network": stellar().key }))
}

/// Sends USDC to an open account that already trusts Circle's USDC. Unlike
/// XLM, USDC can't open an account or reach one without the trustline.
pub(crate) async fn send_usdc(
    http: &reqwest::Client,
    seed: &wallet::Seed,
    destination: &str,
    amount_stroops: i64,
    memo: Option<&str>,
) -> Result<serde_json::Value> {
    let destination = destination.trim();
    wallet::decode_stellar_account_id(destination).context("that isn't a Stellar address (they start with G)")?;
    if amount_stroops <= 0 {
        anyhow::bail!("enter an amount of USDC");
    }
    let memo = memo.map(str::trim).filter(|memo| !memo.is_empty());
    if memo.is_some_and(|memo| memo.len() > 28) {
        anyhow::bail!("a Stellar text memo holds at most 28 bytes");
    }
    let _guard = wallet_lock().lock().await;
    let account = WalletAccount::load(http, seed).await?;
    if destination == account.account_id {
        anyhow::bail!("that's this wallet's own address");
    }
    if usdc_balance(&account.ledger).is_none() {
        anyhow::bail!("this wallet can't hold USDC yet: add USDC first");
    }
    match stellar_account(http, destination).await? {
        None => anyhow::bail!("{destination} isn't open yet; open it by sending it XLM first (at least 2 XLM to hold USDC)"),
        Some(ledger) if usdc_balance(&ledger).is_none() => {
            anyhow::bail!("{destination} can't receive USDC: it has no USDC trustline (its owner adds one first)")
        }
        Some(_) => {}
    }
    let sequence: i64 = account.ledger["sequence"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .context("Horizon account has no sequence number")?;
    let tx = wallet::StellarMultiTx {
        source_public: account.public,
        fee_stroops: WALLET_MAX_FEE_STROOPS,
        sequence: sequence + 1,
        min_time: 0,
        max_time: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + WALLET_TX_VALID_SECS,
        min_seq_num: None,
        min_seq_age: 0,
        min_ledger: 0,
        max_ledger: 0,
        extra_signer: None,
        memo_text: memo.map(str::to_string),
        operations: vec![(
            None,
            wallet::StellarOp::Payment { destination: destination.to_string(), asset: wallet_usdc_asset(), amount_stroops },
        )],
    };
    let xdr = tx.envelope_base64(stellar().passphrase, &[wallet::StellarSignature::Ed25519(&account.secret)])?;
    let hash = submit_stellar_transaction(http, &xdr).await.map_err(|error| {
        let text = format!("{error:#}");
        if text.contains("op_underfunded") {
            anyhow::anyhow!("this wallet doesn't have that much USDC")
        } else if text.contains("op_no_trust") || text.contains("op_not_authorized") {
            anyhow::anyhow!("{destination} can't receive USDC: it has no USDC trustline")
        } else if text.contains("op_line_full") {
            anyhow::anyhow!("{destination} can't hold that much more USDC")
        } else if text.contains("tx_insufficient_balance") {
            anyhow::anyhow!("this wallet doesn't have enough XLM for the fee")
        } else {
            error
        }
    })?;
    println!(
        "chassis wallet {} paid {destination} {} USDC: {hash}",
        account.account_id,
        amount_stroops as f64 / 10_000_000.0
    );
    Ok(serde_json::json!({ "hash": hash, "opened": false, "network": stellar().key }))
}

#[cfg(test)]
mod send_tests {
    #[test]
    fn spendable_xlm_leaves_the_minimum_balance() {
        // The 4950 wallet that failed with op_underfunded: one trustline.
        let account = serde_json::json!({
            "subentry_count": 1,
            "balances": [
                {"asset_type": "credit_alphanum4", "asset_code": "USDC", "balance": "0.0000000"},
                {"asset_type": "native", "balance": "1.5136948", "selling_liabilities": "0.0000000"}
            ]
        });
        assert_eq!(super::spendable_xlm_stroops(&account), 136_948);
        // An open offer's XLM and a sponsored entry change it; never below zero.
        let account = serde_json::json!({
            "subentry_count": 2, "num_sponsored": 1,
            "balances": [{"asset_type": "native", "balance": "3.0000000", "selling_liabilities": "0.2500000"}]
        });
        assert_eq!(super::spendable_xlm_stroops(&account), 12_500_000);
        let account = serde_json::json!({"subentry_count": 3, "balances": [{"asset_type": "native", "balance": "1.0000000"}]});
        assert_eq!(super::spendable_xlm_stroops(&account), 0);
    }

    use super::*;

    // Checked before anything touches the seed or Horizon.
    #[tokio::test]
    async fn send_checks_its_input_first() {
        let http = reqwest::Client::new();
        let seed = [7u8; 64];
        let error = send_xlm(&http, &seed, "not-an-address", 10_000_000, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("isn't a Stellar address"), "{error:#}");
        let somebody = wallet::stellar_account_id(&wallet::stellar_public(&wallet::stellar_secret(&seed, 1)));
        let error = send_xlm(&http, &seed, &somebody, 0, None).await.unwrap_err();
        assert!(format!("{error:#}").contains("amount"), "{error:#}");
        let error = send_xlm(&http, &seed, &somebody, 10_000_000, Some("a memo much longer than twenty-eight bytes")).await.unwrap_err();
        assert!(format!("{error:#}").contains("28 bytes"), "{error:#}");
    }
}
