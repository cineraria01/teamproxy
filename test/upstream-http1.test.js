import { test } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import http2 from 'node:http2';
import { AccountManager } from '../src/account-manager.js';
import { configureHttp1FetchDispatcher, createProxyServer } from '../src/server.js';
import { listen } from './helpers/ports.js';

// Regression for tp-upstream-h2-single-conn (2026-12-06):
// Node 26's built-in undici (8.x) negotiates HTTP/2 (ALPN "h2") by default and
// multiplexes every upstream request onto a single TCP/TLS connection. When
// that single h2 session breaks, the whole pool fails with ERR_HTTP2_STREAM_ERROR
// regardless of how many accounts are configured. Upstream fetch must stay on
// an HTTP/1.1 keep-alive connection pool (allowH2: false).

function derLen(n) {
  if (n < 0x80) return Buffer.from([n]);
  const bytes = [];
  for (let x = n; x > 0; x >>= 8) bytes.unshift(x & 0xff);
  return Buffer.from([0x80 | bytes.length, ...bytes]);
}
const der = (tag, ...parts) => {
  const body = Buffer.concat(parts);
  return Buffer.concat([Buffer.from([tag]), derLen(body.length), body]);
};
const seq = (...p) => der(0x30, ...p);
const set = (...p) => der(0x31, ...p);
const oid = (...nums) => {
  const out = [nums[0] * 40 + nums[1]];
  for (let i = 2; i < nums.length; i++) {
    let n = nums[i];
    const tmp = [n & 0x7f];
    while ((n >>>= 7) > 0) tmp.unshift((n & 0x7f) | 0x80);
    out.push(...tmp);
  }
  return der(0x06, Buffer.from(out));
};
const asnInt = buf => {
  let b = Buffer.isBuffer(buf) ? buf : Buffer.from([buf]);
  if (b[0] & 0x80) b = Buffer.concat([Buffer.from([0]), b]);
  return der(0x02, b);
};
const bitStr = buf => der(0x03, Buffer.from([0]), buf);
const utcTime = d => der(0x17, Buffer.from(`${d.toISOString().replace(/[-:T]/g, '').slice(2, 14)}Z`));

function makeSelfSignedCert() {
  const { privateKey, publicKey } = crypto.generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
  const spki = publicKey.export({ type: 'spki', format: 'der' });
  const algId = seq(oid(1, 2, 840, 10045, 4, 3, 2)); // ecdsa-with-SHA256
  const name = seq(set(seq(oid(2, 5, 4, 3), der(0x0c, Buffer.from('127.0.0.1')))));
  const now = Date.now();
  const validity = seq(utcTime(new Date(now - 3600_000)), utcTime(new Date(now + 86400_000)));
  const sanExt = seq(oid(2, 5, 29, 17), der(0x04, seq(
    der(0x87, Buffer.from([127, 0, 0, 1])),
    der(0x82, Buffer.from('localhost')),
  )));
  const bcExt = seq(oid(2, 5, 29, 19), der(0x01, Buffer.from([0xff])), der(0x04, seq(der(0x01, Buffer.from([0xff])))));
  const tbs = seq(
    der(0xa0, asnInt(2)),
    asnInt(crypto.randomBytes(8)),
    algId,
    name,
    validity,
    name,
    spki,
    der(0xa3, seq(bcExt, sanExt)),
  );
  const sig = crypto.sign('sha256', tbs, privateKey);
  const certDer = seq(tbs, algId, bitStr(sig));
  const cert = `-----BEGIN CERTIFICATE-----\n${certDer.toString('base64').match(/.{1,64}/g).join('\n')}\n-----END CERTIFICATE-----\n`;
  const key = privateKey.export({ type: 'pkcs8', format: 'pem' });
  return { key, cert };
}

function closeServer(server) {
  if (!server?.listening) return Promise.resolve();
  return new Promise((resolve, reject) => {
    server.close(err => (err ? reject(err) : resolve()));
    server.closeAllConnections?.();
  });
}

function makeAgyAccounts(n) {
  return Array.from({ length: n }, (_, i) => ({
    name: `agy-${i}`,
    provider: 'agy',
    type: 'oauth',
    accountUuid: `sub-${i}`,
    accessToken: `tok-${i}`,
    refreshToken: `ref-${i}`,
    expiresAt: Date.now() + 3600_000,
  }));
}

function makeClaudeAccounts(n) {
  return Array.from({ length: n }, (_, i) => ({
    name: `claude-${i}`,
    type: 'oauth',
    accessToken: `ctok-${i}`,
    refreshToken: `cref-${i}`,
    expiresAt: Date.now() + 3600_000,
  }));
}

