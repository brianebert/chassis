use super::*;

#[derive(Serialize)]
pub(crate) struct HashSizeResponse {
    pub(crate) hash: String,
    pub(crate) size: u64,
}

#[derive(Deserialize)]
pub(crate) struct CollectionUpsertRequest {
    pub(crate) name: String,
    pub(crate) hash: String,
    #[serde(default)]
    pub(crate) match_hash: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct CollectionRemovalRequest {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) hash: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct CollectionPatchRequest {
    #[serde(default)]
    pub(crate) base: Option<String>,
    #[serde(default)]
    pub(crate) upsert: Vec<CollectionUpsertRequest>,
    #[serde(default)]
    pub(crate) remove: Vec<CollectionRemovalRequest>,
}

#[derive(Deserialize)]
pub(crate) struct DocPublishRequest {
    pub(crate) hash: String,
    pub(crate) size: u64,
}

#[derive(Serialize)]
pub(crate) struct DocEntryResponse {
    pub(crate) key: String,
    pub(crate) hash: String,
    pub(crate) size: u64,
    pub(crate) author: String,
    pub(crate) timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct DocDeleteResponse {
    pub(crate) key: String,
    pub(crate) deleted: bool,
}

/// Same payload as iroh-docs' own `DocTicket` (a `Capability` plus the
/// chassis to contact), with one addition: this chassis's locally-registered
/// name for the namespace, if it has one. Implements the same
/// `iroh_tickets::Ticket` trait `DocTicket` does - postcard bytes, then
/// base32-no-padding with a `KIND` prefix - just under its own `"app"`
/// prefix rather than `"doc"`, so an `AppTicket` string can never collide
/// with or be mistaken for a plain `DocTicket` string. That lets a single
/// copy-pasted string carry a name, instead of the caller needing a
/// separate JSON wrapper around a nameless ticket. Anything already holding
/// or emitting a bare `DocTicket` string keeps working unchanged - importing
/// always tries `AppTicket` first and falls back to plain `DocTicket`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct AppTicket {
    pub(crate) name: Option<String>,
    pub(crate) capability: Capability,
    pub(crate) nodes: Vec<EndpointAddr>,
}

/// Wire format for `AppTicket`, mirroring `DocTicket`'s own single-variant
/// enum (forces postcard to add a discriminator byte, leaving room for a
/// future second variant without breaking already-issued tickets).
#[derive(Serialize, Deserialize)]
pub(crate) enum AppTicketWireFormat {
    Variant0(AppTicket),
}

impl Ticket for AppTicket {
    const KIND: &'static str = "app";

    fn encode_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(&AppTicketWireFormat::Variant0(self.clone()))
            .expect("postcard serialization failed")
    }

    fn decode_bytes(bytes: &[u8]) -> Result<Self, TicketParseError> {
        let AppTicketWireFormat::Variant0(res) = postcard::from_bytes(bytes)?;
        Ok(res)
    }
}

impl FromStr for AppTicket {
    type Err = TicketParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ticket::decode_string(s)
    }
}

impl std::fmt::Display for AppTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", Ticket::encode_string(self))
    }
}

impl AppTicket {
    pub(crate) fn from_doc_ticket(ticket: &DocTicket, name: Option<String>) -> Self {
        Self {
            name,
            capability: ticket.capability.clone(),
            nodes: ticket.nodes.clone(),
        }
    }

