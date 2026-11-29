// Server activity log `<config>.events.log`: every console line of the
// supervisor and the worker (TUI or headless), size-capped with one old copy,
// credentials redacted, a failed write never stops the proxy.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, stat, writeFile } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { teeConsoleToEventLog, getEventLogPath, redactLogLine } from '../src/config.js';

const ENTRY = new URL('../src/index.js', import.meta.url).pathname;

/** Run `body` with console.log/error/warn restored afterwards and the terminal kept quiet. */
async function withConsole(body) {
  const saved = { log: console.log, error: console.error, warn: console.warn };
  const shown = [];
  console.log = (...a) => shown.push(a.join(' '));
  console.error = (...a) => shown.push(a.join(' '));
  console.warn = (...a) => shown.push(a.join(' '));
  try {
    return await body(shown);
  } finally {
    Object.assign(console, saved);
  }
}

test('the events log sits next to the config', () => {
  const saved = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = '/x/teamgrok.json';
  try {
    assert.equal(getEventLogPath(), '/x/teamgrok.events.log');
  } finally {
    if (saved === undefined) delete process.env.TEAMCLAUDE_CONFIG; else process.env.TEAMCLAUDE_CONFIG = saved;
  }
});

test('console lines go to the terminal and, stamped, to the events log (0600), one line each', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const path = join(dir, 'teamclaude.events.log');
  await withConsole(async shown => {
    teeConsoleToEventLog('worker', { path });
    console.log('[TeamClaude] Switched to account "b" (current unavailable)');
    console.error('[TeamClaude] Upstream error:\nsecond line');
    assert.deepEqual(shown, ['[TeamClaude] Switched to account "b" (current unavailable)', '[TeamClaude] Upstream error:\nsecond line']);
  });
  const lines = (await readFile(path, 'utf8')).trimEnd().split('\n');
  assert.equal(lines.length, 2);
  assert.match(lines[0], new RegExp(`^\\d{4}-\\d\\d-\\d\\dT[\\d:.]+Z worker\\[${process.pid}\\] \\[TeamClaude\\] Switched to account "b"`));
  assert.match(lines[1], /Upstream error: ⏎ second line$/);
  assert.equal((await stat(path)).mode & 0o777, 0o600);
});

test('credentials never reach the events log', async () => {
  const secrets = [
    'sk-ant-oat01-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA',
    'sk-ant-ort01-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB',
    'eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlc2lnbmF0dXJl',
    'ya29.a0AfB_byCCCCCCCCCCCCCCCCCCCCCCCC',
    '1//0gDDDDDDDDDDDDDDDDDDDDDDDDDDDD',
    'GOCSPX-EEEEEEEEEEEEEEEEEEEEEEEEEEEE',
    'tc-FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF',
    'opaque-grok-refresh-GGGGGGGG',
  ];
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const path = join(dir, 'teamclaude.events.log');
  await withConsole(async () => {
    teeConsoleToEventLog('worker', { path });
    console.error(`[TeamClaude] Token refresh failed (400): {"access_token":"${secrets[0]}","refresh_token":"${secrets[1]}"}`);
    console.log(`[TeamClaude] header Authorization: Bearer ${secrets[2]}`);
    console.log(`[TeamAgy] got ${secrets[3]} and ${secrets[4]} with ${secrets[5]}`);
    console.log(`[TeamClaude] proxy key ${secrets[6]}`);
    console.log(`[TeamGrok] refreshToken=${secrets[7]} apiKey: "${secrets[7]}"`);
  });
  const text = await readFile(path, 'utf8');
  for (const secret of secrets) assert.ok(!text.includes(secret), `leaked: ${secret.slice(0, 8)}…`);
  assert.match(text, /\[redacted\]/);
  assert.match(text, /Token refresh failed \(400\)/, 'the rest of the line stays readable');
  assert.equal(redactLogLine('Switched to account "lt-2"'), 'Switched to account "lt-2"');
});

test('past the size cap the log keeps one old copy (.1) and starts again', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const path = join(dir, 'teamclaude.events.log');
  await withConsole(async () => {
    teeConsoleToEventLog('worker', { path, maxBytes: 1000 });
    for (let i = 0; i < 100; i++) console.log(`[TeamClaude] line ${String(i).padStart(3, '0')} ${'x'.repeat(40)}`);
  });
  const current = await stat(path);
  const old = await stat(`${path}.1`);
  assert.ok(current.size <= 1000 && old.size <= 1000, `${current.size} / ${old.size}`);
  assert.equal(existsSync(`${path}.2`), false);
  assert.match(await readFile(path, 'utf8'), /line 099/);
});

test('a failed write never stops the caller', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  await withConsole(async shown => {
    teeConsoleToEventLog('worker', { path: join(dir, 'missing-folder', 'x.events.log') });
    assert.doesNotThrow(() => console.log('[TeamClaude] still shown'));
    assert.deepEqual(shown, ['[TeamClaude] still shown']);
  });
});

