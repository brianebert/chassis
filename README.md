# chassis

chassis is a peer-to-peer application runtime written in Rust on
[iroh](https://iroh.computer). Each person runs their own chassis.
Apps are documents that sync directly between chassis, and a browser talks
to its own chassis over plain HTTP on localhost. There is no central server
and no accounts.

More at [chassis.engineering](https://chassis.engineering).

## How it works

- **Two primitives.** A *blob* is immutable, content-addressed bytes. A
  *document* is a key/value store whose values point at blobs, and which
  syncs between every chassis that holds it. Everything else, including apps,
  chat topics and the app registry, is a convention built on those two.
- **An app is a document.** Its `app.collection` key points at a list of
  files (a collection). Changing the site means writing new blobs and
  pointing `app.collection` at a new collection. Every chassis that holds the
  document picks up the change.
- **Capabilities, not accounts.** Holding a document's write ticket is
  what lets you write it. A chassis can use every capability it holds, for
  whoever reaches its HTTP port, so it listens only on loopback: its
  security boundary is this machine plus the browser-origin controls in
  [HARDENING.md](HARDENING.md#trust-model).
- **Three shared documents** let a new chassis find the network and its
  apps on its own. The root, which only its publishers write, holds the
  publication fee, the app libraries, apps published before v14
  (`grandfathered/<name>`) and the tickets of the other two. Every chassis
  writes those two: the presence document lists running chassis, and
  the publications document lists apps published by paying the fee
  (each entry signed by the app's own write key). See
  [PUBLISHING-DESIGN.md](PUBLISHING-DESIGN.md).
- **Networking is iroh**: QUIC connections with hole punching and relay
  fallback, iroh-gossip for live updates, iroh-docs for document sync and
  iroh-blobs for content.

## Install (macOS, Apple Silicon)

Prebuilt releases are at
[brianebert/chassis-releases](https://github.com/brianebert/chassis-releases):

```sh
curl -fsSL https://github.com/brianebert/chassis-releases/releases/latest/download/chassis-macos.tar.gz -o /tmp/chassis-macos.tar.gz
tar -xzf /tmp/chassis-macos.tar.gz -C /tmp
/tmp/chassis-macos/install-chassis.sh
```

> **What the installer grants.** It joins your chassis to the public
> network with a *read* ticket for the root document, the same ticket
> every installer ships, and it writes a shared, public relay key.
> Through the root, every chassis can write the presence and publications
> documents, so anyone with the installer can add entries to them; only
> the publishers can write the root. See
> [HARDENING.md, trust model #2 and #4](HARDENING.md#trust-model) for what
> that does and doesn't expose, and read `install-chassis.sh` before
> running it.

The installer runs chassis under `launchd` on port 4919. Open
[http://localhost:4919/](http://localhost:4919/) to see the apps.

It asks which money network the wallet, payments and swaps use:
`testnet` (Stellar testnet and bitcoin testnet4, free test money) or
`mainnet` (real money). `--testnet` or `--mainnet` answers in advance;
with no terminal to ask in, as from the `.pkg`, it uses testnet. Updates
never change it. To switch later, use the network picker on the wallet
page (`http://wallet.localhost:<port>/`), which offers Mainnet, Testnet4
and Regtest: chassis saves the choice and restarts on it. Swaps started on the other network pause until you
switch back. See [PAYMENTS.md](PAYMENTS.md#switching-networks).

Release binaries (v8 on) are signed with a Developer ID certificate
(Team ID `8LZB8WN288`) and notarized by Apple. Check one with
`codesign -dv --verbose=2 bottom_up`. `install-chassis.sh --update`
installs only a binary signed by that team; `--check-update` says
whether a newer release exists.

A chassis you started by hand can move onto the installed binary, so
updates reach it, without losing its identity or documents: stop it, then
run `install-chassis.sh --data-dir <its DATA_DIR> <its port>`, adding
`--env BOTTOM_UP_NAME=value` for each extra setting it ran with. The
installer refuses a port something is listening on, and a data directory
another chassis job already uses.

## Quickstart: your first app

With a chassis running (installed above, so on port 4919), this creates a
one-page app on your chassis from a terminal. It stays local until you
publish it as described after the update example. Every step is an ordinary
call to the API in [API.md](API.md).

```sh
CHASSIS=http://127.0.0.1:4919
cd "$(mktemp -d)"    # a scratch directory, so nothing of yours is overwritten

# 1. The chassis is up: prints a JSON stats snapshot.
curl -fsS $CHASSIS/stats.json | head -c 200; echo

# 2. Create a document named "hello". The reply includes its write
#    ticket; this chassis keeps a copy, so you don't need to save it.
curl -fsS -X POST "$CHASSIS/doc?name=hello"; echo

# 3. Upload a page as a blob.
echo '<!doctype html><title>Hello</title><h1>Hello from chassis</h1>' > index.html
curl -fsS --data-binary @index.html $CHASSIS/hello/blob; echo
```

The upload prints `{"hash":"...","size":...}`. Copy the value of
`hash`, put it between the quotes below, then run the remaining steps:

```sh
HASH='paste the hash here'

# 4. Make a collection (a name-to-blob list) holding that one file.
COLLECTION=$(curl -fsS -H 'Content-Type: application/json' \
  -d "{\"upsert\":[{\"name\":\"index.html\",\"hash\":\"$HASH\"}]}" $CHASSIS/hello/collection)

# 5. Point the document's app.collection key at it. That makes it an app.
curl -fsS -H 'Content-Type: application/json' -d "$COLLECTION" $CHASSIS/hello/doc/app.collection; echo
```

6. Open [http://hello.localhost:4919/](http://hello.localhost:4919/)
   (or `http://127.0.0.1:4919/hello/` on a chassis without per-app origins).

To change the page, build the new collection on top of the current one
by passing its hash as `base`. Without `base`, the new collection holds
only the files you upsert, and every other file is dropped:

```sh
# The current collection's hash, from the document's app.collection entry.
curl -fsS "$CHASSIS/hello/doc?prefix=app.collection"; echo
```

Copy that entry's `hash` value into `BASE`:

```sh
BASE='paste the current collection hash here'

# Upload the edited page.
echo '<!doctype html><title>Hello</title><h1>Hello again</h1>' > index.html
curl -fsS --data-binary @index.html $CHASSIS/hello/blob; echo
```

Copy the new blob's `hash` value into `HASH`, then upsert it into a copy
of the current collection and point `app.collection` at that copy:

```sh
HASH='paste the new blob hash here'
COLLECTION=$(curl -fsS -H 'Content-Type: application/json' \
  -d "{\"base\":\"$BASE\",\"upsert\":[{\"name\":\"index.html\",\"hash\":\"$HASH\"}]}" $CHASSIS/hello/collection)

# Point app.collection at the new collection.
curl -fsS -H 'Content-Type: application/json' -d "$COLLECTION" $CHASSIS/hello/doc/app.collection; echo
```

Every chassis holding the document picks up the change. So far that's only
yours. A page's own JavaScript calls the same routes relative to itself;
[API.md](API.md#urls) has the helpers.

To list the app in the network's Published list so other chassis find it,
publish it from your chassis's landing page. Publishing is paid: at least
$0.02 in mainnet USDC from the chassis wallet, for 30 days, and each
update or renewal pays again. Installs start on testnet, so first switch
the wallet to mainnet on the wallet page, open its Stellar account and
fund it with XLM and USDC ([PAYMENTS.md](PAYMENTS.md#opening-a-mainnet-account)); then approve the
payment when the landing page asks. Until then the app works on your
chassis and on any chassis you share its ticket with. How listing works:
[PUBLISHING-DESIGN.md](PUBLISHING-DESIGN.md).

## Build from source

Tested with stable Rust 1.94 (no minimum supported version is set). Builds
on macOS and Linux.

```sh
cargo build --release
DATA_DIR=$PWD/.data-4939 ./target/release/bottom_up
```

The binary is still named `bottom_up`, after the project's first name.
Useful settings, all environment variables:

| Variable | Meaning |
|---|---|
| `DATA_DIR` | Where the chassis keeps its key, documents and blobs. Defaults to `bottom_up/` in the checkout; set it explicitly, one per chassis. |
| `BOTTOM_UP_LISTEN` | HTTP listen address. Default `127.0.0.1:4939`. A name is resolved once and every address it resolves to is bound. chassis refuses a non-loopback address (see [HARDENING.md](HARDENING.md#done)). |
| `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN=1` | Allow a non-loopback `BOTTOM_UP_LISTEN`. Only behind a reverse proxy or firewall: the chassis has no caller authentication. |
| `BOTTOM_UP_ROOT_TICKET` | Ticket for the root document to join. Needed only the first time a `DATA_DIR` starts; `install-chassis.sh` has the public network's. Without it, the chassis runs on its own. |
| `BOTTOM_UP_APP_ORIGINS=1` | Serve each app from its own `<name>.localhost` origin. Recommended for local installs. |
| `BOTTOM_UP_STELLAR_NETWORK` | `testnet` (default) or `mainnet`: the Stellar network for the wallet, payments and swaps, until the owner picks one on the wallet page, which then takes precedence. Mainnet is real money. |
| `BOTTOM_UP_STELLAR_HORIZON_URL` | Another Horizon server for the same network. Default: SDF's. |
| `BOTTOM_UP_CREATE_APP_STELLAR_DESTINATION` | Where create-app sessions are paid, instead of the built-in address for the network. |
| `BOTTOM_UP_BITCOIN_NETWORK` | `mainnet`, `signet`, `testnet4` or `regtest`, until the owner picks a network on the wallet page. Must match the Stellar network: mainnet with mainnet, a test network with testnet. Unset, it follows Stellar: `mainnet` or `testnet4`. |
| `BOTTOM_UP_BITCOIN_RPC_URL`, `BOTTOM_UP_BITCOIN_RPC_AUTH_FILE` | A bitcoind JSON-RPC endpoint and its `user:password` file. Bitcoin needs a bitcoind: this, a peer, or one chosen in the wallet's Bitcoin card when the job sets neither. |
| `BOTTOM_UP_BITCOIN_RPC_PEER`, `BOTTOM_UP_BITCOIN_RPC_SERVE` | Use another chassis's bitcoind over iroh (the installer sets the project's by default; when it doesn't answer, bitcoin waits for it), or serve bitcoinds (one access list per network) to other chassis. See [SWAPS.md](SWAPS.md#bitcoind-over-iroh). |
| `BOTTOM_UP_SWAP_WINDOW_SECS` | Default swap window, in seconds; a maker can pick another per offer. See [SWAPS.md](SWAPS.md#the-bitcoin-wallet) for these settings and their security implications. |

To join the public network from a source build, a chassis needs the root
ticket and the network's relay key, since the network's chassis connect
through an authenticated relay. Both are plain assignments in
`install-chassis.sh` (`ROOT_TICKET="..."` and `IROH_API_KEY="..."`), and
carry the grants described under [Install](#install-macos-apple-silicon).
From the checkout, this copies the two quoted values out of the script:

```sh
export DATA_DIR=$PWD/.data-4939
ROOT_TICKET=$(sed -n 's/^ROOT_TICKET="\(.*\)"$/\1/p' install-chassis.sh)
IROH_API_KEY=$(sed -n 's/^IROH_API_KEY="\(.*\)"$/\1/p' install-chassis.sh)
mkdir -p "$DATA_DIR"
printf '%s\n' "$IROH_API_KEY" > "$DATA_DIR/iroh_api_key.txt" && chmod 600 "$DATA_DIR/iroh_api_key.txt"
BOTTOM_UP_ROOT_TICKET="$ROOT_TICKET" BOTTOM_UP_APP_ORIGINS=1 ./target/release/bottom_up
```

The root ticket is only read the first time a `DATA_DIR` starts.

## Writing apps

[API.md](API.md) is the reference: the terms, the model, how to build
URLs and the full route table. [APP-DATA.md](APP-DATA.md) covers storing
an app's data: what goes in the app's own document, what goes in a
document visitors can write, and how to design keys.
[PAYMENTS.md](PAYMENTS.md) covers charging for something and
the chassis's own wallet. [SWAPS.md](SWAPS.md) covers the wallet's bitcoin
and swapping BTC for USDC with another chassis. An app is ordinary HTML,
CSS and JavaScript that calls its own chassis's HTTP API.

To install one you wrote, use **Import app from files** on the landing
page: pick `index.html` and its other files (by convention `<app>.css`
and `<app>.js`), or the app's folder with `index.html` at its top (files
in subfolders keep their paths, like `assets/logo.png`), and they become
an app under Imported, ready to publish.
The page exists only on a chassis with per-app origins on
(`BOTTOM_UP_APP_ORIGINS=1`), which the installer and the `.pkg` set. A
chassis built from source without it can install an app the way the
[quickstart](#quickstart-your-first-app) does, with `POST /doc` and
`/collection`.

Uploading again under the same name updates that app:

- it keeps its namespace and every other entry in its document (its
  data, its chat document, its prices);
- the files you upload replace its whole file set, so a file you leave
  out is gone from the app;
- only an unpublished app this chassis can write is updated. A published
  app, a read-only import, or a document that isn't an app is refused.

## Repository layout

| Path | What |
|---|---|
| `src/` | chassis itself. `main.rs` wires it together; `host.rs` is the HTTP server. |
| `vendor/` | Patched copies of iroh-docs, iroh-gossip and netdev. [`vendor/README-patch.md`](vendor/README-patch.md) explains each patch. |
| `install-chassis.sh`, `release/` | The macOS installer and release build. |
| [`ios/`](ios/README.md) | A minimal iPhone app that runs a chassis in its own process, for testing chassis on iOS. |
| [`API.md`](API.md) | App developer reference. |
| [`APP-DATA.md`](APP-DATA.md) | Storing an app's data in documents: where it goes, keys, sharing, trust. |
| [`FAUXQL.md`](FAUXQL.md) | fauxql: tables and a subset of SQL on a document (`clients/fauxql/`). |
| [`PAYMENTS.md`](PAYMENTS.md) | Payments and the chassis wallet. |
| [`SWAPS.md`](SWAPS.md) | The wallet's bitcoin, and BTC/USDC swaps between chassis. |
| [`HARDENING.md`](HARDENING.md) | Trust model and open security issues. |

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option. The patched crates under
`vendor/` keep their own licenses.
