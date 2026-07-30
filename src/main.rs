use std::{
    collections::HashSet,
    io::ErrorKind,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result};
use bytes::Bytes;
use iroh::{endpoint::presets, protocol::Router as IrohRouter, Endpoint, SecretKey};
use iroh_blobs::{
    format::collection::Collection, store::fs::FsStore, BlobFormat, BlobsProtocol, Hash,
    HashAndFormat, ALPN as BLOBS_ALPN,
};
use iroh_docs::{
    api::protocol::{AddrInfoOptions, ShareMode},
    protocol::Docs,
    ALPN as DOCS_ALPN,
};
use iroh_gossip::{net::Gossip, ALPN as GOSSIP_ALPN};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};

const STORE_DIR: &str = ".iroh-blobs";
const DOCS_DIR: &str = ".iroh-docs";
const ENDPOINT_KEY_FILE: &str = ".iroh-endpoint.key";
const DOC_INDEX_FILE: &str = ".iroh-doc-index";
const PROVIDER_INFO_FILE: &str = ".iroh-doc-index-provider.json";
const TSS_BASE_URL: &str = "http://127.0.0.1:4929";
const CKEDITOR_URL: &str = "http://127.0.0.1:4929/tss/ckeditor.js";
const DEFAULT_APP_COLLECTION_HASH: &str =
    "6583fbd333345ccf67d6f8cab10ddbd9e4622f8d5cab3c01d716282ce6d92f7f";
const DEFAULT_ROOT_PAGE_COLLECTION_HASH: &str =
    "7973548a44d175ffa241819065c515606cfab38638d072e512a0d18c48a7f1aa";
const DEFAULT_PAGES_COLLECTION_HASH: &str =
    "b50fbd6bfab138088aee076f13afee1b08d896fb4ff8308016cec2e980047aa2";

const COLLECTION_CLIENT_JS: &str = r#"
const ROOT = await fetch('/root.json').then(response => {
  if(!response.ok) throw new Error(`Root returned HTTP ${response.status}`);
  return response.json();
});
const EDIT_LOCK = 'iroh-collection-presenter';
let rootLink = {namespace: ROOT.root_page_collection_hash, colName: 'root'};
let currentLink = rootLink;
let currentPage = null;
let parentStack = [];
let editor = null;
let isEditing = false;

function responseJson(response, label){
  if(!response.ok) throw new Error(`${label} returned HTTP ${response.status}`);
  return response.json();
}

function responseText(response, label){
  if(!response.ok) throw new Error(`${label} returned HTTP ${response.status}`);
  return response.text();
}

function abbreviateAddress(address){
  return address && address.length > 24 ? `${address.slice(0, 10)}...${address.slice(-10)}` : address;
}

async function loadCollection(hash){
  return fetch(`/collection/${encodeURIComponent(hash)}`, {cache: 'no-store'})
    .then(response => responseJson(response, `Collection ${hash}`));
}

function entryMap(collection){
  return new Map(collection.entries.map(entry => [entry.name, entry.hash]));
}

function rewriteAssetRefs(html, entries){
  let rewritten = html;
  for(const [name, hash] of entries){
    if(!name.startsWith('images::')) continue;
    const imageName = name.slice('images::'.length);
    const url = `/blob/${hash}/${encodeURIComponent(imageName)}`;
    rewritten = rewritten.replaceAll(`/tss-files/images/${imageName}`, url);
    rewritten = rewritten.replaceAll(`images/${imageName}`, url);
  }
  return rewritten;
}

async function loadPage(link){
  const collection = await loadCollection(link.namespace);
  const entries = entryMap(collection);
  const presentationHash = entries.get('presentation.html');
  if(!presentationHash) throw new Error(`Page collection ${link.namespace} has no presentation.html`);
  const html = await fetch(`/blob/${presentationHash}/presentation.html`, {cache: 'no-store'})
    .then(response => responseText(response, `Presentation ${link.namespace}`));
  const links = {};
  for(const [name, hash] of entries){
    if(!name.startsWith('child::')) continue;
    const childName = name.slice('child::'.length);
    links[childName] = {
      type: 'iroh-blob-collection',
      namespace: hash,
      colName: childName
    };
  }
  return {
    colName: link.colName || collection.name || abbreviateAddress(link.namespace),
    editorContents: rewriteAssetRefs(html, entries),
    links
  };
}

