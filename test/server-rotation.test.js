import test from 'node:test';
import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { buildClaudeRecoveryEnv } from '../src/claude-auth.js';
import { createProxyServer } from '../src/server.js';

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

async function close(server) {
  if (!server.listening) return;
  server.close();
  await once(server, 'close');
}

function makeManager(count) {
  return new AccountManager(Array.from({ length: count }, (_, index) => ({
    name: `account-${index}`,
    accountUuid: `uuid-${index}`,
    type: 'oauth',
    accessToken: `fixture-${index}`,
    expiresAt: Date.now() + 60_000,
  })), 0.98, 0);
}

test('loopback rotate endpoint switches active account without persisting config', async t => {
  const accountInputs = [
    {
      name: 'account-a',
      accountUuid: 'uuid-a',
      type: 'oauth',
      accessToken: 'fixture-a',
      expiresAt: Date.now() + 60_000,
      enabled: true,
      priority: 7,
    },
    {
      name: 'account-b',
      accountUuid: 'uuid-b',
      type: 'oauth',
      accessToken: 'fixture-b',
      expiresAt: Date.now() + 60_000,
      enabled: true,
      priority: 9,
    },
  ];
  const beforeConfig = structuredClone(accountInputs);
  const manager = new AccountManager(accountInputs, 0.98, 0);
  manager.currentIndex = 0;
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);

  const statusHeaders = {
    'x-api-key': 'fixture-proxy-key',
    'x-teamcodex-status-identity': '1',
  };
  const before = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
    headers: statusHeaders,
  });
  const beforeStatus = await before.json();
  const response = await fetch(`http://127.0.0.1:${port}/teamclaude/rotate`, {
    method: 'POST',
    headers: { 'x-api-key': 'fixture-proxy-key' },
  });
  const body = await response.json();
  const after = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
    headers: statusHeaders,
  });
  const afterStatus = await after.json();

  assert.equal(response.status, 200);
  assert.deepEqual(Object.keys(body).sort(), [
    'currentAccount',
    'currentAccountUuid',
    'previousAccount',
    'previousAccountUuid',
    'rotated',
  ]);
  assert.deepEqual(body, {
    rotated: true,
    previousAccount: 'account-a',
    previousAccountUuid: 'uuid-a',
    currentAccount: 'account-b',
    currentAccountUuid: 'uuid-b',
  });
  assert.equal(beforeStatus.currentAccount, 'account-a');
  assert.equal(afterStatus.currentAccount, 'account-b');
  assert.deepEqual(accountInputs, beforeConfig);
});

test('rotate endpoint rejects unsafe requests and unavailable fleets', async t => {
  const manager = makeManager(1);
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const url = `http://127.0.0.1:${port}/teamclaude/rotate`;

  const missingKey = await fetch(url, { method: 'POST' });
  assert.equal(missingKey.status, 401);
  assert.equal(manager.currentIndex, 0);

  const headers = { 'x-api-key': 'fixture-proxy-key' };
  const wrongMethod = await fetch(url, { headers });
  assert.equal(wrongMethod.status, 405);
  assert.equal(wrongMethod.headers.get('allow'), 'POST');

  const withBody = await fetch(url, {
    method: 'POST',
    headers: { ...headers, 'content-type': 'application/json' },
    body: '{}',
  });
  assert.equal(withBody.status, 400);

  const noAlternative = await fetch(url, { method: 'POST', headers });
  const body = await noAlternative.json();
  assert.equal(noAlternative.status, 409);
  assert.deepEqual(Object.keys(body).sort(), ['error', 'type']);
  assert.deepEqual(Object.keys(body.error).sort(), ['message', 'type']);
  assert.equal(body.error.type, 'no_alternative_account');
  assert.equal(manager.currentIndex, 0);
});