test('upstream TLS fetch negotiates HTTP/1.1 connection pool instead of single HTTP/2 session', async (t) => {
  const prevReject = process.env.NODE_TLS_REJECT_UNAUTHORIZED;
  process.env.NODE_TLS_REJECT_UNAUTHORIZED = '0';
  t.after(() => {
    if (prevReject === undefined) delete process.env.NODE_TLS_REJECT_UNAUTHORIZED;
    else process.env.NODE_TLS_REJECT_UNAUTHORIZED = prevReject;
  });

  const { key, cert } = makeSelfSignedCert();
  let nextConnId = 0;
  const socketIds = new WeakMap();
  let releaseBarrier;
  const barrier = new Promise(resolve => { releaseBarrier = resolve; });
  let inFlightCount = 0;

  // An HTTPS server advertising both h2 and http/1.1 via ALPN (mirrors Google/Anthropic/xAI edges).
  const upstream = http2.createSecureServer({ key, cert, allowHTTP1: true }, async (req, res) => {
    for await (const chunk of req) void chunk;
    const sock = req.socket;
    if (!socketIds.has(sock)) socketIds.set(sock, ++nextConnId);
    const connId = socketIds.get(sock);
    const info = {
      path: req.url,
      httpVersion: req.httpVersion,
      alpn: sock.alpnProtocol,
      connId,
    };
    if (req.url.startsWith('/v1internal:generateContent')) {
      inFlightCount++;
      if (inFlightCount === 4) releaseBarrier();
      await Promise.race([barrier, new Promise(r => setTimeout(r, 300))]);
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(info));
  });
  const upstreamPort = await listen(upstream);

  const agyAm = new AccountManager(makeAgyAccounts(2), 0.98, 0, 4);
  const agyProxy = createProxyServer(agyAm, {
    provider: 'agy',
    agyUpstream: `https://127.0.0.1:${upstreamPort}`,
    agyQuotaRefresh: false,
    activeWarmup: false,
  });
  const agyPort = await listen(agyProxy);

  const claudeAm = new AccountManager(makeClaudeAccounts(2), 0.98, 0, 4);
  const claudeProxy = createProxyServer(claudeAm, {
    upstream: `https://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    anthropicUsageUrl: '',
  });
  const claudePort = await listen(claudeProxy);

  t.after(async () => {
    await Promise.all([closeServer(agyProxy), closeServer(claudeProxy), closeServer(upstream)]);
  });

  // 4 concurrent upstream requests through the agy proxy: must negotiate HTTP/1.1
  // and open 4 separate pooled connections rather than multiplexing over 1 h2 session.
  const concurrent = await Promise.all(
    Array.from({ length: 4 }, (_, i) => fetch(`http://127.0.0.1:${agyPort}/v1internal:generateContent?n=${i}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gemini-3-pro', request: {} }),
    }).then(r => {
      assert.equal(r.status, 200);
      return r.json();
    })),
  );

  for (const item of concurrent) {
    assert.equal(item.httpVersion, '1.1', `expected HTTP/1.1 upstream, got ${JSON.stringify(item)}`);
    assert.equal(item.alpn, 'http/1.1', `expected ALPN http/1.1, got ${JSON.stringify(item)}`);
  }
  const concurrentConnIds = new Set(concurrent.map(item => item.connId));
  assert.equal(
    concurrentConnIds.size,
    4,
    `4 concurrent requests must use 4 HTTP/1.1 connections, got ${concurrentConnIds.size} (${JSON.stringify(concurrent)})`,
  );

  // Subsequent sequential requests must reuse keep-alive connections from the pool.
  const maxBeforeSeq = nextConnId;
  const seqRes = await fetch(`http://127.0.0.1:${agyPort}/v1internal:fetchAvailableModels`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: '{}',
  });
  assert.equal(seqRes.status, 200);
  const seqBody = await seqRes.json();
  assert.equal(seqBody.httpVersion, '1.1');
  assert.ok(
    seqBody.connId <= maxBeforeSeq,
    `sequential request should reuse a keep-alive HTTP/1.1 socket (connId ${seqBody.connId} <= ${maxBeforeSeq})`,
  );

  // Anthropic/Claude provider shares the same fetch transport and must also use HTTP/1.1.
  const claudeRes = await fetch(`http://127.0.0.1:${claudePort}/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] }),
  });
  assert.equal(claudeRes.status, 200);
  const claudeBody = await claudeRes.json();
  assert.equal(claudeBody.httpVersion, '1.1');
  assert.equal(claudeBody.alpn, 'http/1.1');
});

test('destroying one upstream HTTP/1.1 socket does not break concurrent requests on other sockets', async (t) => {
  const prevReject = process.env.NODE_TLS_REJECT_UNAUTHORIZED;
  process.env.NODE_TLS_REJECT_UNAUTHORIZED = '0';
  t.after(() => {
    if (prevReject === undefined) delete process.env.NODE_TLS_REJECT_UNAUTHORIZED;
    else process.env.NODE_TLS_REJECT_UNAUTHORIZED = prevReject;
  });

  const { key, cert } = makeSelfSignedCert();
  const errors = [];
  t.mock.method(console, 'error', (...args) => errors.push(args.join(' ')));

  let arrived = 0;
  let releaseAll;
  const allArrived = new Promise(resolve => { releaseAll = resolve; });

  const upstream = http2.createSecureServer({ key, cert, allowHTTP1: true }, async (req, res) => {
    for await (const chunk of req) void chunk;
    arrived++;
    if (arrived === 3) releaseAll();
    await Promise.race([allArrived, new Promise(r => setTimeout(r, 300))]);
    if (req.url.includes('poison=1')) {
      (req.stream?.session?.socket || req.socket).destroy();
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, httpVersion: req.httpVersion, path: req.url }));
  });
  const upstreamPort = await listen(upstream);

  const am = new AccountManager(makeAgyAccounts(2), 0.98, 0, 4);
  const proxy = createProxyServer(am, {
    provider: 'agy',
    agyUpstream: `https://127.0.0.1:${upstreamPort}`,
    agyQuotaRefresh: false,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  t.after(async () => {
    await Promise.all([closeServer(proxy), closeServer(upstream)]);
  });

  const [bad, good1, good2] = await Promise.all([
    fetch(`http://127.0.0.1:${proxyPort}/v1internal:generateContent?poison=1`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gemini-3-pro', request: {} }),
    }),
    fetch(`http://127.0.0.1:${proxyPort}/v1internal:generateContent?ok=1`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gemini-3-pro', request: {} }),
    }),
    fetch(`http://127.0.0.1:${proxyPort}/v1internal:generateContent?ok=2`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gemini-3-pro', request: {} }),
    }),
  ]);

  assert.equal(bad.status, 502);
  await bad.body?.cancel();
  assert.equal(good1.status, 200, 'healthy concurrent request 1 must not fail when another socket dies');
  assert.equal(good2.status, 200, 'healthy concurrent request 2 must not fail when another socket dies');
  const [b1, b2] = await Promise.all([good1.json(), good2.json()]);
  assert.equal(b1.httpVersion, '1.1');
  assert.equal(b2.httpVersion, '1.1');
});

