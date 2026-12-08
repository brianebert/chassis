use super::*;

#[derive(Serialize, Deserialize)]
pub(crate) struct DocResponse {
    /// Together with the fields below, this is a self-contained "app
    /// ticket" - the same shape `GET /ticket` returns later for anything
    /// registered here. See `TicketResponse` for the full rationale.
    pub(crate) name: String,
    pub(crate) namespace: String,
    pub(crate) read_ticket: String,
    pub(crate) write_ticket: Option<String>,
}

/// Best-effort, local-only read of a doc's self-declared `APP_NAME_KEY`
/// entry - no network fetch, so it only succeeds if the name happened to
/// already sync in alongside whatever else this document already
/// exchanged with peers. Returns `None` (never an error) for anything
/// short of a valid, present, non-empty UTF-8 name, since this is purely a
/// nicer default - a caller with no explicit name falls back to the usual
/// namespace-hash name regardless.
pub(crate) async fn read_self_declared_name(store: &FsStore, doc: &iroh_docs::api::Doc) -> Option<String> {
    let entry = doc
        .get_one(Query::single_latest_per_key().key_exact(APP_NAME_KEY))
        .await
        .ok()??;
    let bytes = store.get_bytes(entry.content_hash()).await.ok()?;
    let name = String::from_utf8(bytes.to_vec()).ok()?;
    (!name.trim().is_empty()).then_some(name)
}

/// Writes a doc's self-declared `APP_NAME_KEY` entry. Called exactly once,
/// right after a brand-new document is created (`handle_doc_request`'s
/// no-ticket branch) - never on import or rename, so two write-capable
/// chassis calling the same doc different local names can't make this
/// value flap. Failure is logged, not propagated - this is a nice-to-have
/// default for future importers, not something the create itself should
/// fail over.
pub(crate) async fn write_self_declared_name(docs: &Docs, doc: &iroh_docs::api::Doc, name: &str) -> Result<()> {
    let author = docs
        .author_default()
        .await
        .context("getting default author for self-declared name")?;
    doc.set_bytes(author, APP_NAME_KEY, name.as_bytes().to_vec())
        .await
        .context("writing self-declared name")?;
    Ok(())
}

/// Spawned once per newly-discovered app (never for a tombstone or a
/// repeat of unchanged content - see `handle_apps_directory_entry`'s `seen`
/// map), independent of that namespace's own on-demand provider live-sync
/// task. Briefly imports and starts sync on the app's own document just
/// long enough to check for a self-declared `TOPICS_WATCH_KEY` marker, then
/// gets out of the way - `docs` multiplexes many concurrent handles onto
/// the same underlying replica safely, so this doesn't compete with
/// whatever `ensure_namespace_syncing` does for the same namespace later.
///
/// If the marker isn't present, this was a one-time, bounded cost: the doc
/// this briefly synced is exactly like any other locally-known-but-unused
/// namespace and gets reclaimed by the normal idle sweep - no different
/// from a document nobody happens to have browsed yet. If it is present,
/// `spawn_topics_watch_once` takes over and keeps the namespace
/// permanently synced from here on, watching its `TOPICS_KEY_PREFIX` for
/// child documents - the same promise `BOTTOM_UP_WATCH_TOPICS`'s hardcoded,
/// manually-kept-in-sync-across-every-chassis namespace list used to make,
/// now discovered automatically from the app's own content instead.
///
/// Deliberately does not attempt to bound how many topics stay
/// individually synced once discovered - `ensure_namespace_syncing` (spawns
/// on first local request) and `spawn_namespace_idle_sweep` (reclaims one
/// after `NAMESPACE_IDLE_TIMEOUT` unused) already give exactly the right
/// invariant: however many topics are actually in current use, no more, no
/// less. A hard "only one synced at a time" cap was considered and
/// rejected: it would tear down a still-open topic the moment a second one
/// is opened (in another tab, or by another user hitting this same
/// chassis), and would thrash on every switch between two topics someone
/// is legitimately going back and forth between - a real regression with
/// no resource saving beyond what the idle timeout already provides.
pub(crate) async fn check_topics_watch_marker(
    store: FsStore,
    endpoint: Endpoint,
    docs: Docs,
    presence_peers: SharedPresencePeers,
    provider: SharedProviderInfo,
    topics_watch: SharedTopicsWatchConfig,
    namespace: String,
    read_ticket: String,
) {
    let Ok(ticket) = DocTicket::from_str(&read_ticket) else {
        return;
    };
    let provider_addrs = ticket.nodes.clone();
    let Ok(doc) = docs.import(ticket).await else {
        return;
    };
    let peers = refreshed_sync_peers(&endpoint, &provider_addrs, Some(&presence_peers)).await;
    if doc.start_sync(peers).await.is_err() {
        return;
    }
    // A single immediate query would race the sync that `start_sync` just
    // kicked off and reliably lose - `key_exists_soon` is this project's
    // own established fix for exactly that (see its doc comment; already
    // used for app/tss shape detection on every fresh import).
    if key_exists_soon(&doc, TOPICS_WATCH_KEY).await.unwrap_or(false) {
        spawn_topics_watch_once(
            &store,
            &endpoint,
            &docs,
            &presence_peers,
            &provider,
            &topics_watch,
            &namespace,
            read_ticket,
        );
    }
}

