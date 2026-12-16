# Bitcoin and swaps

The chassis wallet holds bitcoin as well as Stellar USDC, and two chassis
can swap one for the other directly, over iroh, with no exchange in
between. Both sides use test networks by default; a chassis switched to
mainnet on its wallet page (see
[PAYMENTS.md](PAYMENTS.md#switching-networks)) uses mainnet for both,
with real money.
For the wallet itself (its
words, where its key is stored, paying apps) see
[PAYMENTS.md](PAYMENTS.md#the-chassis-wallet).

> **Experimental. Tested only on regtest and Stellar testnet; mainnet runs
> the same code, untested, with real money: start with small amounts.**
> A swap taker can lose its bitcoin
> to a maker running modified code if the taker's chassis is offline from
> the maker's redeem until the escrow's reclaim time. Read
> [Staying online](#staying-online) before accepting a swap.

Everything here is on the wallet page, `http://wallet.localhost:<port>/`,
and its API. Browser apps on other origins can't use it: the API accepts
only POSTs carrying the wallet page's own `Origin` (see [Routes](#routes)).
That is browser isolation, not authentication against local programs,
which can construct their own HTTP headers.

How swaps are implemented, for anyone changing the code, is in
[SWAPS-DESIGN.md](SWAPS-DESIGN.md).

## The bitcoin wallet

- **Keys:** the same recovery words and passphrase as the Stellar account
  give a standard BIP-86 Taproot wallet: coin type 0 on mainnet
  (`m/86'/0'/0'/0/*` to receive, `m/86'/0'/0'/1/*` for change) and coin
  type 1 on the test networks (`m/86'/1'/0'/0/*` and `m/86'/1'/0'/1/*`).
  Any BIP-86 wallet, Sparrow for one,
  shows the same addresses from the same words, so the words still cover
  everything. The wallet in memory holds only public keys; signing derives
  the private key for one transaction and drops it.
- **Networks:** picked on the wallet page, with Stellar: Mainnet (both
  mainnets), Testnet4 (Stellar testnet, bitcoin testnet4) or Regtest
  (Stellar testnet, a private regtest chain). See
  [PAYMENTS.md](PAYMENTS.md#switching-networks). A chassis whose owner
  hasn't picked uses `BOTTOM_UP_BITCOIN_NETWORK` (mainnet, signet,
  testnet4 or regtest), which must match the Stellar network: mainnet
  with mainnet, a test network with Stellar testnet. Unset, it follows
  Stellar: mainnet on a mainnet chassis, otherwise testnet4. Swap messages
  carry the bitcoin network, so a mainnet chassis never swaps with a test
  one.
- **Changing networks:** swaps started on the other network pause, with a
  note saying so, and resume when the chassis runs on their network
  again; nothing is lost either way.
- **How it sees the chain:** only through a bitcoind: your own
  (`BOTTOM_UP_BITCOIN_RPC_URL`), or another chassis's over iroh
  (`BOTTOM_UP_BITCOIN_RPC_PEER`, see [bitcoind over iroh](#bitcoind-over-iroh)).
  Chassis installed with `install-chassis.sh` get `BOTTOM_UP_BITCOIN_RPC_PEER`
  set to the project's bitcoind chassis by default (and `--update` adds it
  to existing installs that don't set `BOTTOM_UP_BITCOIN_RPC_URL`). A
  chassis whose job sets neither, such as the iPhone app, asks in the
  wallet's Bitcoin card: the endpoint id of a chassis that serves bitcoind
  (the card shows this chassis's own id, for that chassis's access list),
  or a bitcoind URL and its `user:password`. chassis tries the choice,
  saves it only if it answers on the wallet's network, and uses it from
  the next lookup, with no restart. The job's settings win when it has
  any, and the card can't change them. The
  wallet checks each block's filter, or the whole block where the
  bitcoind keeps no filters, against its own addresses itself, so the
  bitcoind never learns which addresses are the wallet's. There is no
  public-server fallback (chassis used Esplora through v15): when the
  bitcoind chassis is away or busy, the bitcoin card says so and the
  wallet tries again.
- **Its first scan** starts at the wallet's birthday: when its words were
  made, or the date given when restoring them. A wallet made before
  chassis recorded birthdays is asked for one on the bitcoin card
  (pre-filled with the day the wallet was made on this chassis), rather
  than reading mainnet from its first block, which through a serving
  chassis would take weeks. Regtest, whose chains are short, scans from
  block 1.
- **Pacing:** through a serving chassis, the wallet sends at most 5,000
  calls a minute, under the 6,000 a serving chassis allows each client,
  and waits rather than being refused.
- **What it remembers:** `bitcoin-<network>.json` in the wallet's
  directory (in `DATA_DIR`, mode 0600) holds what the wallet has learned:
  its public descriptors, the addresses it has handed out, its
  transactions, and the last block it read. No keys. After a restart the
  wallet loads it and reads only the blocks since; without it, or if it
  doesn't match the words and network, the wallet scans again. A file
  that holds blocks bitcoind didn't give it (an Esplora sync, before v16)
  can't be continued, so it is discarded and the wallet rescans from its
  birthday; so is one whose next block doesn't connect. On the
  test chassis the first look after a restart went from about 5 minutes
  (2,400 regtest blocks read over iroh) to about 15 seconds.

| Variable | Meaning |
|---|---|
| `BOTTOM_UP_BITCOIN_NETWORK` | `mainnet`, `signet`, `testnet4` or `regtest`, until the owner picks a network on the wallet page; unset, `mainnet` on a mainnet chassis and `testnet4` otherwise |
| `BOTTOM_UP_BITCOIN_RPC_URL` | A bitcoind's JSON-RPC URL, e.g. `http://127.0.0.1:18443` (regtest's default port). Bitcoin needs either this or `BOTTOM_UP_BITCOIN_RPC_PEER`; without one, the wallet's Bitcoin card asks for one |
| `BOTTOM_UP_BITCOIN_RPC_AUTH_FILE` | A file holding `user:password` for that bitcoind. bitcoind's own `.cookie` file works as is. The credential never goes in a plist or a command line |
| `BOTTOM_UP_BITCOIN_RPC_PEER` | The endpoint id of a chassis that serves its bitcoind. Used instead of a URL; set one or the other |
| `BOTTOM_UP_BITCOIN_RPC_SERVE` | A file listing the bitcoinds this chassis serves to other chassis over iroh, each network with its own access list (see below). Reread when it changes. Unset serves nobody |
| `BOTTOM_UP_SWAP_WINDOW_SECS` | This chassis's default swap window W (below). Default 21600 (6 hours), kept between 6 hours (300 seconds on regtest) and 48 hours. A maker can pick another window for each offer |

### bitcoind over iroh

A chassis with bitcoinds can lend them to chassis that can't reach them
directly (no VPN, no open port). One serving chassis can serve several
networks, whatever its own network is. `BOTTOM_UP_BITCOIN_RPC_SERVE` names
a file with one line per network served: the network, its bitcoind's URL,
that bitcoind's auth file (`user:password`, or its `.cookie`), and who may
use it, `any` or a comma-separated list of endpoint ids. `#` starts a
comment. A line missing any of the four is an error, so no network is
served without an access list. An optional `contact` line says whom to ask
for access: a chassis that isn't on a list is told that contact and its
own endpoint id, in full, to send.

```
contact anybody@example.com
# network  bitcoind URL            auth file                access
regtest    http://127.0.0.1:18443  /path/regtest-rpc.auth   any
testnet4   http://127.0.0.1:48332  /path/testnet4-rpc.auth  <endpoint id>,<endpoint id>
```

The file is checked on each request and reread when its modification time
changes, so adding or removing a chassis takes effect on the next request,
with no restart. An edit that doesn't parse (or names an unreadable auth
file) is logged, and the last good version stays in use.

The log notes the first request from each chassis for each network, served
or refused, with its endpoint id: `bitcoind serving: testnet4 to <id> (on
the list)` or `bitcoind serving: refused mainnet to <id> (not on the
list)`. Only the id, network and outcome are logged, never what a wallet
asks about.

Each client sets `BOTTOM_UP_BITCOIN_RPC_PEER` to the server's endpoint id;
its requests name its own `BOTTOM_UP_BITCOIN_NETWORK`. Calls travel on the
iroh protocol `chassis/bitcoin-rpc/2`, each request on its own stream of
one kept connection, so iroh can move it off the relay to a direct path
(the log says which). A kept connection that has gone quiet (no reply
starting within 20 seconds, as after the serving chassis restarts) is
dropped and the request sent again on a new one. The
serving chassis checks that each bitcoind is on the network it's listed
for before forwarding to it. It still answers `chassis/bitcoin-rpc/1`
(from older chassis, whose requests don't name a network) as requests for
its own network.

- **The credentials stay on the serving chassis.** It forwards only
  `getblockchaininfo`, `getblockhash`, `getblock`, `getblockheader`,
  `getblockfilter`, `getrawtransaction`, `getrawmempool`,
  `gettxspendingprevout`, `estimatesmartfee` and `sendrawtransaction`,
  rebuilt
  from each call's method and params. Anything else (wallet calls, `stop`,
  `generatetoaddress`) refuses the whole request.
- **Limits:** 6,000 calls a minute per client (each call in a batch
  counts), 4 requests at a time in all, 100 calls per batch of which at
  most 10 return blocks or verbose transactions, 4 MiB per request, and
  64 MiB per reply, enforced while bitcoind's reply is still being read.
  Each call is rebuilt in the shape chassis's own clients send: blocks
  only as raw hex or with transaction ids, never fully decoded.
- **Blocks travel as raw bytes.** bitcoind returns a block as hex, twice
  its size. A client (v17 on) asks the serving chassis to send long hex
  results as raw bytes instead, and turns them back into hex itself; a
  serving chassis that predates this just answers in JSON.
- **Block filters.** With `blockfilterindex=1` in a bitcoind's
  `bitcoin.conf`, the wallet scans by BIP 158 filter: it reads each
  block's filter (about 20 KB on mainnet, against about 1.6 MB for the
  block), checks it locally against its addresses, and fetches only the
  blocks that may hold one of its transactions. A first mainnet scan
  that read every block for hours takes minutes. Without the index (or
  through a serving chassis older than v17), the wallet says so in its
  log and reads whole blocks, checking again every 30 minutes; likewise
  while bitcoind is still building the index, which it does once and which
  takes hours on mainnet.
- **`any` means anyone who can reach the serving chassis.** On the public
  network that is anyone running chassis. The calls only read the chain
  or broadcast a transaction, so the risk is load, not theft; list
  endpoint ids to limit it.
- **A wallet's first scan starts at its birthday.** Words made on a
  chassis record when (`bitcoin-birthday` in the wallet directory), and the
  scan starts a day before that, so a new wallet reads a few hundred
  blocks, not the whole chain. Restored words scan from the "first used"
  date given when restoring; if none was given, the bitcoin card asks for
  one before scanning (on regtest the scan starts at block 1). The scan
  runs in the background whether or not the wallet page is open; the page
  shows its progress. After that the wallet keeps its place (see
  [The bitcoin wallet](#the-bitcoin-wallet)) and reads only new blocks.
  The client checks the chain matches its `BOTTOM_UP_BITCOIN_NETWORK`.
- **The wallet page never waits on the chain.** Its lookup runs on its
  own; after 5 seconds the page gets the last balance (or the scan's
  progress) and the next refresh sees the result.
- **Speed depends on the path.** With filters, a scan reads about 20 KB
  per block plus the few blocks that match: through the project's
  bitcoind chassis, about 800 blocks a minute on mainnet. Without them,
  every block arrives whole and speed is the serving chassis's uplink:
  about 1.6 MB a block as raw bytes (v17 on both sides), or twice that
  as JSON hex with an older serving chassis, at about 1 MB/s from the
  project's bitcoind chassis.
- **The mempool is read a little at a time:** at most once a minute, only
  transactions new since the last read, and, the first time, none if there
  are more than 1,000 (mainnet's holds tens of thousands). An unconfirmed
  payment already waiting when the chassis starts shows once it confirms.
  Swaps find a lock's spender in the mempool with `gettxspendingprevout`.

## Swaps

The **maker** has USDC and wants bitcoin; the **taker** has bitcoin and
wants USDC. Each is a chassis, and each side needs bitcoind, its own
(`BOTTOM_UP_BITCOIN_RPC_URL`) or another chassis's
(`BOTTOM_UP_BITCOIN_RPC_PEER`), because finding the transaction that spends
the bitcoin lock is a bitcoind query.

Either side can start a swap:

- **A direct offer:** the maker escrows its USDC first and offers it to a
  taker, whose owner accepts or declines. Described just below.
- **A quote:** the taker asks a maker for a quote; the maker's owner quotes
  or declines; the taker's chassis creates the escrow from the quote and
  locks its bitcoin without asking again. See [Quotes](#quotes).

Settlement is two hash time locks on one secret:

- **Bitcoin:** a P2WSH output the maker can spend with the secret, or the
  taker can take back after `refund_after`:
  `IF SHA256 <hash> EQUALVERIFY <maker key> ELSE <refund_after> CLTV DROP <taker key> ENDIF CHECKSIG`.
  Each swap uses its own keys, derived from the wallet seed at
  `m/7700'/1'/<index from the swap id>'`, so the words can always recover
  them.
- **Stellar:** a fresh escrow account holding the USDC, built from classic
  signers only (no smart contract). Its master key has weight 0 and every
  threshold is 2. Its signers are the taker's key (weight 1), the hash of
  the secret (a `HashX` signer, weight 1), a pre-authorized reclaim
  transaction (weight 2) and a pre-authorized close transaction
  (weight 2). So the taker can claim the USDC only by signing *and*
  revealing the secret, and the maker can take it back only by submitting
  the reclaim, which is valid only after `reclaim_after`. The taker's
  claim and the reclaim use the same sequence number, so only one of them
  can ever apply.

How a direct offer runs:

1. The maker asks the taker's chassis for its Stellar account, creates
   and funds the escrow, and sends the offer.
2. The taker's chassis refuses an offer whose window is outside its
   limits (see [Timing](#timing)) or whose escrow runs past its window. It
   rebuilds the escrow's three transactions and checks them byte for byte
   against what the offer says, then checks the escrow's signers,
   thresholds and exact USDC balance on Horizon. The wallet page shows the
   offer with that verdict.
3. The taker's owner clicks Accept. The taker locks the bitcoin and sends
   the maker its signature over the transaction that pays it the USDC.

Once either an accepted offer or a taken quote has locked the bitcoin,
both continue the same way:

4. After one confirmation the maker redeems the bitcoin, which publishes
   the secret on the bitcoin chain.
5. In the same step the maker adds the secret to the taker's signed claim
   and submits it, so the USDC reaches the taker. A taker that's running
   also reads the secret off bitcoin and submits the same claim itself;
   whichever lands first counts.
6. The maker closes the escrow and gets its reserve XLM back: a quoted
   escrow as soon as the claim lands, an offered one after `reclaim_after`.

From there (after Accept, or as soon as the taker's chassis takes a
quote) everything runs by itself, every 10 seconds, from each
swap's saved record (`swaps/<id>.json` in the wallet's directory, in
`DATA_DIR`), across restarts. Messages travel on the iroh protocol
`chassis/swap/1`, are accepted only from the swap's own counterparty, and
are resent until acknowledged. Nothing a peer sends is trusted until it
has been checked on bitcoin or on Horizon.

### On the wallet page

The Swaps card on the wallet page lists:

- **Needs you:** offers waiting for Accept or Decline, and quote requests
  waiting for Quote or Decline. Accept appears only when the escrow check
  passed, and asks for a second click to confirm.
- **In progress:** every other unfinished swap.
- **Finished:** completed swaps, folded away.

Each swap shows:

- its state and your role;
- the other chassis's id (first 8 characters);
- the amounts and the rate in USDC per bitcoin;
- its window and confirmations;
- the latest note. A maker's offer that the taker declined reads
  "declined by the taker" until its USDC comes back.

An unfinished swap also shows its next deadline from the
[timing](#timing) below, as a time and how far off it is. For example:

- an offer must be accepted by `reclaim_after` - 2W/3, or it lapses;
- a request must be quoted within 15 minutes, and a quote taken within
  its time limit;
- a locked bitcoin refunds after `refund_after`;
- an offered escrow closes after `reclaim_after` (a quoted one closes as soon as the USDC is claimed).

**Make an offer:**

- takes the taker chassis's swap id, the USDC and the sats;
- shows the resulting rate as you type;
- asks for a second click before escrowing;
- under **Advanced**, lets the maker pick the swap window: this chassis's
  default, 6, 12 or 24 hours, within the network's limits.

**Take an offer:**

- shows this chassis's swap id, to give to a maker that will send a
  direct offer;
- holds the **Ask for a quote** form: the maker's swap id, the sats you
  give and the USDC escrowed (you receive 99% of it; see [Quotes](#quotes)).
  The confirm button shows both fees and what you'll receive.

### Timing

Let W be the swap window. W starts when the escrow is created: for a direct
offer, when the maker makes the offer (it funds the escrow straight away);
for a quote, when the taker's chassis submits the quote, which creates the
escrow, not when the maker signed it.

| Time | What it allows |
|---|---|
| `reclaim_after` = escrow created + W | The maker can take the USDC back |
| `refund_after` = `reclaim_after` - W/3 | The taker can take the bitcoin back |
| before `refund_after` - W/6 | The only time the maker will redeem |

So the maker sends its redeem at least W/6 before any refund becomes
possible, and the taker then has at least W/2 (3 hours by default) to
claim the USDC before the maker could reclaim it.

**Who chooses W:**

- **Direct offer:** the maker picks W for each offer (Advanced on the
  offer form, or `window_secs` on `swap/offer`).
- **Quote request:** the taker supplies W in its request. The wallet page
  uses the taker chassis's default (`BOTTOM_UP_SWAP_WINDOW_SECS`); API
  clients may set `window_secs` on `swap/request`.

Either way W must be from 6 to 48 hours (300 seconds to 48 hours on
regtest), and the other side refuses a window outside those limits. A
longer window protects a taker that goes offline, but holds the maker's
USDC longer after a decline, and holds the taker's bitcoin for up to 2W/3
if the maker never redeems.

**Bitcoin's lock is by time, not block count.** `refund_after` is a Unix
time, and bitcoin compares it with *median time past*, the median
timestamp of the last 11 blocks. With 10-minute blocks that runs about an
hour behind the clock, so the refund becomes valid about an hour after
`refund_after`, and only as new blocks arrive. That hour is why public
networks need at least 6 hours: W/3 has to cover it and still leave the
taker time to claim. Time, rather than block height, keeps the bitcoin
deadline on the same clock as the Stellar escrow's.

### Staying online

**With an unmodified maker, the taker can be offline.** When it accepts,
the taker signs the transaction that pays it the USDC and gives that
signature to the maker. The maker adds the secret and submits it in the
same step as taking the bitcoin, so the USDC reaches the taker whether its
chassis is running or not.

**Against a modified maker, the taker's chassis must be running during
that W/2.** The maker's reclaim is pre-signed, so once `reclaim_after`
passes anyone holding it can submit it. A maker running changed code could
take the bitcoin, not deliver the claim, and reclaim the USDC: if the
taker's chassis is asleep or off until then, the taker has given up its
bitcoin and gets nothing (the swap shows `lost`). A laptop asleep overnight
is enough, with the default window. Trade with makers you trust, keep the
taker's chassis awake for the length of the swap, or set a longer window.

The maker missing its chance is safe for both sides: if it doesn't
redeem in time, the taker refunds its bitcoin and the maker reclaims its
USDC, and both only lose time.

### Quotes

A bitcoin holder asks; the escrow exists only once it takes the quote.

1. **Ask.** Under Take an offer, enter the maker chassis's swap id, the
   sats you give and the USDC to escrow (you receive 99% of it), and
   confirm. Confirming is your
   agreement to those terms and the fees.
2. **Quote.** The request shows under the maker's Needs you. Quote signs,
   in advance, a single Stellar transaction that creates the escrow,
   deposits the maker's USDC and seals it, and sends it. A quote is good
   for 30 seconds (in practice about 20, because Stellar judges the limit
   by when the ledger it lands in closes).
3. **Take.** The taker's chassis checks the quote: the fees, the time
   limit, the signatures, and that every transaction in it is exactly what
   it would build for the agreed terms. It then submits it, which creates
   the escrow, checks the escrow on Horizon, and locks the bitcoin. From
   there the swap runs as any other.

**The USDC amount is gross.** In a request, `usdc` (the form's USDC
field) is what the maker escrows; the taker receives `usdc` minus the 1%
swap fee. Asking for 100 USDC escrows 100 and pays the taker 99.

**Fees:** an escrow fee of 0.1 XLM, paid by the taker to the maker when the
escrow is created and kept whatever happens next, and a swap fee of 1% of
the USDC, which the claim pays the maker out of the escrow, so only if the
swap completes: the taker receives 99% of the escrowed USDC. A taker needs
a Stellar account with a USDC trustline and the XLM for the escrow fee.

A maker may have several competing quotes out at once, but at most one
quote from a sequence-number round can create an escrow; the others fail
harmlessly on Stellar and lapse.

As with any swap, W counts from when the escrow is created, so time spent
asking and quoting doesn't shorten it. Nothing reaches Stellar if the quote
isn't taken; it just lapses. Requests not quoted within 15 minutes expire.

### Other limits

- **Declining an offer still ties up the USDC.** If the taker declines an
  offer or never answers, the maker's USDC stays in the escrow until
  `reclaim_after`. With a quote nothing is escrowed until the taker takes
  it.
- **A crash at the wrong moment.** The taker saves the refund terms
  before broadcasting its lock, but not yet the lock's transaction id.
  If the chassis dies between the broadcast and the save, the record
  doesn't know which output to refund, and that has to be found by hand.
- **Tested on regtest and Stellar testnet only.** All four outcomes were
  run live: a completed swap, a bitcoin refund, a USDC reclaim, and the
  escrow closing after a completed swap. Signet and testnet4 should work
  with a bitcoind for them, but haven't been tried. Mainnet uses the same
  code with mainnet's passphrase, USDC issuer and coin type; try it first
  with small amounts.

## Routes

In the browser these routes are for `http://wallet.localhost:<port>/` only.
Every call is `POST /api/<route>` with a JSON body and `Origin:
http://wallet.localhost:<port>`; another browser origin is refused. As
noted above, a local program can construct that header. Failures come back
as `{error}`: validation and route errors normally use 400, a refused origin
uses 403, a missing wallet or route uses 404, and the wrong method uses 405.

| Route | Request | Response |
|---|---|---|
| `bitcoin` | `{}` | `{network, address, address_index, confirmed_sats, pending_sats, spendable_sats, recent: [{txid, net_sats, confirmed_at}], explorer_tx, faucet}` |
| `bitcoin/birthday` | `{since}`: Unix time the wallet was first used | `{birthday}`; refused once the wallet's first scan has started. The bitcoin card asks for it when a wallet has none |
| `bitcoin/send` | `{address, sats, fee_rate?}` (`fee_rate` in sat/vB; estimated when omitted) | `{txid, fee_sats, explorer_tx}` |
| `swap/list` | `{}` | `{endpoint_id, window_secs, window_choices, swaps: [...]}`; see [The swap list](#the-swap-list) |
| `swap/offer` | `{peer, btc_sats, usdc, window_secs?}`: the taker chassis's endpoint id, the bitcoin wanted in sats, the USDC offered, and the swap window in seconds (this chassis's default when omitted; refused outside the network's limits) | The new swap, or `{pending: true}` if it takes over 20 seconds (it keeps running; `swap/list` shows the result) |
| `swap/accept` | `{id}` | The swap after locking the bitcoin, or `{pending: true}` as above |
| `swap/request` | `{peer, btc_sats, usdc, window_secs?}`: the maker chassis's endpoint id, the bitcoin given in sats, the USDC escrowed (gross: the taker receives `usdc` minus the 1% swap fee), and the window (this chassis's default when omitted) | The new swap (`requested`); a matching quote is then taken automatically |
| `swap/quote` | `{id}` | The swap after quoting (`quoted`), or `{pending: true}` as above |
| `swap/decline` | `{id}` | The declined swap: an offer (taker) or a request (maker) |

### The swap list

`swap/list` returns:

- `endpoint_id`: this chassis's swap id, to give to the other side.
- `window_secs`: this chassis's default window; `window_choices`: the
  windows the offer form lists.
- `swaps`: each swap's saved record without its secret:

| Group | Fields |
|---|---|
| Identity | `id`, `role` (`maker` or `taker`), `peer` |
| Amounts | `btc_sats`, `usdc_stroops` |
| Timing | `created_at`, `updated_at`, `window`, `reclaim_after`, `refund_after` |
| Chain state | the bitcoin `lock`, `confirmations`, transaction ids (Stellar and bitcoin), the maker's `taker_paid` |
| Quote | a quoted swap's `quote`: its time limit `max_time` and fees `escrow_fee_xlm`, `swap_fee` |
| Checks and answers | the taker's `validation` verdict, the maker's `taker_declined` |
| Presentation | `state`, a human `note`, and `finished` |

### States

Maker states are `request_in` (a request waiting for you), `quoted`,
`lapsed` (the quote wasn't taken), `offered` (which lasts until the maker
redeems, so it covers the taker's lock confirming), `btc_redeemed`,
`reclaiming`, `declined`, `expired` and `done`.
Taker states are `requested`, `incoming`, `declined`, `locked`, `refunding`,
`refunded`, `lost`, `done` and `expired`. `refunding` lasts until the
refund confirms. `lost` means the maker took the bitcoin and the USDC
went back to the maker before the taker claimed it: see
[Staying online](#staying-online).
