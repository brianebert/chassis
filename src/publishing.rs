//! Paid publishing (PUBLISHING-DESIGN.md).
//!
//! A root that names a publications document (`publications.ticket`) is
//! written only by its publishers. Every chassis builds the Published list
//! itself from the root's `grandfathered/` entries and the publications
//! document's `pub/` entries, each of which counts only if the Stellar
//! payment it names really happened. A root without `publications.ticket`
//! is an old, publicly writable root, and the `apps/` registry
//! (`directory.rs`) keeps working as before.

use super::*;
use base64::Engine as _;
use sha2::{Digest as _, Sha256};
use std::sync::RwLock as StdRwLock;

pub(crate) const PRICING_PUBLISH_KEY: &str = "pricing/publish";
pub(crate) const PUBLICATIONS_TICKET_KEY: &str = "publications.ticket";
pub(crate) const GRANDFATHERED_PREFIX: &str = "grandfathered/";
pub(crate) const PUBLICATION_PREFIX: &str = "pub/";
pub(crate) const WITHDRAWN_PREFIX: &str = "withdrawn/";
/// What Horizon said about each publication payment, so each chassis asks
/// about a transaction once.
const PUBLICATION_TX_CACHE_FILE: &str = ".publication-transactions.json";
const PUBLICATIONS_REBUILD_INTERVAL: Duration = Duration::from_secs(60);
/// A transaction Horizon doesn't know (yet) is asked about again after
/// this, doubling each time up to `NOT_FOUND_MAX_RETRY`.
const NOT_FOUND_FIRST_RETRY: u64 = 60;
const NOT_FOUND_MAX_RETRY: u64 = 24 * 60 * 60;
const DAY_SECS: u64 = 24 * 60 * 60;

/// `pricing/publish` in the root.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PublishPricing {
    /// `testnet` or `mainnet` (`stellar-` prefixed names are accepted too).
    pub(crate) network: String,
    pub(crate) asset_issuer: String,
    pub(crate) destination: String,
    pub(crate) prices: Vec<PublishPrice>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PublishPrice {
    /// USD (USDC).
    pub(crate) amount: f64,
    pub(crate) from_ledger: u64,
    /// Days each payment keeps an app listed; none: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) days: Option<u64>,
    /// Days after that the name stays reserved for the app, so its owner
    /// can renew before anyone else takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) grace_days: Option<u64>,
}

impl PublishPricing {
    pub(crate) fn network_config(&self) -> Result<StellarNetworkConfig> {
        let name = self.network.trim();
        parse_stellar_network(Some(name.strip_prefix("stellar-").unwrap_or(name)))
            .with_context(|| format!("{PRICING_PUBLISH_KEY} names an unknown network {name:?}"))
    }

    /// The minimum in effect at `ledger`: the latest price that applies from
    /// that ledger or earlier, or the earliest price if none does yet.
    pub(crate) fn minimum_at(&self, ledger: u64) -> Option<f64> {
        self.price_at(ledger).map(|price| price.amount)
    }

    /// The price entry in effect at `ledger` (see `minimum_at`).
    pub(crate) fn price_at(&self, ledger: u64) -> Option<PublishPrice> {
        let mut prices = self.prices.clone();
        prices.sort_by_key(|price| price.from_ledger);
        prices
            .iter()
            .rev()
            .find(|price| price.from_ledger <= ledger)
            .or_else(|| prices.first())
            .cloned()
    }

    /// (listing seconds, grace seconds) a payment at `ledger` buys; `None`:
    /// listed with no time limit.
    pub(crate) fn period_at(&self, ledger: u64) -> Option<(u64, u64)> {
        let price = self.price_at(ledger)?;
        let days = price.days?;
        Some((days * DAY_SECS, price.grace_days.unwrap_or(0) * DAY_SECS))
    }

    /// The minimum for a payment made now.
    pub(crate) fn current_minimum(&self) -> Option<f64> {
        self.minimum_at(u64::MAX)
    }

    fn horizon(&self) -> Result<String> {
        let config = self.network_config()?;
        Ok(if config.key == stellar().key {
            horizon_base().to_string()
        } else {
            config.horizon_base.to_string()
        })
    }
}

/// One payment's record, at `pub/<namespace>/<tx>` in the publications
/// document.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PublicationEntry {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) collection: String,
    pub(crate) read_ticket: String,
    pub(crate) proof: String,
    pub(crate) tx: String,
}

/// `withdrawn/<namespace>` in the publications document.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WithdrawalEntry {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) tx: String,
    pub(crate) proof: String,
}

/// The bytes a publication's proof signs and its memo hashes: name, 0,
/// namespace, 0, collection.
pub(crate) fn publication_message(name: &str, namespace: iroh_docs::NamespaceId, collection: Hash) -> Vec<u8> {
    let mut message = name.as_bytes().to_vec();
    message.push(0);
    message.extend_from_slice(namespace.as_bytes());
    message.push(0);
    message.extend_from_slice(collection.as_bytes());
    message
}

/// The memo a publication payment carries.
pub(crate) fn publication_memo(name: &str, namespace: iroh_docs::NamespaceId, collection: Hash) -> [u8; 32] {
    Sha256::digest(publication_message(name, namespace, collection)).into()
}

pub(crate) fn withdrawal_message(name: &str, namespace: iroh_docs::NamespaceId, tx: &str) -> Vec<u8> {
    let mut message = b"withdraw".to_vec();
    message.push(0);
    message.extend_from_slice(name.as_bytes());
    message.push(0);
    message.extend_from_slice(namespace.as_bytes());
    message.push(0);
    message.extend_from_slice(tx.as_bytes());
    message
}

fn verify_namespace_signature(namespace: iroh_docs::NamespaceId, message: &[u8], proof_hex: &str) -> Result<()> {
    let bytes = hex::decode(proof_hex).context("proof is not valid hex")?;
    let signature = Signature::try_from(bytes.as_slice()).context("proof is not a valid signature")?;
    namespace
        .into_public_key()
        .context("namespace is not a valid key")?
        .verify(message, &signature)
        .context("proof does not verify")
}

fn is_tx_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// What Horizon said about a transaction.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum TxFacts {
    Found {
        successful: bool,
        /// Hex of the hash memo, if the memo is a hash.
        memo_hash: Option<String>,
        ledger: u64,
        paging_token: u64,
        payments: Vec<PaidOperation>,
        /// Unix seconds the ledger closed; when a listing period starts.
        /// Missing only in facts cached before listing periods existed,
        /// which are asked for again.
        #[serde(default)]
        closed_at: Option<u64>,
    },
    NotFound {
        checked_at: u64,
        retry_after: u64,
    },
}

/// A payment or path payment's receiving side.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaidOperation {
    pub(crate) to: String,
    pub(crate) asset_code: String,
    pub(crate) asset_issuer: String,
    pub(crate) amount_stroops: i64,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn stroops_from_text(text: &str) -> Option<i64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 7 {
        return None;
    }
    let whole: i64 = whole.parse().ok()?;
    let fraction: i64 = format!("{fraction:0<7}").parse().ok()?;
    whole.checked_mul(10_000_000)?.checked_add(fraction)
}