test('configureHttp1FetchDispatcher handles v2+wrapper, v1-only, EnvHttpProxyAgent, and idempotency', () => {
  const sym1 = Symbol.for('undici.globalDispatcher.1');
  const sym2 = Symbol.for('undici.globalDispatcher.2');
  const kOptions = Symbol('options');
  const kNoProxy = Symbol('no proxy agent');

  // 1) Node 26 / undici 8 layout: globalDispatcher.2 (Agent) + globalDispatcher.1 (Dispatcher1Wrapper)
  let constructed = 0;
  let closed = 0;
  class FakeAgent {
    constructor(opts = {}) {
      constructed++;
      this[kOptions] = { ...opts };
    }
    dispatch() {}
    close() { closed++; return Promise.resolve(); }
  }
  class Dispatcher1Wrapper {
    constructor(inner) { this.inner = inner; }
    dispatch() {}
  }
  const origV2 = new FakeAgent();
  const targetV2 = { [sym2]: origV2, [sym1]: new Dispatcher1Wrapper(origV2) };
  const warnings = [];
  const r1 = configureHttp1FetchDispatcher({ target: targetV2, log: msg => warnings.push(msg) });
  assert.deepEqual(r1, { ok: true, alreadyPinned: false, symbol: 'undici.globalDispatcher.2' });
  assert.equal(warnings.length, 0);
  assert.equal(constructed, 2);
  assert.equal(closed, 1);
  assert.notEqual(targetV2[sym2], origV2);
  assert.equal(targetV2[sym2][kOptions].allowH2, false);
  assert.equal(targetV2[sym1].inner, targetV2[sym2], 'Dispatcher1Wrapper must be re-wrapped around the new v2 dispatcher');

  // Second call on same target is a no-op (idempotent).
  const r2 = configureHttp1FetchDispatcher({ target: targetV2, log: msg => warnings.push(msg) });
  assert.deepEqual(r2, { ok: true, alreadyPinned: true, symbol: 'undici.globalDispatcher.2' });
  assert.equal(constructed, 2);
  assert.equal(closed, 1);

  // 2) Node 20–25 / undici 6–7 layout: globalDispatcher.1 only
  const origV1 = new FakeAgent();
  const targetV1 = { [sym1]: origV1 };
  const r3 = configureHttp1FetchDispatcher({ target: targetV1, log: msg => warnings.push(msg) });
  assert.deepEqual(r3, { ok: true, alreadyPinned: false, symbol: 'undici.globalDispatcher.1' });
  assert.equal(targetV1[sym1][kOptions].allowH2, false);
  assert.equal(warnings.length, 0);

  // 3) EnvHttpProxyAgent-shaped dispatcher (exposes options on inner `Symbol(no proxy agent)`)
  class FakeEnvProxyAgent {
    constructor(opts = {}) { this[kNoProxy] = new FakeAgent(opts); }
    dispatch() {}
    close() { return Promise.resolve(); }
  }
  const targetEnv = { [sym2]: new FakeEnvProxyAgent() };
  const r4 = configureHttp1FetchDispatcher({ target: targetEnv, log: msg => warnings.push(msg) });
  assert.deepEqual(r4, { ok: true, alreadyPinned: false, symbol: 'undici.globalDispatcher.2' });
  assert.equal(targetEnv[sym2][kNoProxy][kOptions].allowH2, false);
  assert.equal(warnings.length, 0);
});

