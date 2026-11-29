// 401 evidence rule (docs/specs/2026-09-05-auth-401-cascade-guard.md): only a
// request that another account ACCEPTED is evidence against the accounts that
// refused it with 401; two independent pieces park, a known probe's 2xx
// unparks, and the last available account is never parked.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

const settle = ms => new Promise(resolve => setTimeout(resolve, ms));

async function waitFor(check, ms = 3000) {
  const until = Date.now() + ms;
  while (Date.now() < until) {
    if (check()) return true;
    await settle(10);
  }
  return check();
}

const MEASURED = {
  'anthropic-ratelimit-unified-5h-utilization': '0.1',
  'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + 3600_000) / 1000)),
  'anthropic-ratelimit-unified-7d-utilization': '0.1',
  'anthropic-ratelimit-unified-7d-reset': String(Math.floor((Date.now() + 86400_000) / 1000)),
};

// Measured accounts with a fixed selection order (priority = position), no
// refresh token (a 401 counts at once, no forced refresh).
function fleet(names) {
  const am = new AccountManager(names.map((name, priority) => ({
    name, type: 'oauth', accessToken: `tok-${name}`, expiresAt: Date.now() + 3600_000, priority,
  })), 0.98);
  for (const a of am.accounts) am.updateQuota(a, MEASURED, { status: 200 });
  return am;
}

const refuse = res => {
  res.writeHead(401, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ type: 'error', error: { type: 'authentication_error' } }));
};
const accept = res => {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ ok: true }));
};

// `route(name, req, res)` answers each upstream call; `name` = the account.
async function setup(names, route, extra = {}) {
  const seen = [];
  const upstream = http.createServer(async (req, res) => {
    for await (const c of req) void c;
    const name = String(req.headers.authorization || '').replace('Bearer tok-', '');
    seen.push(name);
    route(name, req, res);
  });
  const upstreamPort = await listen(upstream);
  const am = extra.am ?? fleet(names);
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    sessionAffinity: false,
    ...extra.config,
  });
  const proxyPort = await listen(proxy);
  // A request dispatched in the same millisecond as a suspicion does not count
  // as independent (conservative); the short settle keeps sequential sends apart.
  const send = (headers = {}) => settle(2).then(() => fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', ...headers },
    body: JSON.stringify({ model: 'x', messages: [] }),
  })).then(async r => { await r.text(); return r.status; });
  const close = () => {
    proxy.close(); proxy.closeAllConnections();
    upstream.close(); upstream.closeAllConnections();
  };
  return { am, seen, send, close, proxy };
}

const parked = am => am.accounts.filter(a => a.status === 'error').map(a => a.name);
const suspects = am => am.getStatus().accounts.map((a, i) => [am.accounts[i].name, a.authSuspect]).filter(([, s]) => s).map(([n]) => n);

// The 2026-09-05 incident shape with terminals in flight: every account refuses
// every request. No request was accepted, so nothing is evidence. Before the
// evidence rule, 8 concurrent requests on 6 accounts parked the whole pool in
// 5 of 10 runs (audit atp8laz).
for (const concurrent of [2, 4, 8, 16]) test(`an upstream refusing everything: ${concurrent} concurrent requests × 20 park and suspect nobody`, async () => {
  const s = await setup(['a', 'b', 'c', 'd', 'e', 'f'], (_n, _req, res) => setTimeout(() => refuse(res), 20));
  try {
    for (let round = 0; round < 20; round++) {
      const statuses = await Promise.all(Array.from({ length: concurrent }, () => s.send()));
      assert.ok(statuses.every(st => st === 401), `round ${round}: ${statuses.join(',')}`);
      assert.deepEqual(parked(s.am), [], `round ${round}: no account parked`);
      assert.deepEqual(suspects(s.am), [], `round ${round}: no account suspected`);
    }
  } finally {
    s.close();
  }
});

test('a one-account pool refusing everything is never parked', async () => {
  const s = await setup(['solo'], (_n, _req, res) => setTimeout(() => refuse(res), 5));
  try {
    for (let i = 0; i < 5; i++) {
      const statuses = await Promise.all(Array.from({ length: 4 }, () => s.send()));
      assert.ok(statuses.every(st => st === 401));
    }
    assert.deepEqual(parked(s.am), []);
    assert.deepEqual(suspects(s.am), []);
  } finally {
    s.close();
  }
});

