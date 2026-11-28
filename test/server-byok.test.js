import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { Readable } from 'node:stream';
import { EventEmitter } from 'node:events';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';
import { CLAUDE_CODE_SYSTEM_MARKER } from '../src/byok.js';

// The BYOK surface (config.byok) normalizes a third-party client's request for
// upstream. The invariant that matters more than the feature: traffic on the
// existing paths must be untouched, byte for byte, because a changed `system`
// block changes the prompt-cache key for every Claude Code session.

const BYOK_KEY = 'byok-test-secret-0123456789';

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

function makeAccounts(n) {
  return Array.from({ length: n }, (_, i) => ({
    name: `acct-${i}`,
    type: 'oauth',
    accessToken: `tok-${i}`,
    refreshToken: `r-${i}`,
    expiresAt: Date.now() + 3600_000,
  }));
}

function startProxy(am, upstreamPort, overrides = {}) {
  return createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    ...overrides,
  });
}

function byokEnabled(extra = {}) {
  return { byok: { enabled: true, apiKey: BYOK_KEY, minUsableAccounts: 0, ...extra } };
}

// Sends the path verbatim (no client-side dot-segment resolution).
function rawRequest(port, path, { method = 'GET', headers = {}, body = null } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path, method, headers }, (res) => {
      const chunks = [];
      res.on('data', c => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString() }));
    });
    req.on('error', reject);
    if (body) req.write(body);
    req.end();
  });
}

async function readRawBody(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  return Buffer.concat(chunks);
}

// An upstream that records every request it sees and answers 200.
function recordingUpstream(seen, respond) {
  return http.createServer(async (req, res) => {
    seen.push({ url: req.url, headers: { ...req.headers }, body: await readRawBody(req) });
    if (respond) return respond(res, seen.length);
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
  });
}

async function withProxy(t, { accounts = 1, overrides = {}, respond = null } = {}) {
  const seen = [];
  const upstream = recordingUpstream(seen, respond);
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(accounts), 0.98);
  const proxy = startProxy(am, upstreamPort, overrides);
  const port = await listen(proxy);
  t.after(() => new Promise(r => proxy.close(r)));
  t.after(() => new Promise(r => upstream.close(r)));
  return { seen, port };
}

// macOS has no spare loopback alias to bind (127.0.0.2 is EADDRNOTAVAIL), so the
// non-local branch is exercised by invoking the server's request listener with a
// synthetic socket. This is the only way to cover a path that a loopback client
// can never reach — and it is the path the supervisor's own auth would guard in
// production.
function dispatchWithRemoteAddress(server, { url, method = 'POST', headers = {}, remoteAddress }) {
  const handler = server.listeners('request')[0];
  const req = new Readable({ read() { this.push(null); } });
  req.url = url;
  req.method = method;
  req.headers = { 'content-type': 'application/json', ...headers };
  req.socket = { remoteAddress };

  const res = new EventEmitter();
  res.headersSent = false;
  res.destroyed = false;
  res.statusCode = null;
  res.headers = null;
  res.body = null;
  res.writeHead = (code, sent) => {
    res.statusCode = code;
    res.headers = sent;
    res.headersSent = true;
    return res;
  };
  res.end = (payload) => {
    res.body = payload ?? null;
    res.emit('finish');
    return res;
  };
  return Promise.resolve(handler(req, res)).then(() => res, () => res);
}

// --- C1/C2: existing traffic is untouched ----------------------------------

test('a claude code request is forwarded byte-identical while byok is enabled', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });
  const payload = JSON.stringify({
    model: 'claude-sonnet-5',
    system: [{ type: 'text', text: 'existing preamble' }],
    messages: [{ role: 'user', content: 'hi' }],
  });

  const res = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', origin: 'https://example.com' },
    body: payload,
  });

  assert.equal(res.status, 200);
  assert.equal(seen.length, 1);
  assert.equal(seen[0].url, '/v1/messages');
  assert.equal(seen[0].body.toString(), payload, 'body bytes must be unchanged');
  assert.equal(seen[0].headers.origin, 'https://example.com', 'non-byok headers are untouched');
  assert.equal(JSON.parse(seen[0].body.toString()).system.length, 1, 'no marker injected');
});

