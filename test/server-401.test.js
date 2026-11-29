import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';

const MEASURED = {
  'anthropic-ratelimit-unified-5h-utilization': '0.1',
  'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + 3600_000) / 1000)),
  'anthropic-ratelimit-unified-7d-utilization': '0.1',
  'anthropic-ratelimit-unified-7d-reset': String(Math.floor((Date.now() + 86400_000) / 1000)),
};

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

function closeServer(server) {
  if (!server?.listening) return Promise.resolve();
  return new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections();
  });
}

// The cancelled account always answers 401. With `healthy`, a second account
// accepts, so the 401 evidence rule parks the cancelled account on the second
// independent request (requests repeat until it was dispatched twice);
// without it nothing ever accepts and nothing is parked — except a declared
// cancellation date that has passed, which is evidence on its own.
// `declared: false` gives the account no cancellation metadata at all.
async function codexCancellation401({ endsAt, healthy = true, declared = true }) {
  let cancelledHits = 0;
  const upstream = http.createServer((req, res) => {
    if (String(req.headers.authorization).includes('healthy-token')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    cancelledHits++;
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  let proxy;
  try {
    const upstreamPort = await listen(upstream);
    const now = Date.now();
    const am = new AccountManager([{
      name: 'cancelled', provider: 'codex', type: 'oauth', accessToken: 'codex-token',
      expiresAt: now + 3_600_000, priority: 0,
      ...(declared ? {
        subscriptionCancellation: {
          status: 'scheduled', recordedAt: new Date(now - 3_600_000).toISOString(), endsAt,
        },
      } : {}),
    }, ...(healthy ? [{
      name: 'healthy', provider: 'codex', type: 'oauth', accessToken: 'healthy-token', expiresAt: now + 3_600_000, priority: 1,
    }] : [])], 0.98);
    // Measured and ordered, so the cancelled account is tried first every time.
    for (const a of am.accounts) am.updateQuota(a, MEASURED, { status: 200 });
    const persisted = [];
    am.onAccountMetadata((_account, metadata) => persisted.push(metadata));
    proxy = createProxyServer(am, {
      provider: 'codex',
      upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false,
      codexUsageRefresh: false,
      sessionAffinity: false, // the keep-alive socket would stay on the healthy account
    });
    const proxyPort = await listen(proxy);
    let response;
    for (let i = 0; i < 10 && (i === 0 || (healthy && cancelledHits < 2)); i++) {
      await new Promise(resolve => setTimeout(resolve, 2)); // apart from the suspicion's millisecond
      // Codex serves from one account at a time and stays on the one that
      // served; put the primary back as a re-evaluation would.
      am.currentIndex = 0;
      response = await fetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ model: 'gpt-5.6', input: [] }),
      });
      await response.text();
    }
    await am.waitForAccountFlag(am.accounts[0]);
    return { responseStatus: response.status, account: am.accounts[0], persisted, cancelledHits };
  } finally {
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  }
}

async function codexCancellation401WithTerminalRefresh({ refreshStatus }) {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    if (String(input) === 'https://auth.openai.com/oauth/token') {
      return Promise.resolve(new Response(
        refreshStatus === 400 ? JSON.stringify({ error: 'invalid_grant' }) : '',
        { status: refreshStatus, headers: { 'content-type': 'application/json' } },
      ));
    }
    return originalFetch(input, init);
  };
  const upstream = http.createServer((_req, res) => {
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  let proxy;
  try {
    const upstreamPort = await listen(upstream);
    const now = Date.now();
    const am = new AccountManager([{
      name: 'cancelled-refresh', provider: 'codex', type: 'oauth',
      accessToken: 'codex-token', refreshToken: 'codex-refresh', expiresAt: now + 3_600_000,
      subscriptionCancellation: {
        status: 'scheduled', recordedAt: new Date(now - 3_600_000).toISOString(),
        endsAt: new Date(now - 1).toISOString(),
      },
    }], 0.98);
    proxy = createProxyServer(am, {
      provider: 'codex', upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false, codexUsageRefresh: false,
    });
    const proxyPort = await listen(proxy);
    const response = await originalFetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gpt-5.6', input: [] }),
    });
    await response.text();
    await am.waitForAccountFlag(am.accounts[0]);
    return { responseStatus: response.status, account: am.accounts[0] };
  } finally {
    globalThis.fetch = originalFetch;
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  }
}

