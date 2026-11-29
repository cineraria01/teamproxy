import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { chmod, copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

// docs/install/INSTALL-ALL.md §1-2 builds ~/.local/bin/teamclaude; its resume guard must refuse a second run of a
// session that a live Claude already runs (exit 75) and let everything else through.
const doc = fileURLToPath(new URL('../docs/install/INSTALL-ALL.md', import.meta.url));

async function buildWrapper() {
  const text = await readFile(doc, 'utf8');
  const start = text.indexOf('cat > ~/.local/bin/teamclaude <<EOF\n');
  const end = text.indexOf('teamclaude --help | head -3', start);   // through the chmod line
  assert.ok(start >= 0 && end > start, 'wrapper recipe found in INSTALL-ALL.md §1-2');
  const home = await mkdtemp(join(tmpdir(), 'teamclaude-resume-guard-'));
  await mkdir(join(home, '.local', 'bin'), { recursive: true });
  await mkdir(join(home, '.claude', 'sessions'), { recursive: true });
  const made = spawnSync('/bin/sh', ['-c', text.slice(start, end)], { env: { ...process.env, HOME: home }, encoding: 'utf8' });
  assert.equal(made.status, 0, made.stderr);
  return home;
}

function run(home, args) {
  const env = { ...process.env, HOME: home };
  delete env.CLAUDE_CONFIG_DIR;
  return spawnSync(join(home, '.local', 'bin', 'teamclaude'), args, { env, encoding: 'utf8', timeout: 20000 });
}

// The procStart Claude writes on this OS: Linux the start ticks (field 22 of /proc/<pid>/stat), macOS `ps lstart`.
// Not lstart on Linux: it is "now − uptime + ticks" there and moves whenever the wall clock steps (chw-wsl, WSL: +3 s
// twice in 50 s, measured 2026-11-29), so a step between this read and the wrapper's made the guard see another
// process and this test fail once in 15 concurrent runs.
async function claudeProcStart(pid) {
  if (process.platform === 'linux') {
    const stat = await readFile(`/proc/${pid}/stat`, 'utf8');
    return stat.slice(stat.lastIndexOf(') ') + 2).split(' ')[19];
  }
  return spawnSync('ps', ['-o', 'lstart=', '-p', String(pid)], { env: { ...process.env, LC_ALL: 'C', TZ: 'UTC' }, encoding: 'utf8' }).stdout.trim();
}

test('install doc wrapper refuses to resume a session a live process runs', async (t) => {
  const home = await buildWrapper();
  const live = spawn('sleep', ['60']);
  t.after(async () => { live.kill(); await rm(home, { recursive: true, force: true }); });
  await new Promise(resolve => live.once('spawn', resolve));
  const procStart = await claudeProcStart(live.pid);
  const id = '11111111-2222-3333-4444-555555555555';
  // Claude writes compact JSON without a trailing newline
  await writeFile(join(home, '.claude', 'sessions', `${live.pid}.json`),
    JSON.stringify({ pid: live.pid, sessionId: id, cwd: '/tmp/work', name: 'busy-one', procStart }));

  for (const args of [['run', '--', '--resume', id], ['--', '-r', id], [`--resume=${id}`]]) {
    const r = run(home, args);
    assert.equal(r.status, 75, `${args.join(' ')}: ${r.stderr}`);
    assert.match(r.stderr, new RegExp(`세션 11111111는 pid ${live.pid}\\(busy-one, cwd /tmp/work\\)`));
  }

  // another id, or the same id whose process started at another time (pid reused), goes past the guard
  const other = run(home, ['-h', '--resume', '99999999-2222-3333-4444-555555555555']);
  assert.notEqual(other.status, 75, other.stderr);
  assert.doesNotMatch(other.stderr, /이미 돌리는 중/);
  await writeFile(join(home, '.claude', 'sessions', `${live.pid}.json`),
    JSON.stringify({ pid: live.pid, sessionId: id, cwd: '/tmp/work', name: 'busy-one', procStart: 'Mon Jan  1 00:00:00 2001' }));
  const reused = run(home, ['-h', '--resume', id]);
  assert.notEqual(reused.status, 75, reused.stderr);
});

// On Linux Claude writes procStart as the process's start ticks (field 22 of /proc/<pid>/stat), not a `ps lstart`
// date — the guard compared only lstart before 2026-11-29 and so stopped nothing there. The command name (field 2)
// may hold spaces and parentheses, so a naive field count reads the wrong number.
test('install doc wrapper matches the Linux start ticks Claude writes, even for a command name with ") "', {
  skip: process.platform !== 'linux' && 'Claude writes start ticks only on Linux',
}, async (t) => {
  const home = await buildWrapper();
  const bin = join(home, 'a) b (c');
  await copyFile('/bin/sleep', bin);
  await chmod(bin, 0o755);
  const live = spawn(bin, ['60']);
  t.after(async () => { live.kill(); await rm(home, { recursive: true, force: true }); });
  await new Promise(resolve => live.once('spawn', resolve));
  const stat = await readFile(`/proc/${live.pid}/stat`, 'utf8');
  assert.match(stat, /\(a\) b \(c\)/, 'the test process carries the awkward name');
  const ticks = stat.slice(stat.lastIndexOf(') ') + 2).split(' ')[19];
  const id = '11111111-2222-3333-4444-555555555555';
  await writeFile(join(home, '.claude', 'sessions', `${live.pid}.json`),
    JSON.stringify({ pid: live.pid, sessionId: id, cwd: '/tmp/work', name: 'busy-one', procStart: ticks }));
  const r = run(home, ['-h', '--resume', id]);
  assert.equal(r.status, 75, r.stderr);

  // Other ticks (a reused pid) go past the guard.
  await writeFile(join(home, '.claude', 'sessions', `${live.pid}.json`),
    JSON.stringify({ pid: live.pid, sessionId: id, cwd: '/tmp/work', name: 'busy-one', procStart: String(Number(ticks) + 1) }));
  assert.notEqual(run(home, ['-h', '--resume', id]).status, 75);
});
