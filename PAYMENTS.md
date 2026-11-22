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
// a payer's client then POSTs to payment/verify/{stellar,evm}/premium -
// payment-widget.js does this whole flow for you
```

**A payment's price and destination come from `pricing/<item-id>` on the
app's own document, never from the paying client's request.** This
closes what used to be a real gap (a copied page could claim any
destination or amount it liked and still "verify"): a forked copy of a
site's code can't redirect payments while claiming to be the same app,
because changing `pricing/<item-id>` needs write access to the real
namespace. A fork published under a different name or namespace is a
different, separately identified app, not an impersonation.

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
| POST | `/create-app/pay/wallet` | Ask the chassis wallet to pay for one `/create-app` session ($1 USDC, Stellar testnet). Bare loopback origin only, and its `Origin` must be that origin. Returns `{request_id, approve_url}` |
| POST | `/create-app/pay/wallet/<id>` | That request's state, as `wallet/requests/<id>`; once `paid`, also `session_id`. The first poll that sees it paid starts the sandbox, so one payment starts one session |

Namespace-scoped, mounted like the routes in
[API.md](API.md#the-api) (app origin, `/<name>/` or
`/documents/<namespace>/`):

| Method | Path | Purpose |
|---|---|---|
| POST | `payment/verify/stellar/<item-id>` | Verify a Stellar USDC payment against this namespace's own `pricing/<item-id>` entry - never the caller's claimed destination/amount |
| POST | `payment/verify/evm/<item-id>` | Verify an EVM USDC payment against this namespace's own `pricing/<item-id>` entry - never the caller's claimed destination/amount |
| GET | `wallet/available` | Whether the chassis wallet can pay for this app: `{available, wallet_origin?}`. Answers only on the app's own origin (per-app origins on) |
| POST | `wallet/pay/<item-id>` | Ask the chassis wallet to pay this app's own `pricing/<item-id>` (Stellar destination required). Must carry the app's own `Origin`. Returns `{request_id, approve_url, status_path}`; the user approves at `approve_url` |
| GET | `wallet/requests/<id>` | That pay request's state: `pending`, `processing`, `paid` (with `receipt`, same shape as `payment/verify`), `rejected` or `failed` (with `error`) |
| GET/HEAD | `pricing` | Form for setting `pricing/<item-id>` - the same `blob` + `doc` writes as above, served regardless of write access (read-only message if this node lacks it) |
