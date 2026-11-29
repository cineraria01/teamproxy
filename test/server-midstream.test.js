import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { mkdtemp, readFile, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { AccountManager } from '../src/account-manager.js';
import { createProxyServer } from '../src/server.js';
import { SseFramer } from '../src/sse.js';
import { requestEnds, slowLogFlush } from './helpers/request-end.js';
import { listen } from './helpers/ports.js';

// An upstream SSE connection that dies MID-STREAM used to end the client's
// response silently truncated (or destroyed) — Claude Code surfaces that as
// "API Error: Connection closed mid-response" and fails the turn without
// retrying. With streamRecovery (default on, anthropic mode) the proxy relays
// whole SSE events only and converts an abnormal end into a well-formed
// retryable `overloaded_error` event, so the client retries by itself.

function makeAccounts(n) {
  return Array.from({ length: n }, (_, i) => ({
    name: `acct-${i}`,
    type: 'oauth',
    accessToken: `tok-${i}`,
    refreshToken: `r-${i}`,
    expiresAt: Date.now() + 3600_000,
  }));
}

function startProxy(am, upstreamPort, overrides = {}, hooks = {}) {
  return createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    codexUsageRefresh: false,
    ...overrides,
  }, hooks);
}

// Streaming-aware client: resolves with everything that arrived and HOW the
// response ended — cleanEnd (proper HTTP termination) vs a killed socket.
function streamPost(port, { onFirstData, body, method = 'POST' } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({
      host: '127.0.0.1', port, path: '/v1/messages', method,
      headers: { 'content-type': 'application/json' },
    }, res => {
      const chunks = [];
      let first = true;
      const settle = extra => resolve({
        status: res.statusCode,
        headers: res.headers,
        body: Buffer.concat(chunks).toString(),
        ...extra,
      });
      res.on('data', c => {
        chunks.push(c);
        if (first) { first = false; onFirstData?.(req, res); }
      });
      res.once('end', () => settle({ cleanEnd: true }));
      res.once('aborted', () => settle({ cleanEnd: false }));
      res.once('error', err => settle({ cleanEnd: false, error: err }));
    });
    req.once('error', reject);
    const payload = body ?? { model: 'claude-fable-5', messages: [{ role: 'user', content: 'hi' }] };
    req.end(method === 'GET' || method === 'HEAD' ? undefined : JSON.stringify(payload));
  });
}

const sseBlocks = body => body.split('\n\n').filter(Boolean);
const lastErrorEvent = body => {
  const blocks = sseBlocks(body);
  const last = blocks[blocks.length - 1];
  if (!last?.startsWith('event: error')) return null;
  return JSON.parse(last.split('\n').find(l => l.startsWith('data: ')).slice(6));
};

test('mid-event socket kill → complete events + injected retryable error, clean end', async () => {
  let requests = 0;
  const upstream = http.createServer((req, res) => {
    requests += 1;
    if (requests > 1) { // follow-up request proves the proxy stayed healthy
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start","message":{"usage":{"input_tokens":3}}}\n\n');
    res.write('event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"partial answer"}}\n\n');
    res.write('event: content_block_delta\ndata: {"type":"content_bl'); // cut mid-event
    setTimeout(() => res.socket.destroy(), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 200);
    assert.equal(r.cleanEnd, true, 'response must END cleanly, not die with the socket');

    const blocks = sseBlocks(r.body);
    assert.equal(blocks.length, 3, `whole events + injected error only, got:\n${r.body}`);
    assert.ok(blocks[0].includes('message_start'));
    assert.ok(blocks[1].includes('"partial answer"'));
    assert.ok(!r.body.includes('"type":"content_bl\n'), 'the cut-off partial event must never reach the client');

    const injected = lastErrorEvent(r.body);
    assert.equal(injected?.type, 'error');
    assert.equal(injected?.error?.type, 'overloaded_error', 'injected error must be client-retryable');

    // A mid-stream network death is not the account's fault.
    assert.ok(am.accounts.every(a => a.status === 'active'), 'no account may be poisoned');

    // The proxy itself must remain fully serviceable (the client will retry).
    const again = await streamPost(proxyPort);
    assert.equal(again.status, 200);
    assert.equal(JSON.parse(again.body).ok, true);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('continuity mode does not internally replay a broken partial SSE POST', async () => {
  const complete = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"complete answer"}}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    if (requests === 1) {
      res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
      res.write('event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"broken partial"}}\n\n');
      setTimeout(() => res.socket.destroy(), 20);
      return;
    }
    res.end(complete);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 529);
    assert.equal(r.cleanEnd, true);
    assert.equal(JSON.parse(r.body).error.type, 'overloaded_error');
    assert.equal(requests, 1, 'an upstream-accepted POST must not be replayed internally');
    assert.ok(am.accounts.every(a => a.status === 'active'));
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('continuity mode retries a broken SSE on the same account after fleet backoff', async () => {
  const previousBase = process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS;
  const previousCap = process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS;
  process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS = '10';
  process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS = '10';

  const complete = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"recovered"}}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    if (requests < 3) {
      res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
      res.write('event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"discard me"}}\n\n');
      setTimeout(() => res.socket.destroy(), 10);
      return;
    }
    res.end(complete);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort, { method: 'GET' });
    assert.equal(r.status, 200);
    assert.equal(r.cleanEnd, true);
    assert.equal(r.body, complete);
    assert.ok(!r.body.includes('discard me'));
    assert.ok(!r.body.includes('overloaded_error'));
    assert.equal(requests, 3);
  } finally {
    proxy.close();
    upstream.close();
    if (previousBase === undefined) delete process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS;
    else process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS = previousBase;
    if (previousCap === undefined) delete process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS;
    else process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS = previousCap;
  }
});

