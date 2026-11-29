// test/helpers/ports.js: a port taken between "pick" and "start" must never leave a test talking to someone
// else's server (2026-11-29: npm test runs sharing a machine hung on each other's keep-alive connections).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CLOSED_PORT, listen, listenOn, serveOnFreePort, throwIfPortTaken } from './helpers/ports.js';
import { stopChild } from './helpers/stop-child.js';

const cliPath = fileURLToPath(new URL('../src/index.js', import.meta.url));

// Another test's proxy: answers /teamclaude/status like ours does.
function thief() {
  return http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ accounts: [{ name: 'someone-else' }] }));
  });
}

test('a CLI server whose port another proxy took is started again on a new port, never handed the other one', { timeout: 60_000 }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'tp-ports-'));
  const configPath = join(dir, 'config.json');
  const other = thief();
  t.after(() => new Promise(resolve => other.close(resolve)));
  const tried = [];
  const { port, child } = await serveOnFreePort(async port => {
    // The race, made certain: the first number goes to the other proxy before our server starts.
    if (tried.push(port) === 1) await listenOn(other, port);
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' }, upstream: 'http://127.0.0.1:9', activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'sk-ant-test' }],
    }));
    const env = { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath };
    return { configPath, child: spawn(process.execPath, [cliPath, 'server'], { env, stdio: 'ignore' }) };
  });
  t.after(() => stopChild(child));
  assert.equal(tried.length, 2);
  assert.notEqual(port, tried[0]);
  assert.equal(port, tried[1]);
  const state = JSON.parse(await readFile(join(dir, 'config.server.json'), 'utf8'));
  assert.deepEqual([state.pid, state.port], [child.pid, port]);
  const body = await (await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
    headers: { 'x-api-key': 'tc-test', 'x-teamcodex-status-identity': '1' }, signal: AbortSignal.timeout(5000),
  })).json();
  assert.equal(body.accounts[0].name, 'api-test');
});

test('an in-process server: EADDRINUSE from listenOn moves to a new port; listen() reports what the kernel gave', async t => {
  const other = http.createServer();
  const taken = await listen(other);
  t.after(() => new Promise(resolve => other.close(resolve)));
  const mine = http.createServer((req, res) => res.end('mine'));
  t.after(() => new Promise(resolve => mine.close(resolve)));
  let attempts = 0;
  const { port } = await serveOnFreePort(async port => {
    await listenOn(mine, ++attempts === 1 ? taken : port); // the first number is already someone else's
    return { server: mine };
  });
  assert.equal(attempts, 2);
  assert.notEqual(port, taken);
  assert.equal(await (await fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(5000) })).text(), 'mine');
});

test('a CLI server that ended (its port already free again by the time it is checked) is started again', { timeout: 60_000 }, async t => {
  const dir = await mkdtemp(join(tmpdir(), 'tp-ports-gone-'));
  const configPath = join(dir, 'config.json');
  let attempts = 0;
  const { child } = await serveOnFreePort(async port => {
    await writeFile(configPath, JSON.stringify({
      proxy: { port, apiKey: 'tc-test' }, upstream: 'http://127.0.0.1:9', activeWarmup: false,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'sk-ant-test' }],
    }));
    const env = { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath };
    // The first stands for a server that lost the port and exited; whoever took it has let it go already.
    const args = ++attempts === 1 ? ['-e', 'process.exit(1)'] : [cliPath, 'server'];
    return { configPath, child: spawn(process.execPath, args, { env, stdio: 'ignore' }) };
  });
  t.after(() => stopChild(child));
  assert.equal(attempts, 2);
});

test('throwIfPortTaken: the server\'s own words for a lost port become EADDRINUSE, anything else passes', () => {
  assert.throws(() => throwIfPortTaken('[teamclaude] Port 4 is already in use.'), { code: 'EADDRINUSE' });
  assert.throws(() => throwIfPortTaken('[teamclaude] A server is already running on port 5 (pid 1).'), { code: 'EADDRINUSE' });
  throwIfPortTaken('No accounts configured');
});

test('a launch that fails for another reason is not retried', async () => {
  let calls = 0;
  await assert.rejects(serveOnFreePort(async () => { calls++; throw Object.assign(new Error('boom'), { code: 'EACCES' }); }), /boom/);
  assert.equal(calls, 1);
});

test('CLOSED_PORT refuses connections, and fetch reports it as ECONNREFUSED (not a blocked port)', async () => {
  await assert.rejects(fetch(`http://127.0.0.1:${CLOSED_PORT}/`, { signal: AbortSignal.timeout(5000) }),
    err => err.cause?.code === 'ECONNREFUSED');
});