/// Global, coarse rate limit on `POST /doc` - the one unauthenticated
/// route that lets anyone mint a brand-new iroh-docs document, or import an
/// arbitrary ticket, with no ticket or capability of their own required.
/// Deliberately a single global window, not per-caller: chassis listens
/// only on 127.0.0.1 behind Apache, so every real caller already looks
/// like the same peer here unless `X-Forwarded-For` is parsed and trusted,
/// which isn't worth the added complexity for a first line of defense.
/// Deliberately generous (comfortably covers a real admin burst - e.g.
/// reimporting a dozen topic tickets in a loop after a restart) while still capping sustained abuse to a
/// small fraction of what an unlimited endpoint could otherwise absorb.
pub(crate) const DOC_CREATE_RATE_LIMIT: usize = 30;
pub(crate) const DOC_CREATE_RATE_WINDOW: Duration = Duration::from_secs(60);

pub(crate) fn doc_create_rate_limiter() -> &'static StdMutex<VecDeque<Instant>> {
    static LIMITER: OnceLock<StdMutex<VecDeque<Instant>>> = OnceLock::new();
    LIMITER.get_or_init(|| StdMutex::new(VecDeque::new()))
}

/// Returns true if this call is allowed (and records it against the
/// window), false if the caller should be rejected with 429 before ever
/// touching the docs/blob store.
pub(crate) fn check_doc_create_rate_limit() -> bool {
    let mut recent = doc_create_rate_limiter()
        .lock()
        .expect("doc create rate limiter lock poisoned");
    let now = Instant::now();
    while let Some(&oldest) = recent.front() {
        if now.duration_since(oldest) > DOC_CREATE_RATE_WINDOW {
            recent.pop_front();
        } else {
            break;
        }
    }
    if recent.len() >= DOC_CREATE_RATE_LIMIT {
        false
    } else {
        recent.push_back(now);
        true
    }
}