test('a genuinely refused account is parked on the second independent request, and only it', async () => {
  const s = await setup(['a', 'b', 'c'], (name, _req, res) => (name === 'a' ? refuse(res) : accept(res)));
  try {
    assert.equal(await s.send(), 200);
    assert.deepEqual(parked(s.am), [], 'one piece of evidence only suspects');
    assert.deepEqual(suspects(s.am), ['a']);
    assert.equal(await s.send(), 200);
    assert.deepEqual(parked(s.am), ['a'], 'the second, independent piece parks it');
    assert.equal(s.am.accounts[0].errorReason, 'auth-revoked');
    assert.deepEqual(suspects(s.am), []);
    assert.equal(s.seen.filter(n => n === 'a').length, 2, 'two wasted round trips');
    assert.equal(await s.send(), 200);
    assert.equal(s.seen.filter(n => n === 'a').length, 2, 'never dispatched once parked');
  } finally {
    s.close();
  }
});

test('8 concurrent requests with one refused account: two waves park it and nobody else', async () => {
  const s = await setup(['a', 'b', 'c', 'd', 'e', 'f'], (name, _req, res) => setTimeout(() => (name === 'a' ? refuse(res) : accept(res)), 10));
  try {
    for (let wave = 0; wave < 2; wave++) {
      const statuses = await Promise.all(Array.from({ length: 8 }, () => s.send()));
      assert.ok(statuses.every(st => st === 200), statuses.join(','));
    }
    assert.deepEqual(parked(s.am), ['a']);
    assert.deepEqual(suspects(s.am), []);
  } finally {
    s.close();
  }
});

test('two refused accounts ahead in the order are both parked (each two wasted round trips), the serving one stays', async () => {
  const s = await setup(['a', 'c', 'b'], (name, _req, res) => (name === 'b' ? accept(res) : refuse(res)));
  try {
    assert.equal(await s.send(), 200);
    assert.deepEqual(suspects(s.am).sort(), ['a', 'c'], 'every account that refused an accepted request gets one piece');
    assert.deepEqual(parked(s.am), []);
    assert.equal(await s.send(), 200);
    assert.deepEqual(parked(s.am).sort(), ['a', 'c']);
    assert.equal(s.am.accounts[2].status, 'active');
    assert.equal(s.seen.filter(n => n === 'a').length, 2);
    assert.equal(s.seen.filter(n => n === 'c').length, 2);
  } finally {
    s.close();
  }
});

test('flutter tail: a suspect is cleared by its own next 2xx', async () => {
  let aRefusals = 1;
  const s = await setup(['a', 'b'], (name, _req, res) => {
    if (name === 'a' && aRefusals > 0) { aRefusals--; return refuse(res); }
    accept(res);
  });
  try {
    assert.equal(await s.send(), 200);
    assert.deepEqual(suspects(s.am), ['a']);
    assert.equal(await s.send(), 200);
    assert.deepEqual(suspects(s.am), [], 'a 2xx on the suspect clears it');
    assert.deepEqual(parked(s.am), []);
  } finally {
    s.close();
  }
});

test('flutter tail: two requests refused by a during ONE flutter (both dispatched before the suspicion) park nothing', async () => {
  let aRefusals = 2;
  const s = await setup(['a', 'b'], (name, _req, res) => {
    if (name === 'a' && aRefusals > 0) { aRefusals--; return setTimeout(() => refuse(res), 30); }
    // The second request's b answer comes later, so the first one sets the suspicion first.
    setTimeout(() => accept(res), s.seen.filter(n => n === 'b').length === 1 ? 0 : 40);
  });
  try {
    const statuses = await Promise.all([s.send(), s.send()]);
    assert.deepEqual(statuses, [200, 200]);
    assert.equal(s.seen.filter(n => n === 'a').length, 2, 'both requests went to a first');
    assert.deepEqual(parked(s.am), [], 'the second attempt left before the suspicion: same flutter, not independent');
    assert.deepEqual(suspects(s.am), ['a']);
  } finally {
    s.close();
  }
});

