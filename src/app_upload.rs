// Upload an app from files: the landing page's "import app from files" form
// sends index.html plus whatever else the app needs (by convention
// <app>.css and <app>.js), and this turns them into a chassis app the same
// way create-app does with a sandbox's export: one collection under
// `app.collection` in the app's own document, `topics.watch`, and a private
// chat topic. The app lands in Imported; publishing stays the landing
// page's separate step.
//
// Uploading again under the same name updates that app in place (its
// document points at the new collection) instead of making `name-2`, so
// iterating on an app doesn't pile up copies. Only an app this chassis can
// write is updated; a read-only import of the same name is refused.

use super::*;

pub(crate) const UPLOAD_APP_PAGE: &str = include_str!("pages/upload_app.html");

/// Most files one upload may carry. The request body itself is capped by
/// MAX_HOST_BODY_BYTES (8 MB, about 6 MB of files once base64-encoded).
const UPLOAD_MAX_FILES: usize = 50;
const UPLOAD_MAX_NAME: usize = 100;
const UPLOAD_MAX_PATH: usize = 200;

#[derive(Deserialize)]
struct UploadRequest {
    name: String,
    files: Vec<UploadFile>,
}

#[derive(Deserialize)]
struct UploadFile {
    path: String,
    content_base64: String,
}

/// A file path the app collection can serve: a plain name, or names
/// joined by `/` for files in folders (`assets/logo.png`). No hidden files
/// or folders, nothing that could climb out of the app, and no folder the
/// chassis routes itself.
pub(crate) fn upload_file_name_problem(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > UPLOAD_MAX_PATH {
        return Some(format!("file path {name:?} must be 1 to {UPLOAD_MAX_PATH} characters"));
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment.len() > UPLOAD_MAX_NAME {
            return Some(format!("{name:?}: each name in a path must be 1 to {UPLOAD_MAX_NAME} characters"));
        }
        if segment.starts_with('.') {
            return Some(format!("{name:?}: file and folder names can't start with a dot"));
        }
        if !segment.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
            return Some(format!("{name:?}: file and folder names may only use letters, digits, '.', '-' and '_'"));
        }
    }
    if let Some((folder, _)) = name.split_once('/') {
        if APP_RESERVED_FOLDERS.contains(&folder) {
            return Some(format!("{name:?}: a top-level folder can't be named {folder:?}; chassis uses that path itself"));
        }
    }
    None
}

/// Checks an upload's files and decodes them. index.html is required and
/// names must be unique.
fn upload_files(files: Vec<UploadFile>) -> Result<Vec<(String, Vec<u8>)>> {
    if files.is_empty() {
        anyhow::bail!("no files were uploaded");
    }
    if files.len() > UPLOAD_MAX_FILES {
        anyhow::bail!("at most {UPLOAD_MAX_FILES} files per upload");
    }
    let mut out: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
    for file in files {
        if let Some(problem) = upload_file_name_problem(&file.path) {
            anyhow::bail!(problem);
        }
        if out.iter().any(|(name, _)| *name == file.path) {
            anyhow::bail!("{} was uploaded twice", file.path);
        }
        let bytes = BASE64_STANDARD
            .decode(file.content_base64.as_bytes())
            .with_context(|| format!("decoding {}", file.path))?;
        out.push((file.path, bytes));
    }
    if !out.iter().any(|(name, _)| name == "index.html") {
        anyhow::bail!("an app needs an index.html");
    }
    Ok(out)
}