    pub(crate) fn into_doc_ticket(self) -> DocTicket {
        DocTicket {
            capability: self.capability,
            nodes: self.nodes,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TicketResponse {
    /// This chassis's own name for the namespace, if it has one - i.e. an
    /// entry exists for it in `ProviderInfo` (via `/doc` create/import, or
    /// discovered through the apps/topics directory watchers). `None` for a
    /// namespace only ever reached directly (`/documents/<ns>/ticket`)
    /// without ever being locally registered under a name. Together with
    /// `namespace` and the ticket fields below, this response is a
    /// self-contained "app ticket" - portable and safe to hand to
    /// `POST /doc?name=&ticket=` later, on this chassis or any other, to
    /// rebind the same name to the same document. Chassis never persists
    /// this itself; storing (or not, for an ephemeral app) is entirely the
    /// caller's call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) namespace: String,
    pub(crate) read_ticket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) write_ticket: Option<String>,
    /// This chassis's own author id - the `author` on every entry it
    /// writes, in any document - so a page can tell its own entries apart
    /// before writing anything. Owner requests only, like `write_ticket`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author: Option<String>,
}

/// Generic, app-agnostic blob store: any writer with a namespace's write ticket
/// can add content-addressed bytes, independent of what document/app it's for.
pub(crate) async fn handle_generic_blob_upload(store: &FsStore, body: &[u8]) -> Result<Vec<u8>> {
    let hash = add_raw_blob(store, Bytes::copy_from_slice(body), "generic blob").await?;
    serde_json::to_vec(&HashSizeResponse {
        hash: hash.to_string(),
        size: body.len() as u64,
    })
    .context("encoding blob response")
}

/// Generic collection patch: upserts/removals by name, or by `match_hash` when a
/// caller needs to replace one specific instance of a name (e.g. a rename).
/// tss's page-tree client builds each level of its page tree - and its flat
/// page-name index - out of exactly this primitive, client-side.
pub(crate) async fn handle_generic_collection_patch(store: &FsStore, body: &[u8]) -> Result<Vec<u8>> {
    let request: CollectionPatchRequest =
        serde_json::from_slice(body).bad_request("parsing collection patch request")?;
    let current = match &request.base {
        Some(hash) => {
            let hash = parse_hash(hash).bad_request("parsing base collection hash")?;
            load_collection(store, hash, "base").await?
        }
        None => Collection::default(),
    };
    let upserts = request
        .upsert
        .iter()
        .map(|entry| {
            let hash = parse_hash(&entry.hash).bad_request("parsing upsert hash")?;
            let match_hash = entry
                .match_hash
                .as_deref()
                .map(parse_hash)
                .transpose()
                .bad_request("parsing upsert match_hash")?;
            Ok((entry.name.clone(), hash, match_hash))
        })
        .collect::<Result<Vec<(String, Hash, Option<Hash>)>>>()?;
    let removals = request
        .remove
        .iter()
        .map(|entry| {
            let hash = entry
                .hash
                .as_deref()
                .map(parse_hash)
                .transpose()
                .bad_request("parsing removal hash")?;
            Ok((entry.name.clone(), hash))
        })
        .collect::<Result<Vec<(Option<String>, Option<Hash>)>>>()?;

    let mut next = Collection::default();
    let mut applied = vec![false; upserts.len()];
    for (name, hash) in collection_entries(&current) {
        let removed = removals.iter().any(|(remove_name, remove_hash)| {
            remove_name.as_deref() == Some(name.as_str()) || *remove_hash == Some(hash)
        });
        if removed {
            continue;
        }
        let replacement =
            upserts
                .iter()
                .enumerate()
                .find(|(_, (upsert_name, _, match_hash))| match match_hash {
                    Some(expected) => *expected == hash,
                    None => *upsert_name == name,
                });
        if let Some((index, (_, new_hash, _))) = replacement {
            next.push(name, *new_hash);
            applied[index] = true;
        } else {
            next.push(name, hash);
        }
    }
    for (index, (name, hash, _)) in upserts.iter().enumerate() {
        if !applied[index] {
            next.push(name.clone(), *hash);
        }
    }
    let hash = store_collection_hash(store, next, "generic").await?;
    let size = store
        .get_bytes(hash)
        .await
        .context("reading patched collection size")?
        .len() as u64;
    serde_json::to_vec(&HashSizeResponse {
        hash: hash.to_string(),
        size,
    })
    .context("encoding collection response")
}

/// Generic doc-key publish: point `key` at an already-stored blob hash. Works for
/// any key string, not just the tss app's three fixed collection keys.
pub(crate) async fn handle_generic_doc_publish(
    store: &FsStore,
    docs: &Docs,
    namespace_text: &str,
    key: &str,
    body: &[u8],
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let request: DocPublishRequest =
        serde_json::from_slice(body).bad_request("parsing doc publish request")?;
    let hash = parse_hash(&request.hash).bad_request("parsing publish hash")?;
    let actual_size = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading blob {hash} for publish"))?
        .len() as u64;
    if actual_size != request.size {
        anyhow::bail!(
            "publish size mismatch for {hash}: request said {}, blob is {actual_size}",
            request.size
        );
    }
    set_doc_hash(store, &doc, author, key, hash).await?;
    let entry = latest_doc_entry(&doc, key).await?;
    serde_json::to_vec(&DocEntryResponse {
        key: key.to_string(),
        hash: entry.content_hash().to_string(),
        size: entry.content_len(),
        author: entry.author().to_string(),
        timestamp: entry.timestamp(),
        content: None,
    })
    .context("encoding doc publish response")
}

/// Generic doc delete: removes the current entry at `key`, but only if this
/// process's own default author wrote it (see `delete_doc_entry_as_owner`).
/// Mirrors `handle_generic_doc_publish` so any app built on the generic
/// `/doc/<key>` surface gets author-gated deletion for free, not just chat.
pub(crate) async fn handle_generic_doc_delete(
    docs: &Docs,
    namespace_text: &str,
    key: &str,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let deleted = delete_doc_entry_as_owner(&doc, author, key).await?;
    serde_json::to_vec(&DocDeleteResponse {
        key: key.to_string(),
        deleted,
    })
    .context("encoding doc delete response")
}

/// Generic doc read: list current entries under a key prefix. This is the read
/// path a blob-tree app (tss) doesn't need, since it already has `/collection/<hash>`
/// to walk, but an append-only app (e.g. chat, keyed by `msg/<author>/<seq>`)
/// has no collection to walk and needs to ask the doc directly.
///
/// `inline`, when set, fetches (with fetch-on-miss) and embeds each entry's
/// content as UTF-8 text, so a caller with many small entries (e.g. a chat
/// history) can load them in one round trip instead of one-per-entry. Binary
/// or oversized-for-a-single-listing content just omits `content` rather than
/// failing the whole response.
/// Shares a fresh ticket for an already-imported namespace, addressed at
/// this process's own current endpoint - unlike `ProviderInfo`'s stored
/// `read_ticket`/`write_ticket`, which are just whatever ticket string was
/// passed in at import time and keep pointing at whichever peer originally
/// shared it, even after that peer goes offline. Useful for handing out a
/// namespace to a new peer once the original sharer may no longer be
/// reachable. `write_ticket` is only present if this process itself holds
/// write access.
#[derive(Serialize)]
pub(crate) struct NeighborsResponse {
    pub(crate) namespace: String,
    /// The chassis answering: whose neighbors these are.
    pub(crate) endpoint_id: String,
    pub(crate) neighbors: Vec<String>,
}

// iroh-docs never exposes a live "who are my current neighbors" query for a
// namespace it's syncing - it only forwards NeighborUp/NeighborDown as
// one-shot LiveEvents, which main.rs just logs (see the `provider live sync
// neighbor up/down` lines). But iroh-docs drives its own gossip membership
// through the *same* `Gossip` actor chassis itself constructs and hands it a
// clone of - subscribing to that namespace's topic a second time here is
// pure fan-out (iroh-gossip's net.rs actor keys its per-topic swarm state by
// TopicId and immediately replays every currently-active neighbor to any new
// subscriber), so this neither disturbs nor duplicates the sync iroh-docs is
// already doing.
//
// A fresh GossipReceiver's own `neighbors()` only reflects what's actually
// been polled off its event stream so far (see api.rs's GossipReceiver -
// `neighbors` is populated inside `poll_next`, not at subscribe time), so the
// currently-active neighbors iroh-gossip just replayed into our queue sit
// unread until we actually poll for them. Draining with a short idle timeout
// (rather than `joined()`, which would hang forever if we're isolated - the
// exact case this endpoint exists to reveal) lets that seed burst land
// before we read the result back out.
pub(crate) async fn current_gossip_neighbors(
    gossip: &Gossip,
    namespace: iroh_docs::NamespaceId,
) -> Result<Vec<EndpointId>> {
    let topic_id = TopicId::from(namespace.to_bytes());
    let mut topic = gossip
        .subscribe(topic_id, Vec::new())
        .await
        .context("subscribing to gossip topic for neighbor query")?;
    while (timeout(Duration::from_millis(300), topic.next()).await).is_ok_and(|item| item.is_some())
    {
        // Keep draining: each of these is either the initial replay of
        // already-active neighbors or a genuine live event that arrived
        // while we were listening - both correctly update `topic.neighbors()`
        // as a side effect of being polled. Stop once nothing new shows up
        // within the timeout, which is as close to "caught up" as a purely
        // local, no-network-I/O event replay gets.
    }
    Ok(topic.neighbors().collect())
}

pub(crate) async fn handle_generic_neighbors(gossip: &Gossip, endpoint_id: EndpointId, namespace_text: &str) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let neighbors = current_gossip_neighbors(gossip, namespace)
        .await?
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    serde_json::to_vec_pretty(&NeighborsResponse {
        namespace: namespace.to_string(),
        endpoint_id: endpoint_id.to_string(),
        neighbors,
    })
    .context("encoding neighbors response")
}

pub(crate) async fn handle_generic_ticket(
    docs: &Docs,
    provider: &SharedProviderInfo,
    namespace_text: &str,
    include_write: bool,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let name = provider_snapshot(provider)
        .doc_namespace
        .get(namespace_text)
        .map(|doc| doc.name.clone());
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing read ticket")?;
    // Whether this process can produce a write ticket is a property of the
    // doc's own capability (baked in when this replica was originally
    // created or imported), not of ProviderInfo - which is just this
    // process's own bookkeeping of what it has been told about, and starts
    // empty on every restart. Attempting the share and treating failure as
    // "read-only" (rather than trusting a caller-supplied can_write flag
    // sourced from ProviderInfo) means a write-capable replica's ticket
    // stays recoverable even if ProviderInfo doesn't yet know about it.
    // Left out unless the caller is the owner (see the /ticket route).
    let write_ticket = if include_write {
        doc.share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
            .await
            .ok()
            .map(|ticket| AppTicket::from_doc_ticket(&ticket, name.clone()).to_string())
    } else {
        None
    };
    let read_ticket = AppTicket::from_doc_ticket(&read_ticket, name.clone()).to_string();
    let author = if include_write {
        docs.author_default().await.ok().map(|author| author.to_string())
    } else {
        None
    };
    serde_json::to_vec_pretty(&TicketResponse {
        name,
        namespace: namespace.to_string(),
        read_ticket,
        write_ticket,
        author,
    })
    .context("encoding ticket response")
}

#[derive(Deserialize)]
pub(crate) struct PublishAppRequest {
    pub(crate) namespace: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// Taken literally, not merged with any prior entry - republishing
    /// without this field clears a previously-set description. Callers
    /// that want to preserve an existing description on an unrelated
    /// republish must resend it explicitly.
    #[serde(default)]
    pub(crate) description: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct PublishAppResponse {
    pub(crate) name: String,
    pub(crate) namespace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// Best-effort scan of the root document's `apps/` prefix for a *different*
/// key already publishing `namespace` - nothing about the key-value model
/// stops the same namespace being claimed under two names (unlike the same
/// name being claimed by two namespaces, which the doc's own CRDT resolution
/// already makes structurally impossible: `apps/<name>` is one key, so it
/// can only ever have one current value). Both proof verification and this
/// scan are keyed on already-authenticated `AppsDirectoryEntry` values, so a
/// forged claim can't trigger a false collision. Deliberately local-only -
/// it reads from `store` without forcing a fetch for anything not already
/// hydrated, since this chassis's own apps/ directory watch normally keeps
/// every live entry local already, and a publish shouldn't block on a
/// network round-trip for a courtesy check. That makes this a good-faith
/// guard against accidental aliasing, not an authoritative fleet-wide
/// guarantee - true uniqueness in an eventually-consistent P2P store would
/// need real coordination, which is out of scope here.
pub(crate) async fn find_other_name_for_namespace(
    store: &FsStore,
    root_doc: &iroh_docs::api::Doc,
    namespace: iroh_docs::NamespaceId,
    name: &str,
) -> Result<Option<String>> {
    let entries = root_doc
        .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
        .await
        .context("listing apps directory entries")?;
    tokio::pin!(entries);
    while let Some(entry) = entries.next().await {
        let entry = entry.context("reading apps directory entry")?;
        if entry.content_len() == 0 {
            continue; // tombstone
        }
        let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
            continue; // not locally hydrated - best-effort, skip rather than fetch
        };
        let Ok(existing) = serde_json::from_slice::<AppsDirectoryEntry>(&bytes) else {
            continue;
        };
        if existing.namespace == namespace.to_string() && existing.name != name {
            return Ok(Some(existing.name));
        }
    }
    Ok(None)
}

/// Publishes `apps/<name>` on the root document, proving this chassis holds
/// write access to `namespace` without ever putting that write secret on
/// the wire: it looks the namespace up in what this process already knows
/// locally (via `provider`, populated by prior `/doc` import-or-create calls), and
/// if that entry has a write ticket, signs `namespace`'s own bytes with the
/// secret extracted from it. The signature (`proof`) is what gets published,
/// never the secret or the write ticket itself.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_publish_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    local: Option<&LocalRequest>,
    body: &[u8],
) -> Result<Vec<u8>> {
    let root_namespace =
        root_namespace.context("no root document configured (BOTTOM_UP_ROOT_TICKET not set)")?;
    // A root with a publications document is written only by its
    // publishers: publishing is paid and recorded there instead.
    if root_has_publications(docs, root_namespace).await {
        return handle_paid_publish(store, endpoint, docs, gossip, presence_peers, provider, local, body).await;
    }
    let request: PublishAppRequest =
        serde_json::from_slice(body).bad_request("parsing publish-app request")?;
    let namespace = iroh_docs::NamespaceId::from_str(&request.namespace)
        .bad_request("parsing app namespace")?;

    let snapshot = provider_snapshot(provider);
    let app_info = snapshot
        .doc_namespace
        .get(&namespace.to_string())
        .context("namespace is not known locally on this chassis; create or import it via /doc first")?;
    let write_ticket_text = app_info
        .write_ticket
        .as_ref()
        .context("this chassis does not hold write access to that namespace")?;
    let Capability::Write(secret) = DocTicket::from_str(write_ticket_text)
        .context("parsing stored write ticket")?
        .capability
    else {
        anyhow::bail!("stored ticket for {namespace} is not a write ticket");
    };
    let name = request.name.unwrap_or_else(|| app_info.name.clone());
    if name.is_empty() || name.contains('/') {
        anyhow::bail!("app name must be non-empty and must not contain '/'");
    }
    let root_doc = docs
        .open(root_namespace)
        .await?
        .context("root document is not local")?;
    if let Some(other_name) = find_other_name_for_namespace(store, &root_doc, namespace, &name).await? {
        anyhow::bail!(
            "namespace {namespace} is already published as {other_name:?}; publish under that name instead, or delete it first"
        );
    }
    let proof = secret.sign(&apps_proof_message(&name, namespace));

    // Deliberately not app_info.read_ticket: that field only records
    // whichever ticket string this chassis was most recently imported via
    // /doc with for this namespace, which can itself be a write ticket
    // (e.g. after recovering this chassis's own write access via /doc). The
    // apps/ directory is broadly readable by design, so what gets published
    // here must be a freshly-minted, genuinely read-only share regardless of
    // what this process happens to have cached - reusing app_info.read_ticket
    // previously let a write ticket leak into the directory disguised as a
    // read-only pointer.
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    let read_ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing app read ticket")?
        .to_string();

    let entry = AppsDirectoryEntry {
        name: name.clone(),
        namespace: namespace.to_string(),
        read_ticket,
        proof: hex::encode(proof.to_bytes()),
        description: request.description.clone(),
        order: None,
    };
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    root_doc
        .set_bytes(
            author,
            format!("{APPS_KEY_PREFIX}{name}"),
            serde_json::to_vec(&entry).context("encoding apps directory entry")?,
        )
        .await
        .context("publishing apps directory entry")?;

    // Best-effort, fired right here rather than from create-app's own
    // publish flow - confirmed live that calling this any earlier (e.g.
    // from inside create-app, when the app has only ever reached this
    // chassis's own Imported state) fails validation every time, since
    // nothing has published it to `apps/` yet at that point. Here, the app
    // genuinely is published - this call's own write above already landed -
    // so `is_published_app`'s check against `apps/` can actually succeed.
    // Applies to any app published this way, not just create-app's own
    // generated ones - a deliberate generalization, not scope creep: there
    // was never a reason to restrict "get offered a chat topic on publish"
    // to one particular path that produces published apps.
    if let Err(error) = request_chat_topic_registration(
        store,
        endpoint,
        docs,
        gossip,
        presence_peers,
        provider,
        namespace,
        &name,
    )
    .await
    {
        eprintln!("publish {name:?}: could not request a chat topic: {error:?}");
    }

    serde_json::to_vec(&PublishAppResponse {
        name,
        namespace: namespace.to_string(),
        description: request.description,
    })
    .context("encoding publish-app response")
}

#[derive(Serialize)]
pub(crate) struct DeleteAppResponse {
    pub(crate) name: String,
    pub(crate) deleted: bool,
}

/// Deletes `apps/<name>` from the root document - only the same author that
/// published the entry can remove it (`delete_doc_entry_as_owner`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_delete_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    name: &str,
) -> Result<Vec<u8>> {
    let root_namespace =
        root_namespace.context("no root document configured (BOTTOM_UP_ROOT_TICKET not set)")?;
    if name.is_empty() {
        anyhow::bail!("app name must not be empty");
    }
    if root_has_publications(docs, root_namespace).await {
        let deleted = handle_paid_withdraw(docs, provider, name).await?;
        if deleted {
            if let Err(error) =
                request_chat_topic_removal(store, endpoint, docs, gossip, presence_peers, provider, name).await
            {
                eprintln!("withdraw {name:?}: could not request a chat topic removal: {error:?}");
            }
        }
        return serde_json::to_vec(&DeleteAppResponse { name: name.to_string(), deleted })
            .context("encoding delete-app response");
    }
    let root_doc = docs
        .open(root_namespace)
        .await?
        .context("root document is not local")?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;
    let deleted =
        delete_doc_entry_as_owner(&root_doc, author, &format!("{APPS_KEY_PREFIX}{name}")).await?;
    // Best-effort, fired right here (mirroring handle_publish_app's own
    // call site) rather than anywhere earlier - the tombstone write above
    // has already landed, so a removal request posted now is guaranteed to
    // find the app genuinely unpublished when the watcher processes it.
    // Only on an actual deletion: a no-op call (name was already gone)
    // shouldn't spam a removal request for a topic that was never touched.
    if deleted {
        if let Err(error) =
            request_chat_topic_removal(store, endpoint, docs, gossip, presence_peers, provider, name)
                .await
        {
            eprintln!("delete {name:?}: could not request a chat topic removal: {error:?}");
        }
    }
    serde_json::to_vec(&DeleteAppResponse {
        name: name.to_string(),
        deleted,
    })
    .context("encoding delete-app response")
}