async function loadPageMetadata(link){
  const collection = await loadCollection(link.namespace);
  const links = {};
  for(const entry of collection.entries){
    if(!entry.name.startsWith('child::')) continue;
    const childName = entry.name.slice('child::'.length);
    links[childName] = {
      type: 'iroh-blob-collection',
      namespace: entry.hash,
      colName: childName
    };
  }
  return {
    colName: link.colName || collection.name || abbreviateAddress(link.namespace),
    editorContents: '',
    links
  };
}

function setOutput(id, value){
  const element = document.getElementById(id);
  if(element) element.textContent = value;
}

function setBaseControls(){
  const saveButton = document.getElementById('saveButton');
  saveButton.disabled = true;
  const editButton = document.getElementById('editButton');
  editButton.disabled = false;
  editButton.title = 'Open the local editor view. Saving is not implemented for blob collections yet.';
  document.getElementById('publishArchiveButton').hidden = true;
  document.getElementById('copyArchiveTicket').hidden = true;
}

async function renderPageContent(page){
  if(editor) await editor.destroy();
  editor = null;
  const editorElement = document.getElementById('myContainer');
  editorElement.classList.add('ck-content', 'tss-readonly-content');
  editorElement.innerHTML = page.editorContents || '';
}

async function createEditor(page){
  if(editor) return editor;
  if(!window.CKSource?.Editor)
    throw new Error('CKEditor is not loaded. This page can be read, but editing is unavailable.');
  const editorElement = document.getElementById('myContainer');
  editorElement.classList.remove('tss-readonly-content');
  editorElement.innerHTML = page.editorContents || '';
  editor = await window.CKSource.Editor.create(editorElement, {
    licenseKey: '',
    width: '80%'
  });
  editor.enableReadOnlyMode(EDIT_LOCK);
  return editor;
}

function setEditMode(editing){
  isEditing = editing;
  document.getElementById('editButton').hidden = editing;
  document.getElementById('editSelect').hidden = !editing;
  document.getElementById('saveButton').disabled = true;
}

function renderLinks(page){
  const container = document.getElementById('subPages');
  container.innerHTML = '';
  for(const [name, link] of Object.entries(page.links || {})){
    const button = document.createElement('button');
    button.type = 'button';
    button.id = `${name}SubpageButton`;
    button.textContent = name;
    button.title = link.namespace;
    button.addEventListener('click', () => navigate(link, true).catch(reportError));
    container.append(button);
  }
  document.getElementById('subpagesLabel').hidden = Object.keys(page.links || {}).length === 0;
}

function setPageSelectOption(select, row){
  const {link, page, depth, parentStackForLink} = row;
  let option = Array.from(select.options).find(candidate => candidate.value === link.namespace);
  if(!option){
    option = document.createElement('option');
    option.value = link.namespace;
    select.append(option);
  }
  option.textContent = `${'**|'.repeat(depth)} ${page.colName}`;
  option.selected = link.namespace === currentLink.namespace;
  option._irohLink = link;
  option._irohParentStack = parentStackForLink;
}

async function populatePageSelectBranch(select, link, depth=0, seen=new Set(), parentStackForLink=[]){
  if(seen.has(link.namespace)) return;
  seen.add(link.namespace);
  const page = await loadPageMetadata(link);
  setPageSelectOption(select, {link, page, depth, parentStackForLink});
  for(const child of Object.values(page.links || {}))
    await populatePageSelectBranch(select, child, depth + 1, seen, [...parentStackForLink, link]);
}

