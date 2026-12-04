// tp-manual-switch (2026-11-29): manual switchover with automatic fallback.
// The operator points at the account to use now; the order (priority, then the
// weekly-reset use-or-lose order) is left as it is, and the pick holds until
// that account cannot serve (limit, throttle, cooldown, off, error, removed),
// auto is chosen, or another account is picked.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { AccountManager } from '../src/account-manager.js';

const HOUR = 3600_000;

function makeAccounts(n, extra = () => ({})) {
  return Array.from({ length: n }, (_, i) => ({
    name: `a${i}`, type: 'oauth', accessToken: `tok-${i}`, refreshToken: 'r', expiresAt: Date.now() + HOUR,
    accountUuid: `uuid-${i}`, ...extra(i),
  }));
}

// a0's week renews first, so the automatic order is a0, a1, a2, …
function measured(n = 3, { reeval = 0, cap = 3, extra } = {}) {
  const am = new AccountManager(makeAccounts(n, extra), 0.98, reeval, cap);
  const now = Date.now();
  am.accounts.forEach((_, i) => am.updateQuota(i, {
    'anthropic-ratelimit-unified-5h-utilization': '0.1',
    'anthropic-ratelimit-unified-5h-reset': String(Math.floor((now + HOUR) / 1000)),
    'anthropic-ratelimit-unified-7d-utilization': '0.2',
    'anthropic-ratelimit-unified-7d-reset': String(Math.floor((now + (10 + i) * HOUR) / 1000)),
  }));
  return am;
}

/** console.log lines written while `fn` runs. */
function logsOf(fn) {
  const lines = [];
  const orig = console.log;
  console.log = (...parts) => lines.push(parts.join(' '));
  try { fn(); } finally { console.log = orig; }
  return lines;
}

const order = am => am.selectionOrder().map(a => a.name);

test('use: the pick is the primary; the order, ranks and priorities stay as they were', () => {
  const am = measured(3);
  assert.equal(am.getActiveAccount().name, 'a0');
  const before = { order: order(am), ranks: am.accounts.map(a => am.orderRank(a)), prio: am.accounts.map(a => a.priority) };
  const r = am.useAccount(am.accounts[2]);
  assert.equal(r.ok, true);
  assert.equal(am.getActiveAccount().name, 'a2');
  assert.deepEqual({ order: order(am), ranks: am.accounts.map(a => am.orderRank(a)), prio: am.accounts.map(a => a.priority) }, before);
  const status = am.getStatus({ includeIdentity: true });
  assert.deepEqual(status.manualAccount, { name: 'a2', n: 3 });
  assert.equal(status.currentAccount, 'a2');
  assert.deepEqual(status.accounts.map(a => a.order), [1, 2, 3], 'the order a screen shows does not move');
  // No identity → no names.
  assert.equal('manualAccount' in am.getStatus(), false);
});

test('use: re-evaluation past its interval, a priority change and startup priority do not push the pick out', () => {
  const am = measured(3, { reeval: 1 });
  am.useAccount('a2');
  const realNow = Date.now;
  try {
    Date.now = () => realNow() + 10 * 60_000;
    assert.equal(am.getActiveAccount().name, 'a2');
  } finally { Date.now = realNow; }
  am.setPriority('a1', 0);
  assert.equal(am.getActiveAccount().name, 'a2');
  assert.equal(am.applyStartupPriority(), false);
  assert.equal(am.getActiveAccount().name, 'a2');
});

for (const [why, spoil, expect] of [
  ['the switch threshold', am => am.updateQuota(2, {
    'anthropic-ratelimit-unified-5h-utilization': '0.99',
    'anthropic-ratelimit-unified-5h-reset': String(Math.floor((Date.now() + HOUR) / 1000)),
  }), /released: at the switch threshold/],
  ['a throttle', am => am.markRateLimited(am.accounts[2], 60), /released: throttled/],
  ['disable', am => am.setEnabled('a2', false), /released: disabled/],
  ['an error park', am => am.markAuthenticationError(am.accounts[2], 'auth-revoked', Date.now(), false), /released: error/],
  ['removal', am => am.removeAccount(2), /released: removed/],
]) {
  test(`release on ${why}: back to the automatic order, one log line`, () => {
    const am = measured(3);
    am.useAccount('a2');
    const lines = logsOf(() => { spoil(am); am.getActiveAccount(); am.getActiveAccount(); });
    const released = lines.filter(l => l.includes('Manual account "a2" released'));
    assert.equal(released.length, 1, lines.join('\n'));
    assert.match(released[0], expect);
    assert.equal(am.getActiveAccount().name, 'a0', 'auto: the order picks again');
    assert.equal(am.getStatus({ includeIdentity: true }).manualAccount, null);
  });
}

