// A probe sent with a model the account is not granted (exact
// `404 not_found_error "model: <id>"`, the request path's entitlement verdict)
// used to end silently: the account was never measured again by warm-up, the
// timer or R until its weekly reset, so a limit lifted upstream stayed `limit`
// here (2026-11-29: lt-3 read 98% for 7 h while it was at 2%; the committed
// template was claude-mythos-5-2, which lt-3 and lt-6 are not granted).
//
// Now: the probe marks the model unsupported for that account (same TTL as the
// request path) and measures it at once with the other accepted template; the
// proxy keeps both (the window-eliciting one and the latest other one), and a
// probe that measures nothing logs one line per streak.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';

const MIN = 60_000;
const HOUR = 60 * MIN;
const RESET_5H = Math.floor((Date.now() + 3 * HOUR) / 1000);
const RESET_7D = Math.floor((Date.now() + 50 * HOUR) / 1000);
const WINDOW = 'claude-mythos-test';   // elicits the 7d_oi window; a1 is not granted it
const PLAIN = 'claude-opus-test';      // every account is granted it
const FABLE = 'claude-fable-test';     // the Fable swap model

const rl = (u5, u7) => ({
  'anthropic-ratelimit-unified-5h-utilization': String(u5),
  'anthropic-ratelimit-unified-5h-reset': String(RESET_5H),
  'anthropic-ratelimit-unified-7d-utilization': String(u7),
  'anthropic-ratelimit-unified-7d-reset': String(RESET_7D),
});
const oi = u => ({
  'anthropic-ratelimit-unified-7d_oi-utilization': String(u),
  'anthropic-ratelimit-unified-7d_oi-reset': String(RESET_7D),
});

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}
async function waitFor(cond, ms = 3000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    if (cond()) return true;
    await new Promise(r => setTimeout(r, 10));
  }
  return cond();
}
const settle = ms => new Promise(r => setTimeout(r, ms));

/**
 * a1 (tok-1) answers the WINDOW model with the entitlement 404; everything
 * else is 200. a1's real weekly usage is 0.02 (lifted upstream), a0's 0.5.
 */
async function entitlementUpstream({ deny = new Set(['tok-1']) } = {}) {
  const seen = [];
  const server = http.createServer(async (req, res) => {
    let body = '';
    for await (const c of req) body += c;
    const tok = (req.headers.authorization || '').replace(/^Bearer /, '');
    const { model, max_tokens: maxTokens } = JSON.parse(body || '{}');
    seen.push({ tok, model, probe: maxTokens === 1 });
    const u7 = tok === 'tok-1' ? 0.02 : 0.5;
    if (model === WINDOW && deny.has(tok)) {
      res.writeHead(404, { 'content-type': 'application/json', 'request-id': 'req_x' });
      res.end(JSON.stringify({ type: 'error', error: { type: 'not_found_error', message: `model: ${WINDOW}` } }));
      return;
    }
    const windowed = model === WINDOW || model === FABLE;
    res.writeHead(200, { 'content-type': 'application/json', ...rl(0.1, u7), ...(windowed ? oi(0.3) : {}) });
    res.end('{"type":"message","content":[]}');
  });
  const port = await listen(server);
  return {
    seen, url: `http://127.0.0.1:${port}`,
    close: () => { server.closeAllConnections(); return new Promise(r => server.close(r)); },
  };
}

/** a0 preferred (priority 0) and serving; a1 known near its weekly limit (0.98), numbers 20 min old. */
function fleet() {
  const am = new AccountManager([
    { name: 'a0', type: 'oauth', accessToken: 'tok-0', refreshToken: 'r', expiresAt: Date.now() + 8 * HOUR, priority: 0 },
    { name: 'a1', type: 'oauth', accessToken: 'tok-1', refreshToken: 'r', expiresAt: Date.now() + 8 * HOUR },
  ], 0.98, 0, 3);
  am.updateQuota(0, rl(0.1, 0.5), { status: 200 });
  am.updateQuota(1, rl(0.1, 0.98), { status: 200 });
  for (const a of am.accounts) a.quota.updatedAt = Date.now() - 20 * MIN;
  return am;
}

function captureLogs() {
  const lines = [];
  const { log, error } = console;
  console.log = console.error = (...m) => lines.push(m.join(' '));
  return { lines, restore: () => Object.assign(console, { log, error }) };
}

const send = (port, model) => fetch(`http://127.0.0.1:${port}/v1/messages`, {
  method: 'POST',
  headers: { 'content-type': 'application/json', 'anthropic-version': '2023-06-01' },
  body: JSON.stringify({ model, max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] }),
}).then(r => r.text());

const probesOf = (seen, tok) => seen.filter(s => s.probe && s.tok === tok).map(s => s.model);
const unsupported = (am, name) => am.getStatus({ includeIdentity: true }).accounts
  .find(a => a.name === name).unsupportedModels;
const fruitless = (lines, name) => lines.filter(l => l.includes(`"${name}"`) && /measured nothing/.test(l));