#[derive(Serialize)]
pub(crate) struct ForgetImportResponse {
    pub(crate) namespace: String,
    pub(crate) forgotten: bool,
}

/// Removes an Imported (not-published) namespace from this chassis's own
/// `ProviderInfo` - the landing page's "Imported" list is driven entirely by
/// `provider.doc_namespace`, so this is what actually makes an entry
/// disappear from it. Deliberately local-only, same posture as unpublish
/// ("delete" never destroys shared data, only this chassis's own knowledge
/// of it, since write capabilities can't be revoked - HARDENING.md, trust
/// model #3): the underlying document is untouched and anyone
/// still holding its ticket (including this same chassis, later) can
/// re-import it. Unlike `handle_delete_app`, this has no author gate - it
/// doesn't need one, since it can't affect any other chassis's state, only
/// this process's own bookkeeping.
pub(crate) fn handle_forget_import(provider: &SharedProviderInfo, namespace: &str) -> Result<Vec<u8>> {
    if namespace.is_empty() {
        anyhow::bail!("namespace must not be empty");
    }
    sync_registry().abort_task(namespace);
    let forgotten = update_provider(provider, |p| p.doc_namespace.remove(namespace).is_some());
    serde_json::to_vec(&ForgetImportResponse {
        namespace: namespace.to_string(),
        forgotten,
    })
    .context("encoding forget-import response")
}