async function populatePageSelect(){
  const select = document.getElementById('pageSelect');
  select.innerHTML = '';
  select.disabled = false;
  select.onchange = event => {
    const option = event.target.selectedOptions[0];
    if(!option) return;
    parentStack.length = 0;
    parentStack.push(...(option._irohParentStack || []));
    render(option._irohLink).catch(reportError);
  };
  await populatePageSelectBranch(select, rootLink);
}

function refreshPageSelectInBackground(){
  populatePageSelect().catch(error => console.warn('TSS collection page selector population failed', error));
}

async function render(link){
  const page = await loadPage(link);
  currentLink = link;
  currentPage = page;
  document.title = page.colName;
  await renderPageContent(page);
  renderLinks(page);
  setOutput('editingPage', abbreviateAddress(link.namespace));
  setOutput('editingRoot', abbreviateAddress(rootLink.namespace));
  document.getElementById('oldName').textContent = page.colName || 'unnamed';
  document.getElementById('rmAddress').value = link.namespace;

  const unlinkNames = document.getElementById('unlinkNames');
  unlinkNames.innerHTML = '';
  for(const name of Object.keys(page.links || {})){
    const option = document.createElement('option');
    option.value = name;
    unlinkNames.append(option);
  }
  document.getElementById('unlinkName').setAttribute('list', 'unlinkNames');

  const homeButton = document.getElementById('homeButton');
  const upButton = document.getElementById('upButton');
  homeButton.disabled = link.namespace === rootLink.namespace;
  upButton.disabled = parentStack.length === 0;
  homeButton.onclick = () => navigate(rootLink, false, true).catch(reportError);
  upButton.onclick = () => {
    const parent = parentStack.pop();
    if(parent) render(parent).catch(reportError);
  };
  for(const option of document.getElementById('pageSelect').options)
    option.selected = option.value === link.namespace;
  setEditMode(false);
}

async function navigate(link, rememberParent=false, reset=false){
  if(reset) parentStack.length = 0;
  if(rememberParent && currentLink.namespace !== link.namespace)
    parentStack.push(currentLink);
  await render(link);
}

function reportError(error){
  console.error(error);
  setOutput('archiveTicket', error.message || String(error));
}

function unsupportedWriteControl(){
  reportError(new Error('Blob collection presenter is read-only; write endpoints are not implemented.'));
}

setBaseControls();
document.getElementById('editButton').onclick = async () => {
  try {
    await createEditor(currentPage);
    setEditMode(true);
  } catch(error) {
    reportError(error);
  }
};
document.getElementById('saveButton').onclick = unsupportedWriteControl;
document.getElementById('editSelect').onchange = unsupportedWriteControl;
await render(rootLink);
refreshPageSelectInBackground();
"#;

#[tokio::main]
async fn main() -> Result<()> {
    let repo_root = repo_root()?;
    println!("opening bottom_up filesystem blob store");
    let store = FsStore::load(repo_root.join("bottom_up").join(STORE_DIR))
        .await
        .context("opening bottom_up filesystem blob store")?;
    println!("opened bottom_up filesystem blob store");
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).map(String::as_str) == Some("present") {
        return present_from_collections(&store, &args[2..]).await;
    }
    if args.get(1).map(String::as_str) == Some("doc-index-send") {
        return send_doc_index(&repo_root, &store).await;
    }

    let mut app_collection = Collection::default();

    add_file(
        &store,
        &mut app_collection,
        "index.html",
        repo_root.join("migration/tss-iroh/hierarchy_index.html"),
    )
    .await?;
    add_file(
        &store,
        &mut app_collection,
        "styles.css",
        repo_root.join("migration/tss-iroh/hierarchy_styles.css"),
    )
    .await?;
    add_bytes(
        &store,
        &mut app_collection,
        "client.js",
        Bytes::from_static(COLLECTION_CLIENT_JS.as_bytes()),
    )
    .await?;
    add_url(&store, &mut app_collection, "ckeditor.js", CKEDITOR_URL).await?;

    let collection_tag = app_collection
        .store(store.as_ref())
        .await
        .context("storing app collection")?;
    store
        .tags()
        .create(collection_tag.hash_and_format())
        .await
        .context("tagging app collection")?;
    println!("app collection hash: {}", collection_tag.hash());
    verify_collection(&store, collection_tag.hash(), "app").await?;

    let root = fetch_json::<RootLink>(&format!("{TSS_BASE_URL}/tss-files/hierarchy/root.json"))
        .await
        .context("fetching TSS root link")?;
    let mut pages_collection = Collection::default();
    let mut page_names = HashSet::new();
    let page_hash = store_page_tree(
        &store,
        &mut pages_collection,
        &mut page_names,
        &root.namespace,
        "root",
        0,
    )
    .await?;
    println!("root page collection hash: {page_hash}");
    let pages_tag = pages_collection
        .store(store.as_ref())
        .await
        .context("storing pages collection")?;
    store
        .tags()
        .create(pages_tag.hash_and_format())
        .await
        .context("tagging pages collection")?;
    println!("pages collection hash: {}", pages_tag.hash());
    verify_collection(&store, pages_tag.hash(), "pages").await?;
    store
        .as_ref()
        .sync_db()
        .await
        .context("syncing bottom_up blob store")?;

    Ok(())
}

