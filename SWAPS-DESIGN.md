# How swaps are built

This is the implementation behind [SWAPS.md](SWAPS.md): what each piece of
code does, the order things happen in, and why. SWAPS.md says how to use
swaps; this says how they work. Keep it in step with the code: when
`src/swap.rs`, `src/swap_escrow.rs`, `src/swap_htlc.rs` or
`src/bitcoin_rpc.rs` change, change this too.

Function names are given instead of line numbers, so this stays findable
as the files move.


## Contents

- [The idea](#the-idea)
- [The two locks](#the-two-locks)
- [Timing](#timing)
- [Messages](#messages-chassisswap1)
- [The saved record](#the-saved-record) and [States](#states)
- How a swap starts: [direct offer](#how-a-direct-offer-starts) or
  [request and quote](#how-a-request-and-quote-starts)
- [After the bitcoin is locked](#after-the-bitcoin-is-locked) (both ways)
- [The wallet page](#the-wallet-page-wallethtml) and
  [Chain access](#chain-access-bitcoin_rpcrs)
- [Planned: the account-opening swap](#planned-the-account-opening-swap)
- [Design notes and history](#design-notes-and-history): two-way swaps,
  the quote design and its testnet spike
- [Known gaps](#known-gaps)

## The idea

Two chassis trade USDC on Stellar for bitcoin with no one in between. The
**maker** has USDC and wants bitcoin; the **taker** has bitcoin and wants
USDC. Those roles are fixed, but either side can start a swap:

- **Direct offer:** the maker creates and funds the escrow, then offers it
  to a taker, whose owner accepts or declines.
- **Request and quote:** the taker asks; the maker pre-signs one Stellar
  transaction that creates the escrow; the taker's chassis submits it and
  locks its bitcoin.

The trade is an atomic swap: two locks, one on each chain, opened by the
same secret. The maker picks a random 32-byte secret and locks the USDC
to its sha256 hash. The taker locks the bitcoin to the same hash. To take
the bitcoin, the maker has to publish the secret on the bitcoin chain, and
once it's public the taker uses it to take the USDC. Each lock also has a
time after which its owner can take the money back. **If both sides run
this code, each side's funds remain recoverable on every failure path.**
One crash window can leave a bitcoin lock that has to be found and
refunded by hand (see [Known gaps](#known-gaps)). A maker
running modified code can still harm a taker that stays offline from the
maker's redeem until `reclaim_after` (see [Known gaps](#known-gaps)).

| Piece | File | What it does |
|---|---|---|
| Swap protocol and driver | `src/swap.rs` | Messages between the two chassis, the saved record of each swap, and the loop that moves every swap forward |
| Stellar lock | `src/swap_escrow.rs` | A one-off escrow account holding the USDC, built from classic Stellar signers (no smart contract) |
| Bitcoin lock | `src/swap_htlc.rs` | A P2WSH hash time lock script, its per-swap keys, and the transactions that spend it |
| Chain access | `src/bitcoin_rpc.rs` | bitcoind JSON-RPC, directly or through another chassis over iroh |
| Wallet page | `src/pages/wallet.html` | The Swaps card: offer, accept, decline, and each swap's state, rate and next deadline |

## The two locks

### Stellar: the escrow account (`swap_escrow.rs`)

`create_escrow` runs on the maker when it makes a direct offer. It does two
Stellar transactions (a quoted escrow is made in one, see
[The quote's transactions](#the-quotes-transactions)):

1. **Create and fund.** A fresh account E is created from a random key with
   5 XLM (enough reserve for one trustline and four signers, plus fees),
   gets a USDC trustline, and receives the swap's USDC. One transaction,
   signed by the maker and by E's key.
2. **Seal.** E sets every threshold to 2, its own key's weight to 0, and
   adds four signers:

   | Signer | Weight |
   |---|---|
   | The taker's Stellar key | 1 |
   | `HashX(sha256(secret))`: anyone who shows the secret | 1 |
   | Pre-authorized **reclaim** transaction | 2 |
   | Pre-authorized **close** transaction | 2 |

   After this E's own key can't sign anything, and it's thrown away.

Three transactions are fixed at the moment of sealing, by
`escrow_transactions`:

| Transaction | Sequence | Valid from | Does |
|---|---|---|---|
| **buyer** | s+2 | any time | Pays the USDC to the taker. Needs the taker's signature *and* the secret (1 + 1 = 2) |
| **reclaim** | s+2 | `reclaim_after` | Pays the USDC back to the maker. Pre-authorized, so it needs no signature |
| **close** | s+3 | `reclaim_after` | Removes the trustline and merges E into the maker, returning its XLM |

`s` is E's sequence number when it was created. Buyer and reclaim share
s+2, so whichever lands first makes the other invalid forever: the USDC can
go to the taker or back to the maker, never both. Close works after either.
Needing both the taker's key and the secret for the buyer transaction means
someone who reads the secret off bitcoin still can't take the USDC.

If the seal fails after the funding went through, E's key still works, so
`create_escrow` sends everything back to the maker straight away.

The maker sends the three transactions (as base64 envelopes) in the offer.
`redeem_escrow` is the taker signing and submitting the buyer transaction;
`submit_preauthorized` submits reclaim or close.

### Bitcoin: the hash time lock (`swap_htlc.rs`)

The taker pays the bitcoin to a P2WSH output with this script
(`htlc_script`):

```
OP_IF
    OP_SHA256 <hash> OP_EQUALVERIFY <maker key>     redeem: the secret + the maker's signature
OP_ELSE
    <refund_after> OP_CHECKLOCKTIMEVERIFY OP_DROP <taker key>     refund: after the time, the taker
OP_ENDIF
OP_CHECKSIG
```

- **Keys.** Each swap uses its own ECDSA key on each side, `swap_key`,
  derived from the wallet's seed at `m/7700'/<coin>'/<index>'`, where
  `<coin>` is 0 on mainnet and 1 on the test networks. The index is the
  first 31 bits of `sha256("chassis-swap:<swap id>")`. So the recovery words
  plus the swap id are always enough to re-derive it.
- **Time.** `refund_after` is an absolute Unix time, checked against the
  chain's median time past, so it compares directly with the Stellar
  escrow's wall-clock times.
- **Spending.** `spend_htlc` builds the redeem or the refund: one input, one
  output to this wallet, a fee of `fee_rate` × 180 vbytes. The redeem's
  witness is `<signature> <secret> 0x01 <script>`, and the refund's is
  `<signature> <empty> <script>` with the transaction's lock time set to
  `refund_after`. The `0x01` has to be exactly that byte: segwit's
  MINIMALIF rule rejects any other "true", and an earlier version that
  pushed `0x51` was refused by bitcoind.
- **Reading the secret.** `preimage_from_spend` looks at the transaction
  that spent the lock. A redeem has four witness items and the second is the
  secret, which is accepted only if it hashes to the swap's hash. A refund
  has three, so it yields nothing.


## Timing

`W` is the swap window. When it starts depends on how the swap started:

- **Direct offer:** when the maker makes the offer. `swap_offer` sets
  `reclaim_after` = now + W just before it funds the escrow.
- **Quote:** when the taker submits the quote and so creates the escrow,
  not when the maker signed it. Both sides set `reclaim_after` from the
  escrow's creation time on Horizon (`sequence_time`) plus W.

The maker picks W for each offer (`window_secs` on `swap/offer`; a
request carries the taker's); without one it uses
`BOTTOM_UP_SWAP_WINDOW_SECS`, default 6 hours. `swap_window_limits` keeps
it between 6 hours (`SWAP_WINDOW_FLOOR_PUBLIC`; 300 seconds,
`SWAP_WINDOW_MIN`, on regtest) and 48 hours (`SWAP_WINDOW_MAX`), on both
sides. The offer form lists the default plus 6, 12 and 24 hours, within
those limits (`swap_window_choices`).

| Time | Set by | Meaning |
|---|---|---|
| `reclaim_after` = start + W | the maker, in the escrow | Reclaim and close become valid |
| `refund_after` = `reclaim_after` − W/3 | the taker, in the bitcoin script | The taker's refund becomes valid |
| `refund_after` − W/6 | the maker's own rule | After this the maker won't redeem |

Why this order:

- The maker redeems at least W/6 before any refund is possible, so its
  redeem is confirmed (or at least in the mempool) before the taker could
  race it with a refund.
- After the maker's last chance to redeem, the taker still has at least
  W/6 + W/3 = W/2 before `reclaim_after` to claim the USDC.
- The taker won't accept an offer unless at least W/3 is left before
  `refund_after` (`swap_accept`), and an offer still waiting for an answer
  expires on the same rule (`step`, Incoming).

With the default 6 hours: refund after 4 h, the maker's last redeem at 3 h,
and the taker has at least 3 h to claim.

**Median time past.** The refund branch is an absolute, time-based
`CHECKLOCKTIMEVERIFY` on `refund_after`, and the refund transaction's
`nLockTime` is the same. Bitcoin judges it against median time past, the
median of the last 11 block timestamps, which with 10-minute blocks runs
about an hour behind the clock. `taker_watch` waits for bitcoind's
`mediantime` to pass `refund_after`. So the refund becomes valid roughly an
hour late, and only as blocks arrive: on regtest, only if something mines.
The maker's own cutoff uses the clock, so the lag never lets an unmodified
maker redeem later. But a modified maker could redeem during that hour, so
W/3 has to exceed it with room for the taker to claim. That is the 6-hour
floor on public networks. Time was chosen over block height because the
Stellar escrow can only work by time, and the two deadlines must stay
ordered on one clock.

The wallet page repeats these formulas (`swapNext` in `wallet.html`) to
show each swap's next deadline. Change both together.

## Messages (`chassis/swap/1`)

The two chassis talk on their own iroh protocol, `SWAP_ALPN`. Every
message is one connection with one request and one reply (`send_message`,
`SwapProtocol`), JSON, at most 64 KiB, with a 30-second limit.

| Message | From → to | Carries |
|---|---|---|
| `Hello` | maker → taker | Nothing. The reply gives the taker's Stellar account and bitcoin network |
| `Offer` | maker → taker | Swap id, amounts, hash, both Stellar accounts, the maker's bitcoin key, the escrow account and its three transactions, `reclaim_after`, `W`, confirmations needed |
| `Locked` | taker → maker | The lock's txid and output, `refund_after`, the taker's bitcoin key, and the taker's signature over the escrow's buyer transaction (see below) |
| `Redeemed` | maker → taker | The redeem's txid |
| `Declined` | either | The swap id: the taker declines an offer or refuses a quote; the maker declines a request |
| `Request` | taker → maker | Swap id (chosen by the taker), amounts, the taker's Stellar account, bitcoin network, `W`. Sending it is the taker's agreement to those terms |
| `Quote` | maker → taker | The hash, the maker's Stellar account and bitcoin key, the escrow account and its three transactions, and the quote (`QuoteInfo`): the creation transaction, the maker's and the escrow's signatures over it, its time limit and last ledger, and both fees |

Rules for incoming messages (`handle_message`):

- A message about an existing swap is accepted only from that swap's own
  counterparty, and only in the role that would send it.
- Resends are expected and answered `ok` without doing anything twice (an
  `Offer` already on file from the same peer, a `Locked` already recorded).
- An offer is refused if its id is malformed or already used, it's for
  another bitcoin network, it names a different Stellar account for this
  wallet, this chassis already has 20 offers waiting, a key or the hash
  doesn't parse, or the terms don't make sense (zero amounts, more than 6
  confirmations, a window under 300 s).
- **Nothing a peer says is trusted.** An offer is checked on Horizon before
  it's shown, and again at Accept. A `Locked` is recorded, but the maker only
  acts once it sees the lock on bitcoin paying the agreed amount to the
  agreed script. `Redeemed` only changes the note; the taker acts on the
  redeem it finds on bitcoin.

**The outbox.** A message that has to get through is saved in the swap's
record (`outbox`) before it's sent, and `deliver_outbox` sends it until the
other side acknowledges it, so a peer that's asleep or restarting gets it
later. If the peer answers with a refusal, the message is dropped and the
refusal goes in the note.

A send to a chassis that's down waits out the full 30 seconds, so delivery
is kept out of everyone else's way:

- **Never under the swaps lock.** `deliver_outbox` reads the message under
  the lock, lets go of it for the send, then takes it again to record the
  result, clearing the outbox only if it still holds the message that was
  acknowledged (a newer one waits its turn). Other swaps, the owner's
  Offer, Accept and Decline, and incoming messages carry on meanwhile.
- **One task per message.** The driver steps every swap first, then starts a
  task for each pending message, finished swaps included (a `Declined` still
  has to reach the maker). A swap already being sent isn't sent twice at
  once (`deliveries_in_flight`). Offer, Accept and Decline send their
  message straight away the same way.
- **Backing off.** After a failed send, that peer isn't tried again for 30
  seconds, then 60, doubling up to 10 minutes (`peer_backoff`). The wait
  ends as soon as the peer answers or gets in touch on the swap protocol, so
  its messages go out on the next pass. A peer that comes back without
  getting in touch can wait up to 10 minutes for a message; nothing a
  message carries moves money, since both sides act on what the chains show.
- **Notes.** A failed send changes the swap's note only for an `Offer`,
  which is what the swap waits on then. Later messages only keep the peer
  informed, so the note keeps describing the swap's own progress, and the
  failure goes to the log.

## What the taker checks in a direct offer (`validate_escrow`)

When the offer arrives, `offer_timing_problem` refuses it (the maker sees
the refusal in its note) if:
- its window is outside `swap_window_limits` for the taker's network; or
- its `reclaim_after` lies more than `SWAP_OFFER_CLOCK_SLACK` (10 minutes)
  past now plus the window.

Before that check, a maker could set the escrow (and so the taker's
`refund_after`) far beyond the window it stated, locking the taker's
bitcoin for as long as it liked.

Before the owner sees Accept, and again when they click it, the taker
proves from Horizon that only it can take the USDC before `reclaim_after`:

1. It rebuilds the buyer, reclaim and close transactions itself from E's
   current sequence number, the two accounts, the amount and
   `reclaim_after`, and requires the offered ones to be identical, byte for
   byte.
2. E's thresholds are exactly 2/2/2.
3. E's signers are exactly the five expected: E's own key at weight 0, the
   taker's key at 1, the hash at 1, and the hashes of the reclaim and close
   transactions at 2. Nothing more and nothing less.
4. E holds exactly the agreed USDC, and has no sponsorships.
5. The taker's own account exists and has a USDC trustline, so the buyer
   transaction can land.

The verdict is saved as `validation` ("ok" or the reason), and the page
offers Accept only when it's "ok".

## The saved record

Each swap is one JSON file, `swaps/<id>.json` in the wallet directory
(inside `DATA_DIR`), mode 0600. `save_swap` writes a new file and renames
it over the old one, so a crash never leaves half a record. The record
(`SwapRecord`) holds the terms, both sides' keys, the escrow offer, the
times, the lock and every transaction id, the outbox, the taker's
validation verdict and a human `note`. On the maker it also holds
`taker_paid`, `taker_declined` (set by `Declined`, for the page) and the
secret, which `public_view` strips before anything reaches the page.

The swap id is 16 random bytes in hex, chosen by whoever starts the swap:
the maker for a direct offer, the taker for a request. A lock
(`swaps_lock`) makes sure only one thing changes swap records at a time.

## States

| State | Role | Meaning | Finished |
|---|---|---|---|
| `requested` | taker | Asked a maker for a quote; waiting for it | |
| `request_in` | maker | A request waiting for the owner to quote or decline it | |
| `quoted` | maker | Quote sent; waiting for the taker to create the escrow | |
| `lapsed` | maker | The quote's time ran out unused; nothing was escrowed | yes |
| `offered` | maker | Escrow sealed and offered; waiting for the taker's bitcoin | |
| `incoming` | taker | An offer waiting for the owner | |
| `declined` | either | The owner said no: a taker declined an offer (or refused a quote), or a maker declined a request | yes |
| `expired` | either | Ran out of time: a taker's offer was too late to accept safely, its request got no quote, or its quote couldn't be taken; a maker's request went unanswered | yes |
| `locked` | taker | Bitcoin locked; waiting for the maker's redeem | |
| `btc_redeemed` | maker | The maker has the bitcoin; waits for its redeem to confirm and for the escrow to close (a quoted escrow as soon as its USDC is claimed, an offered one after `reclaim_after`) | |
| `reclaiming` | maker | No usable bitcoin came; taking the USDC back | |
| `refunding` | taker | The maker never redeemed; the refund is broadcast, and is replaced with a higher fee until it confirms | |
| `refunded` | taker | The maker never redeemed; bitcoin refunded | yes |
| `done` | either | Taker: USDC claimed. Maker: escrow closed | yes |
| `lost` | taker | The maker redeemed the bitcoin, but the reclaim landed before this chassis claimed the USDC | yes |

The trade itself is over when the taker reaches `done`. The maker's
`btc_redeemed` only waits for its redeem to confirm and to close the escrow
and get its XLM back. An offered escrow's close is valid only after
`reclaim_after`; a quoted escrow's close has no time bound, so it lands as
soon as the taker's claim has used the escrow's turn.

## How a direct offer starts

### Making the offer (`swap_offer`, maker)

1. Check that this chassis has a bitcoind backend, the peer id is valid and
   isn't this chassis.
2. `Hello` to the taker: get its Stellar account and check it's on the same
   bitcoin network.
3. Make the swap id and the secret, set `reclaim_after` = now + W, derive
   the maker's swap key.
4. `create_escrow`: fund and seal E on Stellar.
5. Save the record as `offered` with the `Offer` in the outbox, and try to
   send it.

### Receiving it (`handle_message`, taker)

Check the offer (above), save it as `incoming`, run `validate_escrow`, and
save the verdict. The page shows it under Needs you.

### Accepting (`swap_accept`, taker)

1. Check the escrow again on Horizon.
2. Set `refund_after` = `reclaim_after` − W/3, and refuse (state `expired`)
   if less than W/3 is left before it.
3. Build the script, and **save the refund terms first**, so a crash after
   the bitcoin moves still knows how to get it back.
4. Sign the escrow's buyer transaction with this wallet's Stellar key
   (`taker_claim_signature`). That signature is half of what the claim
   needs; the other half is the secret.
5. Pay `btc_sats` to the script's P2WSH address from the wallet
   (`bitcoin_pay_to_script`), record the lock as `locked`, and send
   `Locked` with the signature.

### Declining (`swap_decline`, taker)

Mark the swap `declined` and send `Declined`. The maker's USDC stays in
the escrow until `reclaim_after`; nothing can release it sooner.

## How a request and quote starts

With a request, the taker asks first and the escrow comes into being only
when the taker submits the maker's quote. The design behind it, and the
testnet spike that proved it, are under
[Design notes and history](#the-quote-design-and-its-spike).

1. **Request** (`swap_request`, taker): the owner enters the maker's swap
   id, the sats to give and the USDC to escrow (gross: the taker receives
   it less the 1% swap fee), and confirms; the chassis
   sends `Request`. That confirmation is the owner's agreement, so a quote
   matching it is taken without asking again.
2. **Quote** (`swap_quote`, maker): the request shows under Needs you; the
   owner clicks Quote. The chassis makes the secret, signs the quote
   (`make_quote`) and sends it at once (any delivery backoff to that peer
   is reset first), because it is good for 30 seconds. `quoted`.
3. **Take** (`take_quote`, taker, a task started the moment the quote
   arrives): check it (`check_quote`, below), add the taker's signature and
   submit it (`submit_quote`), which creates, funds and seals the escrow
   and pays the escrow fee in one transaction; check the escrow on Horizon
   (`validate_quote_escrow`); set `reclaim_after` to the escrow's creation
   time (its `sequence_time`) plus W; lock the bitcoin (`lock_bitcoin`, the
   same as Accept), → `locked`, send `Locked`. A quote that fails the check
   is refused (→ `declined`, `Declined` sent); one that can't be submitted
   or whose escrow doesn't check out → `expired`.
4. **Maker, `quoted`**: when the escrow appears on Horizon, set
   `reclaim_after` from its creation time the same way → `offered`; from
   there the swap runs as any other (see
   [After the bitcoin is locked](#after-the-bitcoin-is-locked)). If it
   hasn't appeared 60 seconds after the quote's time limit → `lapsed`. A `Locked` that arrives while still
   `quoted` is recorded as usual.
5. Requests not quoted, and quotes not received, within 15 minutes →
   `expired`.

**What the taker checks** (`check_quote`), before signing anything: the
fees are within the most it accepts (0.1 XLM escrow fee, 1% swap fee), the
time limit is within the next 90 seconds, the maker's and the escrow's
signatures verify, and, taking only the free values from the quote (the
escrow account, the sequence numbers, the time limit, the last ledger and
the fees), it rebuilds all four transactions with the same builder the
maker uses (`quote_transactions`) and requires the quote's to be exactly
those. Its signature on the quote also pays the escrow fee, so nothing
else may be in it. Unit tests (`quote_check_tests`) refuse a fee too high,
a time limit too far off, a claim paying a stroop less, a reclaim valid
before W, a creation escrowing less (re-signed by the maker), a bad
signature and the wrong amount.

**Competing quotes: at most one per round creates an escrow.** A maker
may have several quotes out at once. Every quote it signs from the same
Stellar sequence number shares the quote's sequence number, so of quotes
made before any is taken, at most one can land; the others fail harmlessly
at Stellar. The maker's next quote starts from its new sequence number.

**First live run** (4950 asking 4949 for 1 USDC for 20,000 sats, regtest
through the mini and Stellar testnet): the request arrived, the quote went
out with 0.1 XLM and 0.01 USDC of fees, 4950 checked it, created the
escrow and locked its bitcoin within seconds, 4949 saw the escrow and moved
to `offered`, and both sides set the same `reclaim_after` from the
escrow's creation time.

**Live runs of the edge cases** (4949 maker, 4950 taker):
- **Competing quotes.** Two requests quoted at once got the same sequence
  number; one escrow was created and its bitcoin locked, the other quote
  never landed (taker `expired`, maker `lapsed`). Two requests from one
  chassis stand in for two takers: on Stellar the contest is the same.
  The first run exposed that the taker held the swaps lock while locking
  one quote's bitcoin, so the second quote waited out its time limit
  (`tx_too_late`) instead of racing; the taker now submits and checks a
  quote without the lock and takes it only to record the result and lock
  the bitcoin.
- **A submit that times out.** With the race real, Horizon held the losing
  submission until the taker's HTTP timeout instead of refusing it. Such a
  quote could still land before its limit, so after a failed submit the
  taker waits until the limit has passed and then looks for the escrow on
  Horizon: there, it carries on (checks it and locks); not there, it gives
  up (`expired`). Notes show Stellar's result codes, not Horizon's JSON
  (`stellar_failure`).
- **A lapsed quote.** The taker was offline when the quote was sent. The
  maker marked it `lapsed` 60 seconds after its limit, with nothing on
  Stellar. When the taker came back, the quote reached it and it refused
  it ("the quote's time limit passed ... seconds ago", `declined`).

## After the bitcoin is locked

Once an accepted offer or a taken quote has locked the bitcoin, both run
the same way: the maker redeems, delivers the taker's claim, and closes
the escrow; the taker claims if the maker didn't, or refunds if the maker
never redeems.

### The maker delivers the claim

The taker shouldn't have to be online to claim its USDC, so it hands the
maker its signature over the buyer transaction in `Locked`. The maker keeps
it only if it verifies against the taker's Stellar key and the buyer
transaction (`claim_signature_valid`). Right after broadcasting its bitcoin
redeem, the maker adds the secret and submits the buyer transaction itself
(`deliver_claim`, `claim_for_taker`). The transaction pays only the taker
and can't be changed, so the signature is no use for anything else.

Before submitting, the maker asks Horizon which escrow transaction has
landed, so it doesn't race a claim the taker already made. Until the claim
has landed (`taker_paid`), every pass in `btc_redeemed` tries again. The
taker can still claim for itself as before; whichever submission lands
first wins, and the other fails harmlessly, because both are the same
transaction. A `Locked` from a chassis built before this has no signature,
and then only the taker claims.

### The driver (`spawn_swap_driver`, `step_swaps`, `step`)

Every 10 seconds the driver takes the next step for every unfinished swap,
one at a time under the swaps lock, by role and state, then sends any
pending messages (see The outbox, above):

**Maker, `offered`** (`maker_watch`):
- No lock reported, and `reclaim_after` has passed → `reclaiming`.
- The lock transaction isn't on bitcoin yet → wait.
- Work out where the lock confirmed: the tip minus its confirmations. The
  search for a spender starts one block before that (in case the tip moved
  between the two calls), and covers only the mempool while the lock is
  unconfirmed. That height is saved as the lock's `from_height`. It comes
  from the chain, not from the taker's `Locked` message.
- The lock is already spent: by a redeem → `btc_redeemed` (for example after
  a restart); by a refund → forget the lock and wait to reclaim.
- The lock doesn't pay exactly `btc_sats` to the agreed script → ignore it.
- Fewer confirmations than agreed (1) → wait.
- Too close to `refund_after` (within W/6) → don't redeem; reclaim after
  `reclaim_after`.
- Otherwise: redeem with the secret, broadcast, → `btc_redeemed`, send
  `Redeemed`.

**Taker, `locked`** (`taker_watch`):
- Look for the transaction spending the lock. A redeem → take the secret
  from it. A refund → `refunded`.
- With the secret, first ask Horizon which of the escrow's two USDC
  transactions has landed (`escrow_outcome`, looking each up by its hash,
  which signatures don't change): the buyer → `done` (the claim landed
  before a crash could record it); the reclaim → `lost`, since the claim can
  never succeed now; neither → sign and submit the buyer transaction →
  `done`.
- Otherwise, once the chain's median time past is past `refund_after`:
  broadcast the refund → `refunding`.

**Taker, `refunding`** (`taker_refunding`): tend the refund
(`tend_spend`, below). Confirmed → `refunded`. If the maker's redeem took
the lock instead, go back to `locked`, where its secret claims the USDC.

**Maker, `btc_redeemed`**: deliver the taker's claim if it hasn't landed
yet, and tend the redeem (`tend_redeem`, `tend_spend`) until it confirms.
On each pass, when the close is valid, check E:
- E already gone → closed.
- E's USDC is 0 (the taker claimed) → submit close → closed.
- E still holds the USDC → leave it. The maker already has the bitcoin, so
  this code never reclaims; the USDC waits for the taker.

A quoted escrow's close is valid as soon as the claim has landed: its only
bound is `min_ledger = last + 1`, long past. Until 2026-11-29 the maker
waited for `reclaim_after` here too, which held the escrow's XLM for the
whole window after a completed swap (swap 324353bd showed it). An offered
escrow's close carries `reclaim_after` as its earliest time, so it still
waits until 30 seconds after `reclaim_after` (Stellar checks the earliest
time against the last ledger's close time, which lags the wall clock, so
submitting right on time got `tx_too_early`; the same margin applies before
reclaiming). Redeem confirmed and E closed → `done`. The note now says when
the redeem has confirmed; it used to keep the last "isn't confirmed yet"
message until `done`.

**Maker, `reclaiming`**: submit reclaim if E still holds USDC, then close →
`done`.

**Bitcoin fee bumps** (`tend_spend`). Each side records its spend of the
lock (`btc_spend`: txid, the address it pays, its fee rate and the tip
height when broadcast) and tends it every pass until it confirms:
- In a block → confirmed.
- In the mempool, no block since it was broadcast → wait.
- In the mempool after a block went by, or gone from bitcoind's view →
  rebuild it paying the same address at `bumped_fee_rate` and broadcast it,
  replacing the earlier version: bitcoind's next-block estimate or 1.25×
  the old rate, whichever is higher, and at least 1 sat/vB more (what a
  replacement must add). The fee never goes past half the locked coins;
  at that cap the spend is rebroadcast as it is.
- Gone, and the lock spent by a transaction paying elsewhere: the other
  side's spend won (`SpentElsewhere`). For the taker that means the maker's
  redeem, whose secret claims the USDC. For the maker it means the taker's
  refund confirmed first, which can only happen with a taker that refunds
  despite a redeem in the mempool and wins a fee race; the swap stays in
  `btc_redeemed` with a note saying so.

Both spends signal replace-by-fee: the redeem with sequence `0xfffffffd`,
and since this change the refund too (it used `0xfffffffe`, which
disables replacement). Below `0xffffffff` the refund's lock time is still
enforced. A swap redeemed before spends were tended has no `btc_spend`,
and its redeem counts as confirmed. Tested against a local regtest node
(`spends_are_replaced_with_a_higher_fee_until_they_confirm`): each spend
went out at 1 sat/vB, was replaced at 2 sat/vB after an empty block, the
mempool dropped the original, and the next block confirmed the
replacement.

**Taker, `incoming`**: expire the offer once it's too late to accept
safely.

## The wallet page (`wallet.html`)

The Swaps card polls `swap/list` every 5 seconds and redraws from it.
- **Surviving the redraw:** the offer form, the take block, the status
  line and whether the Finished fold is open live outside the redraw.
  A refresh is skipped while an input has focus.
- **Sections:**
  - *Needs you* holds `incoming` (an offer: Accept or Decline) and
    `request_in` (a request: Quote or Decline). The taker's `locked` used
    to sit there too, but since the maker delivers the claim there is nothing for
    the owner to do. It now gets a quiet note: the maker hands the USDC
    over, and keeping the chassis on until `reclaim_after` is a backup.
  - Other unfinished swaps come next.
  - Finished ones fold into a `<details>`.
- **Labels:**
  - The page derives a few labels beyond the bare state: `offered` with a
    `lock` reads "their bitcoin is locked - redeeming it", and with
    `taker_declined` "declined by the taker", with only the USDC's return
    time as its deadline.
  - `btc_redeemed` reads "handing over the USDC" or "USDC handed over",
    from `taker_paid`.
- **Window:** the offer form's Advanced fold holds a window picker filled
  from `window_choices`. It is rebuilt only when the choices change, so a
  pick survives the redraw. Every swap row shows its window and
  confirmations.
- **Times** come from the record (`window`, `reclaim_after`,
  `refund_after`) and are formatted in the browser. Notes written by Rust
  carry no raw timestamps.
- **Network picker:** above the cards, Mainnet, Testnet4 or Regtest
  (`WALLET_NETWORKS` in `stellar_network.rs`, each a Stellar and a bitcoin
  network; `network` route, `wallet_network`). A switch saves `DATA_DIR/wallet/network` and
  restarts chassis (`request_network_switch_restart`, which leaves the
  isolation backoff alone); `NETWORK_SWITCHING` refuses wallet calls and
  pay requests in the half second before it exits. The saved choice's
  bitcoin network (`saved_bitcoin_network`) wins over
  `BOTTOM_UP_BITCOIN_NETWORK` in `bitcoin_network`, and swaps saved on the
  other network pause as before. A job whose `BOTTOM_UP_BITCOIN_RPC_URL`
  names a bitcoind on another chain keeps bitcoin off after a switch; the
  picker warns first (`bitcoin_note`) and the bitcoin card gives the
  reason.

## Chain access (`bitcoin_rpc.rs`)

The wallet and swaps see the chain only through a bitcoind
(`bitcoin_backend`): the job's own, or a serving chassis over iroh. Swaps
need one anyway, because finding the transaction that spends the lock
(`BitcoinRpc::spender`) means looking through the mempool and then whole
blocks. Until v15 the wallet fell back to a public Esplora server when the
peer didn't answer. That was removed: an Esplora sync added the chain's
tip to the same saved wallet a bitcoind scan was still filling, after
which the scan's next block never connected ("introduced chain cannot
connect", 4919, 2026-12-07); and the Esplora server learned the wallet's
addresses.

**The wallet keeps its place** (`bitcoin_wallet.rs`). The bitcoin wallet is
BDK's, built in memory from the words' public descriptors. Everything it
learns (addresses handed out, transactions, blocks applied) is staged as a
BDK `ChangeSet`; `BitcoinState::persist` folds each staged change into an
accumulated one and writes it, with the last block applied and whether the
first scan finished, to `bitcoin-<network>.json` in the wallet directory
(whole file then rename, mode 0600, no keys). It runs after every sync,
chunk by chunk during a scan (so a restart mid-scan resumes), and after
handing out an address or sending, whether or not BDK staged anything (a
block with nothing of the wallet's in it can stage nothing, yet moves the
bitcoind tip). At startup `BitcoinState::load` reads
the file only if it is for the same words (by Stellar account id) and
network, and loads it with BDK checking the descriptors match; otherwise
the wallet starts fresh. It also starts fresh when the file holds a block
above the last one bitcoind applied, or was scanned with no bitcoind tip
at all (`mixed_chain`: both mean an Esplora sync, before v16), and when a
block from bitcoind doesn't connect to it during a scan (`synced` resets
and persists the fresh state, so the error isn't repeated forever).

**Birthdays.** The first scan starts from the wallet's birthday
(`first_height_since` on `bitcoin-birthday`). A wallet with none (made
before birthdays were kept) stops with `NeedsBirthday` instead of reading
from block 1, except on regtest; the bitcoin card asks for a date,
pre-filled with the sealed seed file's creation time (`wallet_created_at`),
and `bitcoin/birthday` (`set_bitcoin_birthday`) saves it, refused once a
scan has started. The first block scanned is the first whose median time
past is a day before the birthday (`first_height_since`, a binary search
over `getblock`), joined to genesis (`apply_block_connected_to`). A request
reads for at most 15 s and the page shows the progress (`StillScanning`);
`spawn_bitcoin_scanner` carries an unfinished first scan on in 10 s slices,
holding the seed only until it reaches the tip. Measured on testnet4
through the mini, reading whole blocks: the birthday search took about
40 s, then about 340 blocks to the tip.

**Pacing.** A serving chassis allows each client 6,000 calls a minute
(`rate_limited`). A scan from a birthday on testnet4 or mainnet's small
early blocks went past that and was refused, which, before the Esplora
fallback went, is what sent 4919 to Esplora. Clients now pace themselves
(`pace_calls` in `post_over_iroh`) to `RPC_CLIENT_CALLS_PER_MINUTE`
(5,000), waiting out the minute rather than being refused. The reorg check still runs on the saved last
block, so a chain that changed under it rescans. Measured on the test
chassis: the first look after a restart took 296 s before (about 2,400
blocks read over iroh) and 13 to 16 s after, in fresh processes that
loaded the saved state and caught up on the blocks since.

`BitcoinRpc` has two transports:

- **HTTP:** `BOTTOM_UP_BITCOIN_RPC_URL` with `BOTTOM_UP_BITCOIN_RPC_AUTH_FILE`
  (`user:password`, or bitcoind's `.cookie`). Batches of 50 calls.
- **Iroh:** `BOTTOM_UP_BITCOIN_RPC_PEER` names a chassis that serves a
  bitcoind for the client's network. Requests go over
  `chassis/bitcoin-rpc/2` as `{"network", "request"}`, the request being the
  same JSON-RPC body, each on its own stream of one kept connection per
  serving chassis (`rpc_connection`), in batches of 10 calls, blocks one
  per request with two in flight (`RPC_IROH_IN_FLIGHT`). A serving chassis can serve several
  networks: `BOTTOM_UP_BITCOIN_RPC_SERVE` names a file
  (`parse_serve_file`) with one line per network, giving its bitcoind's
  URL, auth file and access list (`any` or endpoint ids, never left out),
  plus an optional `contact` line that a refusal repeats, with the refused
  chassis's endpoint id, so it knows whom to ask and what to send.
  `note_client` logs each chassis's first request per network, served or
  refused (endpoint id, network and outcome only, never the blocks,
  transactions or outpoints asked about), again if the outcome changes,
  and starts over past `RPC_SERVE_LOGGED_CLIENTS` (4096) records.
  `served_networks` rereads it when its modification time changes, keeping
  the last good version if an edit doesn't parse, so access changes need
  no restart. `serve_rpc_request` finds the named network, checks its access
  list, checks once that the bitcoind reports that chain, rebuilds each
  call (`sanitize_rpc_request`) in the shape chassis's clients send
  (`getblock` at verbosity 0 or 1, never 2; `getrawmempool` as ids;
  extra params dropped; hashes and numbers type-checked), refuses anything
  outside eight read and broadcast methods or more than
  `RPC_SERVE_HEAVY_MAX` (10) block-sized calls a request, counts the
  calls against a per-client limit (`RPC_SERVE_CALLS_PER_PEER_PER_MINUTE`,
  6,000), and forwards the rest with that bitcoind's credentials. The
  reply is read as a stream and refused once it passes `RPC_REPLY_MAX`
  (64 MiB), before parsing (`post_capped`); a review found the earlier
  check ran after the whole reply was parsed, and params passed through
  unchanged, so one batch of decoded blocks could take gigabytes. Version 1 (`chassis/bitcoin-rpc/1`, a
  bare body) is still answered, as a request for the serving chassis's own
  network, so chassis built before version 2 keep working.

  *Connections.* An early version reused one connection, and a client
  stalled for minutes after the serving chassis restarted, so for a while
  each request dialed afresh. That kept every request on the relay: iroh
  starts a connection there and moves it to a direct path once hole
  punching succeeds, which a one-request connection never reaches. Mainnet
  blocks came at about 90 KiB/s. Now one connection per serving chassis is
  kept (`rpc_connections`) and `log_rpc_paths` logs when it goes direct or
  back to the relay. The stall is handled by `rpc_exchange`: a reply must
  start within `RPC_FIRST_BYTE_TIMEOUT` (20 s; the serving chassis answers
  once bitcoind has, in milliseconds), else `post_over_iroh` drops the kept
  connection and sends the request once more on a new one. The rest of the
  reply is read with repeated `read()` calls, refused past `RPC_REPLY_MAX`
  and bounded by `RPC_IROH_TIMEOUT`; not with `read_to_end()`, which from
  noq 1.7 fails with "closed stream" when the first `read()` already
  reached the end of the stream, as it does for any short reply
  (n0-computer/noq#945). Measured from a
  laptop to the mini: direct within seconds, then about 1 to 1.3 MB/s,
  the same as SSH over that path (the mini's uplink is the limit). Four
  block requests in flight gained nothing there and, with replies queued
  behind each other, could trip the first-byte timeout, so it is two.

  *When the peer is away.* `bitcoin_backend` probes a peer
  (`getblockchaininfo`, 8 s, `BITCOIN_PEER_PROBE_TIMEOUT`); if it doesn't
  answer, the lookup fails with "waiting for the bitcoind chassis", which
  the card shows (`LAST_PROBLEM`, so a page answered from the last status
  still says why), and the next look tries again. There's no fallback.
  `install-chassis.sh` sets `BOTTOM_UP_BITCOIN_RPC_PEER` to the mini's
  serving chassis by default.

**Block filters** (`scan_with_filters`). Where the bitcoind keeps BIP 158
filters (`blockfilterindex=1`), a scan reads `RPC_FILTER_CHUNK` (500)
blocks at a time as hashes and filters (`block_hashes`, `block_filters`,
100 calls a request), matches each filter against every script the wallet
watches (`watched_scripts`: addresses handed out plus BDK's lookahead),
fetches whole only the blocks that match (`block`, checked against its
hash), and refreshes the scripts after each, since a payment can move the
lookahead on. The chunk's last block is then applied as a header alone
(`block_header`, an empty block), so the wallet's chain reaches the tip
without the block; every applied block joins the wallet's latest
checkpoint (`apply_scanned_block`). A bitcoind with no index ("Index is
not enabled"), or a serving chassis that refuses `getblockfilter`, marks
that bitcoind (`note_filters_unavailable`) and the scan reads whole blocks
as before, rechecking after `FILTER_RECHECK` (30 minutes). Measured on a
scratch regtest chain served over iroh: 151 blocks with one payment to the
wallet cost 151 filters, one whole block and one header. A filter can match
falsely (about 1 in 784,931 per script), which costs one block, never a
missed payment. The filters come from the same bitcoind as the blocks, so
trust is unchanged: the filter headers aren't checked against other peers.

**Raw bytes over iroh** (`encode_binary_reply`, `decode_reply`). Requests
carry `"binary": true`; a serving chassis that understands it answers with
`CHB1`, the JSON's length, the JSON with each hex result of 1,024
characters or more replaced by `{"chassis_bin": [offset, length]}`, then
the raw bytes. The client restores the hex, so nothing past
`post_over_iroh` changed. Older serving chassis ignore the field and
answer in JSON, which `decode_reply` still reads. Blocks cross the link at
half the size.

**Chosen on the wallet page** (`saved_bitcoind`, `set_bitcoind`). When
the job names no bitcoind, `BitcoinRpc::from_settings` falls back to the
one saved from the Bitcoin card, so the iPhone app, which has no job to
edit, can have one. The card posts `bitcoin/bitcoind` on the wallet
origin (refused from any other origin, as every wallet route is) with
`{"peer"}`, `{"url", "auth"}` or `{"forget": true}`; with no fields it
returns the current choice, its source (`job`, `saved` or `none`) and this
chassis's endpoint id. `set_bitcoind` refuses while the job names one,
refuses this chassis's own id, then tries the choice through
`checked_backend` (the serving chassis answers within
`BITCOIN_PEER_PROBE_TIMEOUT`, the bitcoind reports this wallet's chain)
and saves only on success. The choice goes in the wallet folder as
`bitcoind.json` (`{"kind": "peer", "peer"}` or `{"kind": "url", "url"}`)
and a URL's `user:password` in `bitcoind-auth`, both 0600 and each
replaced in one rename. Every lookup reads the settings afresh, so the
next one uses the new bitcoind. The card shows the choice collapsed under
the balance, with the form to change or forget it, and offers the form
again when a lookup fails.

The calls swaps make: `getblockchaininfo` (tip height and median time
past), `getblockhash` and `getblock` (scanning for the lock's spender),
`gettxspendingprevout` (the lock's spender in the mempool, one call;
`mempool_spender` falls back to reading the whole mempool where it isn't
available), `getrawmempool` and `getrawtransaction` (the wallet's new
mempool transactions, and the lock's confirmations), `estimatesmartfee`,
and `sendrawtransaction` (redeem and refund).

**The mempool** (`BitcoinRpc::mempool`). The wallet used to read the whole
mempool on every sync. Mainnet's held 51,438 transactions when measured
(about 5,100 requests of 10 through a serving chassis, past its 1,200 a
minute limit, and about 35 MB of hex), so a mainnet wallet never finished
a sync. Now it is read at most once a `MEMPOOL_INTERVAL` (60 s) per
backend, only the transactions not seen last time, at most
`MEMPOOL_READ_MAX` (2,000) a pass; the first pass, if there are more than
`MEMPOOL_FIRST_READ_MAX` (1,000), only notes them. The cost: an unconfirmed
payment already in the mempool when the chassis starts isn't shown until
it confirms.

**The wallet page doesn't wait** (`bitcoin_status`). The lookup runs as its
own task, one at a time (`LOOKING`); the request waits
`BITCOIN_STATUS_WAIT` (5 s) and then answers with the last full status
(`LAST_STATUS`, marked `updating`) or the scan's progress
(`SCAN_PROGRESS`), and the lookup carries on. A bitcoind wallet's first
scan is left to the background scanner (`rpc_scan_finished`: scanned and
with a bitcoind tip). Over iroh, scans apply a batch
(10 blocks) at a time instead of `RPC_SYNC_CHUNK` (100), so deadlines and
progress move in smaller steps.

**Planned, not built (may change): a document-based access list.** Today
each served network's access list is a line in the serve file, reread when
the file changes; editing it means being on the serving chassis's
machine. The idea:

- A network's access list can be `doc:<namespace>`, naming a chassis
  document; each allowed chassis is an entry `allow/<endpoint id>`.
- On each incoming connection the serving chassis looks up
  `allow/<peer id>` in its local copy, so adding or removing an entry takes
  effect on the next connection, with no restart.
- The list is edited with the existing document routes, so the chassis API
  doesn't grow. Sharing the document's write ticket lets another chassis
  manage it; read-only holders can see it but not change it.
- Optional: a chassis asks for access by writing `request/<endpoint id>` to
  a separate, publicly writable document, and the operator approves by
  copying it to `allow/`.
- `any` and fixed id lists keep working, per network.

## Planned: the account-opening swap

**Not built.** A third way to start a swap, alongside the direct offer
and request-and-quote, for one job: giving a taker who has bitcoin but no
Stellar account a funded Stellar account. After it, the taker uses
request-and-quote like anyone else. Stellar escrow stays the normal path
because it's cheaper and faster; this flow exists only because a taker
with no account can't pay the escrow fee that request-and-quote needs.

**Fixed size: the taker receives 10 USDC**, in a new account holding
2.5 XLM. Small and fixed, so neither side has much tied up if the other
walks away, and a maker can offer it without judging each request.

**Who it's for.** Only a taker whose Stellar key has no account on
Horizon, once per key. The maker offers it only if its owner turns it on,
with a cap on how many it has open at once.

### Why the bitcoin goes first

The taker has nothing on Stellar to pay an escrow fee with, so the maker
needs another reason to believe the taker will follow through: the
taker's bitcoin, locked and confirmed, before the maker locks anything.

That only works if the **taker picks the secret**. If the maker held it,
as in the other two flows, it could spend the taker's bitcoin and never
create the escrow. So the roles of the hash lock reverse, as in a
textbook atomic swap: whoever moves first holds the secret and gets the
longer timeout.

### Steps

1. **Ask.** The taker asks for an account-opening swap. The maker
   replies with the bitcoin amount to lock ([Pricing](#pricing)), its
   bitcoin key for this swap, and the times. No transaction is signed
   yet.
2. **Lock bitcoin.** The taker picks a random secret and locks the
   bitcoin under its hash, with the usual script (`htlc_script`): the
   secret plus the maker's signature redeems, the taker refunds after
   `refund_after`. It tells the maker the outpoint and the hash.
3. **Escrow.** Once the lock has the agreed confirmations, the maker
   creates and funds the escrow itself, as for a direct offer
   (`create_escrow`), with 10.10 USDC and the extra XLM below. It sends the taker the
   escrow and its transactions.
4. **Claim.** The taker checks the escrow (`validate_escrow`, minus the
   check that the taker's account exists) and submits the payout. That
   puts the secret on the Stellar ledger: a hash signer's "signature" is
   the secret itself.
5. **Redeem.** The maker reads the secret from the payout transaction on
   Horizon (new: today `preimage_from_spend` reads it from bitcoin) and
   redeems the bitcoin.
6. **Close.** The maker closes the escrow as soon as it's claimed, as for
   a quote, and gets the rest of its XLM back.

### The payout creates the account

The payout (the buyer transaction) does, in one transaction:

1. creates the taker's account from the escrow's XLM, with 2.5 XLM: 1 for
   the account's minimum balance, 0.5 for the USDC trustline, and the rest
   for fees and the escrow fee of the taker's first request-and-quote;
2. adds the taker's USDC trustline (the taker signs the payout anyway);
3. pays the taker 10 USDC, and the maker its 0.10 USDC fee (1% of what
   was escrowed, as in the other flows).

It only lands when the swap succeeds, so a failed swap gives the taker
nothing: this is what stops it being a faucet, the reason creating the
account inside a quote was dropped (see
[Quotes](#quotes-fees-time-limit-competing-takers)). The escrow pays the
transaction fees, so the taker needs no XLM to submit it. The maker funds
the escrow with 2.5 XLM more than usual; the bitcoin covers it (below).

### Pricing

The taker receives exactly 10 USDC and 2.5 XLM. The bitcoin they lock
pays for everything the maker spends to deliver that:

```
locked sats = ceil((10.10 USDC + 2.5 XLM in USD) / BTC price in USD * 1e8)
            + redeem fee rate * 180 vbytes
```

- **10.10 USDC** is what the maker escrows: the taker's 10 plus the 1%
  swap fee.
- **2.5 XLM** is valued at the maker's XLM price when it quotes.
- **The maker's redeem fee** is its bitcoin fee rate times the redeem's
  180 vbytes (`spend_htlc`), so after redeeming the maker is left with the
  bitcoin's value of 10.10 USDC and 2.5 XLM. The maker quotes the fee rate
  with some headroom; if fees rise past it before the redeem, the maker
  pays the difference, and if they fall it keeps the spare.
- **The taker's own lock fee** is on top: it's paid to miners from the
  taker's wallet when it locks, not part of the locked amount. The wallet
  shows it next to the locked amount before the taker confirms.

The quote states the locked amount, how it breaks down, and the prices it
used. Prices are the maker's, as in request-and-quote; the taker sees
them and can decline.

### Timing

Reversed from the other flows, because the maker redeems after the taker
claims:

| Time | Meaning |
|---|---|
| `reclaim_after` = escrow creation + W | The maker can reclaim the USDC |
| `reclaim_after` − W/6 | The taker's own rule: it won't claim after this |
| `refund_after` = `reclaim_after` + W/2 | The taker can refund the bitcoin |

After the taker's last chance to claim, the maker has at least W/6 + W/2
to read the secret and get its redeem confirmed before any refund is
possible, which also covers median time past running an hour behind. If
the maker never creates the escrow, the taker refunds after
`refund_after`, losing time and miner fees. The taker's bitcoin is tied
up longer than in the other flows: W after the maker escrows, plus W/2.

### What's new and what's reused

- **New:** the messages and states for this flow in `swap.rs`; the
  reversed timing, here and in the wallet page's `swapNext`; reading the
  secret from Stellar; a payout with the account creation; the maker's
  setting and cap.
- **Reused:** the bitcoin lock and its spends, `create_escrow`,
  `validate_escrow`, closing early, and the wallet approval flow.

### Costs to know

- **Bitcoin miner fees are large next to $10.** The taker pays both: the
  lock's fee from its wallet and the redeem's inside the locked amount.
  At busy times together they can be a large share of the swap. The
  taker sees the full cost before locking.
- **The taker carries an absent maker's risk**: bitcoin tied up until
  `refund_after` if the maker never escrows.
- **The maker must stay online** after the taker claims, to redeem before
  `refund_after`.

## Design notes and history

Background for the flows above: options considered, and the experiments
behind the quote design. The current behavior is described in the
sections above; where these notes differ, those win.

### Two-way swaps: what was built and what wasn't

The roles stay fixed: the USDC side always makes the secret and holds the
lock that expires last, because revealing the secret (by taking the other
side's coins) has to leave the other side time to use it. Here the USDC
side makes the secret, its escrow lasts W, and the bitcoin lock expires at
2W/3. `validate_escrow`, the W/6 redeem cutoff, the `lost` handling and
claim delivery all assume that arrangement. What changed is who can
*start* a swap.

**Built: the bitcoin holder can start one, with a request and quote**
([above](#how-a-request-and-quote-starts)). This began as "Option A", a
request step in front of a normal offer: the bitcoin holder sends
`Request`, the USDC holder runs `swap_offer` with the request's id, and the
bitcoin holder's chassis accepts on its own if the terms match. The quote
replaced that last part: instead of escrowing first and offering, the
maker pre-signs the escrow's creation and the taker submits it, so the
maker's USDC is committed only when the taker takes it, and a decline
costs the maker nothing.

**Not built: the bitcoin side holds the secret** ("Option B"). It would
lock bitcoin first with the longest timeout; the USDC holder escrows with a
shorter one; the bitcoin holder claims the USDC, revealing the secret on
Stellar; the USDC holder reads it from Horizon and redeems. This mirrors
the whole protocol: a different escrow, reading the secret out of a Stellar
transaction's signatures, reversed timing, new bitcoin-side checks and every
recovery path rebuilt. About as much work as the original swaps plus a full
new round of live tests, and its only gain is that the starting side locks
first.

### The quote design and its spike

#### Why

With an offer the maker creates and seals the escrow before the taker has said
anything, so the USDC is committed while the taker decides, stays locked
for the whole window after a decline, and gives the taker a free option
(lock only if the price still suits it). The alternative: the maker signs,
in advance, **one** Stellar transaction that creates, funds and seals the
escrow, and hands its XDR to the taker. The taker submits it, checks the
escrow on Horizon exactly as `validate_escrow` does now, and only then
locks bitcoin. Stellar applies a transaction all or nothing, so it either
produces a correctly sealed escrow or does nothing. The XDR has to name its
taker (an escrow claimable by the secret alone could be claimed by anyone
once the redeem makes the secret public), so it is a firm quote to one
taker, not an order-book listing.

The branch `escrow-xdr-spike` tests this live on Stellar testnet
(`xdr_offer_spike` in `swap_escrow.rs`, run with
`cargo test --release xdr_offer_spike -- --ignored --nocapture`), using
fresh Friendbot accounts. The encoder in `wallet.rs` gained the
`BumpSequence` operation and Stellar's v2 preconditions (`min_seq_num`,
`min_seq_age`, `min_ledger`, `max_ledger`); a transaction that sets none
of them encodes, and hashes, exactly as before.

#### The quote's transactions

The maker reads its own sequence number `m` and the latest ledger `L`, picks
`last = L + k` (the offer's life in ledgers, about 5 seconds each) and an
offer sequence number `n` well above `m`, and signs:

| Transaction | Source, sequence | Conditions | Operations |
|---|---|---|---|
| Offer (creation) | maker, `n` | `min_seq_num = m`; `max_ledger = last` | create E; E's USDC trustline; pay the USDC to E; E bumps its sequence to `last << 32`; E adds the taker (1), the hash (1) and the reclaim and close (2 each) as signers, then sets its own key to 0 and thresholds to 2/2/2 |
| Buyer | E, `(last << 32) + 1` | none | pay the USDC to the taker |
| Reclaim | E, `(last << 32) + 1` | `min_seq_age = W` | pay the USDC back to the maker |
| Close | E, `(last << 32) + 2` | `min_ledger = last + 1` | remove the trustline; merge E into the maker |

The maker signs the offer as itself and as E (E's key is used only for
this signature and then thrown away). The thresholds are set in the last
operation, so the earlier ones still need only E's own signature.

#### Why each condition is there

- **`max_ledger` and the bump target.** A new account starts at sequence
  (creation ledger << 32), which the maker can't know, and the reclaim and
  close are pre-authorized by hash, which covers their sequence numbers. So
  E bumps itself to a fixed value. `max_ledger = last` guarantees E is
  created before ledger `last`, so its starting sequence is below
  `last << 32` and the bump always takes effect. The target can't be higher:
  Stellar refuses to merge an account whose sequence is at or above
  (current ledger << 32) (`op_seq_num_too_far`), so a far-future target
  would make the close impossible for that long.
- **`min_seq_num` on the offer.** Without it the offer would be valid only
  while the maker's sequence is exactly `n - 1`, and any other payment
  from the maker would void it. With it the offer stays valid while the
  maker's sequence is anywhere from `m` up to `n - 1`; applying it sets
  the maker's sequence to `n`.
- **`min_seq_age = W` on the reclaim.** It counts from the moment E's
  sequence last changed, which is the bump in the offer, so the window
  starts when the taker submits, not when the maker signed. The taker
  reads the creation time from Horizon (`sequence_time` on E) and sets the
  bitcoin `refund_after` from it, keeping the [timing](#timing) rules
  unchanged.
- **`min_ledger = last + 1` on the close.** Before that ledger the merge
  would fail, and **a failed pre-authorized transaction still uses up its
  sequence number and its signer**: the close would be gone for good and
  E's XLM stranded. The spike's first run lost one test escrow's 5 XLM that
  way. With the bound, an early close is merely invalid (`tx_too_early`),
  nothing is used up, and it can be retried. The same rule applies to any
  pre-authorized transaction: it must be invalid, never failing, until it
  can succeed.

#### What the spike showed

All live on testnet, W = 60 s, `k` = 30 ledgers:

| Case | Result |
|---|---|
| Reclaim path | The maker made another payment after signing; the taker's submit still created and sealed E, with its sequence exactly `last << 32`. The reclaim was refused right away, then landed 66 s after creation. The close landed once the ledger bound passed. |
| Claim path | The taker claimed with its signature and the secret; the close landed later. |
| Maker cancels | The maker bumped its own sequence to `n`; the taker's submit was then refused. |
| Two offers | Two offers signed from the same `m` (sequences `n1 < n2`): taking the later one voided the earlier. |
| Too late | An offer submitted after ledger `last` was refused. |

The output cut off Stellar's error text for the refused cases, so their
exact result codes weren't recorded.

#### Quotes: fees, time limit, competing takers

Two more tests, `xdr_quote_spike` and `xdr_quote_checks_spike`, turn the
offer into a short-lived **quote** (`sign_quote` and `quote_for` in the
test module). All of the following ran live on testnet.

**Takers already have a Stellar account.** A chassis is assumed to have a
funded Stellar account with a USDC trustline before it swaps. `quote_for`
checks on Horizon and gives no quote, saying why, to a taker with no
account, with no USDC trustline, or with too little XLM above its reserve
for the escrow fee. (Creating the taker's account inside the quote was
tried and dropped: on a failed swap the taker kept the maker's XLM, which
made such quotes a faucet, and a new account couldn't pay the escrow fee.)

**Only the named taker can submit it.** The quote carries an operation
with the taker as source (its escrow-fee payment), or, when it has none,
names the taker as an `extraSigners` precondition. Either way it needs the
taker's signature next to the maker's and E's. Another taker's signature
is rejected before the quote is applied (`op_bad_auth`), so nothing is used
up.

**Two fees** (`QuotePolicy`):

| Fee | Size | Paid | When |
|---|---|---|---|
| Escrow fee | 0.1 XLM per escrow for now (`escrow_fee_xlm`, `ESCROW_FEE_XLM_STROOPS`), refused if below the maker's network fees for the escrow | In XLM, taker to maker, inside the quote | When the escrow is created; the maker keeps it whatever happens next |
| Swap fee | 1% of the USDC (`swap_fee_bps`) | In USDC, out of the escrow: the claim pays the taker 99% and the maker 1% | Only when the taker claims, so only if the swap completes; a reclaim returns everything to the maker |

- **Why split it.** A single fee taken when the escrow is created rewards a
  maker for failing: it could quote, collect, never redeem, and get its
  USDC back after W. Stellar can't tell a taker that never locked from a
  maker that never redeemed, so a creation fee can't be refunded only on
  the maker's fault. Keeping the escrow fee small means a maker that fails
  gains little; the 1% comes only from swaps that complete.
- **Why XLM for the escrow fee.** Every taker with an account has XLM,
  while a bitcoin seller may hold no USDC, so nobody needs USDC up front.
- **The network floor** (`maker_network_fees`): the maker pays the
  creation transaction's fee, and the claim or reclaim and the close are
  paid from E's XLM, which would otherwise come back to it. At 10,000
  stroops an operation that is 13 operations, 0.013 XLM; `fees_for`
  refuses an escrow fee below it.
- **Where the fee should go.** The escrow fee is meant to price the
  maker's USDC sitting idle for up to W: escrowed USDC × an annual rate ×
  W ÷ a year, converted to XLM at the exchange's price, but at least the
  network floor. The spike computed that before the flat fee replaced it
  (at 5% a year: 100 USDC for 6 h is about 0.005 XLM, so the floor;
  1,000 USDC for 24 h about 0.21 XLM; 10,000 USDC for 24 h about 2.1 XLM).
  A flat 0.1 XLM overcharges small swaps and undercharges large ones.

**Bitcoin network fees** are each side's own: the taker's wallet pays the
lock's fee on top of `btc_sats`; the redeem's and the refund's come out of
the locked coins (`spend_htlc`: bitcoind's 2-block estimate × 180 vbytes,
raised by the fee bump while they stay unconfirmed).
So the maker receives `btc_sats` less its redeem fee and should price that
in, and a failed swap costs the taker two bitcoin fees plus the escrow fee.

**30-second limit:** `max_time = signed + 30`, with `max_ledger` 10
ledgers on (only to guarantee the sequence bump). Stellar judges the time
limit by the close time of the ledger the quote would land in, so the
usable window is shorter: quotes submitted at 4–21 s landed; at 22 s, 25 s
and 32 s they were refused (`tx_too_late`). A 30-second quote means
"submit within about 20 seconds"; a quote a person has to click should
last longer.

**Competing takers:** quotes for three takers signed with the same
sequence number. The one submitted first landed; the others were then
refused before inclusion (`tx_bad_seq`, or `tx_too_late` when also past
the limit), so they cost nothing, and only the winner paid the escrow fee.
A maker can quote many takers at once and fill at most one.

**USDC holders buying bitcoin.** The roles stay fixed (the USDC side signs
the quote and holds the secret, the bitcoin side submits it), because the
timing depends on them. Only who starts changes: the USDC holder posts a
bid, sellers answer with their Stellar accounts, the USDC holder sends each
a quote on one shared sequence number, and the first to submit fills it.
The fees can follow who asked for liquidity: a USDC holder's bid can set
the swap fee to 0, or pay the seller through its price.

#### What it would change, and what it wouldn't

- **Better:** the maker's USDC is committed only when the taker submits,
  a decline costs the maker nothing, the taker's free option shrinks to the
  offer's life (`k` ledgers), the taker pays the fee, and the maker can be
  offline when the offer goes out and can cancel with one transaction.
- **Unchanged:** the bitcoin lock, the timing rules, claim delivery and
  the recovery paths. The maker must still be online to redeem, since its
  redeem spends a bitcoin lock that doesn't exist when it signs.
- **Limits:** offers from one maker account share its sequence number,
  so at most one per round can fill (which quotes rely on); a maker
  wanting several escrows open at once needs a small source account per
  offer. A taker can still submit and never lock
  bitcoin, holding the USDC for W at the cost of a fee, as a silent taker
  can today. The close can't land until ledger `last + 1`, so `k` should
  stay short.
- **Two-way swaps:** with the taker submitting the escrow, a bitcoin
  holder that asks for an offer and gets an XDR back is effectively
  starting the swap, which is how requests were built (see
  [Two-way swaps](#two-way-swaps-what-was-built-and-what-wasnt)).

Built as described in [How a request and quote starts](#how-a-request-and-quote-starts):
`make_quote` replaces `create_escrow` for quoted swaps, `Quote` carries the
creation transaction, the taker checks and submits it before checking the
escrow on Horizon, `reclaim_after` comes from E's `sequence_time`, and a
quote never submitted lapses.

## Known gaps

Fixed so far: the maker used to search for the lock's spender from block 0
on every pass; a taker whose claim could no longer land (the reclaim got
there first) retried forever; a taker had to be online to claim; and a
message to an offline peer held up every swap for 30 seconds a pass. All
four are described above. The `Declined` note no longer shows a raw Unix
time; the wallet page shows each unfinished swap's next deadline instead.
The taker now refuses an offer whose escrow runs past its stated window,
and windows too short for median-time-past lag on public networks.
The redeem and refund are now replaced with a higher fee until they
confirm (Bitcoin fee bumps, above).

- **A bitcoind chosen by URL covers one network.** It's saved per wallet
  folder, not per network, so after a network switch the card reports
  that it runs another chain until a matching one is chosen. A serving
  chassis has no such limit.
- **Without a filter index, mainnet scans are bound by the uplink.** A
  bitcoind without `blockfilterindex=1`, or a serving chassis older than
  v17, sends every block whole (about 1.6 MB on mainnet as raw bytes,
  twice that as JSON hex from the older serving chassis) to find
  the few transactions a wallet cares about. At about 1 MB/s from the
  mini, that was 10 to 15 blocks a minute: a two-month-old wallet's first
  scan took about 10 hours. The project's bitcoinds keep the index, so
  this applies to other bitcoinds and to the hours an index takes to
  build. With filters, 4919 scanned about 800 mainnet blocks a minute
  (2026-12-08).
- **The saved wallet state grows with the chain.** BDK keeps a checkpoint
  for every block applied, so `bitcoin-<network>.json` holds one per block
  (about 2,400 on the regtest chain: 185 KB for a wallet with 4
  transactions, 916 KB for one with 1,655). Fine on regtest; on signet it
  would want pruning or a database.
- **The offline-taker risk depends on the maker.** An unmodified maker
  delivers the taker's claim in the same step as its redeem, and never
  reclaims after redeeming, so with it an offline taker loses nothing. But
  the reclaim is pre-authorized, so after `reclaim_after` anyone holding it
  can submit it, and a modified maker could redeem the bitcoin, skip the
  delivery and reclaim. A taker that stays offline from the redeem until
  then can still lose the USDC to such a maker. The remaining fix is a
  watchtower: the taker gives the same signature to an always-on chassis it
  trusts, which submits the claim when it sees the secret on bitcoin.
- **Slow services hold the swaps lock.** A step's Horizon and bitcoind calls
  run under the lock, and can each wait up to 20 seconds when a service is
  slow, holding up other swaps and the owner's actions meanwhile. Fetching
  outside the lock and applying the result under it would fix this.
- **The fee bump waits a whole block.** It raises the fee only after a
  block has gone by without the spend, and only by a quarter (or to the
  next-block estimate). Close to `refund_after` the maker may want to bump
  harder; the bump doesn't yet look at how much time is left.
- **A crash between the lock's broadcast and its save** leaves the taker's
  record with the refund terms but without the lock's txid, so the refund
  has to be found by hand.
- **The swap driver reads the wallet key every 10 seconds** while any swap
  is unfinished. With the key in the login Keychain and a binary the
  Keychain doesn't trust yet, that can mean repeated prompts.
