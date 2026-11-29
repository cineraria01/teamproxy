// An account whose Fable/Mythos allowance is used up, with usage credits off,
// answers `429` + `error.details.error_code: "credits_required"` (Claude Code
// 2.1.330 turns exactly this into the "<model> now uses usage credits … Usage
// credits are turned off" dialog). 2026-11-23: lt-4 stopped a Mythos session
// this way while lt-1/lt-5 still had Mythos room. The proxy marks the account
// for that model and replays on another; with none left the 429 goes through.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';

const MYTHOS = 'claude-mythos-5-2';

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

function close(server) {
  if (!server?.listening) return Promise.resolve();
  return new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections();
  });
}

function creditsBody(message = 'Mythos 5.2 requires usage credits.') {
  return {
    type: 'error',
    error: {
      type: 'rate_limit_error',
      message,
      details: { error_code: 'credits_required', disabled_reason: 'org_level_disabled' },
    },
  };
}

function creditsRequired(res, { resetAt = null, message } = {}) {
  const headers = {
    'content-type': 'application/json',
    'anthropic-ratelimit-unified-overage-status': 'rejected',
    'anthropic-ratelimit-unified-overage-disabled-reason': 'org_level_disabled',
  };
  if (resetAt != null) headers['anthropic-ratelimit-unified-7d_oi-reset'] = String(resetAt);
  res.writeHead(429, headers);
  res.end(JSON.stringify(creditsBody(message)));
}

function ok(res) {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ type: 'message', content: [] }));
}

async function withProxy(handler, fn) {
  const seen = [];
  // A request whose body is not JSON (once under three parallel `npm test` runs: an empty one) used to throw here,
  // inside the upstream, and the failure said only "Unexpected end of JSON input". It is recorded instead and the
  // test fails below naming it, so the next occurrence shows which request it was.
  const unreadable = [];
  const upstream = http.createServer((req, res) => {
    const account = req.headers['x-api-key'] === 'key-a' ? 'a' : 'b';
    seen.push(account);
    const chunks = [];
    req.on('data', c => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks);
      let model;
      try {
        model = JSON.parse(raw.toString()).model;
      } catch {
        unreadable.push({ account, method: req.method, url: req.url, bytes: raw.length, contentLength: req.headers['content-length'] ?? null });
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end('{"type":"error","error":{"type":"invalid_request_error","message":"fixture: unreadable body"}}');
        return;
      }
      handler(account, model, res);
    });
  });
  const am = new AccountManager(['a', 'b'].map((name, priority) => ({
    name, type: 'apikey', apiKey: `key-${name}`, priority,
  })), 0.98);
  let proxy;
  try {
    const upstreamPort = await listen(upstream);
    proxy = createProxyServer(am, {
      upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false,
      sessionAffinity: false,
    });
    const port = await listen(proxy);
    const post = (model = MYTHOS) => fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'anthropic-version': '2023-06-01' },
      body: JSON.stringify({ model, max_tokens: 1, messages: [{ role: 'user', content: 'x' }] }),
    });
    await fn({ post, seen, am });
    assert.deepEqual(unreadable, [], 'every request the proxy sent upstream carried the JSON body');
  } finally {
    await Promise.all([close(proxy), close(upstream)]);
  }
}

test('credits_required 429 on A replays on B, marks A until the window reset, next request skips A', async () => {
  const resetAt = Math.floor(Date.now() / 1000) + 2 * 24 * 3600;
  await withProxy((account, model, res) => {
    if (account === 'a' && model.startsWith(MYTHOS)) return creditsRequired(res, { resetAt });
    ok(res);
  }, async ({ post, seen, am }) => {
    const first = await post(`${MYTHOS}[1m]`);
    assert.equal(first.status, 200);
    await first.text();
    assert.deepEqual(seen, ['a', 'b']);
    assert.equal(am._isModelUnsupported(am.accounts[0], `${MYTHOS}[1m]`), true);
    assert.equal(am._isModelUnsupported(am.accounts[1], `${MYTHOS}[1m]`), false);
    // Marked until the 7d_oi reset the 429 named, not the 6 h default.
    const until = am.accounts[0].unsupportedModels.get(`${MYTHOS}[1m]`);
    assert.ok(Math.abs(until - resetAt * 1000) < 5000, `until ${until} vs reset ${resetAt * 1000}`);

    const second = await post(`${MYTHOS}[1m]`);
    assert.equal(second.status, 200);
    await second.text();
    assert.deepEqual(seen, ['a', 'b', 'b']);

    // Other models still use A.
    const other = await post('claude-opus-5-5');
    assert.equal(other.status, 200);
    await other.text();
    assert.deepEqual(seen, ['a', 'b', 'b', 'a']);
  });
});

