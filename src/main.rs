use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bytes::Bytes;
use iroh_blobs::{format::collection::Collection, store::fs::FsStore, Hash};
use serde::Deserialize;

const STORE_DIR: &str = ".iroh-blobs";
const TSS_BASE_URL: &str = "http://127.0.0.1:4929";
const CKEDITOR_URL: &str = "http://127.0.0.1:4929/tss/ckeditor.js";

#[tokio::main]
async fn main() -> Result<()> {
    let repo_root = repo_root()?;
    let store = FsStore::load(repo_root.join("bottom_up").join(STORE_DIR))
        .await
        .context("opening bottom_up filesystem blob store")?;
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
    add_file(
        &store,
        &mut app_collection,
        "client.js",
        repo_root.join("migration/tss-iroh/hierarchy_client.js"),
    )
    .await?;
    add_url(&store, &mut app_collection, "ckeditor.js", CKEDITOR_URL).await?;

    let collection_tag = app_collection
        .store(store.as_ref())
        .await
        .context("storing app collection")?;
    println!("app collection hash: {}", collection_tag.hash());
    verify_collection(&store, collection_tag.hash(), "app").await?;

    let root = fetch_json::<RootLink>(&format!("{TSS_BASE_URL}/tss-files/hierarchy/root.json"))
        .await
        .context("fetching TSS root link")?;
    let page_hash = store_page_tree(&store, &root.namespace, "root", 0).await?;
    println!("root page collection hash: {page_hash}");

    Ok(())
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
    let tag = store
        .add_bytes(bytes)
        .temp_tag()
        .await
        .with_context(|| format!("adding {name} to blob store"))?;
    collection.push(name.to_string(), tag.hash());
    println!("added {name}: {} ({size} bytes)", tag.hash());
    Ok(())
}

async fn store_page_tree(
    store: &FsStore,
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
    let children = fetch_json::<PageChildren>(&format!(
        "{TSS_BASE_URL}/tss-docs/{namespace}/children.json"
    ))
    .await
    .with_context(|| format!("fetching children for {namespace}"))?;

    let mut child_hashes = Vec::new();
    for child in children.children.into_iter().filter(|child| !child.deleted) {
        let child_hash = Box::pin(store_page_tree(
            store,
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
    let indent = "  ".repeat(depth);
    println!(
        "{indent}page {page_name} ({namespace}) collection hash: {}",
        page_tag.hash()
    );
    verify_collection(store, page_tag.hash(), &format!("page {page_name}")).await?;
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