pub(crate) async fn handle_generic_doc_list(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    docs: &Docs,
    namespace_text: &str,
    prefix: &str,
    inline: bool,
    after: Option<&str>,
    before: Option<&str>,
    last: Option<usize>,
    all_authors: bool,
) -> Result<Vec<u8>> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    // Query::single_latest_per_key() sorts ascending by key by default, which
    // `after`/`before` rely on: keys like `msg/<Date.now()>-<rand>` sort in
    // time order because the epoch-millis segment is a fixed width (until
    // some time in the year 2286, when it gains a 14th digit).
    //
    // `authors=all` lists every author's entry for each key instead of only
    // the latest: in a document many chassis write, a later entry under the
    // same key can't hide an earlier author's (the same query the root's
    // publications use). Sorted by key, then author.
    let query = if all_authors {
        Query::key_prefix(prefix).build()
    } else {
        Query::single_latest_per_key().key_prefix(prefix).build()
    };
    let entries = doc.get_many(query).await.context("listing doc entries")?;
    tokio::pin!(entries);
    let after = after.map(str::as_bytes);
    let before = before.map(str::as_bytes);
    // `last` keeps only the newest N matching entries. Walking the whole
    // ascending stream to find them is cheap - it's local index metadata,
    // not per-message content - but the `inline` hydration below (an
    // on-demand blob fetch for anything not already local) is not, so a
    // ring buffer here is what actually matters: entries that fall out the
    // front are dropped before that expensive step ever runs on them.
    // Without this, opening a large topic like chat's `general` pulls and
    // hydrates its entire history on every fresh page load.
    //
    // `before`, unlike `after`, lets the walk stop early (`break` rather
    // than `continue`) the moment it reaches the boundary - a backward
    // pagination page only ever needs entries strictly older than `before`,
    // so nothing past that point is worth reading. Combined with the ring
    // buffer, this makes "give me the `last` N entries older than this key"
    // cost proportional to how far back that page is, not to the size of
    // everything newer than it.
    let mut kept: VecDeque<_> = VecDeque::new();
    while let Some(entry) = entries.next().await {
        let entry = entry.context("reading doc entry")?;
        if after.is_some_and(|after| entry.key() <= after) {
            continue;
        }
        if before.is_some_and(|before| entry.key() >= before) {
            break;
        }
        kept.push_back(entry);
        if let Some(last) = last {
            if kept.len() > last {
                kept.pop_front();
            }
        }
    }
    let mut results = Vec::with_capacity(kept.len());
    for entry in kept {
        let hash = entry.content_hash();
        let content = if inline && entry.content_len() <= MAX_HOST_BODY_BYTES as u64 {
            match ensure_local(store, endpoint, provider_ids, hash).await {
                Ok(()) => store
                    .get_bytes(hash)
                    .await
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes.to_vec()).ok()),
                Err(_) => None,
            }
        } else {
            None
        };
        results.push(DocEntryResponse {
            key: String::from_utf8_lossy(entry.key()).into_owned(),
            hash: hash.to_string(),
            size: entry.content_len(),
            author: entry.author().to_string(),
            timestamp: entry.timestamp(),
            content,
        });
    }
    serde_json::to_vec_pretty(&results).context("encoding doc list response")
}

