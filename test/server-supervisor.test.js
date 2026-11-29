import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { existsSync } from 'node:fs';
import { chmod, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { networkInterfaces, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { once } from 'node:events';
import { spawn, spawnSync } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';
import { buildClaudeRecoveryEnv } from '../src/claude-auth.js';
import { processStartToken } from '../src/platform.js';
import { CLOSED_PORT, listen, serveOnFreePort } from './helpers/ports.js';
import { stopChild } from './helpers/stop-child.js';
import { waitUntil } from './helpers/wait.js';

const entry = fileURLToPath(new URL('../src/index.js', import.meta.url));

function malformedRecoveryHeaders() {
  const marker = 'teamclaude-local-recovery:';
  return [
    `Bearer ${marker}`,
    `Bearer ${marker}***`,
    `bearer ${marker}YQ==`,
    `Bearer   ${marker}bad`,
    `Bearer\t${marker}bad`,
    `Basic unrelated, Bearer ${marker}bad`,
  ];
}

function close(server) {
  return new Promise(resolve => server.close(resolve));
}


async function status(port) {
  try {
    const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`);
    return response.ok ? response : null;
  } catch {
    return null;
  }
}

async function readState(path) {
  try {
    return JSON.parse(await readFile(path, 'utf8'));
  } catch {
    return null;
  }
}

function isPidAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function externalIPv4() {
  return Object.values(networkInterfaces())
    .flat()
    .find(address => address
      && (address.family === 'IPv4' || address.family === 4)
      && !address.internal)?.address;
}

function request({ host = '127.0.0.1', port, path, method = 'GET', headers, body, agent }) {
  return new Promise((resolve, reject) => {
    const outgoing = http.request({ host, port, path, method, headers, agent }, res => {
      const chunks = [];
      res.on('data', chunk => chunks.push(chunk));
      res.once('end', () => resolve({
        status: res.statusCode,
        headers: res.headers,
        body: Buffer.concat(chunks).toString(),
      }));
      res.once('error', reject);
    });
    outgoing.once('error', reject);
    outgoing.end(body);
  });
}

test('deployment drain requires proxy authentication and keeps lifecycle identity private', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-deployment-drain-auth-'));
  const configPath = join(dir, 'config.json');
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const publicStatus = await fetch(`http://127.0.0.1:${port}/teamclaude/status`);
    const publicBody = await publicStatus.json();
    assert.equal('lifecycleId' in publicBody, false);

    const internalStatus = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      headers: {
        'x-api-key': 'tc-test',
        'x-teamcodex-status-identity': '1',
      },
    });
    const internalBody = await internalStatus.json();
    assert.equal(typeof internalBody.lifecycleId, 'string');

    const lifecycleOnly = await fetch(`http://127.0.0.1:${port}/teamclaude/deployment/drain`, {
      method: 'POST',
      headers: { 'x-teamcodex-lifecycle-id': internalBody.lifecycleId },
    });
    assert.equal(lifecycleOnly.status, 403);

    const authenticated = await fetch(`http://127.0.0.1:${port}/teamclaude/deployment/drain`, {
      method: 'POST',
      headers: {
        'x-api-key': 'tc-test',
        'x-teamcodex-lifecycle-id': internalBody.lifecycleId,
      },
    });
    assert.equal(authenticated.status, 200);
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('proxy worker crash keeps the listener reachable and replacement serves the next request', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-'));
  const configPath = join(dir, 'config.json');
  const statePath = join(dir, 'config.server.json');
  let upstreamHits = 0;
  let upstreamBody = null;
  const upstream = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    upstreamHits += 1;
    upstreamBody = JSON.parse(Buffer.concat(chunks).toString());
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ type: 'message', content: [{ type: 'text', text: 'continued' }] }));
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const initial = await waitUntil(
      () => readState(statePath),
      'server state was not written',
    );
    assert.equal(initial.pid, child.pid);
    assert.ok(
      Number.isInteger(initial.workerPid),
      'server state must expose a supervised worker PID so a worker crash is distinguishable from a full proxy stop',
    );

    process.kill(initial.workerPid, 'SIGKILL');
    const payload = { model: 'test-model', messages: [{ role: 'user', content: 'continue' }] };
    const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(5000),
    });
    assert.ok(response.status === 200 || response.status === 502,
      'a crash before dispatch may recover transparently; after dispatch it must fail without replay');
    const responseBody = await response.json();
    if (response.status === 200) {
      assert.equal(responseBody.content[0].text, 'continued');
    } else {
      assert.equal(responseBody.error.type, 'proxy_error');
    }
    const hitsBeforeFollowUp = upstreamHits;
    assert.ok(hitsBeforeFollowUp <= 1,
      'the supervisor must not deliver the original POST upstream more than once');
    await waitUntil(
      () => !isPidAlive(initial.workerPid),
      'crashed worker remained alive',
    );

    const recovered = await waitUntil(async () => {
      const next = await readState(statePath);
      return next?.workerPid !== initial.workerPid ? next : null;
    }, 'replacement worker was not recorded');
    assert.equal(recovered.pid, child.pid);
    assert.ok(isPidAlive(recovered.workerPid));

    if (response.status === 502) {
      const nextResponse = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload),
        signal: AbortSignal.timeout(5000),
      });
      assert.equal(nextResponse.status, 200);
      assert.equal((await nextResponse.json()).content[0].text, 'continued');
      assert.equal(upstreamHits, hitsBeforeFollowUp + 1,
        'only the explicit follow-up may create another upstream request');
    } else {
      assert.equal(upstreamHits, 1);
    }
    assert.deepEqual(upstreamBody, payload);
    assert.equal(child.exitCode, null, 'the supervisor process must survive a worker crash');
  } finally {
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('cleanly exited proxy worker restarts without closing the public listener', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-clean-exit-'));
  const configPath = join(dir, 'config.json');
  const statePath = join(dir, 'config.server.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const initial = await waitUntil(() => readState(statePath), 'server state was not written');

    process.kill(initial.workerPid, 'SIGINT');
    await waitUntil(
      () => !isPidAlive(initial.workerPid),
      'cleanly exited worker remained alive',
    );

    const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      signal: AbortSignal.timeout(5000),
    });
    assert.equal(response.status, 200,
      'the supervisor listener must hold requests while a cleanly exited worker is replaced');

    const recovered = await waitUntil(async () => {
      const next = await readState(statePath);
      return next?.workerPid !== initial.workerPid ? next : null;
    }, 'replacement worker was not recorded');
    assert.equal(recovered.pid, child.pid);
    assert.ok(isPidAlive(recovered.workerPid));
    assert.equal(child.exitCode, null,
      'the supervisor process must survive a clean worker exit');
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('unresponsive proxy worker is replaced while the public listener stays available', { timeout: 15000 }, async t => {
  if (process.platform === 'win32') {
    t.skip('SIGSTOP is not available on Windows');
    return;
  }

  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-health-'));
  const configPath = join(dir, 'config.json');
  const statePath = join(dir, 'config.server.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      workerHealthIntervalMs: 50,
      workerHealthTimeoutMs: 100,
      workerHealthFailureThreshold: 2,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });
  let stoppedWorkerPid = null;

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const initial = await waitUntil(() => readState(statePath), 'server state was not written');
    stoppedWorkerPid = initial.workerPid;
    process.kill(stoppedWorkerPid, 'SIGSTOP');

    const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      signal: AbortSignal.timeout(3000),
    });
    assert.equal(response.status, 200,
      'the supervisor must recover a hung worker before Claude Code exhausts its retries');

    const recovered = await waitUntil(async () => {
      const next = await readState(statePath);
      return next?.workerPid !== stoppedWorkerPid ? next : null;
    }, 'unresponsive worker was not replaced');
    assert.ok(isPidAlive(recovered.workerPid));
    assert.equal(child.exitCode, null, 'the public listener must survive worker recovery');
  } finally {
    if (stoppedWorkerPid && isPidAlive(stoppedWorkerPid)) {
      try { process.kill(stoppedWorkerPid, 'SIGKILL'); } catch {}
    }
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor strips request headers nominated by Connection before worker forwarding', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-hop-'));
  const configPath = join(dir, 'config.json');
  let receivedHeaders;
  const upstream = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      receivedHeaders = req.headers;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('{}');
    });
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        accounts: [{ name: 'primary', type: 'apikey', apiKey: 'placeholder' }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const response = await request({
      port,
      path: '/v1/messages',
      method: 'POST',
      headers: {
        connection: 'x-hop-marker',
        'content-type': 'application/json',
        'x-hop-marker': 'must-not-forward',
      },
      body: '{}',
    });
    assert.equal(response.status, 200);
    assert.equal(receivedHeaders['x-hop-marker'], undefined);
  } finally {
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor authenticates keyless native BYOK requests while browser and remote requests stay gated', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-byok-local-'));
  const configPath = join(dir, 'config.json');
  const seen = [];
  const upstream = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    seen.push({ headers: req.headers, body: Buffer.concat(chunks).toString() });
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;
  const body = JSON.stringify({ model: 'claude-opus-5-5', system: '셀비 AI 연결 시험입니다.', messages: [] });
  const send = (headers = {}, host = '127.0.0.1', path = '/byok/v1/messages') => request({
    host, port, path, method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body,
  });
  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        byok: { enabled: true, apiKey: 'byok-test-secret-0123456789', minUsableAccounts: 0, allowLocalWithoutKey: true },
        accounts: [{ name: 'primary', type: 'apikey', apiKey: 'fixture-upstream' }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    assert.equal((await send()).status, 200);
    assert.equal(seen.length, 1);
    assert.equal(seen[0].headers['x-api-key'], 'fixture-upstream');
    assert.equal(JSON.parse(seen[0].body).system[1].text, '셀비 AI 연결 시험입니다.');
    for (const headers of [
      { origin: 'https://example.test' },
      { 'sec-fetch-mode': 'cors' },
      { 'content-type': 'text/plain' },
      { 'x-api-key': 'wrong-key' },
    ]) assert.equal((await send(headers)).status, 401);
    const host = externalIPv4();
    if (host) {
      assert.equal((await send({}, host)).status, 401);
      assert.equal((await send({ authorization: 'Bearer tc-test' }, host)).status, 401);
    }
    assert.equal(seen.length, 1, 'unauthenticated requests must not reach upstream');
    assert.equal((await send({}, '127.0.0.1', '/v1/messages')).status, 200);
    assert.equal(seen[1].body, body, 'ordinary Claude Code request bytes stay unchanged');
  } finally {
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor preserves proxy API-key authentication for remote clients', { timeout: 15000 }, async t => {
  const host = externalIPv4();
  if (!host) {
    t.skip('no non-loopback IPv4 interface is available');
    return;
  }

  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-auth-'));
  const configPath = join(dir, 'config.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-remote-auth' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [{ name: 'operator@example.test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const unauthenticated = await request({
      host,
      port,
      path: '/teamclaude/status',
    });
    assert.equal(unauthenticated.status, 401);
    assert.equal(JSON.parse(unauthenticated.body).error.type, 'authentication_error');
    assert.equal(unauthenticated.headers['x-teamcodex-active-requests'], undefined);
    assert.equal(unauthenticated.headers['x-teamcodex-source-hash'], undefined);
    assert.equal(unauthenticated.headers['x-teamcodex-deployment-draining'], undefined);

    const slowUnauthenticated = await new Promise((resolve, reject) => {
      let resolved = false;
      const pending = http.request({
        host,
        port,
        path: '/v1/messages',
        method: 'POST',
        headers: { 'transfer-encoding': 'chunked' },
      }, response => {
        response.resume();
        response.once('end', () => {
          resolved = true;
          resolve({
            status: response.statusCode,
            connection: response.headers.connection,
          });
        });
      });
      pending.once('error', err => {
        if (!resolved) reject(err);
      });
      pending.write('1');
    });
    assert.deepEqual(slowUnauthenticated, { status: 401, connection: 'close' });

    const authenticated = await request({
      host,
      port,
      path: '/teamclaude/status',
      headers: { 'x-api-key': 'tc-remote-auth' },
    });
    assert.equal(authenticated.status, 200);
    const authenticatedBody = JSON.parse(authenticated.body);
    assert.equal(authenticatedBody.accounts.length, 1);
    assert.equal('currentAccount' in authenticatedBody, false);
    assert.equal('name' in authenticatedBody.accounts[0], false);
    assert.doesNotMatch(authenticated.body, /operator@example\.test/);

    const spoofedIdentity = await request({
      host,
      port,
      path: '/teamclaude/status',
      headers: {
        'x-api-key': 'tc-remote-auth',
        'x-teamcodex-status-identity': '1',
      },
    });
    const spoofedIdentityBody = JSON.parse(spoofedIdentity.body);
    assert.equal(spoofedIdentity.status, 200);
    assert.equal('lifecycleId' in spoofedIdentityBody, false);
    assert.equal('currentAccountUuid' in spoofedIdentityBody, false);
    assert.equal('accountUuid' in spoofedIdentityBody.accounts[0], false);
    assert.equal('currentAccount' in spoofedIdentityBody, false);
    assert.equal('name' in spoofedIdentityBody.accounts[0], false);
    assert.doesNotMatch(spoofedIdentity.body, /operator@example\.test/);

    const nominatedIdentity = await request({
      host,
      port,
      path: '/teamclaude/status',
      headers: {
        connection: 'x-teamcodex-status-identity',
        'x-api-key': 'tc-remote-auth',
        'x-teamcodex-status-identity': '1',
      },
    });
    const nominatedIdentityBody = JSON.parse(nominatedIdentity.body);
    assert.equal(nominatedIdentity.status, 200);
    assert.equal('lifecycleId' in nominatedIdentityBody, false);
    assert.equal('currentAccountUuid' in nominatedIdentityBody, false);
    assert.equal('accountUuid' in nominatedIdentityBody.accounts[0], false);
    assert.equal('currentAccount' in nominatedIdentityBody, false);
    assert.equal('name' in nominatedIdentityBody.accounts[0], false);
    assert.doesNotMatch(nominatedIdentity.body, /operator@example\.test/);
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor rejects remote account rotation even with a valid proxy API key', {
  timeout: 15000,
}, async t => {
  const host = externalIPv4();
  if (!host) {
    t.skip('no non-loopback IPv4 interface is available');
    return;
  }

  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-rotate-auth-'));
  const configPath = join(dir, 'config.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-remote-rotate' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [
        { name: 'account-a', type: 'apikey', apiKey: 'fixture-a' },
        { name: 'account-b', type: 'apikey', apiKey: 'fixture-b' },
      ],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const before = await request({
      host: '127.0.0.1',
      port,
      path: '/teamclaude/status',
      headers: {
        'x-api-key': 'tc-remote-rotate',
        'x-teamcodex-status-identity': '1',
      },
    });
    const beforeAccount = JSON.parse(before.body).currentAccount;

    const blocked = await request({
      host,
      port,
      path: '/teamclaude/rotate',
      method: 'POST',
      headers: { 'x-api-key': 'tc-remote-rotate' },
    });
    const blockedReload = await request({
      host,
      port,
      path: '/teamclaude/reload',
      method: 'POST',
      headers: { 'x-api-key': 'tc-remote-rotate' },
    });
    const recoveryEnv = buildClaudeRecoveryEnv({
      ANTHROPIC_BASE_URL: `http://127.0.0.1:${port}`,
    }, 'account-b');
    const blockedRecoveryRoute = await request({
      host,
      port,
      path: '/v1/messages',
      method: 'POST',
      headers: {
        'x-api-key': 'tc-remote-rotate',
        authorization: `Bearer ${recoveryEnv.ANTHROPIC_AUTH_TOKEN}`,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
    });
    const proxyKey = JSON.parse(await readFile(configPath, 'utf8')).proxy.apiKey;
    const malformedRecoveryRoutes = await Promise.all(malformedRecoveryHeaders().map(authorization => request({
      host,
      port,
      path: '/v1/messages',
      method: 'POST',
      headers: {
        'x-api-key': proxyKey,
        authorization,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
    })));

    const after = await request({
      host: '127.0.0.1',
      port,
      path: '/teamclaude/status',
      headers: {
        'x-api-key': 'tc-remote-rotate',
        'x-teamcodex-status-identity': '1',
      },
    });
    assert.equal(blocked.status, 403);
    assert.equal(JSON.parse(blocked.body).error.type, 'permission_error');
    assert.equal(blockedReload.status, 403);
    assert.equal(blockedRecoveryRoute.status, 403);
    assert.deepEqual(
      malformedRecoveryRoutes.map(result => result.status),
      [403, 403, 403, 403, 403, 403],
    );
    assert.equal(JSON.parse(after.body).currentAccount, beforeAccount);
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor rejects malformed loopback recovery markers before worker routing', {
  timeout: 15000,
}, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-local-recovery-'));
  const configPath = join(dir, 'config.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-local-recovery' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [
        { name: 'account-a', type: 'apikey', apiKey: 'fixture-a' },
      ],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const malformedRecoveryRoutes = await Promise.all(malformedRecoveryHeaders().map(authorization => request({
      port,
      path: '/v1/messages',
      method: 'POST',
      headers: {
        authorization,
        'content-type': 'application/json',
      },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
    })));

    assert.deepEqual(
      malformedRecoveryRoutes.map(result => result.status),
      [403, 403, 403, 403, 403, 403],
    );
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor preserves worker session affinity for a public keep-alive connection', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-supervisor-affinity-'));
  const configPath = join(dir, 'config.json');
  const served = [];
  const stray = [];
  const reset = String(Math.floor((Date.now() + 60 * 60 * 1000) / 1000));
  const upstream = http.createServer((req, res) => {
    // Only the proxy's requests carry an account key. The kernel may hand this upstream a port another test released
    // and still sends to (2026-11-29, chw-wsl: a sixth request once in 15 concurrent runs); those are not counted.
    const key = req.headers['x-api-key'];
    if (key !== 'account-a' && key !== 'account-b') { stray.push(`${req.method} ${req.url}`); res.writeHead(404); res.end(); return; }
    served.push(key);
    res.writeHead(200, {
      'content-type': 'application/json',
      'anthropic-ratelimit-unified-5h-utilization': '0.1',
      'anthropic-ratelimit-unified-5h-reset': reset,
    });
    res.end('{"ok":true}');
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  const call = () => request({
    port,
    path: '/v1/messages',
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: '{}',
    agent,
  });

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        reevalIntervalMs: 1,
        accounts: [
          { name: 'api-a', type: 'apikey', apiKey: 'account-a' },
          { name: 'api-b', type: 'apikey', apiKey: 'account-b' },
        ],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: {
          ...process.env,
          TEAMCLAUDE_PROVIDER: 'anthropic',
          TEAMCLAUDE_CONFIG: configPath,
        },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    await call();
    await call();
    await call();
    await delay(5);
    await call();
    await call();

    assert.equal(new Set(served.slice(0, 2)).size, 2, 'cold-start warm-up must measure both accounts');
    assert.equal(served.length, 5, `served ${JSON.stringify(served)}, stray ${JSON.stringify(stray)}`);
    assert.ok(
      served.slice(2).every(key => key === served[2]),
      'all measured turns on one public keep-alive socket must retain one worker account',
    );
  } finally {
    agent.destroy();
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('teamclaude run starts a missing proxy before launching Claude Code', { timeout: 15000 }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-run-autostart-'));
  const configPath = join(dir, 'config.json');
  const fakeClaude = join(dir, 'claude');
  await writeFile(fakeClaude, `#!/usr/bin/env node
const response = await fetch(process.env.ANTHROPIC_BASE_URL + '/teamclaude/status');
const body = await response.json();
console.log(JSON.stringify({ ok: response.ok, accounts: body.accounts.length }));
`);
  await chmod(fakeClaude, 0o755);

  const env = {
    ...process.env,
    PATH: `${dir}:${process.env.PATH}`,
    TEAMCLAUDE_PROVIDER: 'anthropic',
    TEAMCLAUDE_CONFIG: configPath,
  };
  delete env.TEAMCLAUDE_SESSION_SUPERVISED;

  let runChild;
  try {
    let stdout = '';
    let stderr = '';
    let closed;
    ({ child: runChild, closed } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: 'http://127.0.0.1:9',
        activeWarmup: false,
        accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
      }));
      const child = spawn(process.execPath, [entry, 'run'], {
        env,
        signal: t.signal,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      child.stdout.setEncoding('utf8');
      child.stderr.setEncoding('utf8');
      stdout = '';
      stderr = '';
      child.stdout.on('data', chunk => { stdout += chunk; });
      child.stderr.on('data', chunk => { stderr += chunk; });
      // `run` may end while the helper still checks the port: listen for 'close' before it can fire.
      return { configPath, child, closed: once(child, 'close') };
    }));
    const [exitCode, signal] = await closed;
    assert.equal(signal, null, stderr);
    assert.equal(exitCode, 0, stderr);
    assert.deepEqual(JSON.parse(stdout.trim()), { ok: true, accounts: 1 });
    const statePath = join(dir, 'config.server.json');
    const state = await readState(statePath);
    assert.ok(state?.lifecycle?.supervisor);
    for (const invalidIdentity of [
      { ...state.lifecycle.supervisor, startedAt: 'invalid-start-time' },
      // another live process's start token (this test runner's): a pid reused by a later process looks like this
      { ...state.lifecycle.supervisor, startedAt: processStartToken(process.pid) },
    ]) {
      await writeFile(statePath, JSON.stringify({
        ...state,
        lifecycle: { ...state.lifecycle, supervisor: invalidIdentity },
      }));
      const rejected = spawnSync(process.execPath, [entry, 'stop'], {
        encoding: 'utf8', env, timeout: 10000,
      });
      assert.equal(rejected.status, 1, rejected.stderr);
      assert.match(rejected.stderr, /lifecycle identity could not be verified/);
      assert.equal(isPidAlive(state.pid), true);
    }
    await writeFile(statePath, JSON.stringify(state));
    const stopped = spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8', env, timeout: 10000,
    });
    assert.equal(stopped.status, 0, stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'auto-started supervisor did not exit');
  } finally {
    if (runChild) await stopChild(runChild);
    const left = await readState(join(dir, 'config.server.json'));
    spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8',
      env,
      timeout: 10000,
    });
    // `run` started this supervisor detached: when the test failed before its own stop (or that stop was
    // refused), end the recorded pids so the server does not outlive the test.
    for (const pid of [left?.pid, left?.workerPid]) {
      if (Number.isInteger(pid) && pid > 1 && isPidAlive(pid)) try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ }
    }
    await rm(dir, { recursive: true, force: true });
  }
});

