// Parked (status 'error') accounts and the overflow queue (tp-fix-accounts,
// 2026-11-29 audit). The rule under test: an error park is never healed by
// time (a reset rollover, a throttle window running out) and a throttle write
// never replaces it; the events that DO make an account usable again wake the
// overflow queue.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { AccountManager } from '../src/account-manager.js';

const HOUR = 3600_000;
const ENDED = {
  status: 'ended',
  recordedAt: '2026-11-01T00:00:00.000Z',
  endsAt: '2026-11-20T00:00:00.000Z',
  endedAt: '2026-11-21T00:00:00.000Z',
  evidence: 'auth-failure-after-cancellation',
};

function oauth(name, extra = {}) {
  return {
    name,
    type: 'oauth',
    accountUuid: `uuid-${name}`,
    accessToken: `tok-${name}`,
    refreshToken: `r-${name}`,
    expiresAt: Date.now() + HOUR,
    ...extra,
  };
}

function spendSession(account, resetInMs) {
  account.quota.unified5h = 0.99;
  account.quota.unified5hReset = Date.now() + resetInMs;
}

for (const reason of ['auth-revoked', 'refresh-failed']) {
  test(`fleet-wide block does not revive a ${reason} park through its old reset time`, () => {
    const am = new AccountManager([oauth('lt-1'), oauth('lt-2')], 0.98, 0);
    const [a, b] = am.accounts;
    // lt-1's last 5h reset lies in the past (it was parked before the rollover,
    // so _isNearQuota never swept it); lt-2 is at the limit.
    a.quota.unified5h = 0.5;
    a.quota.unified5hReset = Date.now() - 60_000;
    am.markAuthenticationError(a, reason);
    spendSession(b, HOUR);

    assert.equal(am.getActiveAccount(), null, 'every account blocked → null (429), never the parked one');
    assert.equal(a.status, 'error');
    assert.equal(a.errorReason, reason);
  });
}

test('the soonest reset of a non-parked account is still recovered', () => {
  const am = new AccountManager([oauth('lt-1'), oauth('lt-2')], 0.98, 0);
  const [a, b] = am.accounts;
  am.markAuthenticationError(a, 'auth-revoked');
  a.quota.unified5hReset = Date.now() - 120_000;
  b.status = 'throttled';
  b.rateLimitedUntil = Date.now() - 1;
  b.quota.unified5h = 0.99;
  b.quota.unified5hReset = Date.now() - 60_000;
  am.currentIndex = a.index;
  am.lastEvalAt = 0;
  const picked = am.getActiveAccount();
  assert.equal(picked, b);
  assert.equal(a.status, 'error');
});

test('a throttle write does not replace an error park (in-flight 429 after a 401)', () => {
  const am = new AccountManager([oauth('lt-1'), oauth('lt-2')], 0.98, 0);
  const [a] = am.accounts;
  am.markAuthenticationError(a, 'auth-revoked');
  am.markRateLimited(a, 0.001);
  assert.equal(a.status, 'error');
  assert.equal(a.errorReason, 'auth-revoked');
  assert.equal(am._isAvailable(a), false, 'the park outlives any throttle window');
  assert.equal(a.status, 'error');
});

test('a restored throttle does not replace a subscription-ended park', () => {
  const ended = {
    provider: 'codex',
    subscriptionCancellation: ENDED,
  };
  const am = new AccountManager([oauth('c-1', ended), oauth('c-2', { provider: 'codex' })], 0.98, 0);
  const [a] = am.accounts;
  assert.equal(a.status, 'error');
  assert.equal(a.errorReason, 'subscription-ended');
  am.importQuotaState([{ accountUuid: a.accountUuid, name: a.name, rateLimitedUntil: Date.now() + 50 }]);
  assert.equal(a.status, 'error');
  a.rateLimitedUntil = Date.now() - 1;
  assert.equal(am._isAvailable(a), false);
  assert.equal(a.status, 'error');
});

test('a restored throttle still throttles an active account', () => {
  const am = new AccountManager([oauth('lt-1')], 0.98, 0);
  const [a] = am.accounts;
  const until = Date.now() + HOUR;
  am.importQuotaState([{ accountUuid: a.accountUuid, name: a.name, rateLimitedUntil: until }]);
  assert.equal(a.status, 'throttled');
  assert.equal(a.rateLimitedUntil, until);
});

function queueBehindFullAccount(am, full) {
  full.inflight = full.maxConcurrent;
  const started = performance.now();
  const waiter = am.acquireAccount(null, 2_000).then(account => ({ account, ms: performance.now() - started }));
  assert.equal(am._waiters.length, 1, 'the request is queued behind the full account');
  return waiter;
}

test('re-imported credentials healing a park wake the overflow queue', async () => {
  const am = new AccountManager([oauth('lt-1'), oauth('lt-2')], 0.98, 0, 1);
  const [a, b] = am.accounts;
  am.markAuthenticationError(a, 'auth-revoked');
  const waiter = queueBehindFullAccount(am, b);
  am.updateAccountTokens(a, { accessToken: 'tok-new', refreshToken: 'r-new', expiresAt: Date.now() + HOUR }, false);
  const { account, ms } = await waiter;
  assert.equal(account, a, 'the healed account serves the waiter');
  assert.ok(ms < 1_000, `served at once, not at the queue timeout (${ms} ms)`);
});

