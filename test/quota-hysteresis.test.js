import { test } from 'node:test';
import assert from 'node:assert/strict';
import { AccountManager, QUOTA_RELEASE_MARGIN } from '../src/account-manager.js';

const HOUR = 60 * 60 * 1000;

function account(name, provider = 'anthropic') {
  return {
    name,
    provider,
    type: 'oauth',
    accountUuid: `uuid-${name}`,
    accessToken: `tok-${name}`,
    refreshToken: `refresh-${name}`,
    expiresAt: Date.now() + HOUR,
  };
}

// 1 - utilization, the remainingFraction a quota summary carries.
function agyGroups({
  weekly = 0.5,
  fiveHour = 0.1,
  weeklyReset = Date.now() + 100 * HOUR,
  fiveHourReset = Date.now() + 3 * HOUR,
  pWeekly = 0,
  pWeeklyReset = Date.now() + 90 * HOUR,
} = {}) {
  const window = (utilization, reset) => ({ utilization, reset });
  return {
    gemini: {
      fiveHour: window(fiveHour, fiveHourReset),
      weekly: window(weekly, weeklyReset),
    },
    '3p': {
      fiveHour: window(0, Date.now() + 2 * HOUR),
      weekly: window(pWeekly, pWeeklyReset),
    },
  };
}

function claude7d(utilization, resetSec) {
  return {
    'anthropic-ratelimit-unified-7d-utilization': String(utilization),
    'anthropic-ratelimit-unified-7d-reset': String(resetSec),
  };
}

test('an agy weekly window that crosses the threshold stays limited through a sub-point dip', () => {
  const manager = new AccountManager([account('a', 'agy')], 0.99, 0);
  const [a] = manager.accounts;
  const weeklyReset = Date.now() + 100 * HOUR;
  const gemini = () => manager._isAvailable(a, 'gemini-2.5-pro');

  manager.updateAgyQuota(a, agyGroups({ weekly: 0.9903, weeklyReset }));
  assert.equal(gemini(), false, '0.9903 is at the limit');
  assert.equal(manager.getStatus().accounts[0].usable, false);

  manager.updateAgyQuota(a, agyGroups({ weekly: 0.989, weeklyReset }));
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, 0.9903, 'the dip stays inside the held reading');
  assert.equal(gemini(), false, '0.989 is still the limit');
  assert.equal(manager.isUsableView(a), false);

  const released = manager.switchThreshold - QUOTA_RELEASE_MARGIN - 0.001;
  manager.updateAgyQuota(a, agyGroups({ weekly: released, weeklyReset }));
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, released);
  assert.equal(gemini(), true, 'a reading below the margin is usable again');

  manager.updateAgyQuota(a, agyGroups({ weekly: 0.9903, weeklyReset }));
  a.quota.agyGroups.gemini.weekly.reset = Date.now() - 1000;
  assert.equal(manager.isUsableView(a), true, 'a passed reset is usable before the sweep');
  assert.equal(gemini(), true, 'a passed reset clears the limit');
});

test('a Claude unified 7d window stays limited through the same dip', () => {
  const manager = new AccountManager([account('lt')], 0.99, 0);
  const [a] = manager.accounts;
  const resetSec = Math.floor(Date.now() / 1000) + 7 * 24 * 3600;
  const usable = () => manager.getStatus().accounts[0].usable;

  manager.updateQuota(a, claude7d(0.9903, resetSec), { status: 200 });
  assert.equal(usable(), false, '0.9903 is at the limit');

  manager.updateQuota(a, claude7d(0.989, resetSec), { status: 200 });
  assert.equal(a.quota.unified7d, 0.9903);
  assert.equal(usable(), false, '0.989 is still the limit');
  assert.equal(manager.isUsableView(a), false);

  const released = manager.switchThreshold - QUOTA_RELEASE_MARGIN - 0.001;
  manager.updateQuota(a, claude7d(released, resetSec), { status: 200 });
  assert.equal(a.quota.unified7d, released);
  assert.equal(usable(), true, 'a reading below the margin is usable again');

  manager.updateQuota(a, claude7d(0.9903, resetSec), { status: 200 });
  a.quota.unified7dReset = Date.now() - 1000;
  assert.equal(manager.isUsableView(a), true, 'a passed reset is usable before the sweep');
  assert.equal(manager._isNearQuota(a), false);
  assert.equal(usable(), true, 'a passed reset clears the limit');
});

