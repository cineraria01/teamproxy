import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

// scripts/teamproxy-hc-server (launchd supervisor) against a fake `hc` (TEAMPROXY_HC) and a fake sleep
// (TEAMPROXY_HC_SLEEP) that only records its argument.
const script = fileURLToPath(new URL('../scripts/teamproxy-hc-server', import.meta.url));

// State lives in $D: term.json (absent = no terminal), screen, core-down, calls, sleeps, and on-run / on-wait
// (the JSON the terminal gets when `run` starts it / `wait` returns).
const FAKE_HC = `#!/bin/sh
D=$(dirname "$0")
echo "$1" >> "$D/calls"
case $1 in
  get) [ -f "$D/core-down" ] && exit 1
       [ -f "$D/term.json" ] || { echo '{"error":{"kind":"not_found"}}'; exit 3; }
       cat "$D/term.json" ;;
  run) echo "$*" >> "$D/runs"; cp "$D/on-run" "$D/term.json"; echo '{"address":"t1"}' ;;
  wait) [ -f "$D/on-wait" ] && cp "$D/on-wait" "$D/term.json"; exit 0 ;;
  read) cat "$D/screen" ;;
  rm) rm -f "$D/term.json" ;;
esac
`;

function term(state, lifeMs, exitCode = 1) {
  return JSON.stringify({ address: 't1', argv: ['/usr/bin/env', '-i'], created_ms: 1795900000000, exit_code: exitCode,
    finished_ms: 1795900000000 + lifeMs, name: 'teamclaude-proxy', signal: null, state });
}

function setup(t) {
  const home = mkdtempSync(join(tmpdir(), 'tp-hc-server-'));
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const d = join(home, 'fake');
  mkdirSync(d);
  writeFileSync(join(d, 'hc'), FAKE_HC, { mode: 0o755 });
  writeFileSync(join(d, 'sleep'), `#!/bin/sh\necho "$1" >> "${d}/sleeps"\n/bin/sleep 0.02\n`, { mode: 0o755 });
  writeFileSync(join(d, 'screen'), '[TeamClaude] A server is already running on port 3456 (pid 4242).\n\n   \n' + 'x'.repeat(300) + '\n');
  const env = { HOME: home, PATH: process.env.PATH, TEAMPROXY_HC: join(d, 'hc'), TEAMPROXY_HC_SLEEP: join(d, 'sleep') };
  const read = (f) => (existsSync(join(d, f)) ? readFileSync(join(d, f), 'utf8') : '');
  return { home, d, env, read, spins: join(home, '.local/state/teamproxy-hc-server/teamclaude.spins'),
    run: () => spawnSync('/bin/sh', [script, 'teamclaude'], { env, encoding: 'utf8', timeout: 10000 }) };
}

test('a server that ends at once pauses longer from the second start on, and the reason is logged', (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'on-run'), term('live', 0));
  writeFileSync(join(s.d, 'on-wait'), term('finished', 2000));   // "already running" -> exits after 2 s
  const outs = [1, 2, 3].map(() => s.run());
  for (const r of outs) assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(s.read('sleeps').trim().split('\n'), ['10', '20', '40']);
  assert.equal(readFileSync(s.spins, 'utf8').trim(), '3');
  const first = outs[0].stdout;
  assert.match(first, /teamclaude-proxy ended: exit 1 signal null after 2s/);
  assert.match(first, /\| \[TeamClaude\] A server is already running on port 3456 \(pid 4242\)\./);
  assert.ok(!/\|\s*$/m.test(first), 'blank screen lines are skipped');
  assert.match(first, /\| x{200}$/m, 'each line is cut to 200 characters');
  assert.ok(!/x{201}/.test(first));
  assert.match(first, /SPINNING: teamclaude server ended within 30s 1 time/);
  assert.doesNotMatch(outs[1].stdout, /SPINNING/);
  // the screen is read before the terminal is removed
  const calls = s.read('calls').trim().split('\n');
  assert.ok(calls.indexOf('read') >= 0 && calls.indexOf('read') < calls.indexOf('rm'), calls.join(' '));
  assert.match(s.read('runs'), /--name teamclaude-proxy .*\/usr\/bin\/env -i HOME=/);
});

test('the tenth spin is announced again and the pause stops at ten minutes', (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'on-run'), term('live', 0));
  writeFileSync(join(s.d, 'on-wait'), term('finished', 500));
  mkdirSync(join(s.home, '.local/state/teamproxy-hc-server'), { recursive: true });
  writeFileSync(s.spins, '9\n');
  const r = s.run();
  assert.match(r.stdout, /SPINNING: .* 10 time/);
  assert.equal(s.read('sleeps').trim(), '600');
  s.run();
  assert.equal(s.read('sleeps').trim().split('\n')[1], '600');
});

test('a server that ran long clears the spin count and restarts without a pause', (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'on-run'), term('live', 0));
  writeFileSync(join(s.d, 'on-wait'), term('finished', 3_600_000, 0));
  mkdirSync(join(s.home, '.local/state/teamproxy-hc-server'), { recursive: true });
  writeFileSync(s.spins, '5\n');
  const r = s.run();
  assert.equal(r.status, 0);
  assert.match(r.stdout, /ended: exit 0 signal null after 3600s/);
  assert.equal(existsSync(s.spins), false);
  assert.equal(s.read('sleeps'), '');
});

test('a server that ended before the first look is watched and counted, not started again in a loop', (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'on-run'), term('finished', 100));
  const r = s.run();
  assert.equal(r.status, 0, r.stderr);
  assert.equal(s.read('runs').trim().split('\n').length, 1);
  assert.equal(s.read('sleeps').trim(), '10');
});

test('a live terminal is adopted, never started a second time', (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'term.json'), term('live', 0));
  writeFileSync(join(s.d, 'on-wait'), term('finished', 7_200_000, 0));
  const r = s.run();
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stdout, /watching hc terminal teamclaude-proxy/);
  assert.equal(s.read('runs'), '');
  assert.equal(s.read('sleeps'), '');
});

test('nothing is started while the hc core cannot be reached', async (t) => {
  const s = setup(t);
  writeFileSync(join(s.d, 'core-down'), '');
  const child = spawn('/bin/sh', [script, 'teamclaude'], { env: s.env, stdio: 'ignore' });
  t.after(() => child.kill('SIGKILL'));
  await new Promise((r) => setTimeout(r, 600));
  assert.equal(child.exitCode, null, 'keeps waiting for the core');
  assert.ok(s.read('calls').includes('get'));
  assert.equal(s.read('runs'), '');
  assert.ok(!s.read('calls').includes('rm'));
});