// Regression (adversarial review): a 401 (auth failure / revoked token) must
// switch at once and not route repeated 401s to the client. Account 'a' has no
// refresh token, so the proxy can't refresh it. Under the 401 evidence rule
// (spec 2026-09-05-auth-401-cascade-guard) the first refused-then-accepted
// request only suspects 'a'; the second independent one parks it, after which
// it is never dispatched again. (Before: parked after the first 401.)
test('a 401 switches at once; a second independent refusal another account accepted parks the account', async () => {
  let aHits = 0;
  const upstream = http.createServer((req, res) => {
    const auth = req.headers['authorization'] || '';
    if (auth.includes('tok-a')) {
      aHits++;
      res.writeHead(401, { 'content-type': 'application/json' }); // no rate-limit headers
      res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
    } else {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
    }
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000, priority: 0 }, // no refreshToken → can't refresh
    { name: 'b', type: 'oauth', accessToken: 'tok-b', refreshToken: 'r', expiresAt: Date.now() + 3600_000, priority: 1 },
  ], 0.98);
  // Measured and ordered, so 'a' is tried first on every request.
  for (const a of am.accounts) am.updateQuota(a, MEASURED, { status: 200 });
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false, // isolate 401 failover from background warm-up probes
  });
  const proxyPort = await listen(proxy);
  const send = async () => {
    await new Promise(resolve => setTimeout(resolve, 2)); // apart from the suspicion's millisecond
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    return res.status;
  };

  try {
    assert.equal(await send(), 200);                // switched to the healthy account
    assert.equal(aHits, 1, `revoked account must not be retried, got ${aHits} hits`);
    assert.equal(am.accounts[0].status, 'active', 'one piece of evidence only suspects');
    assert.ok(am.getStatus().accounts[0].authSuspect);
    assert.equal(await send(), 200);
    assert.equal(aHits, 2);
    assert.equal(am.accounts[0].status, 'error');   // failed out → excluded from rotation + warm-up
    assert.equal(am.accounts[0].errorReason, 'auth-revoked');
    assert.equal(await send(), 200);
    assert.equal(aHits, 2, 'never dispatched once parked');
  } finally {
    proxy.close();
    upstream.close();
  }
});