test('a request every account refuses mixed with good requests is never evidence', async () => {
  const s = await setup(['a', 'b', 'c'], (_name, req, res) => (req.headers['x-bad'] ? refuse(res) : accept(res)));
  try {
    for (let i = 0; i < 5; i++) {
      const statuses = await Promise.all([s.send({ 'x-bad': '1' }), s.send(), s.send({ 'x-bad': '1' }), s.send()]);
      assert.deepEqual(statuses, [401, 200, 401, 200]);
    }
    assert.deepEqual(parked(s.am), []);
    assert.deepEqual(suspects(s.am), []);
  } finally {
    s.close();
  }
});

test('the last available account is not parked: the evidence stays and the next one re-judges', async () => {
  const am = fleet(['a', 'b']);
  const [a, b] = am.accounts;
  const t0 = Date.now();
  am.noteAuthAccepted(b, new Map([[a, t0]]), t0 + 1);
  am.setEnabled(b, false); // b leaves rotation: parking a would leave no account
  am.noteAuthAccepted(b, new Map([[a, t0 + 2]]), t0 + 3);
  assert.equal(a.status, 'active', 'held back: it is the last available account');
  assert.ok(am.getStatus().accounts[0].authSuspect, 'the evidence is kept');
  am.setEnabled(b, true);
  am.noteAuthAccepted(b, new Map([[a, t0 + 4]]), t0 + 5);
  assert.equal(a.status, 'error');
  assert.equal(a.errorReason, 'auth-revoked');
});

test('recheck: a parked account whose known probe is accepted returns; a refused probe changes nothing', async () => {
  let aRefuses = true;
  const s = await setup(['a', 'b', 'c'], (name, _req, res) => (name === 'a' && aRefuses ? refuse(res) : accept(res)), {
    config: { activeWarmup: true, warmupIntervalMs: 0, subscriptionRecheckIntervalMs: 40 },
  });
  try {
    assert.equal(await s.send(), 200); // also commits the probe template
    assert.equal(await s.send(), 200);
    assert.deepEqual(parked(s.am), ['a']);
    const before = s.seen.length;
    assert.ok(await waitFor(() => s.seen.slice(before).filter(n => n === 'a').length >= 2), 'the recheck probes a');
    assert.deepEqual(parked(s.am), ['a'], 'a refused probe leaves the park');
    assert.deepEqual(suspects(s.am), [], 'and makes no evidence on anyone');
    assert.equal(s.am.accounts[1].status, 'active');
    aRefuses = false;
    assert.ok(await waitFor(() => s.am.accounts[0].status === 'active'), 'an accepted probe returns it to rotation');
    assert.equal(s.am.accounts[0].errorReason ?? null, null);
  } finally {
    s.close();
  }
});

// Partial flutter: upstream refuses a random half of all requests whatever the
// account. Evidence piles up on healthy accounts; the last-account hold keeps
// the pool serving, and the recheck returns every wrongly parked account once
// the flutter ends.
test('a 50% random 401 flutter over 500 requests never empties the pool, and the recheck returns everyone after', async () => {
  let seed = 7;
  const rand = () => { seed = (seed * 1103515245 + 12345) % 2147483648; return seed / 2147483648; };
  let flutter = true;
  const s = await setup(['a', 'b', 'c', 'd', 'e', 'f'], (_n, _req, res) => (flutter && rand() < 0.5 ? refuse(res) : accept(res)), {
    config: { activeWarmup: true, warmupIntervalMs: 0, subscriptionRecheckIntervalMs: 40 },
  });
  try {
    let maxParked = 0;
    for (let sent = 0; sent < 500; sent += 10) {
      await Promise.all(Array.from({ length: 10 }, () => s.send()));
      assert.ok(s.am.accounts.some(a => a.status !== 'error'), `after ${sent + 10} requests no usable account is left`);
      maxParked = Math.max(maxParked, parked(s.am).length);
    }
    flutter = false;
    assert.ok(await waitFor(() => parked(s.am).length === 0, 2000),
      `after the flutter the recheck returns everyone (still parked: ${parked(s.am).join(',')}; at most ${maxParked} during)`);
  } finally {
    s.close();
  }
});