/// Merged create-or-import entry point for `POST /doc?name=&ticket=&listed=&skip_shape_detection=`,
/// replacing what used to be two separate routes (`/import` and
/// `/document/<name>`). With `ticket`: imports an existing document (read or
/// write capability) under `name`, joining its sync swarm if not already
/// known - the same job `/import` used to do. Without `ticket`: mints a
/// brand-new empty document and registers it under `name` - what
/// `/document/<name>` used to do. Both paths converge immediately after:
/// validate/reserve the name, record it in this chassis's own `ProviderInfo`,
/// spawn its live-sync task, and respond with what was resolved or minted.
/// Parameters are read from the query string, not the body - this is purely
/// a control-plane action with no document content of its own to upload.
pub(crate) async fn handle_doc_request(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    query: &str,
) -> Result<Vec<u8>> {
    let mut requested_name = query_value(query, "name").unwrap_or_default();
    let listed = query_value(query, "listed")
        .map(|value| value != "0")
        .unwrap_or(true);

    let (namespace, read_ticket, write_ticket, skip_hydration) =
        if let Some(raw_ticket) = query_value(query, "ticket") {
            // A ticket pasted from the ticket-button UI may be either kind:
            // a self-describing AppTicket (carries its own name) or a plain
            // DocTicket (no name). Normalize to a DocTicket string either
            // way, since that's what hydrate_doc_index_ticket_into and
            // everything below already expects - AppTicket support is
            // purely additive at this one entry point.
            let app_ticket = AppTicket::from_str(&raw_ticket).ok();
            let ticket = app_ticket
                .as_ref()
                .map(|app| app.clone().into_doc_ticket().to_string())
                .unwrap_or(raw_ticket);
            let app_ticket_name = app_ticket.and_then(|app| app.name);
            // Opt-in: a caller that already knows structurally what it's
            // importing (chat.js, for topics) can skip
            // hydrate_doc_index_ticket_into's app/tss-shape probing
            // outright. Left unset, every ticket still gets probed as
            // before - this only saves the ~9s cost when the caller can
            // already guarantee the answer.
            let skip_shape_detection = query_value(query, "skip_shape_detection").is_some();
            // If this ticket's namespace is already open locally, this is a
            // repeat import of a document already fully known to this
            // process - e.g. a chat topic being re-opened, which chat.js
            // does unconditionally on every click rather than tracking
            // what's already imported. Skip hydrate_doc_index_ticket_into
            // entirely in that case: for a document that will never be
            // app-shaped (a topic), its two key_exists_soon checks always
            // exhaust their full ~4.5s budget each (since the answer "no
            // app.collection" never changes), costing ~9s on every single
            // re-open for no benefit - the namespace's own
            // spawn_provider_live_sync task (started below) already keeps
            // its content fresh independent of this handler.
            let parsed_ticket = DocTicket::from_str(&ticket).context("parsing doc ticket")?;
            let is_write_ticket = matches!(parsed_ticket.capability, Capability::Write(_));
            let already_local = docs
                .open(parsed_ticket.capability.id())
                .await
                .ok()
                .flatten()
                .is_some();
            let namespace = parsed_ticket.capability.id().to_string();
            if !already_local {
                let progress = Arc::new(Mutex::new(ImportProgress::default()));
                hydrate_doc_index_ticket_into(
                    store,
                    endpoint,
                    docs,
                    &ticket,
                    &progress,
                    skip_shape_detection,
                )
                .await?;
            }
            // No explicit name given - prefer the name carried by an
            // AppTicket, if the pasted ticket was one; otherwise fall back
            // to whatever this document declared for itself (see
            // APP_NAME_KEY), if it happened to already sync in, rather than
            // the generic namespace-hash name below. Both are best-effort:
            // a name that hasn't arrived yet just means this import gets
            // today's fallback, same as before.
            if requested_name.trim().is_empty() {
                if let Some(name) = app_ticket_name.filter(|name| !name.trim().is_empty()) {
                    requested_name = name;
                } else if let Ok(Some(doc)) = docs.open(parsed_ticket.capability.id()).await {
                    if let Some(declared) = read_self_declared_name(store, &doc).await {
                        requested_name = declared;
                    }
                }
            }
            let write_ticket = is_write_ticket.then_some(ticket.clone());
            (namespace, ticket, write_ticket, skip_shape_detection)
        } else if let Some(raw_secret) = query_value(query, "secret") {
            // Joins a document purely from its raw write secret - no
            // ticket, no stored address list at all. This is the
            // join-side counterpart to PrivateChatTopicPointer: a generated
            // app reads {namespace, secret} back out of its own document
            // and hands the raw secret here to get back an ordinary
            // DocResponse (including a write ticket), exactly like any
            // other /doc call - it can pass that straight into
            // mountChatTopic. Deliberately no embedded address list to go
            // stale: this fleet's relay-based dialing already resolves a
            // live peer from its endpoint id alone (the same reasoning
            // behind every presence-id-widened ensure_local call in this
            // file), so sync is seeded purely from presence instead of
            // trusting any address that might be months old.
            let secret_bytes = hex::decode(raw_secret.trim()).context("secret is not valid hex")?;
            let secret_array: [u8; 32] = secret_bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("secret must decode to exactly 32 bytes"))?;
            let secret = iroh_docs::NamespaceSecret::from_bytes(&secret_array);
            let namespace_id = secret.id();
            // Always (re-)import with the write capability, even if this
            // namespace is already locally known - confirmed live this
            // matters, not just defensive: a chassis that already discovered
            // this namespace read-only via apps/ (ordinary fleet-wide
            // discovery, unrelated to this feature) stays stuck on
            // "Replica allows read access only" forever if opening it is
            // treated as sufficient. Re-importing the same namespace under a
            // stronger capability upgrades it in place - the same recovery
            // mechanism tss/chat's own self-fetch+reimport already relies on
            // after a restart - rather than erroring or silently staying
            // read-only.
            let doc = docs
                .import_namespace(Capability::Write(secret))
                .await
                .context("importing document from secret")?;
            let presence_addrs: Vec<EndpointAddr> = presence_peers
                .read()
                .expect("presence peers lock poisoned")
                .candidates
                .keys()
                .map(|id| EndpointAddr::new(*id))
                .collect();
            doc.start_sync(refreshed_sync_peers(endpoint, &presence_addrs, Some(presence_peers)).await)
                .await
                .context("starting document sync")?;
            let namespace = namespace_id.to_string();
            let read_ticket = doc
                .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing read ticket")?
                .to_string();
            let write_ticket = doc
                .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing write ticket")?
                .to_string();
            (namespace, read_ticket, Some(write_ticket), true)
        } else {
            // No shape to probe - a document this process just created is
            // trivially empty - so hydration is always skipped outright.
            let doc = docs.create().await.context("creating document")?;
            doc.start_sync(Vec::new())
                .await
                .context("starting document sync")?;
            let read_ticket = doc
                .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing read ticket")?
                .to_string();
            let write_ticket = doc
                .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
                .await
                .context("sharing write ticket")?
                .to_string();
            let namespace = doc.id().to_string();
            let declared_name = if requested_name.trim().is_empty() {
                format!("document-{}", &namespace[..namespace.len().min(12)])
            } else {
                requested_name.trim().to_string()
            };
            if let Err(error) = write_self_declared_name(docs, &doc, &declared_name).await {
                eprintln!("could not write self-declared name for {namespace}: {error:?}");
            }
            (namespace, read_ticket, Some(write_ticket), true)
        };

    let name = if requested_name.trim().is_empty() {
        format!("document-{}", &namespace[..namespace.len().min(12)])
    } else {
        requested_name.trim().to_string()
    };
    if name.contains('/') || RESERVED_DOCUMENT_NAMES.contains(&name.as_str()) {
        anyhow::bail!("document name {name:?} is invalid or reserved");
    }

    // Disambiguate rather than silently colliding: claiming an already-used
    // name for a *different* namespace doesn't error here, it corrupts name
    // resolution for both entries from then on - confirmed live (2026-10
    // chat rekey testing): each keeps reporting its own name when queried
    // directly by namespace, but name-based lookup (resolve_document_name,
    // which requires exactly one match) 404s for both. This has already
    // bitten this project once before for a different code path
    // (topics.watch auto-discovery vs. a same-named app); this is the same
    // bug class in the one place a name is actually assigned, so it's fixed
    // here once rather than wherever it might recur next. A numeric suffix
    // keeps every existing caller's contract intact - e.g. chat-widget.js's
    // own ensureTopic() only ever reads back {namespace, write_ticket} from
    // this response, never the name it asked for - while guaranteeing the
    // name actually assigned still contains the one originally requested.
    let name = {
        let snapshot = provider_snapshot(provider);
        let mut candidate = name.clone();
        let mut suffix = 2u32;
        while snapshot
            .doc_namespace
            .iter()
            .any(|(existing_namespace, doc)| doc.name == candidate && *existing_namespace != namespace)
        {
            candidate = format!("{name}-{suffix}");
            suffix += 1;
        }
        candidate
    };

    update_provider(provider, |p| {
        p.doc_namespace.insert(
            namespace.clone(),
            ProviderDocumentInfo {
                name: name.clone(),
                read_ticket: read_ticket.clone(),
                write_ticket: write_ticket.clone(),
                listed,
            },
        );
    });
    spawn_provider_live_sync(
        store.clone(),
        endpoint.clone(),
        docs.clone(),
        gossip.clone(),
        presence_peers.clone(),
        namespace.clone(),
        read_ticket.clone(),
        skip_hydration,
    );

    serde_json::to_vec(&DocResponse {
        name,
        namespace,
        read_ticket,
        write_ticket,
    })
    .context("encoding doc response")
}

