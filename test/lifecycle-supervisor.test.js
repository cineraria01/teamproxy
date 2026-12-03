// macOS/Linux lifecycle under a supervisor (launchd + Herdr core terminal `<pool>-proxy`, or a systemd user unit):
// `restart`, `stop` and `run`'s auto-start must go through it instead of leaving a server outside it (2026-11-28:
// one `teamclaude restart` in a user window made launchd's restart spin 3,778 times). A temporary HOME with the
// pool's default config path stands in for the machine; fake hc / launchctl / systemctl on PATH stand in for the
// supervisor, so the machine's real proxies are never touched. Also: SIGHUP/SIGTERM shutdown paths, CLI arguments
// and a few one-line messages of the same commands.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { CLOSED_PORT, serveOnFreePort, throwIfPortTaken } from './helpers/ports.js';
import { waitUntil } from './helpers/wait.js';

const CLI = fileURLToPath(new URL('../src/index.js', import.meta.url));

// Every server a test started (or the code under test started) is killed at the end, by its exact pid.
const pids = new Set();
after(() => { for (const pid of pids) { try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ } } });

// The supervisor's restart: end the server it owns, then (unless told not to) start `server` again, detached,
// with the caller's environment, as launchd/systemd would. Records every step in FAKE_LOG. The unit's own server
// is FAKE_LOG.main when written (0 = none: a server beside it is never touched, as with real systemd), else the
// state file's (a test that starts the server itself stands for the unit starting it).
const FAKE_SUPERVISE = `
const fs = require('fs'); const { spawn } = require('child_process');
const log = line => fs.appendFileSync(process.env.FAKE_LOG, line + '\\n');
const state = process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json');
let pid = null;
try { pid = JSON.parse(fs.readFileSync(state, 'utf8')).pid; } catch {}
try { pid = Number(fs.readFileSync(process.env.FAKE_LOG + '.main', 'utf8')) || null; } catch {}
if (pid) {
  try { process.kill(pid, 'SIGTERM'); } catch {}
  const until = Date.now() + 10000;
  while (Date.now() < until) { try { process.kill(pid, 0); } catch { break; } }
}
if (process.argv[2] === 'start') {
  const child = spawn(process.execPath, [process.env.FAKE_CLI, 'server'], { detached: true, stdio: 'ignore' });
  log('SPAWN ' + child.pid);
  fs.writeFileSync(process.env.FAKE_LOG + '.main', String(child.pid));
  child.unref();
}
`;
// hc: \`get <pool>-proxy\` is live (pid = the state file's server) only with FAKE_HC_LIVE=1; \`kill\` = launchd restart.
const FAKE_HC = `#!/usr/bin/env node
const fs = require('fs'); const args = process.argv.slice(2);
const state = process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json');
if (args[0] === 'get') {
  if (process.env.FAKE_HC_LIVE !== '1') process.exit(3);
  let pid = null; try { pid = JSON.parse(fs.readFileSync(state, 'utf8')).pid; } catch {}
  console.log(JSON.stringify({ address: 't9', name: args[1], state: 'live', pid, foreground: { pid } }));
} else if (args[0] === 'kill') {
  fs.appendFileSync(process.env.FAKE_LOG, 'hc ' + args.join(' ') + '\\n');
  process.argv[2] = 'start'; require('./supervise.js');
} else process.exit(2);
`;
// launchctl list: the pool's job, running (pid 4242) or between runs (pid "-", launchd's 10 s throttle).
const FAKE_LAUNCHCTL = `#!/bin/sh
echo "PID	Status	Label"
[ -n "$FAKE_NO_LAUNCHD" ] || echo "\${FAKE_LAUNCHD_PID:-4242}	0	\${FAKE_LAUNCHD_LABEL:-com.hyeongsu.teamclaude}"
`;
const FAKE_SYSTEMCTL = `#!/usr/bin/env node
const fs = require('fs'); const args = process.argv.slice(2);
if (args.includes('is-active')) process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 3);
if (args.includes('is-enabled')) process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 1);
if (args.includes('show')) {
  let main = 0;
  try { main = JSON.parse(fs.readFileSync(process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json'), 'utf8')).pid; } catch {}
  try { main = Number(fs.readFileSync(process.env.FAKE_LOG + '.main', 'utf8')); } catch {}
  console.log(main);
  process.exit(0);
}
if (args.includes('restart') || args.includes('stop') || args.includes('start')) {
  fs.appendFileSync(process.env.FAKE_LOG, 'systemctl ' + args.join(' ') + '\\n');
  process.argv[2] = args.includes('stop') ? 'stop' : 'start'; require('./supervise.js');
}
`;
// ps for the launchd job 4242 shows FAKE_LAUNCHD_COMMAND; every other ps call is the real one.
const FAKE_PS = `#!/usr/bin/env node
const args = process.argv.slice(2);
if (args.at(-1) === '4242') { console.log(process.env.FAKE_LAUNCHD_COMMAND || '/bin/sh /x/other'); process.exit(0); }
process.exit(require('child_process').spawnSync('/bin/ps', args, { stdio: 'inherit' }).status ?? 1);
`;
const FAKE_CLAUDE = `#!/usr/bin/env node
console.log(JSON.stringify({ base: process.env.ANTHROPIC_BASE_URL ?? null }));
`;


