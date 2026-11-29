// The process start token (src/platform.js processStartToken): a value fixed for a process's whole life, so a
// recorded server identity still matches after the wall clock steps (2026-11-29: Linux `ps lstart` is computed
// as "now − uptime + start ticks", so every live process's lstart moved with each clock step on chw-wsl).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { processStartToken } from '../src/platform.js';

const BOOT = '0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0';

async function fakeProc(entries, bootId = BOOT) {
  const root = await mkdtemp(join(tmpdir(), 'teamproxy-fake-proc-'));
  await mkdir(join(root, 'sys', 'kernel', 'random'), { recursive: true });
  if (bootId !== null) await writeFile(join(root, 'sys', 'kernel', 'random', 'boot_id'), `${bootId}\n`);
  for (const [pid, stat] of Object.entries(entries)) {
    await mkdir(join(root, pid));
    await writeFile(join(root, pid, 'stat'), stat);
  }
  return root;
}

// Fields 3..52 of /proc/<pid>/stat after the command name; field 22 (starttime) is the 20th of them.
function statLine(pid, comm, starttime, ppid = 1) {
  const after = ['S', String(ppid), ...Array.from({ length: 17 }, (_, i) => String(i)), String(starttime),
    ...Array.from({ length: 30 }, () => '0')];
  return `${pid} (${comm}) ${after.join(' ')}\n`;
}

test('Linux: the token is boot_id + start ticks, read past a command name with spaces and parentheses', async () => {
  const root = await fakeProc({ 4242: statLine(4242, 'node (x) y)', 15511587, 777) });
  assert.equal(processStartToken(4242, { platform: 'linux', procRoot: root }), `linux:${BOOT}:15511587`);
});

test('Linux: a later process reusing the pid has another token; another boot has another token', async () => {
  const first = await fakeProc({ 4242: statLine(4242, 'node', 15511587) });
  const reused = await fakeProc({ 4242: statLine(4242, 'node', 15519999) });
  const rebooted = await fakeProc({ 4242: statLine(4242, 'node', 15511587) }, 'ffffffff-0000-0000-0000-000000000000');
  const a = processStartToken(4242, { platform: 'linux', procRoot: first });
  assert.notEqual(processStartToken(4242, { platform: 'linux', procRoot: reused }), a);
  assert.notEqual(processStartToken(4242, { platform: 'linux', procRoot: rebooted }), a);
});

test('Linux: a missing or malformed entry, or no boot_id, gives null (identity unverifiable, fail closed)', async () => {
  const root = await fakeProc({ 1: '1 (init S 0 1\n', 2: statLine(2, 'x', 'notanumber'), 3: statLine(3, 'x', 99) });
  for (const pid of [1, 2, 99999]) assert.equal(processStartToken(pid, { platform: 'linux', procRoot: root }), null);
  const noBoot = await fakeProc({ 3: statLine(3, 'x', 99) }, null);
  assert.equal(processStartToken(3, { platform: 'linux', procRoot: noBoot }), null);
  for (const pid of [0, -1, 1.5, '3', null]) assert.equal(processStartToken(pid, { platform: 'linux', procRoot: root }), null);
});

test('Linux: the real /proc token of this process is stable across reads', { skip: !existsSync('/proc/self/stat') }, () => {
  const token = processStartToken(process.pid, { platform: 'linux' });
  assert.match(token, /^linux:[0-9a-f-]{36}:\d+$/);
  assert.equal(processStartToken(process.pid, { platform: 'linux' }), token);
});

test('macOS: the token is the ps lstart the kernel recorded at fork; Windows has none', { skip: process.platform === 'win32' }, () => {
  const lstart = spawnSync('ps', ['-o', 'lstart=', '-p', String(process.pid)], {
    encoding: 'utf8', env: { ...process.env, LC_ALL: '', LC_TIME: 'C' },
  }).stdout.trim();
  assert.equal(processStartToken(process.pid, { platform: 'darwin' }), lstart);
  assert.equal(processStartToken(process.pid, { platform: 'win32' }), null);
});