test('R: an account refused the window template model is measured with the other template at once', async () => {
  const up = await entitlementUpstream();
  const am = fleet();
  const proxy = createProxyServer(am, { upstream: up.url, warmupIntervalMs: 0, modelWeeklyProbeModel: false });
  const port = await listen(proxy);
  const logs = captureLogs();
  try {
    await send(port, PLAIN);   // commits the plain template
    await send(port, WINDOW);  // its response carries 7d_oi → the window template
    assert.deepEqual(up.seen.filter(s => !s.probe).map(s => s.tok), ['tok-0', 'tok-0'], 'client traffic on a0');

    const r = await proxy.refreshQuotaAll();
    const a1 = am.accounts[1];
    assert.equal(a1.quota.unified7d, 0.02, 'a1 measured: the limit lifted upstream shows');
    assert.deepEqual(probesOf(up.seen, 'tok-1'), [WINDOW, PLAIN], 'refused the window model, then the plain one');
    assert.deepEqual(probesOf(up.seen, 'tok-0'), [WINDOW], 'a0 keeps the window template');
    assert.deepEqual(unsupported(am, 'a1'), [WINDOW], 'marked like the request path');
    assert.deepEqual(unsupported(am, 'a0'), []);
    assert.equal(am._isUsableNow(a1), true, 'a1 serves again');
    assert.equal(r.measured, 2);
    assert.deepEqual(r.unmeasured, []);
    assert.equal(fruitless(logs.lines, 'a1').length, 1, 'the refusal is one line');
    assert.match(fruitless(logs.lines, 'a1')[0], /404/);
    assert.match(fruitless(logs.lines, 'a1')[0], /not_found_error/);
    assert.ok(!logs.lines.some(l => /tok-\d/.test(l)), 'no credential in any line');

    // The mark holds: the next R goes straight to the plain template.
    await proxy.refreshQuotaAll();
    assert.deepEqual(probesOf(up.seen, 'tok-1'), [WINDOW, PLAIN, PLAIN]);
    assert.equal(fruitless(logs.lines, 'a1').length, 1, 'no new line');
  } finally {
    logs.restore();
    proxy.closeAllConnections();
    await new Promise(r => proxy.close(r));
    await up.close();
  }
});

test('the timer: re-measures the refused account with the other template and its Fable window by the swap', async () => {
  const up = await entitlementUpstream();
  const am = fleet();
  const proxy = createProxyServer(am, {
    upstream: up.url, warmupIntervalMs: 20, quotaMaxAgeMs: 10_000, modelWeeklyProbeModel: FABLE,
  });
  await listen(proxy);
  const logs = captureLogs();
  try {
    // Restored from a snapshot with both templates (as the new format writes them).
    assert.equal(proxy.importProbeTemplate({
      model: WINDOW, _elicitsModelWeekly: true, other: { model: PLAIN },
    }), true);
    assert.ok(await waitFor(() => am.accounts[1].quota.unified7d === 0.02), 'a1 re-measured on the timer');
    assert.ok(await waitFor(() => am.accounts[1].quota.modelWeekly['7d_oi']?.utilization === 0.3),
      'a1 Fable window measured by the swap (its template does not bring it)');
    assert.deepEqual(unsupported(am, 'a1'), [WINDOW]);
    assert.equal(am.accounts[0].quota.modelWeekly['7d_oi']?.utilization, 0.3, 'a0 measured by the window template');
    const a1Models = probesOf(up.seen, 'tok-1');
    assert.equal(a1Models.filter(m => m === WINDOW).length, 1, 'the refused model is sent once');
    assert.ok(!probesOf(up.seen, 'tok-0').includes(FABLE), 'a0 needs no swap');
    assert.ok(!probesOf(up.seen, 'tok-0').includes(PLAIN), 'a0 keeps the window template');
    await settle(200);
    assert.equal(probesOf(up.seen, 'tok-1').filter(m => m === WINDOW).length, 1, 'never again inside the TTL');
    assert.equal(fruitless(logs.lines, 'a1').length, 1);
  } finally {
    logs.restore();
    proxy.closeAllConnections();
    await new Promise(r => proxy.close(r));
    await up.close();
  }
});

test('no other template yet: one line, R names the account and why, and no probe spam', async () => {
  const up = await entitlementUpstream();
  const am = fleet();
  const proxy = createProxyServer(am, { upstream: up.url, warmupIntervalMs: 0, modelWeeklyProbeModel: false });
  await listen(proxy);
  const logs = captureLogs();
  try {
    assert.equal(proxy.importProbeTemplate({ model: WINDOW, _elicitsModelWeekly: true }), true);
    const r = await proxy.refreshQuotaAll();
    assert.equal(r.measured, 1);
    assert.deepEqual(r.unmeasured.map(u => u.name), ['a1']);
    assert.match(r.unmeasured[0].reason, /404 not_found_error/);
    assert.deepEqual(unsupported(am, 'a1'), [WINDOW]);
    assert.ok(logs.lines.some(l => /not measured/.test(l) && l.includes('"a1"')), 'R logs who was not measured');
    await proxy.refreshQuotaAll();
    await proxy.remeasureStale();
    assert.deepEqual(probesOf(up.seen, 'tok-1'), [WINDOW], 'nothing it cannot use is sent again');
    assert.equal(fruitless(logs.lines, 'a1').length, 1, 'one line for the streak');
  } finally {
    logs.restore();
    proxy.closeAllConnections();
    await new Promise(r => proxy.close(r));
    await up.close();
  }
});

