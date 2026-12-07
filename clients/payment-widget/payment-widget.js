// Ready-made "pay with crypto" widget - the same real, independently
// verified USDC-on-testnet payment flow shipped on the platform's own
// /create-app page, generalized so any generated site can charge its own
// price to its own wallet. Chassis still submits (Stellar) or polls
// (EVM) the transaction and independently checks the real on-chain effect
// before telling this widget the payment is good - it never trusts the
// wallet's or this page's own claim.
//
// Price and destination are NOT passed here as options - they live on the
// app's own document at pricing/<itemId> (the one place chassis itself
// trusts for what an item costs and where it's paid; see
// read_pricing_entry/[[project_payment_destination_spoofing_todo]] for why
// a client-supplied destination was never safe to verify against). Set it
// once via the same generic blob+doc primitives used for topics.watch:
//
//   HASH=$(curl -s -X POST "$HOST/<app>/blob" --data-binary \
//     '{"amount_usd": 5, "description": "One month of premium", \
//       "destination": {"stellar": "G...", "evm": "0x..."}}' | jq -r .hash)
//   curl -X POST "$HOST/<app>/doc/pricing/premium" \
//     -H "Content-Type: application/json" -d "{\"hash\":\"$HASH\",\"size\":...}"
//
// Usage - add one container element and one script tag to index.html:
//
//   <div id="pay"></div>
//   <script src="payment-widget.js"></script>
//   <script>
//     mountPaymentWidget(document.getElementById('pay'), {
//       itemId: 'premium',   // matches pricing/premium on this app's doc
//       onPaid(receipt) {
//         // receipt = { verified, chain, network, destination, asset,
//         //             amount_usd, tx_hash, receipt }
//         // Called once chassis has independently confirmed the payment.
//         // This page decides what "paid" unlocks - there is no chassis-
//         // side session to start (that's /create-app's own thing, not
//         // this component's). Persisting `receipt` into your own app's
//         // document (e.g. as a doc entry) is a reasonable way to keep
//         // durable, tamper-evident proof of payment, since it's signed by
//         // this sidecar's own key.
//       },
//     });
//   </script>
//
// Only the chains pricing/<itemId>'s own destination covers are offered.
// Every network this sidecar knows about is fetched live from
// `GET /payment/networks` (the same data-driven pattern /create-app's own
// page uses), so a new network or token shows up automatically without any
// change here.
//
// On whichever Stellar network the chassis is on (testnet or mainnet), as
// /payment/networks says: the passphrase, Horizon and USDC issuer all come
// from there. Users pay their own network fee; there is no fee sponsorship
// yet.
//
// Chassis wallet: when this app is served from its own origin on a chassis
// that holds a wallet (GET <app>/wallet/available), "Chassis wallet" is
// offered first and selected by default - no extension, no account setup.
// Clicking Pay opens chassis's own approval page (a separate origin this
// page can't script) where the user approves; chassis signs, pays and
// verifies, and this widget only polls for the result. It pays any
// pricing/<itemId> with a Stellar destination, spending the wallet's XLM
// and delivering exactly the priced USDC. Freighter and MetaMask remain in
// the same list as the alternative.
function mountPaymentWidget(container, options) {
  options = options || {};
  const itemId = options.itemId;
  const onPaid = typeof options.onPaid === 'function' ? options.onPaid : () => {};
  if (!itemId) {
    throw new Error('mountPaymentWidget requires options.itemId (matching a pricing/<itemId> doc entry)');
  }
  let amountUsd, destinations, description;

  injectStylesOnce();

  // The "drop the last path segment, it's a filename" idea this used to
  // use (still correct for a page like chassis's own /pricing admin page)
  // does not apply here: chassis serves this harness's index.html AT the
  // bare mount path, never at a literal trailing /index.html, so there is
  // no filename segment in window.location.pathname to drop - the whole
  // path (mount name, or 'documents'+namespace, or a reverse-proxy prefix
  // in front of either) IS the prefix. Dropping the last segment of
  // /life.10 or /life.10/ was deleting the one and only segment - the
  // mount name itself - confirmed live as the cause of every fetch from
  // this widget 404ing against a real, normally-reached app (not the
  // /documents/<namespace>/... form a previous, narrower fix addressed).
  function pathPrefix() {
    const segments = window.location.pathname.split('/').filter(Boolean);
    return segments.length ? `/${segments.join('/')}` : '';
  }

  function absoluteUrl(path) {
    return new URL(`${pathPrefix()}/${path}`, window.location.origin).toString();
  }

  // Whatever a reverse proxy in front of this sidecar stripped (e.g.
  // '/apps' on nobody.news) - everything in the current URL BEFORE this
  // app's own mount segment(s), never including them. A bare,
  // app-agnostic route needs exactly this, not pathPrefix(): hardcoding
  // an empty prefix here would work directly against a sidecar but drop
  // a real reverse-proxy prefix, 404ing there instead - the same mistake
  // pathPrefix() used to make for namespace-scoped calls, just for the
  // opposite kind of route.
  function proxyPrefix() {
    const segments = window.location.pathname.split('/').filter(Boolean);
    const docsIndex = segments.indexOf('documents');
    const proxySegments = docsIndex !== -1 ? segments.slice(0, docsIndex) : segments.slice(0, -1);
    return proxySegments.length ? `/${proxySegments.join('/')}` : '';
  }

  // GET /payment/networks is deliberately a bare, app-agnostic route on
  // every sidecar (same network/token list regardless of which app asks)
  // - unlike doc/blob/payment-verify, it is NOT namespace-scoped, so it
  // must be called through the reverse-proxy prefix only, never this
  // app's own mount prefix.
  function bareUrl(path) {
    return new URL(`${proxyPrefix()}/${path}`, window.location.origin).toString();
  }

  async function fetchJson(url, opts) {
    const response = await fetch(url, opts);
    if (!response.ok) {
      const text = await response.text();
      let message = text;
      try { message = JSON.parse(text).error || text; } catch (_) {}
      const error = new Error(message);
      error.status = response.status;
      throw error;
    }
    return response.json();
  }

  container.innerHTML =
    '<p class="payment-widget-description" hidden></p>' +
    '<label class="payment-widget-label">Pay with</label>' +
    '<select class="payment-widget-network"></select>' +
    '<select class="payment-widget-token"></select>' +
    '<p><button type="button" class="payment-widget-button" disabled>Loading payment options...</button></p>' +
    '<p class="payment-widget-status"></p>' +
    '<p class="payment-widget-network-changed" role="alert" hidden></p>';
  const descriptionEl = container.querySelector('.payment-widget-description');
  const networkSelect = container.querySelector('.payment-widget-network');
  const tokenSelect = container.querySelector('.payment-widget-token');
  const payButton = container.querySelector('.payment-widget-button');
  const statusEl = container.querySelector('.payment-widget-status');
  const changedEl = container.querySelector('.payment-widget-network-changed');

  function setStatus(message) {
    statusEl.textContent = message || '';
  }

  // Wallet calls (Freighter's requestAccess/signTransaction, MetaMask's
  // eth_requestAccounts) talk to a browser extension that may not be
  // installed, may be locked, or may show a popup the visitor never
  // answers - none of which reject on their own, so an unwrapped await
  // here just freezes the page on whatever status line was showing, with
  // no error and no way to retry short of a full reload. Confirmed live
  // 2026-10-20: a visitor without Freighter installed got stuck forever on
  // "Connecting to Freighter...". Every such call below goes through this
  // instead, so it fails loudly and leaves the Pay button clickable again.
  function withTimeout(promise, ms, label) {
    return Promise.race([
      promise,
      new Promise((_, reject) =>
        setTimeout(() => reject(new Error(`${label} timed out - is the wallet extension installed and unlocked?`)), ms)
      ),
    ]);
  }

  let networks = [];
  let chassisWallet = null;

  // The chassis's owner can switch its Stellar network (testnet/mainnet)
  // from the wallet page, which restarts it. This page learned the network
  // when it loaded, so it checks again before paying on Stellar, whenever
  // it comes back into view, and every minute, and tells its user to
  // reload instead of paying on a network they weren't shown. The chassis
  // wallet also refuses a pay request naming the old network.
  let loadedStellarKey = null;
  const NETWORK_CHECK_MS = 60000;
  async function liveStellarKey() {
    const all = await fetchJson(bareUrl('payment/networks'));
    const stellarNet = all.networks.find((n) => n.chain === 'stellar');
    return stellarNet ? stellarNet.key : null;
  }
  function showNetworkChanged(message) {
    payButton.disabled = true;
    changedEl.hidden = false;
    changedEl.replaceChildren(
      message.charAt(0).toUpperCase() + message.slice(1) + ' ',
      Object.assign(document.createElement('button'), {
        type: 'button', textContent: 'Reload', onclick: () => location.reload(),
      })
    );
  }
  async function checkNetwork() {
    if (!loadedStellarKey || !changedEl.hidden) return true;
    let key;
    try { key = await liveStellarKey(); } catch (_) { return true; } // restarting, or offline: not a switch
    if (!key || key === loadedStellarKey) return true;
    const label = key === 'stellar-mainnet' ? 'Stellar mainnet' : key === 'stellar-testnet' ? 'Stellar testnet' : key;
    showNetworkChanged(`This chassis switched to ${label}. Reload the page to pay.`);
    return false;
  }
  const networkTimer = setInterval(() => {
    if (!document.body.contains(container)) return clearInterval(networkTimer);
    if (document.visibilityState === 'visible') checkNetwork();
  }, NETWORK_CHECK_MS);
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible' && document.body.contains(container)) checkNetwork();
  });
  function currentNetwork() {
    return networks.find((n) => n.key === networkSelect.value);
  }
  function destinationFor(network) {
    return destinations[network.chain];
  }

  function populateTokens() {
    const network = currentNetwork();
    tokenSelect.innerHTML = '';
    for (const token of network.tokens) {
      const opt = document.createElement('option');
      opt.value = token;
      opt.textContent = token;
      tokenSelect.appendChild(opt);
    }
  }

  (async () => {
    try {
      const key = 'pricing/' + itemId;
      const entries = await fetchJson(absoluteUrl(`doc?prefix=${encodeURIComponent(key)}&inline=1`));
      const entry = entries.find((e) => e.key === key);
      if (!entry || !entry.content) {
        throw new Error(`no pricing/${itemId} entry found on this app's own document`);
      }
      const pricing = JSON.parse(entry.content);
      amountUsd = pricing.amount_usd;
      destinations = pricing.destination || {};
      description = pricing.description || '';
      if (description) {
        descriptionEl.hidden = false;
        descriptionEl.textContent = description;
      }

      const all = await fetchJson(bareUrl('payment/networks'));
      const loadedStellar = all.networks.find((n) => n.chain === 'stellar');
      loadedStellarKey = loadedStellar ? loadedStellar.key : null;
      networks = all.networks.filter((n) => Boolean(destinationFor(n)));
      // Older chassis (or a public, proxied one) has no wallet route at all;
      // anything but a clear "available" just means no chassis-wallet option.
      chassisWallet = await fetchJson(absoluteUrl('wallet/available')).catch(() => null);
      if (chassisWallet && chassisWallet.available && destinations.stellar) {
        const stellarNet = networks.find((n) => n.chain === 'stellar');
        networks.unshift({ key: 'chassis-wallet', chain: 'chassis', label: 'Chassis wallet (' + (stellarNet ? stellarNet.label : 'Stellar') + ')', tokens: ['USDC'] });
      }
      if (networks.length === 0) {
        throw new Error(`pricing/${itemId}'s destination has no chain this sidecar supports`);
      }
      networkSelect.innerHTML = '';
      for (const network of networks) {
        const opt = document.createElement('option');
        opt.value = network.key;
        opt.textContent = network.label;
        networkSelect.appendChild(opt);
      }
      populateTokens();
      updateButtonLabel();
      payButton.disabled = false;
    } catch (err) {
      setStatus(`Could not load payment options - ${err.message}`);
    }
  })();
  function updateButtonLabel() {
    const network = currentNetwork();
    payButton.textContent = network && network.chain === 'chassis'
      ? `Pay $${amountUsd}`
      : `Connect wallet and pay $${amountUsd}`;
  }
  networkSelect.addEventListener('change', () => {
    populateTokens();
    updateButtonLabel();
  });

  // Must start synchronously inside the click handler: the popup is opened
  // before the first await, or Safari's popup blocker refuses it.
  async function payWithChassisWallet() {
    const popup = window.open('', 'chassis-wallet', 'popup,width=460,height=700');
    try {
      setStatus('Asking your chassis wallet...');
      const request = await fetchJson(absoluteUrl(`wallet/pay/${encodeURIComponent(itemId)}`), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        // The network this page loaded with: chassis refuses the request
        // if its owner has switched since.
        body: JSON.stringify(loadedStellarKey ? { network: loadedStellarKey } : {}),
      });
      if (popup) {
        popup.location.href = request.approve_url;
        setStatus('Approve the payment in the chassis wallet window...');
      } else {
        statusEl.replaceChildren(
          'Your browser blocked the wallet window. ',
          Object.assign(document.createElement('a'), {
            href: request.approve_url, target: 'chassis-wallet', textContent: 'Open it to approve the payment',
          })
        );
      }
      // The approval page lives on the wallet's own origin and is isolated
      // from this page (no opener access either way), so the outcome comes
      // only from chassis itself. Closing that window without choosing
      // counts as a rejection; requests expire after 15 minutes regardless.
      const deadline = Date.now() + 15 * 60 * 1000;
      while (Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 1500));
        const state = await fetchJson(absoluteUrl(request.status_path));
        if (state.status === 'processing') setStatus('Paying...');
        if (state.status === 'paid') return state.receipt;
        if (state.status === 'rejected') throw new Error('you rejected it in the wallet');
        if (state.status === 'failed') throw new Error(state.error);
      }
      throw new Error('the request expired before it was approved');
    } catch (err) {
      if (popup && !popup.closed) {
        try { popup.close(); } catch (_) {}
      }
      throw err;
    }
  }

  // Loaded from a CDN as real ES modules - see /create-app's own page for
  // why Freighter's package is used directly instead of Stellar Wallets
  // Kit (a real, reproducible upstream loading bug in the kit's per-wallet
  // submodules as of this writing, not a guess).
  async function payOnStellar(network) {
    const destination = destinationFor(network);
    setStatus('Loading Stellar libraries...');
    // Pinned, not @latest - the exact bug just above (requestAccess()'s
    // real field is publicKey, not address) was only findable by reading
    // the actual bundle a floating @latest happened to resolve to at the
    // time; an unpinned import can silently change shape again with zero
    // code change on our side. Bump these deliberately, not implicitly.
    const [sdk, freighterModule] = await Promise.all([
      import('https://cdn.jsdelivr.net/npm/@stellar/stellar-sdk@17.2.1/+esm'),
      import('https://cdn.jsdelivr.net/npm/@stellar/freighter-api@6.0.1/+esm'),
    ]);
    const { TransactionBuilder, Account, Asset, Operation, Networks, BASE_FEE } = sdk;
    const freighter = freighterModule.default;

    setStatus('Connecting to Freighter...');
    // 120s, not a short "is the extension even there" timeout - this shows
    // a real approval popup ("this site wants to connect") the first time,
    // which takes genuine human reaction time and can involve unlocking
    // Freighter first. A short timeout here was confirmed live to kill a
    // real, successful connection in progress just because the visitor
    // hadn't clicked yet (2026-10-20) - the exact failure mode this whole
    // mechanism was built to prevent, just at a different step.
    const access = await withTimeout(freighter.requestAccess(), 120000, 'Connecting to Freighter');
    if (access.error) throw new Error(access.error.message || String(access.error));
    const address = access.address;

    setStatus('Building the payment transaction...');
    const accountResp = await fetch(network.horizon_base + '/accounts/' + address);
    if (!accountResp.ok) {
      throw new Error('could not load your ' + network.label + ' account - does it have a balance and a USDC trustline?');
    }
    const accountJson = await accountResp.json();
    const account = new Account(address, accountJson.sequence);
    const usdcAsset = new Asset('USDC', network.usdc_issuer);
    // From the chassis (/payment/networks), so it signs for the network the
    // chassis verifies on. Older chassis don't send it and are testnet.
    const networkPassphrase = network.passphrase || Networks.TESTNET;
    const tx = new TransactionBuilder(account, {
      fee: BASE_FEE,
      networkPassphrase,
    })
      .addOperation(Operation.payment({
        destination,
        asset: usdcAsset,
        amount: String(amountUsd),
      }))
      .setTimeout(180)
      .build();

    setStatus('Approve the payment in Freighter...');
    // Longer timeout here on purpose - this one legitimately waits on the
    // visitor reading and approving a popup, not just the extension
    // responding.
    const signed = await withTimeout(
      freighter.signTransaction(tx.toXDR(), {
        networkPassphrase,
        address,
      }),
      120000,
      'Approving the payment in Freighter'
    );
    if (signed.error) throw new Error(signed.error.message || String(signed.error));

    setStatus('Submitting payment...');
    return fetchJson(absoluteUrl(`payment/verify/stellar/${encodeURIComponent(itemId)}`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ xdr: signed.signedTxXdr, destination, min_amount: amountUsd }),
    });
  }

  async function payOnEvm(network) {
    const destination = destinationFor(network);
    if (!window.ethereum) throw new Error('MetaMask is not available');
    setStatus('Connecting to MetaMask...');
    // 120s - same reasoning as requestAccess()'s own comment in
    // payOnStellar above: this shows a real connection-approval popup the
    // first time, not an automatic handshake.
    const [account] = await withTimeout(
      window.ethereum.request({ method: 'eth_requestAccounts' }),
      120000,
      'Connecting to MetaMask'
    );

    setStatus('Switching network...');
    try {
      // Also 120s - switching to a network the wallet doesn't already
      // have active can show its own approval popup, not just run silently.
      await withTimeout(
        window.ethereum.request({
          method: 'wallet_switchEthereumChain',
          params: [{ chainId: network.chain_id_hex }],
        }),
        120000,
        "Switching MetaMask's network"
      );
    } catch (switchError) {
      if (switchError && switchError.code === 4902) {
        throw new Error('Add ' + network.label + ' to MetaMask first, then try again.');
      }
      throw switchError;
    }

    // ERC-20 transfer(address,uint256), encoded by hand - one fixed call
    // shape doesn't need a whole ABI-encoding library.
    const selector = 'a9059cbb';
    const destinationWord = destination.replace(/^0x/, '').toLowerCase().padStart(64, '0');
    const amountUnits = BigInt(Math.round(amountUsd * 1000000)); // USDC: 6 decimals
    const amountWord = amountUnits.toString(16).padStart(64, '0');
    const data = '0x' + selector + destinationWord + amountWord;

    setStatus('Approve the payment in MetaMask...');
    // Longer timeout here on purpose - same reasoning as signTransaction's
    // own comment in payOnStellar above.
    const txHash = await withTimeout(
      window.ethereum.request({
        method: 'eth_sendTransaction',
        params: [{ from: account, to: network.usdc_contract, data, value: '0x0' }],
      }),
      120000,
      'Approving the payment in MetaMask'
    );

    setStatus('Waiting for the transaction to be mined - this can take a minute...');
    return fetchJson(absoluteUrl(`payment/verify/evm/${encodeURIComponent(itemId)}`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ network: network.key, tx_hash: txHash, destination, min_amount: amountUsd }),
    });
  }

  payButton.addEventListener('click', async () => {
    payButton.disabled = true;
    try {
      const network = currentNetwork();
      // No await before the chassis wallet's popup opens (Safari's popup
      // blocker), so chassis checks that one's network itself.
      if (network.chain === 'stellar' && !(await checkNetwork())) return;
      const receipt = network.chain === 'chassis'
        ? await payWithChassisWallet()
        : network.chain === 'stellar' ? await payOnStellar(network) : await payOnEvm(network);
      setStatus('Payment confirmed.');
      onPaid(receipt);
    } catch (err) {
      if (err && err.status === 409) {
        setStatus('');
        return showNetworkChanged(err.message);
      }
      setStatus('Payment failed: ' + (err && err.message ? err.message : String(err)));
      payButton.disabled = false;
    }
  });
}

// Injected once, scoped under .payment-widget-* so this drops into any
// page's own stylesheet without id collisions.
function injectStylesOnce() {
  if (document.getElementById('payment-widget-styles')) return;
  const style = document.createElement('style');
  style.id = 'payment-widget-styles';
  style.textContent = `
.payment-widget-description {
  color: #555;
  margin: 0 0 0.5rem;
  font-family: system-ui, sans-serif;
}
.payment-widget-label {
  display: block;
  margin: 0.75rem 0 0.25rem;
  font-weight: 600;
  font-size: 14px;
  font-family: system-ui, sans-serif;
}
.payment-widget-network,
.payment-widget-token {
  padding: 6px;
  font: inherit;
  font-family: system-ui, sans-serif;
}
.payment-widget-button {
  padding: 8px 16px;
  font-family: system-ui, sans-serif;
}
.payment-widget-status {
  color: #666;
  font-size: 14px;
  min-height: 1.2em;
  margin-top: 0.75rem;
  font-family: system-ui, sans-serif;
}
`;
  document.head.appendChild(style);
}