test('stop refuses a cross-wired state when listener ownership cannot be verified', { timeout: 20000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-owner-required-'));
  const children = [];
  const configs = [];
  try {
    for (const name of ['first', 'second']) {
      const configPath = join(dir, `${name}.json`);
      const env = { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath };
      delete env.TEAMCLAUDE_SESSION_SUPERVISED;
      const { port, child } = await serveOnFreePort(async port => {
        await writeFile(configPath, JSON.stringify({
          proxy: { port, apiKey: 'tc-test' },
          upstream: 'http://127.0.0.1:9',
          activeWarmup: false,
          accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
        }));
        return { configPath, child: spawn(process.execPath, [entry, 'server'], { env, stdio: 'ignore' }) };
      });
      children.push(child);
      await waitUntil(() => status(port), `${name} proxy did not start`);
      const statePath = join(dir, `${name}.server.json`);
      const state = await waitUntil(() => readState(statePath), `${name} state was not written`);
      configs.push({ env, state, statePath, port });
    }
    const [first, second] = configs;
    await writeFile(second.statePath, JSON.stringify({
      ...second.state,
      pid: first.state.pid,
      lifecycle: { ...second.state.lifecycle, supervisor: first.state.lifecycle.supervisor },
    }));
    const bin = join(dir, 'bin');
    await mkdir(bin);
    for (const [exitCode, output] of [
      [1, ''], [0, ''], [1, String(first.state.pid)],
      [0, `${first.state.pid}invalid`], [0, `${first.state.pid}\n${second.state.pid}`],
    ]) {
      await writeFile(join(bin, 'lsof'), `#!/bin/sh\nprintf '%s\\n' '${output}'\nexit ${exitCode}\n`, { mode: 0o755 });
      const rejected = spawnSync(process.execPath, [entry, 'stop'], {
        env: { ...second.env, PATH: `${bin}:${process.env.PATH}` },
        encoding: 'utf8', timeout: 10000,
      });
      assert.equal(rejected.status, 1, rejected.stdout + rejected.stderr);
      assert.match(rejected.stderr, /lifecycle identity could not be verified/);
      for (const { state, port } of configs) {
        assert.equal(isPidAlive(state.pid), true, 'neither supervisor may receive a signal');
        assert.ok(await status(port), 'both listeners must remain available');
      }
    }
    await writeFile(second.statePath, JSON.stringify(second.state));
    const stopped = spawnSync(process.execPath, [entry, 'stop'], {
      env: second.env, encoding: 'utf8', timeout: 10000,
    });
    assert.equal(stopped.status, 0, stopped.stderr);
    assert.equal(isPidAlive(first.state.pid), true);
    await waitUntil(() => !isPidAlive(second.state.pid), 'verified supervisor did not exit');
  } finally {
    for (const child of children) await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

// A `ps` in front of the real one that rewrites `lstart`: `shift` moves it +3 s on every call (what a wall-clock
// step does to every live process's lstart on Linux, 2026-11-29 chw-wsl), `fixed:<lstart>` prints that value.
async function fakePs(dir, mode) {
  const bin = join(dir, 'bin');
  await mkdir(bin, { recursive: true });
  const real = spawnSync('sh', ['-c', 'command -v ps'], { encoding: 'utf8' }).stdout.trim();
  await writeFile(join(bin, 'ps-mode'), mode);
  await writeFile(join(bin, 'ps'), `#!${process.execPath}
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const mode = fs.readFileSync(path.join(__dirname, 'ps-mode'), 'utf8');
const counter = path.join(__dirname, 'ps-calls');
const r = spawnSync(${JSON.stringify(real)}, process.argv.slice(2), { encoding: 'utf8' });
let out = r.stdout ?? '';
if (process.argv.includes('lstart=')) {
  const n = (Number(fs.existsSync(counter) ? fs.readFileSync(counter, 'utf8') : 0) || 0) + 1;
  fs.writeFileSync(counter, String(n));
  const D = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
  const M = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const two = v => String(v).padStart(2, '0');
  const fmt = d => D[d.getDay()] + ' ' + M[d.getMonth()] + ' ' + String(d.getDate()).padStart(2, ' ') + ' '
    + two(d.getHours()) + ':' + two(d.getMinutes()) + ':' + two(d.getSeconds()) + ' ' + d.getFullYear();
  out = out.replace(/[A-Z][a-z]{2} [A-Z][a-z]{2} [ \\d]\\d \\d\\d:\\d\\d:\\d\\d \\d{4}/, m => (mode.startsWith('fixed:')
    ? mode.slice(6) : fmt(new Date(Date.parse(m) + 3000 * n))));
}
process.stdout.write(out);
process.stderr.write(r.stderr ?? '');
process.exit(r.status ?? 1);
`, { mode: 0o755 });
  return bin;
}

async function startPlainServer(dir, extraEnv = {}) {
  const configPath = join(dir, 'config.json');
  const env = { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath, ...extraEnv };
  delete env.TEAMCLAUDE_SESSION_SUPERVISED;
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    return { configPath, child: spawn(process.execPath, [entry, 'server'], { env, stdio: 'ignore' }) };
  });
  const statePath = join(dir, 'config.server.json');
  const state = await waitUntil(() => readState(statePath), 'state was not written');
  return { child, env, port, state, statePath };
}

test('stop accepts a verified supervisor whose recorded parent is another live process (ppid is not identity)', { timeout: 20000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-ppid-'));
  const sleeper = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 60000)'], { stdio: 'ignore' });
  let server;
  try {
    server = await startPlainServer(dir);
    const { state, statePath, env } = server;
    assert.notEqual(state.lifecycle.supervisor.ppid, sleeper.pid);
    await writeFile(statePath, JSON.stringify({
      ...state, lifecycle: { ...state.lifecycle, supervisor: { ...state.lifecycle.supervisor, ppid: sleeper.pid } },
    }));
    const stopped = spawnSync(process.execPath, [entry, 'stop'], { encoding: 'utf8', env, timeout: 10000 });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'verified supervisor did not exit');
  } finally {
    sleeper.kill('SIGKILL');
    if (server) await stopChild(server.child);
  }
});

