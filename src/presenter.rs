use super::*;

pub(crate) async fn handle_presenter_request(
    store: &FsStore,
    endpoint: &Endpoint,
    app_hash: Hash,
    mut stream: TcpStream,
) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone().context("cloning stream")?);
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .context("reading request line")?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    while {
        let mut line = String::new();
        reader.read_line(&mut line).context("reading header")?;
        !line.trim().is_empty()
    } {}

    let response = route_presenter_request(store, endpoint, &[], app_hash, path).await;
    match response {
        Ok((status, content_type, body)) => {
            write_http_response(&mut stream, status, content_type, &body)
        }
        Err(error) => {
            let body = format!("{:?}\n", error);
            write_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
        }
    }
}

/// Generic, app-agnostic collection read: any hash, any document. Doesn't need
/// a document's presenter state (app/root/pages keys) at all, just the store.
pub(crate) async fn read_generic_collection(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    hash: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    let hash = parse_hash(hash).bad_request("parsing collection hash")?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let collection = load_collection(store, hash, "requested")
        .await
        .with_context(|| format!("loading collection {hash}"))?;
    let response = CollectionResponse {
        hash: hash.to_string(),
        entries: collection
            .iter()
            .map(|(name, hash)| CollectionEntryResponse {
                name: name.clone(),
                hash: hash.to_string(),
            })
            .collect(),
    };
    Ok((
        "200 OK",
        "application/json",
        serde_json::to_vec_pretty(&response).context("encoding collection response")?,
    ))
}

/// Generic, app-agnostic blob read: same reasoning as `read_generic_collection`.
pub(crate) async fn read_generic_blob(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    rest: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    let (hash, name) = rest.split_once('/').unwrap_or((rest, "blob"));
    let hash = parse_hash(hash).bad_request("parsing blob hash")?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let bytes = store.get_bytes(hash).await.context("reading blob")?;
    Ok(("200 OK", mime_for_name(name), bytes.to_vec()))
}

pub(crate) async fn route_presenter_request(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    app_hash: Hash,
    path: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    if let Some(hash) = path.strip_prefix("/collection/") {
        return read_generic_collection(store, endpoint, provider_ids, hash).await;
    }
    if let Some(rest) = path.strip_prefix("/blob/") {
        return read_generic_blob(store, endpoint, provider_ids, rest).await;
    }
    if path == "/" || path == "/index.html" {
        return app_collection_entry(store, endpoint, provider_ids, app_hash, "index.html").await;
    }
    if let Some(name) = path.strip_prefix('/') {
        if app_file_path_ok(name) {
            if let Ok(response) =
                app_collection_entry(store, endpoint, provider_ids, app_hash, name).await
            {
                return Ok(response);
            }
        }
    }
    Ok((
        "404 Not Found",
        "text/plain; charset=utf-8",
        b"not found\n".to_vec(),
    ))
}

/// Serves any single named entry from an app's `app.collection` - not just a
/// fixed enumeration of "known" filenames. An app's own `index.html` decides
/// what else it references (its own `.css`/`.js` under whatever name it
/// likes, images, fonts, ...); the server doesn't need to know the set in
/// advance, the same way `/blob/<hash>/<name>` doesn't. Content-type comes
/// from `mime_for_name`, and both the collection root and the resolved entry
/// go through `ensure_local` first, matching the fetch-on-miss behavior
/// `/collection` and `/blob` already have.
pub(crate) async fn app_collection_entry(
    store: &FsStore,
    endpoint: &Endpoint,
    provider_ids: &[iroh::EndpointId],
    app_hash: Hash,
    name: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    ensure_local(store, endpoint, provider_ids, app_hash).await?;
    // Not load_collection: that's a purely local read, and on a chassis
    // that hasn't fetched this app's content before, the collection's
    // metadata blob (referenced by app_hash's hash sequence but not fetched
    // by the ensure_local call above, which only ensures app_hash itself)
    // may not be local yet - confirmed live 2026-09-19 as a real "loading
    // app collection" 500 on a chassis's first visit to a just-discovered
    // app. load_downloaded_collection explicitly fetches the metadata blob
    // first, matching hydrate_app_collection_hash's already-working pattern.
    let downloader = store.downloader(endpoint);
    let collection =
        load_downloaded_collection(store, endpoint, &downloader, provider_ids, "app", app_hash)
            .await
            .context("loading app collection")?;
    let hash = collection_hash_by_name(&collection, name)?;
    ensure_local(store, endpoint, provider_ids, hash).await?;
    let bytes = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading app asset {name}"))?;
    Ok(("200 OK", mime_for_name(name), bytes.to_vec()))
}

/// First folder names an app's files can't use: the chassis routes these
/// paths itself (`/blob/<hash>`, `/collection/<hash>`, `/documents/<ns>/`,
/// `/wallet/...`, `/create-app/...`), so a file under one would never be
/// served.
pub(crate) const APP_RESERVED_FOLDERS: [&str; 5] = ["blob", "collection", "create-app", "documents", "wallet"];

/// Whether a request path (without its leading `/`) can name a file in an
/// app's collection: a plain name (`app.js`) or a path in folders
/// (`assets/logo.png`), with no empty, `.` or `..` segments and not under a
/// reserved folder.
pub(crate) fn app_file_path_ok(name: &str) -> bool {
    if name.is_empty() || name.split('/').any(|segment| segment.is_empty() || segment == "." || segment == "..") {
        return false;
    }
    match name.split_once('/') {
        Some((folder, _)) => !APP_RESERVED_FOLDERS.contains(&folder),
        None => true,
    }
}

pub(crate) fn collection_hash_by_name(collection: &Collection, name: &str) -> Result<Hash> {
    collection
        .iter()
        .find_map(|(candidate, hash)| (candidate == name).then_some(*hash))
        .with_context(|| format!("collection has no entry named {name}"))
}

pub(crate) fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    // See write_async_http_response's comment: JSON is always a live read
    // of mutable state, never content-addressed, so it must never be cached.
    let cache_control = if content_type == "application/json" {
        "cache-control: no-store\r\n"
    } else {
        ""
    };
    if status == "302 Found" {
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing redirect response headers")?;
    } else {
        write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{cache_control}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing response headers")?;
    }
    stream.write_all(body).context("writing response body")
}

pub(crate) fn mime_for_name(name: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    if name.ends_with(".png") {
        "image/png"
    } else if name.ends_with(".jpg") || name.ends_with(".jpeg") {
        "image/jpeg"
    } else if name.ends_with(".gif") {
        "image/gif"
    } else if name.ends_with(".webp") {
        "image/webp"
    } else if name.ends_with(".svg") {
        "image/svg+xml"
    } else if name.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if name.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if name.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

pub(crate) async fn verify_collection(store: &FsStore, hash: Hash, label: &str) -> Result<()> {
    let loaded = load_collection(store, hash, label)
        .await
        .with_context(|| format!("loading {label} collection by hash"))?;
    println!("loaded {label} collection entries:");
    for (name, hash) in loaded.iter() {
        let bytes = store
            .get_bytes(*hash)
            .await
            .with_context(|| format!("reading {label} collection blob {name} ({hash})"))?;
        println!("  {name}: {hash} ({} bytes)", bytes.len());
    }
    Ok(())
}