pub(crate) fn query_value(query: &str, key: &str) -> Option<String> {
    form_value(query.as_bytes(), key).ok()
}

pub(crate) fn form_value(body: &[u8], key: &str) -> Result<String> {
    let body = std::str::from_utf8(body).context("form body is not UTF-8")?;
    for pair in body.split('&') {
        let (candidate, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode_form(candidate)? == key {
            return percent_decode_form(value);
        }
    }
    anyhow::bail!("form field {key:?} not found")
}

/// Inverse of `percent_decode_form` - used to safely embed arbitrary text
/// (e.g. a user-typed app name, which may contain spaces, `&`, `=`, `%`,
/// or non-ASCII characters) into an internally-constructed query string
/// destined for `form_value`/`query_value`. Percent-encodes everything but
/// unreserved characters, matching the decode side byte-for-byte.
pub(crate) fn percent_encode_form(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn percent_decode_form(value: &str) -> Result<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut chars = value.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        match byte {
            b'+' => bytes.push(b' '),
            b'%' => {
                let hi = chars.next().context("incomplete percent escape")?;
                let lo = chars.next().context("incomplete percent escape")?;
                let pair = [hi, lo];
                let text = std::str::from_utf8(&pair).context("percent escape is not UTF-8")?;
                bytes.push(u8::from_str_radix(text, 16).context("invalid percent escape")?);
            }
            byte => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).context("decoded form value is not UTF-8")
}

pub(crate) fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(crate) async fn set_collection_hash(
    store: &FsStore,
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    key: &'static str,
    hash: Hash,
) -> Result<()> {
    let size = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading {key} collection blob {hash}"))?
        .len() as u64;
    doc.set_hash(author, key, hash, size)
        .await
        .with_context(|| format!("setting doc entry {key}"))?;
    println!("{key}: {hash} ({size} bytes)");
    Ok(())
}

pub(crate) async fn latest_doc_entry(
    doc: &iroh_docs::api::Doc,
    key: &str,
) -> Result<iroh_docs::Entry> {
    doc.get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying latest doc entry {key}"))?
        .with_context(|| format!("doc entry {key} was not found after save"))
}

/// A delete was refused because the caller's own default author doesn't
/// match the entry's author. Kept as a distinct error type (rather than an
/// anyhow string) so HTTP dispatch can distinguish "not allowed" (403) from
/// any other failure (500) without parsing error text.
#[derive(Debug)]
pub(crate) struct AuthorMismatch {
    pub(crate) key: String,
}

impl std::fmt::Display for AuthorMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "doc entry {} was written by a different author; refusing to delete",
            self.key
        )
    }
}