test('not released: the pick at its cap spills overflow by the order; a model it cannot take; a non-exhaustion failover', async () => {
  const am = measured(3, { cap: 1 });
  am.useAccount('a2');
  const first = await am.acquireAccount(null, 0, null, {});
  assert.equal(first.name, 'a2');
  const spill = await am.acquireAccount(null, 0, null, {});
  assert.equal(spill.name, 'a0', 'overflow follows the automatic order');
  am.releaseAccount(first); am.releaseAccount(spill);
  assert.equal(am.getActiveAccount().name, 'a2');
  // One model a2 is not granted: that request goes elsewhere, the pick stays.
  am.markModelUnsupported(am.accounts[2], 'claude-mythos-5-2', HOUR);
  assert.equal(am.getActiveAccount(null, 'claude-mythos-5-2').name, 'a0');
  assert.equal(am.getActiveAccount().name, 'a2');
  // A per-request failover (non-exhaustion 429: the account is excluded for this request only).
  assert.equal(am.getActiveAccount(new Set([am.accounts[2]])).name, 'a0');
  assert.equal(am.getActiveAccount().name, 'a2');
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'a2', n: 3 });
});

test('another account at its cap or excluded for one request: a new request still goes to the pick (audit atp9041 #1)', async () => {
  const am = measured(3, { cap: 1 });
  am.useAccount('a2');
  const first = await am.acquireAccount(null, 0, null, {});
  const spill = await am.acquireAccount(null, 0, null, {});
  assert.deepEqual([first.name, spill.name], ['a2', 'a0']);
  am.releaseAccount(first); // a2 free again, a0 still holds the spilled request (capped)
  const next = await am.acquireAccount(null, 0, null, {});
  assert.equal(next.name, 'a2', 'the pick has a free slot: it serves, not the order');
  am.releaseAccount(next); am.releaseAccount(spill);
  // A per-request exclusion of another account (its non-exhaustion 429) does not divert from the pick.
  assert.equal(am.getActiveAccount(new Set([am.accounts[0]])).name, 'a2');
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'a2', n: 3 });
});

test('a recovery rotation away from another account keeps the pick; away from the pick releases it (audit atp9041 #3)', () => {
  const am = measured(3);
  am.useAccount('a2');
  const r = am.rotateActiveAccount(null, true, 'uuid-0');
  assert.deepEqual([r.rotated, r.currentAccount], [true, 'a2']);
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'a2', n: 3 });
  const lines = logsOf(() => am.rotateActiveAccount(null, true, 'uuid-2'));
  assert.match(lines.join('\n'), /Manual account "a2" released: recovery rotation/);
  assert.equal(am.getStatus({ includeIdentity: true }).manualAccount, null);
});

test('auto: released at once and the order picks; without a pick it says so; another pick moves it', () => {
  const am = measured(3);
  assert.equal(am.releaseManual(), null, 'nothing to release');
  am.useAccount('a2');
  am.useAccount('a1');
  assert.equal(am.getActiveAccount().name, 'a1');
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'a1', n: 2 });
  const lines = logsOf(() => assert.equal(am.releaseManual()?.name, 'a1'));
  assert.match(lines.join('\n'), /Manual account "a1" released: auto requested/);
  assert.equal(am.currentIndex, 0, 'the order picked a0 at once');
  assert.equal(am.getActiveAccount().name, 'a0');
});

test('use refuses an account that cannot serve now and changes nothing', () => {
  const am = measured(3);
  am.setEnabled('a1', false);
  am.markRateLimited(am.accounts[2], 60);
  assert.deepEqual([am.useAccount('a1').reason, am.useAccount('a2').reason, am.useAccount('nope').reason],
    ['disabled', 'throttled', 'removed']);
  am.updateQuota(0, { 'anthropic-ratelimit-unified-7d-utilization': '0.99' });
  assert.equal(am.useAccount('a0').reason, 'limit');
  assert.equal(am.getStatus({ includeIdentity: true }).manualAccount, null);
});

