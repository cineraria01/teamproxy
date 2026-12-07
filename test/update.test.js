// `<pool> update` against a fake world: a local bare repo as the fork, npm-style
// installs under a temporary HOME, fake proxy servers (separate processes whose
// command line points into an install, like the real ones) and fake systemctl /
// hc / launchctl on PATH (and a tmux that only records calls: update must never use it). The machine's real proxies are never touched.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CLOSED_PORT, serveOnFreePort } from './helpers/ports.js';

const CLI = fileURLToPath(new URL('../src/teamclaude.js', import.meta.url));
// Linux accepts only a systemd user unit; macOS the launchd-supervised hc terminal <pool>-proxy. Every test runs
// on any OS: TEAMPROXY_APP_PLATFORM (src/platform.js, node --test only) picks the branch, macOS by default here.
const worlds = [];
after(() => {
  for (const w of worlds) {
    for (const cfg of ['teamclaude', 'teamgrok']) {
      try { process.kill(JSON.parse(readFileSync(join(w.home, '.config', `${cfg}.server.json`), 'utf8')).pid, 'SIGKILL'); } catch { /* not running */ }
    }
    rmSync(w.root, { recursive: true, force: true });
  }
});

// The fake proxy. `server` listens and writes the state file; `status --json` reports.
// Flag files next to the config steer it: busy, flap, models400, dropaccount.
const fakeProxy = ({ version, broken = false }) => `
const fs = require('fs'); const http = require('http'); const crypto = require('crypto'); const path = require('path');
const VERSION = ${JSON.stringify(version)}; const BROKEN = ${broken};
const cfgPath = process.env.TEAMCLAUDE_CONFIG;
const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
const statePath = cfgPath.replace(/\\.json$/, '.server.json');
const flag = name => fs.existsSync(cfgPath + '.' + name);
const args = process.argv.slice(2);
if (args.includes('server')) {
  const digest = crypto.createHash('sha256');
  for (const n of fs.readdirSync(__dirname).filter(n => n.endsWith('.js')).sort()) {
    digest.update(n).update('\\0').update(fs.readFileSync(path.join(__dirname, n))).update('\\0');
  }
  const HASH = digest.digest('hex');
  const LIFECYCLE = 'lifecycle-' + process.pid + '-0123456789';
  let flap = 0;
  const active = () => (flag('busy') ? 1 : flag('flap') ? flap++ % 2 : 0);
  http.createServer((req, res) => {
    if (req.url === '/teamclaude/status') {
      res.setHeader('x-teamcodex-source-hash', HASH);
      res.setHeader('x-teamcodex-active-requests', String(active()));
      res.end(JSON.stringify({ version: VERSION, lifecycleId: LIFECYCLE, accounts: cfg.accounts.map(() => ({ inflight: 0 })) }));
    } else if (req.url === '/teamclaude/deployment/drain') {
      const ok = req.headers['x-api-key'] === cfg.proxy.apiKey && req.headers['x-teamcodex-lifecycle-id'] === LIFECYCLE;
      fs.appendFileSync(cfgPath + '.drain', req.method + ' ' + ok + '\\n');
      res.statusCode = ok ? 200 : 403;
      res.end(JSON.stringify({ draining: req.method === 'POST', activeRequests: 0 }));
    } else if (req.url === '/v1/models') {
      res.statusCode = flag('models400') ? 400 : BROKEN ? 500 : req.headers['anthropic-version'] === '2023-06-01' ? 200 : 400;
      res.end('{}');
    } else { res.statusCode = 404; res.end(); }
  }).listen(cfg.proxy.port, '127.0.0.1', () =>
    fs.writeFileSync(statePath, JSON.stringify({ pid: process.pid, port: cfg.proxy.port, lifecycle: { id: LIFECYCLE } })));
  process.on('SIGTERM', () => { try { fs.unlinkSync(statePath); } catch {} process.exit(0); });
} else if (args.includes('status')) {
  let running = false;
  try { process.kill(JSON.parse(fs.readFileSync(statePath, 'utf8')).pid, 0); running = true; } catch {}
  const accounts = cfg.accounts.map(a => ({ name: a.name, enabled: a.enabled !== false }));
  if (flag('dropaccount')) accounts.pop();
  console.log(JSON.stringify({ ok: true, running, version: VERSION, accounts }));
}
`;