test('TUI mode: the console the TUI installs is teed too, and the one it restores still is', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const path = join(dir, 'teamclaude.events.log');
  await withConsole(async shown => {
    teeConsoleToEventLog('worker', { path });          // at worker start
    const beforeTui = console.log;
    const pane = [];
    console.log = (...a) => pane.push(a.join(' '));     // TUI.start() redirects into its activity pane
    teeConsoleToEventLog('worker', { path });          // right after tui.start()
    console.log('[TeamClaude] in the pane');
    teeConsoleToEventLog('worker', { path });          // a second call does not double the lines
    console.log('[TeamClaude] still once');
    console.log = beforeTui;                            // TUI.stop() restores
    console.log('[TeamClaude] after the TUI');
    assert.deepEqual(pane, ['[TeamClaude] in the pane', '[TeamClaude] still once']);
    assert.deepEqual(shown, ['[TeamClaude] after the TUI']);
  });
  const lines = (await readFile(path, 'utf8')).trimEnd().split('\n').map(l => l.replace(/^\S+ \S+ /, ''));
  assert.deepEqual(lines, ['[TeamClaude] in the pane', '[TeamClaude] still once', '[TeamClaude] after the TUI']);
});

function freePort() {
  return new Promise(resolve => {
    const server = createServer();
    server.listen(0, '127.0.0.1', () => { const { port } = server.address(); server.close(() => resolve(port)); });
  });
}

test('a headless server writes supervisor and worker lines, the signal that stopped it and the exit', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const port = await freePort();
  const configPath = join(dir, 'teamgrok.json');
  const later = Date.now() + 10 * 3600_000;
  await writeFile(configPath, JSON.stringify({
    provider: 'grok',
    proxy: { port, host: '127.0.0.1', apiKey: 'test-proxy-key-0123456789abcdef' },
    tokenRefreshIntervalMs: 0, warmupIntervalMs: 0,
    grokUpstream: 'http://127.0.0.1:9', grokTokenUrl: 'http://127.0.0.1:9/token',
    accounts: [
      { name: 'a', provider: 'grok', type: 'oauth', accessToken: 'at-a', refreshToken: 'rt-a', expiresAt: later },
      { name: 'b', provider: 'grok', type: 'oauth', accessToken: 'at-b', refreshToken: 'rt-b', expiresAt: later, priority: 0 },
    ],
  }));
  const env = { ...process.env, HOME: dir, TEAMCLAUDE_PROVIDER: 'grok', TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_SESSION_SUPERVISED;
  const child = spawn(process.execPath, [ENTRY, 'grok', 'server'], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let output = '';
  child.stdout.on('data', c => { output += c; });
  child.stderr.on('data', c => { output += c; });
  const log = join(dir, 'teamgrok.events.log');
  let current = null;
  let second = null;
  try {
    for (let i = 0; i < 100 && !(await readFile(log, 'utf8').catch(() => '')).includes('Port:'); i++) {
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    // The start-up priority wiring (reevalIntervalMs 0 pool): the configured priority account serves first.
    const status = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      headers: { 'x-api-key': 'test-proxy-key-0123456789abcdef', 'x-teamcodex-status-identity': '1' },
    }).then(r => r.json());
    current = status.currentAccount;
    // A second `server` on the taken port is refused — the line a restart loop prints every time.
    second = await new Promise(resolve => {
      const again = spawn(process.execPath, [ENTRY, 'grok', 'server'], { env, stdio: 'ignore' });
      again.on('close', resolve);
    });
  } finally {
    child.kill('SIGTERM');
    await new Promise(resolve => child.on('close', resolve));
  }
  assert.equal(current, 'b', 'start-up priority: b (priority 0) serves first, not account 0');
  assert.equal(second, 1);
  const text = await readFile(log, 'utf8');
  assert.match(text, / supervisor\[\d+\] \[teamgrok\] A server is already running on port \d+/);
  assert.match(text, / supervisor\[\d+\] .*Supervisor exit 1/);
  assert.match(text, / worker\[\d+\] .*Port: +\d+/, output);
  assert.doesNotMatch(text, /\] $/m, 'blank banner lines are not logged');
  assert.match(text, / supervisor\[\d+\] .*received SIGTERM/);
  assert.match(text, / supervisor\[\d+\] .*exit 0/);
  assert.ok(!text.includes('at-a') && !text.includes('rt-a') && !text.includes('test-proxy-key'), 'no credential in the log');
  assert.equal((await stat(log)).mode & 0o777, 0o600);
});

test('a supervisor that refuses an unsafe config leaves the refusal and its exit in the log', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-events-'));
  const configPath = join(dir, 'teamgrok.json');
  await writeFile(configPath, JSON.stringify({ provider: 'grok', proxy: { port: await freePort() }, accounts: [] }));
  const env = { ...process.env, HOME: dir, TEAMCLAUDE_PROVIDER: 'grok', TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_SESSION_SUPERVISED;
  const code = await new Promise(resolve => {
    spawn(process.execPath, [ENTRY, 'grok', 'server'], { env, stdio: 'ignore' }).on('close', resolve);
  });
  assert.equal(code, 1);
  const text = await readFile(join(dir, 'teamgrok.events.log'), 'utf8');
  assert.match(text, / supervisor\[\d+\] \[teamgrok\] Server startup requires a non-empty proxy\.apiKey/);
  assert.match(text, / supervisor\[\d+\] .*Supervisor exit 1/);
});