test('recovery auth pins each session to its rotated account across concurrent rotations', async t => {
  let selectedSecondAccount = false;
  const upstream = http.createServer((req, res) => {
    selectedSecondAccount = req.headers.authorization === 'Bearer fixture-b';
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{"ok":true}');
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);

  const manager = new AccountManager([
    {
      name: 'account-a',
      accountUuid: 'uuid-a',
      type: 'oauth',
      accessToken: 'fixture-a',
      expiresAt: Date.now() + 60_000,
    },
    {
      name: 'account-b',
      accountUuid: 'uuid-b',
      type: 'oauth',
      accessToken: 'fixture-b',
      expiresAt: Date.now() + 60_000,
    },
  ], 0.98, 0);
  manager.currentIndex = 0;
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const controlHeaders = { 'x-api-key': 'fixture-proxy-key' };

  const firstRotate = await fetch(`http://127.0.0.1:${port}/teamclaude/rotate`, {
    method: 'POST',
    headers: controlHeaders,
  });
  const firstResult = await firstRotate.json();
  const recoveryEnv = buildClaudeRecoveryEnv({
    ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
  }, firstResult.currentAccountUuid);

  const secondRotate = await fetch(`http://127.0.0.1:${port}/teamclaude/rotate`, {
    method: 'POST',
    headers: controlHeaders,
  });
  const secondResult = await secondRotate.json();
  assert.equal(firstResult.currentAccount, 'account-b');
  assert.equal(secondResult.currentAccount, 'account-a');
  assert.equal(manager.currentIndex, 0);

  const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${recoveryEnv.ANTHROPIC_AUTH_TOKEN}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({ model: 'test-model', messages: [] }),
  });
  await response.text();

  assert.equal(response.status, 200);
  assert.equal(selectedSecondAccount, true);
});

test('rotate endpoint excludes the caller recovery UUID when global current belongs to another session', async t => {
  const manager = new AccountManager([
    {
      name: 'account-a',
      accountUuid: 'uuid-a',
      type: 'oauth',
      accessToken: 'fixture-a',
      expiresAt: Date.now() + 60_000,
    },
    {
      name: 'account-b',
      accountUuid: 'uuid-b',
      type: 'oauth',
      accessToken: 'fixture-b',
      expiresAt: Date.now() + 60_000,
    },
  ], 0.98, 0);
  manager.currentIndex = 0;
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    upstream: 'http://127.0.0.1:1',
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const recoveryEnv = buildClaudeRecoveryEnv({
    ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
  }, 'uuid-b');

  const response = await fetch(`http://127.0.0.1:${port}/teamclaude/rotate`, {
    method: 'POST',
    headers: {
      'x-api-key': 'fixture-proxy-key',
      authorization: `Bearer ${recoveryEnv.ANTHROPIC_AUTH_TOKEN}`,
    },
  });
  const result = await response.json();

  assert.equal(response.status, 200);
  assert.deepEqual(result, {
    rotated: true,
    previousAccount: 'account-b',
    previousAccountUuid: 'uuid-b',
    currentAccount: 'account-a',
    currentAccountUuid: 'uuid-a',
  });
  assert.equal(manager.currentIndex, 0);
});

test('loopback malformed recovery marker is rejected before upstream dispatch', async t => {
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{"ok":true}');
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);

  const manager = makeManager(1);
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);

  const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: {
      authorization: String.fromCharCode(66, 101, 97, 114, 101, 114, 32, 116, 101, 97, 109, 99, 108, 97, 117, 100, 101, 45, 108, 111, 99, 97, 108, 45, 114, 101, 99, 111, 118, 101, 114, 121, 58, 42, 42, 42),
      'content-type': 'application/json',
    },
    body: JSON.stringify({ model: 'test-model', messages: [] }),
  });

  assert.equal(response.status, 403);
  assert.equal(upstreamHits, 0);
});