test('a fruitless probe (2xx without headers, 400, 429 without rejected, 5xx) logs once per streak', async () => {
  const answers = {
    '2xx': res => { res.writeHead(200, { 'content-type': 'application/json' }); res.end('{}'); },
    400: res => { res.writeHead(400, { 'content-type': 'application/json' }); res.end('{"type":"error","error":{"type":"invalid_request_error","message":"secret detail"}}'); },
    429: res => { res.writeHead(429, { ...rl(0.9, 0.9), 'anthropic-ratelimit-unified-status': 'allowed_warning' }); res.end('{"type":"error","error":{"type":"rate_limit_error"}}'); },
    500: res => { res.writeHead(500); res.end(); },
  };
  for (const [kind, fail] of Object.entries(answers)) {
    let failing = true;
    const server = http.createServer(async (req, res) => {
      for await (const c of req) void c;
      if (failing) return fail(res);
      res.writeHead(200, rl(0.1, 0.2));
      res.end('{}');
    });
    const port = await listen(server);
    const am = new AccountManager([{ name: 'a0', type: 'oauth', accessToken: 'tok-0', refreshToken: 'r', expiresAt: Date.now() + 8 * HOUR }], 0.98, 0, 3);
    am.updateQuota(0, rl(0.1, 0.2), { status: 200 });
    const proxy = createProxyServer(am, { upstream: `http://127.0.0.1:${port}`, warmupIntervalMs: 0, modelWeeklyProbeModel: false });
    await listen(proxy);
    const logs = captureLogs();
    try {
      assert.equal(proxy.importProbeTemplate({ model: PLAIN }), true);
      const r = await proxy.refreshQuotaAll();
      await proxy.refreshQuotaAll();
      assert.equal(r.measured, 0, kind);
      assert.equal(fruitless(logs.lines, 'a0').length, 1, `${kind}: two in a row, one line`);
      const status = kind === '2xx' ? '200' : kind;
      assert.match(fruitless(logs.lines, 'a0')[0], new RegExp(status), kind);
      assert.match(r.unmeasured[0].reason, new RegExp(status), kind);
      assert.ok(!logs.lines.some(l => /secret detail|tok-0/.test(l)), `${kind}: no body text or credential`);
      failing = false;
      assert.equal((await proxy.refreshQuotaAll()).measured, 1, `${kind}: measured again`);
      failing = true;
      await proxy.refreshQuotaAll();
      assert.equal(fruitless(logs.lines, 'a0').length, 2, `${kind}: a new streak, a new line`);
    } finally {
      logs.restore();
      proxy.closeAllConnections();
      await new Promise(r => proxy.close(r));
      server.closeAllConnections();
      await new Promise(r => server.close(r));
    }
  }
});

test('the probe templates survive the snapshot: two slots round-trip, an old single slot still loads', async () => {
  const mk = () => {
    const am = new AccountManager([{ name: 'a0', type: 'oauth', accessToken: 'tok-0' }], 0.98, 0, 3);
    return createProxyServer(am, { upstream: 'http://127.0.0.1:9', warmupIntervalMs: 0 });
  };
  const old = mk();
  try {
    // An old snapshot: one template, either kind.
    assert.equal(old.importProbeTemplate({ model: WINDOW, beta: 'b1', _elicitsModelWeekly: true }), true);
    const t = old.exportProbeTemplate();
    assert.equal(t.model, WINDOW);
    assert.equal(t._elicitsModelWeekly, true);
    assert.equal('other' in t, false, 'one slot exports as before');
  } finally { old.close(); }

  const both = mk();
  const again = mk();
  try {
    assert.equal(both.importProbeTemplate({
      model: WINDOW, beta: 'b1', _elicitsModelWeekly: true,
      other: { model: PLAIN, version: '2023-06-01', system: 'sys' },
    }), true);
    const snap = JSON.parse(JSON.stringify(both.exportProbeTemplate()));
    assert.equal(snap.model, WINDOW, 'the window template stays the top-level one (older readers use it)');
    assert.equal(snap.other.model, PLAIN);
    assert.equal(snap.other.system, 'sys');
    assert.equal(again.importProbeTemplate(snap), true);
    assert.deepEqual(JSON.parse(JSON.stringify(again.exportProbeTemplate())), snap, 'round trip');
    // Garbage in the second slot is dropped, the first still loads.
    const third = mk();
    try {
      assert.equal(third.importProbeTemplate({ model: PLAIN, other: { model: 7 } }), true);
      assert.equal('other' in third.exportProbeTemplate(), false);
    } finally { third.close(); }
  } finally { both.close(); again.close(); }
});