pub(crate) async fn write_async_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    record_http_response(status, body.len() as u64);
    // JSON responses are always a live read of mutable doc/topic/neighbor
    // state - never content-addressed like a blob/collection response is -
    // so a browser must never reuse a cached copy across a reload.
    let cache_control = if content_type == "application/json" {
        "cache-control: no-store\r\n"
    } else {
        ""
    };
    let headers = if status == "302 Found" {
        format!(
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    } else if status == "303 See Other" {
        format!(
            "HTTP/1.1 303 See Other\r\nlocation: /progress\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    };
    stream
        .write_all(headers.as_bytes())
        .await
        .context("writing async response headers")?;
    stream
        .write_all(body)
        .await
        .context("writing async response body")
}

pub(crate) fn document_route_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/documents/")?;
    let Some((namespace, suffix)) = rest.split_once('/') else {
        return Some((rest, "/"));
    };
    if namespace.is_empty() {
        return None;
    }
    Some((
        namespace,
        &rest[namespace.len()..namespace.len() + suffix.len() + 1],
    ))
}

/// Splits a bare top-level path into its first segment (a candidate app
/// name) and the remainder, the same shape `document_route_path` returns for
/// the explicit `/documents/<namespace>/...` form. Whether the first segment
/// actually names a known app is for the caller to check via
/// `resolve_document_name` - this is pure syntax, no lookup.
pub(crate) fn top_level_named_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let Some((name, suffix)) = rest.split_once('/') else {
        return Some((rest, "/"));
    };
    if name.is_empty() {
        return None;
    }
    Some((name, &rest[name.len()..name.len() + suffix.len() + 1]))
}