async function tokenEndpoint() {
  const server = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ access_token: 'ya29.new', expires_in: 3599 }));
    });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return { server, url: `http://127.0.0.1:${server.address().port}/token` };
}

function agy(name) {
  return oauth(name, { provider: 'agy', expiresAt: Date.now() - 1000 });
}

test('a successful refresh healing a refresh-failed park wakes the overflow queue', async () => {
  const { server, url } = await tokenEndpoint();
  try {
    const am = new AccountManager([agy('a'), oauth('b', { provider: 'agy' })], 0.98, 0, 1);
    am.agyOAuth = { clientId: 'fake-client', clientSecret: 'fake-secret', tokenUrl: url };
    const [a, b] = am.accounts;
    am.markAuthenticationError(a, 'refresh-failed');
    const waiter = queueBehindFullAccount(am, b);
    await am.ensureTokenFresh(a);
    assert.equal(a.status, 'active');
    const { account, ms } = await waiter;
    assert.equal(account, a);
    assert.ok(ms < 1_000, `served at once, not at the queue timeout (${ms} ms)`);
  } finally {
    server.close();
  }
});

test('removing the account a waiter was pinned to settles the waiter at once', async () => {
  const am = new AccountManager([oauth('lt-1'), oauth('lt-2')], 0.98, 0, 1);
  const [a] = am.accounts;
  a.inflight = a.maxConcurrent;
  const started = performance.now();
  const waiter = am.acquireAccount(null, 2_000, null, null, null, a.accountUuid)
    .then(account => ({ account, ms: performance.now() - started }));
  assert.equal(am._waiters.length, 1);
  am.removeAccount(a.index);
  const { account, ms } = await waiter;
  assert.equal(account, null);
  assert.ok(ms < 1_000, `settled at once, not at the queue timeout (${ms} ms)`);
  assert.equal(am._waiters.length, 0);
});

test('a refreshed token is not held behind its config write', async () => {
  const { server, url } = await tokenEndpoint();
  try {
    const am = new AccountManager([agy('a')], 0.98, 0);
    am.agyOAuth = { clientId: 'fake-client', clientSecret: 'fake-secret', tokenUrl: url };
    const calls = [];
    am.onTokenRefresh((index, tokens, previous) => {
      calls.push({ index, tokens, previous });
      return new Promise(() => {}); // a config lock that never frees
    });
    const done = am.ensureTokenFresh(am.accounts[0]).then(() => 'resolved');
    const outcome = await Promise.race([done, new Promise(resolve => setTimeout(resolve, 1_000, 'held'))]);
    assert.equal(outcome, 'resolved');
    assert.equal(am.accounts[0].credential, 'ya29.new');
    assert.equal(calls.length, 1, 'the write is still started, with the same arguments');
    assert.equal(calls[0].index, 0);
    assert.equal(calls[0].tokens.accessToken, 'ya29.new');
    assert.equal(calls[0].previous.accessToken, 'tok-a');
  } finally {
    server.close();
  }
});

test('a failing config write is logged, never read as a failed refresh', async () => {
  const { server, url } = await tokenEndpoint();
  const errors = [];
  const origError = console.error;
  console.error = (...args) => { errors.push(args.join(' ')); };
  try {
    const am = new AccountManager([agy('a')], 0.98, 0);
    am.agyOAuth = { clientId: 'fake-client', clientSecret: 'fake-secret', tokenUrl: url };
    am.onTokenRefresh(() => Promise.reject(new Error('disk full')));
    await am.ensureTokenFresh(am.accounts[0]);
    await new Promise(resolve => setImmediate(resolve));
    const a = am.accounts[0];
    assert.equal(a.status, 'active');
    assert.equal(a._refreshRetryAt, undefined, 'no refresh-failure backoff for a save failure');
    assert.ok(errors.some(line => line.includes('disk full') && !line.includes('Token refresh failed')),
      `save failure logged as such: ${JSON.stringify(errors)}`);
  } finally {
    console.error = origError;
    server.close();
  }
});

test('constructor and addAccount build the same live account', () => {
  const shapes = [
    oauth('o', { priority: 2, enabled: false, maxConcurrent: 4 }),
    { name: 'k', type: 'apikey', apiKey: 'sk-test' },
    oauth('g', { provider: 'agy', projectId: 'p-1' }),
    oauth('x', { provider: 'grok', email: 'e', teamId: 't' }),
    oauth('cur', { provider: 'cursor' }),
    oauth('cx', { provider: 'codex', subscriptionCancellation: ENDED }),
    oauth('org', { subscriptionDisabled: true }),
  ];
  const built = new AccountManager(shapes, 0.98, 0, 5).accounts;
  const added = new AccountManager([], 0.98, 0, 5);
  for (const shape of shapes) added.addAccount(shape);
  const plain = account => JSON.parse(JSON.stringify({ ...account, unsupportedModels: [...account.unsupportedModels] }));
  assert.deepEqual(added.accounts.map(plain), built.map(plain));
});
