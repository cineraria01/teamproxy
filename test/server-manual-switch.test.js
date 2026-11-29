// tp-manual-switch (2026-11-29): POST /teamproxy/accounts/<n>/use and
// POST /teamproxy/use/auto — the manual switchover's HTTP path. Running state
// only: the config is never written (no onAccountAction), the order stays.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';
import { buildTeamproxyStatus } from '../src/remote.js';
import { listen } from './helpers/ports.js';

const HOUR = 3600_000;
const rl = (u5, i) => ({
  'anthropic-ratelimit-unified-5h-utilization': String(u5),
  'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + HOUR) / 1000)),
  'anthropic-ratelimit-unified-7d-utilization': '0.2',
  'anthropic-ratelimit-unified-7d-reset': String(Math.floor((Date.now() + (10 + i) * HOUR) / 1000)),
});

/** Three API-key accounts k0..k2, measured; the upstream answers each key with `usage[key]`. */
async function setup(t) {
  const usage = { 'key-0': 0.1, 'key-1': 0.1, 'key-2': 0.1 };
  const probes = [];
  const upstream = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      const key = req.headers['x-api-key'];
      probes.push(key);
      const i = Number(key.split('-')[1]);
      const used = usage[key];
      res.writeHead(used >= 0.98 ? 429 : 200, {
        'content-type': 'application/json',
        'anthropic-ratelimit-unified-status': used >= 0.98 ? 'rejected' : 'allowed',
        ...rl(used, i),
      });
      res.end('{}');
    });
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager([0, 1, 2].map(i => ({ name: `k${i}`, type: 'apikey', apiKey: `key-${i}` })), 0.98, 0, 3);
  am.accounts.forEach((a, i) => am.updateQuota(a, rl(0.1, i), { status: 200 }));
  const actions = [];
  const proxy = createProxyServer(am, { upstream: `http://127.0.0.1:${upstreamPort}`, warmupIntervalMs: 0 }, {
    onAccountAction: async (...a) => { actions.push(a); return true; },
  });
  const port = await listen(proxy);
  assert.equal(proxy.importProbeTemplate({ model: 'claude-x' }), true);
  t.after(() => {
    proxy.closeAllConnections(); upstream.closeAllConnections();
    return Promise.all([new Promise(r => proxy.close(r)), new Promise(r => upstream.close(r))]);
  });
  const post = async (path, body) => {
    const res = await fetch(`http://127.0.0.1:${port}${path}`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: body === undefined ? undefined : JSON.stringify(body),
    });
    return { status: res.status, body: await res.json() };
  };
  const status = async () => (await fetch(`http://127.0.0.1:${port}/teamproxy/status`)).json();
  return { am, proxy, usage, probes, actions, post, status };
}

test('use: 200, the pick is the current account in every status; order and priorities untouched, no config write', async t => {
  const { am, actions, post, status } = await setup(t);
  const before = (await status()).accounts.map(a => [a.name, a.order, a.rank, a.priority]);
  const r = await post('/teamproxy/accounts/3/use', { name: 'k2' });
  assert.deepEqual(r, { status: 200, body: { ok: true, n: 3, name: 'k2', manual: true } });
  const s = await status();
  assert.deepEqual(s.manualAccount, { name: 'k2', n: 3 });
  assert.equal(s.accounts.find(a => a.active)?.name, 'k2');
  assert.deepEqual(s.accounts.map(a => [a.name, a.order, a.rank, a.priority]), before);
  assert.deepEqual(actions, [], 'no config edit');
  assert.equal(am.getActiveAccount().name, 'k2');
  // The identity status the footer reads carries it too.
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'k2', n: 3 });
});

test('use/auto: released and the order picks at once; a second auto says nothing was picked', async t => {
  const { post, status } = await setup(t);
  await post('/teamproxy/accounts/3/use', { name: 'k2' });
  assert.deepEqual((await post('/teamproxy/use/auto')).body, { ok: true, released: 'k2', current: 'k0' });
  assert.equal((await status()).manualAccount, null);
  assert.deepEqual((await post('/teamproxy/use/auto')).body, { ok: true, released: null, current: 'k0' });
});

test('use: 409 account_changed when <n> is another account; 409 account_unusable (no probe) for off and error', async t => {
  const { am, probes, post, status } = await setup(t);
  assert.deepEqual(await post('/teamproxy/accounts/3/use', { name: 'k1' }),
    { status: 409, body: { error: 'account_changed', n: 3, name: 'k2' } });
  am.setEnabled('k1', false);
  am.markAuthenticationError(am.accounts[2], 'auth-revoked', Date.now(), false);
  assert.deepEqual((await post('/teamproxy/accounts/2/use', { name: 'k1' })).body,
    { error: 'account_unusable', n: 2, name: 'k1', reason: 'disabled' });
  assert.equal((await post('/teamproxy/accounts/3/use', { name: 'k2' })).body.reason, 'error');
  assert.deepEqual(probes, [], 'off and error are not measured');
  assert.equal((await status()).manualAccount, null);
  assert.equal((await post('/teamproxy/accounts/9/use', { name: 'x' })).status, 404);
});

test('use on an account at its limit: measured once first — lifted upstream → switched; still full → 409 limit', async t => {
  const { am, usage, probes, post, status } = await setup(t);
  am.updateQuota(am.accounts[1], rl(0.99, 1), { status: 200 }); // what this proxy last saw
  usage['key-1'] = 0.03; // the operator reset it upstream
  const lifted = await post('/teamproxy/accounts/2/use', { name: 'k1' });
  assert.equal(lifted.status, 200, JSON.stringify(lifted.body));
  assert.deepEqual(probes, ['key-1'], 'one probe of that account');
  assert.deepEqual((await status()).manualAccount, { name: 'k1', n: 2 });

  await post('/teamproxy/use/auto');
  am.updateQuota(am.accounts[2], rl(0.99, 2), { status: 200 });
  usage['key-2'] = 0.99;
  const full = await post('/teamproxy/accounts/3/use', { name: 'k2' });
  assert.deepEqual(full, { status: 409, body: { error: 'account_unusable', n: 3, name: 'k2', reason: 'limit' } });
  assert.deepEqual(probes, ['key-1', 'key-2']);
  assert.equal((await status()).manualAccount, null);
});

test('buildTeamproxyStatus carries manualAccount (null without a pick)', () => {
  const am = new AccountManager([{ name: 'x', type: 'apikey', apiKey: 'k' }], 0.98, 0, 3);
  assert.equal(buildTeamproxyStatus(am.getStatus({ includeIdentity: true }), { pool: 'claude' }).manualAccount, null);
  am.useAccount('x');
  assert.deepEqual(buildTeamproxyStatus(am.getStatus({ includeIdentity: true }), { pool: 'claude' }).manualAccount, { name: 'x', n: 1 });
});