test('the byok path is inert when the config is absent', async (t) => {
  const { seen, port } = await withProxy(t);
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'claude-sonnet-5', messages: [] }),
  });
  assert.equal(res.status, 200);
  assert.equal(seen[0].url, '/byok/v1/messages', 'path is forwarded verbatim, not canonicalized');
  assert.equal(JSON.parse(seen[0].body.toString()).system, undefined);
});

test('byok stays disabled when enabled without an api key', async (t) => {
  const { seen, port } = await withProxy(t, {
    overrides: { byok: { enabled: true } },
  });
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'm', messages: [] }),
  });
  assert.equal(res.status, 200);
  assert.equal(seen[0].url, '/byok/v1/messages');
});

// --- the surface itself ----------------------------------------------------

test('a byok request is canonicalized, marker-injected, and origin-scrubbed', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-api-key': BYOK_KEY,
      origin: 'https://app.example.com',
      referer: 'https://app.example.com/chat',
    },
    body: JSON.stringify({ model: 'claude-sonnet-5', system: 'You are Aside.', messages: [] }),
  });

  assert.equal(res.status, 200);
  assert.equal(seen.length, 1);
  assert.equal(seen[0].url, '/v1/messages');
  assert.equal(seen[0].headers.origin, undefined);
  assert.equal(seen[0].headers.referer, undefined);
  const body = JSON.parse(seen[0].body.toString());
  assert.deepEqual(body.system, [
    { type: 'text', text: CLAUDE_CODE_SYSTEM_MARKER },
    { type: 'text', text: 'You are Aside.' },
  ]);
  assert.equal(seen[0].headers['content-length'], String(seen[0].body.length));
});

test('a byok request without the byok key is rejected', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'm', messages: [] }),
  });
  assert.equal(res.status, 401);
  assert.equal(seen.length, 0, 'upstream must never see an unauthenticated byok request');
});

test('the byok surface answers preflight locally and hides the control plane', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });

  const preflight = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, { method: 'OPTIONS' });
  assert.equal(preflight.status, 204);
  assert.ok(preflight.headers.get('access-control-allow-headers'));

  const status = await fetch(`http://127.0.0.1:${port}/byok/teamclaude/status`, {
    headers: { 'x-api-key': BYOK_KEY },
  });
  assert.equal(status.status, 404);
  assert.equal(seen.length, 0);
});

test('byok yields while the pool is below its usable-account floor', async (t) => {
  const { seen, port } = await withProxy(t, {
    overrides: byokEnabled({ minUsableAccounts: 99 }),
  });
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: JSON.stringify({ model: 'm', messages: [] }),
  });
  assert.equal(res.status, 429);
  assert.ok(Number(res.headers.get('retry-after')) >= 1);
  assert.equal(seen.length, 0, 'a paused byok request must not spend upstream quota');
});

test('the byok surface is local-only', async (t) => {
  const seen = [];
  const upstream = recordingUpstream(seen, null);
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, byokEnabled());
  t.after(() => new Promise(r => upstream.close(r)));

  const res = await dispatchWithRemoteAddress(proxy, {
    url: '/byok/v1/messages',
    headers: { 'x-api-key': BYOK_KEY },
    remoteAddress: '203.0.113.5',
  });

  assert.equal(res.statusCode, 403);
  assert.match(String(res.body), /local-only/);
  assert.equal(seen.length, 0);
});

test('a remote request on the normal path still needs the proxy key', async (t) => {
  const seen = [];
  const upstream = recordingUpstream(seen, null);
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, byokEnabled());
  t.after(() => new Promise(r => upstream.close(r)));

  const res = await dispatchWithRemoteAddress(proxy, {
    url: '/v1/messages',
    headers: { 'x-api-key': BYOK_KEY },
    remoteAddress: '203.0.113.5',
  });

  assert.equal(res.statusCode, 401, 'the byok key must not authenticate the normal path');
  assert.equal(seen.length, 0);
});