async fn present_from_collections(store: &FsStore, args: &[String]) -> Result<()> {
    let app_hash = Hash::from_str(
        args.first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_APP_COLLECTION_HASH),
    )
    .context("parsing app collection hash")?;
    let root_hash = Hash::from_str(
        args.get(1)
            .map(String::as_str)
            .unwrap_or(DEFAULT_ROOT_PAGE_COLLECTION_HASH),
    )
    .context("parsing root page collection hash")?;
    let pages_hash = Hash::from_str(
        args.get(2)
            .map(String::as_str)
            .unwrap_or(DEFAULT_PAGES_COLLECTION_HASH),
    )
    .context("parsing pages collection hash")?;
    let listen = args.get(3).map(String::as_str).unwrap_or("127.0.0.1:4939");
    verify_collection(store, app_hash, "presenter app").await?;
    verify_collection(store, root_hash, "presenter root page").await?;
    verify_collection(store, pages_hash, "presenter pages").await?;
    let listener = TcpListener::bind(listen).with_context(|| format!("binding {listen}"))?;
    println!("presenting collection-native TSS at http://{listen}/tss/");
    println!("app collection hash: {app_hash}");
    println!("root page collection hash: {root_hash}");
    println!("pages collection hash: {pages_hash}");
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(error) =
                    handle_presenter_request(store, app_hash, root_hash, pages_hash, stream).await
                {
                    eprintln!("request failed: {error:?}");
                }
            }
            Err(error) => eprintln!("accept failed: {error}"),
        }
    }
    Ok(())
}