// "The supervisor starts the same command again": kill the server, rerun its command line.
const FAKE_RESTART = `
const fs = require('fs'); const { execFileSync, spawn } = require('child_process');
fs.appendFileSync(process.env.FAKE_LOG, 'RESTART\\n');
const statePath = process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json');
const { pid } = JSON.parse(fs.readFileSync(statePath, 'utf8'));
const command = execFileSync('ps', ['-ww', '-o', 'command=', '-p', String(pid)]).toString().trim().split(/\\s+/);
process.kill(pid, 'SIGTERM');
const until = Date.now() + 5000;
while (Date.now() < until) { try { process.kill(pid, 0); } catch { break; } }
if (!process.env.FAKE_NO_RESPAWN) spawn(process.execPath, command.slice(1), { detached: true, stdio: 'ignore' }).unref();
`;
// tmux was removed (2026-11-13): it only records that it was called, and answers every query yes.
const FAKE_TMUX = `#!/usr/bin/env node
require('fs').appendFileSync(process.env.FAKE_LOG, 'tmux ' + process.argv.slice(2).join(' ') + '\\n');
`;
// Herdr core: \`<pool>-proxy\` is live only with FAKE_HC_LIVE=1 (the macOS default here), so the real hc (and a real
// proxy terminal) is never reached.
const FAKE_HC = `#!/usr/bin/env node
const args = process.argv.slice(2);
const fs = require('fs');
if (args[0] === 'get') {
  if (process.env.FAKE_HC_LIVE !== '1') process.exit(3);
  // The terminal's process is the state file's server, unless FAKE_HC_ELSEWHERE says the port is held outside it
  // ('always', or 'after-kill': a server outside the terminal won the race after the restart).
  let pid = null;
  try { pid = JSON.parse(fs.readFileSync(process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json'), 'utf8')).pid; } catch {}
  const killed = fs.existsSync(process.env.FAKE_LOG) && /^hc kill /m.test(fs.readFileSync(process.env.FAKE_LOG, 'utf8'));
  const where = process.env.FAKE_HC_ELSEWHERE;
  if (where === 'always' || (where === 'after-kill' && killed)) pid = 1;
  console.log(JSON.stringify({ address: 't9', name: args[1], state: 'live', status: null, pid, foreground: { pid } }));
} else if (args[0] === 'kill') {
  fs.appendFileSync(process.env.FAKE_LOG, 'hc ' + args.join(' ') + '\\n');
  require('./restart.js');
}
`;
const FAKE_SYSTEMCTL = `#!/usr/bin/env node
const args = process.argv.slice(2);
if (args.includes('is-active')) process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 3);
if (args.includes('is-enabled')) process.exit(process.env.FAKE_SYSTEMD === '1' ? 0 : 1);
if (args.includes('show')) { // MainPID: the unit runs the state file's server
  try { console.log(JSON.parse(require('fs').readFileSync(process.env.TEAMCLAUDE_CONFIG.replace(/\\.json$/, '.server.json'), 'utf8')).pid); } catch { console.log(0); }
}
if (args.includes('restart')) require('./restart.js');
`;
const FAKE_LAUNCHCTL = `#!/bin/sh
echo "PID	Status	Label"
[ -n "$FAKE_NO_LAUNCHD" ] || echo "4242	0	\${FAKE_LAUNCHD_LABEL:-com.example.teamclaude}"
`;
// ps for the launchd job 4242 shows the hc supervisor; every other ps call is the real one.
const FAKE_PS = `#!/usr/bin/env node
const args = process.argv.slice(2);
if (args.at(-1) === '4242') { console.log(process.env.FAKE_LAUNCHD_COMMAND || '/bin/sh /x/other'); process.exit(0); }
process.exit(require('child_process').spawnSync('/bin/ps', args, { stdio: 'inherit' }).status ?? 1);
`;

function sh(cwd, cmd, args) {
  return execFileSync(cmd, args, {
    cwd,
    encoding: 'utf8',
    env: { ...process.env, GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@example.invalid', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@example.invalid' },
  });
}

function commit(seed, files, message) {
  for (const [rel, body] of Object.entries(files)) {
    mkdirSync(join(seed, rel, '..'), { recursive: true });
    writeFileSync(join(seed, rel), body);
  }
  sh(seed, 'git', ['add', '-A']);
  sh(seed, 'git', ['commit', '-qm', message]);
  return sh(seed, 'git', ['rev-parse', 'HEAD']).trim();
}


// The five status line copies statusline/install.sh puts in ~/.claude (installed name → repository path), per fork
// version; and the Python pair installs before 2026-11-29 have.
const STATUSLINE_FROM = {
  'teamclaude-render.mjs': 'src/hud/render.js',
  'statusline-teamclaude.mjs': 'statusline/statusline-teamclaude.mjs',
  'statusline-wrapper.mjs': 'statusline/statusline-wrapper.mjs',
  'teamclaude-selector.sh': 'statusline/teamclaude-selector.sh',
  'statusline-autoupdate.sh': 'statusline/statusline-autoupdate.sh',
};
const STATUSLINE = Object.keys(STATUSLINE_FROM);
const PYTHON_PAIR = ['statusline-teamclaude.py', 'statusline-wrapper.py'];
const SHARED_MODE = new Set(['teamclaude-selector.sh', 'teamclaude-render.mjs']);
const statuslineFiles = v => Object.fromEntries(STATUSLINE.map(n => [STATUSLINE_FROM[n], `# ${n} ${v}\n`]));
/** A Claude config dir as install.sh left it at fork version `v`, plus the files update must not touch. */
function installStatusline(dir, v) {
  mkdirSync(dir, { recursive: true });
  for (const n of STATUSLINE) writeFileSync(join(dir, n), `# ${n} ${v}\n`, { mode: SHARED_MODE.has(n) ? 0o644 : 0o755 });
  writeFileSync(join(dir, 'settings.json'), '{\n  "statusLine": {"type": "command"}\n}\n');
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), '{"autoUpdate": false}\n');
}
const statuslineVersions = dir => STATUSLINE.map(n => readFileSync(join(dir, n), 'utf8').trim().split(' ').pop());

/**
 * Fork: main = A → B; branch `broken` (C, model list 500) and `feature` (F) off B.
 * Clone at ~/src/teamproxy; the teamclaude install starts at A.
 */
