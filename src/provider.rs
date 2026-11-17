use super::*;

/// Process-wide map of namespace -> the JoinHandle for its supervised live-sync
/// task, so a later deletion (a topic removed from its directory) can
/// `.abort()` it instead of leaving it running forever.
///
/// This originally also held a hash -> EndpointId "who delivered this entry"
/// hint for `ensure_local` to try before falling back to a namespace's
/// ticket-derived peer list. Dropped after checking iroh-docs' own source:
/// every namespace bottom_up opens uses the default `DownloadPolicy`
/// (`EverythingExcept([])` - fetch all content, from whoever reported it),
/// which already auto-downloads content from the reporting peer for both
/// live gossip inserts and full backfill sync, before any of bottom_up's own
/// code runs. Confirmed by testing across two independent processes: the
/// hinted fetch path never engaged (content was already local by the time it
/// was read) even without it. What a hint map would still add - retrying a
/// specific peer after their reported-Complete auto-download attempt fails
/// transiently - was judged too narrow to justify the complexity.
/// A supervised live-sync task plus the graceful-stop channel that lets the
/// idle sweep (see `spawn_namespace_idle_sweep`) ask it to call `doc.leave()`
/// and exit cleanly, instead of the abrupt `JoinHandle::abort()` used for
/// outright namespace removal (a topic deleted from its directory) - abort()
/// interrupts the task at whatever await point it's at, with no chance to run
/// its own `doc.leave()` cleanup, which would leave `iroh-docs`' engine-level
/// state (gossip subscription, perpetual shuffle timer) running forever
/// regardless of whether this process's own supervising task is alive.
pub(crate) struct SyncTaskHandle {
    pub(crate) join: tokio::task::JoinHandle<()>,
    pub(crate) stop: tokio::sync::oneshot::Sender<()>,
}

pub(crate) struct SyncRegistry {
    pub(crate) tasks: StdMutex<HashMap<String, SyncTaskHandle>>,
}

impl SyncRegistry {
    pub(crate) fn new() -> Self {
        Self {
            tasks: StdMutex::new(HashMap::new()),
        }
    }

    pub(crate) fn register_task(
        &self,
        namespace: String,
        join: tokio::task::JoinHandle<()>,
        stop: tokio::sync::oneshot::Sender<()>,
    ) {
        let mut tasks = self.tasks.lock().expect("sync registry task lock poisoned");
        if let Some(previous) = tasks.insert(namespace, SyncTaskHandle { join, stop }) {
            previous.join.abort();
        }
    }

    pub(crate) fn abort_task(&self, namespace: &str) {
        if let Some(entry) = self
            .tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .remove(namespace)
        {
            entry.join.abort();
        }
    }

    /// True if a live-sync task is currently registered and hasn't already
    /// finished on its own (in which case it's pruned here rather than left
    /// as a stale entry).
    pub(crate) fn is_running(&self, namespace: &str) -> bool {
        let mut tasks = self.tasks.lock().expect("sync registry task lock poisoned");
        match tasks.get(namespace) {
            Some(entry) if !entry.join.is_finished() => true,
            Some(_) => {
                tasks.remove(namespace);
                false
            }
            None => false,
        }
    }

    /// Removes a task from the registry for a graceful stop, handing
    /// ownership of both halves to the caller - unlike `abort_task`, this
    /// doesn't kill the task itself, it just stops tracking it so the caller
    /// can signal it and await its own clean exit.
    pub(crate) fn take_for_graceful_stop(&self, namespace: &str) -> Option<SyncTaskHandle> {
        self.tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .remove(namespace)
    }

    /// Snapshot of every namespace with a currently-registered live-sync
    /// task, for the sleep-aware pause action to stop all of them at once
    /// (as opposed to `is_running`'s single-namespace check).
    pub(crate) fn running_namespaces(&self) -> Vec<String> {
        self.tasks
            .lock()
            .expect("sync registry task lock poisoned")
            .keys()
            .cloned()
            .collect()
    }
}

pub(crate) static SYNC_REGISTRY: OnceLock<SyncRegistry> = OnceLock::new();

pub(crate) fn sync_registry() -> &'static SyncRegistry {
    SYNC_REGISTRY.get_or_init(SyncRegistry::new)
}