test('a one-second later reset is the same window, an earlier reset is a new one', () => {
  const manager = new AccountManager([account('a', 'agy')], 0.99, 0);
  const [a] = manager.accounts;
  const weeklyReset = Date.now() + 100 * HOUR;
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.9903, weeklyReset }));
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.989, weeklyReset: weeklyReset + 1000 }));
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, 0.9903, 'a later reset keeps the hold');
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), false);
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.989, weeklyReset: weeklyReset - 1000 }));
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, 0.989, 'an earlier reset is a new window');
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), true);
});

test('a model weekly window keeps the same hold', () => {
  const manager = new AccountManager([account('lt')], 0.99, 0);
  const [a] = manager.accounts;
  const resetSec = Math.floor(Date.now() / 1000) + 5 * 24 * 3600;
  const headers = util => ({
    'anthropic-ratelimit-unified-7d_oi-utilization': String(util),
    'anthropic-ratelimit-unified-7d_oi-reset': String(resetSec),
  });
  manager.updateQuota(a, headers(0.9903), { status: 200 });
  manager.updateQuota(a, headers(0.989), { status: 200 });
  assert.equal(a.quota.modelWeekly['7d_oi'].utilization, 0.9903);
  assert.equal(manager._isAvailable(a, 'claude-sonnet-4-5'), true, 'the model window does not block Sonnet');
  assert.equal(manager._isAvailable(a, 'claude-fable-5'), false);
  const released = manager.switchThreshold - QUOTA_RELEASE_MARGIN - 0.001;
  manager.updateQuota(a, headers(released), { status: 200 });
  assert.equal(a.quota.modelWeekly['7d_oi'].utilization, released);
  assert.equal(manager._isAvailable(a, 'claude-fable-5'), true);
});

test('a Fable 429 inside the margin leaves the measured windows and Sonnet usable', () => {
  const now = Date.now();
  const sec = ms => String(Math.floor(ms / 1000));
  const manager = new AccountManager([account('c')], 0.99, 0);
  const [a] = manager.accounts;
  manager.updateQuota(a, {
    'anthropic-ratelimit-unified-5h-utilization': '0.2',
    'anthropic-ratelimit-unified-5h-reset': sec(now + 2 * HOUR),
    'anthropic-ratelimit-unified-7d-utilization': '0.985',
    'anthropic-ratelimit-unified-7d-reset': sec(now + 120 * HOUR),
    'anthropic-ratelimit-unified-7d_oi-utilization': '0.985',
    'anthropic-ratelimit-unified-7d_oi-reset': sec(now + 120 * HOUR),
  }, { status: 429 });
  assert.equal(a.quota.unified7d, 0.985);
  assert.equal(a.quota.modelWeekly['7d_oi'].utilization, 0.985);
  assert.equal(manager._isAvailable(a, 'claude-sonnet-4-5'), true, 'an in-band Fable 429 does not take Sonnet');
  assert.equal(manager.isExhausted(a), false);
});