test('Linux: stop verifies the server although ps lstart moves with every clock step', {
  timeout: 20000, skip: !existsSync('/proc/self/stat') && 'no /proc on this machine',
}, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-clockstep-'));
  const bin = await fakePs(dir, 'shift');
  let server;
  try {
    server = await startPlainServer(dir, { PATH: `${bin}:${process.env.PATH}` });
    const stopped = spawnSync(process.execPath, [entry, 'stop'], { encoding: 'utf8', env: server.env, timeout: 10000 });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(server.state.pid), 'verified supervisor did not exit');
    assert.match(server.state.lifecycle.supervisor.startedAt, /^linux:[0-9a-f-]{36}:\d+$/, 'recorded the /proc token');
  } finally {
    if (server) await stopChild(server.child);
  }
});

test('a state file from a server before the start token (ps lstart form) is still verified the old way', { timeout: 20000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-legacy-'));
  const recorded = 'Sun Nov 29 09:02:08 2026';
  let server;
  try {
    server = await startPlainServer(dir);
    const { state, statePath, env } = server;
    await writeFile(statePath, JSON.stringify({
      ...state, lifecycle: { ...state.lifecycle, supervisor: { ...state.lifecycle.supervisor, startedAt: recorded } },
    }));
    const other = await fakePs(join(dir, 'other'), 'fixed:Sun Nov 29 09:02:09 2026');
    const rejected = spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8', env: { ...env, PATH: `${other}:${process.env.PATH}` }, timeout: 10000,
    });
    assert.equal(rejected.status, 1, rejected.stdout + rejected.stderr);
    assert.match(rejected.stderr, /lifecycle identity could not be verified/);
    assert.equal(isPidAlive(state.pid), true);
    const same = await fakePs(join(dir, 'same'), `fixed:${recorded}`);
    const stopped = spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8', env: { ...env, PATH: `${same}:${process.env.PATH}` }, timeout: 10000,
    });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'verified supervisor did not exit');
  } finally {
    if (server) await stopChild(server.child);
  }
});