async function makeWorld({ installAt = 'A' } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'tp-update-'));
  const home = join(root, 'home');
  const seed = join(root, 'seed');
  mkdirSync(seed, { recursive: true });
  sh(seed, 'git', ['init', '-q', '-b', 'main']);
  const c = {};
  c.A = commit(seed, {
    'src/teamclaude.js': fakeProxy({ version: 'A' }), 'src/index.js': '// A\n', 'src/hud/x.py': 'x = 1\n',
    'package.json': JSON.stringify({ name: 'teamcodex', version: '1.0.0' }), ...statuslineFiles('A'),
    ...Object.fromEntries(PYTHON_PAIR.map(n => [`statusline/${n}`, `#!/bin/sh\necho OLD ${n}\n`])),
  }, 'A');
  sh(seed, 'git', ['rm', '-q', ...PYTHON_PAIR.map(n => `statusline/${n}`)]); // gone from B on, known to the history
  c.B = commit(seed, { 'src/teamclaude.js': fakeProxy({ version: 'B' }), 'src/new.js': '// new in B\n', ...statuslineFiles('B') }, 'B');
  sh(seed, 'git', ['checkout', '-qb', 'broken']);
  c.C = commit(seed, { 'src/teamclaude.js': fakeProxy({ version: 'C', broken: true }) }, 'C');
  sh(seed, 'git', ['checkout', '-q', 'main']);
  sh(seed, 'git', ['checkout', '-qb', 'feature']);
  c.F = commit(seed, { 'src/teamclaude.js': fakeProxy({ version: 'F' }) }, 'F');
  sh(seed, 'git', ['checkout', '-q', 'main']);
  sh(seed, 'git', ['checkout', '-qb', 'noautoupdate']); // a target without one status line asset
  sh(seed, 'git', ['rm', '-q', 'statusline/statusline-autoupdate.sh']);
  c.N = commit(seed, {}, 'N');
  sh(seed, 'git', ['checkout', '-q', 'main']);
  const origin = join(root, 'origin.git');
  sh(root, 'git', ['clone', '-q', '--bare', seed, origin]);
  mkdirSync(join(home, 'src'), { recursive: true });
  sh(root, 'git', ['clone', '-q', origin, join(home, 'src', 'teamproxy')]);

  const install = (name, at = 'A') => {
    const dir = join(home, '.local', 'share', name, 'lib', 'node_modules', 'teamcodex');
    mkdirSync(dir, { recursive: true });
    const tar = spawnSync('git', ['-C', seed, 'archive', c[at], 'src', 'package.json']).stdout;
    spawnSync('tar', ['-x', '-C', dir], { input: tar });
    mkdirSync(join(dir, 'src', 'hud', '__pycache__'));
    writeFileSync(join(dir, 'src', 'hud', '__pycache__', 'x.cpython-313.pyc'), 'cache');
    return dir;
  };
  const bin = join(root, 'bin');
  mkdirSync(bin);
  for (const [name, body] of [['restart.js', FAKE_RESTART], ['tmux', FAKE_TMUX], ['hc', FAKE_HC], ['systemctl', FAKE_SYSTEMCTL], ['launchctl', FAKE_LAUNCHCTL], ['ps', FAKE_PS]]) {
    writeFileSync(join(bin, name), body);
    chmodSync(join(bin, name), 0o755);
  }
  const config = join(home, '.config', 'teamclaude.json');
  mkdirSync(join(home, '.config'), { recursive: true });
  writeFileSync(config, JSON.stringify({
    proxy: { port: CLOSED_PORT, apiKey: 'fake-proxy-key' }, // the first startServer gives it a port
    accounts: [{ name: 'a1' }, { name: 'a2', enabled: false }],
  }));
  const w = { root, home, origin, config, bin, c, log: join(root, 'restart.log'), claude: install('teamclaude-global', installAt), install };
  worlds.push(w);
  return w;
}

async function startServer(w, installDir, configPath = w.config) {
  const state = configPath.replace(/\.json$/, '.server.json');
  const start = () => {
    const child = spawn(process.execPath, [join(installDir, 'src', 'teamclaude.js'), 'server'], {
      detached: true, stdio: 'ignore', env: { ...process.env, TEAMCLAUDE_CONFIG: configPath },
    });
    child.unref();
    return child;
  };
  const config = JSON.parse(readFileSync(configPath, 'utf8'));
  if (config.proxy.port === CLOSED_PORT) { // the config's first server picks its port; later starts keep it
    await serveOnFreePort(async port => {
      config.proxy.port = port;
      writeFileSync(configPath, JSON.stringify(config));
      return { configPath, child: start() };
    });
    return;
  }
  start();
  for (let i = 0; i < 100 && !existsSync(state); i++) await new Promise(r => setTimeout(r, 50));
  assert.ok(existsSync(state), 'fake server started');
}

function update(w, args, extraEnv = {}, onStderr = () => {}, command = [CLI]) {
  const env = {
    ...process.env, HOME: w.home, PATH: `${w.bin}:${process.env.PATH}`, TEAMCLAUDE_CONFIG: w.config,
    FAKE_LOG: w.log, FAKE_SYSTEMD: '0', FAKE_HC_LIVE: '1', TEAMPROXY_APP_PLATFORM: 'darwin', TEAMPROXY_UPDATE_POLL_MS: '100', TEAMPROXY_UPDATE_URL: w.origin, ...extraEnv,
  };
  for (const k of ['XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_SESSION_SUPERVISED', 'CLAUDE_DIR', 'CLAUDE_CONFIG_DIR']) if (!(k in extraEnv)) delete env[k];
  for (const [k, v] of Object.entries(env)) if (v === undefined) delete env[k];
  return new Promise(resolve => {
    const child = spawn(process.execPath, [...command, 'update', '--json', ...args], { env });
    let stdout = ''; let stderr = '';
    child.stdout.on('data', d => { stdout += d; });
    child.stderr.on('data', d => { stderr += d; onStderr(stderr, child); });
    child.on('close', status => resolve({ status, stderr, result: JSON.parse(stdout.trim().split('\n').pop() || 'null') }));
  });
}