test('a quota-exhausted recovery account and a rejected alternate yield to healthy capacity', async t => {
  const upstreamAuth = [];
  const upstream = http.createServer((req, res) => {
    upstreamAuth.push(req.headers.authorization);
    if (req.headers.authorization === 'Bearer fixture-b') {
      res.writeHead(429, {
        'content-type': 'application/json',
        'retry-after': '300',
        'anthropic-ratelimit-unified-status': 'rejected',
      });
      res.end(JSON.stringify({ type: 'error', error: { type: 'rate_limit_error' } }));
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{"ok":true}');
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);

  const manager = new AccountManager([
    {
      name: 'account-a', accountUuid: 'uuid-a', type: 'oauth',
      accessToken: 'fixture-a', expiresAt: Date.now() + 60_000, priority: 0,
    },
    {
      name: 'account-b', accountUuid: 'uuid-b', type: 'oauth',
      accessToken: 'fixture-b', expiresAt: Date.now() + 60_000, priority: 1,
    },
    {
      name: 'account-c', accountUuid: 'uuid-c', type: 'oauth',
      accessToken: 'fixture-c', expiresAt: Date.now() + 60_000, priority: 2,
    },
  ], 0.98, 0);
  manager.updateQuota(0, {
    'anthropic-ratelimit-unified-5h-utilization': '0.99',
    'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + 60_000) / 1000)),
  });
  for (const index of [1, 2]) {
    manager.updateQuota(index, {
      'anthropic-ratelimit-unified-5h-utilization': '0.1',
      'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + 60_000) / 1000)),
    });
  }
  manager.currentIndex = 0;

  const server = createProxyServer(manager, {
    proxy: { apiKey: '' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    continuityMode: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const recoveryEnv = buildClaudeRecoveryEnv({
    ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
  }, 'uuid-a');

  const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${recoveryEnv.ANTHROPIC_AUTH_TOKEN}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({ model: 'test-model', messages: [] }),
  });

  assert.equal(response.status, 200);
  assert.deepEqual(upstreamAuth, ['Bearer fixture-b', 'Bearer fixture-c']);
  assert.equal(manager.accounts[1].status, 'throttled');
});

test('recovery UUID fails closed if selected account is removed during token refresh', async t => {
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{"ok":true}');
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);

  const manager = makeManager(2);
  let markRefreshStarted;
  const refreshStarted = new Promise(resolve => {
    markRefreshStarted = resolve;
  });
  let allowRefreshToFinish;
  const refreshMayFinish = new Promise(resolve => {
    allowRefreshToFinish = resolve;
  });
  const ensureTokenFresh = manager.ensureTokenFresh.bind(manager);
  manager.ensureTokenFresh = async account => {
    if (account.accountUuid === 'uuid-1') {
      markRefreshStarted();
      await refreshMayFinish;
    }
    return ensureTokenFresh(account);
  };

  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    continuityMode: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const recoveryEnv = buildClaudeRecoveryEnv({
    ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
  }, 'uuid-1');

  const responsePromise = fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: {
      authorization: `Bearer ${recoveryEnv.ANTHROPIC_AUTH_TOKEN}`,
      'content-type': 'application/json',
    },
    body: JSON.stringify({ model: 'test-model', messages: [] }),
  });
  await refreshStarted;
  const selected = manager.accounts.find(account => account.accountUuid === 'uuid-1');
  manager.removeAccount(selected.index);
  allowRefreshToFinish();
  const response = await responsePromise;

  assert.equal(response.status, 409);
  assert.equal(upstreamHits, 0);
});

