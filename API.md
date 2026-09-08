| Method | Path | Purpose |
|---|---|---|
| GET/HEAD | `/` | Landing page listing known apps |
| GET/HEAD | `/stats.json` | Live stats snapshot, including transport byte-rate history |
| GET/HEAD | `/stats-chart.html` | Live chart of transport rates |
| POST | `/import` | Import a document ticket (read or write) under a name |
| POST | `/document/<name>` | Create a brand-new empty document and register it under `name` (optional `listed=0` to keep it off the landing page) |
| POST | `/apps` | Publish an already-imported namespace into the root apps registry |
| POST | `/apps/<name>/delete` | Remove an app from the registry (author-gated) |

**Namespace-scoped**, reachable both as `/documents/<namespace>/<path>` and,
if registered under a name, `/<name>/<path>`:

| Method | Path | Purpose |
|---|---|---|
| POST | `/blob` | Upload content-addressed bytes |
| POST | `/collection` | Create/patch a `{name→hash}` collection (upsert by name or `match_hash`, remove by name or hash) |
| POST | `/doc/<key>` | Point a doc key at an already-stored blob hash |
| POST | `/doc/<key>/delete` | Delete a doc key (author-gated) |
| GET/HEAD | `/neighbors` | Current gossip neighbors for this namespace |
| GET/HEAD | `/ticket` | This sidecar's read ticket, and write ticket if it holds write access |
| GET/HEAD | `/doc?prefix=&inline=&after=&before=&last=` | List/query doc entries |
| GET/HEAD | `/collection/<hash>` | Read a collection's entries |
| GET/HEAD | `/blob/<hash>[/<name>]` | Read raw bytes |
| GET/HEAD | `/` or `/index.html` | Serves the app's `index.html` (via `app.collection`) |
| GET/HEAD | `/<bare-asset-name>` | Any other single-segment asset from `app.collection` (`.css`, `.js`, images, etc.) |
