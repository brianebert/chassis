const API_BASE = new URL('.', window.location.href);

function apiUrl(path){
  return new URL(path, API_BASE).toString();
}

function responseJson(response, label){
  if(!response.ok) throw new Error(`${label} returned HTTP ${response.status}`);
  return response.json();
}

function responseText(response, label){
  if(!response.ok) throw new Error(`${label} returned HTTP ${response.status}`);
  return response.text();
}

// ---------------------------------------------------------------------------
// Generic chassis API primitives - none of this is tss-specific. Every other
// app (chat, anything future) reads/writes through the exact same routes.

async function apiPostJson(path, payload){
  const response = await fetch(apiUrl(path), {
    method: 'POST',
    headers: {'content-type': 'application/json'},
    body: JSON.stringify(payload)
  });
  return responseJson(response, `POST ${path}`);
}

async function uploadBlob(bytes){
  const body = typeof bytes === 'string' ? new TextEncoder().encode(bytes) : bytes;
  const response = await fetch(apiUrl('blob'), {method: 'POST', body});
  return responseJson(response, 'Upload blob'); // {hash, size}
}

async function patchCollection(base, upsert, remove){
  const payload = {upsert: upsert || [], remove: remove || []};
  if(base) payload.base = base;
  return apiPostJson('collection', payload); // {hash, size}
}

async function publishDocKey(key, hashSize){
  return apiPostJson(`doc/${key}`, {hash: hashSize.hash, size: hashSize.size});
}

async function fetchDocEntry(key){
  const entries = await fetch(apiUrl(`doc?prefix=${encodeURIComponent(key)}`), {cache: 'no-store'})
    .then(response => responseJson(response, `doc ${key}`));
  const entry = entries.find(candidate => candidate.key === key);
  if(!entry) throw new Error(`No ${key} entry`);
  return {hash: entry.hash, size: entry.size};
}

async function loadCollection(hash){
  return fetch(apiUrl(`collection/${encodeURIComponent(hash)}`), {cache: 'no-store'})
    .then(response => responseJson(response, `Collection ${hash}`));
}

// ---------------------------------------------------------------------------
// tss's page-tree model, entirely client-side: a page is a Collection with a
// `presentation.html` entry and `child::<name>` entries pointing at
// sub-pages; `root-page.collection` is the tree's root; `pages.collection`
// is a flat `page::<name>` -> hash index kept alongside it. Every mutation
// below is built purely from `patchCollection`/`uploadBlob`/`publishDocKey` -
// chassis has no idea any of this is happening.