/** A machine: temporary HOME, the Claude pool's default config there, fake supervisor tools on PATH. */
async function makeWorld({ accounts, proxy = {}, extra = {}, name = 'teamclaude' } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'tp-lifecycle-'));
  const home = join(root, 'home');
  const bin = join(root, 'bin');
  mkdirSync(join(home, '.config'), { recursive: true });
  mkdirSync(bin);
  for (const [name, body] of [['supervise.js', FAKE_SUPERVISE], ['hc', FAKE_HC], ['launchctl', FAKE_LAUNCHCTL],
    ['systemctl', FAKE_SYSTEMCTL], ['ps', FAKE_PS], ['claude', FAKE_CLAUDE]]) {
    writeFileSync(join(bin, name), body);
    chmodSync(join(bin, name), 0o755);
  }
  const config = join(home, '.config', `${name}.json`);
  // No port until the world's first server takes one (startServer / setPort); later restarts reuse it.
  const port = CLOSED_PORT;
  writeFileSync(config, JSON.stringify({
    proxy: { port, apiKey: 'tc-lifecycle-test', ...proxy },
    upstream: 'http://127.0.0.1:9',
    activeWarmup: false,
    tokenRefreshIntervalMs: 0,
    accounts: accounts ?? [{ name: 'k1', type: 'apikey', apiKey: 'sk-ant-lifecycle-test-0001' }],
    ...extra,
  }));
  const w = { root, home, bin, config, port, log: join(root, 'supervisor.log'), state: config.replace(/\.json$/, '.server.json') };
  return w;
}

function envFor(w, extra = {}) {
  const env = {
    ...process.env, HOME: w.home, PATH: `${w.bin}:${process.env.PATH}`, TEAMCLAUDE_CONFIG: w.config,
    FAKE_LOG: w.log, FAKE_CLI: CLI, FAKE_HC_LIVE: '0', FAKE_SYSTEMD: '0', FAKE_NO_LAUNCHD: '1',
    // src/platform.js (node --test only): systemd scenarios take the Linux branch, the rest macOS, on any OS.
    TEAMPROXY_APP_PLATFORM: extra.FAKE_SYSTEMD === '1' ? 'linux' : 'darwin', ...extra,
  };
  for (const k of ['XDG_CONFIG_HOME', 'TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_SESSION_SUPERVISED', 'TEAMCLAUDE_HUD',
    'TMUX', 'TMUX_PANE', 'HC_TERMINAL_ID', 'TEAMCLAUDE_SUPERVISED_WORKER', 'TEAMCLAUDE_SUPERVISOR_PID']) {
    if (!(k in extra)) delete env[k];
  }
  for (const [k, v] of Object.entries(env)) if (v === undefined) delete env[k];
  return env;
}

const readState = w => { try { return JSON.parse(readFileSync(w.state, 'utf8')); } catch { return null; } };
const logText = w => (existsSync(w.log) ? readFileSync(w.log, 'utf8') : '');

const waitFor = (check, what) => waitUntil(check, what, { intervalMs: 50 });

async function up(port) {
  return new Promise(resolve => {
    const req = http.get({ host: '127.0.0.1', port, path: '/teamclaude/status', timeout: 1000 }, res => { res.resume(); resolve(res.statusCode === 200); });
    req.on('error', () => resolve(false));
    req.on('timeout', () => { req.destroy(); resolve(false); });
  });
}

/** Give the world its port (written into its config) — inside a serveOnFreePort launch. */
function setPort(w, port) {
  const config = JSON.parse(readFileSync(w.config, 'utf8'));
  config.proxy.port = port;
  writeFileSync(w.config, JSON.stringify(config));
  w.port = port;
}

/** The world's first server picks the port through `launch` (see serveOnFreePort); a world with one keeps it. */
async function firstServer(w, launch) {
  assert.equal(w.port, CLOSED_PORT, 'the world already has a port');
  return serveOnFreePort(async port => { setPort(w, port); return { configPath: w.config, ...await launch() }; });
}

