use super::*;

pub(crate) const IMPORT_TICKET_PAGE: &str = include_str!("pages/import_ticket.html");

/// The chassis icon (the blueprint chassis, turned on its side), 88px JPEG
/// as base64, for the landing page's title line.
const CHASSIS_ICON_JPEG_BASE64: &str = include_str!("pages/chassis_icon.jpg.b64");

/// Scans the root document's `apps/` prefix for every currently-published
/// entry, keyed by namespace - used by `landing_page` to split known
/// documents into published ("apps") vs merely locally-known ("Imported").
/// Same local-only, best-effort posture as `find_other_name_for_namespace`:
/// skips anything not already hydrated rather than forcing a fetch. Returns
/// an empty map if there's no root document configured or it isn't local
/// yet - the landing page still renders fine, everything just falls into
/// Imported, matching today's behavior with no `BOTTOM_UP_ROOT_TICKET` set.
pub(crate) async fn published_apps_by_namespace(
    store: &FsStore,
    docs: &Docs,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> HashMap<String, AppsDirectoryEntry> {
    let mut result = HashMap::new();
    let Some(root_namespace) = root_namespace else {
        return result;
    };
    // A new root: the Published list this chassis built from payments.
    if root_has_publications(docs, root_namespace).await {
        for app in published_list().map(|list| list.apps.clone()).unwrap_or_default() {
            let description = match app_description(store, docs, &app.namespace).await {
                Some(description) => Some(description),
                None => app.description.clone(),
            };
            result.insert(
                app.namespace.clone(),
                AppsDirectoryEntry {
                    name: app.name,
                    namespace: app.namespace,
                    read_ticket: app.read_ticket,
                    proof: String::new(),
                    description,
                    order: None,
                },
            );
        }
        return result;
    }
    let Ok(Some(root_doc)) = docs.open(root_namespace).await else {
        return result;
    };
    let Ok(entries) = root_doc
        .get_many(Query::single_latest_per_key().key_prefix(APPS_KEY_PREFIX))
        .await
    else {
        return result;
    };
    tokio::pin!(entries);
    while let Some(Ok(entry)) = entries.next().await {
        if entry.content_len() == 0 {
            continue; // tombstone
        }
        let Ok(bytes) = store.get_bytes(entry.content_hash()).await else {
            continue;
        };
        let Ok(published) = serde_json::from_slice::<AppsDirectoryEntry>(&bytes) else {
            continue;
        };
        result.insert(published.namespace.clone(), published);
    }
    result
}

/// Read-ticket button always shown; write-ticket button only when this
/// chassis actually holds a `NamespaceSecret` for the namespace (i.e.
/// `can_write`) - there's nothing to write-ticket otherwise. Both fetch the
/// same `GET .../ticket` response and each displays only its own field
/// client-side (see the click handler below), so copying one never hands
/// out more access than it says it does.
pub(crate) fn ticket_buttons_html(name: &str, can_write: bool) -> String {
    if can_write {
        format!(
            r#"<button class="ticket-read-btn" data-name="{name}">Read ticket</button> <button class="ticket-write-btn" data-name="{name}">Write ticket</button>"#
        )
    } else {
        format!(r#"<button class="ticket-read-btn" data-name="{name}">Read ticket</button>"#)
    }
}

pub(crate) async fn landing_page(
    provider: &ProviderInfo,
    store: &FsStore,
    docs: &Docs,
    root_namespace: Option<iroh_docs::NamespaceId>,
) -> String {
    let prefix = path_prefix();
    let published = published_apps_by_namespace(store, docs, root_namespace).await;
    // A new root: publishing is paid, the list is ordered by payment, and
    // the owner of a paid app sees when its current code isn't paid for.
    let paid_mode = match root_namespace {
        Some(root_namespace) => root_has_publications(docs, root_namespace).await,
        None => false,
    };
    let list = if paid_mode { published_list() } else { None };
    let minimum_fee = list
        .as_ref()
        .and_then(|list| list.pricing.as_ref())
        .and_then(|pricing| pricing.current_minimum());
    let fee_input = |class: &str| match minimum_fee {
        Some(minimum) => format!(
            r#" <label>fee $<input class="{class}" type="number" min="{minimum}" step="0.01" value="{minimum}" style="width:5rem"></label>"#
        ),
        None => String::new(),
    };

    // (place in the Published list, row) - sorted below.
    let mut app_rows_ordered: Vec<(usize, String, String)> = Vec::new();
    let mut app_rows = String::new();
    let mut imported_rows = String::new();
    for (namespace, doc) in &provider.doc_namespace {
        if !doc.listed {
            continue;
        }
        // write_ticket presence is what actually gates whether this
        // chassis's own /apps calls (publish, delete, edit-description) can
        // succeed - see handle_publish_app/handle_delete_app - so it's also
        // the right signal for which controls to even show. Best-effort,
        // not exact: delete is really gated on root-doc entry authorship,
        // which usually but not always tracks write-ticket possession (same
        // caveat already documented on find_other_name_for_namespace).
        let can_write = doc.write_ticket.is_some();
        // Named route, not the raw /documents/<ns>/ one: that route serves
        // the same app-shell HTML (index.html, including this same
        // app.collection's asset files), but this app's own relative asset
        // references (e.g. index.html's `<script src="./chat.js">`) only
        // resolve correctly from the URL depth the named route sits at -
        // from /documents/<ns>/ instead, ./chat.js resolves to
        // /documents/<ns>/chat.js, a route this app doesn't serve, 404ing.
        let name = escape_html(&doc.name);
        let ns = escape_html(namespace);
        if let Some(entry) = published.get(namespace) {
            let description = entry.description.clone().unwrap_or_default();
            let name_line = if can_write {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> <input class="desc-input" type="text" value="{d}" placeholder="description"> <button class="save-desc-btn" data-name="{name}" data-namespace="{ns}" disabled>Save</button>"#,
                    d = escape_html(&description),
                )
            } else if !description.is_empty() {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> {d}"#,
                    d = escape_html(&description)
                )
            } else {
                format!(r#"<a href="{prefix}/{name}/">{name}</a>"#)
            };
            let paid = list.as_ref().and_then(|list| list.by_namespace(namespace));
            let grandfathered = paid.is_some_and(|app| app.grandfathered);
            let delete_html = if can_write && !grandfathered {
                let label = if paid_mode { "Withdraw" } else { "Delete" };
                format!(r#" <button class="delete-btn" data-name="{name}">{label}</button>"#)
            } else {
                String::new()
            };
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let expires_at = paid.and_then(|app| app.expires_at);
            let days_left = expires_at.map(|expires| expires.saturating_sub(now).div_ceil(24 * 60 * 60));
            let amount_html = match (paid.and_then(|app| app.amount_stroops), days_left) {
                (Some(stroops), Some(days)) => format!(
                    " <small>${:.2} · {days} day{} left</small>",
                    stroops as f64 / 10_000_000.0,
                    if days == 1 { "" } else { "s" }
                ),
                (Some(stroops), None) => format!(" <small>${:.2}</small>", stroops as f64 / 10_000_000.0),
                _ => String::new(),
            };
            // The owner can renew in the listing's last week; a renewal
            // pays again for the same version.
            let renew_html = match (can_write, days_left, expires_at) {
                (true, Some(days), Some(expires)) if days <= 7 => format!(
                    r#"<p>Listed until {until}; after that the name stays yours for the grace period.{fee} <button class="publish-renew-btn" data-name="{name}" data-namespace="{ns}">Renew</button></p>"#,
                    until = format_unix_date(expires),
                    fee = fee_input("publish-fee"),
                ),
                _ => String::new(),
            };
            // The owner's current code differs from what was paid for:
            // other chassis keep serving the paid version until an update
            // is paid for.
            let mut update_html = String::new();
            if can_write {
                if let Some(paid_collection) = paid.and_then(|app| app.collection) {
                    let current = match iroh_docs::NamespaceId::from_str(namespace) {
                        Ok(id) => match docs.open(id).await {
                            Ok(Some(doc)) => get_doc_entry_hash(&doc, "app.collection").await.ok(),
                            _ => None,
                        },
                        Err(_) => None,
                    };
                    if current.is_some_and(|current| current != paid_collection) {
                        update_html = format!(
                            r#"<p>Changed since it was paid for; other chassis show the paid version.{fee} <button class="publish-update-btn" data-name="{name}" data-namespace="{ns}">Publish update</button></p>"#,
                            fee = fee_input("publish-fee"),
                        );
                    }
                }
            }
            let ticket_buttons = ticket_buttons_html(&name, can_write);
            let place = list
                .as_ref()
                .and_then(|list| list.apps.iter().position(|app| app.namespace == *namespace))
                .unwrap_or(usize::MAX);
            app_rows_ordered.push((
                place,
                doc.name.clone(),
                format!(
                    r#"<li data-name="{name}">
<p>{name_line}{amount_html}</p>
{update_html}{renew_html}<p>{ticket_buttons}{delete_html}</p>
<pre class="ticket-out" hidden></pre></li>"#
                ),
            ));
        } else {
            let name_line = if can_write {
                format!(
                    r#"<a href="{prefix}/{name}/">{name}</a> <input class="publish-desc" type="text" placeholder="description (optional)">{fee} <button class="publish-btn" data-name="{name}" data-namespace="{ns}">Publish</button>"#,
                    fee = fee_input("publish-fee"),
                )
            } else {
                format!(r#"<a href="{prefix}/{name}/">{name}</a>"#)
            };
            let ticket_buttons = ticket_buttons_html(&name, can_write);
            let held_html = match list.as_ref().and_then(|list| list.held_for(namespace)) {
                Some(held) if can_write => format!(
                    "<p>Its listing ended {}; the name {} stays reserved for it until {}. Publish to renew.</p>",
                    format_unix_date(held.expired_at),
                    escape_html(&held.name),
                    format_unix_date(held.held_until),
                ),
                _ => String::new(),
            };
            imported_rows.push_str(&format!(
                r#"<li data-name="{name}">
<p>{name_line}</p>{held_html}
<p>{ticket_buttons} <button class="forget-btn" data-name="{name}" data-namespace="{ns}">Delete</button></p>
<pre class="ticket-out" hidden></pre></li>"#
            ));
        }
    }
    app_rows_ordered.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, _, row) in app_rows_ordered {
        app_rows.push_str(&row);
    }
    let period_note = list
        .as_ref()
        .and_then(|list| list.pricing.as_ref())
        .and_then(|pricing| pricing.period_at(u64::MAX))
        .map(|(listed, grace)| {
            format!(
                " Each payment lists an app for {} days; after that its name stays reserved for {} more days so its owner can renew.",
                listed / 86_400,
                grace / 86_400
            )
        })
        .unwrap_or_default();
    // Which Stellar network the fee is paid on, and a warning when this
    // chassis's wallet is on another one (it can't pay from here).
    let pricing_network = list
        .as_ref()
        .and_then(|list| list.pricing.as_ref())
        .and_then(|pricing| pricing.network_config().ok());
    let network_note = pricing_network.as_ref().map(|network| format!(" on {}", network.label)).unwrap_or_default();
    let mismatch_note = pricing_network
        .as_ref()
        .filter(|network| network.key != crate::stellar().key)
        .map(|network| {
            format!(
                " This chassis's wallet is on {}, so it can't publish until it runs on {}.",
                crate::stellar().label,
                network.label
            )
        })
        .unwrap_or_default();
    let publish_note = match (paid_mode, minimum_fee) {
        (true, Some(minimum)) => format!(
            "<p><small>Publishing is paid from this chassis's wallet: at least ${minimum:.2} in USDC{network_note}, and again for each update.{period_note} The list is ordered by each app's latest payment.{mismatch_note}</small></p>"
        ),
        (true, None) => "<p><small>Publishing isn't open yet: the root has no price.</small></p>".to_string(),
        _ => String::new(),
    };
    if app_rows.is_empty() {
        app_rows.push_str("<li>No apps are currently published.</li>");
    }
    if imported_rows.is_empty() {
        imported_rows.push_str("<li>No imported apps are pending publication.</li>");
    }
    // The wallet lives on its own origin, on whatever port the browser used
    // to reach this page - which only the page itself knows.
    let wallet_link = if wallet_config().is_some() {
        r#"
    <p><a class="btn-link" id="walletLink" href="/">Wallet</a></p>
    <script>document.getElementById('walletLink').href = 'http://wallet.localhost' + (location.port ? ':' + location.port : '') + '/';</script>"#
    } else {
        ""
    };
    // Importing from files needs the bare loopback origin (per-app origins
    // on), where uploaded code runs on its own origin; see app_upload.rs.
    let upload_link = if APP_ORIGINS_ENABLED.load(Ordering::Relaxed) {
        format!(r#"
    <p><a class="btn-link" id="uploadAppLink" href="{prefix}/upload-app">Import app from files</a></p>"#)
    } else {
        String::new()
    };
    let icon = CHASSIS_ICON_JPEG_BASE64.trim();
    format!(
        r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>chassis</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem; max-width: 70rem; }}
    li {{ margin: 0 0 1rem; }}
    li p {{ margin: 0.2rem 0; }}
    code {{ overflow-wrap: anywhere; }}
    .ticket-out {{ background: #f4f4f4; padding: 0.5rem; overflow-wrap: anywhere; white-space: pre-wrap; }}
    .desc-input, .publish-desc {{ border: 1px solid #ccc; }}
    .desc-input:focus, .publish-desc:focus {{ outline: none; border-color: #ccc; }}
    button, .btn-link {{ background: none; border: none; padding: 0; font: inherit; cursor: pointer; text-transform: lowercase; text-decoration: underline; text-decoration-thickness: 1px; color: inherit; }}
    button:disabled {{ cursor: default; color: #999; }}
    .btn-link {{ color: inherit; display: inline-block; }}
    .title {{ display: flex; align-items: center; gap: 0.6rem; margin: 0 0 1.5rem; }}
    .title img {{ width: 2.6rem; height: 2.6rem; border-radius: 0.45rem; display: block; }}
    /* Night blueprint: the icon's blue taken toward black. */
    :root {{ color-scheme: dark; }}
    body {{ background: #0e1733; color: #e3e8f6; }}
    a {{ color: #9db4ff; }}
    .btn-link {{ color: inherit; }}
    button:disabled {{ color: #5f6b91; }}
    .ticket-out {{ background: #16214a; }}
    input {{ background: #121c40; color: #e3e8f6; }}
    .desc-input, .publish-desc, input {{ border: 1px solid #2a3760; }}
    .desc-input:focus, .publish-desc:focus, input:focus {{ outline: none; border-color: #97a3c6; }}
  </style>
</head>
<body>
  <h1 class="title"><img alt="" src="data:image/jpeg;base64,{icon}">chassis</h1>
  <h2>Published apps</h2>
  <ul id="publishedList">{app_rows}</ul>
  <h2>Imported apps</h2>
  <ul id="importedList">{imported_rows}</ul>{publish_note}
  <p><a class="btn-link" id="importTicketLink" href="{prefix}/import-ticket">Import app from ticket</a></p>{upload_link}
    <p><a class="btn-link" id="createAppLink" href="{prefix}/create-app">Create app</a> <span id="createAppStatus"></span></p>{wallet_link}
  <script>
    // Save only makes sense once the description has actually changed -
    // defaultValue reflects the server-rendered original and is unaffected
    // by user edits, so comparing against it needs no extra bookkeeping.
    document.addEventListener('input', (event) => {{
      if (!event.target.classList.contains('desc-input')) return;
      const btn = event.target.closest('li').querySelector('.save-desc-btn');
      btn.disabled = event.target.value === event.target.defaultValue;
    }});

    // POST /apps. On a root where publishing is paid, the first answer is
    // a wallet pay request: the owner approves it in the wallet's window,
    // and asking again with its id records the publication once paid.
    async function publishApp(body, row) {{
      const post = async (payload) => {{
        const response = await fetch('{prefix}/apps', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify(payload),
        }});
        if (!response.ok) throw new Error(await response.text());
        return response.json();
      }};
      // Open the wallet window now, while this is still the owner's click:
      // opened after a round trip to the chassis, a browser (Brave above
      // all) blocks it as a pop-up. It starts empty and gets the approve
      // page once there is one; closed if no payment is needed.
      const approveWindow = window.open('', 'chassis-wallet-approve', 'width=520,height=760');
      let result;
      try {{
        result = await post(body);
      }} catch (error) {{
        if (approveWindow) approveWindow.close();
        throw error;
      }}
      if (result.status !== 'approve') {{
        if (approveWindow) approveWindow.close();
        return result;
      }}
      const wallet = 'http://wallet.localhost' + (location.port ? ':' + location.port : '');
      const approveUrl = result.approve_url || wallet + '/approve/' + result.request_id;
      if (approveWindow) {{
        approveWindow.location.href = approveUrl;
        approveWindow.focus();
      }}
      // Blocked anyway, or behind this window: say where to approve.
      if (row) {{
        let note = row.querySelector('.approve-note');
        if (!note) {{
          note = document.createElement('p');
          note.className = 'approve-note';
          row.appendChild(note);
        }}
        note.innerHTML = 'Approve the payment in the wallet window. <a target="chassis-wallet-approve" href="' + approveUrl + '">Open it</a>';
      }}
      const payload = Object.assign({{}}, body, {{ request_id: result.request_id }});
      for (;;) {{
        await new Promise((resolve) => setTimeout(resolve, 2000));
        result = await post(payload);
        if (result.status !== 'waiting') return result;
      }}
    }}

    // Delegated handler for every per-app button on both lists.
    document.addEventListener('click', async (event) => {{
      const btn = event.target.closest('button');
      if (!btn) return;
      const name = btn.dataset.name;
      if (btn.classList.contains('ticket-read-btn') || btn.classList.contains('ticket-write-btn')) {{
        const kind = btn.classList.contains('ticket-write-btn') ? 'write_ticket' : 'read_ticket';
        const out = btn.closest('li').querySelector('.ticket-out');
        if (!out.hidden) {{ out.hidden = true; return; }}
        const response = await fetch('{prefix}/' + encodeURIComponent(name) + '/ticket');
        if (!response.ok) {{
          alert('Could not fetch ticket: ' + (await response.text()));
          return;
        }}
        const full = await response.json();
        // Show only the requested field's raw ticket string - copying a
        // "read ticket" should never also hand along a write ticket buried
        // in the same blob. The ticket string is self-describing (name
        // included), so no surrounding JSON wrapper is needed here.
        out.textContent = full[kind];
        out.hidden = false;
        return;
      }}
      if (btn.classList.contains('delete-btn')) {{
        if (!confirm((btn.textContent === 'Withdraw' ? 'Withdraw ' : 'Delete ') + name + ' from the published apps?')) return;
        const response = await fetch(
          '{prefix}/apps/' + encodeURIComponent(name) + '/delete',
          {{ method: 'POST' }}
        );
        if (!response.ok) {{
          alert('Delete failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('forget-btn')) {{
        const namespace = btn.dataset.namespace;
        if (!confirm('Remove ' + name + ' from this chassis\'s Imported list? (Its data is untouched - anyone with its ticket, including this chassis later, can re-import it.)')) return;
        const response = await fetch(
          '{prefix}/imports/' + encodeURIComponent(namespace) + '/delete',
          {{ method: 'POST' }}
        );
        if (!response.ok) {{
          alert('Delete failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('save-desc-btn')) {{
        const namespace = btn.dataset.namespace;
        const input = btn.closest('li').querySelector('.desc-input');
        const response = await fetch('{prefix}/apps', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ namespace, name, description: input.value, description_only: true }}),
        }});
        if (!response.ok) {{
          alert('Save failed: ' + (await response.text()));
          return;
        }}
        window.location.reload();
        return;
      }}
      if (btn.classList.contains('publish-btn') || btn.classList.contains('publish-update-btn') || btn.classList.contains('publish-renew-btn')) {{
        const renew = btn.classList.contains('publish-renew-btn');
        const namespace = btn.dataset.namespace;
        const row = btn.closest('li');
        const input = row.querySelector('.publish-desc');
        const description = input && input.value ? input.value : undefined;
        const fee = row.querySelector('.publish-fee');
        const amount = fee && fee.value ? Number(fee.value) : undefined;
        btn.disabled = true;
        const label = btn.textContent;
        btn.textContent = 'publishing';
        try {{
          const result = await publishApp({{ namespace, name, description, amount, renew }}, row);
          if (result && result.note) alert(result.note);
          window.location.reload();
        }} catch (error) {{
          alert('Publish failed: ' + error.message);
          const note = row.querySelector('.approve-note');
          if (note) note.remove();
          btn.disabled = false;
          btn.textContent = label;
        }}
        return;
      }}
    }});

    // Check whitelist status as soon as "Create app" is clicked, rather
    // than waiting for the create-app page's own on-load check (which
    // still runs too, for anyone who lands there directly) - lets someone
    // who isn't whitelisted see why right here, without a page navigation
    // that just leads to the same message anyway. Fails open: any error
    // checking status just lets the click through normally rather than
    // blocking real usage over a broken check.
    document.getElementById('createAppLink').addEventListener('click', async (event) => {{
      const link = event.currentTarget;
      event.preventDefault();
      const statusEl = document.getElementById('createAppStatus');
      try {{
        const response = await fetch('{prefix}/create-app/whitelist-status');
        const status = await response.json();
        if (status.mode === 'proxied' && status.whitelisted === false) {{
          statusEl.innerHTML = 'Not yet whitelisted. Post this ID on the <b>chassis</b> '
            + 'chat topic to request access: <code>' + status.endpoint_id + '</code>';
          return;
        }}
      }} catch (err) {{
        // fall through to navigating normally
      }}
      window.location.href = link.href;
    }});

    // Keep both lists current: apps published elsewhere arrive by sync
    // after this page was drawn. Every 10s, fetch this page again and swap
    // in its lists when they changed - but not while someone is using a
    // row (typing, a ticket shown, a publish under way), so nothing they
    // are doing disappears under them; the next check catches up.
    (() => {{
      const ids = ['publishedList', 'importedList'];
      const listsHtml = (doc) => ids.map((id) => doc.getElementById(id).innerHTML).join('\n');
      let shown = listsHtml(document);
      const busy = () => {{
        const lists = ids.map((id) => document.getElementById(id));
        if (lists.some((list) => list.contains(document.activeElement))) return true;
        return lists.some((list) =>
          [...list.querySelectorAll('.ticket-out')].some((out) => !out.hidden)
          || [...list.querySelectorAll('input')].some((input) => input.value !== input.defaultValue)
          || [...list.querySelectorAll('button')].some((btn) => btn.textContent === 'publishing'));
      }};
      setInterval(async () => {{
        if (document.hidden || busy()) return;
        try {{
          const response = await fetch(location.href, {{ cache: 'no-store' }});
          if (!response.ok) return;
          const fresh = new DOMParser().parseFromString(await response.text(), 'text/html');
          if (!ids.every((id) => fresh.getElementById(id))) return;
          const next = listsHtml(fresh);
          if (next === shown || busy()) return;
          for (const id of ids) document.getElementById(id).innerHTML = fresh.getElementById(id).innerHTML;
          shown = next;
        }} catch (err) {{
          // chassis not answering right now; try again next time
        }}
      }}, 10000);
    }})();
  </script>
</body>
</html>
"#
    )
}

/// Self-contained live chart of the transport-rate history buffer (see
/// `AppStats::transport_history`, `TRANSPORT_SAMPLE_INTERVAL`) - fetches
/// `/stats.json` on load and every `TRANSPORT_SAMPLE_INTERVAL`, and redraws
/// a plain-canvas line chart of all four byte rates over the retained
/// window. The legend gives each series' running total over that window
/// (rate x interval, summed). No external JS/CSS - same offline-friendly,
/// no-CDN convention as `landing_page`.
pub(crate) fn transport_chart_page() -> String {
    let prefix = path_prefix();
    let sample_interval_ms = TRANSPORT_SAMPLE_INTERVAL.as_millis();
    format!(
        r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>bottom_up transport rates</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem; max-width: 60rem; }}
    canvas {{ border: 1px solid #ccc; max-width: 100%; }}
    .legend {{ display: flex; gap: 1.5rem; margin: 0.5rem 0 1rem; flex-wrap: wrap; }}
    .legend span {{ display: inline-flex; align-items: baseline; gap: 0.4rem; }}
    .legend .total {{ color: #000; font-variant-numeric: tabular-nums; }}
    #status {{ color: #666; font-size: 0.9rem; }}
  </style>
</head>
<body>
  <h1>Transport rates</h1>
  <p id="status">Loading...</p>
  <div class="legend" id="legend"></div>
  <canvas id="chart" width="960" height="420"></canvas>
  <script>
    const statsUrl = "{prefix}/stats.json";
    const sampleIntervalMs = {sample_interval_ms};
    const statusEl = document.getElementById("status");

    const series = [
      {{ key: "send_direct_bytes_per_sec", label: "direct out", color: "#2563eb" }},
      {{ key: "recv_direct_bytes_per_sec", label: "direct in", color: "#16a34a" }},
      {{ key: "send_relay_bytes_per_sec", label: "relay out", color: "#dc2626" }},
      {{ key: "recv_relay_bytes_per_sec", label: "relay in", color: "#ea580c" }},
    ];

    function fmtBytes(n) {{
      const units = ["B", "KB", "MB", "GB", "TB"];
      let i = 0;
      while (n >= 1024 && i < units.length - 1) {{ n /= 1024; i++; }}
      return (i === 0 ? n.toFixed(0) : n.toFixed(n < 10 ? 2 : 1)) + " " + units[i];
    }}

    // Each sample's rate held over its interval, summed oldest first.
    function cumulative(history) {{
      const sums = series.map(() => 0);
      return history.map((point) => {{
        const out = {{ at_unix_ms: point.at_unix_ms }};
        series.forEach((s, i) => {{
          sums[i] += (point[s.key] || 0) * (point.interval_ms || sampleIntervalMs) / 1000;
          out[s.key] = sums[i];
        }});
        return out;
      }});
    }}

    // `ceiling` rounds the axis maximum up and labels it.
    function draw(canvas, history, ceiling) {{
      const ctx = canvas.getContext("2d");
      const w = canvas.width, h = canvas.height;
      const padL = 70, padR = 10, padT = 10, padB = 30;
      ctx.clearRect(0, 0, w, h);
      if (!history || history.length === 0) {{
        ctx.fillStyle = "#666";
        ctx.fillText("No samples yet.", padL, h / 2);
        return;
      }}

      let maxValue = 1; // avoid divide-by-zero when everything is idle
      for (const point of history) {{
        for (const s of series) {{
          maxValue = Math.max(maxValue, point[s.key] || 0);
        }}
      }}
      const axis = ceiling(maxValue);
      maxValue = axis.max;

      const first = history[0].at_unix_ms;
      const last = history[history.length - 1].at_unix_ms;
      const span = Math.max(1, last - first);
      const plotW = w - padL - padR;
      const plotH = h - padT - padB;

      const x = (t) => padL + ((t - first) / span) * plotW;
      const y = (v) => padT + plotH - (v / maxValue) * plotH;

      // Axes.
      ctx.strokeStyle = "#999";
      ctx.beginPath();
      ctx.moveTo(padL, padT);
      ctx.lineTo(padL, padT + plotH);
      ctx.lineTo(padL + plotW, padT + plotH);
      ctx.stroke();

      ctx.fillStyle = "#666";
      ctx.font = "12px system-ui, sans-serif";
      ctx.fillText(axis.label, 4, padT + 10);
      ctx.fillText("0", 4, padT + plotH);

      const fmtTime = (ms) => new Date(ms).toLocaleTimeString();
      ctx.fillText(fmtTime(first), padL, h - 8);
      ctx.textAlign = "right";
      ctx.fillText(fmtTime(last), padL + plotW, h - 8);
      ctx.textAlign = "left";

      for (const s of series) {{
        ctx.strokeStyle = s.color;
        ctx.lineWidth = 1.5;
        ctx.beginPath();
        history.forEach((point, i) => {{
          const px = x(point.at_unix_ms);
          const py = y(point[s.key] || 0);
          if (i === 0) ctx.moveTo(px, py); else ctx.lineTo(px, py);
        }});
        ctx.stroke();
      }}
    }}

    // Round the rate axis up to a friendly KB/s step.
    function rateCeiling(maxRate) {{
      const maxKb = Math.ceil((maxRate / 1024) / 5) * 5 || 5;
      return {{ max: maxKb * 1024, label: maxKb + " KB/s" }};
    }}

    // Legend: each label in its series color, then its running total over
    // the charted window in black, refreshed with the chart.
    const totalEls = series.map((s) => {{
      const label = document.createElement("span");
      label.textContent = s.label;
      label.style.color = s.color;
      const total = document.createElement("span");
      total.className = "total";
      total.textContent = "…";
      const item = document.createElement("span");
      item.append(label, total);
      document.getElementById("legend").append(item);
      return total;
    }});
    // Direct share of everything sent and received over the window.
    const directEl = (() => {{
      const label = document.createElement("span");
      label.textContent = "Direct %";
      label.style.fontWeight = "bold";
      const value = document.createElement("span");
      value.className = "total";
      value.textContent = "…";
      const item = document.createElement("span");
      item.append(label, value);
      document.getElementById("legend").append(item);
      return value;
    }})();

    function showTotals(sums) {{
      const last = sums[sums.length - 1] || {{}};
      series.forEach((s, i) => {{ totalEls[i].textContent = fmtBytes(last[s.key] || 0); }});
      const all = series.reduce((sum, s) => sum + (last[s.key] || 0), 0);
      const direct = series.filter((s) => s.key.includes("_direct_")).reduce((sum, s) => sum + (last[s.key] || 0), 0);
      directEl.textContent = all > 0 ? (direct / all * 100).toFixed(1) : "n/a";
    }}

    async function refresh() {{
      try {{
        const res = await fetch(statsUrl, {{ cache: "no-store" }});
        if (!res.ok) throw new Error("HTTP " + res.status);
        const stats = await res.json();
        const history = stats.transport.history || [];
        const sums = cumulative(history);
        draw(document.getElementById("chart"), history, rateCeiling);
        showTotals(sums);
        const spanMin = history.length > 1
          ? ((history[history.length - 1].at_unix_ms - history[0].at_unix_ms) / 60000).toFixed(1)
          : 0;
        statusEl.textContent = history.length + " samples covering " + spanMin + " min - last updated " + new Date().toLocaleTimeString();
      }} catch (err) {{
        statusEl.textContent = "Failed to load stats: " + err;
      }}
    }}

    refresh();
    setInterval(refresh, sampleIntervalMs);
  </script>
</body>
</html>
"##
    )
}