test('the byok surface refuses the oauth relay and dot-segment paths', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });

  const oauth = await fetch(`http://127.0.0.1:${port}/byok/v1/oauth/token`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: JSON.stringify({ grant_type: 'refresh_token' }),
  });
  assert.equal(oauth.status, 404, 'the oauth relay would skip the header scrub');

  // fetch() resolves dot-segments client-side, so the literal path has to be
  // put on the wire by hand — which is exactly what a hostile client would do.
  const traversal = await rawRequest(port, '/byok/../teamclaude/rotate', {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: '{}',
  });
  assert.equal(traversal.status, 404);

  const encoded = await rawRequest(port, '/byok/%2e%2e/teamclaude/rotate', {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: '{}',
  });
  assert.equal(encoded.status, 404);

  const queryDodge = await rawRequest(port, '/byok/v1/oauth/token?x=1', {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: '{}',
  });
  assert.equal(queryDodge.status, 404, 'a query string must not dodge the path checks');

  assert.equal(seen.length, 0, 'none of these may reach upstream');
});

// The surface is an allow-list: only a plain API path under /v1/ that goes to
// the upstream forward. Every local surface — the phone surface /teamproxy/*
// (account actions, identity), the client-credential relays (which skip the
// header scrub and would carry the BYOK key upstream), cursor's OpenAI surface
// and lane — answers 404 with the BYOK key, and nothing reaches the upstream.
test('the byok surface is an allow-list of plain /v1/ api paths', async (t) => {
  const seen = [];
  const upstream = recordingUpstream(seen, null);
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const actions = [];
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    ...byokEnabled(),
  }, { onAccountAction: async (...args) => { actions.push(args); return { ok: true }; } });
  const port = await listen(proxy);
  t.after(() => new Promise(r => proxy.close(r)));
  t.after(() => new Promise(r => upstream.close(r)));

  const headers = {
    'content-type': 'application/json',
    authorization: `Bearer ${BYOK_KEY}`,
    origin: 'https://attacker.example',
  };
  const refused = [
    ['GET', '/byok/teamproxy/status'],
    ['GET', '/byok/teamproxy/hud'],
    ['POST', '/byok/teamproxy/accounts/1/disable'],
    ['POST', '/byok/teamproxy/reload'],
    ['GET', '/byok/teamclaude/status'],
    ['POST', '/byok/teamclaude/reload'],
    ['GET', '/byok/api/oauth/validate'],
    ['POST', '/byok/api/oauth/file_upload'],
    ['GET', '/byok/api/oauth/files/f1/content'],
    ['GET', '/byok/v1/code/sessions'],
    ['POST', '/byok/v1/oauth/token'],
    ['GET', '/byok/'],
    ['GET', '/byok/api/hello'],
    ['GET', '/byok/v1'],
  ];
  for (const [method, path] of refused) {
    const res = await rawRequest(port, path, { method, headers, body: method === 'POST' ? '{}' : null });
    assert.equal(res.status, 404, `${method} ${path} -> ${res.status} ${res.body.slice(0, 80)}`);
  }
  assert.equal(seen.length, 0, 'none of these may reach the upstream');
  assert.equal(actions.length, 0, 'no account action ran');
  assert.ok(am.accounts.every(a => a.enabled !== false));

  // The plain API paths still go through, scrubbed.
  const ok = await rawRequest(port, '/byok/v1/messages', {
    method: 'POST', headers, body: JSON.stringify({ model: 'm', messages: [] }),
  });
  assert.equal(ok.status, 200);
  const models = await rawRequest(port, '/byok/v1/models', { headers });
  assert.equal(models.status, 200);
  assert.equal(seen.length, 2);
  for (const call of seen) {
    assert.match(call.headers.authorization, /^Bearer tok-\d$/, 'a pool token, never the byok key');
    assert.equal(call.headers.origin, undefined);
  }
});