test('configureHttp1FetchDispatcher logs a startup warning instead of silently falling back to HTTP/2', () => {
  const sym2 = Symbol.for('undici.globalDispatcher.2');
  const kOptions = Symbol('options');

  // Missing global dispatcher symbol (even after lazy trigger runs)
  const wMissing = [];
  let triggerCalls = 0;
  const rMissing = configureHttp1FetchDispatcher({
    target: {},
    log: msg => wMissing.push(msg),
    trigger: () => { triggerCalls++; },
  });
  assert.equal(rMissing.ok, false);
  assert.equal(triggerCalls, 1);
  assert.equal(wMissing.length, 1);
  assert.match(wMissing[0], /Warning: could not pin upstream fetch to HTTP\/1\.1/);

  // Constructor throws
  class ThrowingAgent {
    constructor(opts) {
      if (opts && opts.allowH2 === false) throw new Error('boom');
    }
    dispatch() {}
  }
  const wThrow = [];
  const rThrow = configureHttp1FetchDispatcher({
    target: { [sym2]: new ThrowingAgent() },
    log: msg => wThrow.push(msg),
  });
  assert.equal(rThrow.ok, false);
  assert.equal(wThrow.length, 1);
  assert.match(wThrow[0], /dispatcher construction failed: boom/);

  // Dispatcher ignores allowH2: false
  let rejectedClosed = false;
  class IgnoringAgent {
    constructor() { this[kOptions] = { allowH2: true }; }
    dispatch() {}
    close() { rejectedClosed = true; return Promise.resolve(); }
  }
  const wIgnore = [];
  const origIgnoring = new IgnoringAgent();
  const targetIgnore = { [sym2]: origIgnoring };
  const rIgnore = configureHttp1FetchDispatcher({
    target: targetIgnore,
    log: msg => wIgnore.push(msg),
  });
  assert.equal(rIgnore.ok, false);
  assert.equal(targetIgnore[sym2], origIgnoring, 'must not install a dispatcher that ignored allowH2: false');
  assert.equal(rejectedClosed, true);
  assert.equal(wIgnore.length, 1);
  assert.match(wIgnore[0], /did not accept allowH2: false/);

  // Non-writable global symbol slot
  class OkAgent {
    constructor(opts = {}) { this[kOptions] = { ...opts }; }
    dispatch() {}
    close() { return Promise.resolve(); }
  }
  const targetFrozen = {};
  Object.defineProperty(targetFrozen, sym2, { value: new OkAgent(), writable: false, enumerable: false });
  const wFrozen = [];
  const rFrozen = configureHttp1FetchDispatcher({
    target: targetFrozen,
    log: msg => wFrozen.push(msg),
  });
  assert.equal(rFrozen.ok, false);
  assert.equal(wFrozen.length, 1);
  assert.match(wFrozen[0], /failed to install dispatcher/);
});