// Every unverified-lifecycle refusal used to print the same line, so three refusals on 2026-11-29 could not be told
// apart. Each check now names itself with what was recorded and what is there now. The verdict is unchanged: each
// case is still refused and the server keeps running; the untouched state file still stops it.
test('a stop refusal names the check that failed, with the recorded and current values', { timeout: 60000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-refusal-'));
  let server;
  try {
    server = await startPlainServer(dir);
    const { state, statePath, env } = server;
    const sup = state.lifecycle.supervisor;
    const psOnly = join(dir, 'ps-only');                  // ps but no lsof
    await mkdir(psOnly);
    await symlink(spawnSync('sh', ['-c', 'command -v ps'], { encoding: 'utf8' }).stdout.trim(), join(psOnly, 'ps'));
    const psFails = join(dir, 'ps-fails');                // a ps that finds nothing
    await mkdir(psFails);
    await writeFile(join(psFails, 'ps'), '#!/bin/sh\nexit 1\n', { mode: 0o755 });
    const otherToken = processStartToken(process.pid);
    const cases = [
      [{ ...state, lifecycle: undefined }, {}, /\(the server state file has no valid lifecycle record\)/],
      [{ ...state, pid: process.pid }, {}, new RegExp(`\\(the state file's pid ${process.pid} is not the port owner \\(pid ${state.pid}\\)\\)`)],
      [{ ...state, port: CLOSED_PORT }, {}, new RegExp(`\\(the state file's port ${CLOSED_PORT} is not the port found \\(${state.port}\\)\\)`)],
      [{ ...state, config: '/elsewhere/config.json' }, {}, /\(the state file's config \/elsewhere\/config\.json is not this config \(.*config\.json\)\)/],
      [{ ...state, lifecycle: { ...state.lifecycle, supervisor: { ...sup, startedAt: '' } } }, {}, /\(the lifecycle record holds no process identity\)/],
      [{ ...state, lifecycle: { ...state.lifecycle, supervisor: { ...sup, startedAt: otherToken } } }, {},
        new RegExp(`\\(pid ${state.pid}'s start token was ${otherToken}, now ${sup.startedAt}\\)`)],
      [{ ...state, lifecycle: { ...state.lifecycle, supervisor: { ...sup, command: 'node elsewhere.js server' } } }, {},
        new RegExp(`\\(pid ${state.pid}'s command was "node elsewhere\\.js server", now "`)],
      [{ ...state, lifecycle: { ...state.lifecycle, id: 'f'.repeat(32) } }, {},
        new RegExp(`\\(the server on port ${state.port} did not answer with the recorded lifecycle id \\(it answered with another one\\)\\)`)],
      [state, { PATH: psFails }, new RegExp(`\\(pid ${state.pid} could not be read: ps found no process \\(exit 1\\)\\)`)],
      [state, { PATH: psOnly }, new RegExp(`\\(lsof did not name the owner of port ${state.port} \\(pid ${state.pid} comes from the state file\\)\\)`)],
    ];
    for (const [written, extraEnv, expected] of cases) {
      await writeFile(statePath, JSON.stringify(written));
      const rejected = spawnSync(process.execPath, [entry, 'stop'], { encoding: 'utf8', env: { ...env, ...extraEnv }, timeout: 15000 });
      assert.equal(rejected.status, 1, rejected.stdout + rejected.stderr);
      assert.match(rejected.stderr, /Refusing to signal pid \d+: lifecycle identity could not be verified \(/);
      assert.match(rejected.stderr, expected);
      assert.equal(isPidAlive(state.pid), true, 'a refused stop sends no signal');
    }
    await writeFile(statePath, JSON.stringify(state));
    const stopped = spawnSync(process.execPath, [entry, 'stop'], { encoding: 'utf8', env, timeout: 15000 });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'verified supervisor did not exit');
  } finally {
    if (server) await stopChild(server.child);
  }
});

// The lookup's time (2026-11-29, decision 2): one Date.now() budget of 1.5 s used to cover discovery, lsof, ps AND the
// lifecycle-id probe, so slow earlier steps — or a wall-clock step — left the probe no time and a verifiable server
// was refused without being asked. Now elapsed time is monotonic and the probe has its own budget.
async function slowPs(dir, ms) {                          // a ps that answers like the real one, ms later
  const bin = join(dir, 'slow-ps');
  await mkdir(bin, { recursive: true });
  const real = spawnSync('sh', ['-c', 'command -v ps'], { encoding: 'utf8' }).stdout.trim();
  await writeFile(join(bin, 'ps'), `#!/bin/sh\nsleep ${ms / 1000}\nexec ${real} "$@"\n`, { mode: 0o755 });
  return bin;
}

test('slow lookup steps no longer spend the lifecycle-id probe: the id is asked and stop succeeds', { timeout: 30000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-slow-steps-'));
  let server;
  try {
    server = await startPlainServer(dir);
    const { state, env } = server;
    // 250 ms per lookup budget; ps alone takes 400 ms, so discovery + lsof + ps spend it before the id probe.
    const stopped = spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8', timeout: 20000,
      env: { ...env, TEAMCLAUDE_STATUS_PROBE_TIMEOUT_MS: '250', PATH: `${await slowPs(dir, 400)}:${process.env.PATH}` },
    });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'verified supervisor did not exit');
  } finally {
    if (server) await stopChild(server.child);
  }
});

