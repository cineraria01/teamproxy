import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { networkInterfaces } from 'node:os';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';
import { codexResetCreditEligibility } from '../src/codex-reset-credits.js';
import { waitUntil } from './helpers/wait.js';
import { listen } from './helpers/ports.js';

// Cross-model (Codex) adversarial review, 2026-09-05: the reset-credit ledger
// must survive a crash between the consume POST and the next periodic quota
// snapshot; the consistency fences must hold for BOTH the 5h and the 7d
// meter; the operator route and the automatic dead end must share one
// redemption; the loopback fence must ignore forwarded-for style headers.

const HOUR = 60 * 60 * 1000;

function closeServer(server) {
  if (!server?.listening) return Promise.resolve();
  return new Promise((resolve, reject) => {
    server.close(error => error ? reject(error) : resolve());
    server.closeAllConnections?.();
  });
}

async function readBody(req) {
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  return Buffer.concat(chunks).toString('utf8');
}

const waitFor = predicate => waitUntil(predicate);

function externalIPv4() {
  return Object.values(networkInterfaces())
    .flat()
    .find(address => address && (address.family === 'IPv4' || address.family === 4) && !address.internal)?.address;
}

function makeCodexAccounts(n, extra = {}) {
  return Array.from({ length: n }, (_, i) => ({
    name: `codex-${i}`,
    provider: 'codex',
    type: 'oauth',
    accessToken: `tok-${i}`,
    refreshToken: `r-${i}`,
    accountId: `ws-${i}`,
    expiresAt: Date.now() + HOUR,
    planType: 'pro',
    ...extra,
  }));
}

function exhaustBoth(am, resetAt, credits = []) {
  am.accounts.forEach((a, i) => {
    a.quota.unified7d = 1;
    a.quota.unified7dReset = resetAt;
    a.quota.unified5h = 1;
    a.quota.unified5hReset = Date.now() + 2 * HOUR;
    a.quota.codexResetCredits = credits[i] ?? null;
  });
}

// Exhaustion 429 carrying BOTH meters at 100% (the 5h window is the
// secondary one in the live header set).
function exhaustion429Both(res) {
  res.writeHead(429, {
    'content-type': 'application/json',
    'retry-after': '60',
    'x-codex-primary-used-percent': '100',
    'x-codex-primary-window-minutes': '10080',
    'x-codex-primary-reset-at': String(Math.floor(Date.now() / 1000) + 60 * 3600),
    'x-codex-secondary-used-percent': '100',
    'x-codex-secondary-window-minutes': '300',
    'x-codex-secondary-reset-at': String(Math.floor(Date.now() / 1000) + 2 * 3600),
  });
  res.end(JSON.stringify({ error: { type: 'usage_limit_reached', message: 'The usage limit has been reached', plan_type: 'pro', resets_at: Math.floor(Date.now() / 1000) + 60 * 3600 } }));
}

function ok200Both(res, used = '100') {
  res.writeHead(200, {
    'content-type': 'application/json',
    'x-codex-primary-used-percent': used,
    'x-codex-primary-window-minutes': '10080',
    'x-codex-primary-reset-at': String(Math.floor(Date.now() / 1000) + 60 * 3600),
    'x-codex-secondary-used-percent': used,
    'x-codex-secondary-window-minutes': '300',
    'x-codex-secondary-reset-at': String(Math.floor(Date.now() / 1000) + 2 * 3600),
  });
  res.end(JSON.stringify({ id: 'response-id', usage: { input_tokens: 1, output_tokens: 1 } }));
}

function usagePayloadBoth(used, credits) {
  const now = Math.floor(Date.now() / 1000);
  return {
    plan_type: 'pro',
    rate_limit: {
      allowed: true,
      limit_reached: false,
      primary_window: { used_percent: used, limit_window_seconds: 604800, reset_after_seconds: 60 * 3600, reset_at: now + 60 * 3600 },
      secondary_window: { used_percent: used, limit_window_seconds: 18000, reset_after_seconds: 2 * 3600, reset_at: now + 2 * 3600 },
    },
    rate_limit_reset_credits: { available_count: credits, applicable_available_count: 0 },
  };
}

function mockUpstream(script = {}) {
  const calls = { responses: [], consume: [], usage: [] };
  const server = http.createServer(async (req, res) => {
    const path = req.url.split('?', 1)[0];
    const token = req.headers.authorization;
    const body = await readBody(req);
    if (path === '/wham/rate-limit-reset-credits/consume') {
      let parsed = null;
      try { parsed = JSON.parse(body); } catch { /* keep null */ }
      calls.consume.push({ token, body: parsed });
      const answer = script.consume ? await script.consume(calls.consume.length, token) : { status: 200, body: { code: 'reset', windows_reset: 2 } };
      if (answer === 'hang') return;
      res.writeHead(answer.status, { 'content-type': 'application/json' });
      res.end(JSON.stringify(answer.body));
      return;
    }
    if (path === '/wham/usage') {
      calls.usage.push({ token });
      const answer = script.usage ? script.usage(calls.usage.length, token) : { used: 100, credits: 3 };
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(usagePayloadBoth(answer.used, answer.credits)));
      return;
    }
    calls.responses.push({ token, path });
    const answer = script.responses ? script.responses(calls.responses.length, token, res) : { status: 200 };
    if (answer === 'handled') return;
    if (answer.status === 429) exhaustion429Both(res);
    else ok200Both(res, answer.used ?? '1');
  });
  return { server, calls };
}

function startProxy(am, upstreamPort, overrides = {}, hooks = {}) {
  return createProxyServer(am, {
    provider: 'codex',
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    codexUsageRefresh: false,
    continuityMode: true,
    continuityJitterMs: 0,
    codexResetCredits: true,
    ...overrides,
  }, hooks);
}