/// Read fresh per request from this shared handle rather than reloaded from
/// a JSON file on every request - a request-path read never touches disk.
/// The struct itself also doubles as the on-disk format for the standalone
/// receiver CLI tools (`import_doc_index`, `watch_namespace_directory_command`),
/// which stay file-backed via `load_provider_info`/`persist_provider_info`
/// on their own separate schedule (load at start, persist at shutdown),
/// since they're one-shot processes with their own store, not the
/// long-running host's request path.
///
/// The host itself persists too as of 2026-09-18 (see `update_provider`) -
/// every mutation is immediately written to `PROVIDER_INFO_PATH`, and it's
/// loaded back at startup (`serve_document_host`). Before this, a locally
/// `/doc`-imported-but-never-published namespace was pure in-memory state:
/// invisible to any persistence, and silently forgotten (vanishing from the
/// landing page's Imported list) on every restart, with no way to tell
/// "unpublished but still known" apart from "never seen." A published app's
/// entry doesn't strictly need this - the apps/ root-document watch already
/// rebuilds it from scratch on every restart - but persisting unconditionally
/// is simpler than tracking which entries came from where, and costs nothing
/// extra on the read path either way.
pub(crate) type SharedProviderInfo = Arc<std::sync::RwLock<ProviderInfo>>;

pub(crate) fn provider_snapshot(provider: &SharedProviderInfo) -> ProviderInfo {
    provider.read().expect("provider lock poisoned").clone()
}

/// Where the host persists `ProviderInfo` - set once in `serve_document_host`
/// right after loading it, `None` for the standalone receiver CLI tools
/// (which manage their own separate file via `load_provider_info`/
/// `persist_provider_info` and never set this).
pub(crate) static PROVIDER_INFO_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Mutates `ProviderInfo` and, for the host (see `PROVIDER_INFO_PATH`),
/// immediately persists the result - so an import or a delete survives the
/// next restart instead of only ever living in memory. A blocking
/// `std::fs::write` here, not an async one: `update_provider` is called from
/// many places, both sync and async, and this file is tiny (a handful of
/// names/tickets/namespaces) and only written on a structural change
/// (import, publish-discovery, delete) - never per request - so a brief
/// blocking write is a non-issue in practice and far simpler than plumbing
/// an async write through every call site.
pub(crate) fn update_provider<R>(provider: &SharedProviderInfo, f: impl FnOnce(&mut ProviderInfo) -> R) -> R {
    let result = {
        let mut guard = provider.write().expect("provider lock poisoned");
        f(&mut guard)
    };
    if let Some(path) = PROVIDER_INFO_PATH.get() {
        let snapshot = provider_snapshot(provider);
        if let Err(error) = persist_provider_info_sync(path, &snapshot) {
            eprintln!("failed to persist provider info to {}: {error:?}", path.display());
        }
    }
    result
}

pub(crate) async fn load_or_create_endpoint_secret(bottom_up_dir: &Path) -> Result<SecretKey> {
    let path = bottom_up_dir.join(ENDPOINT_KEY_FILE);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let bytes: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("{} must contain exactly 32 bytes", path.display()))?;
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let secret = SecretKey::generate();
            tokio::fs::write(&path, secret.to_bytes())
                .await
                .with_context(|| format!("writing {}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .await
                    .with_context(|| format!("setting permissions on {}", path.display()))?;
            }
            Ok(secret)
        }
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) async fn load_provider_info(path: &Path) -> Result<ProviderInfo> {
    match tokio::fs::read(path).await {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(provider) => Ok(provider),
            Err(error) => {
                eprintln!(
                    "ignoring provider info with unsupported shape at {}: {error}",
                    path.display()
                );
                Ok(ProviderInfo::default())
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ProviderInfo::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) async fn persist_provider_info(path: &Path, provider: &ProviderInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(provider).context("encoding provider info")?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_owner_only(&path, &bytes))
        .await
        .context("provider info write task")?
}

/// Blocking sibling of `persist_provider_info`, used by `update_provider`
/// (a sync fn called from both sync and async call sites - see its own
/// doc comment for why a blocking write here is fine).
pub(crate) fn persist_provider_info_sync(path: &Path, provider: &ProviderInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(provider).context("encoding provider info")?;
    write_owner_only(path, &bytes)
}

/// Writes `bytes` to `path` readable only by its owner (0600 on unix).
/// Provider info holds write tickets, which are bearer capabilities. A new
/// file is created 0600 rather than chmod-ed after the fact, and an
/// existing file (older builds wrote them with the default umask) is
/// tightened before the new contents go in.
fn write_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
    file.write_all(bytes)
        .with_context(|| format!("writing {}", path.display()))
}