test('without a reset header the mark lasts 6 hours', async () => {
  await withProxy((account, _model, res) => (account === 'a' ? creditsRequired(res) : ok(res)),
    async ({ post, am }) => {
      const res = await post();
      assert.equal(res.status, 200);
      await res.text();
      const until = am.accounts[0].unsupportedModels.get(MYTHOS);
      assert.ok(Math.abs(until - (Date.now() + 6 * 3600 * 1000)) < 5000);
    });
});

test('every account answering credits_required returns the original 429, and asks upstream again next time', async () => {
  await withProxy((_account, _model, res) => creditsRequired(res), async ({ post, seen, am }) => {
    const res = await post();
    assert.equal(res.status, 429);
    assert.deepEqual(await res.json(), creditsBody());
    assert.equal(res.headers.get('anthropic-ratelimit-unified-overage-status'), 'rejected');
    assert.deepEqual(seen, ['a', 'b']);
    assert.equal(am.accounts.every(a => am._isModelUnsupported(a, MYTHOS)), true);

    // Credits may have been turned on since: the next request asks upstream
    // again (never a synthesized 404) and still gets the original 429.
    const again = await post();
    assert.equal(again.status, 429);
    assert.deepEqual(await again.json(), creditsBody());
    assert.deepEqual(seen, ['a', 'b', 'a', 'b']);
  });
});

test('a 404-marked account and a credits-marked account: the client gets the credits 429', async () => {
  await withProxy((account, _model, res) => {
    if (account === 'a') {
      res.writeHead(404, { 'content-type': 'application/json' });
      return res.end(JSON.stringify({ type: 'error', error: { type: 'not_found_error', message: `model: ${MYTHOS}` } }));
    }
    creditsRequired(res);
  }, async ({ post, seen }) => {
    const res = await post();
    assert.equal(res.status, 429);
    assert.equal((await res.json()).error.details.error_code, 'credits_required');
    assert.deepEqual(seen, ['a', 'b']);

    const again = await post();
    assert.equal(again.status, 429);
    assert.equal((await again.json()).error.details.error_code, 'credits_required');
    assert.deepEqual(seen, ['a', 'b', 'b']);
  });
});

test('other refusals are not marked as credits_required', async () => {
  // 400 and 403 carrying the same code are not this contract: no mark, no replay.
  for (const status of [400, 403]) {
    await withProxy((_account, _model, res) => {
      res.writeHead(status, { 'content-type': 'application/json' });
      res.end(JSON.stringify(creditsBody()));
    }, async ({ post, seen, am }) => {
      const res = await post();
      assert.equal(res.status, status);
      await res.text();
      assert.deepEqual(seen, ['a']);
      assert.equal(am._isModelUnsupported(am.accounts[0], MYTHOS), false);
    });
  }
  // A long-context credits refusal is about the request size, not the account.
  await withProxy((_account, _model, res) => creditsRequired(res, {
    message: 'Usage credits are required for long context requests.',
  }), async ({ post, am }) => {
    const res = await post();
    assert.equal(res.status, 429);
    await res.text();
    assert.equal(am.accounts.some(a => am._isModelUnsupported(a, MYTHOS)), false);
  });
  // A plain rate-limit 429 is not a credits refusal.
  await withProxy((_account, _model, res) => {
    res.writeHead(429, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'error', error: { type: 'rate_limit_error', message: 'Too many requests' } }));
  }, async ({ post, am }) => {
    const res = await post();
    assert.equal(res.status, 429);
    await res.text();
    assert.equal(am.accounts.some(a => am._isModelUnsupported(a, MYTHOS)), false);
  });
  // credits_required for a model outside the Fable/Mythos window is not this case.
  await withProxy((_account, _model, res) => creditsRequired(res), async ({ post, am }) => {
    const res = await post('claude-opus-5-5');
    assert.equal(res.status, 429);
    await res.text();
    assert.equal(am.accounts.some(a => am._isModelUnsupported(a, 'claude-opus-5-5')), false);
  });
});
