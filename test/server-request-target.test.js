import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer, isOriginFormTarget } from '../src/server.js';

// A request target that does not start with "/" ("OPTIONS *", "GET *x/", an
// absolute-form "GET http://h/") used to be glued onto the upstream base, fail
// in fetch with ERR_INVALID_URL, and park every account as `send-failed` one
// failover at a time. The worker refuses such a target before any account is
// touched, and a URL fetch cannot build is never blamed on an account.

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

function apiKeyAccounts(n) {
  return Array.from({ length: n }, (_, i) => ({ name: `acct-${i}`, type: 'apikey', apiKey: `key-${i}` }));
}

function recordingUpstream(seen) {
  return http.createServer((req, res) => {
    seen.push(req.url);
    req.resume();
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{"ok":true}');
    });
  });
}

// Puts the request line on the wire verbatim (http.request would refuse "*").
function rawRequestLine(port, line) {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, '127.0.0.1', () => {
      socket.write(`${line}\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n`);
    });
    const chunks = [];
    socket.on('data', c => chunks.push(c));
    socket.on('end', () => resolve(Buffer.concat(chunks).toString()));
    socket.on('error', reject);
  });
}

async function startPool(t, provider, upstreamUrl = null) {
  const seen = [];
  const upstream = recordingUpstream(seen);
  const upstreamPort = await listen(upstream);
  t.after(() => new Promise(r => upstream.close(r)));
  const base = upstreamUrl || `http://127.0.0.1:${upstreamPort}`;
  const am = new AccountManager(apiKeyAccounts(3), 0.98);
  const proxy = createProxyServer(am, {
    ...(provider === 'anthropic' ? {} : { provider }),
    upstream: base,
    ...(provider === 'grok' ? { grokUpstream: base } : {}),
    activeWarmup: false,
    maxRetries: 5,
  });
  const port = await listen(proxy);
  t.after(() => new Promise(r => proxy.close(r)));
  return { am, port, seen };
}

const statuses = am => am.accounts.map(a => (a.errorReason ? `${a.status}/${a.errorReason}` : a.status)).join(',');

for (const provider of ['anthropic', 'codex', 'grok']) {
  for (const line of ['OPTIONS * HTTP/1.1', 'GET *x/ HTTP/1.1', 'GET http://127.0.0.1/v1/models HTTP/1.1']) {
    test(`${provider}: "${line}" is refused with 400 and parks no account`, async (t) => {
      const { am, port, seen } = await startPool(t, provider);
      const reply = await rawRequestLine(port, line);
      assert.match(reply, /^HTTP\/1\.1 400 /, reply.split('\r\n')[0]);
      assert.equal(statuses(am), 'active,active,active');
      assert.equal(seen.length, 0, 'nothing reaches the upstream');

      const next = await fetch(`http://127.0.0.1:${port}/v1/models`);
      assert.equal(next.status, 200, 'the pool keeps serving');
      assert.equal(statuses(am), 'active,active,active');
    });
  }
}

test('a URL fetch cannot build is not blamed on an account', async (t) => {
  // An upstream setting carrying credentials makes fetch refuse every request
  // before dispatch, whatever the account — so no account may be parked for it.
  const { am, port } = await startPool(t, 'anthropic', 'http://user:pass@127.0.0.1:9');
  const res = await fetch(`http://127.0.0.1:${port}/v1/models`);
  assert.equal(res.status, 502);
  await res.arrayBuffer();
  assert.equal(statuses(am), 'active,active,active');
});

test('isOriginFormTarget keeps the apiCommand rule', () => {
  for (const ok of ['/', '/v1/messages', '/v1/models?x=1', '/teamclaude/status']) assert.equal(isOriginFormTarget(ok), true, ok);
  for (const bad of ['*', '*x/', '', 'http://h/', '//evil/', 'v1/messages', null, undefined]) {
    assert.equal(isOriginFormTarget(bad), false, String(bad));
  }
});