async function postResponses(proxyPort, path = '/codex/responses') {
  const started = performance.now();
  // Two clocks: elapsedMs (monotonic) for "answered without sleeping", wallElapsedMs for a lower bound on a wait the
  // proxy measures on the wall clock (a retry-after throttle) — a wall-clock step ends it early in real time.
  const wallStarted = Date.now();
  const response = await fetch(`http://127.0.0.1:${proxyPort}${path}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'gpt-5.6', input: [] }),
  });
  const text = await response.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* keep raw */ }
  return {
    status: response.status, headers: response.headers, text, json,
    elapsedMs: performance.now() - started, wallElapsedMs: Date.now() - wallStarted,
  };
}

async function withProxy(am, script, overrides, run, hooks = {}) {
  const { server: upstream, calls } = mockUpstream(script);
  const upstreamPort = await listen(upstream);
  const proxy = startProxy(am, upstreamPort, overrides, hooks);
  const proxyPort = await listen(proxy);
  try {
    await run({ proxyPort, calls, upstreamPort });
  } finally {
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  }
}

test('ledger durability: the host is asked to persist the snapshot before the consume POST (pending) and after the outcome', async () => {
  const am = new AccountManager(makeCodexAccounts(1));
  exhaustBoth(am, Date.now() + 60 * HOUR, [3]);
  const ledger = [];
  let releaseConsume = null;
  const consumeHeld = new Promise(resolve => { releaseConsume = resolve; });
  await withProxy(am, {
    consume: async () => { await consumeHeld; return { status: 200, body: { code: 'reset', windows_reset: 2 } }; },
  }, {}, async ({ proxyPort, calls }) => {
    const pending = postResponses(proxyPort);
    await waitFor(() => calls.consume.length === 1);
    // While the POST is in flight the ledger already shows a durable intent.
    assert.deepEqual(ledger, ['pending']);
    assert.equal(am.accounts[0].quota.codexResetCreditLastOutcome, 'pending');
    assert.ok(Date.now() - am.accounts[0].quota.codexResetCreditLastAt < 2000, 'cooldown stamped before the POST');
    releaseConsume();
    const r = await pending;
    assert.equal(r.status, 200, r.text);
    assert.deepEqual(ledger, ['pending', 'reset'], 'outcome persisted right after it landed');
  }, {
    onResetCreditLedger: account => ledger.push(account.quota.codexResetCreditLastOutcome),
  });
});

test('ledger durability: a restored "pending" stamp keeps the account inside its cooldown after a restart', () => {
  const before = new AccountManager(makeCodexAccounts(1));
  exhaustBoth(before, Date.now() + 60 * HOUR, [3]);
  before.accounts[0].quota.codexResetCreditLastAt = Date.now() - 5_000;
  before.accounts[0].quota.codexResetCreditLastOutcome = 'pending';
  const snapshot = JSON.parse(JSON.stringify(before.exportQuotaState()));
  const after = new AccountManager(makeCodexAccounts(1));
  after.importQuotaState(snapshot);
  const verdict = codexResetCreditEligibility(after.accounts[0], {
    cooldownMs: 30 * 60 * 1000,
    isExhausted: a => after.isExhausted(a),
  });
  assert.deepEqual(verdict, { eligible: false, reason: 'pending' }, 'fail-closed until a poll re-reads the count, whatever the cooldown');
});

test('fences hold for BOTH meters: a stale pre-reset 429 and a lagging accepted response carry 5h AND 7d at 100%', async () => {
  const am = new AccountManager(makeCodexAccounts(1, { maxConcurrent: 3 }));
  am.accounts[0].quota.unified7d = 0.5;
  am.accounts[0].quota.unified7dReset = Date.now() + 60 * HOUR;
  am.accounts[0].quota.unified5h = 0.5;
  am.accounts[0].quota.unified5hReset = Date.now() + 2 * HOUR;
  am.accounts[0].quota.codexResetCredits = 3;
  const held = new Map();
  let releaseSecond = null;
  const bothArrived = new Promise(resolve => { releaseSecond = resolve; });
  await withProxy(am, {
    responses: (n, _token, res) => {
      if (n === 1 || n === 2) {
        held.set(n, res);
        if (held.size === 2) {
          exhaustion429Both(held.get(1)); // R1 rejected → reset → R1 retries as #3
          releaseSecond();
        }
        return 'handled';
      }
      if (n === 3) {
        ok200Both(res, '100'); // accepted, but its headers still show the pre-reset 100%
        setTimeout(() => exhaustion429Both(held.get(2)), 20); // R2's stale 429 lands after the reset
        return 'handled';
      }
      return { status: 200 };
    },
  }, {}, async ({ proxyPort, calls }) => {
    const r1 = postResponses(proxyPort);
    const r2 = postResponses(proxyPort);
    await bothArrived;
    const [a, b] = await Promise.all([r1, r2]);
    assert.equal(a.status, 200, a.text);
    assert.equal(b.status, 200, b.text);
    assert.equal(calls.consume.length, 1);
    assert.equal(am.accounts[0].quota.unified7d, 0, '7d meter untouched by the stale 429 and the lagging 200');
    assert.equal(am.accounts[0].quota.unified5h, 0, '5h meter untouched too');
    assert.equal(am.accounts[0].status, 'active');
    assert.equal(calls.responses.length, 4);
  });
});

test('grace holds for BOTH meters on the authoritative poll, then both re-apply after the grace', async () => {
  const am = new AccountManager(makeCodexAccounts(1));
  await withProxy(am, { usage: () => ({ used: 100, credits: 3 }) },
    { codexUsageRefresh: true, warmupIntervalMs: 0 }, async ({ proxyPort, calls }) => {
      await waitFor(() => am.accounts[0].quota.codexUsageAt != null);
      assert.equal(am.accounts[0].quota.unified5h, 1);
      assert.equal(am.accounts[0].quota.unified7d, 1);
      const r = await postResponses(proxyPort);
      assert.equal(r.status, 200, r.text);
      const polls = calls.usage.length;
      await waitFor(() => calls.usage.length > polls);
      await new Promise(resolve => setTimeout(resolve, 30));
      assert.equal(am.accounts[0].quota.unified7d, 0, '7d held inside the grace');
      assert.equal(am.accounts[0].quota.unified5h, 0, '5h held inside the grace');
      // Past the grace the authoritative meter wins again for both windows.
      am.accounts[0].quota.codexResetCreditResetAt = Date.now() - 200_000;
      am.updateCodexUsage(am.accounts[0], usagePayloadBoth(100, 2));
      assert.equal(am.accounts[0].quota.unified7d, 1);
      assert.equal(am.accounts[0].quota.unified5h, 1);
    });
});

test('the operator route and an automatic dead end share ONE redemption (single-flight across paths)', async () => {
  const am = new AccountManager(makeCodexAccounts(1));
  exhaustBoth(am, Date.now() + 60 * HOUR, [3]);
  let releaseConsume = null;
  const consumeHeld = new Promise(resolve => { releaseConsume = resolve; });
  await withProxy(am, {
    consume: async () => { await consumeHeld; return { status: 200, body: { code: 'reset', windows_reset: 2 } }; },
  }, {}, async ({ proxyPort, calls }) => {
    const auto = postResponses(proxyPort); // automatic dead end → consume in flight
    await waitFor(() => calls.consume.length === 1);
    const operator = fetch(`http://127.0.0.1:${proxyPort}/teamclaude/codex/reset-credit?account=codex-0`, {
      method: 'POST', headers: { 'x-api-key': 'k' },
    });
    await new Promise(resolve => setTimeout(resolve, 50));
    assert.equal(calls.consume.length, 1, 'the operator call joined the in-flight redemption');
    releaseConsume();
    const [r, op] = await Promise.all([auto, operator]);
    assert.equal(r.status, 200, r.text);
    assert.equal(op.status, 200);
    const body = await op.json();
    assert.equal(body.reset, true);
    assert.equal(calls.consume.length, 1, 'exactly one credit for both callers');
    assert.equal(am.accounts[0].quota.codexResetCredits, 2);
  });
});