const version = dir => readFileSync(join(dir, 'src', 'teamclaude.js'), 'utf8').match(/VERSION = "(\w)"/)[1];
const restarts = w => (existsSync(w.log) ? readFileSync(w.log, 'utf8').match(/^RESTART$/gm)?.length ?? 0 : 0);
const flag = (w, name) => writeFileSync(`${w.config}.${name}`, '1');
const backups = dir => readdirSync(dir).filter(n => /\.(pre|failed|new)-/.test(n));
async function liveVersion(w) {
  const { port } = JSON.parse(readFileSync(join(w.home, '.config', 'teamclaude.server.json'), 'utf8'));
  return (await (await fetch(`http://127.0.0.1:${port}/teamclaude/status`)).json()).version;
}

test('update replaces the install, drains, restarts the pool and verifies it', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.ok, true);
  assert.equal(result.warnings, undefined);
  assert.equal(result.installs[0].result, 'updated');
  assert.equal(version(w.claude), 'B');
  assert.ok(existsSync(join(w.claude, 'src', 'new.js')));
  assert.ok(backups(w.claude).some(n => n.startsWith('src.pre-')), 'backup kept');
  assert.ok(backups(w.claude).some(n => n.startsWith('package.json.pre-')));
  assert.ok(!backups(w.claude).some(n => n.includes('.new-')), 'staging renamed into place');
  assert.equal(readFileSync(join(w.claude, '.teamproxy-commit'), 'utf8').trim(), w.c.B);
  assert.ok(!existsSync(join(w.claude, '.update.lock')), 'lock released');
  assert.match(readFileSync(`${w.config}.drain`, 'utf8'), /^POST true$/m, 'fenced with lifecycle id + api key');
  assert.equal(restarts(w), 1);
  assert.equal(await liveVersion(w), 'B');
  assert.match(stderr, /모델 목록 200/);
});

test('update stops on a local-only edit and changes nothing', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  writeFileSync(join(w.claude, 'src', 'index.js'), '// hand patch\n');
  const { status, result } = await update(w, []);
  assert.equal(status, 1);
  assert.equal(result.error, 'local_changes');
  assert.deepEqual(result.installs[0].files, ['index.js']);
  assert.equal(version(w.claude), 'A');
  assert.equal(restarts(w), 0);
});

test('--dry-run reports the plan without touching files or the server; a non-fork origin warns', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, ['--dry-run'], { TEAMPROXY_UPDATE_URL: undefined });
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'dry_run');
  assert.deepEqual(result.warnings, ['origin_not_fork']);
  assert.match(stderr, /dry-run.*(hc kill|systemctl)/);
  assert.equal(version(w.claude), 'A');
  assert.deepEqual(backups(w.claude), []);
  assert.equal(restarts(w), 0);
  assert.equal(await liveVersion(w), 'A');
});

test('update gives up when requests never drain within --wait', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  flag(w, 'busy');
  const { status, result, stderr } = await update(w, ['--wait', '1']);
  assert.equal(status, 1);
  assert.equal(result.error, 'wait_timeout');
  assert.match(stderr, /진행 중 요청 1개 — 이 풀을 쓰는 다른 세션이 쉴 때/);
  assert.equal(version(w.claude), 'A');
  assert.equal(restarts(w), 0);
});

test('a single idle sample is not idle: two in a row are required', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  flag(w, 'flap'); // 0, 1, 0, 1 …
  const { result } = await update(w, ['--wait', '2']);
  assert.equal(result.error, 'wait_timeout');
  assert.equal(version(w.claude), 'A');
});

test('failed verification restores the backup and restarts the old code', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, ['--ref', 'broken']);
  assert.equal(status, 1);
  assert.equal(result.installs[0].result, 'restored', stderr);
  assert.match(result.installs[0].failure, /HTTP 500/);
  assert.equal(version(w.claude), 'A');
  assert.ok(backups(w.claude).some(n => n.startsWith('src.failed-')));
  assert.ok(!backups(w.claude).some(n => n.includes('.pre-')), 'backup moved back into place');
  assert.ok(!existsSync(join(w.claude, '.teamproxy-commit')), 'install record restored (none before)');
  assert.equal(restarts(w), 2);
  assert.equal(await liveVersion(w), 'A');
});

test('a model list that already failed before the update does not trigger a rollback', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  flag(w, 'models400');
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'updated');
  assert.match(stderr, /모델 목록 확인 생략/);
  assert.equal(await liveVersion(w), 'B');
});

test('a changed account list after the restart triggers a rollback', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  flag(w, 'dropaccount');
  const { status, result } = await update(w, []);
  assert.equal(status, 1);
  assert.equal(result.installs[0].result, 'restored');
  assert.match(result.installs[0].failure, /계정/);
  assert.equal(version(w.claude), 'A');
});

test('--no-restart swaps files only; the next run restarts the stale server, the one after is a no-op', async () => {
  const w = await makeWorld();
  writeFileSync(join(w.home, '.config', 'teamclaude.server.json'), '{}'); // not running
  // Not running: the pool's own install is the one this CLI runs from, a git checkout → refused.
  assert.equal((await update(w, ['--no-restart'])).result.error, 'not_an_install');
  await startServer(w, w.claude);
  assert.equal((await update(w, ['--no-restart'])).result.installs[0].result, 'updated_no_restart');
  assert.equal(version(w.claude), 'B');
  assert.equal(await liveVersion(w), 'A');
  const second = await update(w, []);
  assert.equal(second.result.installs[0].result, 'updated', 'files match but the live source hash is A');
  assert.equal(await liveVersion(w), 'B');
  const third = await update(w, []);
  assert.equal(third.status, 0);
  assert.equal(third.result.installs[0].result, 'up_to_date', 'live source hash matches: no restart');
  assert.equal(restarts(w), 1);
});

