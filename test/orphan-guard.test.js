// test/helpers/orphan-guard.js: a server a test started must end when the test run is killed (2026-11-30: a
// cancelled merger spec verify left 19–20 `index.js server` / fake-install `teamclaude.js server` processes on
// mini-m6-3 and mini-m6-4 for 15 hours, many with parent 1). Two ways they outlived the run:
//   - a server spawned `detached` (what `run`'s auto-start does, and update.test.js's fake installs) sits in its own
//     session, so a hang-up or kill of the run's process group never reaches it;
//   - a plain child of a test file process that was killed by its pid alone (the runner ends a test file that way)
//     is reparented to 1 and runs on, since nothing stops a server whose parent went away.
// The run here is started the way `npm test` starts it (the package.json script's own flags), with a fixture test
// file holding one plain and one detached server, then killed hard.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, readFile, writeFile } from 'node:fs/promises';
import { readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { eventually, waitUntil } from './helpers/wait.js';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const CLI = join(ROOT, 'src', 'index.js');

// `node <flags> test/*.test.js` from package.json: the flags a real run gets, so the wiring itself is under test.
const script = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8')).scripts.test;
const RUNNER_FLAGS = script.replace(/^node\s+/, '').replace(/\s*test\/\*\.test\.js\s*$/, '').split(/\s+/).filter(Boolean);

const FIXTURE = `
import { test } from 'node:test';
import { spawn } from 'node:child_process';
import { writeFileSync } from 'node:fs';
const dir = process.env.ORPHAN_DIR;
function start(name, detached) {
  const configPath = dir + '/' + name + '.json';
  writeFileSync(configPath, JSON.stringify({
    proxy: { port: 0, host: '127.0.0.1', apiKey: 'tc-test', allowNoAccounts: true },
    upstream: 'http://127.0.0.1:9', activeWarmup: false, accounts: [],
  }));
  const child = spawn(process.execPath, [process.env.ORPHAN_CLI, 'server'], {
    detached, stdio: 'ignore', env: { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath },
  });
  if (detached) child.unref();
}
test('hold two servers until killed', async () => {
  start('plain', false);
  start('daemon', true);
  writeFileSync(dir + '/test-file.pid', String(process.pid));
  setInterval(() => {}, 1000);
  await new Promise(() => {});
});
`;

const alive = pid => { try { process.kill(pid, 0); return true; } catch (err) { return err.code === 'EPERM'; } };
const readJson = path => readFile(path, 'utf8').then(JSON.parse).catch(() => null);

async function startRun(t) {
  const dir = await mkdtemp(join(tmpdir(), 'tp-orphan-'));
  const fixture = join(dir, 'hold.test.mjs');
  await writeFile(fixture, FIXTURE);
  // A fresh run: none of this test file's own guard state, as `npm test` from a shell.
  const env = { ...process.env, ORPHAN_DIR: dir, ORPHAN_CLI: CLI };
  for (const key of ['NODE_TEST_CONTEXT', 'NODE_OPTIONS', 'TEAMPROXY_TEST_OWNERS']) delete env[key];
  // Its own process group, so the group can be killed without this test.
  const runner = spawn(process.execPath, [...RUNNER_FLAGS, fixture], { cwd: ROOT, env, detached: true, stdio: 'ignore' });
  const pids = new Set([runner.pid]);
  // Whatever the assertions say, nothing this test started outlives it (exact pids only).
  t.after(() => {
    try { process.kill(-runner.pid, 'SIGKILL'); } catch { /* gone */ }
    for (const pid of pids) { try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ } }
  });
  const servers = {};
  for (const name of ['plain', 'daemon']) {
    const state = await waitUntil(async () => {
      const value = await readJson(join(dir, `${name}.server.json`));
      return value?.workerPid ? value : null;
    }, `${name} server state with workerPid`, { intervalMs: 100 });
    servers[name] = [state.pid, state.workerPid];
    servers[name].forEach(pid => pids.add(pid));
  }
  const testFile = Number(await waitUntil(() => readFile(join(dir, 'test-file.pid'), 'utf8').catch(() => ''), 'test file pid'));
  pids.add(testFile);
  return { runner, testFile, servers };
}

test('a test file process killed alone: its plain and detached servers (supervisor and worker) end', { timeout: 90_000 }, async t => {
  const { testFile, servers } = await startRun(t);
  const all = [...servers.plain, ...servers.daemon];
  assert.ok(all.every(alive), 'servers up');
  process.kill(testFile, 'SIGKILL');
  const left = await eventually(() => { const l = all.filter(alive); return l.length ? null : l; }, { intervalMs: 100 });
  assert.deepEqual(left, [], `still running: ${all.filter(alive).join(' ')}`);
});

test('the whole run killed (its process group): the detached server ends too', { timeout: 90_000 }, async t => {
  const { runner, servers } = await startRun(t);
  assert.ok(servers.daemon.every(alive), 'detached server up');
  process.kill(-runner.pid, 'SIGKILL');
  const left = await eventually(() => { const l = servers.daemon.filter(alive); return l.length ? null : l; }, { intervalMs: 100 });
  assert.deepEqual(left, [], `still running: ${servers.daemon.filter(alive).join(' ')}`);
});
