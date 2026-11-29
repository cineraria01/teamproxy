// tp-footer-model-route (2026-11-29): the pool's primary (lt-3) is not granted
// claude-mythos-5-2, so getActiveAccount sends just those requests to another
// account while every footer marked lt-3 alone. The status now says where a
// model the primary cannot take goes (`modelRoutes`), read only.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { AccountManager } from '../src/account-manager.js';
import { buildTeamproxyStatus } from '../src/remote.js';

const H = 3600_000;
const MYTHOS = 'claude-mythos-5-2';

// lt-3 is the primary (priority 1); lt-1 next (2); lt-6 last (3).
function pool() {
  const names = [['lt-1', 2], ['lt-3', 1], ['lt-6', 3]];
  const am = new AccountManager(names.map(([name, priority]) => ({
    name, type: 'oauth', accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H, priority,
  })), 0.98, 0, 5);
  for (const a of am.accounts) {
    Object.assign(a.quota, { unified5h: 0.1, unified5hReset: Date.now() + 2 * H, unified7d: 0.3, unified7dReset: Date.now() + 40 * H });
  }
  am.currentIndex = 1;
  return am;
}

test('primary not granted a model: status names the account those requests go to', () => {
  const am = pool();
  am.markModelUnsupported(1, MYTHOS, H);
  const routed = am.getActiveAccount(null, MYTHOS);
  assert.equal(routed.name, 'lt-1');
  const status = am.getStatus({ includeIdentity: true });
  assert.equal(status.currentAccount, 'lt-3');
  assert.deepEqual(status.modelRoutes, [{ model: MYTHOS, reason: 'unsupported', account: 'lt-1', n: 1 }]);
  // The phone JSON (and a client-mode `status --json`) carry the same value.
  assert.deepEqual(buildTeamproxyStatus(status, { pool: 'claude' }).modelRoutes, status.modelRoutes);
  // Names stay with the identity caller.
  assert.equal(am.getStatus().modelRoutes, undefined);
});

test('the route goes away with the mark; with no account left it says so', () => {
  const am = pool();
  am.markModelUnsupported(1, MYTHOS, H);
  am.clearModelUnsupported(1, MYTHOS);
  assert.deepEqual(am.getStatus({ includeIdentity: true }).modelRoutes, []);

  for (const i of [0, 1, 2]) am.markModelUnsupported(i, MYTHOS, H);
  assert.deepEqual(am.getStatus({ includeIdentity: true }).modelRoutes,
    [{ model: MYTHOS, reason: 'unsupported', account: null, n: null }]);
});

test('the primary spent its Fable window: the window route follows selection', () => {
  const am = pool();
  am.accounts[1].quota.modelWeekly['7d_oi'] = { utilization: 1, reset: Date.now() + 20 * H };
  am.accounts[0].quota.modelWeekly['7d_oi'] = { utilization: 0.99, reset: Date.now() + 20 * H };
  assert.equal(am.getActiveAccount(null, 'claude-fable-5-1').name, 'lt-6');
  assert.deepEqual(am.getStatus({ includeIdentity: true }).modelRoutes,
    [{ model: null, window: '7d_oi', reason: 'weekly', account: 'lt-6', n: 3 }]);
});

test('other pools carry no routes', () => {
  const am = new AccountManager([{ name: 'c1', provider: 'codex', type: 'oauth', accessToken: 't' },
    { name: 'c2', provider: 'codex', type: 'oauth', accessToken: 't' }], 0.98, 0, 5);
  am.markModelUnsupported(0, 'gpt-x', H);
  assert.deepEqual(am.getStatus({ includeIdentity: true }).modelRoutes, []);
});

test('asking 100 times changes nothing: no log, no currentIndex write, no window swept', () => {
  const am = pool();
  am.markModelUnsupported(1, MYTHOS, H);
  // An expired window on lt-6 and an expired throttle on lt-1: the selection path would sweep/heal and log them.
  Object.assign(am.accounts[2].quota, { unified5h: 0.99, unified5hReset: Date.now() - 1000 });
  am.accounts[0].status = 'throttled';
  am.accounts[0].rateLimitedUntil = Date.now() - 1000;
  const before = structuredClone(am.accounts.map(a => ({ quota: a.quota, status: a.status, until: a.rateLimitedUntil })));
  const logs = [];
  const log = console.log;
  console.log = (...parts) => logs.push(parts.join(' '));
  try {
    for (let i = 0; i < 100; i++) am.modelRoutes();
  } finally {
    console.log = log;
  }
  assert.deepEqual(logs, []);
  assert.equal(am.currentIndex, 1);
  assert.deepEqual(structuredClone(am.accounts.map(a => ({ quota: a.quota, status: a.status, until: a.rateLimitedUntil }))), before);
});