test('an older --ref can replace newer files, and main brings them back', async () => {
  const w = await makeWorld({ installAt: 'B' }); // no install record: only origin/main vouches for B's files
  await startServer(w, w.claude);
  const down = await update(w, ['--ref', w.c.A]);
  assert.equal(down.result.installs[0].result, 'updated', down.stderr);
  assert.equal(version(w.claude), 'A');
  const up = await update(w, []);
  assert.equal(up.result.installs[0].result, 'updated', up.stderr);
  assert.equal(version(w.claude), 'B');
});

test('after a feature-branch --ref, updating to main is not blocked as a local change', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  assert.equal((await update(w, ['--ref', 'feature'])).result.installs[0].result, 'updated');
  assert.equal(version(w.claude), 'F');
  const back = await update(w, []);
  assert.equal(back.result.installs[0].result, 'updated', back.stderr);
  assert.equal(version(w.claude), 'B');
});

test('a live lock blocks a second update; a dead one is taken over', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const lock = join(w.claude, '.update.lock');
  writeFileSync(lock, String(process.pid));
  const blocked = await update(w, []);
  assert.equal(blocked.result.installs[0].result, 'locked');
  assert.equal(version(w.claude), 'A');
  assert.equal(restarts(w), 0);
  writeFileSync(lock, String(spawnSync(process.execPath, ['-e', '']).pid)); // exited
  assert.equal((await update(w, [])).result.installs[0].result, 'updated');
  assert.ok(!existsSync(lock));
});

test('Linux: a systemd user unit is restarted with systemctl --user restart; launchd and hc are never asked', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, [], { TEAMPROXY_APP_PLATFORM: 'linux', FAKE_SYSTEMD: '1' });
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'updated');
  assert.match(stderr, /systemctl --user restart teamclaude/);
  assert.doesNotMatch(readFileSync(w.log, 'utf8'), /^hc /m);
  assert.equal(await liveVersion(w), 'B');
  const w2 = await makeWorld();
  await startServer(w2, w2.claude);
  const none = await update(w2, ['--dry-run'], { TEAMPROXY_APP_PLATFORM: 'linux', FAKE_SYSTEMD: '0' });
  assert.equal(none.result.installs[0].result, 'no_restart_method', 'Linux never takes the launchd branch');
});

test('macOS: a launchd-supervised hc terminal <pool>-proxy is restarted with hc kill, not tmux', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'updated');
  const log = readFileSync(w.log, 'utf8');
  assert.match(log, /^hc kill teamclaude-proxy$/m);
  assert.doesNotMatch(log, /^tmux /m);
  assert.equal(await liveVersion(w), 'B');
});

test('macOS: a launchd label not ending in .<pool> is found by its teamproxy-hc-server <pool> process (server-150)', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const env = { FAKE_LAUNCHD_LABEL: 'com.teamclaude.server', FAKE_LAUNCHD_COMMAND: '/bin/sh /Users/x/.local/bin/teamproxy-hc-server teamclaude' };
  const { status, result, stderr } = await update(w, [], env);
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'updated');
  assert.match(stderr, /hc kill teamclaude-proxy \(launchd com\.teamclaude\.server\)/);
  const w2 = await makeWorld();
  await startServer(w2, w2.claude);
  const other = await update(w2, ['--dry-run'], { ...env, FAKE_LAUNCHD_COMMAND: '/bin/sh /Users/x/.local/bin/teamproxy-hc-server teamclaudex' });
  assert.equal(other.result.installs[0].result, 'no_restart_method');
});

// 2026-12-03 the Cursor pool's commands became teambuild. A machine's first update is its old updater; from then
// until scripts/rename-cursor-pool.mjs moves it, the new update runs from the old wrapper (TEAMCLAUDE_CONFIG =
// teamcursor.json) under launchd …teamcursor / hc teamcursor-proxy, and must restart through that.
for (const [when, name] of [['before the move', 'teamcursor'], ['after the move', 'teambuild']]) {
  test(`cursor pool ${when}: update restarts it through launchd ${name} / hc ${name}-proxy`, async () => {
    const w = await makeWorld();
    const config = join(w.home, '.config', `${name}.json`);
    writeFileSync(config, JSON.stringify({ provider: 'cursor', proxy: { port: CLOSED_PORT, apiKey: 'fake-cursor-key' }, accounts: [{ name: 'cursor-1' }] }));
    w.config = config;
    await startServer(w, w.claude, config);
    const { status, result, stderr } = await update(w, [],
      { TEAMCLAUDE_CONFIG: config, TEAMCLAUDE_PROVIDER: 'cursor', FAKE_LAUNCHD_LABEL: `com.example.${name}` },
      () => {}, [fileURLToPath(new URL('../src/index.js', import.meta.url)), 'cursor']);
    assert.equal(status, 0, stderr);
    assert.equal(result.installs[0].result, 'updated');
    assert.deepEqual(result.installs[0].pools, [{ pool: 'teambuild', restart: true }]);
    assert.match(readFileSync(w.log, 'utf8'), new RegExp(`^hc kill ${name}-proxy$`, 'm'));
    assert.equal(version(w.claude), 'B');
    try { process.kill(JSON.parse(readFileSync(config.replace(/\.json$/, '.server.json'), 'utf8')).pid, 'SIGKILL'); } catch { /* gone */ }
  });
}