async fn send_doc_index(repo_root: &Path, store: &FsStore) -> Result<()> {
    let bottom_up_dir = repo_root.join("bottom_up");
    let docs_dir = bottom_up_dir.join(DOCS_DIR);
    tokio::fs::create_dir_all(&docs_dir)
        .await
        .with_context(|| format!("creating {}", docs_dir.display()))?;

    let endpoint_secret = load_or_create_endpoint_secret(&bottom_up_dir).await?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(endpoint_secret)
        .bind()
        .await
        .context("binding Iroh endpoint")?;
    let gossip = Gossip::builder().spawn(endpoint.clone());
    let docs = Docs::persistent(docs_dir)
        .spawn(endpoint.clone(), store.as_ref().clone(), gossip.clone())
        .await
        .context("spawning Iroh docs protocol")?;
    let doc = open_or_create_doc_index(&docs, &bottom_up_dir.join(DOC_INDEX_FILE)).await?;
    let author = docs
        .author_default()
        .await
        .context("getting default author")?;

    let app_hash = Hash::from_str(DEFAULT_APP_COLLECTION_HASH).context("parsing app hash")?;
    let root_hash =
        Hash::from_str(DEFAULT_ROOT_PAGE_COLLECTION_HASH).context("parsing root page hash")?;
    let pages_hash = Hash::from_str(DEFAULT_PAGES_COLLECTION_HASH).context("parsing pages hash")?;

    set_collection_hash(store, &doc, author, "app.collection", app_hash).await?;
    set_collection_hash(store, &doc, author, "root-page.collection", root_hash).await?;
    set_collection_hash(store, &doc, author, "pages.collection", pages_hash).await?;

    doc.start_sync(Vec::new())
        .await
        .context("starting document sync")?;

    let iroh_router = IrohRouter::builder(endpoint.clone())
        .accept(BLOBS_ALPN, BlobsProtocol::new(store, None))
        .accept(GOSSIP_ALPN, gossip)
        .accept(DOCS_ALPN, docs.clone())
        .spawn();

    let ticket = doc
        .share(ShareMode::Read, AddrInfoOptions::RelayAndAddresses)
        .await
        .context("sharing doc index read ticket")?;
    let provider = DocIndexProviderInfo {
        endpoint_id: endpoint.id().to_string(),
        endpoint_addr: format!("{:?}", endpoint.addr()),
        doc_namespace: doc.id().to_string(),
        read_ticket: ticket.to_string(),
    };
    persist_doc_index_provider(&bottom_up_dir.join(PROVIDER_INFO_FILE), &provider).await?;

    println!("doc index sender ready");
    println!("provider endpoint id: {}", provider.endpoint_id);
    println!("provider endpoint addr: {}", provider.endpoint_addr);
    println!("doc namespace: {}", provider.doc_namespace);
    println!("read ticket:\n{}", provider.read_ticket);
    println!(
        "provider/sync peer info persisted at {}",
        bottom_up_dir.join(PROVIDER_INFO_FILE).display()
    );
    println!("presenting collection-native TSS at http://127.0.0.1:4939/tss/");
    println!("press Ctrl-C to stop the sender and presenter");

    serve_presenter_until_ctrl_c(
        store.clone(),
        app_hash,
        root_hash,
        pages_hash,
        "127.0.0.1:4939",
    )
    .await?;
    iroh_router.shutdown().await?;
    Ok(())
}

async fn serve_presenter_until_ctrl_c(
    store: FsStore,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
    listen: &'static str,
) -> Result<()> {
    verify_collection(&store, app_hash, "sender presenter app").await?;
    verify_collection(&store, root_hash, "sender presenter root page").await?;
    verify_collection(&store, pages_hash, "sender presenter pages").await?;
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, _) = result.context("accepting HTTP presenter connection")?;
                let request_store = store.clone();
                tokio::spawn(async move {
                    if let Err(error) = handle_async_presenter_request(
                        request_store,
                        app_hash,
                        root_hash,
                        pages_hash,
                        stream,
                    ).await {
                        eprintln!("request failed: {error:?}");
                    }
                });
            }
            result = tokio::signal::ctrl_c() => {
                result.context("waiting for Ctrl-C")?;
                break;
            }
        }
    }
    Ok(())
}

async fn handle_async_presenter_request(
    store: FsStore,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
    stream: tokio::net::TcpStream,
) -> Result<()> {
    let mut reader = TokioBufReader::new(stream);
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .await
        .context("reading async request line")?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    loop {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .context("reading async header")?;
        if line.trim().is_empty() {
            break;
        }
    }
    let mut stream = reader.into_inner();
    let response = route_presenter_request(&store, app_hash, root_hash, pages_hash, &path).await;
    match response {
        Ok((status, content_type, body)) => {
            write_async_http_response(&mut stream, status, content_type, &body).await
        }
        Err(error) => {
            let body = format!("{}\n", error);
            write_async_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
            .await
        }
    }
}