for (const scenario of ['model-exhausted', 'transient-429', 'disabled', 'auth-error', 'missing']) {
  test(`recovery routing handles ${scenario} identity without hanging`, async t => {
    const auth = [];
    const upstream = http.createServer((req, res) => {
      auth.push(req.headers.authorization);
      if (scenario === 'transient-429' && req.headers.authorization === 'Bearer fixture-0') {
        res.writeHead(429, { 'content-type': 'application/json', 'retry-after': '60' });
        res.end('{"type":"error","error":{"type":"rate_limit_error"}}');
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
    });
    t.after(() => close(upstream));
    const upstreamPort = await listen(upstream);
    const manager = makeManager(2);
    if (scenario !== 'transient-429') manager.accounts[0].quota.modelWeekly['7d_oi'] = {
      utilization: 1, reset: Date.now() + 3600000,
    };
    if (scenario === 'disabled') manager.accounts[0].enabled = false;
    if (scenario === 'auth-error') manager.accounts[0].status = 'error';
    const server = createProxyServer(manager, {
      proxy: { apiKey: 'fixture-proxy-key' },
      upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false,
      continuityMode: false,
    });
    t.after(() => close(server));
    const port = await listen(server);
    const recovery = buildClaudeRecoveryEnv({ ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}` },
      scenario === 'missing' ? 'unknown-uuid' : 'uuid-0');
    const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', authorization: `Bearer ${recovery.ANTHROPIC_AUTH_TOKEN}` },
      body: JSON.stringify({ model: 'claude-fable-5-1', messages: [] }),
      signal: AbortSignal.timeout(3000),
    });
    await response.text();
    assert.equal(response.status, ['model-exhausted', 'transient-429'].includes(scenario) ? 200 : 429);
    assert.deepEqual(auth, scenario === 'transient-429'
      ? ['Bearer fixture-0', 'Bearer fixture-1']
      : scenario === 'model-exhausted' ? ['Bearer fixture-1'] : []);
  });
}

// A recovery-pinned request must stay on its account after a model 404 or a
// credits_required 429 (no replay on another account). The pin used to be
// cleared before dispatch, so both guards were always true.
// (tp-fix-server-forward, 2026-11-29)
for (const answer of ['model-404', 'credits-required']) {
  test(`a recovery-pinned request is not replayed after a ${answer}`, async t => {
    const auth = [];
    const upstream = http.createServer((req, res) => {
      auth.push(req.headers.authorization);
      if (req.headers.authorization !== 'Bearer fixture-0') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end('{"ok":true}');
      } else if (answer === 'model-404') {
        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ type: 'error', error: { type: 'not_found_error', message: 'model: claude-mythos-5-2' } }));
      } else {
        res.writeHead(429, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ type: 'error', error: {
          type: 'rate_limit_error', message: 'Mythos 5.2 requires usage credits.',
          details: { error_code: 'credits_required', disabled_reason: 'org_level_disabled' },
        } }));
      }
    });
    t.after(() => close(upstream));
    const upstreamPort = await listen(upstream);
    const manager = makeManager(2);
    const server = createProxyServer(manager, {
      proxy: { apiKey: 'fixture-proxy-key' },
      upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false,
      continuityMode: false,
    });
    t.after(() => close(server));
    const port = await listen(server);
    const recovery = buildClaudeRecoveryEnv({ ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}` }, 'uuid-0');
    const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', authorization: `Bearer ${recovery.ANTHROPIC_AUTH_TOKEN}` },
      body: JSON.stringify({ model: 'claude-mythos-5-2', messages: [] }),
      signal: AbortSignal.timeout(3000),
    });
    await response.text();
    assert.equal(response.status, answer === 'model-404' ? 404 : 429);
    assert.deepEqual(auth, ['Bearer fixture-0']);
  });
}

// The 401 same-account retry is still the pinned request: a model 404 on it
// must not replay elsewhere either. (audit atp8laz, 2026-11-29)
test('a recovery-pinned request stays pinned through its 401 same-account retry', async t => {
  const auth = [];
  const upstream = http.createServer((req, res) => {
    auth.push(req.headers.authorization);
    if (req.headers.authorization !== 'Bearer fixture-0') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
    } else if (auth.length === 1) {
      res.writeHead(401, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
    } else {
      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ type: 'error', error: { type: 'not_found_error', message: 'model: claude-mythos-5-2' } }));
    }
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);
  const manager = makeManager(2);
  for (const a of manager.accounts) a.refreshToken = 'fixture-refresh'; // makes the 401 path try a refresh
  manager.ensureTokenFresh = async () => {}; // the forced refresh "succeeds"; no token endpoint is called
  const server = createProxyServer(manager, {
    proxy: { apiKey: 'fixture-proxy-key' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    continuityMode: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const recovery = buildClaudeRecoveryEnv({ ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}` }, 'uuid-0');
  const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${recovery.ANTHROPIC_AUTH_TOKEN}` },
    body: JSON.stringify({ model: 'claude-mythos-5-2', messages: [] }),
    signal: AbortSignal.timeout(3000),
  });
  await response.text();
  assert.equal(response.status, 404);
  assert.deepEqual(auth, ['Bearer fixture-0', 'Bearer fixture-0']);
});

