// refreshAccessToken / normalizeExpiresAt / isTokenExpiringSoon against a fake
// token endpoint, and the config hooks (anthropicTokenUrl, codexTokenUrl) that
// keep every test off the real platform.claude.com / auth.openai.com.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { refreshAccessToken, normalizeExpiresAt, isTokenExpiringSoon } from '../src/oauth.js';
import { AccountManager } from '../src/account-manager.js';

const HOUR = 3600_000;

/** Fake token endpoint: `answers` is consumed one per request (the last one repeats). */
async function tokenEndpoint(answers) {
  const requests = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', chunk => { body += chunk; });
    req.on('end', () => {
      requests.push({ method: req.method, path: req.url, contentType: req.headers['content-type'], body: JSON.parse(body || '{}') });
      const answer = answers[Math.min(requests.length - 1, answers.length - 1)];
      res.writeHead(answer.status ?? 200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(answer.body ?? {}));
    });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return {
    requests,
    url: `http://127.0.0.1:${server.address().port}/v1/oauth/token`,
    close: () => new Promise(resolve => server.close(resolve)),
  };
}

test('refreshAccessToken posts the refresh grant and reads expires_at in seconds as milliseconds', async () => {
  const endpoint = await tokenEndpoint([{ body: { access_token: 'at-new', refresh_token: 'rt-new', expires_at: 1_900_000_000 } }]);
  try {
    const tokens = await refreshAccessToken('rt-old', endpoint.url);
    assert.deepEqual(tokens, { accessToken: 'at-new', refreshToken: 'rt-new', expiresAt: 1_900_000_000_000 });
    assert.equal(endpoint.requests.length, 1);
    assert.equal(endpoint.requests[0].method, 'POST');
    assert.equal(endpoint.requests[0].contentType, 'application/json');
    assert.equal(endpoint.requests[0].body.grant_type, 'refresh_token');
    assert.equal(endpoint.requests[0].body.refresh_token, 'rt-old');
    assert.equal(typeof endpoint.requests[0].body.client_id, 'string');
  } finally {
    await endpoint.close();
  }
});

test('refreshAccessToken keeps the old refresh token when none comes back; expires_in fills a missing expires_at', async () => {
  const endpoint = await tokenEndpoint([{ body: { access_token: 'at-new', expires_in: 7200 } }]);
  try {
    const before = Date.now();
    const tokens = await refreshAccessToken('rt-old', endpoint.url);
    assert.equal(tokens.refreshToken, 'rt-old');
    assert.ok(tokens.expiresAt >= before + 7200_000 && tokens.expiresAt <= Date.now() + 7200_000);
  } finally {
    await endpoint.close();
  }
});

test('refreshAccessToken retries a 5xx and returns the later success', async () => {
  const endpoint = await tokenEndpoint([
    { status: 503, body: { error: 'unavailable' } },
    { body: { access_token: 'at-new', expires_in: 3600 } },
  ]);
  try {
    const tokens = await refreshAccessToken('rt-old', endpoint.url);
    assert.equal(tokens.accessToken, 'at-new');
    assert.equal(endpoint.requests.length, 2);
  } finally {
    await endpoint.close();
  }
});

test('refreshAccessToken does not retry a 4xx: invalid_grant throws once with the status', async () => {
  const endpoint = await tokenEndpoint([{ status: 400, body: { error: 'invalid_grant' } }]);
  try {
    await assert.rejects(refreshAccessToken('rt-old', endpoint.url), /Token refresh failed \(400\).*invalid_grant/);
    assert.equal(endpoint.requests.length, 1);
  } finally {
    await endpoint.close();
  }
});

test('refreshAccessToken gives up after three 5xx answers', async () => {
  const endpoint = await tokenEndpoint([{ status: 502, body: { error: 'bad gateway' } }]);
  try {
    await assert.rejects(refreshAccessToken('rt-old', endpoint.url), /Token refresh failed \(502\)/);
    assert.equal(endpoint.requests.length, 3);
  } finally {
    await endpoint.close();
  }
});

