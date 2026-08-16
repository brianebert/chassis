const API_BASE = new URL('.', window.location.href);

function apiUrl(path){
  return new URL(path, API_BASE).toString();
}

async function loadRootConfig(){
  return fetch(apiUrl('root.json'), {cache: 'no-store'}).then(response => {
    if(!response.ok) throw new Error(`Root returned HTTP ${response.status}`);
    return response.json();
  });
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
  return fetch(apiUrl(`collection/${encodeURIComponent(hash)}`), {cache: 'no-store'})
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
    next.pages_collection_hash !== ROOT.pages_collection_hash ||
    next.app_collection_hash !== ROOT.app_collection_hash;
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
    const next = await loadRootConfig();
    if(!rootConfigChanged(next)) return;
    if(isEditing){
      pendingRootConfig = next;
      setOutput('archiveTicket', 'Remote update available after editing.');
      return;
    }
    await applyRootConfig(next);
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

async function saveCurrentPage(){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const activeEditor = await createEditor(currentPage);
  const html = activeEditor.getData();
  const result = await postDocumentEdit('/save-page', {
    page_hash: currentLink.namespace,
    page_name: currentPage.colName || currentLink.colName || 'root',
    html,
    path: currentPath()
  }, 'Save page');
  await applyDocumentEditResult(result);
  setOutput('archiveTicket', `Saved ${currentPage.colName || 'page'}`);
}

async function postDocumentEdit(endpoint, payload, label){
  if(!CAN_WRITE) throw new Error('This copy was imported read-only.');
  const response = await fetch(apiUrl(endpoint.replace(/^\//, '')), {
    method: 'POST',
    headers: {'content-type': 'application/json'},
    body: JSON.stringify(payload)
  });
  return responseJson(response, label);
}

async function applyDocumentEditResult(result){
  rootLink = {namespace: result.root_page_collection_hash, colName: 'root'};
  const newPath = result.path || [];
  parentStack.length = 0;
  for(const row of newPath.slice(0, -1))
    parentStack.push({namespace: row.hash, colName: row.name});
  const last = newPath[newPath.length - 1] || {hash: result.page_collection_hash, name: currentPage.colName};
  await render({namespace: last.hash, colName: last.name});
  refreshPageSelectInBackground();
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
    const name = cleanName('pageName');
    const result = await postDocumentEdit('/add-child-page', {path: currentPath(), name}, 'Add child page');
    await applyDocumentEditResult(result);
    setOutput('archiveTicket', `Added ${name}`);
  } else if(action === 'linkPage'){
    const name = cleanName('linkName');
    const hash = cleanHash('linkAddress');
    const result = await postDocumentEdit('/link-page', {path: currentPath(), name, hash}, 'Link page');
    await applyDocumentEditResult(result);
    setOutput('archiveTicket', `Linked ${name}`);
  } else if(action === 'unlinkPage'){
    const name = cleanName('unlinkName');
    const result = await postDocumentEdit('/unlink-page', {path: currentPath(), name}, 'Unlink page');
    await applyDocumentEditResult(result);
    setOutput('archiveTicket', `Unlinked ${name}`);
  } else if(action === 'rmPage'){
    if(parentStack.length === 0) throw new Error('The root page cannot be deleted.');
    const hash = cleanHash('rmAddress');
    const result = await postDocumentEdit('/delete-page', {path: currentPath(), hash}, 'Delete page');
    await applyDocumentEditResult(result);
    setOutput('archiveTicket', 'Deleted page link');
  } else if(action === 'renamePage'){
    const name = cleanName('newName');
    const result = await postDocumentEdit('/rename-page', {path: currentPath(), name}, 'Rename page');
    await applyDocumentEditResult(result);
    setOutput('archiveTicket', `Renamed ${name}`);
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