test('operator route: forwarded-for style headers cannot impersonate loopback', async t => {
  const host = externalIPv4();
  if (!host) {
    t.skip('no non-loopback IPv4 interface is available');
    return;
  }
  const { server: upstream, calls } = mockUpstream();
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeCodexAccounts(1));
  am.accounts[0].quota.codexResetCredits = 3;
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy, '0.0.0.0');
  try {
    const spoofed = await fetch(`http://${host}:${proxyPort}/teamclaude/codex/reset-credit?account=codex-0`, {
      method: 'POST',
      headers: {
        'x-api-key': 'k',
        'x-forwarded-for': '127.0.0.1',
        'x-real-ip': '127.0.0.1',
        forwarded: 'for=127.0.0.1',
      },
    });
    assert.equal(spoofed.status, 403);
    assert.equal((await spoofed.json()).error.type, 'permission_error');
    assert.equal(calls.consume.length, 0);
  } finally {
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  }
});

test('the retry backstop yields once to an unspent redemption pass instead of the legacy "All accounts throttled" body', async () => {
  // One account (maxRetries 1). R1 and R2 are in flight on it; R1's 429 resets
  // the account (R1's pass), R2's stale 429 is retried (retryCount 1 == cap),
  // and that retry meets a genuine post-reset 429. Before the fix the cap
  // answered R2 with the legacy body without ever reaching the acquisition
  // dead end; now R2 gets there and ends in the Codex-native fail-fast body.
  const am = new AccountManager(makeCodexAccounts(1, { maxConcurrent: 3 }));
  am.accounts[0].quota.unified7d = 0.5;
  am.accounts[0].quota.unified7dReset = Date.now() + 60 * HOUR;
  am.accounts[0].quota.unified5h = 0.5;
  am.accounts[0].quota.unified5hReset = Date.now() + 2 * HOUR;
  am.accounts[0].quota.codexResetCredits = 3;
  const held = new Map();
  let releaseSecond = null;
  const bothArrived = new Promise(resolve => { releaseSecond = resolve; });
  await withProxy(am, {
    responses: (n, _token, res) => {
      if (n === 1 || n === 2) {
        held.set(n, res);
        if (held.size === 2) { exhaustion429Both(held.get(1)); releaseSecond(); }
        return 'handled';
      }
      if (n === 3) {
        ok200Both(res, '1'); // R1 served after the reset
        setTimeout(() => exhaustion429Both(held.get(2)), 20); // R2's stale 429 lands after the reset
        return 'handled';
      }
      return { status: 429 }; // R2's post-reset retry is genuinely rejected
    },
  }, { continuityMaxWaitMs: 500, continuityMaxSleepMs: 10 }, async ({ proxyPort, calls }) => {
    const r1 = postResponses(proxyPort);
    const r2 = postResponses(proxyPort);
    await bothArrived;
    const [a, b] = await Promise.all([r1, r2]);
    assert.equal(a.status, 200, a.text);
    assert.equal(b.status, 429, b.text);
    assert.equal(b.json?.error?.type, 'usage_limit_reached', b.text);
    assert.doesNotMatch(b.text, /All accounts throttled/, 'legacy backstop body must not pre-empt the dead end');
    assert.equal(calls.consume.length, 1, 'still one credit for the episode');
    assert.equal(calls.responses.length, 4);
  });
});

test('an operator redemption on an account this request cannot use does not capture the automatic pass', async () => {
  // codex-0 is quarantined for the model (operator resets it anyway, slowly);
  // codex-1 is exhausted with credits. The automatic dead end must redeem on
  // codex-1 instead of joining codex-0's in-flight redemption.
  const am = new AccountManager(makeCodexAccounts(2));
  am.accounts[0].quota.unified7d = 1;
  am.accounts[0].quota.unified7dReset = Date.now() + 60 * HOUR;
  am.accounts[0].quota.unified5h = 0.1;
  am.accounts[0].quota.unified5hReset = Date.now() + 2 * HOUR;
  am.accounts[0].quota.codexResetCredits = 3;
  am.markModelUnsupported(am.accounts[0], 'gpt-5.6');
  am.accounts[1].quota.unified7d = 1;
  am.accounts[1].quota.unified7dReset = Date.now() + 60 * HOUR;
  am.accounts[1].quota.unified5h = 0.1;
  am.accounts[1].quota.unified5hReset = Date.now() + 2 * HOUR;
  am.accounts[1].quota.codexResetCredits = 2;
  let releaseOperator = null;
  const operatorHeld = new Promise(resolve => { releaseOperator = resolve; });
  await withProxy(am, {
    consume: async (_n, token) => {
      if (token === 'Bearer tok-0') await operatorHeld;
      return { status: 200, body: { code: 'reset', windows_reset: 2 } };
    },
  }, {}, async ({ proxyPort, calls }) => {
    const operator = fetch(`http://127.0.0.1:${proxyPort}/teamclaude/codex/reset-credit?account=codex-0`, {
      method: 'POST', headers: { 'x-api-key': 'k' },
    });
    await waitFor(() => calls.consume.length === 1);
    const r = await postResponses(proxyPort); // automatic dead end while codex-0's redemption is in flight
    assert.equal(r.status, 200, r.text);
    assert.deepEqual(calls.consume.map(c => c.token), ['Bearer tok-0', 'Bearer tok-1'], 'the automatic pass went to the account that can serve');
    assert.deepEqual(calls.responses.map(c => c.token), ['Bearer tok-1']);
    releaseOperator();
    assert.equal((await operator).status, 200);
  });
});