test('continuity mode bounds persistent pre-stream SSE failures', async () => {
  const previousRetries = process.env.TEAMCLAUDE_OVERLOAD_RETRIES;
  const previousBase = process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS;
  const previousCap = process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS;
  process.env.TEAMCLAUDE_OVERLOAD_RETRIES = '2';
  process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS = '10';
  process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS = '10';

  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    setTimeout(() => res.socket.destroy(), 5);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'GET',
      signal: AbortSignal.timeout(1000),
    });
    await res.text();
    assert.equal(res.status, 529);
    assert.equal(requests, 3, 'one initial stream plus two continuity retries');
    assert.equal(am.accounts[0].inflight, 0, 'the bounded request must release its account slot');
  } finally {
    proxy.close();
    upstream.close();
    if (previousRetries === undefined) delete process.env.TEAMCLAUDE_OVERLOAD_RETRIES;
    else process.env.TEAMCLAUDE_OVERLOAD_RETRIES = previousRetries;
    if (previousBase === undefined) delete process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS;
    else process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS = previousBase;
    if (previousCap === undefined) delete process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS;
    else process.env.TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS = previousCap;
  }
});

test('upstream ends cleanly WITHOUT message_stop → truncation detected, error injected', async () => {
  const upstream = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    res.end(); // silent truncation: no terminal event, but a "clean" HTTP end
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.cleanEnd, true);
    const blocks = sseBlocks(r.body);
    assert.equal(blocks.length, 2);
    assert.equal(lastErrorEvent(r.body)?.error?.type, 'overloaded_error');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('complete stream passes through byte-identically (odd chunk boundaries) and usage still parses', async () => {
  const full = 'event: message_start\ndata: {"type":"message_start","message":{"usage":{"input_tokens":5,"cache_read_input_tokens":2}}}\n\n'
    + 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"안녕하세요"}}\n\n'
    + 'event: message_delta\ndata: {"type":"message_delta","usage":{"output_tokens":7}}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  const upstream = http.createServer(async (req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    const bytes = Buffer.from(full, 'utf8');
    for (let i = 0; i < bytes.length; i += 17) { // deliberately misaligned slices
      res.write(bytes.subarray(i, Math.min(i + 17, bytes.length)));
      await delay(1);
    }
    res.end();
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.cleanEnd, true);
    assert.equal(r.body, full, 'byte fidelity: nothing injected, nothing reordered, nothing lost');
    const usage = am.accounts[0].usage;
    assert.equal(usage.totalInputTokens, 7, 'input + cache tokens folded');
    assert.equal(usage.totalOutputTokens, 7);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('continuity mode spills a large complete SSE transaction and preserves byte fidelity', async () => {
  const largeText = 'x'.repeat(1_100_000);
  const full = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + `event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"${largeText}"}}\n\n`
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end(full);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.cleanEnd, true);
    assert.equal(r.body, full);
    assert.ok(!r.body.includes('overloaded_error'));
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('transactional SSE rejects a response above the configured spool ceiling', async () => {
  const largeText = 'x'.repeat(4096);
  const full = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + `event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"${largeText}"}}\n\n`
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end(full);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, {
    continuityMode: true,
    maxResponseBytes: 1024,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
      signal: AbortSignal.timeout(1000),
    });
    const body = await res.json();
    assert.equal(res.status, 502);
    assert.equal(body.error?.type, 'proxy_error');
    assert.equal(am.accounts[0].inflight, 0, 'the rejected stream must release its account slot');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('death right after headers (only a comment frame flushed) → sole injected error event', async () => {
  const upstream = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(': stream open\n\n'); // headers + comment out, then die before any event
    setTimeout(() => res.socket.destroy(), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.cleanEnd, true);
    assert.equal(lastErrorEvent(r.body)?.error?.type, 'overloaded_error');
    assert.equal(am.accounts[0].status, 'active');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('SSE death before ANY frame → transparent failover: client sees one clean complete stream', async () => {
  const full = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  let hits = 0;
  const upstream = http.createServer((req, res) => {
    hits += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    if (hits === 1) {
      res.flushHeaders?.();
      setTimeout(() => res.socket.destroy(), 30); // die before producing any frame
      return;
    }
    res.end(full);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort, { method: 'GET' });
    assert.equal(r.status, 200);
    assert.equal(r.cleanEnd, true);
    assert.equal(r.body, full, 'the client must see ONE clean stream from the second account');
    assert.ok(!r.body.includes('overloaded_error'), 'transparent replay — no client-visible error');
    assert.equal(hits, 2);
    assert.ok(am.accounts.every(a => a.status === 'active'));
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('SSE death before ANY frame with no alternate account → proper retryable HTTP 529', async () => {
  const upstream = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.flushHeaders?.();
    setTimeout(() => res.socket.destroy(), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 529, 'headers were never sent, so a real HTTP retry signal is possible');
    assert.equal(r.cleanEnd, true);
    assert.equal(JSON.parse(r.body).error.type, 'overloaded_error');
    assert.equal(am.accounts[0].status, 'active');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('non-SSE body death after an unsafe POST does not fail over', async () => {
  const hits = [];
  const upstream = http.createServer((req, res) => {
    hits.push(req.headers['authorization'] || '');
    if (hits.length === 1) {
      // Claim a longer body than we send, then kill: the proxy's body read fails.
      res.writeHead(200, { 'content-type': 'application/json', 'content-length': '100' });
      res.write('{"partial":');
      setTimeout(() => res.socket.destroy(), 20);
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 502);
    assert.equal(r.cleanEnd, true);
    assert.equal(JSON.parse(r.body).error.type, 'proxy_error');
    assert.equal(hits.length, 1, 'an upstream-accepted POST must not be replayed internally');
    assert.ok(am.accounts.every(a => a.status === 'active'), 'a body-read blip must not poison the account');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('non-SSE response above maxResponseBytes returns 502 without poisoning the account', async () => {
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ data: 'x'.repeat(4096) }));
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { maxResponseBytes: 1024 });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
    });
    const body = await res.json();
    assert.equal(res.status, 502);
    assert.equal(body.error?.type, 'proxy_error');
    assert.equal(am.accounts[0].status, 'active');
    assert.equal(am.accounts[0].inflight, 0, 'the rejected response must release its account slot');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('stalled non-SSE response returns 502 without poisoning the account or retaining its slot', async t => {
  // The response deadline is a setTimeout. Mocked, it passes only once the upstream holds the request (as in the
  // replay-safe test below): a real 50 ms ran out before a loaded machine even delivered the POST (2026-11-29,
  // chw-wsl: 502 with 0 upstream hits once in 15 concurrent runs — also a dispatched timeout, also not replayed).
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let upstreamHits = 0;
  let markClosed;
  const upstreamClosed = new Promise(resolve => { markClosed = resolve; });
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.write('{"partial":');
    res.once('close', markClosed);
    t.mock.timers.tick(50);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort, { upstreamResponseTimeoutMs: 50 });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
      signal: AbortSignal.timeout(1000),
    });
    const body = await res.json();
    assert.equal(res.status, 502);
    assert.equal(body.error?.type, 'proxy_error');
    assert.equal(upstreamHits, 1, 'a timed-out POST must not be replayed on the alternate account');
    await upstreamClosed; // the deadline must cancel the stalled upstream body (the test's timeout bounds this)
    // Timers armed under the mock (fetch's own included) must fire before the mock is undone: dropped pending, the
    // next test's fetch hung on them (measured: the replay-safe test below then timed out 3 of 3).
    t.mock.timers.tick(10_000);
    assert.equal(am.accounts[0].status, 'active');
    assert.equal(am.accounts[0].inflight, 0, 'the timed-out response must release its account slot');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('stalled replay-safe request fails over to an alternate account', async t => {
  // The response deadline is a setTimeout. Mocked, it passes only for the stalled first attempt (tick when the
  // upstream holds it), so the second attempt never races it — under load a healthy answer took longer than 50 ms.
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let hits = 0;
  const upstream = http.createServer((_req, res) => {
    hits += 1;
    if (hits === 1) {
      t.mock.timers.tick(50);
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort, { upstreamResponseTimeoutMs: 50 });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'GET',
      signal: AbortSignal.timeout(1000),
    });
    assert.equal(res.status, 200);
    assert.deepEqual(await res.json(), { ok: true });
    assert.equal(hits, 2);
    assert.ok(am.accounts.every(a => a.status === 'active'));
    assert.ok(am.accounts.every(a => a.inflight === 0));
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('upstream response deadline stops after SSE headers and does not truncate a long stream', async t => {
  // setTimeout mocked: no time passes until the client holds the first event (the proxy had the headers by then);
  // then 100 ms pass at once — past the 40 ms response deadline — and the upstream's pause ends with them. Under
  // load the headers alone used to take longer than the real 40 ms.
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const full = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  const upstream = http.createServer(async (_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    await delay(100);
    res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n');
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { upstreamResponseTimeoutMs: 40 });
  const proxyPort = await listen(proxy);

  try {
    const result = await streamPost(proxyPort, { onFirstData: () => t.mock.timers.tick(100) });
    assert.equal(result.status, 200);
    assert.equal(result.cleanEnd, true);
    assert.equal(result.body, full);
    assert.equal(am.accounts[0].status, 'active');
    assert.equal(am.accounts[0].inflight, 0);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('stalled SSE response hits the idle deadline and releases its slot', async () => {
  let requests = 0;
  let upstreamClosed = false;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    if (requests > 1) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    res.once('close', () => { upstreamClosed = true; });
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, {
    continuityMode: true,
    streamIdleTimeoutMs: 40,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
      signal: AbortSignal.timeout(1000),
    });
    assert.equal(res.status, 529);
    assert.equal((await res.json()).error?.type, 'overloaded_error');
    assert.equal(requests, 1, 'an idle POST must not be replayed internally');
    for (let i = 0; i < 20 && !upstreamClosed; i++) await delay(10);
    assert.equal(upstreamClosed, true, 'the idle deadline must cancel the upstream reader');
    assert.equal(am.accounts[0].inflight, 0, 'the idle stream must release its account slot');

    const again = await streamPost(proxyPort);
    assert.equal(again.status, 200);
    assert.equal(JSON.parse(again.body).ok, true);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('SSE ping traffic cannot outlive the total stream deadline', async () => {
  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    const ping = setInterval(() => res.write(': ping\n\n'), 10);
    ping.unref();
    res.once('close', () => clearInterval(ping));
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, {
    continuityMode: true,
    streamIdleTimeoutMs: 50,
    streamTotalTimeoutMs: 120,
  });
  const proxyPort = await listen(proxy);

  try {
    const started = performance.now();
    const res = await fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'x', messages: [] }),
      signal: AbortSignal.timeout(750),
    });
    const body = await res.json();
    const elapsed = performance.now() - started;
    assert.equal(res.status, 529);
    assert.equal(body.error?.type, 'overloaded_error');
    assert.equal(requests, 1, 'a timed-out POST must not be replayed internally');
    assert.ok(elapsed >= 100 && elapsed < 500,
      `total stream deadline should fire near 120ms, took ${elapsed}ms`);
    assert.equal(am.accounts[0].inflight, 0, 'the total deadline must release its slot');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('slow SSE reader hits the drain deadline and releases its slot', async () => {
  const full = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end(full);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, {
    continuityMode: true,
    streamIdleTimeoutMs: 40,
  });
  proxy.prependListener('request', (req, res) => {
    if (req.url !== '/v1/messages') return;
    const write = res.write.bind(res);
    res.write = (...args) => {
      write(...args);
      return false;
    };
  });
  const proxyPort = await listen(proxy);

  try {
    const result = await new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1',
        port: proxyPort,
        path: '/v1/messages',
        method: 'POST',
        headers: { 'content-type': 'application/json' },
      }, res => {
        res.resume();
        const timer = setTimeout(() => {
          req.destroy();
          resolve({ closedByProxy: false });
        }, 1000);
        timer.unref();
        const closed = () => {
          clearTimeout(timer);
          resolve({ closedByProxy: true });
        };
        res.once('aborted', closed);
        res.once('error', closed);
        res.once('close', closed);
      });
      req.once('error', reject);
      req.end(JSON.stringify({ model: 'x', messages: [] }));
    });

    assert.equal(result.closedByProxy, true, 'the proxy must terminate a client that never drains');
    for (let i = 0; i < 50 && am.accounts[0].inflight > 0; i++) await delay(10);
    assert.equal(am.accounts[0].inflight, 0, 'the drain deadline must release its account slot');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('client disconnect mid-stream: upstream reader cancelled, slot released, no injection crash', async () => {
  let firstRes = null;
  let upstreamClosed = false;
  let requests = 0;
  const upstream = http.createServer((req, res) => {
    requests += 1;
    if (requests > 1) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    firstRes = res;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    const timer = setInterval(() => {
      if (!res.destroyed) res.write('event: ping\ndata: {"type":"ping"}\n\n');
    }, 5);
    res.once('close', () => { upstreamClosed = true; clearInterval(timer); });
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort, { onFirstData: req => req.destroy() });
    assert.equal(r.cleanEnd, false, 'the CLIENT hung up — nothing to end cleanly');

    // The upstream read must be cancelled and the concurrency slot released.
    const deadline = Date.now() + 3000;
    while ((!upstreamClosed || am.accounts[0].inflight > 0) && Date.now() < deadline) await delay(10);
    assert.equal(upstreamClosed, true, 'upstream stream must be cancelled when the client leaves');
    assert.equal(am.accounts[0].inflight, 0, 'slot must be released');

    const again = await streamPost(proxyPort);
    assert.equal(JSON.parse(again.body).ok, true);
  } finally {
    if (firstRes && !firstRes.destroyed) firstRes.destroy();
    proxy.close();
    upstream.close();
  }
});

test('client disconnect during a buffered continuity stream cancels upstream and releases the slot', async () => {
  let upstreamStarted = false;
  let upstreamClosed = false;
  const upstream = http.createServer((_req, res) => {
    upstreamStarted = true;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    const timer = setInterval(() => {
      if (!res.destroyed) {
        res.write('event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"waiting"}}\n\n');
      }
    }, 5);
    res.once('close', () => {
      upstreamClosed = true;
      clearInterval(timer);
    });
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98, 0, 1);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);
  const ac = new AbortController();

  try {
    const request = fetch(`http://127.0.0.1:${proxyPort}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'claude-fable-5', messages: [] }),
      signal: ac.signal,
    }).catch(() => null);
    const startedDeadline = Date.now() + 2000;
    while ((!upstreamStarted || am.accounts[0].inflight !== 1) && Date.now() < startedDeadline) {
      await delay(5);
    }
    assert.equal(upstreamStarted, true);
    assert.equal(am.accounts[0].inflight, 1);

    ac.abort();
    await request;
    const closedDeadline = Date.now() + 2000;
    while ((!upstreamClosed || am.accounts[0].inflight !== 0) && Date.now() < closedDeadline) {
      await delay(5);
    }
    assert.equal(upstreamClosed, true);
    assert.equal(am.accounts[0].inflight, 0);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('streamRecovery: false keeps the legacy passthrough (no injection, partial bytes relayed)', async () => {
  const upstream = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    res.write('event: content_block_delta\ndata: {"type":"content_bl'); // cut mid-event
    setTimeout(() => res.socket.destroy(), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { streamRecovery: false });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.ok(!r.body.includes('overloaded_error'), 'opt-out must not inject');
    assert.ok(r.body.endsWith('content_bl'), 'legacy mode relays raw bytes as they came');
    assert.equal(r.cleanEnd, true,
      'legacy truncation ends with the graceful FIN the pre-change code produced (no destroy-after-end RST)');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('codex provider keeps the legacy passthrough (no anthropic-shaped injection)', async () => {
  const upstream = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: response.output_text.delta\ndata: {"delta":"hi"}\n\n');
    res.write('data: {"partial');
    setTimeout(() => res.socket.destroy(), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager([{
    name: 'codex-pro',
    provider: 'codex',
    type: 'oauth',
    accessToken: 'pooled-access-token',
    refreshToken: 'refresh-token',
    accountId: 'workspace-123',
    accountUuid: 'workspace-123',
    expiresAt: Date.now() + 3_600_000,
  }]);
  const proxy = createProxyServer(am, {
    provider: 'codex',
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const r = await new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1', port: proxyPort, path: '/codex/responses', method: 'POST',
        headers: { 'content-type': 'application/json' },
      }, res => {
        const chunks = [];
        res.on('data', c => chunks.push(c));
        const settle = cleanEnd => () => resolve({ body: Buffer.concat(chunks).toString(), cleanEnd });
        res.once('end', settle(true));
        res.once('aborted', settle(false));
        res.once('error', settle(false));
      });
      req.once('error', reject);
      req.end(JSON.stringify({ model: 'gpt-5.6', input: 'hi' }));
    });
    assert.ok(!r.body.includes('overloaded_error'), 'codex mode must not receive anthropic-shaped errors');
    assert.ok(r.body.endsWith('{"partial'), 'codex mode relays raw bytes untouched');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('SSE request logging is capped without truncating the client stream', async () => {
  const frame = `event: content_block_delta\ndata: ${'x'.repeat(256)}\n\n`;
  const full = frame.repeat(20);
  const logDir = await mkdtemp(join(tmpdir(), 'teamclaude-stream-log-'));
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end(full);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const end = requestEnds(1, slowLogFlush(250));
  const proxy = startProxy(am, upstreamPort, {
    streamRecovery: false,
    logDir,
    maxResponseBytes: 1024,
  }, end.hooks);
  const proxyPort = await listen(proxy);

  try {
    const response = await streamPost(proxyPort);
    assert.equal(response.body, full, 'logging limits must not truncate the relayed stream');
    await end.ended; // the streamed log is written and closed by then
    const files = await readdir(logDir);
    assert.equal(files.length, 1);
    const log = await readFile(join(logDir, files[0]), 'utf8');
    assert.match(log, /\[stream log truncated at 1024 bytes\]/);
    assert.ok(log.length < full.length, 'the on-disk log must not retain the full oversized stream');
  } finally {
    proxy.close();
    upstream.close();
    await rm(logDir, { recursive: true, force: true });
  }
});

// --- tp-fix-server-stream (teamproxy audit 2026-11-29) ---

const withEnv = async (vars, fn) => {
  const previous = Object.fromEntries(Object.keys(vars).map(k => [k, process.env[k]]));
  Object.assign(process.env, vars);
  try {
    return await fn();
  } finally {
    for (const [k, v] of Object.entries(previous)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  }
};

test('continuity mode: a socket death AFTER message_stop still delivers the complete stream', async () => {
  const complete = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"done"}}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(complete);
    setTimeout(() => res.socket.destroy(), 20); // no chunked terminator
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(2), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 200, `a finished answer must not become a 529, got:\n${r.body}`);
    assert.equal(r.cleanEnd, true);
    assert.equal(r.body, complete);
    assert.equal(requests, 1);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('continuity retries return the discarded attempt\'s staged bytes to the shared response budget', async () => {
  const big = 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"'
    + 'y'.repeat(15_000) + '"}}\n\n';
  const complete = 'event: message_start\ndata: {"type":"message_start"}\n\n'
    + 'event: message_stop\ndata: {"type":"message_stop"}\n\n';
  let requests = 0;
  const upstream = http.createServer((_req, res) => {
    requests += 1;
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    if (requests <= 4) {
      res.write(big);
      setTimeout(() => res.socket.destroy(), 10);
      return;
    }
    res.end(complete);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true, maxBufferedResponseBytes: 40_000 });
  const proxyPort = await listen(proxy);

  try {
    await withEnv({
      TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS: '10',
      TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS: '10',
    }, async () => {
      const r = await streamPost(proxyPort, { method: 'GET' });
      assert.equal(requests, 5);
      assert.equal(r.status, 200, `discarded attempts must not exhaust the budget, got:\n${r.body}`);
      assert.equal(r.body, complete);
    });
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('a stream refused by the shared response budget is not blamed on the per-request limit', async () => {
  const big = 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"'
    + 'z'.repeat(8_000) + '"}}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end('event: message_start\ndata: {"type":"message_start"}\n\n' + big
      + 'event: message_stop\ndata: {"type":"message_stop"}\n\n');
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { continuityMode: true, maxBufferedResponseBytes: 6_000 });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 502);
    const message = JSON.parse(r.body).error.message;
    assert.doesNotMatch(message, /-byte response limit/, message);
    assert.match(message, /buffer/i, message);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('recovery mode: running out of response budget mid-stream injects a retryable error (no silent truncation)', async () => {
  const big = 'event: content_block_delta\ndata: {"type":"content_block_delta","delta":{"text":"'
    + 'w'.repeat(8_000) + '"}}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start"}\n\n');
    setTimeout(() => res.end(big + 'event: message_stop\ndata: {"type":"message_stop"}\n\n'), 20);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort, { maxBufferedResponseBytes: 6_000 });
  const proxyPort = await listen(proxy);

  try {
    const r = await streamPost(proxyPort);
    assert.equal(r.status, 200);
    assert.equal(r.cleanEnd, true);
    assert.ok(!r.body.includes('message_stop'));
    assert.equal(lastErrorEvent(r.body)?.error?.type, 'overloaded_error',
      `a truncated stream must end with the retryable error, got:\n${r.body}`);
  } finally {
    proxy.close();
    upstream.close();
  }
});

// Settles with how the response ended, or 'open' when it is still hanging.
function requestWithin(port, ms, path = '/v1/messages') {
  const isStatus = path === '/teamclaude/status';
  return new Promise(resolve => {
    let timer;
    const req = http.request({
      host: '127.0.0.1', port, path, method: isStatus ? 'GET' : 'POST',
      headers: { 'content-type': 'application/json' },
    }, res => {
      res.resume();
      res.once('end', () => { clearTimeout(timer); resolve({ status: res.statusCode, ended: 'end' }); });
      res.once('aborted', () => { clearTimeout(timer); resolve({ status: res.statusCode, ended: 'aborted' }); });
    });
    timer = setTimeout(() => { req.destroy(); resolve({ ended: 'open' }); }, ms);
    req.once('error', () => { clearTimeout(timer); resolve({ ended: 'closed' }); });
    req.end(isStatus ? undefined : JSON.stringify({ model: 'x', messages: [] }));
  });
}

const quietErrors = async fn => {
  const original = console.error;
  const errors = [];
  console.error = (...args) => errors.push(args.map(String).join(' '));
  try {
    await fn(errors);
  } finally {
    console.error = original;
  }
};

test('an exception after the body was read always ends the response (never left open)', async () => {
  const upstream = http.createServer((_req, res) => res.end('{}'));
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = createProxyServer(am, {
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
  }, { onRequestStart: () => { throw new Error('hook exploded'); } });
  const proxyPort = await listen(proxy);

  try {
    await quietErrors(async () => {
      const r = await requestWithin(proxyPort, 2000);
      assert.notEqual(r.ended, 'open', 'the client must get an answer or a closed socket');
      if (r.ended === 'end') assert.equal(r.status, 502);
    });
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('a throwing stream cleanup still ends a response whose headers went out', async () => {
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end('event: message_start\ndata: {"type":"message_start"}\n\n'
      + 'event: message_stop\ndata: {"type":"message_stop"}\n\n');
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);
  // Any step of the cleanup chain throwing (2026-09-08: a ledger underflow)
  // must not leave the client waiting forever.
  const originalDispose = SseFramer.prototype.dispose;
  SseFramer.prototype.dispose = function () { throw new Error('cleanup exploded'); };

  try {
    await quietErrors(async () => {
      const r = await requestWithin(proxyPort, 2000);
      assert.notEqual(r.ended, 'open');
    });
  } finally {
    SseFramer.prototype.dispose = originalDispose;
    proxy.close();
    upstream.close();
  }
});

test('/teamclaude/status that fails to build its body answers an error instead of hanging', async () => {
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, 9);
  const proxyPort = await listen(proxy);
  am.getStatus = () => { throw new Error('status exploded'); };

  try {
    await quietErrors(async () => {
      const r = await requestWithin(proxyPort, 2000, '/teamclaude/status');
      assert.notEqual(r.ended, 'open');
      if (r.ended === 'end') assert.notEqual(r.status, 200, 'a failed status must not claim 200');
    });
  } finally {
    proxy.close();
  }
});

test('a client that aborts while sending its body is not logged as an unhandled error', async () => {
  const upstream = http.createServer((_req, res) => res.end('{}'));
  const upstreamPort = await listen(upstream);
  const am = new AccountManager(makeAccounts(1), 0.98);
  const proxy = startProxy(am, upstreamPort);
  const proxyPort = await listen(proxy);

  try {
    await quietErrors(async errors => {
      await new Promise(resolve => {
        const req = http.request({
          host: '127.0.0.1', port: proxyPort, path: '/v1/messages', method: 'POST',
          headers: { 'content-type': 'application/json', 'content-length': '1000' },
        });
        req.once('error', () => resolve());
        req.write('{"model":');
        setTimeout(() => { req.destroy(); resolve(); }, 30);
      });
      await delay(100);
      assert.deepEqual(errors.filter(e => e.includes('Unhandled error')), []);
    });
    const again = await requestWithin(proxyPort, 2000);
    assert.equal(again.status, 200, 'the proxy must stay serviceable');
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('codex: one oversized event does not switch off usage parsing for the rest of the stream', async () => {
  const bigEvent = 'event: response.created\ndata: {"type":"response.created","response":{"instructions":"'
    + 'i'.repeat(1_200_000) + '"}}\n\n';
  const completed = 'event: response.completed\ndata: {"type":"response.completed","response":{"usage":{"input_tokens":11,"output_tokens":7}}}\n\n';
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(bigEvent);
    setTimeout(() => res.end(completed), 30);
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager([{
    name: 'codex-pro',
    provider: 'codex',
    type: 'oauth',
    accessToken: 'pooled-access-token',
    refreshToken: 'refresh-token',
    accountId: 'workspace-123',
    accountUuid: 'workspace-123',
    expiresAt: Date.now() + 3_600_000,
  }]);
  const proxy = createProxyServer(am, {
    provider: 'codex',
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    codexUsageRefresh: false,
  });
  const proxyPort = await listen(proxy);

  try {
    const res = await fetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gpt-5.6', input: 'hi' }),
    });
    const text = await res.text();
    assert.equal(res.status, 200);
    assert.ok(text.endsWith(completed));
    assert.equal(am.accounts[0].usage.totalInputTokens, 11);
    assert.equal(am.accounts[0].usage.totalOutputTokens, 7);
  } finally {
    proxy.close();
    upstream.close();
  }
});

test('codex: the terminal observer\'s held partial event counts against the shared response budget', async () => {
  // Stream A holds a 1.2 MB partial `response.created` (the usage side buffer
  // drops it past 1 MiB, so only the terminal observer still holds it). With a
  // 3 MB budget, a 1 MB buffered answer B — about 2 MB on the ledger while it
  // is joined — must not fit beside it.
  const partial = 'event: response.created\ndata: {"type":"response.created","response":{"instructions":"'
    + 'h'.repeat(1_200_000);
  let finishA;
  const upstream = http.createServer((req, res) => {
    if (req.url.startsWith('/codex/responses')) {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.write(partial);
      finishA = () => res.end('"}}\n\nevent: response.completed\ndata: {"type":"response.completed","response":{}}\n\n');
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ blob: 'b'.repeat(1_000_000) }));
  });
  const upstreamPort = await listen(upstream);
  const am = new AccountManager([{
    name: 'codex-pro',
    provider: 'codex',
    type: 'oauth',
    accessToken: 'pooled-access-token',
    refreshToken: 'refresh-token',
    accountId: 'workspace-123',
    accountUuid: 'workspace-123',
    expiresAt: Date.now() + 3_600_000,
  }]);
  const proxy = createProxyServer(am, {
    provider: 'codex',
    proxy: { apiKey: 'k' },
    upstream: `http://127.0.0.1:${upstreamPort}`,
    activeWarmup: false,
    codexUsageRefresh: false,
    maxBufferedResponseBytes: 3_000_000,
  });
  const proxyPort = await listen(proxy);

  try {
    const a = fetch(`http://127.0.0.1:${proxyPort}/codex/responses`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'gpt-5.6', input: 'hi' }),
    });
    const deadline = Date.now() + 2000;
    while (!finishA && Date.now() < deadline) await delay(5);
    await delay(100); // let the partial event reach the proxy
    const b = await fetch(`http://127.0.0.1:${proxyPort}/codex/models`);
    await b.text();
    assert.equal(b.status, 502, 'the observer\'s 1.2 MB hold must be on the ledger');
    finishA();
    const aRes = await a;
    assert.equal(aRes.status, 200);
    assert.ok((await aRes.text()).endsWith('"response":{}}\n\n'));
  } finally {
    proxy.close();
    upstream.close();
  }
});
