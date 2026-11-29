// src/win32-update.js updateClone: the Windows `<pool> update` (git clone fast-forward, restart through the task,
// verify, roll back). Real git on throwaway local repos (no network); restart/verify/quiesce are stubs, so no
// task and no server is touched.
import { test, beforeEach, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { sourceHash } from '../src/update.js';
import { updateClone } from '../src/win32-update.js';

let t;
const git = (cwd, ...args) => execFileSync('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'core.hooksPath=/dev/null',
  '-c', 'init.defaultBranch=main', ...args], { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();

function commit(dir, content) {
  writeFileSync(join(dir, 'src', 'index.js'), content);
  git(dir, 'add', 'src/index.js');
  git(dir, 'commit', '-q', '-m', content);
  git(dir, 'push', '-q', 'origin', 'HEAD:main');
  return git(dir, 'rev-parse', 'HEAD');
}

beforeEach(() => {
  const dir = mkdtempSync(join(tmpdir(), 'teamproxy-win-update-'));
  const origin = join(dir, 'origin.git');
  const work = join(dir, 'work');
  const clone = join(dir, 'clone');
  git(dir, 'init', '-q', '--bare', origin);
  git(dir, 'clone', '-q', origin, work);
  mkdirSync(join(work, 'src'));
  const a = commit(work, 'export const v = 1;\n');
  git(dir, 'clone', '-q', origin, clone);
  const b = commit(work, 'export const v = 2;\n');
  t = { dir, work, clone, a, b };
});

afterEach(() => rmSync(t.dir, { recursive: true, force: true }));

/** Stub ops recording what was asked; `verifyFails` makes verify fail. */
function ops({ live = { sourceHash: 'running', active: 0 }, verifyFails = false, quiet = true } = {}) {
  const calls = [];
  return {
    calls,
    live: async p => { calls.push(['live', p.pool]); return live; },
    quiesce: async pools => { calls.push(['quiesce', pools.map(p => p.pool).join(',')]); return quiet ? { ok: true } : { ok: false, active: 2 }; },
    probe: async () => 200,
    restart: async p => { calls.push(['restart', p.pool, git(t.clone, 'rev-parse', 'HEAD')]); return ''; },
    verify: async p => { calls.push(['verify', p.pool]); return verifyFails ? `${p.pool} 모델 목록 HTTP 502(전에는 200)` : ''; },
  };
}
const pools = () => [{ pool: 'teamcodex', config: { accounts: [{ name: 'c1' }] } }];
const run = (o, extra = {}) => updateClone({ root: t.clone, pools: pools(), say: () => {}, ops: o, ...extra });
const head = () => git(t.clone, 'rev-parse', 'HEAD');

test('updates: fast-forward, quiesce, restart on the new code, verify', async () => {
  const o = ops();
  const r = await run(o);
  assert.equal(r.result, 'updated', r.message);
  assert.equal(r.ok, true);
  assert.equal(head(), t.b);
  assert.deepEqual(o.calls.filter(c => c[0] === 'restart'), [['restart', 'teamcodex', t.b]]);
  assert.ok(o.calls.some(c => c[0] === 'verify'));
});

test('a failed verify rolls the clone back and restarts on the old code', async () => {
  const o = ops({ verifyFails: true });
  const r = await run(o);
  assert.equal(r.result, 'restored', r.message);
  assert.equal(r.ok, false);
  assert.match(r.message, /HTTP 502/);
  assert.equal(head(), t.a);
  assert.deepEqual(o.calls.filter(c => c[0] === 'restart').map(c => c[2]), [t.b, t.a]);
});

test('refuses without changing anything: local edits, busy pool, not a clone, wrong branch', async () => {
  writeFileSync(join(t.clone, 'src', 'index.js'), 'edited\n');
  let r = await run(ops());
  assert.equal(r.result, 'local_changes');
  assert.equal(head(), t.a);
  git(t.clone, 'checkout', '-q', '--', 'src/index.js');

  const busy = ops({ quiet: false });
  r = await run(busy);
  assert.equal(r.result, 'wait_timeout');
  assert.equal(head(), t.a);
  assert.ok(!busy.calls.some(c => c[0] === 'restart'));

  r = await updateClone({ root: t.dir, pools: [], say: () => {}, ops: ops() });
  assert.equal(r.result, 'not_a_clone');

  git(t.clone, 'checkout', '-q', '-b', 'other');
  r = await run(ops());
  assert.equal(r.result, 'not_on_branch');
});

test('up to date: nothing restarted unless a server still runs other code (after --no-restart)', async () => {
  let r = await run(ops(), { restart: false });
  assert.equal(r.result, 'updated_no_restart');
  assert.equal(head(), t.b);

  const current = sourceHash(join(t.clone, 'src'));
  const same = ops({ live: { sourceHash: current, active: 0 } });
  r = await run(same);
  assert.equal(r.result, 'up_to_date');
  assert.ok(!same.calls.some(c => c[0] === 'restart'));

  const stale = ops({ live: { sourceHash: 'older', active: 0 } });
  r = await run(stale);
  assert.equal(r.result, 'updated');
  assert.deepEqual(stale.calls.filter(c => c[0] === 'restart').map(c => c[2]), [t.b]);
});

test('a pool whose task has no running server is updated on disk but not started; --dry-run changes nothing', async () => {
  let r = await run(ops(), { dryRun: true });
  assert.equal(r.result, 'dry_run');
  assert.equal(head(), t.a);

  const down = ops({ live: null });
  r = await run(down);
  assert.equal(r.result, 'updated');
  assert.equal(head(), t.b);
  assert.ok(!down.calls.some(c => c[0] === 'restart'));
});

test('updateCommand --json (win32): after the clone moves, the ~/.claude status line copies follow origin/main', () => {
  // A clone of a fork that carries this repo's src/ plus status line assets v1, then v2 on origin; no pool task.
  // statusline/ files per version; the renderer (src/hud/render.js → teamclaude-render.mjs) is this repo's in both.
  const ASSETS = ['statusline-teamclaude.mjs', 'statusline-wrapper.mjs', 'teamclaude-selector.sh', 'statusline-autoupdate.sh'];
  const dir = join(t.dir, 'cli');
  const [origin, work, clone, home] = ['origin.git', 'work', 'clone', 'home'].map(n => join(dir, n));
  mkdirSync(join(dir, 'fake', 'tasks'), { recursive: true });
  git(dir, 'init', '-q', '--bare', origin);
  git(dir, 'clone', '-q', origin, work);
  cpSync(fileURLToPath(new URL('../src', import.meta.url)), join(work, 'src'), { recursive: true });
  cpSync(fileURLToPath(new URL('../package.json', import.meta.url)), join(work, 'package.json'));
  const assets = v => {
    mkdirSync(join(work, 'statusline'), { recursive: true });
    for (const n of ASSETS) writeFileSync(join(work, 'statusline', n), `# ${n} ${v}\n`);
    git(work, 'add', '-A');
    git(work, 'commit', '-q', '-m', v);
    git(work, 'push', '-q', 'origin', 'HEAD:main');
    return git(work, 'rev-parse', 'HEAD');
  };
  assets('v1');
  git(dir, 'clone', '-q', origin, clone);
  const v2 = assets('v2');
  const claude = join(home, '.claude');
  mkdirSync(claude, { recursive: true });
  for (const n of ASSETS) writeFileSync(join(claude, n), `# ${n} v1\n`);
  cpSync(fileURLToPath(new URL('../src/hud/render.js', import.meta.url)), join(claude, 'teamclaude-render.mjs'));

  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(TEAMCLAUDE_|TEAMPROXY_|CLAUDE_DIR$|XDG_)/.test(k)));
  const r = spawnSync(process.execPath, [join(clone, 'src', 'index.js'), 'update', '--json'], {
    encoding: 'utf8', timeout: 60_000,
    env: {
      ...env, HOME: home, USERPROFILE: home, XDG_CONFIG_HOME: join(dir, 'config'), TEAMCLAUDE_CONFIG: join(dir, 'config', 'teamclaude.json'),
      NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT || 'child-v8', TEAMPROXY_APP_PLATFORM: 'win32',
      TEAMPROXY_WIN_SCHTASKS: fileURLToPath(new URL('./helpers/fake-schtasks.mjs', import.meta.url)), FAKE_SCHTASKS_DIR: join(dir, 'fake'),
    },
  });
  assert.equal(r.status, 0, r.stderr);
  const result = JSON.parse(r.stdout.trim().split('\n').pop());
  assert.equal(result.result, 'updated', r.stderr);
  assert.equal(git(clone, 'rev-parse', 'HEAD'), v2);
  assert.equal(result.statusline.result, 'updated', r.stderr);
  for (const n of ASSETS) assert.equal(readFileSync(join(claude, n), 'utf8'), `# ${n} v2\n`);
  assert.equal(readFileSync(join(claude, 'teamclaude-statusline-installed-sha'), 'utf8').trim(), v2);
});