test('restart with cooldown 0: a restored "pending" stamp blocks redemption until the poll re-reads the count', async () => {
  const before = new AccountManager(makeCodexAccounts(1));
  exhaustBoth(before, Date.now() + 60 * HOUR, [3]);
  before.accounts[0].quota.codexResetCreditLastAt = Date.now() - 5_000;
  before.accounts[0].quota.codexResetCreditLastOutcome = 'pending';
  before.accounts[0].quota.codexResetCreditsAt = Date.now() - 60_000;
  const snapshot = JSON.parse(JSON.stringify(before.exportQuotaState()));
  const restored = new AccountManager(makeCodexAccounts(1));
  restored.importQuotaState(snapshot);
  await withProxy(restored, {}, { codexResetCreditsCooldownMs: 0 }, async ({ proxyPort, calls }) => {
    const r = await postResponses(proxyPort);
    assert.equal(r.status, 429, r.text);
    assert.equal(calls.consume.length, 0, 'fail-closed: no second redemption before the count is reconciled');
  });
  // The authoritative poll re-reads the count (2 left, still 100%) → eligible again.
  const polled = new AccountManager(makeCodexAccounts(1));
  polled.importQuotaState(snapshot);
  await withProxy(polled, { usage: () => ({ used: 100, credits: 2 }) },
    { codexResetCreditsCooldownMs: 0, codexUsageRefresh: true, warmupIntervalMs: 0 }, async ({ proxyPort, calls }) => {
      await waitFor(() => polled.accounts[0].quota.codexResetCreditsAt > polled.accounts[0].quota.codexResetCreditLastAt);
      const r = await postResponses(proxyPort);
      assert.equal(r.status, 200, r.text);
      assert.equal(calls.consume.length, 1, 'a reconciled count allows the (operator-chosen cooldown 0) redemption');
    });
});

test('the backstop yield re-arms after a fresh cycle: a second legitimate yield later in the same request is honoured', async () => {
  // One account (maxRetries 1). Twice in a row: an operator reset lands while a
  // request is in flight, its 429 is judged stale and retried (retryCount hits
  // the cap), and the retry meets a genuine 429 → the cap must yield to the
  // unspent pass BOTH times (the continuity wait in between re-arms the
  // one-shot flag); the request finally gets served.
  const fast429 = res => {
    res.writeHead(429, {
      'content-type': 'application/json',
      'retry-after': '1',
      'x-codex-primary-used-percent': '100',
      'x-codex-primary-window-minutes': '10080',
      // The window itself rolls over in ~1 s, so the request WAITS (inside the
      // continuity budget) instead of failing fast — that wait is the "fresh
      // cycle" that must re-arm the one-shot yield.
      'x-codex-primary-reset-at': String(Math.floor(Date.now() / 1000) + 1),
    });
    res.end(JSON.stringify({ error: { type: 'usage_limit_reached', message: 'The usage limit has been reached', plan_type: 'pro', resets_at: Math.floor(Date.now() / 1000) + 1 } }));
  };
  const am = new AccountManager(makeCodexAccounts(1));
  am.accounts[0].quota.unified7d = 0.5;
  am.accounts[0].quota.unified7dReset = Date.now() + 60 * HOUR;
  am.accounts[0].quota.unified5h = 0.5;
  am.accounts[0].quota.unified5hReset = Date.now() + 2 * HOUR;
  am.accounts[0].quota.codexResetCredits = 5;
  const held = {};
  const arrived = {};
  const arrivedPromise = n => new Promise(resolve => { arrived[n] = resolve; });
  const p1 = arrivedPromise(1);
  const p3 = arrivedPromise(3);
  await withProxy(am, {
    responses: (n, _token, res) => {
      if (n === 1 || n === 3) { held[n] = res; arrived[n](); return 'handled'; } // held until an operator reset lands
      if (n === 2 || n === 4) { fast429(res); return 'handled'; }             // genuine post-reset 429s (cap reached)
      return { status: 200 };                                                 // #5 finally served
    },
  }, { continuityMaxWaitMs: 8000, continuityMaxSleepMs: 50 }, async ({ proxyPort, calls }) => {
    const operatorReset = async () => {
      const r = await fetch(`http://127.0.0.1:${proxyPort}/teamclaude/codex/reset-credit?account=codex-0`, { method: 'POST', headers: { 'x-api-key': 'k' } });
      assert.equal(r.status, 200, await r.text());
    };
    const request = postResponses(proxyPort);
    await p1;
    await operatorReset();      // reset lands while #1 is in flight → #1's 429 is stale → retry (retryCount 1 = cap)
    fast429(held[1]);
    await p3;                   // after yield #1, the throttle (1 s) expires, the cycle re-arms, #3 is dispatched
    await operatorReset();      // again: stale 429 → retry at the cap → genuine 429 → yield #2 must be honoured
    fast429(held[3]);
    const r = await request;
    assert.equal(r.status, 200, r.text);
    assert.doesNotMatch(r.text, /All accounts throttled/);
    assert.equal(calls.responses.length, 5, 'held, genuine, held, genuine, served');
    assert.deepEqual(calls.consume.map(c => c.token), ['Bearer tok-0', 'Bearer tok-0'], 'both redemptions were the operator\'s, none automatic');
    assert.ok(r.wallElapsedMs >= 2000 && r.elapsedMs < 7000, `two throttle waits (${r.elapsedMs}ms, wall ${r.wallElapsedMs}ms)`);
  });
});