test('macOS: a server outside the hc terminal is not supervised: stop before changing anything', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result } = await update(w, [], { FAKE_HC_ELSEWHERE: 'always' });
  assert.equal(status, 1);
  assert.equal(result.installs[0].result, 'no_restart_method');
  assert.equal(version(w.claude), 'A');
  assert.doesNotMatch(existsSync(w.log) ? readFileSync(w.log, 'utf8') : '', /^hc kill /m, 'the unrelated terminal is left alone');
});

test('macOS: a new server that is not the hc terminal\'s after the restart is a failed restart, not an update', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, [], { FAKE_HC_ELSEWHERE: 'after-kill' });
  assert.equal(status, 1, stderr);
  assert.notEqual(result.installs[0].result, 'updated');
  assert.match(result.installs[0].failure ?? '', /teamclaude-proxy/);
});

test('macOS: without the hc terminal an old tmux session is not a supervisor any more (tmux removed 2026-11-13)', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result } = await update(w, [], { FAKE_HC_LIVE: '0' });
  assert.equal(status, 1);
  assert.equal(result.installs[0].result, 'no_restart_method');
  assert.equal(version(w.claude), 'A');
  assert.ok(!existsSync(w.log) || !/^tmux /m.test(readFileSync(w.log, 'utf8')), 'tmux is never asked');
});

test('no supervisor to restart the pool: stop before changing anything', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const { status, result } = await update(w, [], { FAKE_SYSTEMD: '0', FAKE_NO_LAUNCHD: '1' });
  assert.equal(status, 1);
  assert.equal(result.installs[0].result, 'no_restart_method');
  assert.equal(version(w.claude), 'A');
  assert.deepEqual(backups(w.claude), []);
});

test('only the two newest backups of each kind are kept', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  for (const d of ['20200101', '20200102-000000', '20200103-000000']) cpSync(join(w.claude, 'src'), join(w.claude, `src.pre-${d}`), { recursive: true });
  assert.equal((await update(w, [])).result.installs[0].result, 'updated');
  const pre = backups(w.claude).filter(n => n.startsWith('src.pre-')).sort();
  assert.equal(pre.length, 2);
  assert.equal(pre[0], 'src.pre-20200103-000000');
});

test('--all updates every install it finds and leaves app-mode installs alone', async () => {
  const w = await makeWorld();
  const codex = w.install('teamcodex-global'); // installed, not running
  const app = join(w.home, '.local', 'share', 'teamproxy-app', 'grok', 'lib', 'node_modules', 'teamcodex');
  cpSync(w.claude, app, { recursive: true });
  const grokConfig = join(w.home, '.config', 'teamgrok.json');
  writeFileSync(grokConfig, JSON.stringify({ provider: 'grok', proxy: { port: CLOSED_PORT, apiKey: 'fake-grok-key' }, accounts: [] }));
  await startServer(w, w.claude);
  await startServer(w, app, grokConfig); // an app-mode server for another pool
  const { status, result, stderr } = await update(w, ['--all']);
  assert.equal(status, 0, stderr);
  assert.ok(result.installs.some(i => i.result === 'skipped_app'), 'app-mode install reported');
  assert.equal(result.installs.filter(i => i.result === 'updated').length, 2);
  assert.equal(version(w.claude), 'B');
  assert.equal(version(codex), 'B');
  assert.equal(version(app), 'A');
  assert.match(stderr, /앱 모드 설치본/);
  assert.equal(restarts(w), 1, 'only the running claude pool restarts');
});

test('SIGTERM after the swap puts the old files back', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  let sent = false;
  // The supervisor never brings the server back, so update sits in the restart wait.
  const { status, result } = await update(w, [], { FAKE_NO_RESPAWN: '1' }, (err, child) => {
    if (!sent && /다시 띄움/.test(err)) { sent = true; setTimeout(() => child.kill('SIGTERM'), 300); }
  });
  assert.equal(status, 130);
  assert.equal(result.error, 'interrupted');
  assert.equal(result.installs[0].result, 'interrupted_restored');
  assert.equal(version(w.claude), 'A');
  assert.ok(!existsSync(join(w.claude, '.update.lock')));
  assert.equal(restarts(w), 2, 'the restarted pool is restarted again on the old files');
});

test('a backup name already taken in the same second gets a new suffix', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  const two = n => String(n).padStart(2, '0');
  for (let s = 0; s < 6; s++) {
    const d = new Date(Date.now() + s * 1000);
    const stamp = `${d.getFullYear()}${two(d.getMonth() + 1)}${two(d.getDate())}-${two(d.getHours())}${two(d.getMinutes())}${two(d.getSeconds())}`;
    mkdirSync(join(w.claude, `src.pre-${stamp}`));
    writeFileSync(join(w.claude, `src.pre-${stamp}`, 'keep'), ''); // non-empty: rename() onto it fails
  }
  const { result, stderr } = await update(w, []);
  assert.equal(result.installs[0].result, 'updated', stderr);
  assert.equal(version(w.claude), 'B');
});