/** Start `server` the way the supervisor would (detached, headless), wait for its state file. */
async function startServer(w, env = envFor(w)) {
  let child;
  let out = '';
  const spawnServer = () => {
    child = spawn(process.execPath, [CLI, 'server'], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    pids.add(child.pid);
    out = '';
    child.stdout.on('data', d => { out += d; });
    child.stderr.on('data', d => { out += d; });
    return { child };
  };
  if (w.port === CLOSED_PORT) await firstServer(w, spawnServer);
  else {
    spawnServer();
    await waitFor(async () => (readState(w)?.pid === child.pid && await up(w.port)) || child.exitCode != null, 'server up');
  }
  assert.equal(child.exitCode, null, `server exited: ${out}`);
  return { child, output: () => out };
}

/** Run a CLI command; resolves with its exit and output, killing it (status null) after `ms`. */
function cli(w, args, env = envFor(w), ms = 40000) {
  return new Promise(resolve => {
    const child = spawn(process.execPath, [CLI, ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    pids.add(child.pid);
    let stdout = ''; let stderr = '';
    child.stdout.on('data', d => { stdout += d; });
    child.stderr.on('data', d => { stderr += d; });
    const timer = setTimeout(() => child.kill('SIGKILL'), ms);
    child.on('close', status => { clearTimeout(timer); resolve({ status, stdout, stderr, pid: child.pid }); });
  });
}

function trackSpawned(w) {
  for (const m of logText(w).matchAll(/^SPAWN (\d+)$/gm)) pids.add(Number(m[1]));
  const s = readState(w);
  if (s?.pid) pids.add(s.pid);
}

// ── restart / stop through the supervisor ──────────────────────────────────

async function restartThroughSupervisor(t, supervisorEnv, expectedCall, world = {}) {
  const w = await makeWorld(world);
  const env = envFor(w, supervisorEnv);
  const old = await startServer(w, env);
  const r = await cli(w, ['restart'], env);
  trackSpawned(w);
  t.diagnostic(`restart rc=${r.status}`);
  assert.equal(r.status, 0, `restart must end (not run the server itself): ${r.stdout}${r.stderr}`);
  assert.match(logText(w), expectedCall);
  const fresh = await waitFor(async () => {
    const s = readState(w);
    return s && s.pid !== old.child.pid && await up(w.port) ? s : null;
  }, 'the supervisor started a new server');
  trackSpawned(w);
  assert.notEqual(fresh.pid, r.pid, 'the restart command does not own the port');
  assert.match(logText(w), new RegExp(`^SPAWN ${fresh.pid}$`, 'm'), 'the new server is the supervisor\'s');
}

test('restart under a systemd user unit restarts the unit instead of serving from the calling terminal', async t => {
  await restartThroughSupervisor(t, { FAKE_SYSTEMD: '1' }, /^systemctl --user restart teamclaude$/m);
});

test('restart under launchd + hc terminal ends that terminal instead of serving from the calling terminal', async t => {
  await restartThroughSupervisor(t, { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined }, /^hc kill teamclaude-proxy$/m);
});

test('launchd supervisor labels: …<pool>, com.local.<pool>, com.cineraria.<pool>, and com.teamclaude.server running teamproxy-hc-server', async t => {
  for (const label of ['com.hyeongsu.teamclaude', 'com.local.teamclaude', 'com.cineraria.teamclaude']) {
    await t.test(label, () => restartThroughSupervisor(t, { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_LABEL: label }, /^hc kill teamclaude-proxy$/m));
  }
  await t.test('com.teamclaude.server (mini-m1)', () => restartThroughSupervisor(t, {
    FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_LABEL: 'com.teamclaude.server',
    FAKE_LAUNCHD_COMMAND: '/bin/sh /Users/x/.local/bin/teamproxy-hc-server teamclaude',
  }, /^hc kill teamclaude-proxy$/m));
});

// The 2026-11-28 state: launchd's job is loaded (between runs) and a server started outside it holds the port, so
// each of launchd's starts fails. restart stops that server and leaves the start to launchd; it never serves itself.
test('restart with launchd loaded and a server outside it on the port stops that server and waits for launchd\'s', async () => {
  const w = await makeWorld();
  const env = envFor(w, { FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_PID: '-' });
  const squatter = await startServer(w, env);
  const r = cli(w, ['restart'], env, 60000);
  await waitFor(() => squatter.child.exitCode !== null || squatter.child.signalCode !== null, 'the outside server stopped');
  const supervised = await startServer(w, env); // launchd's next start, now that the port is free
  const done = await r;
  assert.equal(done.status, 0, done.stdout + done.stderr);
  assert.equal(readState(w)?.pid, supervised.child.pid, 'the port belongs to launchd\'s server');
  assert.notEqual(readState(w)?.pid, done.pid);
  assert.doesNotMatch(logText(w), /^hc kill /m);
});

test('a live hc terminal whose process is not the server on the port: restart stops that server, never serves it', async () => {
  const w = await makeWorld();
  const env = envFor(w, { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined });
  const squatter = await startServer(w, env);
  writeFileSync(join(w.bin, 'hc'), FAKE_HC.replace('let pid = null;', 'let pid = 1; return console.log(JSON.stringify({ state: \'live\', pid, foreground: { pid } }));'));
  const r = cli(w, ['restart'], env, 60000);
  await waitFor(() => squatter.child.exitCode !== null || squatter.child.signalCode !== null, 'the outside server stopped');
  const supervised = await startServer(w, env);
  const done = await r;
  assert.equal(done.status, 0, done.stdout + done.stderr);
  assert.equal(readState(w)?.pid, supervised.child.pid);
  assert.doesNotMatch(logText(w), /^hc kill /m, 'the terminal that is not the server is left alone');
});

test('stop under launchd says the supervisor owns the pool and how to turn it off, and leaves it running', async () => {
  const w = await makeWorld();
  const env = envFor(w, { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined });
  const s = await startServer(w, env);
  const r = await cli(w, ['stop'], env);
  assert.equal(r.status, 1, r.stdout + r.stderr);
  assert.match(r.stderr, /launchctl bootout gui\/\d+\/com\.hyeongsu\.teamclaude/);
  assert.equal(logText(w), '', 'no restart was triggered');
  assert.equal(s.child.exitCode, null);
  assert.ok(await up(w.port));
});

test('run during the launchd gap waits for the supervisor instead of starting a server outside it', async () => {
  const w = await makeWorld();
  // Between runs: the job is loaded (pid "-"), its hc terminal is gone, nothing listens.
  const env = envFor(w, { FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_PID: '-' });
  let running;
  const supervised = await firstServer(w, async () => {
    running = cli(w, ['run', '--', '-p', 'hi'], env, 60000); // a run of an attempt that lost the port ends on its timer
    await delay(1500);
    trackSpawned(w);
    const child = spawn(process.execPath, [CLI, 'server'], { env, stdio: 'ignore' });
    pids.add(child.pid);
    return { child };
  }).catch(err => ({ err }));
  const r = await running;
  trackSpawned(w);
  assert.ifError(supervised.err);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.equal(readState(w)?.pid, supervised.child.pid, 'the port belongs to the supervisor\'s server');
  assert.equal(supervised.child.exitCode, null);
});

test('run with a systemd unit between restarts starts the unit and waits instead of spawning a server', async () => {
  const w = await makeWorld();
  // Enabled but not active (between restarts): run asks systemd to start it; the fake unit then starts `server`.
  const env = envFor(w, { FAKE_SYSTEMD: '1' });
  writeFileSync(join(w.bin, 'systemctl'), FAKE_SYSTEMCTL.replace("process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 3)", 'process.exit(3)'));
  let running;
  // The unit's server is a grandchild: its state file and answer prove the port; `run` itself may end first.
  await firstServer(w, async () => {
    // A lost attempt's server is killed at the end (and by the next unit start); its SPAWN line is not this world's.
    trackSpawned(w);
    if (existsSync(w.log)) writeFileSync(w.log, '');
    running = cli(w, ['run', '--', '-p', 'hi'], env, 60000);
    return {};
  });
  const r = await running;
  trackSpawned(w);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.match(logText(w), /^systemctl --user start teamclaude$/m);
  const spawned = [...logText(w).matchAll(/^SPAWN (\d+)$/gm)].map(m => Number(m[1]));
  assert.deepEqual(spawned, [readState(w)?.pid], 'the only server is the one the unit started');
});

test('stop under a systemd user unit stops the unit', async () => {
  const w = await makeWorld();
  const env = envFor(w, { FAKE_SYSTEMD: '1' });
  await startServer(w, env);
  const r = await cli(w, ['stop'], env);
  trackSpawned(w);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.match(logText(w), /^systemctl --user stop teamclaude$/m);
  await waitFor(async () => !await up(w.port), 'server down');
});

// The Cursor pool's commands became teambuild on 2026-12-03. Until scripts/rename-cursor-pool.mjs moves a machine,
// the new code runs from the old wrapper on the old names — ~/.config/teamcursor.json, launchd …teamcursor with hc
// teamcursor-proxy, systemd teamcursor — and must go through that supervisor, never start a server beside it; after
// the move, through the new one. (`index.js cursor <cmd>` with TEAMCLAUDE_CONFIG is what both wrappers run.)
const cursorWorld = name => ({ name, accounts: [], proxy: { allowNoAccounts: true }, extra: { provider: 'cursor' } });
for (const [when, name] of [['before the move', 'teamcursor'], ['after the move', 'teambuild']]) {
  test(`cursor pool ${when} (${name}.json): restart under launchd goes through hc ${name}-proxy`, t => restartThroughSupervisor(t,
    { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_LABEL: `com.example.${name}`, TEAMCLAUDE_PROVIDER: 'cursor' },
    new RegExp(`^hc kill ${name}-proxy$`, 'm'), cursorWorld(name)));

  test(`cursor pool ${when} (${name}.json): restart under systemd restarts the unit ${name}`, t => restartThroughSupervisor(t,
    { FAKE_SYSTEMD: '1', TEAMCLAUDE_PROVIDER: 'cursor' }, new RegExp(`^systemctl --user restart ${name}$`, 'm'), cursorWorld(name)));

  test(`cursor pool ${when} (${name}.json): stop under launchd names the job ${name} and leaves it running`, async () => {
    const w = await makeWorld(cursorWorld(name));
    const env = envFor(w, { FAKE_HC_LIVE: '1', FAKE_NO_LAUNCHD: undefined, FAKE_LAUNCHD_LABEL: `com.example.${name}`, TEAMCLAUDE_PROVIDER: 'cursor' });
    const s = await startServer(w, env);
    const r = await cli(w, ['cursor', 'stop'], env);
    assert.equal(r.status, 1, r.stdout + r.stderr);
    assert.match(r.stderr, new RegExp(`launchctl bootout gui/\\d+/com\\.example\\.${name}\\b`));
    assert.equal(logText(w), '', 'no restart was triggered');
    assert.equal(s.child.exitCode, null);
  });

  test(`cursor pool ${when} (${name}.json): run with the systemd unit between restarts starts the unit ${name}`, async () => {
    // `run` wants an account; every upstream is a closed port, so nothing leaves this machine.
    const b64 = value => Buffer.from(JSON.stringify(value)).toString('base64url');
    const token = `${b64({ alg: 'none' })}.${b64({ sub: 'auth0|u1', exp: 2_000_000_000 })}.x`;
    const w = await makeWorld({
      ...cursorWorld(name),
      accounts: [{ name: 'cursor-1', provider: 'cursor', type: 'oauth', accountUuid: '100', accessToken: token, refreshToken: token, expiresAt: 2_000_000_000_000 }],
      extra: { provider: 'cursor', cursorUpstream: 'http://127.0.0.1:9', cursorAgentUpstream: 'http://127.0.0.1:9', cursorUsageRefresh: false },
    });
    writeFileSync(join(w.bin, 'cursor-agent'), '#!/bin/sh\necho "$CURSOR_API_ENDPOINT"\n');
    chmodSync(join(w.bin, 'cursor-agent'), 0o755);
    const env = envFor(w, { FAKE_SYSTEMD: '1', TEAMCLAUDE_PROVIDER: 'cursor', TEAMCURSOR_CURSOR_BIN: join(w.bin, 'cursor-agent') });
    writeFileSync(join(w.bin, 'systemctl'), FAKE_SYSTEMCTL.replace("process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 3)", 'process.exit(3)'));
    let running;
    await firstServer(w, async () => {
      trackSpawned(w);
      if (existsSync(w.log)) writeFileSync(w.log, '');
      running = cli(w, ['cursor', 'run', '-p', 'hi'], env, 60000);
      return {};
    });
    const r = await running;
    trackSpawned(w);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.match(logText(w), new RegExp(`^systemctl --user start ${name}$`, 'm'));
    const spawned = [...logText(w).matchAll(/^SPAWN (\d+)$/gm)].map(m => Number(m[1]));
    assert.deepEqual(spawned, [readState(w)?.pid], 'the only server is the one the unit started');
  });
}

// systemctl stop/restart reach only the unit's processes: a server beside the unit (MainPID 0 here) is stopped
// through the verified signal path, then the unit is stopped / started.
test('systemd: a server beside the unit is stopped by stop and replaced by the unit\'s on restart', async () => {
  const w = await makeWorld();
  const env = envFor(w, { FAKE_SYSTEMD: '1' });
  writeFileSync(`${w.log}.main`, '0');
  const squatter = await startServer(w, env);
  const stopped = await cli(w, ['stop'], env);
  assert.equal(stopped.status, 0, stopped.stdout + stopped.stderr);
  await waitFor(() => squatter.child.exitCode !== null || squatter.child.signalCode !== null, 'the server beside the unit stopped');
  assert.match(logText(w), /^systemctl --user stop teamclaude$/m);

  writeFileSync(`${w.log}.main`, '0');
  const again = await startServer(w, env);
  const r = await cli(w, ['restart'], env);
  trackSpawned(w);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.ok(again.child.exitCode !== null || again.child.signalCode !== null, 'the server beside the unit stopped');
  const spawned = [...logText(w).matchAll(/^SPAWN (\d+)$/gm)].map(m => Number(m[1]));
  assert.deepEqual(spawned, [readState(w)?.pid], 'the port belongs to the unit\'s server');
});

test('a server started by hand (no supervisor) still restarts in place', async () => {
  const w = await makeWorld();
  const env = envFor(w);
  const old = await startServer(w, env);
  const r = cli(w, ['restart'], env, 30000);
  const fresh = await waitFor(async () => {
    const s = readState(w);
    return s && s.pid !== old.child.pid && await up(w.port) ? s : null;
  }, 'restarted in place');
  trackSpawned(w);
  try { process.kill(fresh.pid, 'SIGTERM'); } catch { /* gone */ }
  const done = await r;
  assert.equal(done.pid, fresh.pid, 'without a supervisor the restart command serves itself, as before');
  assert.equal(logText(w), '');
});

// ── shutdown paths ─────────────────────────────────────────────────────────

/** An upstream that answers /v1/messages with an SSE stream lasting `ms`, ending with message_stop. */
async function slowStreamUpstream(ms) {
  let started;
  const begun = new Promise(r => { started = r; });
  const server = http.createServer((req, res) => {
    req.resume();
    started();
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('event: message_start\ndata: {"type":"message_start","message":{"usage":{}}}\n\n');
    const tick = setInterval(() => res.write('event: ping\ndata: {"type":"ping"}\n\n'), 250);
    setTimeout(() => {
      clearInterval(tick);
      res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n');
    }, ms);
    res.on('close', () => clearInterval(tick));
  });
  await new Promise(r => server.listen(0, '127.0.0.1', r));
  return { server, port: server.address().port, begun };
}

test('stop without a supervisor lets a running stream finish before stopping (quiesce, like update)', async () => {
  const upstream = await slowStreamUpstream(8000);
  const w = await makeWorld({ extra: { upstream: `http://127.0.0.1:${upstream.port}` } });
  try {
    await startServer(w);
    const body = new Promise(resolve => {
      const req = http.request({ host: '127.0.0.1', port: w.port, path: '/v1/messages', method: 'POST', headers: { 'content-type': 'application/json' } }, res => {
        let text = '';
        res.setEncoding('utf8');
        res.on('data', d => { text += d; });
        res.on('end', () => resolve(text));
        res.on('error', () => resolve(text));
      });
      req.on('error', () => resolve(''));
      req.end(JSON.stringify({ model: 'claude-test', max_tokens: 1, messages: [] }));
    });
    await upstream.begun;
    const r = await cli(w, ['stop']);
    assert.equal(r.status, 0, r.stdout + r.stderr);
    assert.match(await body, /message_stop/, 'the stream completed');
  } finally {
    upstream.server.closeAllConnections?.();
    upstream.server.close();
  }
});

test('SIGHUP to the supervisor (hc kill hangs up first) shuts down cleanly and removes the state file', async () => {
  const w = await makeWorld();
  const s = await startServer(w);
  s.child.kill('SIGHUP');
  const [code, signal] = await once(s.child, 'exit');
  assert.deepEqual({ code, signal }, { code: 0, signal: null }, s.output());
  assert.equal(existsSync(w.state), false, 'state file removed');
});

// TUI mode = a terminal (how every hc-terminal server runs). Python's pty gives the server one.
const PTY_DRIVER = `
import os, pty, sys, fcntl, termios, struct, select
out = open(sys.argv[1], 'wb')
pid, fd = pty.fork()
if pid == 0:
    os.execv(sys.argv[2], sys.argv[2:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 120, 0, 0))
while True:
    try:
        r, _, _ = select.select([fd], [], [], 0.2)
        if r:
            data = os.read(fd, 65536)
            if not data: break
            out.write(data); out.flush()
    except OSError:
        break
_, status = os.waitpid(pid, 0)
out.close()
sys.exit(os.waitstatus_to_exitcode(status) & 0xff)
`;

test('SIGTERM in TUI mode restores the terminal and writes the quota snapshot', async () => {
  const w = await makeWorld();
  const driver = join(w.root, 'pty.py');
  const screen = join(w.root, 'screen.bin');
  writeFileSync(driver, PTY_DRIVER);
  let py;
  await firstServer(w, async () => {
    trackSpawned(w); // a lost attempt's server (under its pty) is killed at the end
    py = spawn('python3', ['-I', driver, screen, process.execPath, CLI, 'server'], { env: envFor(w), stdio: 'ignore' });
    pids.add(py.pid);
    return { child: py };
  });
  const state = readState(w);
  pids.add(state.pid);
  const quota = w.config.replace(/\.json$/, '.quota.json');
  const before = existsSync(quota) ? statSync(quota).mtimeMs : 0;
  await delay(1100);
  process.kill(state.pid, 'SIGTERM');
  await once(py, 'exit');
  const text = readFileSync(screen, 'latin1');
  assert.ok(text.includes('\x1b[?1049h'), 'the TUI did take the alternate screen');
  assert.ok(text.includes('\x1b[?1049l'), 'the alternate screen is left');
  assert.ok(text.includes('\x1b[?25h'), 'the cursor is shown again');
  assert.ok(existsSync(quota) && statSync(quota).mtimeMs > before, 'the quota snapshot was written at exit');
});

// Linux with a systemd user session: an orphaned supervisor is adopted by `systemd --user` (a subreaper), not
// pid 1, so its parent pid is neither the recorded one nor 1. stop must still recognize it (by lifecycle id).
test('stop recognizes a supervisor whose recorded parent died and whose parent is now another live process', async () => {
  const w = await makeWorld();
  const s = await startServer(w);
  const gone = spawnSync(process.execPath, ['-e', 'console.log(process.pid)'], { encoding: 'utf8' });
  const deadPid = Number(gone.stdout.trim());
  const state = readState(w);
  assert.ok(state.lifecycle.supervisor.ppid > 1, 'recorded parent is a real process (this test runner)');
  state.lifecycle.supervisor.ppid = deadPid; // recorded parent: exited; current parent (this runner): alive, not 1
  writeFileSync(w.state, JSON.stringify(state));
  const r = await cli(w, ['stop']);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.match(r.stdout, /Stopped TeamClaude server/);
  if (s.child.exitCode === null && s.child.signalCode === null) await once(s.child, 'exit'); // stop waits for the exit
});

// ── arguments and messages ─────────────────────────────────────────────────

test('--version and -v print the version on one line without starting a server', async () => {
  const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
  const w = await makeWorld();
  for (const flag of ['--version', '-v']) {
    const r = await cli(w, [flag], envFor(w), 15000);
    trackSpawned(w);
    assert.equal(r.status, 0, `${flag}: ${r.stdout}${r.stderr}`);
    assert.equal(r.stdout.trim().split('\n').length, 1, r.stdout);
    assert.ok(r.stdout.includes(version), r.stdout);
    assert.equal(await up(w.port), false, 'no server took the port');
  }
});

test('an unknown option is refused instead of starting a server', async () => {
  const w = await makeWorld();
  const r = await cli(w, ['--bogus'], envFor(w), 15000);
  trackSpawned(w);
  assert.equal(r.status, 1, r.stdout + r.stderr);
  assert.match(r.stderr, /Unknown option: --bogus/);
  assert.equal(await up(w.port), false, 'no server took the port');
});

test('--json on a command without JSON output is refused (exit 2)', async () => {
  const w = await makeWorld();
  for (const args of [['stop', '--json'], ['env', '--json']]) {
    const r = await cli(w, args, envFor(w), 15000);
    assert.equal(r.status, 2, `${args.join(' ')}: ${r.stdout}${r.stderr}`);
  }
});

test('a Claude pool with no accounts suggests teamclaude, not teamcodex', async () => {
  const w = await makeWorld({ accounts: [] });
  // The supervisor binds its port before the worker finds no account: a port of its own, not CLOSED_PORT.
  const { r } = await serveOnFreePort(async port => {
    setPort(w, port);
    const r = await cli(w, ['server'], envFor(w), 15000);
    throwIfPortTaken(r.stderr);
    return { r };
  });
  trackSpawned(w);
  assert.equal(r.status, 1);
  assert.match(r.stderr, /teamclaude import/);
  assert.doesNotMatch(r.stderr, /teamcodex/);
});

test('server with an empty proxy.apiKey prints one line and how to fix it, not a stack trace', async () => {
  const w = await makeWorld({ proxy: { apiKey: '' } });
  const r = await cli(w, ['server'], envFor(w), 15000);
  trackSpawned(w);
  assert.equal(r.status, 1);
  assert.match(r.stderr, /^\[teamclaude\] .*proxy\.apiKey/m);
  assert.doesNotMatch(r.stderr, /at .*\.js:\d+|Node\.js v/);
});

test('accounts does not print a short API key whole', async () => {
  const key = 'sk-shortkey13';
  const w = await makeWorld({ accounts: [{ name: 'short', type: 'apikey', apiKey: key }] });
  const r = await cli(w, ['accounts'], envFor(w), 15000);
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /short \(apikey\)/);
  assert.doesNotMatch(r.stdout, new RegExp(key));
});

test('a request target that does not start with "/" gets 400 at the supervisor and parks no account', async () => {
  const w = await makeWorld({ accounts: [
    { name: 'k1', type: 'apikey', apiKey: 'sk-ant-lifecycle-test-0001' },
    { name: 'k2', type: 'apikey', apiKey: 'sk-ant-lifecycle-test-0002' },
  ] });
  await startServer(w);
  for (const line of ['OPTIONS * HTTP/1.1', 'GET *x/ HTTP/1.1']) {
    const reply = await new Promise((resolve, reject) => {
      const sock = net.connect(w.port, '127.0.0.1', () => sock.end(`${line}\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n`));
      let text = '';
      sock.on('data', d => { text += d; });
      sock.on('end', () => resolve(text));
      sock.on('error', reject);
    });
    assert.match(reply, /^HTTP\/1\.1 400/, `${line}: ${reply.split('\r\n')[0]}`);
  }
  const status = spawnSync(process.execPath, [CLI, 'status', '--json'], { env: envFor(w), encoding: 'utf8' });
  const accounts = JSON.parse(status.stdout.trim().split('\n').pop()).accounts;
  assert.deepEqual(accounts.map(a => [a.usable, a.error]), [[true, null], [true, null]], 'no account parked');
});

// The supervisor keeps a Codex recovery receipt only for a stream that ended without a terminal event. A data-only
// `{"type":"response.completed"}` (no `event:` line, test/sse.test.js) is a terminal event too.
test('a Codex stream through the supervisor that ends with a data-only response.completed leaves no recovery receipt', async () => {
  const bodies = {
    complete: 'data: {"type":"response.created","response":{}}\n\ndata: {"type":"response.completed","response":{}}\n\n',
    truncated: 'data: {"type":"response.created","response":{}}\n\ndata: {"type":"response.output_text.delta","delta":"x"}\n\n',
  };
  const upstream = http.createServer((req, res) => {
    req.resume();
    if (!req.url.startsWith('/responses')) { res.writeHead(404).end('{}'); return; }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.end(bodies[req.headers['x-test-body']]);
  });
  await new Promise(r => upstream.listen(0, '127.0.0.1', r));
  const w = await makeWorld({
    accounts: [{ name: 'codex-0', provider: 'codex', type: 'oauth', accountUuid: 'ws-0', accountId: 'ws-0',
      accessToken: 'tok-0', refreshToken: 'r-0', expiresAt: Date.now() + 3_600_000 }],
    extra: { provider: 'codex', upstream: `http://127.0.0.1:${upstream.address().port}`, codexUsageRefresh: false },
  });
  const post = (path, headers, body = '') => new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: w.port, path, method: 'POST', headers: { 'content-type': 'application/json', ...headers } }, res => {
      let text = '';
      res.on('data', d => { text += d; });
      res.on('end', () => resolve({ status: res.statusCode, text }));
    });
    req.on('error', reject);
    req.end(body);
  });
  try {
    await startServer(w, envFor(w, { TEAMCLAUDE_PROVIDER: 'codex' }));
    const receipts = {};
    for (const [kind, invocation] of [['complete', '11111111-1111-4111-8111-111111111111'], ['truncated', '22222222-2222-4222-8222-222222222222']]) {
      const r = await post('/responses', { 'x-teamcodex-invocation': invocation, 'x-test-body': kind },
        JSON.stringify({ model: 'gpt-test', prompt_cache_key: '33333333-3333-4333-8333-333333333333', input: [] }));
      assert.equal(r.status, 200, r.text);
      receipts[kind] = (await post('/teamclaude/codex-recovery/consume', { 'x-teamcodex-invocation': invocation })).status;
    }
    assert.deepEqual(receipts, { complete: 404, truncated: 200 });
  } finally {
    upstream.closeAllConnections?.();
    upstream.close();
  }
});