test('restart: the snapshot carries the pick and restores it; one that cannot serve any more is dropped quietly', () => {
  const am = measured(3);
  am.useAccount('a2');
  const saved = am.exportManual();
  assert.deepEqual(saved, { name: 'a2', accountUuid: 'uuid-2' });
  const next = measured(3);
  next.restoreManual(saved);
  assert.equal(next.getActiveAccount().name, 'a2');
  assert.deepEqual(next.getStatus({ includeIdentity: true }).manualAccount, { name: 'a2', n: 3 });
  const spoiled = measured(3);
  spoiled.setEnabled('a2', false);
  const lines = logsOf(() => spoiled.restoreManual(saved));
  assert.deepEqual(lines, []);
  assert.equal(spoiled.getStatus({ includeIdentity: true }).manualAccount, null);
  // A replaced account (same name, another uuid) is not the one that was picked.
  const replaced = measured(3, { extra: i => (i === 2 ? { accountUuid: 'other' } : {}) });
  replaced.restoreManual(saved);
  assert.equal(replaced.getStatus({ includeIdentity: true }).manualAccount, null);
  assert.equal(measured(3).exportManual(), null);
});

test('connection affinity: a live connection moves to the pick once (Claude, agy); grok keeps its sessions', async () => {
  const am = measured(3);
  const key = {};
  const first = await am.acquireAccount(null, 0, null, key); am.releaseAccount(first);
  assert.equal(first.name, 'a0');
  am.useAccount('a2'); // behind a0 in the order — only the pick makes it the primary
  const lines = [];
  const orig = console.log;
  console.log = (...p) => lines.push(p.join(' '));
  let moved; let stays;
  try {
    moved = await am.acquireAccount(null, 0, null, key); am.releaseAccount(moved);
    stays = await am.acquireAccount(null, 0, null, key); am.releaseAccount(stays);
  } finally { console.log = orig; }
  assert.equal(moved.name, 'a2');
  assert.equal(stays.name, 'a2');
  assert.equal(lines.filter(l => /Connection moved from "a0" to "a2"/.test(l)).length, 1, lines.join('\n'));

  const agy = new AccountManager(makeAccounts(2, () => ({ provider: 'agy' })), 0.98, 0, 20);
  const agySession = {};
  const agyHome = await agy.acquireAccount(null, 0, null, agySession); agy.releaseAccount(agyHome);
  const agyOther = agy.accounts.find(a => a !== agyHome);
  assert.equal(agy.useAccount(agyOther).ok, true);
  const agyMoved = await agy.acquireAccount(null, 0, null, agySession); agy.releaseAccount(agyMoved);
  assert.equal(agyMoved, agyOther, 'a live agy session moves to the manual pick like Claude');

  const grok = new AccountManager(makeAccounts(2, () => ({ provider: 'grok' })), 0.98, 0, 8);
  const session = {};
  const home = await grok.acquireAccount(null, 0, null, session); grok.releaseAccount(home);
  const other = grok.accounts.find(a => a !== home);
  assert.equal(grok.useAccount(other).ok, true);
  const again = await grok.acquireAccount(null, 0, null, session); grok.releaseAccount(again);
  assert.equal(again, home, 'a live grok session keeps its account');
  const fresh = await grok.acquireAccount(null, 0, null, {}); grok.releaseAccount(fresh);
  assert.equal(fresh, other, 'a new grok session goes to the pick');
});

test('codex (one account at a time): the pick is served once the previous account drains', async () => {
  const am = measured(2, { extra: () => ({ provider: 'codex' }) });
  am.singleActiveAccount = true;
  const busy = await am.acquireAccount(null, 0);
  assert.equal(busy.name, 'a0');
  am.useAccount('a1');
  am.releaseAccount(busy);
  const next = await am.acquireAccount(null, 0);
  assert.equal(next.name, 'a1');
  am.releaseAccount(next);
  assert.deepEqual(am.getStatus({ includeIdentity: true }).manualAccount, { name: 'a1', n: 2 });
});

test('the TUI view reads the pick without sweeping or logging', () => {
  const am = measured(2);
  am.useAccount('a1');
  assert.equal(am.manualView(), am.accounts[1]);
  am.accounts[1].enabled = false; // as a view sees it, before any check runs
  const lines = logsOf(() => assert.equal(am.manualView(), null));
  assert.deepEqual(lines, []);
});