test('sustained exhaustion storm with no resets: the backstop never spins, no credit is spent, the request fails fast', async () => {
  // Two permanently exhausted accounts whose credit count is unknown (never
  // polled) → the fleet walk never has a candidate. Every dispatch is a
  // genuine 429 with a 1 s throttle. The request must end inside the
  // continuity budget with the Codex-native body, with zero consume POSTs and
  // at most one backstop yield per cycle (observable through the log line).
  const logs = [];
  const original = console.log;
  console.log = (...args) => { logs.push(args.join(' ')); };
  try {
    const am = new AccountManager(makeCodexAccounts(2));
    for (const a of am.accounts) {
      a.quota.unified7d = 0.5; // routable at first so the storm actually dispatches
      a.quota.unified7dReset = Date.now() + 60 * HOUR;
      a.quota.unified5h = 0.5;
      a.quota.unified5hReset = Date.now() + 2 * HOUR;
      a.quota.codexResetCredits = null;
    }
    const storm429 = res => {
      res.writeHead(429, {
        'content-type': 'application/json',
        'retry-after': '1',
        'x-codex-primary-used-percent': '100',
        'x-codex-primary-window-minutes': '10080',
        'x-codex-primary-reset-at': String(Math.floor(Date.now() / 1000) + 1),
      });
      res.end(JSON.stringify({ error: { type: 'usage_limit_reached', message: 'The usage limit has been reached', plan_type: 'pro', resets_at: Math.floor(Date.now() / 1000) + 1 } }));
    };
    await withProxy(am, { responses: (_n, _token, res) => { storm429(res); return 'handled'; } },
      { continuityMaxWaitMs: 3000, continuityMaxSleepMs: 50 }, async ({ proxyPort, calls }) => {
        const r = await postResponses(proxyPort);
        assert.equal(r.status, 429, r.text);
        assert.equal(r.json?.error?.type, 'usage_limit_reached', r.text);
        assert.doesNotMatch(r.text, /All accounts throttled/);
        assert.ok(r.elapsedMs < 6000, `ended inside the budget (${r.elapsedMs}ms)`);
        assert.equal(calls.consume.length, 0, 'unknown credit count → never redeemed');
        assert.ok(calls.responses.length >= 2, 'the storm actually dispatched');
        const yields = logs.filter(l => l.includes('yielding once to the acquisition dead end')).length;
        const cycles = logs.filter(l => l.includes('No eligible capacity') && l.includes('waiting')).length;
        assert.ok(yields <= cycles + 1, `yields ${yields} bounded by cycles ${cycles}`);
      });
  } finally {
    console.log = original;
  }
});

test('structural guard: every forwardRequest recursion and every retryCount write is enumerated by a lexical audit', async () => {
  // Design (after two Codex cross-model rounds): a fresh retry cycle is
  // retryCount === 0 — re-armed once at forwardRequest entry (so any restart
  // that recurses with 0 is covered without call-site discipline) and by
  // restartRetryCycle() for in-loop restarts. Text/regex matching could be
  // evaded by a parenthesised argument, an alias, or a destructuring reset,
  // so the guard tokenizes server.js (test/helpers/retry-cycle-audit.js) and
  // walks brackets: every reference to forwardRequest must be the definition
  // or a call whose retry argument is `0` / `retryCount + 1` / the
  // account-policy bare `retryCount`; every binding or write of retryCount
  // (any assignment operator, ++/--, destructuring, for-in/of, let/const/var,
  // parameter shadowing) must be the single `retryCount = 0` inside the helper.
  const { readFile } = await import('node:fs/promises');
  const { auditRetryCycle } = await import('./helpers/retry-cycle-audit.js');
  const source = await readFile(new URL('../src/server.js', import.meta.url), 'utf8');

  const audit = auditRetryCycle(source);
  assert.deepEqual(audit.violations, [], `retry-cycle audit violations:\n${audit.violations.join('\n')}`);
  assert.ok(audit.calls.length >= 10, `expected the known recursion sites, found ${audit.calls.length}`);
  assert.ok(audit.calls.filter(c => c.retryArg === '0').length >= 8, 'fresh-cycle recursions (initial dispatch + restarts)');
  assert.equal(audit.writes.length, 1, 'exactly one retryCount write, inside the helper');

  // The flag is re-armed in exactly two places: the entry guard and the
  // helper. Counted on the token stream (comments and strings do not count).
  const { tokens, helperRange } = audit;
  const seq = (at, ...values) => values.every((v, k) => tokens[at + k] && tokens[at + k].value === v);
  const reArms = tokens.map((_, at) => at).filter(at => seq(at, 'ctx', '.', 'resetCreditBackstopYielded', '=', 'false', ';'));
  assert.equal(reArms.length, 2, `re-arm assignments: ${reArms.length}`);
  const entry = reArms.find(at => seq(at - 6, 'if', '(', 'retryCount', '===', '0', ')'));
  assert.ok(entry !== undefined, 'entry re-arm guarded by retryCount === 0');
  assert.ok(reArms.some(at => at > helperRange[0] && at < helperRange[1]), 'helper re-arms');
  const helperCalls = tokens.filter((_, at) => seq(at, 'restartRetryCycle', '(', ')', ';')).length;
  assert.ok(helperCalls >= 2, `in-loop restarts use the helper (found ${helperCalls})`);
  // No other write to the flag exists except the single disarm in the backstop.
  const flagWrites = tokens.map((_, at) => at).filter(at => seq(at, 'ctx', '.', 'resetCreditBackstopYielded', '='));
  assert.equal(flagWrites.length, 3, `flag writes: 2 re-arms + 1 disarm, found ${flagWrites.length}`);
});

