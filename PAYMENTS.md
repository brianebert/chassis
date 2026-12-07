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
  receives exactly the priced USDC either way.
- **Funding on testnet:** every new wallet is funded by Friendbot and
  trusts Circle's testnet USDC (`GBBD47IF…LLFLA5`). The wallet page's
  "Get 10 test USDC" button swaps the wallet's own XLM for 10 USDC on the
  exchange, asking Friendbot for more XLM first when it runs low. It also
  links [Circle's faucet](https://faucet.circle.com/), which needs a
  captcha.
- **Funding on mainnet:** there's no Friendbot and no top-up. The owner
  opens the account by sending it at least 2 XLM from another wallet or
  an exchange, then "Add USDC" adds the trustline for Circle's USDC
  (`GA5ZSEJY…K4KZVN`) and USDC can be sent to it. A mainnet wallet is a
  hot wallet: keep only spending money in it.
- **Keys:** a 24-word BIP-39 phrase plus an optional BIP-39 passphrase,
  on SEP-0005's path, so the same words and passphrase open the same
  account in Freighter.
- **Where it's stored:** only the 64-byte BIP-39 seed, sealed in
  `DATA_DIR` under a key in the macOS Keychain. The words and passphrase
  are never stored, so the words are shown once, at creation, and can't
  be shown again.

### Switching networks

The wallet page has a network picker, Testnet or Mainnet, like any other
wallet's. Mainnet asks the owner to confirm it will hold real money. The
choice is saved in `DATA_DIR/wallet/network` and takes precedence over
`BOTTOM_UP_STELLAR_NETWORK`, which is only the default for a chassis whose
owner has never picked.

chassis reads its network once, at startup, because payments, receipts,
the publishing fee and swaps all depend on it. So a switch saves the
choice and restarts chassis: under launchd or systemd it's back on the
new network in a few seconds and the wallet page reloads. A chassis
started by hand can't restart itself; the page says the choice is saved
and takes effect at the next start.

- **The same words, other accounts.** The Stellar address is the same
  on both networks, with separate balances; on mainnet it isn't opened
  until it receives 2 XLM. Bitcoin follows: mainnet with mainnet,
  testnet4 with testnet, each with its own addresses and balance.
- **Swaps** started on the other network pause until you switch back.
- **Pay requests** waiting for approval are dropped by the restart.
- **A job that pins bitcoin** (`BOTTOM_UP_BITCOIN_NETWORK`, or
  `BOTTOM_UP_BITCOIN_RPC_URL` naming a bitcoind on one network) isn't
  changed by the picker, since chassis can't edit its job's settings. The
  picker says so beforehand, and the bitcoin card says why bitcoin is off.

**Apps loaded before a switch** still show the old network until they
reload. `payment-widget.js` sends the network its page loaded with on
`wallet/pay/<item-id>`, and chassis refuses a request for another network
with `409` ("this chassis switched to …; reload the page to pay"). The
widget also checks `GET /payment/networks` before paying with an external
Stellar wallet, when its page comes back into view, and every minute,
and shows a Reload banner instead of paying on a network its user wasn't
shown. A page that calls `wallet/pay` by hand should send `{network}` the
same way and reload on `409`.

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
| GET | `wallet/available` | Whether the chassis wallet can pay for this app: `{available, wallet_origin?, networks?}`, `networks` being the payment network key, e.g. `["stellar-testnet"]`. Answers only on the app's own origin (per-app origins on) |
| POST | `wallet/pay/<item-id>` | Ask the chassis wallet to pay this app's own `pricing/<item-id>` (Stellar destination required). Body `{network?}`: the network key the page loaded with; `409` if the chassis has since [switched networks](#switching-networks). Must carry the app's own `Origin`. Returns `{request_id, approve_url, status_path}`; the user approves at `approve_url` |
| GET | `wallet/requests/<id>` | That pay request's state: `pending`, `processing`, `paid` (with `receipt`, same shape as `payment/verify`), `rejected` or `failed` (with `error`) |
| GET/HEAD | `pricing` | Form for setting `pricing/<item-id>` - the same `blob` + `doc` writes as above, served regardless of write access (read-only message if this chassis lacks it) |