async fn write_async_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let headers = if status == "302 Found" {
        format!(
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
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

async fn set_collection_hash(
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

async fn open_or_create_doc_index(
    docs: &Docs,
    active_doc_path: &Path,
) -> Result<iroh_docs::api::Doc> {
    if let Ok(namespace) = tokio::fs::read_to_string(active_doc_path).await {
        let namespace = iroh_docs::NamespaceId::from_str(namespace.trim())
            .context("invalid namespace in doc index file")?;
        return docs
            .open(namespace)
            .await?
            .context("persisted doc index could not be opened");
    }
    let doc = docs.create().await.context("creating doc index")?;
    tokio::fs::write(active_doc_path, doc.id().to_string())
        .await
        .with_context(|| format!("writing {}", active_doc_path.display()))?;
    Ok(doc)
}

async fn load_or_create_endpoint_secret(bottom_up_dir: &Path) -> Result<SecretKey> {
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

async fn persist_doc_index_provider(path: &Path, provider: &DocIndexProviderInfo) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(provider).context("encoding doc index provider info")?;
    tokio::fs::write(path, bytes)
        .await
        .with_context(|| format!("writing {}", path.display()))
}

async fn handle_presenter_request(
    store: &FsStore,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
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

    let response = route_presenter_request(store, app_hash, root_hash, pages_hash, path).await;
    match response {
        Ok((status, content_type, body)) => {
            write_http_response(&mut stream, status, content_type, &body)
        }
        Err(error) => {
            let body = format!("{}\n", error);
            write_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                body.as_bytes(),
            )
        }
    }
}

async fn route_presenter_request(
    store: &FsStore,
    app_hash: Hash,
    root_hash: Hash,
    pages_hash: Hash,
    path: &str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    if path == "/" || path == "/tss" {
        return Ok((
            "302 Found",
            "text/plain; charset=utf-8",
            b"see /tss/\n".to_vec(),
        ));
    }
    if path == "/root.json" {
        let config = RootConfig {
            app_collection_hash: app_hash.to_string(),
            root_page_collection_hash: root_hash.to_string(),
            pages_collection_hash: pages_hash.to_string(),
        };
        return Ok((
            "200 OK",
            "application/json",
            serde_json::to_vec_pretty(&config).context("encoding root config")?,
        ));
    }
    if let Some(hash) = path.strip_prefix("/collection/") {
        let hash = Hash::from_str(hash).context("parsing collection hash")?;
        let collection = Collection::load(hash, store.as_ref())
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
        return Ok((
            "200 OK",
            "application/json",
            serde_json::to_vec_pretty(&response).context("encoding collection response")?,
        ));
    }
    if let Some(rest) = path.strip_prefix("/blob/") {
        let (hash, name) = rest.split_once('/').unwrap_or((rest, "blob"));
        let hash = Hash::from_str(hash).context("parsing blob hash")?;
        let bytes = store.get_bytes(hash).await.context("reading blob")?;
        return Ok(("200 OK", mime_for_name(name), bytes.to_vec()));
    }
    if path == "/tss/" || path == "/tss/index.html" {
        return app_collection_entry(store, app_hash, "index.html", "text/html; charset=utf-8")
            .await;
    }
    if path == "/tss/styles.css" {
        return app_collection_entry(store, app_hash, "styles.css", "text/css; charset=utf-8")
            .await;
    }
    if path == "/tss/client.js" {
        return app_collection_entry(
            store,
            app_hash,
            "client.js",
            "application/javascript; charset=utf-8",
        )
        .await;
    }
    if path == "/tss/ckeditor.js" {
        return app_collection_entry(
            store,
            app_hash,
            "ckeditor.js",
            "application/javascript; charset=utf-8",
        )
        .await;
    }
    Ok((
        "404 Not Found",
        "text/plain; charset=utf-8",
        b"not found\n".to_vec(),
    ))
}

async fn app_collection_entry(
    store: &FsStore,
    app_hash: Hash,
    name: &str,
    content_type: &'static str,
) -> Result<(&'static str, &'static str, Vec<u8>)> {
    let collection = Collection::load(app_hash, store.as_ref())
        .await
        .context("loading app collection")?;
    let hash = collection_hash_by_name(&collection, name)?;
    let bytes = store
        .get_bytes(hash)
        .await
        .with_context(|| format!("reading app asset {name}"))?;
    Ok(("200 OK", content_type, bytes.to_vec()))
}

fn collection_hash_by_name(collection: &Collection, name: &str) -> Result<Hash> {
    collection
        .iter()
        .find_map(|(candidate, hash)| (candidate == name).then_some(*hash))
        .with_context(|| format!("collection has no entry named {name}"))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    if status == "302 Found" {
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nlocation: /tss/\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing redirect response headers")?;
    } else {
        write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .context("writing response headers")?;
    }
    stream.write_all(body).context("writing response body")
}

fn mime_for_name(name: &str) -> &'static str {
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

async fn verify_collection(store: &FsStore, hash: Hash, label: &str) -> Result<()> {
    let loaded = Collection::load(hash, store.as_ref())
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

fn repo_root() -> Result<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .context("bottom_up has no parent repo directory")
}

async fn add_file(
    store: &FsStore,
    collection: &mut Collection,
    name: &str,
    path: PathBuf,
) -> Result<()> {
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    add_bytes(store, collection, name, Bytes::from(bytes)).await
}

async fn add_url(
    store: &FsStore,
    collection: &mut Collection,
    name: &str,
    url: &str,
) -> Result<()> {
    let response = reqwest::get(url)
        .await
        .with_context(|| format!("fetching {url}"))?
        .error_for_status()
        .with_context(|| format!("fetching {url}"))?;
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("reading response body from {url}"))?;
    add_bytes(store, collection, name, bytes).await
}

async fn add_bytes(
    store: &FsStore,
    collection: &mut Collection,
    name: &str,
    bytes: Bytes,
) -> Result<()> {
    let size = bytes.len();
    println!("adding {name}: {size} bytes");
    let tag = store
        .add_bytes(bytes)
        .temp_tag()
        .await
        .with_context(|| format!("adding {name} to blob store"))?;
    store
        .tags()
        .create(HashAndFormat::from(tag.hash()))
        .await
        .with_context(|| format!("tagging {name} blob"))?;
    collection.push(name.to_string(), tag.hash());
    println!("added {name}: {} ({size} bytes)", tag.hash());
    Ok(())
}

async fn store_page_tree(
    store: &FsStore,
    pages_collection: &mut Collection,
    page_names: &mut HashSet<String>,
    namespace: &str,
    fallback_name: &str,
    depth: usize,
) -> Result<Hash> {
    let version = fetch_json::<PageVersion>(&format!(
        "{TSS_BASE_URL}/tss-docs/{namespace}/version/current.json"
    ))
    .await
    .with_context(|| format!("fetching version for {namespace}"))?;
    let page_name = version
        .col_name
        .unwrap_or_else(|| fallback_name.to_string());
    if !page_names.insert(page_name.clone()) {
        anyhow::bail!(
            "duplicate TSS page name {page_name:?}; pages collection expects unique names"
        );
    }
    let children = fetch_json::<PageChildren>(&format!(
        "{TSS_BASE_URL}/tss-docs/{namespace}/children.json"
    ))
    .await
    .with_context(|| format!("fetching children for {namespace}"))?;

    let mut child_hashes = Vec::new();
    for child in children.children.into_iter().filter(|child| !child.deleted) {
        let child_hash = Box::pin(store_page_tree(
            store,
            pages_collection,
            page_names,
            &child.namespace,
            &child.name,
            depth + 1,
        ))
        .await
        .with_context(|| format!("storing child page {}", child.name))?;
        child_hashes.push((child.name, child_hash));
    }

    let html = fetch_bytes(&format!("{TSS_BASE_URL}/tss-docs/{namespace}/presentation"))
        .await
        .with_context(|| format!("fetching presentation for {namespace}"))?;
    let mut collection = Collection::default();
    add_bytes(store, &mut collection, "presentation.html", html.clone()).await?;
    for asset_path in discover_image_assets(&html) {
        let url = asset_url(&asset_path);
        let bytes = fetch_bytes(&url)
            .await
            .with_context(|| format!("fetching asset {url}"))?;
        let name = collection_asset_name(&asset_path);
        add_bytes(store, &mut collection, &name, bytes).await?;
    }
    for (child_name, child_hash) in child_hashes {
        collection.push(format!("child::{child_name}"), child_hash);
    }

    let page_tag = collection
        .store(store.as_ref())
        .await
        .with_context(|| format!("storing page collection for {page_name}"))?;
    store
        .tags()
        .create(HashAndFormat::from((page_tag.hash(), BlobFormat::HashSeq)))
        .await
        .with_context(|| format!("tagging page collection for {page_name}"))?;
    let indent = "  ".repeat(depth);
    println!(
        "{indent}page {page_name} ({namespace}) collection hash: {}",
        page_tag.hash()
    );
    verify_collection(store, page_tag.hash(), &format!("page {page_name}")).await?;
    pages_collection.push(format!("page::{page_name}"), page_tag.hash());
    Ok(page_tag.hash())
}

async fn fetch_json<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T> {
    let bytes = fetch_bytes(url).await?;
    serde_json::from_slice(&bytes).with_context(|| format!("decoding JSON from {url}"))
}

async fn fetch_bytes(url: &str) -> Result<Bytes> {
    let response = reqwest::get(url)
        .await
        .with_context(|| format!("fetching {url}"))?
        .error_for_status()
        .with_context(|| format!("fetching {url}"))?;
    response
        .bytes()
        .await
        .with_context(|| format!("reading response body from {url}"))
}

fn discover_image_assets(html: &[u8]) -> Vec<String> {
    let Ok(html) = std::str::from_utf8(html) else {
        return Vec::new();
    };
    let mut assets = Vec::new();
    for attr in ["src", "href"] {
        let needle = format!("{attr}=");
        let mut rest = html;
        while let Some(index) = rest.find(&needle) {
            rest = &rest[index + needle.len()..];
            let Some(quote) = rest.chars().next().filter(|ch| *ch == '"' || *ch == '\'') else {
                continue;
            };
            rest = &rest[quote.len_utf8()..];
            let Some(end) = rest.find(quote) else {
                break;
            };
            let value = &rest[..end];
            if is_image_asset(value) && !assets.iter().any(|asset| asset == value) {
                assets.push(value.to_string());
            }
            rest = &rest[end + quote.len_utf8()..];
        }
    }
    assets
}

fn is_image_asset(value: &str) -> bool {
    let lower = value
        .split('?')
        .next()
        .unwrap_or(value)
        .to_ascii_lowercase();
    lower.starts_with("/tss-files/images/")
        || lower.starts_with("images/")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".svg")
}

