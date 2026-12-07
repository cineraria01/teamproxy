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
function agyGroups({ weekly = 0.5, fiveHour = 0.1, weeklyReset = Date.now() + 100 * HOUR } = {}) {
  const window = (utilization, reset) => ({ utilization, reset });
  return {
    gemini: {
      fiveHour: window(fiveHour, Date.now() + 3 * HOUR),
      weekly: window(weekly, weeklyReset),
    },
    '3p': {
      fiveHour: window(0, Date.now() + 2 * HOUR),
      weekly: window(0, Date.now() + 90 * HOUR),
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
