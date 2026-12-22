# Payments and the chassis wallet

How an app on chassis charges for something, and how the chassis's own
wallet pays. The examples use the helpers defined in
[API.md's URLs section](API.md#urls) (`apiUrl`, `fetchJson`).

## Setting a price

Write the price and payout address once, as an ordinary doc entry chassis
itself trusts (the same model as `app.collection`). No terminal needed:
visit `pricing` on the app itself (`/<name>/pricing`,
`/documents/<namespace>/pricing`, or `/pricing` on its own origin) for a
small form that does the same `blob` + `doc/pricing/<item-id>` writes as
below. It's served wherever this chassis holds the app's write ticket, and
read-only otherwise. The script equivalent:

```js
const pricing = {
  amount_usd: 5,
  description: 'One month of premium',
  destination: {stellar: 'G...'},  // the USDC receiving account
};
const blob = await fetchJson(apiUrl('blob'), {method: 'POST', body: JSON.stringify(pricing)});
await fetchJson(apiUrl('doc/pricing/premium'), {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({hash: blob.hash, size: blob.size}),
});
// a payer then pays and submits the proof - see below
```

**A payment's price and destination come from `pricing/<item-id>` on the
app's own document, never from the paying client's request.** This
closes what used to be a real gap (a copied page could claim any
destination or amount it liked and still "verify"): a forked copy of a
site's code can't redirect payments while claiming to be the same app,
because changing `pricing/<item-id>` needs write access to the real
namespace. A fork published under a different name or namespace is a
different, separately identified app, not an impersonation.

## Paying from an external wallet

Payments are USDC on the chassis's Stellar network: testnet by default,
or mainnet, where the money is real. The owner picks it on the wallet
page ([below](#switching-networks)). Without the chassis wallet,
the payer's page pays with the payer's own Stellar wallet (Freighter, or
any wallet that can sign without submitting) and hands chassis the
signed transaction. `GET /payment/networks` gives the network, the
passphrase to sign for, the USDC issuer and the Horizon URL; a
transaction signed for the other network fails. The price and destination come from
`pricing/<item-id>`, which the page can read like any doc entry.

(EVM testnets were supported until they were dropped: an EVM wallet
submits the transaction itself, so the only proof chassis could get was
a public transaction hash, which anyone could redeem.)

**Stellar.** Build a transaction from the payer's account, for the
network `/payment/networks` names, with a `payment` (or
`path_payment_strict_receive`) of at least the price in USDC (Circle's
issuer on that network) to `destination.stellar`. Have
the wallet sign it but **don't submit it**, then:

```js
const receipt = await fetchJson(apiUrl('payment/verify/stellar/premium'), {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({xdr: signedEnvelopeBase64}),
});
```

chassis submits the envelope to Horizon itself, waits for the result,
and checks its operations. Only someone holding the signed envelope can
redeem a payment, which normally means only the payer's own page.

The body may also carry `destination` and `min_amount`, what the
page expected. They are never trusted, only compared, so a page whose
copy of the price has drifted from `pricing/<item-id>` gets a clear
error instead of a confusing underpayment.

It returns a receipt:
`{verified: true, chain: "stellar", network: "stellar-testnet" or "stellar-mainnet", destination, asset: "USDC", amount_usd, tx_hash, receipt, receipt_message, receipt_signer}`.
`receipt` is a hex ed25519 signature over `receipt_message`
(`payment-receipt|stellar:<tx_hash>|<unix nanos>`) by `receipt_signer`,
the chassis's endpoint id, which is its ed25519 public key. Anyone can check
it.

A transaction that doesn't pay enough, pays someone else or failed gets
an error instead. So does one this chassis has already redeemed, and one
applied more than 10 minutes before it was submitted here: Horizon
answers a resubmitted transaction with its original success, so without
that limit an old payment could be credited again.

**Limits in this version:**

- **Each chassis keeps its own record.** A chassis remembers every
  transaction it has redeemed, across restarts (`redeemed-payments.txt`
  in `DATA_DIR`). Two different chassis holding the same app don't share
  that record, so within the 10-minute window the payer could redeem one
  payment once on each. Only the holder of the signed envelope can.
- An app has no server of its own: a successful verification tells the
  payer's own page, and anything "unlocked" in that page runs in the
  payer's browser. Fine for tips and honest-customer flows; don't rely
  on it to protect content.

## The chassis wallet

The wallet also holds bitcoin and can swap it for USDC with another
chassis; that's in [SWAPS.md](SWAPS.md).

Instead of a browser extension, an app can ask the chassis's own wallet to
pay one of its `pricing/<item-id>` entries: `POST /wallet/pay/<item-id>`
from the app's own origin. Then open the returned `approve_url` in a
popup (synchronously in the click handler, for Safari) and poll
`status_path`. The user approves on `http://wallet.localhost:<port>/`, a
separate origin the app can't script or frame. The first time, they also
allow the app to request payments at all. chassis builds, signs and
submits the payment, then verifies and redeems it through the same code
as `payment/verify/stellar`, so the receipt is identical.

- **How it pays:** from its own USDC when that covers the price,
  otherwise with XLM converted on Stellar's exchange, so the destination
  receives exactly the priced USDC either way. Before paying in XLM it
  checks the XLM it can spend: its balance less Stellar's minimum balance
  (0.5 XLM per base reserve and per trustline or other entry) and XLM held
  by open offers. If that won't cover the exchange and the fee, it refuses
  and says how much USDC or XLM to add, instead of submitting a
  transaction Stellar would reject.
- **Tying a payment to something of the app's:** the request body may
  carry `memo_hash`, 64 hex digits, which goes on the transaction as a
  Stellar hash memo. Anyone checking the payment on Horizon then sees
  which of the app's things it paid for (an app usually hashes a name and
  a namespace). `wallet/available` answers `memo_hash: true` on a
  chassis that supports it; an older one ignores the field and pays
  without a memo, so an app that depends on it should check first. The
  approval page shows the memo's start. A memo changes
  nothing about permission: the app still has to be allowed to request
  payments, and the owner still approves each one.
- **Funding on testnet:** every new wallet is funded by Friendbot and
  trusts Circle's testnet USDC (`GBBD47IF…LLFLA5`). The wallet page's
  "Get 10 test USDC" button swaps the wallet's own XLM for 10 USDC on the
  exchange, asking Friendbot for more XLM first when it runs low. It also
  links [Circle's faucet](https://faucet.circle.com/), which needs a
  captcha.
- **Funding on mainnet:** there's no Friendbot and no top-up. The
  account has to be opened first ([below](#opening-a-mainnet-account)),
  then "Add USDC" adds the trustline for Circle's USDC
  (`GA5ZSEJY…K4KZVN`) and USDC can be sent to it. A mainnet wallet is a
  hot wallet: keep only spending money in it.
- **Sending XLM or USDC:** the Stellar card's Send XLM or USDC picks the
  token beside the amount and sends to any address, with an optional
  text memo (exchanges often need one to credit a deposit). XLM to an
  address with no account yet opens the account with Create Account
  instead, which takes at least 1 XLM (2 if it will hold USDC). USDC
  goes only to an open account that already trusts USDC; the wallet
  says so before sending otherwise.
- **Keys:** a 24-word BIP-39 phrase plus an optional BIP-39 passphrase,
  on SEP-0005's path, so the same words and passphrase open the same
  account in Freighter.
- **Where it's stored:** only the 64-byte BIP-39 seed, sealed in
  `DATA_DIR` under a key in the Keychain (on macOS the login Keychain;
  on iOS the app's own, kept on that device only, readable only while
  it's unlocked and left out of backups). The words and passphrase
  are never stored, so the words are shown once, at creation, and can't
  be shown again.

### Switching networks

The wallet page has a network picker, like any other wallet's. It
offers three, each a Stellar network and a bitcoin network together:
**Mainnet** (real money), **Testnet4** (Stellar testnet and bitcoin
testnet4) and **Regtest** (Stellar testnet and a private bitcoin regtest
chain, which works only where the bitcoind offers regtest to this
chassis). Mainnet asks the owner to confirm it will hold real money. The
choice is saved in `DATA_DIR/wallet/network` and takes precedence over
`BOTTOM_UP_STELLAR_NETWORK`, which is only the default for a chassis whose
owner has never picked; it also beats `BOTTOM_UP_BITCOIN_NETWORK`. A
chassis that saved `testnet` (v15) runs Testnet4.

chassis reads its network once, at startup, because payments, receipts,
the publishing fee and swaps all depend on it. So a switch saves the
choice and restarts chassis: under launchd or systemd it's back on the
new network in a few seconds and the wallet page reloads. A chassis
started by hand can't restart itself; the page says the choice is saved
and takes effect at the next start.

- **The same words, other accounts.** The Stellar address is the same
  on every network, with separate balances; on mainnet it isn't open
  until someone sends it XLM with Create Account ([below](#opening-a-mainnet-account)).
  Each bitcoin network has its own addresses and balance.
- **Swaps** started on the other network pause until you switch back.
- **Pay requests** waiting for approval are dropped by the restart.
- **A job that names its own bitcoind** (`BOTTOM_UP_BITCOIN_RPC_URL`)
  reaches one chain only, and chassis can't edit its job's settings. The
  picker says so beforehand, and the bitcoin card says why bitcoin is off
  on another network. A bitcoind chosen by URL in the Bitcoin card is the
  same: one chain, until another is chosen. A bitcoind chassis
  (`BOTTOM_UP_BITCOIN_RPC_PEER`, or chosen by endpoint id in the card) can
  serve several.

**Apps loaded before a switch** still show the old network until they
reload. `payment-widget.js` sends the network its page loaded with on
`wallet/pay/<item-id>`, and chassis refuses a request for another network
with `409` ("this chassis switched to …; reload the page to pay"). The
widget also checks `GET /payment/networks` before paying with an external
Stellar wallet, when its page comes back into view, and every minute,
and shows a Reload banner instead of paying on a network its user wasn't
shown. A page that calls `wallet/pay` by hand should send `{network}` the
same way and reload on `409`.

### Opening a mainnet account

A Stellar account doesn't exist until someone sends it XLM with a
**Create Account** operation; a plain payment to it fails. Opening it
takes at least 1 XLM, its own minimum balance, and holding USDC adds 0.5
XLM for the trustline, so send at least 2 XLM. Many wallets switch to
Create Account on their own for a new address; some exchanges can't send
to one at all. Another chassis can open it by sending it XLM from its wallet page.

`payment-widget.js` already does all of this and offers the wallet first
when available. `/create-app` offers it first too, through
`/create-app/pay/wallet`. The wallet uses the chassis's Stellar network,
and is never active behind a reverse proxy.

## Routes

On the chassis's bare origin:

| Method | Path | Purpose |
|---|---|---|
| GET/HEAD | `/payment/networks` | The network payments use (`stellar-testnet` or `stellar-mainnet`), with its passphrase, USDC issuer and Horizon URL (also answers on app origins) |
| GET/HEAD | `/create-app/payment-options` | `{price_usd, networks, chassis_wallet}`: how a [create-app](API.md#create-app) session can be paid for |
| POST | `/create-app/pay/stellar` | Body `{xdr}`, as `payment/verify/stellar` but paying for a session. Starts the session at once and stops it if the payment fails. Returns `{session_id}` |
| POST | `/create-app/pay/wallet` | Ask the chassis wallet to pay for one `/create-app` session ($1 USDC, on the chassis's network, to its built-in address unless `BOTTOM_UP_CREATE_APP_STELLAR_DESTINATION` names another). Bare loopback origin only, and its `Origin` must be that origin. Returns `{request_id, approve_url}` |
| POST | `/create-app/pay/wallet/<id>` | That request's state, as `wallet/requests/<id>`; once `paid`, also `session_id`. The first poll that sees it paid starts the sandbox, so one payment starts one session |

Namespace-scoped, mounted like the routes in
[API.md](API.md#the-api) (app origin, `/<name>/` or
`/documents/<namespace>/`):

| Method | Path | Purpose |
|---|---|---|
| POST | `payment/verify/stellar/<item-id>` | Body `{xdr, destination?, min_amount?}`. Submits and verifies a Stellar USDC payment against this namespace's own `pricing/<item-id>`. Returns the receipt ([above](#paying-from-an-external-wallet)) |
| GET | `wallet/available` | Whether the chassis wallet can pay for this app: `{available, wallet_origin?, networks?, memo_hash?}`, `networks` being the payment network key, e.g. `["stellar-testnet"]`, and `memo_hash: true` where `wallet/pay` accepts a memo. Answers only on the app's own origin (per-app origins on) |
| POST | `wallet/pay/<item-id>` | Ask the chassis wallet to pay this app's own `pricing/<item-id>` (Stellar destination required). Body `{network?, memo_hash?}`: the network key the page loaded with, and an optional hash memo (64 hex digits) to put on the transaction; `409` if the chassis has since [switched networks](#switching-networks). Must carry the app's own `Origin`. Returns `{request_id, approve_url, status_path}`; the user approves at `approve_url` |
| GET | `wallet/requests/<id>` | That pay request's state: `pending`, `processing`, `paid` (with `receipt`, same shape as `payment/verify`), `rejected` or `failed` (with `error`) |
| GET/HEAD | `pricing` | Form for setting `pricing/<item-id>` - the same `blob` + `doc` writes as above, served regardless of write access (read-only message if this chassis lacks it) |

### Wallet page routes

The wallet page (`http://wallet.localhost:<port>/`) calls these. Every
call is `POST /api/<route>` with a JSON body and `Origin:
http://wallet.localhost:<port>`; another origin gets 403. Failures come back
as `{error}` with 400; a chassis with no wallet configured gets 404 and the
wrong method 405. While chassis is restarting onto another network, every
route but `status` and `network` is refused. The bitcoin and swap routes
are in [SWAPS.md](SWAPS.md#routes).

| Route | Request | Response |
|---|---|---|
| `status` | `{}` | `{exists, network, network_label, test_money}`, and for an existing wallet also `account_id`, `funded` (`null` when Horizon couldn't be asked, with `horizon_error`), `xlm_balance`, `usdc_balance`, `usdc_issuer`, `usdc_faucet`, `usdc_topup` and `connected_apps: [{namespace, name, origin, connected_at}]` |
| `network` | `{}` to read; `{network, real_money?}` to switch (`mainnet`, `testnet4` or `regtest`; mainnet needs `real_money: true`) | Read: `{network, stellar_key, source, saved, can_restart, choices: [{name, label, stellar_key, stellar_label, bitcoin, test_money, bitcoin_note}]}`. Switch: `{saved, switching, restarting}`; see [Switching networks](#switching-networks) |
| `create` | `{passphrase?}` | `{account_id, phrase, funded, usdc_trusted, fund_error?, trust_error?}`. `phrase` is the 24 words, returned this once only. On testnet the account is funded by Friendbot and trusts USDC |
| `restore` | `{phrase, passphrase?, since?}` (`since`: Unix time the words were first used, where the bitcoin scan starts) | As `create`, without `phrase` |
| `fund` | `{}` | `{funded, usdc_trusted}`: opens the account with Friendbot (testnet) and adds the USDC trustline ("Add USDC" on mainnet, once the account is open) |
| `topup` | `{}` | `{usdc_added, hash}`: swaps the wallet's XLM for test USDC. Testnet only |
| `send` | `{destination, asset?, amount, memo?, real_money?}`: `asset` is `XLM` (the default) or `USDC`; `{destination, xlm}` still sends XLM. `memo`: text, at most 28 bytes; on mainnet `real_money: true` is required. USDC goes only to an open account that trusts USDC, from a wallet that holds it | `{hash, opened, network}`; `opened` is true when XLM went to an address with no account and the payment opened it ([Opening a mainnet account](#opening-a-mainnet-account)); always false for USDC |
| `disconnect` | `{namespace}` | `{disconnected}`: the app may no longer request payments without asking again |
| `request/<id>` | `{}` | A pay request for the approval window: its state as `wallet/requests/<id>`, plus `request_id`, `app_name`, `app_origin`, `item_id`, `description`, `amount_usd`, `asset`, `destination`, `connected`, `wallet_exists`, `network_label`, `test_money`, `usdc_balance`, `pays_with` (`USDC` or `XLM`) and, paying with XLM, `quote_xlm` and `max_xlm` (or `quote_error`) |
| `request/<id>/approve` | `{connect?}` (`connect: true` also allows the app to request payments from now on; needed the first time) | `{status: "processing"}`; the result shows in `request/<id>` |
| `request/<id>/reject` | `{}` | `{status: "rejected"}` |