fn asset_url(path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if path.starts_with('/') {
        format!("{TSS_BASE_URL}{path}")
    } else {
        format!("{TSS_BASE_URL}/tss-files/{path}")
    }
}

fn collection_asset_name(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    let image_name = path
        .strip_prefix("/tss-files/images/")
        .or_else(|| path.strip_prefix("images/"))
        .unwrap_or(path)
        .trim_start_matches('/');
    format!("images::{image_name}")
}

#[derive(Deserialize)]
struct RootLink {
    namespace: String,
}

#[derive(Deserialize)]
struct PageVersion {
    col_name: Option<String>,
}

#[derive(Deserialize)]
struct PageChildren {
    children: Vec<PageChild>,
}

#[derive(Deserialize)]
struct PageChild {
    name: String,
    namespace: String,
    #[serde(default)]
    deleted: bool,
}

#[derive(Serialize)]
struct RootConfig {
    app_collection_hash: String,
    root_page_collection_hash: String,
    pages_collection_hash: String,
}

#[derive(Serialize)]
struct CollectionResponse {
    hash: String,
    entries: Vec<CollectionEntryResponse>,
}

#[derive(Serialize)]
struct CollectionEntryResponse {
    name: String,
    hash: String,
}

#[derive(Serialize)]
struct DocIndexProviderInfo {
    endpoint_id: String,
    endpoint_addr: String,
    doc_namespace: String,
    read_ticket: String,
}