impl std::error::Error for AuthorMismatch {}

/// The caller's request was malformed (a body that doesn't parse, a hash or
/// namespace that isn't one). Kept as a distinct error type, like
/// `AuthorMismatch`, so HTTP dispatch answers 400 instead of 500.
#[derive(Debug)]
pub(crate) struct BadRequest(pub(crate) String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

/// `.bad_request("parsing X")` in place of `.context("parsing X")` where the
/// value being parsed came from the caller.
pub(crate) trait BadRequestContext<T> {
    fn bad_request(self, what: &str) -> Result<T>;
}

impl<T, E: std::fmt::Display> BadRequestContext<T> for std::result::Result<T, E> {
    fn bad_request(self, what: &str) -> Result<T> {
        self.map_err(|error| anyhow::Error::new(BadRequest(format!("{what}: {error}"))))
    }
}

/// A refusal the caller can act on (400), with `message` as the reason.
pub(crate) fn refused(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(BadRequest(message.into()))
}

/// The HTTP status for a failed request: 403 for a refused delete, 400 for a
/// malformed request, otherwise 500.
pub(crate) fn error_status(error: &anyhow::Error) -> &'static str {
    if error.chain().any(|cause| cause.is::<AuthorMismatch>()) {
        "403 Forbidden"
    } else if error.chain().any(|cause| cause.is::<BadRequest>()) {
        "400 Bad Request"
    } else {
        "500 Internal Server Error"
    }
}