/// `POST /upload-app` with `{name, files: [{path, content_base64}]}`.
pub(crate) async fn handle_upload_app(
    store: &FsStore,
    endpoint: &Endpoint,
    docs: &Docs,
    gossip: &Gossip,
    presence_peers: &SharedPresencePeers,
    provider: &SharedProviderInfo,
    root_namespace: Option<iroh_docs::NamespaceId>,
    body: &[u8],
) -> Result<serde_json::Value> {
    let request: UploadRequest = serde_json::from_slice(body).context("reading the upload")?;
    let name = request.name.trim().to_string();
    if name.is_empty() {
        anyhow::bail!("the app needs a name");
    }
    if name.contains('/') || RESERVED_DOCUMENT_NAMES.contains(&name.as_str()) {
        anyhow::bail!("{name:?} is not a usable app name");
    }
    let files = upload_files(request.files)?;
    let file_count = files.len();

    // An app of this name this chassis already holds?
    let existing = provider_snapshot(provider)
        .doc_namespace
        .iter()
        .find(|(_, doc)| doc.name == name)
        .map(|(namespace, doc)| (namespace.clone(), doc.write_ticket.is_some()));
    let author = docs.author_default().await.context("getting default author")?;
    let (namespace, app_doc, updated) = match existing {
        Some((_, false)) => anyhow::bail!(
            "an app named {name:?} is imported read-only here, so it can't be replaced; pick another name"
        ),
        Some((namespace, true)) => {
            // Never replace a published app from here: its files are live for
            // the whole fleet (and maybe a public site), and a same-named
            // upload is far more likely a mistake than a deploy. Only an
            // Imported (unpublished) app is updated in place.
            if published_apps_by_namespace(store, docs, root_namespace).await.contains_key(&namespace) {
                anyhow::bail!(
                    "{name:?} is a published app; uploading won't replace a published app's files. Pick another name"
                );
            }
            let id = iroh_docs::NamespaceId::from_str(&namespace).context("parsing the app's namespace")?;
            let doc = docs.open(id).await?.context("the app's document isn't open here")?;
            if latest_doc_entry(&doc, "app.collection").await.is_err() {
                anyhow::bail!("{name:?} is a document here but not an app; pick another name");
            }
            (namespace, doc, true)
        }
        None => {
            // A name another chassis already published would make two apps
            // answer to it once this one is published.
            let published = published_apps_by_namespace(store, docs, root_namespace).await;
            if published.values().any(|entry| entry.name == name) {
                anyhow::bail!(
                    "an app named {name:?} is already published in the fleet; pick another name (or import that app from its ticket)"
                );
            }
            let response = handle_doc_request(
                store,
                endpoint,
                docs,
                gossip,
                presence_peers,
                provider,
                &format!("name={}", percent_encode_form(&name)),
            )
            .await
            .context("creating the app's document")?;
            let doc: DocResponse = serde_json::from_slice(&response).context("reading the new document")?;
            let id = iroh_docs::NamespaceId::from_str(&doc.namespace).context("parsing the new namespace")?;
            let app_doc = docs.open(id).await?.context("the new document isn't open here")?;
            (doc.namespace, app_doc, false)
        }
    };

    let app_hash = build_app_collection_from_files(store, files).await?;
    set_collection_hash(store, &app_doc, author, "app.collection", app_hash).await?;
    if !updated {
        // The same two things create-app sets on a new app (see
        // create_app.rs): topic discovery, and the app's private chat topic.
        let topics_watch_hash = add_raw_blob(store, Bytes::from_static(b"true"), TOPICS_WATCH_KEY).await?;
        set_collection_hash(store, &app_doc, author, TOPICS_WATCH_KEY, topics_watch_hash).await?;
        if let Err(error) = mint_private_chat_topic(store, docs, &app_doc, author).await {
            eprintln!("upload-app {name}: could not mint private chat topic: {error:?}");
        }
    }
    println!(
        "upload-app: {} {name} ({namespace}) from {file_count} file(s), collection {app_hash}",
        if updated { "updated" } else { "imported" }
    );
    // The name actually registered (handle_doc_request may have suffixed it).
    let registered = provider_snapshot(provider)
        .doc_namespace
        .get(&namespace)
        .map(|doc| doc.name.clone())
        .unwrap_or(name);
    Ok(serde_json::json!({
        "name": registered,
        "namespace": namespace,
        "updated": updated,
        "files": file_count,
        "collection": app_hash.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, text: &str) -> UploadFile {
        UploadFile { path: path.into(), content_base64: BASE64_STANDARD.encode(text) }
    }

    #[test]
    fn upload_file_names() {
        for good in ["index.html", "my_app.css", "my-app.js", "icon.png", "assets/logo.png", "a/b/c.js", "blob.js", "img/blob/x.png"] {
            assert!(upload_file_name_problem(good).is_none(), "{good}");
        }
        let long_path = format!("{}/{}/x", "a".repeat(100), "b".repeat(100));
        for bad in [
            "", ".env", "../index.html", "a/../b.js", "./a.js", "a//b.js", "a/", "/a.js", "a/.git/x", "a b.js",
            "app.js?x", "a\\b.js", "blob/x.png", "documents/x", "wallet/a.js", &"x".repeat(101), &long_path,
        ] {
            assert!(upload_file_name_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn served_file_paths() {
        for good in ["index.html", "assets/logo.png", "a/b/c.js", "blob.js"] {
            assert!(app_file_path_ok(good), "{good}");
        }
        for bad in ["", "a/", "a//b.js", "../x", "a/./b.js", "a/../b.js", "blob/x", "documents/ns/x", "create-app/x"] {
            assert!(!app_file_path_ok(bad), "{bad}");
        }
    }

    #[test]
    fn upload_needs_index_html_and_unique_names() {
        let ok = upload_files(vec![file("index.html", "<p>hi</p>"), file("app.css", "p{}"), file("app.js", "1")]).unwrap();
        assert_eq!(ok.len(), 3);
        assert_eq!(ok[0].1, b"<p>hi</p>");
        assert!(upload_files(vec![file("app.js", "1")]).is_err());
        assert!(upload_files(vec![file("index.html", "a"), file("index.html", "b")]).is_err());
        assert!(upload_files(vec![]).is_err());
        assert!(upload_files(vec![UploadFile { path: "index.html".into(), content_base64: "!!".into() }]).is_err());
    }
}