test('update also brings the ~/.claude status line copies to the target commit, settings.json untouched', async () => {
  const w = await makeWorld();
  const dir = join(w.home, '.claude');
  installStatusline(dir, 'A');
  const settings = readFileSync(join(dir, 'settings.json'));
  const config = readFileSync(join(dir, 'teamclaude-statusline-config.json'));
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'updated');
  assert.equal(result.statusline.result, 'updated');
  assert.deepEqual([...result.statusline.files].sort(), [...STATUSLINE].sort());
  assert.deepEqual(statuslineVersions(dir), ['B', 'B', 'B', 'B', 'B']);
  for (const n of STATUSLINE) {
    assert.equal(statSync(join(dir, n)).mode & 0o777, SHARED_MODE.has(n) ? 0o644 : 0o755, n);
    assert.equal(readdirSync(dir).filter(f => f.startsWith(`${n}.pre-`)).length, 1, `${n} backed up`);
  }
  assert.ok(!readdirSync(dir).some(f => f.includes('.new-')), 'staging renamed into place');
  assert.equal(readFileSync(join(dir, 'teamclaude-statusline-installed-sha'), 'utf8').trim(), w.c.B);
  assert.ok(readFileSync(join(dir, 'settings.json')).equals(settings), 'settings.json byte for byte');
  assert.ok(readFileSync(join(dir, 'teamclaude-statusline-config.json')).equals(config));
});

test('an up-to-date install still brings stale status line copies up (install.sh\'s CLAUDE_DIR, not CLAUDE_CONFIG_DIR); a second run is a no-op', async () => {
  const w = await makeWorld({ installAt: 'B' });
  const dir = join(w.root, 'claude-dir');
  const other = join(w.root, 'claude-config');
  installStatusline(dir, 'A');
  installStatusline(other, 'A');
  const env = { CLAUDE_DIR: dir, CLAUDE_CONFIG_DIR: other };
  await startServer(w, w.claude);
  let { status, result, stderr } = await update(w, [], env);
  assert.equal(status, 0, stderr);
  assert.equal(result.installs[0].result, 'up_to_date');
  assert.equal(result.statusline.result, 'updated');
  assert.deepEqual(statuslineVersions(dir), ['B', 'B', 'B', 'B', 'B']);
  assert.deepEqual(statuslineVersions(other), ['A', 'A', 'A', 'A', 'A'], 'CLAUDE_CONFIG_DIR is not the status line folder');
  assert.ok(!existsSync(join(w.home, '.claude')), 'the default dir is not created');
  ({ status, result } = await update(w, [], env));
  assert.equal(status, 0);
  assert.equal(result.statusline.result, 'up_to_date');
  assert.equal(readdirSync(dir).filter(f => f.includes('.pre-')).length, 5, 'no new backups');
});

test('an asset the target commit lacks is left as is and the sha marker is not written', async () => {
  const w = await makeWorld();
  const dir = join(w.home, '.claude');
  installStatusline(dir, 'A');
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, ['--ref', 'noautoupdate']);
  assert.equal(status, 0, stderr);
  assert.equal(result.statusline.result, 'updated');
  assert.deepEqual(result.statusline.skipped, ['statusline-autoupdate.sh']);
  assert.deepEqual(statuslineVersions(dir), ['B', 'B', 'B', 'B', 'A']);
  assert.ok(!existsSync(join(dir, 'teamclaude-statusline-installed-sha')), 'marker would claim the old autoupdate.sh is N\'s');
});

test('a hand-edited status line file is kept with one notice; the others update and update succeeds', async () => {
  const w = await makeWorld();
  const dir = join(w.home, '.claude');
  installStatusline(dir, 'A');
  writeFileSync(join(dir, 'teamclaude-selector.sh'), '# my own selector\n');
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.ok, true);
  assert.deepEqual(result.statusline.local, ['teamclaude-selector.sh']);
  assert.equal(readFileSync(join(dir, 'teamclaude-selector.sh'), 'utf8'), '# my own selector\n');
  assert.equal(readFileSync(join(dir, 'statusline-teamclaude.mjs'), 'utf8'), '# statusline-teamclaude.mjs B\n');
  assert.equal(stderr.match(/손으로 고친/g)?.length, 1, stderr);
  assert.ok(!existsSync(join(dir, 'teamclaude-statusline-installed-sha')), 'not marked as the target while a file differs');
});

test('no status line on the machine: update creates nothing; --dry-run changes no status line file', async () => {
  const w = await makeWorld();
  await startServer(w, w.claude);
  let { status, result } = await update(w, []);
  assert.equal(status, 0);
  assert.equal(result.installs[0].result, 'updated');
  assert.equal(result.statusline.result, 'not_installed');
  assert.ok(!existsSync(join(w.home, '.claude')));

  const dir = join(w.home, '.claude');
  installStatusline(dir, 'A');
  const before = readdirSync(dir).sort();
  ({ status, result } = await update(w, ['--dry-run']));
  assert.equal(status, 0);
  assert.equal(result.statusline.result, 'dry_run');
  assert.equal(result.statusline.files.length, 5);
  assert.deepEqual(readdirSync(dir).sort(), before);
  assert.deepEqual(statuslineVersions(dir), ['A', 'A', 'A', 'A', 'A']);
});