// Follow-up (audit atp8nzm, low 1): a one-account pool cannot collect evidence,
// so a dead credential used to cost a forced refresh (rotation + config write)
// and two upstream 401s on EVERY request. A forced refresh that succeeded and
// was still refused is not tried again on that account until it accepts a
// request or its credential is replaced.
test('a one-account pool with a dead credential: 20 refusals cost one forced refresh, re-armed by an acceptance or new tokens', async () => {
  let refreshes = 0;
  const tokens = http.createServer(async (req, res) => {
    for await (const c of req) void c;
    refreshes++;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ access_token: `tok-solo-r${refreshes}`, refresh_token: `rt-${refreshes}`, expires_in: 3600 }));
  });
  const tokenPort = await listen(tokens);
  const am = new AccountManager([
    { name: 'solo', type: 'oauth', accessToken: 'tok-solo', refreshToken: 'rt-0', expiresAt: Date.now() + 3600_000 },
  ], 0.98);
  am.updateQuota(am.accounts[0], MEASURED, { status: 200 });
  am.anthropicTokenUrl = `http://127.0.0.1:${tokenPort}/token`;
  let acceptNext = false;
  const s = await setup(['solo'], (_n, _req, res) => {
    if (acceptNext) { acceptNext = false; return accept(res); }
    refuse(res);
  }, { am });
  try {
    for (let i = 0; i < 20; i++) assert.equal(await s.send(), 401, `request ${i}`);
    assert.equal(refreshes, 1, 'one forced refresh for the whole streak');
    assert.equal(s.seen.length, 21, 'two upstream calls on the first request, one on each later one');
    assert.deepEqual(parked(s.am), []);
    acceptNext = true;
    assert.equal(await s.send(), 200, 'the credential is accepted again');
    assert.equal(await s.send(), 401);
    assert.equal(refreshes, 2, 'an acceptance re-arms the forced refresh');
    assert.equal(await s.send(), 401);
    assert.equal(refreshes, 2);
    s.am.updateAccountTokens(0, { accessToken: 'tok-solo-new', refreshToken: 'rt-new', expiresAt: Date.now() + 3600_000 }, false);
    assert.equal(await s.send(), 401);
    assert.equal(refreshes, 3, 'new credentials re-arm it too');
  } finally {
    s.close();
    tokens.close(); tokens.closeAllConnections();
  }
});

// Follow-up (audit atp8nzm, low 2): the suspicion is about the credential, so
// any acceptance of it by the same backend clears it — not only a 2xx to a
// proxied request. Otherwise a rarely used account kept it for days and one
// unrelated later flutter parked it.
test('a suspect cleared by its own known probe 2xx is not parked by one later piece of evidence', async () => {
  let aRefusals = 1;
  const s = await setup(['a', 'b'], (name, _req, res) => {
    if (name === 'a' && aRefusals > 0) { aRefusals--; return refuse(res); }
    accept(res);
  }, { config: { activeWarmup: true, warmupIntervalMs: 0 } });
  try {
    assert.equal(await s.send(), 200); // b accepts and commits the probe template
    assert.deepEqual(suspects(s.am), ['a']);
    const result = await s.proxy.refreshQuotaAll();
    assert.ok(result.targets >= 1, 'the forced re-measure probed');
    assert.deepEqual(suspects(s.am), [], 'the probe 2xx on a clears the suspicion');
    aRefusals = 1;
    assert.equal(await s.send(), 200);
    assert.deepEqual(parked(s.am), [], 'one later piece only suspects again');
    assert.deepEqual(suspects(s.am), ['a']);
  } finally {
    s.close();
  }
});

test('a Codex usage poll success or completed inference (markAccountSuccess) clears the suspicion', () => {
  const am = new AccountManager(['a', 'b'].map(name => ({
    name, provider: 'codex', type: 'oauth', accessToken: `tok-${name}`, expiresAt: Date.now() + 3600_000,
  })), 0.98);
  const [a, b] = am.accounts;
  const t0 = Date.now();
  am.noteAuthAccepted(b, new Map([[a, t0]]), t0 + 1);
  assert.ok(am.getStatus().accounts[0].authSuspect);
  am.markAccountSuccess(a, t0 + 2);
  assert.equal(am.getStatus().accounts[0].authSuspect, null, 'cleared by the success');
  am.noteAuthAccepted(b, new Map([[a, t0 + 3]]), t0 + 4);
  assert.equal(a.status, 'active', 'the next piece only suspects again');
  assert.ok(am.getStatus().accounts[0].authSuspect);
});