// When every account fails auth, the proxy surfaces a 401 to the client
// (bounded — no infinite retry).
test('all accounts failing auth → returns 401 to the client', async () => {
  let hits = 0;
  const upstream = http.createServer((_req, res) => {
    hits++;
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000 },
    { name: 'b', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false, // isolate 401 failover from background warm-up probes
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    assert.equal(res.status, 401);
    assert.ok(hits >= 1 && hits <= 4, `expected bounded retries, got ${hits}`);
    // Cascade guard (2026-09-05 incident): a 401 that repeats across accounts is
    // evidence about the REQUEST, so the fleet must stay in rotation. Before the
    // guard this asserted the opposite — one bad request parked every account.
    assert.ok(am.accounts.every(a => a.status !== 'error'),
      `no account may be parked by a request-scoped 401, got ${JSON.stringify(am.accounts.map(a => [a.name, a.status]))}`);
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Cascade guard — regression for the 2026-09-05 outage: ONE request walked the
// failover chain, every account answered 401, and all 9 it touched were parked
// with 'auth-revoked'. A direct probe afterwards proved those credentials were
// still valid. Two independent accounts rejecting the same request is evidence
// about the request; the fleet must stay in rotation.
// Spec: docs/specs/2026-09-05-auth-401-cascade-guard.md
test('a 401 cascade across the fleet parks nobody and does not loop', async () => {
  const hits = new Map();
  const upstream = http.createServer((req, res) => {
    const auth = req.headers['authorization'] || '';
    hits.set(auth, (hits.get(auth) || 0) + 1);
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000 },
    { name: 'b', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 },
    { name: 'c', type: 'oauth', accessToken: 'tok-c', expiresAt: Date.now() + 3600_000 },
    { name: 'd', type: 'oauth', accessToken: 'tok-d', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    // Continuity ON: without it the loop breaks on `!continuity.enabled` and
    // the fleet-wide auth check below is never load-bearing.
    continuityMode: true,
    continuityMaxWaitMs: 1500,
    continuityMaxSleepMs: 50,
  });
  const proxyPort = await listen(proxy);

  try {
    const startedAt = performance.now();
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    const text = await res.text();
    // With continuity enabled, if the fleet-wide "everyone failed auth" checks
    // stopped counting a non-parked 401 account, this request would sit in the
    // capacity wait until the deadline instead of surfacing its 401.
    assert.ok(performance.now() - startedAt < 750,
      `a request nobody authenticates must fail fast, took ${performance.now() - startedAt}ms of a 1500ms continuity deadline`);
    assert.equal(res.status, 401, 'a request nobody authenticates still surfaces 401, not a 429 backoff');
    assert.match(text, /stay in rotation/, 'the client message must not send the operator re-logging in');
    assert.deepEqual(
      am.accounts.filter(a => a.status === 'error').map(a => a.name),
      [],
      'one bad request must not park any account',
    );
    for (const [auth, count] of hits) {
      assert.equal(count, 1, `${auth} was retried ${count}× — a non-parked 401 account must still be excluded`);
    }
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Two accounts refuse a request a third accepts: each refuser gets one piece of
// evidence (suspect), nobody is parked by one request. (Before: the first was
// parked, then the second refusal rolled the park back.)
test('two refusals of a request a third account accepts suspect both and park nobody', async () => {
  const upstream = http.createServer((req, res) => {
    const auth = req.headers['authorization'] || '';
    if (auth.includes('tok-c')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000 },
    { name: 'b', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 },
    { name: 'c', type: 'oauth', accessToken: 'tok-c', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    assert.equal(res.status, 200, 'the request must still fail over to the account that serves it');
    assert.equal(am.accounts[0].status, 'active', 'one request never parks');
    assert.equal(am.accounts[0].errorReason ?? null, null);
    assert.equal(am.accounts[1].status, 'active');
    assert.deepEqual(am.getStatus().accounts.map(a => Boolean(a.authSuspect)), [true, true, false]);
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Concurrent requests during an upstream-wide 401 (2, 4, 8, 16 × 20 rounds)
// live in test/server-401-storm.test.js with the rest of the evidence rule.

// A failed token refresh is the account's OWN evidence — it does not depend on
// the request — so a 401 must neither revive it nor relabel it ('auth-revoked'
// would also cost it the refresh-sweep self-healing that `_errorFromRefresh`
// buys). The other two refusals of a request nobody accepted park nobody.
test('a request nobody accepts leaves a refresh-failed account parked with its own reason', async () => {
  const upstream = http.createServer((_req, res) => {
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000 }, // unexplained 401 (no refresh)
    { name: 'b', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 }, // unexplained 401 too
    { name: 'c', type: 'oauth', accessToken: 'tok-c', refreshToken: 'r', expiresAt: Date.now() + 3600_000 }, // its own refresh fails
  ], 0.98);
  // Only the 401-triggered FORCED refresh is stubbed; the pre-dispatch
  // freshness check is a no-op here (the tokens are an hour from expiry),
  // exactly as the real ensureTokenFresh behaves.
  am.ensureTokenFresh = async (account, force) => {
    if (!force || account.name !== 'c') return;
    account.status = 'error';           // refresh endpoint rejected it
    account.errorReason = 'refresh-failed';
    account._errorFromRefresh = true;
  };
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    assert.equal(res.status, 401);
    assert.equal(am.accounts[0].status, 'active', 'a request nobody accepted parks nobody');
    assert.equal(am.accounts[1].status, 'active');
    assert.equal(am.accounts[2].status, 'error', 'a failed refresh is account-scoped evidence, keep it parked');
    assert.equal(am.accounts[2].errorReason, 'refresh-failed', 'the 401 must not relabel it auth-revoked');
    assert.equal(am.accounts[2]._errorFromRefresh, true, 'and must not strip its refresh-sweep self-healing');
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Adversarial review 2026-09-05: an account that arrives already parked by its
// OWN evidence (its forced refresh failed) is no refuser. A degraded account
// visited first must not shield the genuinely revoked one behind it: that one
// still gets its evidence when the healthy third accepts, and is parked on the
// second independent request. (Before: parked at its first 401 in a pool of two
// with no accepting account.)
test('an account parked by its own failed refresh does not shield the next refuser from evidence', async () => {
  const upstream = http.createServer((req, res) => {
    if (String(req.headers.authorization).includes('tok-ok')) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    // visited FIRST, and parks itself: its forced refresh fails
    { name: 'refresh-broken', type: 'oauth', accessToken: 'tok-r', refreshToken: 'r', expiresAt: Date.now() + 3600_000, priority: 0 },
    // visited SECOND, unambiguous: no refresh to try, 401 on a valid token
    { name: 'revoked', type: 'oauth', accessToken: 'tok-u', expiresAt: Date.now() + 3600_000, priority: 1 },
    { name: 'ok', type: 'oauth', accessToken: 'tok-ok', expiresAt: Date.now() + 3600_000, priority: 2 },
  ], 0.98);
  for (const a of am.accounts) am.updateQuota(a, MEASURED, { status: 200 });
  am.ensureTokenFresh = async (account, force) => {
    if (!force || account.name !== 'refresh-broken') return;
    account.status = 'error';
    account.errorReason = 'refresh-failed';
    account._errorFromRefresh = true;
  };
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  const send = async () => {
    await new Promise(resolve => setTimeout(resolve, 2)); // apart from the suspicion's millisecond
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    return res.status;
  };

  try {
    assert.equal(await send(), 200);
    assert.equal(am.accounts[0].status, 'error', 'the refresh-broken account stays parked on its own evidence');
    assert.equal(am.accounts[0].errorReason, 'refresh-failed');
    assert.deepEqual(am.getStatus().accounts.map(a => Boolean(a.authSuspect)), [false, true, false],
      'the refresh-broken account is no refuser; the revoked one gets its evidence');
    assert.equal(await send(), 200);
    assert.equal(am.accounts[1].status, 'error',
      'the revoked account is parked even though a degraded account was visited first');
    assert.equal(am.accounts[1].errorReason, 'auth-revoked');
  } finally {
    proxy.close();
    upstream.close();
  }
});

// The literal incident shape: the forced refresh SUCCEEDS and the retried
// request is rejected again. That is the path the 2026-09-05 outage took
// ("Token refreshed for account …" immediately followed by another 401).
test('a cascade of refresh-succeeded-then-401 accounts parks nobody', async () => {
  const hits = new Map();
  const upstream = http.createServer((req, res) => {
    const auth = req.headers['authorization'] || '';
    hits.set(auth, (hits.get(auth) || 0) + 1);
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', refreshToken: 'r', expiresAt: Date.now() + 3600_000 },
    { name: 'b', type: 'oauth', accessToken: 'tok-b', refreshToken: 'r', expiresAt: Date.now() + 3600_000 },
    { name: 'c', type: 'oauth', accessToken: 'tok-c', refreshToken: 'r', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  let refreshes = 0;
  am.ensureTokenFresh = async (_account, force) => { if (force) refreshes++; }; // refresh succeeds, status untouched
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    assert.equal(res.status, 401);
    assert.ok(refreshes >= 2, `each rejected account must get its one forced refresh, got ${refreshes}`);
    assert.deepEqual(
      am.accounts.filter(a => a.status === 'error').map(a => a.name),
      [],
      'a successful refresh followed by another 401 across accounts is request-scoped — park nobody',
    );
    for (const [auth, count] of hits) {
      assert.equal(count, 2, `${auth} got ${count} hits — expected the original plus one post-refresh retry`);
    }
  } finally {
    proxy.close();
    upstream.close();
  }
});

// The codex provider gates its pre-dispatch model fallback on
// `fleetModelQuarantined()`, which counts "live" accounts. A cascade leaves a
// 401'd account un-parked but excluded for this request, so that count has to
// honour ctx.auth401 — otherwise the request neither fast-fails nor falls back
// and instead waits out the continuity deadline (adversarial review 2026-09-05).
// The shape that actually falsifies: the cascade must NOT make the fleet look
// model-capable. Two accounts 401 (so they are excluded but deliberately not
// parked) and a third, untouched account is model-quarantined for the requested
// model. Only when fleetModelQuarantined() honours ctx.auth401 does the loop
// see "nothing here can serve this model" and break; otherwise the two excluded
// accounts still count as live model-capable candidates and the request waits
// out the whole continuity deadline.
test('a codex cascade does not leave the fleet looking model-capable', async () => {
  const seen = [];
  const upstream = http.createServer((req, res) => {
    seen.push(req.headers['authorization'] || '');
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager([
    { name: 'cx-a', provider: 'codex', type: 'oauth', accessToken: 'tok-a', expiresAt: Date.now() + 3600_000 },
    { name: 'cx-b', provider: 'codex', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 },
    { name: 'cx-c', provider: 'codex', type: 'oauth', accessToken: 'tok-c', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  am.markModelUnsupported(2, 'gpt-5.6'); // healthy, but cannot serve this model
  const continuityMaxWaitMs = 1500;
  const proxy = createProxyServer(am, {
    provider: 'codex',
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    codexUsageRefresh: false,
    continuityMode: true,
    continuityMaxWaitMs,
    continuityMaxSleepMs: 50,
  });
  const proxyPort = await listen(proxy);

  try {
    const startedAt = performance.now();
    const res = await fetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gpt-5.6', input: [] }),
    });
    await res.text();
    const elapsed = performance.now() - startedAt;
    assert.ok(elapsed < continuityMaxWaitMs / 2,
      `the cascade must not be waited out; took ${elapsed}ms of a ${continuityMaxWaitMs}ms deadline`);
    assert.deepEqual(am.accounts.filter(a => a.status === 'error').map(a => a.name), [],
      'the cascade guard applies on the codex path too');
    assert.ok(!seen.some(auth => auth.includes('tok-c')),
      'the model-quarantined account must never be dispatched to');
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Codex review 2026-09-05: the background `refreshLapsedTokens` sweep bumps
// `_credentialGeneration` but deliberately does NOT heal an 'auth-revoked'
// park (it only heals `_errorFromRefresh` accounts). The old guard parked at the
// first 401 and rolled back on the second, so a sweep in between could strand
// the park. The evidence rule parks nobody for a request nobody accepted, so a
// sweep landing mid-request must leave the account exactly as it was.
test('a background token refresh during a request nobody accepts leaves the account in rotation', async () => {
  let sweptDuringRequest = false;
  const am = new AccountManager([
    { name: 'a', type: 'oauth', accessToken: 'tok-a', refreshToken: 'r', expiresAt: Date.now() + 3600_000 },
    { name: 'b', type: 'oauth', accessToken: 'tok-b', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  const upstream = http.createServer((req, res) => {
    // While serving the SECOND account, simulate exactly what the sweep does to
    // the already-parked first account: new credentials, generation bumped,
    // park left in place because `_errorFromRefresh` is false.
    if ((req.headers['authorization'] || '').includes('tok-b') && !sweptDuringRequest) {
      const parkedAccount = am.accounts[0];
      parkedAccount._credentialGeneration = (parkedAccount._credentialGeneration || 0) + 1;
      parkedAccount.expiresAt = Date.now() + 7200_000;
      sweptDuringRequest = true;
    }
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
  });
  const upstreamPort = await listen(upstream);
  am.ensureTokenFresh = async () => {}; // forced refresh succeeds, status untouched
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    await res.text();
    assert.equal(res.status, 401);
    assert.ok(sweptDuringRequest, 'the simulated sweep must actually have run mid-request');
    assert.equal(am.accounts[0].status, 'active',
      'a credential refresh mid-request must not leave the account parked');
    assert.equal(am.accounts[0].errorReason ?? null, null);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('Codex 401 body cancelled by the proxy: no uncaught error, the worker keeps serving', async () => {
  // On Node 18 / early 20 and 22 a Readable.toWeb body cancelled by the 401 path closed its controller again on
  // the message's 'close' (uncaught ERR_INVALID_STATE, the worker died): the cancel must stay quiet on any Node.
  const upstream = http.createServer((_req, res) => {
    res.writeHead(401, { 'content-type': 'application/json' });
    res.end('{"type":"error","error":{"type":"authentication_error"}}');
  });
  const uncaught = [];
  const onUncaught = err => uncaught.push(err);
  process.on('uncaughtException', onUncaught);
  let proxy;
  try {
    const upstreamPort = await listen(upstream);
    const am = new AccountManager([
      { name: 'a', provider: 'codex', type: 'oauth', accessToken: 'codex-a', expiresAt: Date.now() + 3_600_000 },
    ], 0.98);
    proxy = createProxyServer(am, {
      provider: 'codex', upstream: `http://127.0.0.1:${upstreamPort}`, activeWarmup: false, codexUsageRefresh: false,
    });
    const proxyPort = await listen(proxy);
    const response = await fetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ model: 'gpt-5.6', input: [] }),
    });
    await response.text();
    assert.equal(response.status, 401);
    await new Promise(resolve => setTimeout(resolve, 250)); // past the upstream message's end and close
    assert.deepEqual(uncaught.map(err => err.code ?? err.message), []);
    assert.equal((await fetch(`http://127.0.0.1:${proxyPort}/teamclaude/status`)).status, 200);
  } finally {
    process.off('uncaughtException', onUncaught);
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  }
});

// The subscription-ended inference rides the park, which the 401 evidence rule
// makes on the second independent request another account accepted.
test('Codex 401 before a declared subscription end remains an authentication error', async () => {
  const result = await codexCancellation401({ endsAt: new Date(Date.now() + 3_600_000).toISOString() });

  assert.equal(result.responseStatus, 200, 'the healthy account serves');
  assert.equal(result.cancelledHits, 2, 'parked on the second independent refusal');
  assert.equal(result.account.status, 'error');
  assert.equal(result.account.errorReason, 'auth-revoked');
  assert.equal(result.account.subscriptionCancellation.status, 'scheduled');
  assert.deepEqual(result.persisted, [], 'ordinary auth failures do not rewrite cancellation metadata');
});

// A declared end date that has passed is evidence on its own: the first 401
// after it (refresh included) infers subscription-ended, with or without an
// account that accepts the request.
test('Codex 401 after a declared subscription end persists subscription-ended', async () => {
  const result = await codexCancellation401({ endsAt: new Date(Date.now() - 1).toISOString() });

  assert.equal(result.responseStatus, 200);
  assert.equal(result.cancelledHits, 1, 'the first refusal after the declared date');
  assert.equal(result.account.status, 'error');
  assert.equal(result.account.errorReason, 'subscription-ended');
  assert.equal(result.account.subscriptionCancellation.status, 'ended');
  assert.equal(result.persisted.length, 1);
  assert.equal(result.persisted[0].evidence, 'auth-failure-after-cancellation');
});

test('Codex 401 on a cancellation with no known date persists subscription-ended', async () => {
  const result = await codexCancellation401({ endsAt: null });

  assert.equal(result.responseStatus, 200);
  assert.equal(result.account.errorReason, 'subscription-ended');
  assert.equal(result.account.subscriptionCancellation.status, 'ended');
});

test('a one-account Codex pool with no declared cancellation date never infers subscription-ended from request 401s', async () => {
  for (const declared of [false, true]) { // no cancellation at all / a cancellation whose date is unknown
    const result = await codexCancellation401({ endsAt: null, healthy: false, declared });

    assert.equal(result.responseStatus, 401);
    assert.equal(result.account.status, 'active', `declared ${declared}`);
    assert.equal(result.account.errorReason ?? null, null);
    assert.equal(result.account.subscriptionCancellation?.status, declared ? 'scheduled' : undefined);
    assert.deepEqual(result.persisted, []);
  }
});

test('a one-account Codex pool past its declared cancellation date infers subscription-ended on the first 401', async () => {
  const result = await codexCancellation401({ endsAt: new Date(Date.now() - 1).toISOString(), healthy: false });

  assert.equal(result.responseStatus, 401);
  assert.equal(result.cancelledHits, 1);
  assert.equal(result.account.status, 'error');
  assert.equal(result.account.errorReason, 'subscription-ended');
  assert.equal(result.account.subscriptionCancellation.status, 'ended');
  assert.equal(result.persisted.length, 1);
  assert.equal(result.persisted[0].evidence, 'auth-failure-after-cancellation');
});

for (const refreshStatus of [401, 400]) {
  test(`Codex upstream 401 plus terminal refresh ${refreshStatus} preserves subscription-ended`, async () => {
    const result = await codexCancellation401WithTerminalRefresh({ refreshStatus });

    assert.equal(result.responseStatus, 401);
    assert.equal(result.account.status, 'error');
    assert.equal(result.account.errorReason, 'subscription-ended');
    assert.equal(result.account.subscriptionCancellation.status, 'ended');
  });
}