#[derive(Deserialize)]
pub(crate) struct StoredCollectionMeta {
    pub(crate) header: [u8; 13],
    pub(crate) names: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct CollectionResponse {
    pub(crate) hash: String,
    pub(crate) entries: Vec<CollectionEntryResponse>,
}

#[derive(Serialize)]
pub(crate) struct CollectionEntryResponse {
    pub(crate) name: String,
    pub(crate) hash: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub(crate) struct ProviderInfo {
    pub(crate) endpoint_id: String,
    pub(crate) endpoint_addr: String,
    pub(crate) doc_namespace: BTreeMap<String, ProviderDocumentInfo>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ProviderDocumentInfo {
    pub(crate) name: String,
    pub(crate) read_ticket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) write_ticket: Option<String>,
    /// Whether this document should appear on the `/apps/` landing page.
    /// True for real top-level apps (tss, and anything imported by hand via
    /// `/doc`); false for documents discovered dynamically as a directory
    /// app's children (e.g. chat topics), which would otherwise clutter the
    /// same shared listing every app appears on. Defaults to true so
    /// existing persisted entries, written before this field existed,
    /// continue to be listed exactly as before.
    #[serde(default = "default_listed")]
    pub(crate) listed: bool,
}

pub(crate) fn default_listed() -> bool {
    true
}

pub(crate) struct ReceiverNode {
    pub(crate) receiver_dir: PathBuf,
    pub(crate) store: FsStore,
    pub(crate) endpoint: Endpoint,
    pub(crate) docs: Docs,
    pub(crate) iroh_router: iroh::protocol::Router,
    pub(crate) _services_client: Option<iroh_services::Client>,
}

#[derive(Clone, Default)]
pub(crate) struct ImportProgress {
    pub(crate) step: String,
    pub(crate) detail: String,
    pub(crate) done: bool,
    pub(crate) error: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ReceiverImportState {
    pub(crate) app_collection_hash: String,
    pub(crate) root_page_collection_hash: String,
    pub(crate) pages_collection_hash: String,
    #[serde(default)]
    pub(crate) app_collection_timestamp: Option<u64>,
    #[serde(default)]
    pub(crate) root_page_collection_timestamp: Option<u64>,
    #[serde(default)]
    pub(crate) pages_collection_timestamp: Option<u64>,
    pub(crate) doc_namespace: String,
    pub(crate) page_count: usize,
    pub(crate) asset_count: usize,
    #[serde(default)]
    pub(crate) read_ticket: Option<String>,
    #[serde(default)]
    pub(crate) write_ticket: Option<bool>,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // A fresh, empty directory per test, so tests can run in parallel.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "chassis-provider-test-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Provider info holds write tickets, which are bearer capabilities.
    fn provider_with_write_ticket() -> ProviderInfo {
        let mut provider = ProviderInfo::default();
        provider.doc_namespace.insert(
            "ns".to_string(),
            ProviderDocumentInfo {
                name: "app".to_string(),
                read_ticket: "read".to_string(),
                write_ticket: Some("write-secret".to_string()),
                listed: true,
            },
        );
        provider
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn persist_creates_owner_only_file() {
        let dir = scratch_dir("async-new");
        let path = dir.join("provider.json");
        persist_provider_info(&path, &provider_with_write_ticket())
            .await
            .unwrap();
        assert_eq!(mode(&path), 0o600);
        let loaded = load_provider_info(&path).await.unwrap();
        assert_eq!(
            loaded.doc_namespace["ns"].write_ticket.as_deref(),
            Some("write-secret")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persist_sync_creates_owner_only_file() {
        let dir = scratch_dir("sync-new");
        let path = dir.join("provider.json");
        persist_provider_info_sync(&path, &provider_with_write_ticket()).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // Files written by older builds were world-readable; rewriting one must
    // tighten it rather than keep the old mode.
    #[tokio::test]
    async fn persist_tightens_existing_world_readable_file() {
        let dir = scratch_dir("tighten");
        let async_path = dir.join("async.json");
        let sync_path = dir.join("sync.json");
        for path in [&async_path, &sync_path] {
            std::fs::write(path, b"{}").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        persist_provider_info(&async_path, &provider_with_write_ticket())
            .await
            .unwrap();
        persist_provider_info_sync(&sync_path, &provider_with_write_ticket()).unwrap();
        assert_eq!(mode(&async_path), 0o600);
        assert_eq!(mode(&sync_path), 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