test('normalizeExpiresAt: seconds become milliseconds, milliseconds and empty values pass through', () => {
  assert.equal(normalizeExpiresAt(1_798_000_000), 1_798_000_000_000);
  assert.equal(normalizeExpiresAt(1_798_000_000_000), 1_798_000_000_000);
  assert.equal(normalizeExpiresAt(999_999_999_999), 999_999_999_999_000, 'just under 1e12 still reads as seconds');
  assert.equal(normalizeExpiresAt(1e12), 1e12);
  assert.equal(normalizeExpiresAt(0), 0);
  assert.equal(normalizeExpiresAt(null), null);
  assert.equal(normalizeExpiresAt(undefined), undefined);
});

test('isTokenExpiringSoon: within the 5-minute default, in either unit; no expiry never expires', () => {
  const now = Date.now();
  assert.equal(isTokenExpiringSoon(now + 4 * 60_000), true);
  assert.equal(isTokenExpiringSoon(now + 6 * 60_000), false);
  assert.equal(isTokenExpiringSoon(now - 1000), true);
  assert.equal(isTokenExpiringSoon(Math.floor((now + 4 * 60_000) / 1000)), true, 'seconds');
  assert.equal(isTokenExpiringSoon(Math.floor((now + HOUR) / 1000)), false, 'seconds');
  assert.equal(isTokenExpiringSoon(now + 20 * 60_000, 30 * 60_000), true, 'custom threshold');
  assert.equal(isTokenExpiringSoon(null), false);
  assert.equal(isTokenExpiringSoon(0), false);
});

test('revokeCodexRefreshToken: posts the token, never throws on an HTTP error, skips an empty token', async () => {
  const { revokeCodexRefreshToken } = await import('../src/codex.js');
  assert.deepEqual(await revokeCodexRefreshToken('', 'http://127.0.0.1:9/never'), { ok: false, skipped: true, status: 0, message: 'no refresh token' });
  const ok = await tokenEndpoint([{ body: {} }]);
  const refused = await tokenEndpoint([{ status: 400, body: { error: { message: 'token already revoked' } } }]);
  try {
    assert.deepEqual(await revokeCodexRefreshToken('rt-old', ok.url), { ok: true, skipped: false, status: 200, message: '{}' });
    assert.deepEqual(ok.requests[0].body.token, 'rt-old');
    assert.equal(ok.requests[0].body.token_type_hint, 'refresh_token');
    assert.deepEqual(await revokeCodexRefreshToken('rt-old', refused.url), { ok: false, skipped: false, status: 400, message: 'token already revoked' });
  } finally {
    await ok.close();
    await refused.close();
  }
});

test('the account manager refreshes Anthropic and Codex accounts at the configured token endpoints', async () => {
  const anthropic = await tokenEndpoint([{ body: { access_token: 'claude-new', expires_in: 3600 } }]);
  const codex = await tokenEndpoint([{ body: { access_token: 'codex-new', expires_in: 3600 } }]);
  try {
    const manager = new AccountManager([
      { name: 'claude', type: 'oauth', accessToken: 'a', refreshToken: 'rt-claude', expiresAt: Date.now() - 1000 },
      { name: 'codex', type: 'oauth', provider: 'codex', accessToken: 'c', refreshToken: 'rt-codex', expiresAt: Date.now() - 1000 },
    ], 0.98, 0);
    manager.anthropicTokenUrl = anthropic.url; // what serverCommand sets from config.anthropicTokenUrl
    manager.codexTokenUrl = codex.url;         // … and config.codexTokenUrl
    await manager.ensureTokenFresh(0);
    await manager.ensureTokenFresh(1);
    assert.equal(manager.accounts[0].credential, 'claude-new');
    assert.equal(manager.accounts[1].credential, 'codex-new');
    assert.deepEqual(anthropic.requests.map(r => r.body.refresh_token), ['rt-claude']);
    assert.deepEqual(codex.requests.map(r => r.body.refresh_token), ['rt-codex']);
  } finally {
    await anthropic.close();
    await codex.close();
  }
});