test('a near-limit agy block follows the fullest window and lifts when that group drops clear', () => {
  const manager = new AccountManager([account('a', 'agy')], 0.99, 0);
  const [a] = manager.accounts;
  const weeklyReset = Date.now() + 120 * HOUR;
  const fiveHourReset = Date.now() + 2 * HOUR;
  manager.updateAgyQuota(a, agyGroups({
    weekly: 0.980, weeklyReset, fiveHour: 0.985, fiveHourReset, pWeekly: 0.2,
  }));
  assert.equal(manager.blockAgyGroupUntilReset(a, 'gemini'), true);
  const until = a.quota.agyGroups.gemini.blockedUntil;
  assert.ok(until >= fiveHourReset - 1000 && until <= fiveHourReset + 1000, 'blocked until the fuller 5h window, not the weekly one');
  assert.equal(a.quota.agyGroups.gemini.blockedReason, 'near');
  assert.equal(a.quota.agyGroups['3p'].blockedUntil, null, 'the other group is not blocked');
  assert.equal(manager._isAvailable(a, 'claude-opus-4-5'), true);
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), false);

  a.quota.agyGroups.gemini.blockedUntil = Date.now() - 1;
  a.quota.agyGroups.gemini.weekly.reset = Date.now() - 1;
  a.quota.agyGroups.gemini.fiveHour.reset = Date.now() - 1;
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), true, 'a passed reset lifts the block');

  manager.updateAgyQuota(a, agyGroups({ weekly: 0.985, weeklyReset }));
  manager.blockAgyGroupUntilReset(a, 'gemini');
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.40, weeklyReset }));
  assert.equal(a.quota.agyGroups.gemini.blockedUntil, null);
  assert.equal(a.quota.agyGroups.gemini.blockedReason, null);
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, 0.40);
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), true, 'a clear drop releases a near-limit block');
});

test('a real agy exhaustion block stays when the summary drops, a near-limit block survives a restart', () => {
  const real = new AccountManager([account('a', 'agy')], 0.99, 0);
  const [a] = real.accounts;
  const weeklyReset = Date.now() + 100 * HOUR;
  real.updateAgyQuota(a, agyGroups({ weekly: 0.985, weeklyReset }));
  real.blockAgyGroup(a, 'gemini', 30 * 60 * 1000);
  real.updateAgyQuota(a, agyGroups({ weekly: 0.40, weeklyReset }));
  assert.ok(a.quota.agyGroups.gemini.blockedUntil > Date.now() + 29 * 60 * 1000);
  assert.notEqual(a.quota.agyGroups.gemini.blockedReason, 'near');
  assert.equal(real._isAvailable(a, 'gemini-2.5-pro'), false);

  const before = new AccountManager([account('b', 'agy')], 0.99, 0);
  const [b] = before.accounts;
  before.updateAgyQuota(b, agyGroups({ weekly: 0.9903, weeklyReset }));
  before.updateAgyQuota(b, agyGroups({ weekly: 0.989, weeklyReset }));
  before.blockAgyGroupUntilReset(b, 'gemini');
  const saved = JSON.parse(JSON.stringify(before.exportQuotaState()));
  const after = new AccountManager([account('b', 'agy')], 0.99, 0);
  after.importQuotaState(saved);
  const restored = after.accounts[0];
  assert.equal(restored.quota.agyGroups.gemini.weekly.utilization, 0.9903);
  assert.equal(restored.quota.agyGroups.gemini.blockedReason, 'near');
  assert.equal(after._isAvailable(restored, 'gemini-2.5-pro'), false);
  after.updateAgyQuota(restored, agyGroups({ weekly: 0.40, weeklyReset }));
  assert.equal(after._isAvailable(restored, 'gemini-2.5-pro'), true);
});

test('an omitted agy fraction does not turn a near-limit block into an exhaustion block', () => {
  const manager = new AccountManager([account('a', 'agy')], 0.99, 0);
  const [a] = manager.accounts;
  const weeklyReset = Date.now() + 100 * HOUR;
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.985, weeklyReset }));
  assert.equal(manager.blockAgyGroupUntilReset(a, 'gemini'), true);
  assert.equal(a.quota.agyGroups.gemini.blockedReason, 'near');

  // A post-429 summary omits remainingFraction (proto3 drops zero). That unknown
  // bucket must not relabel the near-limit block as a real exhaustion.
  manager.updateAgyQuota(a, agyGroups({ weekly: null, weeklyReset }), 'gemini');
  manager.updateAgyQuota(a, agyGroups({ weekly: 0.40, weeklyReset }));
  assert.equal(a.quota.agyGroups.gemini.blockedUntil, null);
  assert.equal(a.quota.agyGroups.gemini.blockedReason, null);
  assert.equal(a.quota.agyGroups.gemini.weekly.utilization, 0.40);
  assert.equal(manager._isAvailable(a, 'gemini-2.5-pro'), true);
});