test('an install still on the Python status line: update brings the Node files, then points settings.json at them; the next update removes the Python pair',
  async () => {
    const w = await makeWorld();
    const dir = join(w.home, '.claude');
    mkdirSync(dir, { recursive: true });
    // What install.sh left before 2026-11-29 (the fork's own bytes) and its registered command.
    for (const n of PYTHON_PAIR) writeFileSync(join(dir, n), `#!/bin/sh\necho OLD ${n}\n`, { mode: 0o755 });
    for (const n of ['teamclaude-selector.sh', 'statusline-autoupdate.sh']) writeFileSync(join(dir, n), `# ${n} A\n`);
    const settings = { theme: 'dark', statusLine: { type: 'command', command: `'${join(dir, 'statusline-wrapper.py')}'`, refreshInterval: 30 } };
    writeFileSync(join(dir, 'settings.json'), JSON.stringify(settings, null, 2));
    writeFileSync(join(dir, 'teamclaude-statusline-config.json'), '{"previousStatusLine": null}\n');
    await startServer(w, w.claude);
    let { status, result, stderr } = await update(w, ['--dry-run']);
    assert.equal(status, 0, stderr);
    assert.equal(result.statusline.settings, 'switched');
    assert.match(readFileSync(join(dir, 'settings.json'), 'utf8'), /statusline-wrapper\.py/, 'dry run: settings unchanged');
    ({ status, result, stderr } = await update(w, []));
    assert.equal(status, 0, stderr);
    assert.equal(result.statusline.settings, 'switched');
    assert.deepEqual(statuslineVersions(dir), ['B', 'B', 'B', 'B', 'B']);
    const after = JSON.parse(readFileSync(join(dir, 'settings.json'), 'utf8'));
    assert.equal(after.theme, 'dark');
    assert.equal(after.statusLine.refreshInterval, 30);
    assert.match(after.statusLine.command, /^\S*node '?\S*statusline-wrapper\.mjs'?$/, after.statusLine.command);
    assert.equal(readdirSync(dir).filter(f => f.startsWith('settings.json.bak-')).length, 1);
    // A Claude Code started before the switch may still run the old command: the Python pair stays this time.
    for (const n of PYTHON_PAIR) assert.ok(existsSync(join(dir, n)), n);
    ({ status, result, stderr } = await update(w, []));
    assert.equal(status, 0, stderr);
    assert.deepEqual([...result.statusline.removed].sort(), [...PYTHON_PAIR].sort());
    for (const n of PYTHON_PAIR) assert.ok(!existsSync(join(dir, n)), n);
    assert.equal(JSON.parse(readFileSync(join(dir, 'settings.json'), 'utf8')).statusLine.command, after.statusLine.command);
  });

test('a hand-edited Python copy and someone else\'s status line command are left alone', async () => {
  const w = await makeWorld();
  const dir = join(w.home, '.claude');
  installStatusline(dir, 'A');
  writeFileSync(join(dir, 'statusline-wrapper.py'), '# my own python\n');
  const theirs = { statusLine: { type: 'command', command: '/opt/other/statusline.sh' } };
  writeFileSync(join(dir, 'settings.json'), JSON.stringify(theirs));
  await startServer(w, w.claude);
  const { status, result, stderr } = await update(w, []);
  assert.equal(status, 0, stderr);
  assert.equal(result.statusline.settings, undefined);
  assert.equal(readFileSync(join(dir, 'settings.json'), 'utf8'), JSON.stringify(theirs));
  assert.equal(readFileSync(join(dir, 'statusline-wrapper.py'), 'utf8'), '# my own python\n');
});

// A client-mode config has no local server. `update` still plans this machine's install
// (`--dry-run`/`--ref`/`--json`) and names no pool to restart. The running code is the
// install copy: a git checkout is not an install and stops before any file plan.
test('client mode: update --dry-run prints the overlay plan and restarts no pool', async () => {
  const w = await makeWorld();
  const seed = join(w.root, 'seed');
  const repoRoot = fileURLToPath(new URL('..', import.meta.url));
  rmSync(join(seed, 'src'), { recursive: true, force: true });
  cpSync(join(repoRoot, 'src'), join(seed, 'src'), { recursive: true });
  cpSync(join(repoRoot, 'package.json'), join(seed, 'package.json'));
  sh(seed, 'git', ['add', '-A']);
  sh(seed, 'git', ['commit', '-qm', 'R1 real src']);
  const r1 = sh(seed, 'git', ['rev-parse', 'HEAD']).trim();
  rmSync(join(w.claude, 'src'), { recursive: true, force: true });
  const tar = spawnSync('git', ['-C', seed, 'archive', r1, 'src', 'package.json'], { maxBuffer: 64 * 1024 * 1024 });
  assert.equal(tar.status, 0, String(tar.stderr));
  const extracted = spawnSync('tar', ['-x', '-C', w.claude], { input: tar.stdout });
  assert.equal(extracted.status, 0, String(extracted.stderr));
  const marker = '\n// client-update-marker\n';
  writeFileSync(join(seed, 'src', 'index.js'), readFileSync(join(seed, 'src', 'index.js'), 'utf8') + marker);
  sh(seed, 'git', ['add', '-A']);
  sh(seed, 'git', ['commit', '-qm', 'R2 marker']);
  sh(seed, 'git', ['push', '-q', w.origin, 'HEAD:main']);
  const cfg = JSON.parse(readFileSync(w.config, 'utf8'));
  const token = 'client-token-not-printed';
  cfg.client = { url: 'https://pool.example.ts.net:8456', token };
  writeFileSync(w.config, JSON.stringify(cfg));
  const before = readFileSync(join(w.claude, 'src', 'index.js'));
  assert.equal(before.includes('client-update-marker'), false);
  const { status, result, stderr } = await update(
    w, ['--dry-run', '--ref', 'main'], {}, () => {}, [join(w.claude, 'src', 'teamclaude.js')],
  );
  assert.equal(status, 0, stderr);
  assert.equal(result.ok, true);
  assert.equal(result.installs[0].result, 'dry_run');
  assert.match(stderr, /파일 \d+개 바뀜/);
  assert.match(stderr, /다시 띄울 풀: 없음/);
  assert.match(stderr, /덮습니다/);
  assert.doesNotMatch(stderr, /풀 기계/);
  assert.equal(`${stderr}\n${JSON.stringify(result)}`.includes(token), false);
  assert.deepEqual(readFileSync(join(w.claude, 'src', 'index.js')), before);
});