test('a wall-clock step during the lookup changes nothing: stop still finds, verifies and stops the server', { timeout: 30000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-wallstep-'));
  let server;
  try {
    server = await startPlainServer(dir);
    const { state, env } = server;
    // Every Date.now() in the stop command reads 3 s later than the one before (a WSL clock step on every call).
    const jump = join(dir, 'wall-step.mjs');
    await writeFile(jump, 'const real = Date.now; let n = 0; Date.now = () => real() + 3000 * n++;\n');
    const stopped = spawnSync(process.execPath, [entry, 'stop'], {
      encoding: 'utf8', timeout: 20000,
      env: { ...env, NODE_OPTIONS: `${process.env.NODE_OPTIONS || ''} --import=${pathToFileURL(jump).href}`.trim() },
    });
    assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
    assert.match(stopped.stdout, /Stopped TeamClaude server/, stopped.stdout + stopped.stderr);
    await waitUntil(() => !isPidAlive(state.pid), 'verified supervisor did not exit');
  } finally {
    if (server) await stopChild(server.child);
  }
});

test('a lifecycle-id probe with no answer in its own budget is refused, and the line says whom it asked and how long', { timeout: 30000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-identity-id-timeout-'));
  // A process whose command is `node <index.js> server` (so it passes the server-command check) but whose preload
  // serves a TeamClaude-shaped status and never answers the identity request; index.js itself never runs.
  const preload = join(dir, 'silent-identity.mjs');
  const portFile = join(dir, 'port');
  await writeFile(preload, `import http from 'node:http';
import { writeFileSync } from 'node:fs';
const server = http.createServer((req, res) => {
  if (req.headers['x-teamcodex-status-identity']) return; // never answered
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ accounts: [], switchThreshold: 0.98 }));
});
server.listen(0, '127.0.0.1', () => writeFileSync(${JSON.stringify(portFile)}, String(server.address().port)));
await new Promise(() => {});
`);
  const fake = spawn(process.execPath, [entry, 'server'], {
    env: { ...process.env, NODE_OPTIONS: `${process.env.NODE_OPTIONS || ''} --import=${pathToFileURL(preload).href}`.trim() }, stdio: 'ignore',
  });
  try {
    const port = Number(await waitUntil(() => readFile(portFile, 'utf8').catch(() => null), 'the fake listener did not start'));
    const configPath = join(dir, 'config.json');
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' }, upstream: 'http://127.0.0.1:9', activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }));
    const ps = spawnSync('ps', ['-o', 'ppid=', '-o', 'command=', '-p', String(fake.pid)], { encoding: 'utf8' }).stdout.trim();
    const [, ppid, command] = ps.match(/^(\d+)\s+([\s\S]+)$/);
    const supervisor = { pid: fake.pid, ppid: Number(ppid), startedAt: processStartToken(fake.pid), command: command.trim() };
    await writeFile(join(dir, 'config.server.json'), JSON.stringify({
      pid: fake.pid, workerPid: null, port, config: configPath, startedAt: new Date().toISOString(),
      lifecycle: { version: 1, id: 'a'.repeat(32), supervisor },
    }));
    const env = { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath, TEAMCLAUDE_STATUS_PROBE_TIMEOUT_MS: '300' };
    delete env.TEAMCLAUDE_SESSION_SUPERVISED;
    const rejected = spawnSync(process.execPath, [entry, 'stop'], { encoding: 'utf8', env, timeout: 20000 });
    assert.equal(rejected.status, 1, rejected.stdout + rejected.stderr);
    assert.match(rejected.stderr, new RegExp(`Refusing to signal pid ${fake.pid}: lifecycle identity could not be verified `
      + `\\(asked the server on port ${port} for its lifecycle id \\(GET /teamclaude/status\\) and got no answer in 300 ms\\)`));
    assert.equal(isPidAlive(fake.pid), true, 'a refused stop sends no signal');
  } finally {
    await stopChild(fake);
  }
});