test('structural guard self-test: the lexical audit catches the evasions text matching missed', async () => {
  const { readFile } = await import('node:fs/promises');
  const { auditRetryCycle, tokenizeJs } = await import('./helpers/retry-cycle-audit.js');
  const source = await readFile(new URL('../src/server.js', import.meta.url), 'utf8');
  const helperCall = 'restartRetryCycle();';
  const RECURSE = 'forwardRequest(req, res, body, accountManager, upstream, retryCount, hooks, reqId, ctx, logDir)';
  assert.ok(source.includes(helperCall));
  const replaceOnce = (needle, replacement) => {
    assert.ok(source.includes(needle), `mutant anchor missing: ${needle}`);
    return source.replace(needle, replacement);
  };
  const mutants = [
    ...['debugger', 'break', 'continue', 'break cycle', 'continue cycle'].map(statement => [
      `ASI statement preserves grouped write: ${statement}`,
      replaceOnce(helperCall, `cycle: do { if(false) ${statement}\n(retryCount) = 9; } while(false);`),
    ]),
    ...['break', 'continue'].map(statement => [
      `ASI jump does not consume next-line identifier: ${statement}`,
      replaceOnce(helperCall, `cycle: do { let divisor = 1; if(false) ${statement}\n divisor / (retryCount = 9) / 2; } while(false);`),
    ]),
    ...['break', 'continue', 'break cycle', 'continue cycle'].map(statement => [
      `ASI jump preserves write: ${statement}`,
      replaceOnce(helperCall, `cycle: do { if(false) ${statement}\n /\x60/.test(""); retryCount = 9; /\x60/.test(""); } while(false);`),
    ]),
    ...['debugger\n /`/.test("");', 'debugger\n{} /`/.test("");', 'let x = 0; x\n++ /`/.lastIndex;'].map(prefix => [
      `ASI regex preserves write: ${prefix}`,
      replaceOnce(helperCall, prefix + ' retryCount = 9; /`/.test("");'),
    ]),
    ['helper RHS arithmetic is not a zero reset', replaceOnce('retryCount = 0;', 'retryCount = 0 + 99;')],
    ['helper RHS logical expression is not a zero reset', replaceOnce('retryCount = 0;', 'retryCount = 0 || 99;')],
    ...[13, 8232, 8233].flatMap(code => [
      [`line comment terminator ${code} preserves write`, replaceOnce(helperCall, '// comment' + String.fromCharCode(code) + 'retryCount = 9;\n')],
      [`line comment terminator ${code} preserves call`, replaceOnce(helperCall, '// comment' + String.fromCharCode(code) + RECURSE.replace('upstream, retryCount', 'upstream, 9') + ';\n')],
    ]),
    ['for await regex preserves write', replaceOnce(helperCall, 'for await (const x of [1]) /`/.test(""); retryCount = 9; /`/.test("");')],
    ['for await regex preserves call', replaceOnce(helperCall, 'for await (const x of [1]) /`/.test(""); ' + RECURSE.replace('upstream, retryCount', 'upstream, 9') + '; /`/.test("");')],
    ['anonymous function heritage preserves shadow binding', replaceOnce(helperCall, `class K extends function() {} { if(retryCount) { return ${RECURSE}; } } return new K().if(99);`)],
    ['named function heritage preserves shadow binding', replaceOnce(helperCall, `class K extends function Base() {} { if(retryCount) { return ${RECURSE}; } } return new K().if(99);`)],
    ...['function Base() {}.constructor', 'function Base() {}.valueOf()'].map(heritage => [
      `function heritage suffix preserves shadow binding: ${heritage}`,
      replaceOnce(helperCall, `class K extends ${heritage} { if(retryCount) { return ${RECURSE}; } } return new K().if(99);`),
    ]),
    ['parenthesised argument + retryCount + 2 restart (regex could not enumerate it)',
      replaceOnce(helperCall, 'return forwardRequest(req, res, String(body), accountManager, upstream, retryCount + 2, hooks, reqId, ctx, logDir);')],
    ['multi-line call with a non-allowlisted constant',
      replaceOnce(helperCall, 'return forwardRequest(\n  req, res, body,\n  accountManager, upstream,\n  1,\n  hooks, reqId, ctx, logDir);')],
    ['alias of forwardRequest',
      replaceOnce(helperCall, 'const recurse = forwardRequest; return recurse(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);')],
    ['inline restart outside the helper',
      replaceOnce(helperCall, 'retryCount = 0; ctx.resetCreditBackstopYielded = false;')],
    ['destructuring reset', replaceOnce(helperCall, '({ retryCount } = { retryCount: 0 });')],
    ['array-pattern reset', replaceOnce(helperCall, '[retryCount] = [0];')],
    ['logical compound assignment', replaceOnce(helperCall, 'retryCount ??= 0;')],
    ['exponent compound assignment', replaceOnce(helperCall, 'retryCount **= 0;')],
    ['postfix update', replaceOnce(helperCall, 'retryCount++;')],
    ['prefix update', replaceOnce(helperCall, '--retryCount;')],
    ['for-of target', replaceOnce(helperCall, 'for (retryCount of [0]) break;')],
    ['const shadowing', replaceOnce(helperCall, 'const retryCount = 0; void retryCount;')],
    ['destructuring shadowing', replaceOnce(helperCall, 'const { retryCount } = ctx; void retryCount;')],
    ['arrow parameter shadowing', replaceOnce(helperCall, 'const f = (retryCount) => retryCount; void f;')],
    ['helper writes a non-zero value', replaceOnce('retryCount = 0;', 'retryCount = retryCount - retryCount;')],
    ['helper loses its write', replaceOnce('retryCount = 0;', 'void 0;')],
    ['second function named forwardRequest', source + '\nfunction forwardRequest(a, b, c, d, e, retryCount) { return retryCount; }\n'],
    // Codex round on ec8b30f — the lexical audit's own blind spots.
    ['default-value arrow parameter (was classified as a write)', replaceOnce(helperCall, 'const f = (retryCount = 0) => retryCount; void f;')],
    ['default-value function parameter', replaceOnce(helperCall, 'function g(a, retryCount = 0) { return retryCount; } void g;')],
    ['for-of object-pattern target', replaceOnce(helperCall, 'for ({ retryCount } of [{ retryCount: 4 }]) break;')],
    ['for-of array-pattern target', replaceOnce(helperCall, 'for ([retryCount] of [[4]]) break;')],
    ['nested pattern inside a for-of target', replaceOnce(helperCall, 'for ({ q: [retryCount] } of [{ q: [0] }]) break;')],
    ['direct eval', replaceOnce(helperCall, 'eval("retryCount = 7");')],
    ['object literal followed by division hides a write', replaceOnce(helperCall, 'const n = {} / (retryCount = 4) / 2; void n;')],
    ['postfix ++ followed by division hides a call', replaceOnce(helperCall, 'let x = 1; x++ / forwardRequest(req, res, body, accountManager, upstream, 9, hooks, reqId, ctx, logDir) / 2;')],
    ['catch parameter shadowing', replaceOnce(helperCall, 'try { void 0; } catch (retryCount) { void retryCount; }')],
    ['for-let initializer', replaceOnce(helperCall, 'for (let i = 0, retryCount = 0; i < 1; i++) void retryCount;')],
    ['assignment hidden inside a parameter default', replaceOnce(helperCall, 'const f = (x = (retryCount = 0)) => x; void f;')],
    ['key: target destructuring assignment', replaceOnce(helperCall, '({ n: retryCount } = { n: 0 });')],
    ['key: target declaration shadowing', replaceOnce(helperCall, 'const { n: retryCount } = ctx; void retryCount;')],
    ['method parameter shadowing', replaceOnce(helperCall, 'const o = { m(retryCount) { return retryCount; } }; void o;')],
    ['async arrow parameter shadowing', replaceOnce(helperCall, 'const f = async (a, retryCount) => retryCount; void f;')],
    ['forwardRequest.call', replaceOnce(helperCall, 'return forwardRequest.call(null, req, res, body, accountManager, upstream, 5, hooks, reqId, ctx, logDir);')],
    ['optional call', replaceOnce(helperCall, 'return forwardRequest?.(req, res, body, accountManager, upstream, 5, hooks, reqId, ctx, logDir);')],
    // Claude skeptic workflow on a0a0ea5 — lexer ambiguities and arity.
    ['function-expression body followed by a division hides a write', replaceOnce(helperCall, 'const f = function(){} /(retryCount = 99)/ 2; void f;')],
    ['function-expression body followed by a division hides a call', replaceOnce(helperCall, 'const f = function(){} /forwardRequest(req, res, body, accountManager, upstream, 99, hooks, reqId, ctx, logDir)/ 2; void f;')],
    ['identifier named of followed by a division hides a call', replaceOnce(helperCall, 'const of = 2; const x = of /forwardRequest(req, res, body, accountManager, upstream, 99, hooks, reqId, ctx, logDir)/ 2; void x;')],
    ['identifier named of followed by a division hides a write', replaceOnce(helperCall, 'const of = 2; const x = of /(retryCount = 99)/ 2; void x;')],
    ['control-flow parenthesis followed by a template-opening regex swallows a write', replaceOnce(helperCall, 'if (ctx) /`/.test(reqId); retryCount = 9; void `x`;')],
    ['spread argument shifts the retry position', replaceOnce(helperCall, 'const pair = [upstream, 7]; return forwardRequest(req, res, body, accountManager, ...pair, retryCount, hooks, reqId, ctx, logDir);')],
    ['spread argument at the tail', replaceOnce(helperCall, 'const tail = [hooks, reqId, ctx, logDir]; return forwardRequest(req, res, body, accountManager, upstream, 0, ...tail);')],
    // Bindings without a bracket to walk.
    ['arrow parameter without parentheses', replaceOnce(helperCall, 'const f = retryCount => retryCount; void f;')],
    ['async arrow parameter without parentheses', replaceOnce(helperCall, 'const f = async retryCount => retryCount; void f;')],
    ['function declaration named retryCount', replaceOnce(helperCall, 'function retryCount() {} void retryCount;')],
    ['generator declaration named retryCount', replaceOnce(helperCall, 'function* retryCount() {} void retryCount;')],
    ['class declaration named retryCount', replaceOnce(helperCall, 'class retryCount {} void retryCount;')],
    ['var redeclaration of the parameter', replaceOnce(helperCall, 'var retryCount; void retryCount;')],
    ['object-literal property value assignment', replaceOnce(helperCall, 'const o = { k: retryCount = 1 }; void o;')],
    ['comma-expression write', replaceOnce(helperCall, 'void (reqId, retryCount = 1);')],
    ['template-expression write', replaceOnce(helperCall, 'void `${retryCount = 1}`;')],
    ['catch pattern parameter', replaceOnce(helperCall, 'try { void 0; } catch ({ retryCount }) { void retryCount; }')],
    ['rest parameter', replaceOnce(helperCall, 'const f = (...retryCount) => retryCount; void f;')],
    ['pattern rest write', replaceOnce(helperCall, '[...retryCount] = [1];')],
    ['computed-key pattern target', replaceOnce(helperCall, '({ [reqId]: retryCount } = { [reqId]: 1 });')],
    ['inner arrow parameter passes the bare allowlisted name', replaceOnce(helperCall, 'const inner = (retryCount) => forwardRequest(req, res, body, accountManager, upstream, retryCount, hooks, reqId, ctx, logDir); void inner;')],
    ['IIFE write', replaceOnce(helperCall, '(() => { retryCount = 1; })();')],
    // Claude skeptic workflow round 2 on 0af6ced (bindings A/B, lexer 2).
    ['anonymous generator expression parameter', replaceOnce(helperCall, `const g = function* (retryCount) { yield ${RECURSE}; }; void g;`)],
    ['anonymous async generator expression parameter', replaceOnce(helperCall, `const g = async function* (retryCount) { yield ${RECURSE}; }; void g;`)],
    ['keyword-named method parameter (get)', replaceOnce(helperCall, `const o = { get(retryCount) { return ${RECURSE}; } }; void o;`)],
    ['keyword-named method parameter (if)', replaceOnce(helperCall, `const o = { if(retryCount) { return ${RECURSE}; } }; void o;`)],
    ['keyword-named class method parameter (static static)', replaceOnce(helperCall, `class K { static static(retryCount) { return ${RECURSE}; } } void K;`)],
    ['keyword-named class method parameter (while)', replaceOnce(helperCall, `class K { while(retryCount) { return ${RECURSE}; } } void K;`)],
    ['multiplication followed by a parenthesised postfix write', replaceOnce(helperCall, 'const n = 2 * (retryCount)++; void n;')],
    ['keyword property in class heritage before a shadow parameter', replaceOnce(helperCall, `class K extends ctx.for { if(retryCount) { return ${RECURSE}; } } void K;`)],
    ['class field initializer writes the retry parameter', replaceOnce(helperCall, 'class K { field = retryCount = 99; } new K();')],
    ['class static field initializer updates the retry parameter', replaceOnce(helperCall, 'class K { static field = ++retryCount; } void K;')],
    ['class field name followed by a write of the same name', replaceOnce(helperCall, 'class K { retryCount = retryCount = 99; } new K();')],
    ['class field initializer shadows with an arrow parameter', replaceOnce(helperCall, `class K { field = retryCount => ${RECURSE}; } new K().field(99);`)],
    ['class field initializer shadows with a function name', replaceOnce(helperCall, 'class K { field = function retryCount() {}; } void K;')],
    ['class initializer multiplies an object by a retry update', replaceOnce(helperCall, 'class K { field = {} * retryCount++; } new K();')],
    ['class initializer uses a destructuring write', replaceOnce(helperCall, 'class K { field = [retryCount] = [99]; } new K();')],
    ['computed method name parameter', replaceOnce(helperCall, `const o = { [reqId](retryCount) { return ${RECURSE}; } }; void o;`)],
    ['string method name parameter', replaceOnce(helperCall, `const o = { 'm'(retryCount) { return ${RECURSE}; } }; void o;`)],
    ['generator computed method parameter', replaceOnce(helperCall, `const o = { *[reqId](retryCount) { yield ${RECURSE}; } }; void o;`)],
    ['declarator list without initializer (let)', replaceOnce(helperCall, `if (ctx) { let a, retryCount; return ${RECURSE}; }`)],
    ['declarator list without initializer (for-let head)', replaceOnce(helperCall, `for (let i = 0, retryCount; i < 1; i++) return ${RECURSE};`)],
    ['declarator list without initializer (var in nested function)', replaceOnce(helperCall, `const inner = () => { var a, retryCount; return ${RECURSE}; }; void inner;`)],
    ['parenthesised assignment target', replaceOnce(helperCall, '(retryCount) = 1;')],
    ['parenthesised compound assignment target', replaceOnce(helperCall, '(retryCount) ??= 1;')],
    ['doubly parenthesised assignment target', replaceOnce(helperCall, '((retryCount)) = 1;')],
    ['parenthesised postfix update', replaceOnce(helperCall, '(retryCount)++;')],
    ['parenthesised prefix update', replaceOnce(helperCall, '++(retryCount);')],
    ['parenthesised array-pattern target', replaceOnce(helperCall, '[(retryCount)] = [1];')],
    ['parenthesised object-pattern target', replaceOnce(helperCall, '({ n: (retryCount) } = { n: 1 });')],
    ['parenthesised rest-pattern target', replaceOnce(helperCall, '[...(retryCount)] = [1];')],
    ['parenthesised for-of target', replaceOnce(helperCall, 'for ((retryCount) of [1]) break;')],
    ['parenthesised for-in target', replaceOnce(helperCall, 'for ((retryCount) in { a: 1 }) break;')],
    ['parenthesised target after a control-flow parenthesis', replaceOnce(helperCall, 'if (ctx) (retryCount) = 1;')],
    ['parenthesised target as a return value', replaceOnce(helperCall, 'return (retryCount) = 1;')],
    ['second parenthesised write inside the helper', replaceOnce('retryCount = 0;', 'retryCount = 0; (retryCount) = 5;')],
    ['member-access control-flow keyword desyncs the regex heuristic (write)', replaceOnce(helperCall, 'ctx.for(1) /(retryCount = 9)/ 2;')],
    ['member-access control-flow keyword desyncs the regex heuristic (call)', replaceOnce(helperCall, 'ctx.while(1) /forwardRequest(req, res, body, accountManager, upstream, 9, hooks, reqId, ctx, logDir)/ 2;')],
    ['keyword-named method inside a class with a call-expression heritage', replaceOnce(helperCall, `class K extends Object.assign(Object) { if(retryCount) { return ${RECURSE}; } } void K;`)],
    ['keyword-named method inside a class expression with a parenthesised heritage', replaceOnce(helperCall, `const K = class extends (Object) { while(retryCount) { return ${RECURSE}; } }; void K;`)],
  ];
  const detected = [];
  for (const [name, mutated] of mutants) {
    let outcome;
    try {
      const { violations } = auditRetryCycle(mutated);
      outcome = violations.length > 0 ? 'violation' : 'clean';
    } catch (err) {
      outcome = `throw: ${err.message}`; // fail-closed — the test would fail loudly
    }
    assert.notEqual(outcome, 'clean', `mutant not detected: ${name}`);
    detected.push(`${name} → ${outcome}`);
  }
  assert.equal(detected.length, mutants.length);

  // Decoys inside strings, comments, template literals and regex literals must
  // NOT count, and reads must not be mistaken for writes.
  const decoy = `
    // retryCount = 5; forwardRequest(x, y, z, a, b, 9)
    /* retryCount++ */
    const s = 'retryCount = 1; forwardRequest(a,b,c,d,e,7,g)';
    const t = \`retry \${retryCount} of \${max} — retryCount = 2\`;
    const re = /retryCount\\s*=\\s*\\d+/;
    const restartRetryCycle = () => { retryCount = 0; };
    async function forwardRequest(req, res, body, am, up, retryCount, hooks, id, ctx, dir) {
      if (retryCount === 0) ctx.flag = false;
      const o = { retryCount, retryCount: retryCount + 1, n: ctx.retryCount, [retryCount]: 1 };
      console.log(o.retryCount, retryCount >= 3 ? 'x' : 'y', \`\${retryCount}\`);
      log(retryCount);
      const rate = {} / 2; let a = 1; a++ / 2; void rate;
      if (a) {}
      (/retryCount = 1/).test('x'); // a regex right after a block '}' is ambiguous → the tokenizer fails closed
      if (a) /retryCount = 2/.test('x'); // …but after a control-flow ')' it is unambiguous
      const h = (x = retryCount) => x; void h;
      const { z = retryCount } = ctx; void z;
      const [w = retryCount + 1] = [0]; void w;
      try { void 0; } catch (err) { void err; }
      retryCount: for (;;) break retryCount;
      const g = x => x + retryCount; void g;
      const K = class { retryCount = 5; static retryCount = 6; #retryCount = 0; bump() { this.#retryCount = 1; return #retryCount in this; } }; void K;
      class K2 extends Object.assign(Object) { retryCount = 1; static { void retryCount; } } void K2;
      class K3 extends ctx.for { [retryCount] = 1; retryCount = retryCount + 1; get value() { return retryCount; } } void K3;
      const { [retryCount]: picked } = ctx; void picked;
      const v = ctx.of / 2 + ctx.for(1) / 2; void v;
      const o3 = { if(x) { return x + retryCount; }, m() { if (retryCount) { return 1; } return 2; } }; void o3;
      switch (reqId) { case 1: { if (retryCount) { break; } break; } default: { while (retryCount) { break; } } }
      let a1 = retryCount, b1 = 1; void a1; void b1;
      if (ctx) (retryCount);
      const q = (retryCount) + 1; void q;
      if (retryCount < 3) return forwardRequest(req, res, body, am, up, retryCount + 1, hooks, id, ctx, dir);
      restartRetryCycle();
      return forwardRequest(req, res, body, am, up, 0, hooks, id, ctx, dir);
    }
  `;
  const clean = auditRetryCycle(decoy);
  assert.deepEqual(clean.violations, []);
  assert.equal(clean.calls.length, 2);
  assert.equal(clean.writes.length, 1);
  assert.equal(tokenizeJs(decoy).filter(t => t.type === 'regex').length, 3);
  assert.throws(() => tokenizeJs('if (a) {}\n/re/.test(s);'), /ambiguous "\/" after "}"/);
  assert.throws(() => tokenizeJs('const of = 2; const x = of /re/ 2;'), /ambiguous "\/" after "of"/);
});
