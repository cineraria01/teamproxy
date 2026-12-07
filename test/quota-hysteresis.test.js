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

test('a 429 already explained by a spent window does not pin the windows still under the line', () => {
  const now = Date.now();
  const sec = ms => String(Math.floor(ms / 1000));
  const manager = new AccountManager([account('c')], 0.99, 0);
  const [a] = manager.accounts;
  manager.updateQuota(a, {
    'anthropic-ratelimit-unified-status': 'rejected',
    'anthropic-ratelimit-unified-5h-utilization': '1',
    'anthropic-ratelimit-unified-5h-reset': sec(now + 2 * HOUR),
    'anthropic-ratelimit-unified-7d-utilization': '0.985',
    'anthropic-ratelimit-unified-7d-reset': sec(now + 120 * HOUR),
  }, { status: 429 });
  assert.equal(manager.latchNearQuota(a, 'claude-sonnet-4-5'), false);
  assert.equal(a.quota.unified7d, 0.985);
  a.quota.unified5hReset = Date.now() - 1;
  assert.equal(manager._isAvailable(a, 'claude-sonnet-4-5'), true, 'after the 5h reset the weekly window is still under the line');

  const model = new AccountManager([account('m')], 0.99, 0);
  const [b] = model.accounts;
  model.updateQuota(b, {
    'anthropic-ratelimit-unified-7d-utilization': '0.985',
    'anthropic-ratelimit-unified-7d-reset': sec(now + 120 * HOUR),
    'anthropic-ratelimit-unified-7d_oi-utilization': '1',
    'anthropic-ratelimit-unified-7d_oi-reset': sec(now + 120 * HOUR),
  }, { status: 429 });
  assert.equal(model._isAvailable(b, 'claude-sonnet-4-5'), true);
  assert.equal(model.latchNearQuota(b, 'claude-fable-5'), false);
  assert.equal(b.quota.unified7d, 0.985);
  assert.equal(model._isAvailable(b, 'claude-sonnet-4-5'), true, 'a spent Fable window does not take Sonnet');
  assert.equal(model.isExhausted(b), false);
});

test('a 429 pins only the model window of the request, and only the sooner unified window', () => {
  const now = Date.now();
  const sec = ms => String(Math.floor(ms / 1000));
  const headers = {
    'anthropic-ratelimit-unified-5h-utilization': '0.985',
    'anthropic-ratelimit-unified-5h-reset': sec(now + 2 * HOUR),
    'anthropic-ratelimit-unified-7d-utilization': '0.985',
    'anthropic-ratelimit-unified-7d-reset': sec(now + 120 * HOUR),
    'anthropic-ratelimit-unified-7d_oi-utilization': '0.985',
    'anthropic-ratelimit-unified-7d_oi-reset': sec(now + 120 * HOUR),
  };
  const sonnet = new AccountManager([account('s')], 0.99, 0);
  const [s] = sonnet.accounts;
  sonnet.updateQuota(s, headers, { status: 429 });
  assert.equal(sonnet.latchNearQuota(s, 'claude-sonnet-4-5'), true);
  assert.equal(s.quota.unified5h, 0.99, 'the sooner 5h window is the one pinned');
  assert.equal(s.quota.unified7d, 0.985);
  assert.equal(s.quota.modelWeekly['7d_oi'].utilization, 0.985, 'Sonnet does not pin the Fable window');

  const fable = new AccountManager([account('f')], 0.99, 0);
  const [f] = fable.accounts;
  fable.updateQuota(f, headers, { status: 429 });
  assert.equal(fable.latchNearQuota(f, 'claude-fable-5'), true);
  assert.equal(f.quota.unified5h, 0.99);
  assert.equal(f.quota.unified7d, 0.985);
  assert.equal(f.quota.modelWeekly['7d_oi'].utilization, 0.99, 'only the request model window is pinned');
  assert.equal(fable._isAvailable(f, 'claude-sonnet-4-5'), false, 'the pinned 5h window is an account limit');
});

test('a Codex account is not latched', () => {
  const manager = new AccountManager([account('x', 'codex')], 0.99, 0);
  const [a] = manager.accounts;
  a.quota.unified7d = 0.985;
  a.quota.unified7dReset = Date.now() + 100 * HOUR;
  assert.equal(manager.latchNearQuota(a, 'gpt-5'), false);
  assert.equal(a.quota.unified7d, 0.985);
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