/// Asks Horizon about `tx`. `Ok(None)`: Horizon doesn't know it.
pub(crate) async fn fetch_tx_facts(http: &reqwest::Client, horizon: &str, tx: &str) -> Result<Option<TxFacts>> {
    let response = http
        .get(format!("{horizon}/transactions/{tx}"))
        .send()
        .await
        .context("asking Horizon about a publication payment")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let transaction: serde_json::Value = response
        .error_for_status()
        .context("Horizon transaction request failed")?
        .json()
        .await
        .context("parsing Horizon transaction")?;
    let successful = transaction["successful"].as_bool().unwrap_or(false);
    let memo_hash = if transaction["memo_type"].as_str() == Some("hash") {
        transaction["memo"]
            .as_str()
            .and_then(|memo| base64::engine::general_purpose::STANDARD.decode(memo).ok())
            .filter(|bytes| bytes.len() == 32)
            .map(hex::encode)
    } else {
        None
    };
    let ledger = transaction["ledger"].as_u64().context("Horizon transaction has no ledger")?;
    let paging_token = transaction["paging_token"]
        .as_str()
        .and_then(|token| token.parse().ok())
        .context("Horizon transaction has no paging token")?;
    let operations: serde_json::Value = http
        .get(format!("{horizon}/transactions/{tx}/operations?limit=200"))
        .send()
        .await
        .context("asking Horizon for a publication payment's operations")?
        .error_for_status()
        .context("Horizon operations request failed")?
        .json()
        .await
        .context("parsing Horizon operations")?;
    let payments = operations["_embedded"]["records"]
        .as_array()
        .map(|records| {
            records
                .iter()
                .filter(|op| {
                    matches!(
                        op["type"].as_str(),
                        Some("payment") | Some("path_payment_strict_receive") | Some("path_payment_strict_send")
                    )
                })
                .filter_map(|op| {
                    Some(PaidOperation {
                        to: op["to"].as_str()?.to_string(),
                        asset_code: op["asset_code"].as_str().unwrap_or_default().to_string(),
                        asset_issuer: op["asset_issuer"].as_str().unwrap_or_default().to_string(),
                        amount_stroops: stroops_from_text(op["amount"].as_str()?)?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let closed_at = transaction["created_at"].as_str().and_then(horizon_time);
    Ok(Some(TxFacts::Found { successful, memo_hash, ledger, paging_token, payments, closed_at }))
}

/// A payment that publishes: what it pays for and how much.
#[derive(Clone, Debug)]
pub(crate) struct CheckedPayment {
    pub(crate) amount_stroops: i64,
    pub(crate) paging_token: u64,
    pub(crate) ledger: u64,
    pub(crate) closed_at: u64,
}

/// Checks a transaction against a publication's memo and the root's price.
pub(crate) fn check_payment(facts: &TxFacts, pricing: &PublishPricing, memo: &[u8; 32]) -> Result<CheckedPayment> {
    let TxFacts::Found { successful, memo_hash, ledger, paging_token, payments, closed_at } = facts else {
        anyhow::bail!("Horizon doesn't know this transaction");
    };
    if !successful {
        anyhow::bail!("the transaction failed");
    }
    if memo_hash.as_deref() != Some(hex::encode(memo).as_str()) {
        anyhow::bail!("the transaction's memo doesn't name this app, name and version");
    }
    let minimum = pricing
        .minimum_at(*ledger)
        .context("pricing/publish has no prices")?;
    let minimum_stroops = wallet::to_stroops(minimum)?;
    let amount_stroops = payments
        .iter()
        .filter(|op| op.to == pricing.destination && op.asset_code == "USDC" && op.asset_issuer == pricing.asset_issuer)
        .map(|op| op.amount_stroops)
        .max()
        .context("the transaction pays no USDC to the publication destination")?;
    if amount_stroops < minimum_stroops {
        anyhow::bail!("the transaction paid less than the {minimum} USDC fee in effect at its ledger");
    }
    let closed_at = closed_at.context("Horizon didn't say when the transaction's ledger closed")?;
    Ok(CheckedPayment { amount_stroops, paging_token: *paging_token, ledger: *ledger, closed_at })
}

/// One app in the Published list.
#[derive(Clone, Debug)]
pub(crate) struct PublishedApp {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) read_ticket: String,
    pub(crate) grandfathered: bool,
    /// Grandfathered entries' description; a paid app's comes from its own
    /// document (`app.description`).
    pub(crate) description: Option<String>,
    /// The collection its latest payment covers; `None` for a grandfathered
    /// app, which is served from its current `app.collection`.
    pub(crate) collection: Option<Hash>,
    pub(crate) amount_stroops: Option<i64>,
    pub(crate) latest_tx: Option<String>,
    pub(crate) latest_token: Option<u64>,
    /// Unix seconds the listing ends; `None`: no limit.
    pub(crate) expires_at: Option<u64>,
}

/// A name whose listing has ended but which is still reserved for its app
/// during the grace period.
#[derive(Clone, Debug)]
pub(crate) struct HeldName {
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) expired_at: u64,
    pub(crate) held_until: u64,
    pub(crate) latest_token: u64,
}

/// What a build decides: the listed apps, in order, and the names in grace.
pub(crate) struct DecidedList {
    pub(crate) apps: Vec<PublishedApp>,
    pub(crate) held: Vec<HeldName>,
    /// Per app, the paging token of the latest payment any valid
    /// publication names, counted or not (withdrawn, lapsed).
    pub(crate) recorded_through: HashMap<String, u64>,
}

/// The Published list, in display order.
pub(crate) struct PublishedList {
    pub(crate) apps: Vec<PublishedApp>,
    /// Names whose listing ended, reserved for their app until `held_until`.
    pub(crate) held: Vec<HeldName>,
    pub(crate) pricing: Option<PublishPricing>,
    pub(crate) publications: iroh_docs::NamespaceId,
    pub(crate) recorded_through: HashMap<String, u64>,
}

impl PublishedList {
    pub(crate) fn by_namespace(&self, namespace: &str) -> Option<&PublishedApp> {
        self.apps.iter().find(|app| app.namespace == namespace)
    }

    pub(crate) fn by_name(&self, name: &str) -> Option<&PublishedApp> {
        self.apps.iter().find(|app| app.name == name)
    }

    pub(crate) fn held_name(&self, name: &str) -> Option<&HeldName> {
        self.held.iter().find(|held| held.name == name)
    }

    pub(crate) fn held_for(&self, namespace: &str) -> Option<&HeldName> {
        self.held.iter().find(|held| held.namespace == namespace)
    }

    /// The paging token of the latest payment a publication of `namespace`
    /// already names - counted, withdrawn or lapsed: a payment found on the
    /// ledger must be newer to count as a new one (a renewal or a
    /// republish of the same version carries the same memo, and a
    /// withdrawn payment never counts again).
    pub(crate) fn latest_token_for(&self, namespace: &str) -> Option<u64> {
        let listed = self
            .by_namespace(namespace)
            .and_then(|app| app.latest_token)
            .or_else(|| self.held_for(namespace).map(|held| held.latest_token));
        listed.max(self.recorded_through.get(namespace).copied())
    }
}

static PUBLISHED_LIST: StdRwLock<Option<Arc<PublishedList>>> = StdRwLock::new(None);

/// The Published list this chassis last built; `None` while the root is
/// an old one (no `publications.ticket`) or before the first build.
pub(crate) fn published_list() -> Option<Arc<PublishedList>> {
    PUBLISHED_LIST.read().expect("published list lock poisoned").clone()
}

fn set_published_list(list: Option<Arc<PublishedList>>) {
    *PUBLISHED_LIST.write().expect("published list lock poisoned") = list;
}

/// A root entry's bytes, read locally (the root syncs on its own).
async fn root_entry_bytes(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[EndpointId],
    root_doc: &iroh_docs::api::Doc,
    key: &str,
) -> Option<Bytes> {
    let entry = root_doc
        .get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .ok()??;
    if entry.content_len() == 0 {
        return None;
    }
    ensure_local(store, endpoint, provider_ids, entry.content_hash()).await.ok()?;
    store.get_bytes(entry.content_hash()).await.ok()
}

/// Whether `root_namespace` names a publications document, read from the
/// local copy: the new root does, an old root doesn't.
pub(crate) async fn root_has_publications(docs: &Docs, root_namespace: iroh_docs::NamespaceId) -> bool {
    let Ok(Some(root_doc)) = docs.open(root_namespace).await else {
        return false;
    };
    matches!(
        root_doc
            .get_one(Query::single_latest_per_key().key_exact(PUBLICATIONS_TICKET_KEY))
            .await,
        Ok(Some(entry)) if entry.content_len() > 0
    )
}

fn presence_candidate_ids(presence_peers: &SharedPresencePeers, extra: &[EndpointId]) -> Vec<EndpointId> {
    let mut ids: Vec<EndpointId> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    for id in extra {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    ids
}

/// The transaction facts cache, on disk next to the chassis's other state.
struct TxCache {
    path: PathBuf,
    facts: HashMap<String, TxFacts>,
    dirty: bool,
}

impl TxCache {
    fn load(dir: &Path) -> Self {
        let path = dir.join(PUBLICATION_TX_CACHE_FILE);
        let facts = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        TxCache { path, facts, dirty: false }
    }

    fn save(&mut self) {
        if !self.dirty {
            return;
        }
        match serde_json::to_vec(&self.facts) {
            Ok(bytes) => match std::fs::write(&self.path, bytes) {
                Ok(()) => self.dirty = false,
                Err(error) => eprintln!("publications: couldn't save {}: {error}", self.path.display()),
            },
            Err(error) => eprintln!("publications: couldn't encode the transaction cache: {error}"),
        }
    }

    /// The facts for `tx`, asking Horizon if they aren't known yet (or a
    /// not-found answer is due for another try). `None`: Horizon couldn't
    /// be reached, so the caller keeps whatever it had.
    async fn facts(&mut self, http: &reqwest::Client, horizon: &str, tx: &str) -> Option<TxFacts> {
        let now = unix_now();
        let previous_retry = match self.facts.get(tx) {
            Some(found @ TxFacts::Found { closed_at: Some(_), .. }) => return Some(found.clone()),
            Some(TxFacts::Found { .. }) => None,
            Some(not_found @ TxFacts::NotFound { checked_at, retry_after }) => {
                if now < checked_at + retry_after {
                    return Some(not_found.clone());
                }
                Some(*retry_after)
            }
            None => None,
        };
        match fetch_tx_facts(http, horizon, tx).await {
            Ok(Some(found)) => {
                self.facts.insert(tx.to_string(), found.clone());
                self.dirty = true;
                Some(found)
            }
            Ok(None) => {
                let retry_after = previous_retry
                    .map(|retry| (retry * 2).min(NOT_FOUND_MAX_RETRY))
                    .unwrap_or(NOT_FOUND_FIRST_RETRY);
                let not_found = TxFacts::NotFound { checked_at: now, retry_after };
                self.facts.insert(tx.to_string(), not_found.clone());
                self.dirty = true;
                Some(not_found)
            }
            Err(error) => {
                eprintln!("publications: couldn't check payment {tx}: {error:#}");
                None
            }
        }
    }
}

/// A publication entry that passed every check.
#[derive(Clone, Debug)]
struct ValidClaim {
    entry: PublicationEntry,
    collection: Hash,
    payment: CheckedPayment,
}

/// Every entry under `prefix` from every author: a vandal can add its own
/// entry next to the owner's, but can't replace or remove it.
async fn all_author_entries(doc: &iroh_docs::api::Doc, prefix: &str) -> Vec<iroh_docs::Entry> {
    let Ok(entries) = doc.get_many(Query::key_prefix(prefix)).await else {
        return Vec::new();
    };
    tokio::pin!(entries);
    let mut result = Vec::new();
    while let Some(entry) = entries.next().await {
        if let Ok(entry) = entry {
            if entry.content_len() > 0 {
                result.push(entry);
            }
        }
    }
    result
}

/// A ticket as a plain document ticket: entries may hold either an
/// AppTicket (what `GET .../ticket` hands out) or a DocTicket.
fn doc_ticket_text(text: &str) -> String {
    let text = text.trim();
    AppTicket::from_str(text)
        .ok()
        .map(|app| app.into_doc_ticket().to_string())
        .unwrap_or_else(|| text.to_string())
}

/// Merges `other`'s node addresses into `ticket`; a junk address just fails
/// to dial.
fn merge_ticket_nodes(ticket: &str, other: &str) -> String {
    let (Ok(mut merged), Ok(other)) = (DocTicket::from_str(ticket), DocTicket::from_str(other)) else {
        return ticket.to_string();
    };
    if merged.capability.id() != other.capability.id() || !matches!(other.capability, Capability::Read(_)) {
        return ticket.to_string();
    }
    for node in other.nodes {
        if !merged.nodes.iter().any(|known| known.id == node.id) {
            merged.nodes.push(node);
        }
    }
    merged.to_string()
}

/// Everything one build reads, so it can be tested without documents.
pub(crate) struct PublicationInputs {
    pub(crate) grandfathered: Vec<(String, AppsDirectoryEntry)>,
    pub(crate) publications: Vec<PublicationEntry>,
    pub(crate) withdrawals: Vec<WithdrawalEntry>,
}

/// Decides the Published list from verified inputs. `facts` answers what
/// Horizon said about a transaction (`None`: not known yet).
pub(crate) fn decide_published_list(
    inputs: &PublicationInputs,
    pricing: Option<&PublishPricing>,
    facts: &dyn Fn(&str) -> Option<TxFacts>,
    now: u64,
) -> DecidedList {
    // Grandfathered apps, in the publishers' order (then by key).
    let mut grandfathered = inputs.grandfathered.clone();
    grandfathered.sort_by(|(a_key, a), (b_key, b)| {
        a.order.unwrap_or(i64::MAX).cmp(&b.order.unwrap_or(i64::MAX)).then(a_key.cmp(b_key))
    });
    let mut apps: Vec<PublishedApp> = Vec::new();
    for (_, entry) in grandfathered {
        if apps.iter().any(|app| app.name == entry.name || app.namespace == entry.namespace) {
            continue;
        }
        apps.push(PublishedApp {
            name: entry.name.clone(),
            namespace: entry.namespace.clone(),
            read_ticket: doc_ticket_text(&entry.read_ticket),
            grandfathered: true,
            description: entry.description.clone(),
            collection: None,
            amount_stroops: None,
            latest_tx: None,
            latest_token: None,
            expires_at: None,
        });
    }
    let Some(pricing) = pricing else {
        return DecidedList { apps, held: Vec::new(), recorded_through: HashMap::new() };
    };

    // Valid claims, one per (namespace, tx); duplicates merge read tickets.
    let mut claims: HashMap<(String, String), ValidClaim> = HashMap::new();
    for entry in &inputs.publications {
        let Ok(namespace) = iroh_docs::NamespaceId::from_str(&entry.namespace) else { continue };
        let Ok(collection) = Hash::from_str(&entry.collection) else { continue };
        if entry.name.is_empty() || entry.name.contains('/') || !is_tx_hash(&entry.tx) {
            continue;
        }
        let message = publication_message(&entry.name, namespace, collection);
        if verify_namespace_signature(namespace, &message, &entry.proof).is_err() {
            continue;
        }
        let key = (entry.namespace.clone(), entry.tx.clone());
        if let Some(existing) = claims.get_mut(&key) {
            // Same payment: the proof binds name and collection to it, so
            // only the read ticket can differ.
            if existing.entry.name == entry.name && existing.collection == collection {
                existing.entry.read_ticket =
                    merge_ticket_nodes(&doc_ticket_text(&existing.entry.read_ticket), &doc_ticket_text(&entry.read_ticket));
            }
            continue;
        }
        let Some(tx_facts) = facts(&entry.tx) else { continue };
        let memo = publication_memo(&entry.name, namespace, collection);
        let Ok(payment) = check_payment(&tx_facts, pricing, &memo) else { continue };
        claims.insert(key, ValidClaim { entry: entry.clone(), collection, payment });
    }

    let mut recorded_through: HashMap<String, u64> = HashMap::new();
    for ((namespace, _), claim) in &claims {
        let through = recorded_through.entry(namespace.clone()).or_insert(0);
        *through = (*through).max(claim.payment.paging_token);
    }

    // Withdrawals: every payment of that app up to and including the named
    // one stops counting.
    let mut withdrawn_through: HashMap<String, u64> = HashMap::new();
    for withdrawal in &inputs.withdrawals {
        let Ok(namespace) = iroh_docs::NamespaceId::from_str(&withdrawal.namespace) else { continue };
        let message = withdrawal_message(&withdrawal.name, namespace, &withdrawal.tx);
        if verify_namespace_signature(namespace, &message, &withdrawal.proof).is_err() {
            continue;
        }
        let Some(claim) = claims.get(&(withdrawal.namespace.clone(), withdrawal.tx.clone())) else {
            continue;
        };
        let through = withdrawn_through.entry(withdrawal.namespace.clone()).or_insert(0);
        *through = (*through).max(claim.payment.paging_token);
    }
    claims.retain(|(namespace, _), claim| {
        withdrawn_through
            .get(namespace)
            .is_none_or(|through| claim.payment.paging_token > *through)
    });

    // Each payment lists its app for the period in effect at its ledger,
    // counted from when the ledger closed. An app whose payments lapse
    // past the grace period loses its claim, as if withdrawn: only the
    // payments since the lapse count, for its name too.
    let mut by_namespace: HashMap<String, Vec<&ValidClaim>> = HashMap::new();
    for claim in claims.values() {
        by_namespace.entry(claim.entry.namespace.clone()).or_default().push(claim);
    }
    let ends = |claim: &ValidClaim| -> Option<(u64, u64)> {
        pricing
            .period_at(claim.payment.ledger)
            .map(|(listed, grace)| {
                let expires = claim.payment.closed_at + listed;
                (expires, expires + grace)
            })
    };
    struct Contender<'a> {
        latest: &'a ValidClaim,
        first_for_name: u64,
        /// (listing ends, name reserved until); `None`: no limit.
        ends: Option<(u64, u64)>,
    }
    let mut contenders: Vec<Contender> = by_namespace
        .values_mut()
        .filter_map(|claims| {
            claims.sort_by_key(|claim| claim.payment.paging_token);
            let mut run: Vec<&ValidClaim> = Vec::new();
            for claim in claims.iter() {
                if let Some((_, reserved_until)) = run.last().and_then(|last| ends(last)) {
                    if claim.payment.closed_at >= reserved_until {
                        run.clear();
                    }
                }
                run.push(claim);
            }
            let latest = *run.last()?;
            let ends = ends(latest);
            if ends.is_some_and(|(_, reserved_until)| now >= reserved_until) {
                return None;
            }
            let first_for_name = run
                .iter()
                .filter(|claim| claim.entry.name == latest.entry.name)
                .map(|claim| claim.payment.paging_token)
                .min()?;
            Some(Contender { latest, first_for_name, ends })
        })
        .collect();
    contenders.sort_by_key(|contender| contender.first_for_name);
    let mut holders: Vec<&Contender> = Vec::new();
    for contender in &contenders {
        let name = &contender.latest.entry.name;
        let namespace = &contender.latest.entry.namespace;
        if apps.iter().any(|app| &app.name == name || &app.namespace == namespace)
            || holders.iter().any(|held| &held.latest.entry.name == name)
        {
            continue;
        }
        holders.push(contender);
    }
    let mut held = Vec::new();
    let mut paid: Vec<&Contender> = Vec::new();
    for contender in holders {
        match contender.ends {
            Some((expires, reserved_until)) if now >= expires => held.push(HeldName {
                name: contender.latest.entry.name.clone(),
                namespace: contender.latest.entry.namespace.clone(),
                expired_at: expires,
                held_until: reserved_until,
                latest_token: contender.latest.payment.paging_token,
            }),
            _ => paid.push(contender),
        }
    }
    paid.sort_by(|a, b| {
        b.latest
            .payment
            .amount_stroops
            .cmp(&a.latest.payment.amount_stroops)
            .then(a.latest.payment.paging_token.cmp(&b.latest.payment.paging_token))
    });
    for contender in paid {
        let claim = contender.latest;
        apps.push(PublishedApp {
            name: claim.entry.name.clone(),
            namespace: claim.entry.namespace.clone(),
            read_ticket: doc_ticket_text(&claim.entry.read_ticket),
            grandfathered: false,
            description: None,
            collection: Some(claim.collection),
            amount_stroops: Some(claim.payment.amount_stroops),
            latest_tx: Some(claim.entry.tx.clone()),
            latest_token: Some(claim.payment.paging_token),
            expires_at: contender.ends.map(|(expires, _)| expires),
        });
    }
    DecidedList { apps, held, recorded_through }
}

/// Reads and parses each entry's JSON, fetching blobs this chassis doesn't
/// have yet; parse results are kept by content hash between builds.
async fn read_json_entries<T: serde::de::DeserializeOwned + Clone>(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[EndpointId],
    entries: Vec<iroh_docs::Entry>,
    parsed: &mut HashMap<Hash, Option<T>>,
) -> Vec<(String, T)> {
    let mut result = Vec::new();
    for entry in entries {
        let hash = entry.content_hash();
        let key = String::from_utf8_lossy(entry.key()).to_string();
        if !parsed.contains_key(&hash) {
            if entry.content_len() > 64 * 1024 {
                parsed.insert(hash, None);
                continue;
            }
            if ensure_local(store, endpoint, provider_ids, hash).await.is_err() {
                continue; // try again next build
            }
            let Ok(bytes) = store.get_bytes(hash).await else { continue };
            parsed.insert(hash, serde_json::from_slice(&bytes).ok());
        }
        if let Some(Some(value)) = parsed.get(&hash) {
            result.push((key, value.clone()));
        }
    }
    result
}

struct PublicationsWatch {
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    tx_cache: TxCache,
    http: reqwest::Client,
    parsed_publications: HashMap<Hash, Option<PublicationEntry>>,
    parsed_withdrawals: HashMap<Hash, Option<WithdrawalEntry>>,
    parsed_grandfathered: HashMap<Hash, Option<AppsDirectoryEntry>>,
    /// Namespaces this watch put on the landing page.
    listed: HashSet<String>,
    publications_doc: Option<iroh_docs::api::Doc>,
}

/// Follows the root and, once it names one, the publications document,
/// rebuilding the Published list whenever either changes (and every
/// minute, since a missed live event has happened before; see
/// `run_apps_directory_watch_once`).
pub(crate) async fn supervise_publications(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    gossip: Gossip,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    root_namespace: iroh_docs::NamespaceId,
    data_dir: PathBuf,
) {
    let http = match reqwest::Client::builder().timeout(Duration::from_secs(20)).build() {
        Ok(http) => http,
        Err(error) => {
            eprintln!("publications: couldn't build an HTTP client: {error}");
            return;
        }
    };
    let mut watch = PublicationsWatch {
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        topics_watch,
        root_namespace,
        tx_cache: TxCache::load(&data_dir),
        http,
        parsed_publications: HashMap::new(),
        parsed_withdrawals: HashMap::new(),
        parsed_grandfathered: HashMap::new(),
        listed: HashSet::new(),
        publications_doc: None,
    };
    let mut delay = Duration::from_secs(1);
    loop {
        match watch.run_once().await {
            Ok(()) => eprintln!("publications watch ended unexpectedly"),
            Err(error) => eprintln!("publications watch stopped: {error:#}"),
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

impl PublicationsWatch {
    async fn run_once(&mut self) -> Result<()> {
        let root_doc = self
            .docs
            .open(self.root_namespace)
            .await?
            .context("root document is not local")?;
        let mut root_events = root_doc.subscribe().await.context("subscribing to the root")?;
        let mut publication_events = None;
        let mut rebuild = tokio::time::interval(PUBLICATIONS_REBUILD_INTERVAL);
        let mut empty_neighbor_ticks = 0u32;
        loop {
            if publication_events.is_none() {
                if let Some(doc) = self.join_publications(&root_doc).await {
                    publication_events = Some(doc.subscribe().await.context("subscribing to publications")?);
                    self.publications_doc = Some(doc);
                }
            }
            self.rebuild(&root_doc).await;
            // Wait for a change (or the timer), then let a burst of changes
            // settle before rebuilding.
            let (changed, timer) = async {
                match publication_events.as_mut() {
                    Some(events) => {
                        tokio::select! {
                            event = root_events.next() => (event.is_some(), false),
                            event = events.next() => (event.is_some(), false),
                            _ = rebuild.tick() => (true, true),
                        }
                    }
                    None => {
                        tokio::select! {
                            event = root_events.next() => (event.is_some(), false),
                            _ = rebuild.tick() => (true, true),
                        }
                    }
                }
            }
            .await;
            if !changed {
                anyhow::bail!("document event stream ended");
            }
            if timer && self.publications_lost_its_neighbors(&mut empty_neighbor_ticks).await {
                // Joined once and never reconnected otherwise: a chassis that
                // lost every gossip neighbor here (a sleep, a network blip,
                // an iOS suspend) kept a stale Published list until restart.
                if let Some(doc) = self.publications_doc.take() {
                    if let Err(error) = doc.leave().await {
                        eprintln!("publications: leaving the publications document to rejoin failed: {error:#}");
                    }
                }
                publication_events = None;
                empty_neighbor_ticks = 0;
                continue;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Counts consecutive timer ticks on which the publications document has
    /// no gossip neighbors while presence knows other chassis; true on the
    /// second, when it's time to rejoin. Not while the lid is closed.
    async fn publications_lost_its_neighbors(&self, empty_neighbor_ticks: &mut u32) -> bool {
        let Some(doc) = &self.publications_doc else { return false };
        if is_sleep_paused() || presence_candidate_ids(&self.presence_peers, &[]).is_empty() {
            *empty_neighbor_ticks = 0;
            return false;
        }
        match current_gossip_neighbors(&self.gossip, doc.id()).await {
            Ok(neighbors) if neighbors.is_empty() => {
                *empty_neighbor_ticks += 1;
                eprintln!(
                    "publications: zero gossip neighbors for {} ({empty_neighbor_ticks} consecutive tick(s))",
                    doc.id()
                );
                if *empty_neighbor_ticks >= 2 {
                    println!("publications: rejoining {} after {empty_neighbor_ticks} ticks with no neighbors", doc.id());
                    return true;
                }
            }
            Ok(_) => *empty_neighbor_ticks = 0,
            Err(error) => eprintln!("publications: neighbor check failed: {error:#}"),
        }
        false
    }

    /// Joins the publications document the root names (with the write
    /// ticket stored there, so this chassis can publish).
    async fn join_publications(&self, root_doc: &iroh_docs::api::Doc) -> Option<iroh_docs::api::Doc> {
        let ids = presence_candidate_ids(&self.presence_peers, &[]);
        let bytes = root_entry_bytes(&self.store, &self.endpoint, &ids, root_doc, PUBLICATIONS_TICKET_KEY).await?;
        let text = std::str::from_utf8(&bytes).ok()?.trim().to_string();
        let text = AppTicket::from_str(&text)
            .ok()
            .map(|app| app.into_doc_ticket().to_string())
            .unwrap_or(text);
        let ticket = DocTicket::from_str(&text).ok()?;
        let mut addrs = ticket.nodes.clone();
        for id in ids {
            if !addrs.iter().any(|addr| addr.id == id) {
                addrs.push(EndpointAddr::new(id));
            }
        }
        let doc = match self.docs.import(ticket).await {
            Ok(doc) => doc,
            Err(error) => {
                eprintln!("publications: couldn't join the publications document: {error:#}");
                return None;
            }
        };
        if let Err(error) = doc
            .start_sync(refreshed_sync_peers(&self.endpoint, &addrs, Some(&self.presence_peers)).await)
            .await
        {
            eprintln!("publications: couldn't start syncing the publications document: {error:#}");
        }
        println!("publications: following {}", doc.id());
        Some(doc)
    }

    async fn rebuild(&mut self, root_doc: &iroh_docs::api::Doc) {
        let Some(publications_doc) = self.publications_doc.clone() else {
            // An old root: the apps/ registry is the Published list.
            set_published_list(None);
            return;
        };
        let ids = presence_candidate_ids(&self.presence_peers, &[]);
        let pricing = root_entry_bytes(&self.store, &self.endpoint, &ids, root_doc, PRICING_PUBLISH_KEY)
            .await
            .and_then(|bytes| match serde_json::from_slice::<PublishPricing>(&bytes) {
                Ok(pricing) => Some(pricing),
                Err(error) => {
                    eprintln!("publications: {PRICING_PUBLISH_KEY} doesn't parse: {error}");
                    None
                }
            });
        let grandfathered_entries = {
            let Ok(entries) = root_doc
                .get_many(Query::single_latest_per_key().key_prefix(GRANDFATHERED_PREFIX))
                .await
            else {
                return;
            };
            tokio::pin!(entries);
            let mut result = Vec::new();
            while let Some(Ok(entry)) = entries.next().await {
                if entry.content_len() > 0 {
                    result.push(entry);
                }
            }
            result
        };
        let grandfathered: Vec<(String, AppsDirectoryEntry)> = read_json_entries(
            &self.store,
            &self.endpoint,
            &ids,
            grandfathered_entries,
            &mut self.parsed_grandfathered,
        )
        .await
        .into_iter()
        .filter(|(key, entry)| key.strip_prefix(GRANDFATHERED_PREFIX) == Some(entry.name.as_str()))
        .collect();
        let publications: Vec<PublicationEntry> = read_json_entries(
            &self.store,
            &self.endpoint,
            &ids,
            all_author_entries(&publications_doc, PUBLICATION_PREFIX).await,
            &mut self.parsed_publications,
        )
        .await
        .into_iter()
        .filter(|(key, entry)| *key == format!("{PUBLICATION_PREFIX}{}/{}", entry.namespace, entry.tx))
        .map(|(_, entry)| entry)
        .collect();
        let withdrawals: Vec<WithdrawalEntry> = read_json_entries(
            &self.store,
            &self.endpoint,
            &ids,
            all_author_entries(&publications_doc, WITHDRAWN_PREFIX).await,
            &mut self.parsed_withdrawals,
        )
        .await
        .into_iter()
        .filter(|(key, entry)| *key == format!("{WITHDRAWN_PREFIX}{}", entry.namespace))
        .map(|(_, entry)| entry)
        .collect();

        // Ask Horizon about payments it hasn't been asked about, only for
        // entries whose proof holds (spam with a bad proof costs nothing).
        if let Some(pricing) = &pricing {
            match pricing.horizon() {
                Ok(horizon) => {
                    for entry in &publications {
                        let (Ok(namespace), Ok(collection)) = (
                            iroh_docs::NamespaceId::from_str(&entry.namespace),
                            Hash::from_str(&entry.collection),
                        ) else {
                            continue;
                        };
                        if !is_tx_hash(&entry.tx)
                            || verify_namespace_signature(
                                namespace,
                                &publication_message(&entry.name, namespace, collection),
                                &entry.proof,
                            )
                            .is_err()
                        {
                            continue;
                        }
                        self.tx_cache.facts(&self.http, &horizon, &entry.tx).await;
                    }
                    self.tx_cache.save();
                }
                Err(error) => eprintln!("publications: {error:#}"),
            }
        }

        let inputs = PublicationInputs { grandfathered, publications, withdrawals };
        let cache = &self.tx_cache.facts;
        let DecidedList { apps, held, recorded_through } =
            decide_published_list(&inputs, pricing.as_ref(), &|tx| cache.get(tx).cloned(), unix_now());
        self.register(&apps);
        set_published_list(Some(Arc::new(PublishedList {
            apps,
            held,
            pricing,
            publications: publications_doc.id(),
            recorded_through,
        })));
    }

    /// Puts each listed app on this chassis's landing page and takes off
    /// any that dropped out, the way `handle_apps_directory_entry` does for
    /// the old `apps/` registry.
    fn register(&mut self, apps: &[PublishedApp]) {
        let now_listed: HashSet<String> = apps.iter().map(|app| app.namespace.clone()).collect();
        for app in apps {
            let mut changed = false;
            update_provider(&self.provider, |p| {
                let existing = p.doc_namespace.get(&app.namespace);
                let existing_write = existing.and_then(|doc| doc.write_ticket.clone());
                let same = existing.is_some_and(|doc| doc.name == app.name && doc.listed);
                if !same {
                    changed = true;
                    p.doc_namespace.insert(
                        app.namespace.clone(),
                        ProviderDocumentInfo {
                            name: app.name.clone(),
                            read_ticket: existing
                                .map(|doc| doc.read_ticket.clone())
                                .filter(|_| existing_write.is_some())
                                .unwrap_or_else(|| app.read_ticket.clone()),
                            write_ticket: existing_write,
                            listed: true,
                        },
                    );
                }
            });
            if self.listed.insert(app.namespace.clone()) {
                println!("publications: listed {} ({})", app.name, app.namespace);
                tokio::spawn(check_topics_watch_marker(
                    self.store.clone(),
                    self.endpoint.clone(),
                    self.docs.clone(),
                    self.presence_peers.clone(),
                    self.provider.clone(),
                    self.topics_watch.clone(),
                    app.namespace.clone(),
                    app.read_ticket.clone(),
                ));
            } else if changed {
                println!("publications: {} is now listed as {}", app.namespace, app.name);
            }
        }
        let dropped: Vec<String> = self.listed.difference(&now_listed).cloned().collect();
        for namespace in dropped {
            self.listed.remove(&namespace);
            let is_origin = provider_snapshot(&self.provider)
                .doc_namespace
                .get(&namespace)
                .is_some_and(|doc| doc.write_ticket.is_some());
            if !is_origin {
                update_provider(&self.provider, |p| {
                    p.doc_namespace.remove(&namespace);
                });
            }
            println!(
                "publications: {namespace} is no longer published{}",
                if is_origin { " (kept under Imported: write access held)" } else { "" }
            );
        }
    }
}

/// The collection to serve for `namespace`: a paid app's latest paid
/// version, unless this chassis can write the app (its owner sees its own
/// unpaid changes).
pub(crate) fn served_collection_override(provider: &ProviderInfo, namespace: &str) -> Option<Hash> {
    let list = published_list()?;
    let app = list.by_namespace(namespace)?;
    let collection = app.collection?;
    let owner = provider
        .doc_namespace
        .get(namespace)
        .is_some_and(|doc| doc.write_ticket.is_some());
    (!owner).then_some(collection)
}

/// `resolve_app_hash`, but a paid app's latest paid version for anyone but
/// its owner.
pub(crate) async fn resolve_served_app_hash(
    docs: &Docs,
    provider: &SharedProviderInfo,
    namespace: &str,
) -> Result<Hash> {
    let paid = {
        let info = provider.read().expect("provider lock poisoned");
        served_collection_override(&info, namespace)
    };
    match paid {
        Some(hash) => Ok(hash),
        None => resolve_app_hash(docs, namespace).await,
    }
}

/// Every paid collection in the Published list, for blob garbage
/// collection to keep.
pub(crate) fn paid_collections() -> Vec<Hash> {
    published_list()
        .map(|list| list.apps.iter().filter_map(|app| app.collection).collect())
        .unwrap_or_default()
}

/// An app's own description (`app.description` in its document), read
/// locally.
pub(crate) async fn app_description(store: &FsStore, docs: &Docs, namespace: &str) -> Option<String> {
    let namespace = iroh_docs::NamespaceId::from_str(namespace).ok()?;
    let doc = docs.open(namespace).await.ok()??;
    let entry = latest_doc_entry(&doc, APP_DESCRIPTION_KEY).await.ok()?;
    if entry.content_len() == 0 || entry.content_len() > 4096 {
        return None;
    }
    let bytes = store.get_bytes(entry.content_hash()).await.ok()?;
    String::from_utf8(bytes.to_vec()).ok().filter(|text| !text.trim().is_empty())
}

pub(crate) const APP_DESCRIPTION_KEY: &str = "app.description";

/// `POST /apps` on a chassis whose root names a publications document.
#[derive(Deserialize)]
pub(crate) struct PaidPublishRequest {
    pub(crate) namespace: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    /// USD; at least the current minimum, which is the default.
    #[serde(default)]
    pub(crate) amount: Option<f64>,
    /// Only save the description (free); never pays.
    #[serde(default)]
    pub(crate) description_only: bool,
    /// Pay again for the version already paid for, to extend its listing.
    #[serde(default)]
    pub(crate) renew: bool,
    /// The wallet pay request an earlier call returned, to check on.
    #[serde(default)]
    pub(crate) request_id: Option<String>,
}

/// Publishes by payment: the first call asks the wallet to pay (the
/// owner approves in the wallet's window) and returns the request; calls
/// with that `request_id` report progress and, once paid, record the
/// publication. A payment already on the ledger for this exact app, name
/// and version (the chassis stopped before recording it) is recorded
/// without paying again.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_paid_publish(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    local: Option<&LocalRequest>,
    body: &[u8],
) -> Result<Vec<u8>> {
    let request: PaidPublishRequest = serde_json::from_slice(body).bad_request("parsing publish-app request")?;
    let namespace =
        iroh_docs::NamespaceId::from_str(&request.namespace).bad_request("parsing app namespace")?;
    let snapshot = provider_snapshot(provider);
    let app_info = snapshot
        .doc_namespace
        .get(&namespace.to_string())
        .ok_or_else(|| refused("namespace is not known locally on this chassis; create or import it via /doc first"))?;
    let write_ticket_text = app_info
        .write_ticket
        .as_ref()
        .ok_or_else(|| refused("this chassis does not hold write access to that namespace"))?;
    let Capability::Write(secret) = DocTicket::from_str(write_ticket_text)
        .context("parsing stored write ticket")?
        .capability
    else {
        anyhow::bail!("stored ticket for {namespace} is not a write ticket");
    };
    let name = request.name.clone().unwrap_or_else(|| app_info.name.clone());
    if name.is_empty() || name.contains('/') {
        return Err(refused("app name must be non-empty and must not contain '/'"));
    }
    let app_doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let author = docs.author_default().await.context("getting default author")?;
    // Saved once, on the first call (later calls only check on payment).
    if let Some(description) = request.description.as_ref().filter(|_| request.request_id.is_none()) {
        app_doc
            .set_bytes(author, APP_DESCRIPTION_KEY, description.trim().as_bytes().to_vec())
            .await
            .context("saving the app's description")?;
    }
    if request.description_only {
        return reply(serde_json::json!({ "status": "saved", "name": name }));
    }

    let list = published_list().context("the Published list isn't built yet; try again in a minute")?;
    let pricing = list
        .pricing
        .clone()
        .ok_or_else(|| refused("the root has no readable pricing/publish, so nothing can be published yet"))?;
    let collection = get_doc_entry_hash(&app_doc, "app.collection")
        .await
        .map_err(|error| refused(format!("the app has no app.collection to publish: {error:#}")))?;
    if let Some(holder) = list.by_name(&name) {
        if holder.namespace != namespace.to_string() {
            return Err(refused(format!("the name {name:?} is held by another app; withdraw-and-republish only frees it for its holder")));
        }
        if holder.grandfathered {
            return reply(serde_json::json!({
                "status": "published",
                "name": name,
                "charged": false,
                "note": format!("{name} is listed by the root's publishers, so it needs no payment. Nothing was charged."),
            }));
        }
        if holder.collection == Some(collection) && !request.renew {
            return reply(serde_json::json!({
                "status": "published",
                "name": name,
                "tx": holder.latest_tx,
                "charged": false,
                "note": format!("This version of {name} is already paid for. Nothing was charged."),
            }));
        }
    }
    if let Some(held) = list.held_name(&name) {
        if held.namespace != namespace.to_string() {
            return Err(refused(format!(
                "the name {name:?} is reserved for the app that held it until {}, so its owner can renew",
                format_unix_date(held.held_until)
            )));
        }
    }
    let memo = publication_memo(&name, namespace, collection);
    let horizon = pricing.horizon()?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .context("building HTTP client")?;

    // A payment for exactly this already on the ledger?
    let paid_tx = match &request.request_id {
        Some(id) => {
            let state = wallet_requests()
                .get(id)
                .map(|request| request.state.clone())
                .ok_or_else(|| refused("no such pay request (they expire after 15 minutes)"))?;
            match state {
                WalletRequestState::Pending | WalletRequestState::Processing => {
                    return reply(serde_json::json!({ "status": "waiting", "request_id": id }));
                }
                WalletRequestState::Rejected => return Err(refused("the payment was declined in the wallet")),
                WalletRequestState::Failed { error } => return Err(refused(format!("the payment failed: {error}"))),
                WalletRequestState::Paid { receipt } => Some(
                    receipt["tx_hash"]
                        .as_str()
                        .context("the wallet's receipt has no transaction hash")?
                        .to_string(),
                ),
            }
        }
        None => {
            let newer_than = list.latest_token_for(&namespace.to_string());
            find_publication_payment(&http, &horizon, &pricing, &memo, newer_than).await?
        }
    };

    let Some(tx) = paid_tx else {
        // Pay.
        let network = pricing.network_config()?;
        if network.key != stellar().key {
            return Err(refused(format!(
                "publishing here is paid on {}, but this chassis's wallet is on {}",
                network.label,
                stellar().label
            )));
        }
        if pricing.asset_issuer != stellar().usdc_issuer {
            anyhow::bail!("pricing/publish names a USDC issuer the chassis wallet doesn't pay with");
        }
        wallet::decode_stellar_account_id(&pricing.destination)
            .context("pricing/publish's destination is not a valid Stellar account")?;
        if wallet_config().is_none() {
            return Err(refused("publishing is paid from the chassis wallet, and this chassis has no wallet"));
        }
        let minimum = pricing.current_minimum().context("pricing/publish has no prices")?;
        let amount = request.amount.unwrap_or(minimum);
        if !amount.is_finite() || wallet::to_stroops(amount)? < wallet::to_stroops(minimum)? {
            return Err(refused(format!("the fee is at least {minimum} USDC")));
        }
        let id = hex::encode(&wallet::generate_entropy()?[..16]);
        wallet_requests().insert(
            id.clone(),
            WalletPayRequest {
                namespace: namespace.to_string(),
                app_name: format!("Publish {name}"),
                app_origin: "this chassis's apps page".to_string(),
                item_id: "publish".to_string(),
                description: Some(format!("Publish {name} to the network's Published apps.")),
                amount_usd: amount,
                destination: pricing.destination.clone(),
                created: Instant::now(),
                state: WalletRequestState::Pending,
                create_app: false,
                create_app_session: None,
                memo_hash: Some(memo),
                chassis_page: true,
            },
        );
        let mut answer = serde_json::json!({ "status": "approve", "request_id": id, "amount": amount });
        // Where the owner approves it: the wallet's own origin on this port.
        if let Some(local) = local {
            answer["approve_url"] = format!("{}/approve/{id}", wallet_origin_url(&local.port)).into();
        }
        return reply(answer);
    };

    // Check the payment ourselves before recording it.
    let facts = fetch_tx_facts(&http, &horizon, &tx)
        .await?
        .context("Horizon doesn't know the payment yet; try again shortly")?;
    check_payment(&facts, &pricing, &memo)
        .map_err(|error| refused(format!("the payment doesn't publish this app: {error:#}")))?;
    let proof = secret.sign(&publication_message(&name, namespace, collection));
    let read_ticket = app_doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing app read ticket")?
        .to_string();
    let entry = PublicationEntry {
        name: name.clone(),
        namespace: namespace.to_string(),
        collection: collection.to_string(),
        read_ticket,
        proof: hex::encode(proof.to_bytes()),
        tx: tx.clone(),
    };
    let publications_doc = docs
        .open(list.publications)
        .await?
        .context("the publications document is not local")?;
    publications_doc
        .set_bytes(
            author,
            format!("{PUBLICATION_PREFIX}{namespace}/{tx}"),
            serde_json::to_vec(&entry).context("encoding publication entry")?,
        )
        .await
        .context("recording the publication")?;
    println!("published {name} ({namespace}) with payment {tx}");
    if let Err(error) =
        request_chat_topic_registration(store, endpoint, docs, gossip, presence_peers, provider, namespace, &name).await
    {
        eprintln!("publish {name:?}: could not request a chat topic: {error:?}");
    }
    reply(serde_json::json!({ "status": "published", "name": name, "tx": tx }))
}

/// `YYYY-MM-DD` (UTC) for a Unix time.
pub(crate) fn format_unix_date(unix: u64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm).
    let days = (unix / DAY_SECS) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 { month_part + 3 } else { month_part - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn reply(value: serde_json::Value) -> Result<Vec<u8>> {
    serde_json::to_vec(&value).context("encoding publish-app response")
}

/// A successful payment to the publication destination carrying `memo`,
/// from anyone, among the destination's recent payments.
async fn find_publication_payment(
    http: &reqwest::Client,
    horizon: &str,
    pricing: &PublishPricing,
    memo: &[u8; 32],
    newer_than: Option<u64>,
) -> Result<Option<String>> {
    let url = format!(
        "{horizon}/accounts/{}/payments?order=desc&limit=200&join=transactions",
        pricing.destination
    );
    let response = http.get(&url).send().await.context("asking Horizon for recent publication payments")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let payments: serde_json::Value = response
        .error_for_status()
        .context("Horizon payments request failed")?
        .json()
        .await
        .context("parsing Horizon payments")?;
    let memo_base64 = base64::engine::general_purpose::STANDARD.encode(memo);
    Ok(payments["_embedded"]["records"].as_array().and_then(|records| {
        records.iter().find_map(|record| {
            let transaction = &record["transaction"];
            (transaction["memo_type"].as_str() == Some("hash")
                && transaction["memo"].as_str() == Some(memo_base64.as_str())
                && transaction["successful"].as_bool() == Some(true)
                && newer_than.is_none_or(|token| {
                    transaction["paging_token"]
                        .as_str()
                        .and_then(|text| text.parse::<u64>().ok())
                        .is_some_and(|found| found > token)
                }))
            .then(|| record["transaction_hash"].as_str().map(str::to_string))
            .flatten()
        })
    }))
}

/// Unpublishes by payment record: writes `withdrawn/<namespace>`, signed,
/// naming the app's latest payment. True if the app was published here.
pub(crate) async fn handle_paid_withdraw(
    docs: &Docs,
    provider: &SharedProviderInfo,
    name: &str,
) -> Result<bool> {
    let list = published_list().context("the Published list isn't built yet; try again in a minute")?;
    let Some(app) = list.by_name(name) else {
        return Ok(false);
    };
    if app.grandfathered {
        return Err(refused(format!("{name} is listed by the root's publishers; only they can remove it")));
    }
    let tx = app.latest_tx.clone().context("published app has no payment")?;
    let namespace = iroh_docs::NamespaceId::from_str(&app.namespace).context("parsing app namespace")?;
    let snapshot = provider_snapshot(provider);
    let write_ticket_text = snapshot
        .doc_namespace
        .get(&app.namespace)
        .and_then(|doc| doc.write_ticket.clone())
        .ok_or_else(|| refused("this chassis does not hold write access to that app"))?;
    let Capability::Write(secret) = DocTicket::from_str(&write_ticket_text)
        .context("parsing stored write ticket")?
        .capability
    else {
        anyhow::bail!("stored ticket for {namespace} is not a write ticket");
    };
    let withdrawal = WithdrawalEntry {
        name: name.to_string(),
        namespace: app.namespace.clone(),
        tx: tx.clone(),
        proof: hex::encode(secret.sign(&withdrawal_message(name, namespace, &tx)).to_bytes()),
    };
    let publications_doc = docs
        .open(list.publications)
        .await?
        .context("the publications document is not local")?;
    let author = docs.author_default().await.context("getting default author")?;
    publications_doc
        .set_bytes(
            author,
            format!("{WITHDRAWN_PREFIX}{namespace}"),
            serde_json::to_vec(&withdrawal).context("encoding withdrawal")?,
        )
        .await
        .context("recording the withdrawal")?;
    println!("withdrew {name} ({namespace}) through payment {tx}");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pricing() -> PublishPricing {
        PublishPricing {
            network: "testnet".into(),
            asset_issuer: "ISSUER".into(),
            destination: "DEST".into(),
            prices: vec![
                PublishPrice { amount: 0.02, from_ledger: 0, days: None, grace_days: None },
                PublishPrice { amount: 0.05, from_ledger: 1000, days: None, grace_days: None },
            ],
        }
    }

    struct App {
        secret: iroh_docs::NamespaceSecret,
    }

    impl App {
        fn new(seed: u8) -> Self {
            App { secret: iroh_docs::NamespaceSecret::from_bytes(&[seed; 32]) }
        }
        fn namespace(&self) -> iroh_docs::NamespaceId {
            self.secret.id()
        }
        fn claim(&self, name: &str, collection: Hash, tx: &str) -> PublicationEntry {
            PublicationEntry {
                name: name.into(),
                namespace: self.namespace().to_string(),
                collection: collection.to_string(),
                read_ticket: String::new(),
                proof: hex::encode(
                    self.secret.sign(&publication_message(name, self.namespace(), collection)).to_bytes(),
                ),
                tx: tx.into(),
            }
        }
        fn withdraw(&self, name: &str, tx: &str) -> WithdrawalEntry {
            WithdrawalEntry {
                name: name.into(),
                namespace: self.namespace().to_string(),
                tx: tx.into(),
                proof: hex::encode(self.secret.sign(&withdrawal_message(name, self.namespace(), tx)).to_bytes()),
            }
        }
        fn paid(&self, name: &str, collection: Hash, ledger: u64, token: u64, usd: &str) -> TxFacts {
            TxFacts::Found {
                successful: true,
                memo_hash: Some(hex::encode(publication_memo(name, self.namespace(), collection))),
                ledger,
                paging_token: token,
                payments: vec![PaidOperation {
                    to: "DEST".into(),
                    asset_code: "USDC".into(),
                    asset_issuer: "ISSUER".into(),
                    amount_stroops: stroops_from_text(usd).unwrap(),
                }],
                closed_at: Some(token * 1000),
            }
        }
    }

    fn tx(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn decide(
        publications: Vec<PublicationEntry>,
        withdrawals: Vec<WithdrawalEntry>,
        facts: HashMap<String, TxFacts>,
    ) -> Vec<PublishedApp> {
        let inputs = PublicationInputs { grandfathered: Vec::new(), publications, withdrawals };
        decide_published_list(&inputs, Some(&pricing()), &|tx| facts.get(tx).cloned(), 0).apps
    }

    /// 30 listed days and 7 days' grace; a payment's `token` closes at
    /// `token * 1000` seconds (see `App::paid`).
    fn timed(
        publications: Vec<PublicationEntry>,
        facts: &HashMap<String, TxFacts>,
        now: u64,
    ) -> DecidedList {
        let mut pricing = pricing();
        for price in &mut pricing.prices {
            price.days = Some(30);
            price.grace_days = Some(7);
        }
        let inputs = PublicationInputs { grandfathered: Vec::new(), publications, withdrawals: Vec::new() };
        decide_published_list(&inputs, Some(&pricing), &|tx| facts.get(tx).cloned(), now)
    }

    #[test]
    fn listing_ends_after_its_period_and_the_name_is_held_through_grace() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, b1) = (Hash::new(b"a1"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("shared", a1, 10, 100, "0.02")); // closes at 100_000
        let expires = 100_000 + 30 * DAY_SECS;
        let reserved_until = expires + 7 * DAY_SECS;
        // b pays for the name while a still holds it.
        facts.insert(tx(2), b.paid("shared", b1, 11, expires / 1000 + 10, "1"));
        let claims = vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2))];

        let listed = timed(claims.clone(), &facts, expires - 1);
        assert_eq!(listed.apps.len(), 1);
        assert_eq!(listed.apps[0].namespace, a.namespace().to_string());
        assert_eq!(listed.apps[0].expires_at, Some(expires));

        // Grace: a is off the list, but the name is still a's.
        let grace = timed(claims.clone(), &facts, expires + 1);
        assert!(grace.apps.is_empty(), "b doesn't get the name during a's grace period");
        assert_eq!(grace.held.len(), 1);
        assert_eq!(grace.held[0].namespace, a.namespace().to_string());
        assert_eq!(grace.held[0].held_until, reserved_until);

        // After grace, the name is free and b's payment counts.
        let after = timed(claims, &facts, reserved_until + 1);
        assert_eq!(after.apps.len(), 1);
        assert_eq!(after.apps[0].namespace, b.namespace().to_string());
    }

    #[test]
    fn renewing_extends_the_listing_and_keeps_the_name() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, b1) = (Hash::new(b"a1"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("shared", a1, 10, 100, "0.02"));
        let expires = 100_000 + 30 * DAY_SECS;
        // A renewal during grace: same version, a new payment.
        let renewal_token = (expires + DAY_SECS) / 1000;
        facts.insert(tx(3), a.paid("shared", a1, 12, renewal_token, "0.02"));
        facts.insert(tx(2), b.paid("shared", b1, 11, expires / 1000 + 10, "1"));
        let claims = vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2)), a.claim("shared", a1, &tx(3))];
        let decided = timed(claims, &facts, expires + 2 * DAY_SECS);
        assert_eq!(decided.apps.len(), 1);
        assert_eq!(decided.apps[0].namespace, a.namespace().to_string());
        assert_eq!(decided.apps[0].expires_at, Some(renewal_token * 1000 + 30 * DAY_SECS));
    }

    #[test]
    fn a_lapse_past_grace_loses_the_name() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, b1) = (Hash::new(b"a1"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("shared", a1, 10, 100, "0.02"));
        let reserved_until = 100_000 + 37 * DAY_SECS;
        // b pays after a's grace; a pays again later still.
        facts.insert(tx(2), b.paid("shared", b1, 11, reserved_until / 1000 + 10, "0.02"));
        facts.insert(tx(3), a.paid("shared", a1, 12, reserved_until / 1000 + 20, "5"));
        let claims = vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2)), a.claim("shared", a1, &tx(3))];
        let decided = timed(claims, &facts, reserved_until + 100_000);
        assert_eq!(decided.apps.len(), 1);
        assert_eq!(decided.apps[0].namespace, b.namespace().to_string(), "a's old first payment no longer counts");
    }

    #[test]
    fn dates_format() {
        assert_eq!(format_unix_date(0), "1970-01-01");
        assert_eq!(format_unix_date(1_796_515_200), "2026-12-06");
    }

    #[test]
    fn minimum_follows_ledger() {
        let pricing = pricing();
        assert_eq!(pricing.minimum_at(5), Some(0.02));
        assert_eq!(pricing.minimum_at(1000), Some(0.05));
        assert_eq!(pricing.current_minimum(), Some(0.05));
    }

    #[test]
    fn stroops_parse_exactly() {
        assert_eq!(stroops_from_text("0.0200000"), Some(200_000));
        assert_eq!(stroops_from_text("12"), Some(120_000_000));
        assert_eq!(stroops_from_text("1.12345678"), None);
    }

    #[test]
    fn paid_claims_list_and_forgeries_dont() {
        let a = App::new(1);
        let b = App::new(2);
        let c1 = Hash::new(b"a1");
        let c2 = Hash::new(b"b1");
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("alpha", c1, 10, 100, "0.02"));
        // b's payment is too small for its ledger's minimum.
        facts.insert(tx(2), b.paid("beta", c2, 2000, 200, "0.02"));
        // A forged entry: a's payment reused for b's app.
        let forged = b.claim("alpha", c2, &tx(1));
        let apps = decide(vec![a.claim("alpha", c1, &tx(1)), b.claim("beta", c2, &tx(2)), forged], vec![], facts);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "alpha");
        assert_eq!(apps[0].namespace, a.namespace().to_string());
        assert_eq!(apps[0].collection, Some(c1));
    }

    #[test]
    fn first_payment_holds_the_name_and_updates_keep_it() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, a2, b1) = (Hash::new(b"a1"), Hash::new(b"a2"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("shared", a1, 10, 100, "0.02"));
        facts.insert(tx(2), b.paid("shared", b1, 11, 200, "5"));
        facts.insert(tx(3), a.paid("shared", a2, 12, 300, "0.02"));
        let apps = decide(
            vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2)), a.claim("shared", a2, &tx(3))],
            vec![],
            facts,
        );
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].namespace, a.namespace().to_string());
        assert_eq!(apps[0].collection, Some(a2), "the latest payment's version is served");
    }

    #[test]
    fn a_withdrawn_payment_is_not_found_again_for_a_republish() {
        let a = App::new(1);
        let a1 = Hash::new(b"a1");
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("menu", a1, 10, 100, "0.02"));
        let inputs = PublicationInputs {
            grandfathered: Vec::new(),
            publications: vec![a.claim("menu", a1, &tx(1))],
            withdrawals: vec![a.withdraw("menu", &tx(1))],
        };
        let decided = decide_published_list(&inputs, Some(&pricing()), &|tx| facts.get(tx).cloned(), 0);
        assert!(decided.apps.is_empty());
        let list = PublishedList {
            apps: decided.apps,
            held: decided.held,
            pricing: None,
            publications: a.namespace(),
            recorded_through: decided.recorded_through,
        };
        // Republishing must look for a payment newer than the withdrawn one.
        assert_eq!(list.latest_token_for(&a.namespace().to_string()), Some(100));
    }

    #[test]
    fn withdrawal_frees_the_name() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, b1) = (Hash::new(b"a1"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("shared", a1, 10, 100, "0.02"));
        facts.insert(tx(2), b.paid("shared", b1, 11, 200, "0.02"));
        let apps = decide(
            vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2))],
            vec![a.withdraw("shared", &tx(1))],
            facts.clone(),
        );
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].namespace, b.namespace().to_string());
        // A withdrawal signed by someone else doesn't count.
        let mut forged = a.withdraw("shared", &tx(1));
        forged.proof = b.withdraw("shared", &tx(1)).proof;
        let apps = decide(
            vec![a.claim("shared", a1, &tx(1)), b.claim("shared", b1, &tx(2))],
            vec![forged],
            facts,
        );
        assert_eq!(apps[0].namespace, a.namespace().to_string());
    }

    #[test]
    fn order_is_by_latest_amount() {
        let a = App::new(1);
        let b = App::new(2);
        let (a1, a2, b1) = (Hash::new(b"a1"), Hash::new(b"a2"), Hash::new(b"b1"));
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("alpha", a1, 10, 100, "3"));
        facts.insert(tx(2), b.paid("beta", b1, 11, 200, "1"));
        let claims = vec![a.claim("alpha", a1, &tx(1)), b.claim("beta", b1, &tx(2))];
        let apps = decide(claims.clone(), vec![], facts.clone());
        assert_eq!(apps.iter().map(|app| app.name.as_str()).collect::<Vec<_>>(), ["alpha", "beta"]);
        // An update paid at the minimum moves alpha down.
        facts.insert(tx(3), a.paid("alpha", a2, 12, 300, "0.02"));
        let mut claims = claims;
        claims.push(a.claim("alpha", a2, &tx(3)));
        let apps = decide(claims, vec![], facts);
        assert_eq!(apps.iter().map(|app| app.name.as_str()).collect::<Vec<_>>(), ["beta", "alpha"]);
    }

    #[test]
    fn grandfathered_names_are_reserved_and_first() {
        let a = App::new(1);
        let g = App::new(3);
        let a1 = Hash::new(b"a1");
        let mut facts = HashMap::new();
        facts.insert(tx(1), a.paid("nobody.news", a1, 10, 100, "9"));
        let grandfathered = AppsDirectoryEntry {
            name: "nobody.news".into(),
            namespace: g.namespace().to_string(),
            read_ticket: String::new(),
            proof: String::new(),
            description: None,
            order: Some(1),
        };
        let inputs = PublicationInputs {
            grandfathered: vec![("grandfathered/nobody.news".into(), grandfathered)],
            publications: vec![a.claim("nobody.news", a1, &tx(1))],
            withdrawals: vec![],
        };
        let apps = decide_published_list(&inputs, Some(&pricing()), &|t| facts.get(t).cloned(), 0).apps;
        assert_eq!(apps.len(), 1);
        assert!(apps[0].grandfathered);
    }

    #[test]
    fn hash_memo_encodes() {
        let source_public = *iroh::SecretKey::from_bytes(&[1; 32]).public().as_bytes();
        let tx = wallet::StellarTransaction {
            source_public,
            fee_stroops: 100,
            sequence: 1,
            max_time: 0,
            memo_text: None,
            memo_hash: Some([9; 32]),
            operation: wallet::StellarOperation::Payment {
                destination: wallet::stellar_account_id(&[8; 32]),
                asset: wallet::StellarAsset::Native,
                amount_stroops: 1,
            },
        };
        let envelope = tx.sign_to_envelope_base64(&[1; 32], "Test SDF Network ; September 2015").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(envelope).unwrap();
        // memo type 3 followed by the 32 hash bytes.
        let mut expected = 3u32.to_be_bytes().to_vec();
        expected.extend_from_slice(&[9; 32]);
        assert!(bytes.windows(expected.len()).any(|window| window == expected.as_slice()));
    }
}
