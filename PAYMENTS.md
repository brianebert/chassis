# Payments and the chassis wallet

How an app on chassis charges for something, and how the node's own
wallet pays. The examples use the helpers defined in
[API.md's URLs section](API.md#urls) (`apiUrl`, `fetchJson`).

## Setting a price

Write the price and payout address once, as an ordinary doc entry chassis
itself trusts (the same model as `app.collection`). No terminal needed:
visit `pricing` on the app itself (`/<name>/pricing`,
`/documents/<namespace>/pricing`, or `/pricing` on its own origin) for a
small form that does the same `blob` + `doc/pricing/<item-id>` writes as
below. It's served wherever this node holds the app's write ticket, and
read-only otherwise. The script equivalent:

```js
const pricing = {
  amount_usd: 5,
  description: 'One month of premium',
  destination: {stellar: 'G...', evm: '0x...'},  // only chains you take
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

Without the chassis wallet, the payer's page pays with the payer's own
wallet (Freighter for Stellar, any injected EVM wallet for the EVM
testnets) and hands chassis the proof. `GET /payment/networks` lists
the networks, with each one's USDC issuer or contract and its Horizon or
RPC URL. The price and destination come from `pricing/<item-id>`, which
the page can read like any doc entry.

**Stellar (testnet).** Build a transaction from the payer's account
with a `payment` (or `path_payment_strict_receive`) of at least the
price in USDC (Circle's testnet issuer) to `destination.stellar`. Have
the wallet sign it but **don't submit it**, then:

```js
const receipt = await fetchJson(apiUrl('payment/verify/stellar/premium'), {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({xdr: signedEnvelopeBase64}),
});
```

chassis submits the envelope to Horizon itself, waits for the result,
and checks its operations. Because chassis submits it, a transaction
can only ever be redeemed once.

**EVM (Sepolia, Polygon Amoy).** Send a plain USDC `transfer(destination,
amount)` call (at least the price, in USDC's 6 decimals) to the network's
USDC contract, then submit the transaction hash. chassis waits up to 90
seconds for it to be mined:

```js
const receipt = await fetchJson(apiUrl('payment/verify/evm/premium'), {
  method: 'POST', headers: {'Content-Type': 'application/json'},
  body: JSON.stringify({network: 'sepolia', tx_hash: txHash}),
});
```

Both bodies may also carry `destination` and `min_amount`, what the
page expected. They are never trusted, only compared, so a page whose
copy of the price has drifted from `pricing/<item-id>` gets a clear
error instead of a confusing underpayment.

Both return the same receipt:
`{verified: true, chain, network, destination, asset: "USDC", amount_usd, tx_hash, receipt}`.
A transaction that doesn't pay enough, pays someone else, failed, or was
already redeemed on this node gets an error instead.

**Limits in this version:**

- **Redemption is remembered per node, in memory.** "Already redeemed"
  is a set in the running process: a restarted node, or a different
  node holding the same app, will accept the same proof again. For
  Stellar that can't happen (Horizon refuses a resubmitted transaction),
  but an EVM hash can be redeemed again that way.
- **An EVM proof isn't bound to its payer.** A transaction hash is
  public, so whoever submits it first gets the receipt, whether or not
  they sent it.
- **`receipt` is not yet checkable.** It is a signature by the node's
  key over a message that isn't returned, so nothing can verify it.
  Treat it as an opaque token.
- An app has no server of its own: a successful verification tells the
  payer's own page, and anything "unlocked" in that page runs in the
  payer's browser. Fine for tips and honest-customer flows; don't rely
  on it to protect content.

## The chassis wallet

Instead of a browser extension, an app can ask the node's own wallet to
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
  receives exactly the priced USDC either way.
- **USDC:** every new wallet is funded by Friendbot and trusts Circle's
  testnet USDC (`GBBD47IF…LLFLA5`). The wallet page's "Get 10 test USDC"
  button swaps the wallet's own XLM for 10 USDC on the exchange, asking
  Friendbot for more XLM first when it runs low. It also links
  [Circle's faucet](https://faucet.circle.com/), which needs a captcha.
- **Keys:** a 24-word BIP-39 phrase plus an optional BIP-39 passphrase,
  on SEP-0005's path, so the same words and passphrase open the same
  account in Freighter.
- **Where it's stored:** only the 64-byte BIP-39 seed, sealed in
  `DATA_DIR` under a key in the macOS Keychain. The words and passphrase
  are never stored, so the words are shown once, at creation, and can't
  be shown again.

`payment-widget.js` already does all of this and offers the wallet first
when available. `/create-app` offers it first too, through
`/create-app/pay/wallet`. The wallet is Stellar testnet only, and never
active behind a reverse proxy.

## Routes

On the node's bare origin:

| Method | Path | Purpose |
|---|---|---|
| GET/HEAD | `/payment/networks` | The chains and tokens payments can use (also answers on app origins) |
| GET/HEAD | `/create-app/payment-options` | `{price_usd, networks, chassis_wallet}`: how a [create-app](API.md#create-app) session can be paid for |
| POST | `/create-app/pay/stellar` | Body `{xdr}`, as `payment/verify/stellar` but paying for a session. Starts the session at once and stops it if the payment fails. Returns `{session_id}` |
| POST | `/create-app/pay/evm` | Body `{network, tx_hash}`, as `payment/verify/evm` but paying for a session. Returns `{session_id}` |
| POST | `/create-app/pay/wallet` | Ask the chassis wallet to pay for one `/create-app` session ($1 USDC, Stellar testnet). Bare loopback origin only, and its `Origin` must be that origin. Returns `{request_id, approve_url}` |
| POST | `/create-app/pay/wallet/<id>` | That request's state, as `wallet/requests/<id>`; once `paid`, also `session_id`. The first poll that sees it paid starts the sandbox, so one payment starts one session |

Namespace-scoped, mounted like the routes in
[API.md](API.md#the-api) (app origin, `/<name>/` or
`/documents/<namespace>/`):

| Method | Path | Purpose |
|---|---|---|
| POST | `payment/verify/stellar/<item-id>` | Body `{xdr, destination?, min_amount?}`. Submits and verifies a Stellar USDC payment against this namespace's own `pricing/<item-id>`. Returns the receipt ([above](#paying-from-an-external-wallet)) |
| POST | `payment/verify/evm/<item-id>` | Body `{network, tx_hash, destination?, min_amount?}`. Verifies an EVM USDC transfer against `pricing/<item-id>`. Returns the receipt |
| GET | `wallet/available` | Whether the chassis wallet can pay for this app: `{available, wallet_origin?}`. Answers only on the app's own origin (per-app origins on) |
| POST | `wallet/pay/<item-id>` | Ask the chassis wallet to pay this app's own `pricing/<item-id>` (Stellar destination required). Must carry the app's own `Origin`. Returns `{request_id, approve_url, status_path}`; the user approves at `approve_url` |
| GET | `wallet/requests/<id>` | That pay request's state: `pending`, `processing`, `paid` (with `receipt`, same shape as `payment/verify`), `rejected` or `failed` (with `error`) |
| GET/HEAD | `pricing` | Form for setting `pricing/<item-id>` - the same `blob` + `doc` writes as above, served regardless of write access (read-only message if this node lacks it) |