test('in cursor mode the byok key reaches neither the openai surface nor the lane', async (t) => {
  let spawns = 0;
  const port = await new Promise(resolve => {
    const s = http.createServer();
    s.listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)); });
  });
  const am = new AccountManager([{
    name: 'cursor-1', provider: 'cursor', type: 'oauth', accountUuid: 'uid-cursor-1',
    accessToken: 'tok-c', refreshToken: 'tok-c', expiresAt: Date.now() + 3600_000,
  }], 0.98, 0, 8);
  const proxy = createProxyServer(am, {
    provider: 'cursor',
    proxy: { port },
    cursorUpstream: 'http://127.0.0.1:9',
    upstream: 'http://127.0.0.1:9',
    cursorUsageRefresh: false,
    activeWarmup: false,
    cursorOpenAI: { dir: '/nonexistent-teamcursor-openai' },
    ...byokEnabled(),
  }, {
    cursorOpenAISpawn: () => { spawns += 1; throw new Error('spawn must not run'); },
    cursorOpenAIEnv: { HOME: '/nonexistent', TEAMCURSOR_CURSOR_BIN: '/nope/cursor-agent' },
  });
  await new Promise(resolve => proxy.listen(port, '127.0.0.1', resolve));
  t.after(() => new Promise(r => { proxy.closeAllConnections?.(); proxy.close(r); }));

  const headers = { 'content-type': 'application/json', 'x-api-key': BYOK_KEY };
  const chat = JSON.stringify({ messages: [{ role: 'user', content: 'hi' }] });
  for (const [method, path] of [
    ['POST', '/byok/v1/chat/completions'],
    ['GET', '/byok/v1/models'],
    ['POST', '/byok/openai/v1/chat/completions'],
    ['GET', '/byok/openai/v1/models'],
    ['POST', '/byok/teamcursor-lane/auth/exchange_user_api_key'],
  ]) {
    const res = await rawRequest(port, path, { method, headers, body: method === 'POST' ? chat : null });
    assert.equal(res.status, 404, `${method} ${path} -> ${res.status} ${res.body.slice(0, 80)}`);
  }
  assert.equal(spawns, 0, 'no cursor-agent run was started');
});

test('the byok key is compared in constant time (a longer or shorter key is a mismatch)', async (t) => {
  const { seen, port } = await withProxy(t, { overrides: byokEnabled() });
  for (const key of [`${BYOK_KEY}x`, BYOK_KEY.slice(0, -1), '']) {
    const res = await rawRequest(port, '/byok/v1/messages', {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-api-key': key },
      body: '{"model":"m","messages":[]}',
    });
    assert.equal(res.status, 401);
  }
  assert.equal(seen.length, 0);
});

// --- isolation from the claude code lane -----------------------------------

test('a byok response never becomes the fleet warm-up probe template', async (t) => {
  const { seen, port } = await withProxy(t, {
    accounts: 3,
    overrides: { ...byokEnabled(), activeWarmup: true },
  });

  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: JSON.stringify({ model: 'claude-sonnet-5', messages: [] }),
  });
  assert.equal(res.status, 200);

  await new Promise(r => setTimeout(r, 200));
  assert.equal(seen.length, 1, 'committing a byok shape would fan probes out to the other accounts');
});

test('a byok 429 does not open the process-global cooldown', async (t) => {
  const { port } = await withProxy(t, {
    accounts: 1,
    overrides: { ...byokEnabled(), continuityMode: true },
    respond: (res) => {
      res.writeHead(429, { 'retry-after': '60', 'content-type': 'application/json' });
      res.end(JSON.stringify({ type: 'error', error: { type: 'rate_limit_error' } }));
    },
  });

  const startedAt = Date.now();
  const res = await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: JSON.stringify({ model: 'claude-sonnet-5', messages: [] }),
  });
  const elapsed = Date.now() - startedAt;

  assert.equal(res.status, 429);
  assert.ok(elapsed < 800, `byok must fall straight through, took ${elapsed}ms`);
});

test('status reports byok counters only while the surface is enabled', async (t) => {
  const { port } = await withProxy(t, { overrides: byokEnabled() });

  const off = await withProxy(t, {});
  const offStatus = await (await fetch(`http://127.0.0.1:${off.port}/teamclaude/status`)).json();
  assert.equal(offStatus.byok, null);

  await fetch(`http://127.0.0.1:${port}/byok/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': BYOK_KEY },
    body: JSON.stringify({ model: 'm', messages: [] }),
  });
  const onStatus = await (await fetch(`http://127.0.0.1:${port}/teamclaude/status`)).json();
  assert.equal(onStatus.byok.prefix, '/byok');
  assert.equal(onStatus.byok.admitted, 1);
  assert.equal(onStatus.byok.injected, 1);
  assert.equal(onStatus.byok.inflight, 0, 'the in-flight counter must return to zero');
});