/// Deletes the current entry at `key`, but only if it was written by
/// `author` (this process's own `docs.author_default()`) - "same signer
/// must delete", enforced at chassis-process granularity since that's the
/// only identity bottom_up has today (one persistent default author per
/// DATA_DIR, not per HTTP caller). A key with no current entry is treated
/// as already-gone (idempotent no-op: `Ok(false)`, no `doc.del` call) -
/// deliberately not layered on `latest_doc_entry` above, since that helper
/// turns "not found" into an `Err`, which would break this idempotency.
/// Generic over any key shape - reused by `handle_delete_topic`, and
/// intended for `apps/<name>` deletion once that exists.
pub(crate) async fn delete_doc_entry_as_owner(
    doc: &iroh_docs::api::Doc,
    author: iroh_docs::AuthorId,
    key: &str,
) -> Result<bool> {
    let existing = doc
        .get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying doc entry {key} before delete"))?;
    let Some(entry) = existing else {
        return Ok(false);
    };
    if entry.author() != author {
        return Err(anyhow::Error::new(AuthorMismatch {
            key: key.to_string(),
        }));
    }
    doc.del(author, key.to_string())
        .await
        .with_context(|| format!("deleting doc entry {key}"))?;
    Ok(true)
}

#[cfg(test)]
mod error_status_tests {
    use super::*;

    #[test]
    fn malformed_requests_are_400_refused_deletes_403_and_the_rest_500() {
        let parse: std::result::Result<serde_json::Value, _> = serde_json::from_slice(b"not json");
        let bad = parse.bad_request("parsing request").context("handling request").unwrap_err();
        assert_eq!(error_status(&bad), "400 Bad Request");
        let refused = anyhow::Error::new(AuthorMismatch { key: "k".into() }).context("deleting");
        assert_eq!(error_status(&refused), "403 Forbidden");
        let internal = anyhow::anyhow!("disk full").context("storing blob");
        assert_eq!(error_status(&internal), "500 Internal Server Error");
    }

    #[test]
    fn refusals_are_400() {
        let refusal = refused("the fee is at least 0.02 USDC");
        assert_eq!(error_status(&refusal), "400 Bad Request");
        assert_eq!(refusal.to_string(), "the fee is at least 0.02 USDC");
    }
}

#[cfg(test)]
mod parse_hash_tests {
    use super::*;

    #[test]
    fn malformed_hashes_are_errors_not_panics() {
        for text in ["", "zz", "nothex", &"a".repeat(52), &"g".repeat(64), &"a".repeat(65)] {
            assert!(parse_hash(text).is_err(), "{text:?}");
        }
        let hash = Hash::new(b"x").to_hex().to_string();
        assert_eq!(parse_hash(&hash).unwrap().to_hex().to_string(), hash);
    }
}