test('the status line scripts/install-win.mjs puts in place: update brings its files to the new commit and keeps the Windows command', async () => {
  const { installClaudeStatusLine, statusLineCmd } = await import('../scripts/install-win.mjs');
  const { STATUSLINE_ASSETS, syncStatusline } = await import('../src/update.js');
  const repo = join(t.dir, 'sl-repo');
  mkdirSync(repo);
  git(repo, 'init', '-q');
  for (const [, [from]] of Object.entries(STATUSLINE_ASSETS)) {
    mkdirSync(join(repo, from, '..'), { recursive: true });
    cpSync(fileURLToPath(new URL(`../${from}`, import.meta.url)), join(repo, from));
  }
  git(repo, 'add', '-A');
  git(repo, 'commit', '-q', '-m', 'v1');
  const v1 = git(repo, 'rev-parse', 'HEAD');
  const claude = join(t.dir, 'home', '.claude');
  const said = [];
  const notes = installClaudeStatusLine({ root: repo, dir: claude, node: process.execPath, dryRun: false, when: '20261130-000000', say: l => said.push(l) });
  assert.deepEqual(notes, [], said.join('\n'));
  const settings = readFileSync(join(claude, 'settings.json'), 'utf8');
  assert.equal(JSON.parse(settings).statusLine.command, statusLineCmd(process.execPath, claude));
  assert.equal(readFileSync(join(claude, 'teamclaude-statusline-installed-sha'), 'utf8').trim(), v1);

  writeFileSync(join(repo, 'src/hud/render.js'), `${readFileSync(join(repo, 'src/hud/render.js'), 'utf8')}// v2\n`);
  git(repo, 'commit', '-q', '-am', 'v2');
  const v2 = git(repo, 'rev-parse', 'HEAD');
  git(repo, 'update-ref', 'refs/remotes/origin/main', v2);
  const before = process.env.CLAUDE_DIR;
  process.env.CLAUDE_DIR = claude;
  try {
    const r = syncStatusline({ gitDir: repo, commit: v2, dryRun: false, say: l => said.push(l) });
    assert.equal(r.result, 'updated', said.join('\n'));
    assert.deepEqual(r.files, ['teamclaude-render.mjs']);
    assert.equal(readFileSync(join(claude, 'teamclaude-render.mjs'), 'utf8'), readFileSync(join(repo, 'src/hud/render.js'), 'utf8'));
    assert.equal(readFileSync(join(claude, 'settings.json'), 'utf8'), settings, 'the Windows command is ours: left as it is');
    assert.equal(readFileSync(join(claude, 'teamclaude-statusline-installed-sha'), 'utf8').trim(), v2);
    assert.equal(syncStatusline({ gitDir: repo, commit: v2, dryRun: false, say: () => {} }).result, 'up_to_date');

    // Git for Windows' default (core.autocrlf=true) checks the clone out with CRLF: the installer copies the commit's
    // bytes, which update compares against, so nothing reads as a hand edit (audit atp9v60 #1).
    const crlf = join(t.dir, 'sl-crlf');
    git(t.dir, 'clone', '-q', '-c', 'core.autocrlf=true', repo, crlf);
    assert.match(readFileSync(join(crlf, 'statusline/statusline-wrapper.mjs'), 'utf8'), /\r\n/, 'the checkout is CRLF');
    const crlfDir = join(t.dir, 'home2', '.claude');
    process.env.CLAUDE_DIR = crlfDir;
    assert.deepEqual(installClaudeStatusLine({ root: crlf, dir: crlfDir, node: process.execPath, when: '20261130-000001', say: () => {} }), []);
    assert.equal(readFileSync(join(crlfDir, 'teamclaude-render.mjs'), 'utf8'), readFileSync(join(repo, 'src/hud/render.js'), 'utf8'));
    const head = git(crlf, 'rev-parse', 'HEAD');
    const synced = syncStatusline({ gitDir: crlf, commit: head, dryRun: false, say: l => said.push(l) });
    assert.equal(synced.result, 'up_to_date', said.join('\n'));
    assert.equal(synced.local, undefined, 'no copy reads as a hand edit');
    // Installing again over what update wrote changes nothing (no .bak-install-*).
    installClaudeStatusLine({ root: crlf, dir: crlfDir, node: process.execPath, when: '20261130-000002', say: () => {} });
    assert.ok(!readdirSync(crlfDir).some(n => n.includes('.bak-install-')));
  } finally {
    if (before === undefined) delete process.env.CLAUDE_DIR; else process.env.CLAUDE_DIR = before;
  }
});