test('CLI remove reloads the live worker while preserving the public supervisor', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-live-remove-'));
  const configPath = join(dir, 'config.json');
  const statePath = join(dir, 'config.server.json');
  const localizedSource = join(dir, '한글');
  await symlink(dirname(entry), localizedSource, 'dir');
  const localizedEntry = join(localizedSource, 'index.js');
  const bin = join(dir, 'bin');
  await mkdir(bin);
  const realLsof = spawnSync('which', ['lsof'], { encoding: 'utf8' }).stdout.trim();
  assert.ok(realLsof, 'lsof is required to verify the listener owner');
  await writeFile(join(bin, 'lsof'), `#!/usr/bin/env node
const { spawnSync } = require('node:child_process');
const args = process.argv.slice(2);
const filesystemLookupDelayMs = args.includes('-b') ? 0 : 1700;
setTimeout(() => {
  const result = spawnSync(${JSON.stringify(realLsof)}, args, { stdio: 'inherit' });
  process.exit(result.status ?? 1);
}, filesystemLookupDelayMs);
`, { mode: 0o755 });
  const locales = spawnSync('locale', ['-a'], { encoding: 'utf8' }).stdout;
  const utf8Locale = locales.split('\n').find(locale => /^ko_KR\.UTF-?8$/i.test(locale))
    || locales.split('\n').find(locale => /UTF-?8/i.test(locale));
  const env = {
    ...process.env,
    ...(utf8Locale ? { LC_ALL: utf8Locale } : {}),
    TEAMCLAUDE_CONFIG: configPath,
    PATH: `${bin}:${process.env.PATH}`,
  };
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      accounts: [
        { name: 'keep', type: 'apikey', apiKey: 'key-a' },
        { name: 'remove-me', type: 'apikey', apiKey: 'key-b' },
      ],
    }));
    const child = spawn(process.execPath, [localizedEntry, 'server'], {
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const initial = await waitUntil(() => readState(statePath), 'server state was not written');

    const result = spawnSync(process.execPath, [entry, 'remove', 'remove-me'], {
      encoding: 'utf8',
      env,
      timeout: 10_000,
    });
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /Applied to the running server without restarting/);

    const reloaded = await waitUntil(async () => {
      const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
        headers: {
          'x-api-key': 'tc-test',
          'x-teamcodex-status-identity': '1',
        },
      });
      if (!response) return null;
      const body = await response.json();
      const state = await readState(statePath);
      return body.accounts.length === 1
        ? { body, state }
        : null;
    }, 'live worker did not apply the removed account');

    assert.equal(reloaded.state.pid, initial.pid, 'public supervisor PID must stay stable');
    assert.equal(reloaded.state.pid, child.pid);
    assert.equal(reloaded.state.workerPid, initial.workerPid,
      'account-only reload must preserve the worker and active connections');
    assert.deepEqual(reloaded.body.accounts.map(account => account.name), ['keep']);

    const removeLast = spawnSync(process.execPath, [entry, 'remove', 'keep'], {
      encoding: 'utf8',
      env,
      timeout: 10_000,
    });
    assert.equal(removeLast.status, 0, removeLast.stderr);
    await waitUntil(async () => {
      const response = await status(port);
      if (!response) return false;
      return (await response.json()).accounts.length === 0;
    }, 'last account removal was not applied live');
    const unavailable = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
      signal: AbortSignal.timeout(2000),
    });
    assert.equal(unavailable.status, 429, 'zero-account proxy must fail promptly, not hang');
    assert.equal((await readState(statePath)).workerPid, initial.workerPid);
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('SIGHUP replaces a same-name account when its UUID changes', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-live-identity-'));
  const configPath = join(dir, 'config.json');
  const statePath = join(dir, 'config.server.json');
  const reset = String(Math.floor((Date.now() + 3600_000) / 1000));
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, {
      'content-type': 'application/json',
      'anthropic-ratelimit-unified-5h-utilization': '0.73',
      'anthropic-ratelimit-unified-5h-reset': reset,
    });
    res.end(JSON.stringify({ ok: true }));
  });
  const upstreamPort = await listen(upstream);
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  let port;
  let child;
  let output = '';
  let errors = '';

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        accounts: [{
          name: 'same-name',
          type: 'oauth',
          accountUuid: 'old-uuid',
          accessToken: 'old-placeholder',
          refreshToken: 'old-placeholder',
          expiresAt: Date.now() + 3600_000,
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    child.stdout.on('data', chunk => { output += chunk; });
    child.stderr.on('data', chunk => { errors += chunk; });
    try {
      await waitUntil(() => status(port), 'proxy did not start');
    } catch (err) {
      throw new Error(`${err.message}: ${errors}`);
    }
    const initial = await waitUntil(() => readState(statePath), 'server state was not written');
    const measured = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
    });
    assert.equal(measured.status, 200);
    const before = await status(port).then(response => response.json());
    assert.equal(before.accounts[0].quota.unified5h, 0.73);

    const disk = JSON.parse(await readFile(configPath, 'utf8'));
    disk.accounts[0] = {
      ...disk.accounts[0],
      accountUuid: 'new-uuid',
      accessToken: 'new-placeholder',
      refreshToken: 'new-placeholder',
    };
    await writeFile(configPath, JSON.stringify(disk));
    process.kill(initial.workerPid, 'SIGHUP');
    try {
      await waitUntil(
        () => output.includes('Applied account config without restarting the worker'),
        'worker did not finish the account reload',
      );
    } catch (err) {
      throw new Error(`${err.message}\nstdout: ${output}\nstderr: ${errors}`);
    }

    const after = await status(port).then(response => response.json());
    assert.equal(after.accounts.length, 1);
    assert.equal(after.accounts[0].status, 'active');
    assert.equal(after.accounts[0].quota.unified5h, null,
      'a replacement identity must start with fresh quota instead of inheriting the old account state');
    assert.equal((await readState(statePath)).workerPid, initial.workerPid,
      'identity replacement should not restart the worker');
  } finally {
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor buffer budget limits the double-buffered public request count', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-public-budget-'));
  const configPath = join(dir, 'config.json');
  const maxRequestBytes = 1024;
  const maxBufferedRequestBytes = 2048;
  const heldBody = Buffer.alloc(maxRequestBytes, 'x');
  const overflowBody = Buffer.from('x');
  assert.equal(heldBody.length, maxRequestBytes);
  assert.equal(heldBody.length * 2, maxBufferedRequestBytes);
  assert.equal(overflowBody.length, 1);
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    if (upstreamHits === 1) return;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  let port;
  let child;
  const firstAbort = new AbortController();
  let first = null;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxConcurrentPerAccount: 8,
        overflowQueueMaxDepth: 8,
        maxRequestBytes,
        maxBufferedRequestBytes,
        accounts: [{
          name: 'budget-account',
          type: 'oauth',
          accountUuid: 'budget-uuid',
          accessToken: 'budget-placeholder',
          refreshToken: 'budget-placeholder',
          expiresAt: Date.now() + 3600_000,
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    first = fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream' },
      body: heldBody,
      signal: firstAbort.signal,
    }).catch(() => null);
    await waitUntil(() => upstreamHits === 1, 'first request did not reach upstream');

    const second = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream' },
      body: overflowBody,
      signal: AbortSignal.timeout(2000),
    });
    assert.equal(second.status, 429);
    assert.equal(upstreamHits, 1, 'supervisor must reject before a second buffered worker request');
  } finally {
    firstAbort.abort();
    if (first) await first;
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor admits five small held POSTs by actual request byte budget', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-public-actual-budget-'));
  const configPath = join(dir, 'config.json');
  const heldResponses = [];
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    if (upstreamHits <= 4) {
      heldResponses.push(res);
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;
  let childStderr = '';
  const heldRequests = [];

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxConcurrentPerAccount: 8,
        overflowQueueMaxDepth: 0,
        maxRequestBytes: 1024,
        maxBufferedRequestBytes: 8192,
        accounts: [{
          name: 'actual-budget-account',
          type: 'oauth',
          accountUuid: 'actual-budget-uuid',
          accessToken: 'x',
          refreshToken: 'x',
          expiresAt: Date.now() + 3600_000,
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      childStderr = '';
      child.stderr.on('data', chunk => { childStderr += chunk; });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start').catch(err => {
      err.message += `: ${childStderr.trim()}`;
      throw err;
    });
    for (let i = 0; i < 4; i += 1) {
      heldRequests.push(fetch(`http://127.0.0.1:${port}/v1/messages`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ model: 'test-model', messages: [], request: i }),
      }));
    }
    await waitUntil(() => upstreamHits === 4, 'four held requests did not reach upstream');

    const fifth = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [], request: 4 }),
      signal: AbortSignal.timeout(2000),
    });
    assert.equal(
      fifth.status,
      200,
      'five small bodies fit the byte budget and must not hit the static four-request cap',
    );
    assert.equal(upstreamHits, 5);
  } finally {
    for (const response of heldResponses) {
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end('{}');
    }
    await Promise.allSettled(heldRequests);
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor releases admission after a partial request body deadline', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-public-body-timeout-'));
  const configPath = join(dir, 'config.json');
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;
  let partialRequest = null;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxConcurrentPerAccount: 1,
        overflowQueueMaxDepth: 0,
        maxRequestBytes: 1024,
        maxBufferedRequestBytes: 2048,
        requestBodyTimeoutMs: 100,
        accounts: [{
          name: 'body-timeout-account',
          type: 'apikey',
          apiKey: 'body-timeout-placeholder',
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const timeoutResponse = new Promise((resolve, reject) => {
      partialRequest = http.request({
        hostname: '127.0.0.1',
        port,
        path: '/v1/messages',
        method: 'POST',
        headers: { 'content-length': '10' },
      }, response => {
        response.resume();
        response.once('end', () => resolve({
          status: response.statusCode,
          connection: response.headers.connection,
        }));
      });
      partialRequest.once('error', reject);
      partialRequest.write('1');
    });
    await delay(25);

    const blocked = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
      signal: AbortSignal.timeout(2000),
    });
    assert.equal(blocked.status, 429);

    const timedOut = await Promise.race([
      timeoutResponse,
      delay(1000).then(() => null),
    ]);
    assert.deepEqual(timedOut, { status: 408, connection: 'close' });

    const recovered = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
      signal: AbortSignal.timeout(2000),
    });
    assert.equal(recovered.status, 200);
    assert.equal(upstreamHits, 1);
  } finally {
    partialRequest?.destroy();
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor rejects when the budget cannot fit one double-buffered request', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-public-budget-minimum-'));
  const configPath = join(dir, 'config.json');
  const maxRequestBytes = 1024;
  const maxBufferedRequestBytes = 2047;
  const body = Buffer.alloc(maxRequestBytes, 'x');
  assert.equal(body.length, maxRequestBytes);
  assert.equal(body.length * 2, 2048);
  let upstreamHits = 0;
  const upstream = http.createServer((_req, res) => {
    upstreamHits += 1;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  let port;
  let child;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxRequestBytes,
        maxBufferedRequestBytes,
        accounts: [{
          name: 'budget-account',
          type: 'oauth',
          accountUuid: 'budget-uuid',
          accessToken: 'budget-placeholder',
          refreshToken: 'budget-placeholder',
          expiresAt: Date.now() + 3600_000,
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const response = await request({
      port,
      path: '/teamclaude/status',
      method: 'GET',
      headers: { 'transfer-encoding': 'chunked' },
      body,
    });
    assert.equal(response.status, 429);
    assert.equal(upstreamHits, 0, 'an under-sized supervisor budget must reject before the worker');
  } finally {
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor rejects an oversized body before the request ends', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-public-body-limit-'));
  const configPath = join(dir, 'config.json');
  const upstream = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('{}');
  });
  const upstreamPort = await listen(upstream);
  let port;
  let child;
  let request = null;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxRequestBytes: 4,
        maxBufferedRequestBytes: 8,
        accounts: [{
          name: 'body-limit-account',
          type: 'oauth',
          accountUuid: 'body-limit-uuid',
          accessToken: 'body-limit-placeholder',
          refreshToken: 'body-limit-placeholder',
          expiresAt: Date.now() + 3600_000,
        }],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const responseStatus = new Promise((resolve, reject) => {
      request = http.request({
        hostname: '127.0.0.1',
        port,
        path: '/v1/messages',
        method: 'POST',
        headers: { 'transfer-encoding': 'chunked' },
      }, response => {
        response.resume();
        response.once('end', () => resolve(response.statusCode));
      });
      request.once('error', reject);
      request.write('12345');
    });
    const statusCode = await Promise.race([
      responseStatus,
      delay(1000).then(() => 'timeout'),
    ]);
    assert.equal(statusCode, 413, 'the supervisor must not wait for request end after the size cap');
  } finally {
    request?.destroy();
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('live account removal lowers the supervisor admission cap', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-live-capacity-'));
  const configPath = join(dir, 'config.json');
  let upstreamHits = 0;
  const upstream = http.createServer(() => {
    upstreamHits += 1;
  });
  const upstreamPort = await listen(upstream);
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  let port;
  let child;
  const firstAbort = new AbortController();
  let firstRequest = null;

  try {
    ({ port, child } = await serveOnFreePort(async port => {
      await writeFile(configPath, JSON.stringify({
        proxy: { port, apiKey: 'tc-test' },
        upstream: `http://127.0.0.1:${upstreamPort}`,
        activeWarmup: false,
        maxConcurrentPerAccount: 1,
        overflowQueueMaxDepth: 0,
        accounts: [
          { name: 'keep', type: 'apikey', apiKey: 'key-a' },
          { name: 'remove-me', type: 'apikey', apiKey: 'key-b' },
        ],
      }));
      const child = spawn(process.execPath, [entry, 'server'], {
        env,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      return { configPath, child };
    }));
    await waitUntil(() => status(port), 'proxy did not start');
    const removed = spawnSync(process.execPath, [entry, 'remove', 'remove-me'], {
      encoding: 'utf8',
      env,
      timeout: 10_000,
    });
    assert.equal(removed.status, 0, removed.stderr);
    await waitUntil(async () => {
      const response = await status(port);
      return response && (await response.json()).accounts.length === 1;
    }, 'live worker did not apply the removed account');

    firstRequest = fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
      signal: firstAbort.signal,
    }).catch(() => null);
    await waitUntil(() => upstreamHits === 1, 'first request did not reach upstream');

    const rejected = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: 'test-model', messages: [] }),
      signal: AbortSignal.timeout(2000),
    });
    const body = await rejected.json();
    assert.equal(rejected.status, 429);
    assert.equal(body.error?.message, 'Proxy supervisor queue is full');
    assert.equal(upstreamHits, 1, 'the rejected request must not reach the worker or upstream');
  } finally {
    firstAbort.abort();
    await firstRequest;
    if (child) await stopChild(child);
    await close(upstream);
    await rm(dir, { recursive: true, force: true });
  }
});

