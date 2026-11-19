# chassis

chassis is a peer-to-peer application runtime written in Rust on
[iroh](https://iroh.computer). Each person runs their own chassis node.
Apps are documents that sync directly between nodes, and a browser talks
to its own node over plain HTTP on localhost. There is no central server
and no accounts.

More at [chassis.engineering](https://chassis.engineering).

## How it works

- **Two primitives.** A *blob* is immutable, content-addressed bytes. A
  *document* is a key/value store whose values point at blobs, and which
  syncs between every node that holds it. Everything else, including apps,
  chat topics and the app registry, is a convention built on those two.
- **An app is a document.** Its `app.collection` key points at a list of
  files (a collection). Changing the site means writing new blobs and
  pointing `app.collection` at a new collection. Every node that holds the
  document picks up the change.
- **Capabilities, not accounts.** Holding a document's write ticket is
  what lets you write it. A node can use every capability it holds, which
  is why chassis listens only on loopback. See [HARDENING.md](HARDENING.md)
  for the trust model.
- **A shared root document** lists running nodes (`presence/`) and
  published apps (`apps/<name>`, each signed by the app's own write key),
  so a new node finds the network and its apps on its own.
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

The installer runs chassis under `launchd` on port 4919 and joins it to
the public chassis network. Open http://localhost:4919/ to see the apps.
Read `install-chassis.sh` first: it explains what access it grants.

Release binaries (v8 on) are signed with a Developer ID certificate
(Team ID `8LZB8WN288`) and notarized by Apple. Check one with
`codesign -dv --verbose=2 bottom_up`. `install-chassis.sh --update`
installs only a binary signed by that team; `--check-update` says
whether a newer release exists.

## Build from source

Needs a recent stable Rust (built with 1.94). Builds on macOS and Linux.

```sh
cargo build --release
DATA_DIR=$PWD/.data-4939 ./target/release/bottom_up
```

The binary is still named `bottom_up`, after the project's first name.
Useful settings, all environment variables:

| Variable | Meaning |
|---|---|
| `DATA_DIR` | Where the node keeps its key, documents and blobs. Defaults to `bottom_up/` in the checkout; set it explicitly, one per node. |
| `BOTTOM_UP_LISTEN` | HTTP listen address. Default `127.0.0.1:4939`. A name is resolved once and every address it resolves to is bound. chassis refuses a non-loopback address (see HARDENING.md). |
| `BOTTOM_UP_ALLOW_NON_LOOPBACK_LISTEN=1` | Allow a non-loopback `BOTTOM_UP_LISTEN`. Only behind a reverse proxy or firewall: the node has no caller authentication. |
| `BOTTOM_UP_ROOT_TICKET` | Ticket for the root document to join. Needed only the first time a `DATA_DIR` starts; `install-chassis.sh` has the public network's. Without it, the node runs on its own. |
| `BOTTOM_UP_APP_ORIGINS=1` | Serve each app from its own `<name>.localhost` origin. Recommended for local installs. |

To join the public network from a source build, a node also needs the
network's relay key in `$DATA_DIR/iroh_api_key.txt`: the network's nodes
connect through an authenticated relay. `install-chassis.sh` contains the
key and writes that file; copy both it and the root ticket from there.

## Writing apps

[API.md](API.md) is the reference: the model, ready-made patterns (a
shared feed, publishing a site, chat), and the full route table. An app
is ordinary HTML, CSS and JavaScript that calls its own node's HTTP API.

## Repository layout

| Path | What |
|---|---|
| `src/` | The node. `main.rs` wires it together; `host.rs` is the HTTP server. |
| `vendor/` | Patched copies of iroh-docs, iroh-gossip and netdev. `vendor/README-patch.md` explains each patch. |
| `install-chassis.sh`, `release/` | The macOS installer and release build. |
| `API.md` | App developer reference. |
| `HARDENING.md` | Trust model and open security issues. |

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option. The patched crates under
`vendor/` keep their own licenses.