/// Resolves just `app.collection`, the one key every app needs to serve its
/// own UI. Doesn't require `root-page.collection`/`pages.collection` -
/// those are tss-specific (tss's client reads them itself, generically, via
/// `GET /doc?prefix=...`) - so any app (e.g. chat, which only ever sets
/// `app.collection`) can serve its own client.js through this alone.
pub(crate) async fn resolve_app_hash(docs: &Docs, namespace_text: &str) -> Result<Hash> {
    let namespace =
        iroh_docs::NamespaceId::from_str(namespace_text).bad_request("parsing document namespace")?;
    let doc = docs
        .open(namespace)
        .await?
        .with_context(|| format!("document namespace {namespace} is not local"))?;
    get_doc_entry_hash(&doc, "app.collection").await
}

pub(crate) async fn get_doc_entry_hash(doc: &iroh_docs::api::Doc, key: &'static str) -> Result<Hash> {
    let entry = doc
        .get_one(Query::single_latest_per_key().key_exact(key))
        .await
        .with_context(|| format!("querying doc entry {key}"))?
        .with_context(|| format!("document has no {key} entry"))?;
    Ok(entry.content_hash())
}

/// Candidate provider ids for fetching content that isn't local yet, for a
/// given namespace: the namespace's currently-stored ticket's chassis, merged
/// with every peer this chassis currently believes reachable via presence
/// (see `PresenceState`).
///
/// The ticket alone is a snapshot frozen at whatever moment it was last
/// imported - relying on it exclusively is what let a message sit
/// permanently unfetchable on three chassis while a fourth held it fine
/// (`crosstest`/`general`, found and fixed live 2026-08-29): the stored
/// ticket named only the namespace's original publisher, and a peer who
/// authored content later was never added to it, so every on-demand fetch
/// retried the wrong peer forever. Presence is fleet-wide, live, and free to
/// read (an in-memory `RwLock`), so merging it in here costs nothing on the
/// common path where the ticket alone is already sufficient, and closes the
/// gap on the path where it isn't - without needing to know in advance
/// which peer actually holds the missing content.
///
/// Still not exhaustive: a peer that's reachable but was never a presence
/// heartbeat participant (e.g. it only ever joined this one namespace's
/// gossip topic, never the root document) won't show up here either. A more
/// complete fix would also ask the namespace's own gossip neighbors.
pub(crate) fn provider_ids_for_namespace(
    provider: &ProviderInfo,
    presence_peers: &SharedPresencePeers,
    namespace: &str,
) -> Vec<iroh::EndpointId> {
    let mut ids: Vec<iroh::EndpointId> = provider
        .doc_namespace
        .get(namespace)
        .and_then(|doc| DocTicket::from_str(&doc.read_ticket).ok())
        .map(|ticket| ticket.nodes.iter().map(|node| node.id).collect())
        .unwrap_or_default();
    let known: HashSet<iroh::EndpointId> = ids.iter().copied().collect();
    let presence_ids: Vec<iroh::EndpointId> = presence_peers
        .read()
        .expect("presence peers lock poisoned")
        .candidates
        .keys()
        .copied()
        .collect();
    for id in presence_ids {
        if !known.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

pub(crate) fn resolve_document_name(provider: &ProviderInfo, name: &str) -> Result<String> {
    let matches = provider
        .doc_namespace
        .iter()
        .filter_map(|(namespace, doc)| (doc.name == name).then_some(namespace.clone()))
        .collect::<Vec<_>>();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => anyhow::bail!("no document named {name}"),
        _ => anyhow::bail!("document name {name} is ambiguous"),
    }
}