// A pin to an account that can never serve (disabled, auth error, missing)
// fails closed at once even with continuity on: waiting cannot help, since the
// rest of the fleet is not this request's. (tp-fix-server-forward, 2026-11-29)
for (const scenario of ['disabled', 'auth-error', 'missing']) {
  test(`with continuity on, a recovery pin to a ${scenario} account answers without waiting`, async t => {
    let hits = 0;
    const upstream = http.createServer((_req, res) => {
      hits += 1;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
    });
    t.after(() => close(upstream));
    const upstreamPort = await listen(upstream);
    const answers = [];
    for (const continuityMode of [false, true]) {
      const manager = makeManager(2);
      if (scenario === 'disabled') manager.accounts[0].enabled = false;
      if (scenario === 'auth-error') manager.accounts[0].status = 'error';
      const server = createProxyServer(manager, {
        proxy: { apiKey: 'fixture-proxy-key' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        continuityMode,
        continuityMaxWaitMs: 3000,
        continuityMaxSleepMs: 50,
      });
      t.after(() => close(server));
      const port = await listen(server);
      const recovery = buildClaudeRecoveryEnv({ ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}` },
        scenario === 'missing' ? 'unknown-uuid' : 'uuid-0');
      const started = performance.now();
      const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', authorization: `Bearer ${recovery.ANTHROPIC_AUTH_TOKEN}` },
        body: JSON.stringify({ model: 'claude-fable-5-1', messages: [] }),
        signal: AbortSignal.timeout(5000),
      });
      answers.push({ status: response.status, body: await response.text(), ms: performance.now() - started });
    }
    assert.equal(answers[1].status, 429);
    assert.ok(answers[1].ms < 1500, `answered in ${answers[1].ms}ms, not after the continuity budget`);
    assert.equal(answers[1].body, answers[0].body, 'the same answer as with continuity off');
    assert.equal(hits, 0);
  });
}

// A control path with a query string is never proxied upstream with a pool
// credential. It is refused rather than served: the supervisor fences these
// paths by exact match, so serving `/teamclaude/rotate?x=1` here would let a
// remote caller past the local-only fence. The OAuth token relay matches by
// path (relayed untouched, the client's own credential).
// (tp-fix-server-forward, 2026-11-29)
test('control paths with a query are refused, never forwarded with a pool credential', async t => {
  const seen = [];
  const upstream = http.createServer((req, res) => {
    seen.push({ method: req.method, url: req.url, auth: req.headers.authorization ?? null });
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{"ok":true}');
  });
  t.after(() => close(upstream));
  const upstreamPort = await listen(upstream);
  const server = createProxyServer(makeManager(2), {
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  t.after(() => close(server));
  const port = await listen(server);
  const call = (method, path, headers = {}) => fetch(`http://127.0.0.1:${port}${path}`, { method, headers });
  for (const [method, path] of [
    ['GET', '/teamclaude/status?x=1'],
    ['POST', '/teamclaude/rotate?x=1'],
    ['POST', '/teamclaude/reload?x=1'],
    ['POST', '/teamclaude/accounts/sync?x=1'],
  ]) {
    const res = await call(method, path);
    await res.text();
    assert.equal(res.status, 404, `${method} ${path}`);
  }
  assert.deepEqual(seen, [], 'nothing reached the upstream');

  const token = await call('POST', '/v1/oauth/token?x=1', { authorization: 'Bearer client-own' });
  await token.text();
  assert.deepEqual(seen, [{ method: 'POST', url: '/v1/oauth/token?x=1', auth: 'Bearer client-own' }],
    'the token call is relayed with the client credential, not a pool one');
});