test('CLI api uses the live proxy for relative paths instead of refreshing an expired token itself', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-live-api-'));
  const configPath = join(dir, 'config.json');
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      // No keep-alive sweep: it would send the fake refresh token to the real token endpoint at startup, and a fast
      // 400 invalid_grant parks the account before `api` reads the status (how CI Ubuntu failed this test).
      tokenRefreshIntervalMs: 0,
      accounts: [{
        name: 'expired',
        type: 'oauth',
        accessToken: 'expired-access',
        refreshToken: 'must-not-be-used-by-cli',
        expiresAt: Date.now() - 60_000,
      }],
    }));
    const child = spawn(process.execPath, [entry, 'server'], {
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });

  try {
    await waitUntil(() => status(port), 'proxy did not start');
    const result = spawnSync(process.execPath, [entry, 'api', '/teamclaude/status'], {
      encoding: 'utf8',
      env,
      timeout: 10_000,
    });
    assert.equal(result.status, 0, result.stderr);
    const body = JSON.parse(result.stdout);
    assert.equal(body.accounts.length, 1);
    assert.equal(body.accounts[0].name, 'expired');
    assert.equal(body.currentAccount, 'expired');
    assert.equal('accountUuid' in body.accounts[0], true);
    assert.equal('currentAccountUuid' in body, true);
    assert.equal(typeof body.lifecycleId, 'string');

    const listed = spawnSync(process.execPath, [entry, 'accounts'], {
      encoding: 'utf8',
      env,
      timeout: 10_000,
    });
    assert.equal(listed.status, 0, listed.stderr);
    assert.match(listed.stdout, /token refresh managed by running proxy/);
    const persisted = JSON.parse(await readFile(configPath, 'utf8'));
    assert.equal(persisted.accounts[0].refreshToken, 'must-not-be-used-by-cli',
      'accounts/api CLI must not rotate the running worker credential');
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

test('accounts does not attach a stale profile identity after a concurrent re-import', { timeout: 15000 }, async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-profile-cas-'));
  const configPath = join(dir, 'config.json');
  const preloadPath = join(dir, 'mock-profile.mjs');
  const startedPath = join(dir, 'profile-started');
  const releasePath = join(dir, 'profile-release');
  await writeFile(configPath, JSON.stringify({
    proxy: { port: CLOSED_PORT, apiKey: 'tc-test' },
    accounts: [{
      name: 'same-name',
      type: 'oauth',
      accessToken: 'old-access',
      refreshToken: 'old-refresh',
      expiresAt: Date.now() + 3_600_000,
    }],
  }));
  await writeFile(preloadPath, `
import { existsSync, writeFileSync } from 'node:fs';
const realFetch = globalThis.fetch;
globalThis.fetch = async (input, init) => {
  if (String(input).includes('/api/oauth/profile')) {
    writeFileSync(${JSON.stringify(startedPath)}, '1');
    while (!existsSync(${JSON.stringify(releasePath)})) {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    return new Response(JSON.stringify({
      account: { uuid: 'old-uuid', email: 'old@example.invalid' },
      organization: { name: 'old-org' },
    }), { status: 200, headers: { 'content-type': 'application/json' } });
  }
  return realFetch(input, init);
};
`);
  const env = {
    ...process.env,
    TEAMCLAUDE_CONFIG: configPath,
    NODE_OPTIONS: `${process.env.NODE_OPTIONS || ''} --import=${preloadPath}`.trim(),
  };
  const listing = spawn(process.execPath, [entry, 'accounts'], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let listingStderr = '';
  listing.stderr.on('data', chunk => { listingStderr += chunk; });
  const listingExit = once(listing, 'exit');

  try {
    await waitUntil(async () => {
      try { await readFile(startedPath); return true; } catch { return false; }
    }, 'profile request did not start');

    const moduleUrl = new URL('../src/config.js', import.meta.url).href;
    const writer = spawnSync(process.execPath, ['--input-type=module', '--eval', `
      import { atomicConfigUpdate } from ${JSON.stringify(moduleUrl)};
      await atomicConfigUpdate(config => {
        const account = config.accounts.find(item => item.name === 'same-name');
        account.accessToken = 'new-access';
        account.refreshToken = 'new-refresh';
        account.accountUuid = 'new-uuid';
      });
    `], {
      encoding: 'utf8',
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
      timeout: 10_000,
    });
    assert.equal(writer.status, 0, writer.stderr);
    await writeFile(releasePath, '1');
    const [listingCode] = await listingExit;
    assert.equal(listingCode, 0, listingStderr);

    const final = JSON.parse(await readFile(configPath, 'utf8'));
    assert.equal(final.accounts[0].accessToken, 'new-access');
    assert.equal(final.accounts[0].accountUuid, 'new-uuid',
      'old profile UUID must not be attached to the replacement credential');
  } finally {
    if (listing.exitCode == null) listing.kill('SIGKILL');
    await rm(dir, { recursive: true, force: true });
  }
});

test('supervisor fences the operator reset-credit route to loopback (codex mode)', { timeout: 20000 }, async t => {
  const host = externalIPv4();
  if (!host) {
    t.skip('no non-loopback IPv4 interface is available');
    return;
  }

  const dir = await mkdtemp(join(tmpdir(), 'teamcodex-supervisor-reset-credit-'));
  const configPath = join(dir, 'config.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      provider: 'codex',
      proxy: { port, apiKey: 'tc-remote-reset' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      codexUsageRefresh: false,
      accounts: [{
        name: 'codex-0', provider: 'codex', type: 'oauth', accountUuid: 'ws-0', accountId: 'ws-0',
        accessToken: 'tok-0', refreshToken: 'r-0', expiresAt: Date.now() + 3_600_000,
      }],
    }));
    const child = spawn(process.execPath, [entry, 'codex', 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath, TEAMCLAUDE_PROVIDER: 'codex' },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });
  let output = '';
  child.stdout.on('data', chunk => { output += chunk; });
  child.stderr.on('data', chunk => { output += chunk; });

  try {
    await waitUntil(() => status(port), 'proxy did not start').catch(error => {
      error.message += ` (pid ${child.pid}, exit ${child.exitCode}, signal ${child.signalCode})\n${output}`;
      throw error;
    });
    const remote = await request({
      host,
      port,
      path: '/teamclaude/codex/reset-credit?account=codex-0',
      method: 'POST',
      headers: { 'x-api-key': 'tc-remote-reset', 'content-length': '0' },
    });
    assert.equal(remote.status, 403, remote.body);
    assert.equal(JSON.parse(remote.body).error.type, 'permission_error');

    // Loopback with the key reaches the worker; the dead upstream makes the
    // redemption fail, which is a 409 (not a permission error).
    const local = await request({
      port,
      path: '/teamclaude/codex/reset-credit?account=codex-0',
      method: 'POST',
      headers: { 'x-api-key': 'tc-remote-reset', 'content-length': '0' },
    });
    assert.equal(local.status, 409, local.body);
    assert.equal(JSON.parse(local.body).reset, false);
  } finally {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  }
});