function escapeHtml(value){
  return value
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

async function createPage(name){
  const html = `<h1>${escapeHtml(name)}</h1><p></p>`;
  const presentation = await uploadBlob(html);
  return patchCollection(null, [{name: 'presentation.html', hash: presentation.hash}], []);
}

/// Rebuilds one page collection: optionally replaces `presentation.html`,
/// and/or upserts/removes `child::<name>` entries by name (never match_hash -
/// mirrors the server's old `rebuild_page_collection_with_children` exactly,
/// which always matched children by name, including for renames: an upsert
/// under the new name plus a removal of the old one in the same call).
async function rebuildWithChildren(baseHash, presentationHash, childUpserts, childRemovals){
  const upsert = [];
  if(presentationHash) upsert.push({name: 'presentation.html', hash: presentationHash});
  for(const [name, hash] of childUpserts || []) upsert.push({name: `child::${name}`, hash});
  const remove = (childRemovals || []).map(name => ({name: `child::${name}`}));
  return patchCollection(baseHash, upsert, remove);
}

/// Walks from `path`'s leaf (whose hash just changed to `newLeafHashSize`) up
/// through every ancestor, rebuilding each one's `child::<name>` entry to
/// point at the new hash below it - mirrors the server's old
/// `rebuild_path_after_current_page_change`. Returns the new root hash+size,
/// the path with every hash updated, and the list of {name, oldHash,
/// newHash} changes (needed to keep pages.collection's flat index in sync).
async function walkAncestorsAndRebuild(path, oldLeafHash, newLeafHashSize){
  if(path.length === 0) throw new Error('request path is empty');
  const leaf = path[path.length - 1];
  if(leaf.hash !== oldLeafHash) throw new Error('request path leaf does not match current page hash');
  const changedPages = [{name: leaf.name, oldHash: oldLeafHash, newHash: newLeafHashSize.hash}];
  const newPath = path.map(row => ({...row}));
  newPath[newPath.length - 1].hash = newLeafHashSize.hash;

  let childName = leaf.name;
  let childNewHashSize = newLeafHashSize;
  for(let index = path.length - 2; index >= 0; index--){
    const parent = path[index];
    const parentNewHashSize = await rebuildWithChildren(parent.hash, null, [[childName, childNewHashSize.hash]], []);
    changedPages.push({name: parent.name, oldHash: parent.hash, newHash: parentNewHashSize.hash});
    newPath[index].hash = parentNewHashSize.hash;
    childName = parent.name;
    childNewHashSize = parentNewHashSize;
  }
  return {rootPageHashSize: childNewHashSize, path: newPath, changedPages};
}

/// Patches pages.collection's flat `page::<name>` index: `changedPages`
/// entries (pages whose hash changed but kept their name, from the ancestor
/// cascade above) are replaced by matching on their *old* hash via
/// `match_hash` - safe because a cascade never renames a page, only points
/// its parent at a new child hash. `edits` are explicit add/remove/rename
/// operations on the index by name.
///
/// Removals are matched by name only, deliberately never by hash: two
/// different index names can point at the same content hash (that's what
/// `linkPage` creates), and chassis's generic collection patch removes an
/// entry if EITHER its name OR its hash matches - a hash-based removal spec
/// here would silently delete every other name sharing that hash too. The
/// server-side code this replaced had exactly that bug (`PageIndexEdit`'s
/// `removes()` matched by name-or-hash); caught it live while testing this
/// migration (deleting a page also erased a sibling link to the same
/// content) and fixed it here rather than reproducing it faithfully.
async function updatePagesIndex(pagesHash, changedPages, edits){
  const upsert = changedPages.map(change => ({
    name: `page::${change.name}`,
    hash: change.newHash,
    match_hash: change.oldHash
  }));
  const remove = [];
  for(const edit of edits || []){
    if(edit.type === 'remove') remove.push({name: `page::${edit.name}`});
    else upsert.push({name: `page::${edit.name}`, hash: edit.hash});
  }
  return patchCollection(pagesHash, upsert, remove);
}

/// Publishes a completed mutation's two doc keys, plus the undo pointer -
/// mirrors the server's old `publish_document_mutation`. Same ordering, same
/// three separate `doc.set_hash`-equivalent calls (iroh-docs entries are
/// per-key; there was never a cross-key transaction to preserve).
async function publishMutation(rootPageHashSize, pagesHashSize){
  await publishDocKey('last-root-page.collection', {
    hash: ROOT.root_page_collection_hash,
    size: ROOT.root_page_collection_size
  });
  await publishDocKey('root-page.collection', rootPageHashSize);
  await publishDocKey('pages.collection', pagesHashSize);
}

async function unlinkPageAt(path, name, removeFromIndex){
  const parent = path[path.length - 1];
  const current = await loadCollection(parent.hash);
  const removedEntry = current.entries.find(entry => entry.name === `child::${name}`);
  if(!removedEntry) throw new Error('parent has no child with that name');
  const parentNewHashSize = await rebuildWithChildren(parent.hash, null, [], [name]);
  const {rootPageHashSize, path: newPath, changedPages} =
    await walkAncestorsAndRebuild(path, parent.hash, parentNewHashSize);
  const edits = removeFromIndex ? [{type: 'remove', name, hash: removedEntry.hash}] : [];
  const pagesNewHashSize = await updatePagesIndex(ROOT.pages_collection_hash, changedPages, edits);
  await publishMutation(rootPageHashSize, pagesNewHashSize);
  return {
    page_collection_hash: parentNewHashSize.hash,
    root_page_collection_hash: rootPageHashSize.hash,
    root_page_collection_size: rootPageHashSize.size,
    pages_collection_hash: pagesNewHashSize.hash,
    pages_collection_size: pagesNewHashSize.size,
    path: newPath
  };
}

// ---------------------------------------------------------------------------
// UI state and rendering (unchanged in spirit from the original client - only
// the network layer above changed).

async function loadRootConfig(){
  const [rootPage, pages, ticket] = await Promise.all([
    fetchDocEntry('root-page.collection'),
    fetchDocEntry('pages.collection'),
    fetch(apiUrl('ticket'), {cache: 'no-store'}).then(response => responseJson(response, 'ticket'))
  ]);
  return {
    root_page_collection_hash: rootPage.hash,
    root_page_collection_size: rootPage.size,
    pages_collection_hash: pages.hash,
    pages_collection_size: pages.size,
    can_write: !!ticket.write_ticket
  };
}

// Live-refresh only needs to notice a hash change - can_write is a fixed
// property of this sidecar's replica for the life of the page, so unlike
// loadRootConfig this never re-derives it (no repeated /ticket capability
// checks every 1.5s).
async function pollRootHashes(){
  const [rootPage, pages] = await Promise.all([
    fetchDocEntry('root-page.collection'),
    fetchDocEntry('pages.collection')
  ]);
  return {
    root_page_collection_hash: rootPage.hash,
    root_page_collection_size: rootPage.size,
    pages_collection_hash: pages.hash,
    pages_collection_size: pages.size
  };
}

let ROOT = await loadRootConfig();
const EDIT_LOCK = 'iroh-collection-presenter';
const CAN_WRITE = !!ROOT.can_write;
let rootLink = {namespace: ROOT.root_page_collection_hash, colName: 'root'};
let currentLink = rootLink;
let currentPage = null;
let parentStack = [];
let editor = null;
let isEditing = false;
let liveRefreshInFlight = false;
let pendingRootConfig = null;
window.collab ||= {};
window.collab.saveData ||= async () => {};

function abbreviateAddress(address){
  return address && address.length > 24 ? `${address.slice(0, 10)}...${address.slice(-10)}` : address;
}

function entryMap(collection){
  return new Map(collection.entries.map(entry => [entry.name, entry.hash]));
}

function rewriteAssetRefs(html, entries){
  let rewritten = html;
  for(const [name, hash] of entries){
    if(!name.startsWith('images::')) continue;
    const imageName = name.slice('images::'.length);
    const url = apiUrl(`blob/${hash}/${encodeURIComponent(imageName)}`);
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
  const html = await fetch(apiUrl(`blob/${presentationHash}/presentation.html`), {cache: 'no-store'})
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
  editButton.disabled = !CAN_WRITE;
  editButton.title = CAN_WRITE ? 'Open the local editor view.' : 'This copy was imported read-only.';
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
  if(!CAN_WRITE) editor.enableReadOnlyMode(EDIT_LOCK);
  return editor;
}

function setEditMode(editing){
  isEditing = editing;
  document.getElementById('editButton').hidden = editing;
  const editSelect = document.getElementById('editSelect');
  editSelect.hidden = !editing;
  document.getElementById('saveButton').disabled = !editing || !CAN_WRITE;
  if(!editing){
    editSelect.value = '';
    for(const element of document.querySelectorAll('.documentEdits'))
      element.hidden = true;
    document.getElementById('saveButton').onclick = () => saveCurrentPage().catch(reportError);
    if(pendingRootConfig){
      const next = pendingRootConfig;
      pendingRootConfig = null;
      applyRootConfig(next).catch(reportError);
    }
  }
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

function rootConfigChanged(next){
  return next.root_page_collection_hash !== ROOT.root_page_collection_hash ||
    next.pages_collection_hash !== ROOT.pages_collection_hash;
}

async function resolveCurrentPathOnRoot(pathRows, nextRootHash){
  let link = {namespace: nextRootHash, colName: 'root'};
  const nextParentStack = [];
  for(const row of pathRows.slice(1)){
    const page = await loadPageMetadata(link);
    const child = page.links?.[row.name];
    if(!child) break;
    nextParentStack.push(link);
    link = child;
  }
  return {link, parentStack: nextParentStack};
}

async function applyRootConfig(next){
  const pathRows = currentPath();
  ROOT = next;
  rootLink = {namespace: ROOT.root_page_collection_hash, colName: 'root'};
  const resolved = await resolveCurrentPathOnRoot(pathRows, rootLink.namespace);
  parentStack.length = 0;
  parentStack.push(...resolved.parentStack);
  await render(resolved.link);
  refreshPageSelectInBackground();
}

async function checkForLiveRefresh(){
  if(liveRefreshInFlight) return;
  liveRefreshInFlight = true;
  try {
    const next = await pollRootHashes();
    if(!rootConfigChanged(next)) return;
    if(isEditing){
      pendingRootConfig = {...ROOT, ...next};
      setOutput('archiveTicket', 'Remote update available after editing.');
      return;
    }
    await applyRootConfig({...ROOT, ...next});
  } catch(error) {
    console.warn('TSS live refresh failed', error);
  } finally {
    liveRefreshInFlight = false;
  }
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

function currentPath(){
  return [...parentStack, currentLink].map(link => ({
    name: link.colName || '',
    hash: link.namespace
  }));
}

async function applyDocumentEditResult(result){
  ROOT = {
    ...ROOT,
    root_page_collection_hash: result.root_page_collection_hash,
    root_page_collection_size: result.root_page_collection_size,
    pages_collection_hash: result.pages_collection_hash,
    pages_collection_size: result.pages_collection_size
  };
  rootLink = {namespace: ROOT.root_page_collection_hash, colName: 'root'};
  const newPath = result.path || [];
  parentStack.length = 0;
  for(const row of newPath.slice(0, -1))
    parentStack.push({namespace: row.hash, colName: row.name});
  const last = newPath[newPath.length - 1] || {hash: result.page_collection_hash, name: currentPage.colName};
  await render({namespace: last.hash, colName: last.name});
  refreshPageSelectInBackground();
}

async function saveCurrentPage(){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const activeEditor = await createEditor(currentPage);
  const html = activeEditor.getData();
  const path = currentPath();
  const leaf = path[path.length - 1];
  const presentation = await uploadBlob(html);
  const leafNewHashSize = await rebuildWithChildren(leaf.hash, presentation.hash, [], []);
  const {rootPageHashSize, path: newPath, changedPages} =
    await walkAncestorsAndRebuild(path, leaf.hash, leafNewHashSize);
  const pagesNewHashSize = await updatePagesIndex(ROOT.pages_collection_hash, changedPages, []);
  await publishMutation(rootPageHashSize, pagesNewHashSize);
  await applyDocumentEditResult({
    page_collection_hash: leafNewHashSize.hash,
    root_page_collection_hash: rootPageHashSize.hash,
    root_page_collection_size: rootPageHashSize.size,
    pages_collection_hash: pagesNewHashSize.hash,
    pages_collection_size: pagesNewHashSize.size,
    path: newPath
  });
  setOutput('archiveTicket', `Saved ${currentPage.colName || 'page'}`);
}

async function addChildPage(name){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const newPageHashSize = await createPage(name);
  const path = currentPath();
  const parent = path[path.length - 1];
  const parentNewHashSize = await rebuildWithChildren(parent.hash, null, [[name, newPageHashSize.hash]], []);
  const {rootPageHashSize, path: newPath, changedPages} =
    await walkAncestorsAndRebuild(path, parent.hash, parentNewHashSize);
  const pagesNewHashSize = await updatePagesIndex(
    ROOT.pages_collection_hash, changedPages, [{type: 'upsert', name, hash: newPageHashSize.hash}]
  );
  await publishMutation(rootPageHashSize, pagesNewHashSize);
  newPath.push({name, hash: newPageHashSize.hash});
  await applyDocumentEditResult({
    page_collection_hash: newPageHashSize.hash,
    root_page_collection_hash: rootPageHashSize.hash,
    root_page_collection_size: rootPageHashSize.size,
    pages_collection_hash: pagesNewHashSize.hash,
    pages_collection_size: pagesNewHashSize.size,
    path: newPath
  });
  setOutput('archiveTicket', `Added ${name}`);
}

async function linkPage(name, hash){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  await loadCollection(hash); // fails loudly if the linked page isn't resolvable
  const path = currentPath();
  const parent = path[path.length - 1];
  const parentNewHashSize = await rebuildWithChildren(parent.hash, null, [[name, hash]], []);
  const {rootPageHashSize, path: newPath, changedPages} =
    await walkAncestorsAndRebuild(path, parent.hash, parentNewHashSize);
  const pagesNewHashSize = await updatePagesIndex(
    ROOT.pages_collection_hash, changedPages, [{type: 'upsert', name, hash}]
  );
  await publishMutation(rootPageHashSize, pagesNewHashSize);
  newPath.push({name, hash});
  await applyDocumentEditResult({
    page_collection_hash: hash,
    root_page_collection_hash: rootPageHashSize.hash,
    root_page_collection_size: rootPageHashSize.size,
    pages_collection_hash: pagesNewHashSize.hash,
    pages_collection_size: pagesNewHashSize.size,
    path: newPath
  });
  setOutput('archiveTicket', `Linked ${name}`);
}

async function unlinkPage(name){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const result = await unlinkPageAt(currentPath(), name, false);
  await applyDocumentEditResult(result);
  setOutput('archiveTicket', `Unlinked ${name}`);
}

async function deleteCurrentPage(){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const path = currentPath();
  if(path.length < 2) throw new Error('The root page cannot be deleted.');
  const leaf = path[path.length - 1];
  const result = await unlinkPageAt(path.slice(0, -1), leaf.name, true);
  await applyDocumentEditResult(result);
  setOutput('archiveTicket', 'Deleted page link');
}

async function renamePage(newName){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const path = currentPath();
  const leaf = path[path.length - 1];
  const previousName = leaf.name;
  let rootPageHashSize;
  let changedPages;
  let newPath;
  if(path.length === 1){
    rootPageHashSize = {hash: leaf.hash, size: ROOT.root_page_collection_size};
    changedPages = [];
    newPath = [{name: newName, hash: leaf.hash}];
  } else {
    const parentPath = path.slice(0, -1);
    const parent = parentPath[parentPath.length - 1];
    const parentNewHashSize = await rebuildWithChildren(parent.hash, null, [[newName, leaf.hash]], [previousName]);
    const walked = await walkAncestorsAndRebuild(parentPath, parent.hash, parentNewHashSize);
    rootPageHashSize = walked.rootPageHashSize;
    changedPages = walked.changedPages;
    newPath = [...walked.path, {name: newName, hash: leaf.hash}];
  }
  const pagesNewHashSize = await updatePagesIndex(ROOT.pages_collection_hash, changedPages, [
    {type: 'remove', name: previousName, hash: leaf.hash},
    {type: 'upsert', name: newName, hash: leaf.hash}
  ]);
  await publishMutation(rootPageHashSize, pagesNewHashSize);
  await applyDocumentEditResult({
    page_collection_hash: leaf.hash,
    root_page_collection_hash: rootPageHashSize.hash,
    root_page_collection_size: rootPageHashSize.size,
    pages_collection_hash: pagesNewHashSize.hash,
    pages_collection_size: pagesNewHashSize.size,
    path: newPath
  });
  setOutput('archiveTicket', `Renamed ${newName}`);
}

function selectedEditAction(){
  return document.getElementById('editSelect').value;
}

function cleanName(id){
  const value = document.getElementById(id).value.trim();
  if(!value) throw new Error('Page name is required.');
  if(/^home$/i.test(value) || /^up$/i.test(value)) throw new Error('Page name is reserved.');
  if(value.includes('::')) throw new Error('Page name cannot contain ::.');
  return value;
}

function cleanHash(id){
  const value = document.getElementById(id).value.trim();
  if(!value) throw new Error('Page address is required.');
  return value;
}

async function runSelectedDocumentEdit(){
  const action = selectedEditAction();
  if(action === 'newPage'){
    await addChildPage(cleanName('pageName'));
  } else if(action === 'linkPage'){
    await linkPage(cleanName('linkName'), cleanHash('linkAddress'));
  } else if(action === 'unlinkPage'){
    await unlinkPage(cleanName('unlinkName'));
  } else if(action === 'rmPage'){
    if(parentStack.length === 0) throw new Error('The root page cannot be deleted.');
    await deleteCurrentPage();
  } else if(action === 'renamePage'){
    await renamePage(cleanName('newName'));
  } else {
    await saveCurrentPage();
  }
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
document.getElementById('saveButton').onclick = () => saveCurrentPage().catch(reportError);
document.getElementById('editSelect').onchange = event => {
  for(const element of document.querySelectorAll('.documentEdits'))
    element.hidden = element.id !== event.target.value;
  document.getElementById('saveButton').onclick = () => runSelectedDocumentEdit().catch(reportError);
};
await render(rootLink);
refreshPageSelectInBackground();
setInterval(checkForLiveRefresh, 1500);