// The Cursor OpenAI lane is for this proxy's own cursor-agent children. The worker only ever sees loopback (this
// supervisor re-dials it), so the fence must hold on the public listener.
async function startCursorSupervisor() {
  const dir = await mkdtemp(join(tmpdir(), 'teamcursor-supervisor-lane-'));
  const configPath = join(dir, 'config.json');
  const { port, child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      provider: 'cursor',
      proxy: { port, apiKey: 'tc-remote-lane' },
      cursorUpstream: 'http://127.0.0.1:9',
      cursorAgentUpstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      cursorUsageRefresh: false,
      accounts: [{
        name: 'cursor-1', provider: 'cursor', type: 'oauth', accountUuid: 'u-1',
        accessToken: 'tok-1', refreshToken: 'tok-1', expiresAt: Date.now() + 3_600_000,
      }],
    }));
    const child = spawn(process.execPath, [entry, 'cursor', 'server'], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: configPath, TEAMCLAUDE_PROVIDER: 'cursor' },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { configPath, child };
  });
  let output = '';
  child.stdout.on('data', chunk => { output += chunk; });
  child.stderr.on('data', chunk => { output += chunk; });
  const stop = async () => {
    await stopChild(child);
    await rm(dir, { recursive: true, force: true });
  };
  try {
    await waitUntil(() => status(port), 'proxy did not start');
  } catch (error) {
    error.message += ` (pid ${child.pid}, exit ${child.exitCode}, signal ${child.signalCode})\n${output}`;
    await stop();
    throw error;
  }
  return { port, stop };
}

const CURSOR_LANE_EXCHANGE = '/teamcursor-lane/auth/exchange_user_api_key';

test('the Cursor lane from loopback reaches the lane in the worker (cursor mode)', { timeout: 20000 }, async () => {
  const { port, stop } = await startCursorSupervisor();
  try {
    // The worker's lane wants this process's own lane key: a guess is its 401, not the supervisor's fence.
    const local = await request({ port, path: CURSOR_LANE_EXCHANGE, method: 'POST', headers: { authorization: 'Bearer key_guess', 'content-length': '0' } });
    assert.equal(local.status, 401, local.body);
    assert.equal(JSON.parse(local.body).error, 'invalid_api_key');
  } finally {
    await stop();
  }
});

test('supervisor fences the Cursor lane to loopback; /openai/v1 keeps the proxy-key rule (cursor mode)', { timeout: 20000 }, async t => {
  const host = externalIPv4();
  if (!host) {
    t.skip('no non-loopback IPv4 interface is available');
    return;
  }
  const { port, stop } = await startCursorSupervisor();
  try {
    const remote = await request({ host, port, path: CURSOR_LANE_EXCHANGE, method: 'POST', headers: { 'x-api-key': 'tc-remote-lane', 'content-length': '0' } });
    assert.equal(remote.status, 403, remote.body);
    assert.equal(JSON.parse(remote.body).error.type, 'permission_error');
    const keyless = await request({ host, port, path: '/openai/v1/models' });
    assert.equal(keyless.status, 401, 'a remote /openai/v1 call without the proxy key is refused');
    const rootKeyless = await request({ host, port, path: '/v1/chat/completions', method: 'POST', headers: { 'content-length': '0' } });
    assert.equal(rootKeyless.status, 401, 'so is the root address');
  } finally {
    await stop();
  }
});
