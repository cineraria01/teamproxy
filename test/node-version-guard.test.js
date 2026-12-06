import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { MIN_NODE_MAJOR, nodeVersionError, parseNodeMajor } from '../src/config.js';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const INDEX = join(ROOT, 'src', 'index.js');
const TEAMCLAUDE = join(ROOT, 'src', 'teamclaude.js');
const INSTALL_WIN = join(ROOT, 'scripts', 'install-win.mjs');
const INSTALL_PY = join(ROOT, 'scripts', 'install.py');
const FAKE_SCHTASKS = join(ROOT, 'test', 'helpers', 'fake-schtasks.mjs');

function cleanEnv(extra = {}) {
  const base = Object.fromEntries(
    Object.entries(process.env).filter(([k]) => !k.startsWith('TEAMCLAUDE_') && !k.startsWith('TEAMPROXY_')
      && k !== 'CLAUDE_DIR' && k !== 'TMUX' && k !== 'TMUX_PANE'),
  );
  return {
    ...base,
    NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT || 'child-v8',
    ...extra,
  };
}

function makeTempConfig(dir, data) {
  const path = join(dir, 'config.json');
  writeFileSync(path, JSON.stringify(data, null, 2));
  return path;
}

function assertNode26ErrorLine(output, expectedVersion) {
  const lines = output.trim().split(/\r?\n/).filter(Boolean);
  const match = lines.find(l => l.includes('Node 26') && l.includes(expectedVersion));
  assert.ok(match, `expected a single-line Node 26 error mentioning ${expectedVersion}, got:\n${output}`);
  // Must include both English and Korean guidance on the same line (current, required, install + wrapper).
  assert.match(match, /Node 26\+ required/i);
  assert.match(match, /Node 26 이상이 필요합니다/);
  assert.match(match, /wrapper/i);
  assert.match(match, /래퍼/);
}

test('server subcommand (supervisor) refuses Node < 26 before loading or creating config', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-sup-'));
  try {
    const missingConfig = join(dir, 'missing.json');
    for (const ver of ['24.19.0', 'v24.19.0', '22.14.0', '20.19.0', '25.9.0']) {
      const r = spawnSync(process.execPath, [INDEX, 'server'], {
        cwd: ROOT,
        encoding: 'utf8',
        timeout: 5_000,
        env: cleanEnv({ TEAMCLAUDE_CONFIG: missingConfig, TEAMPROXY_NODE_VERSION: ver }),
      });
      assert.notEqual(r.status, 0, `expected non-zero exit for ${ver}, got status=${r.status}\n${r.stderr}`);
      const shown = ver.startsWith('v') ? ver : `v${ver}`;
      assertNode26ErrorLine(r.stderr, shown);
      assert.equal(existsSync(missingConfig), false, 'refused start must not create a config file');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('server refuses default command, pool prefixes, and supervised worker on Node < 26', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-modes-'));
  try {
    const cases = [
      { label: 'default no-arg server', entry: INDEX, args: [], extra: {} },
      { label: 'teamclaude server', entry: TEAMCLAUDE, args: ['server'], extra: {} },
      { label: 'codex server', entry: INDEX, args: ['codex', 'server'], extra: {} },
      { label: 'agy server', entry: INDEX, args: ['agy', 'server'], extra: {} },
      { label: 'grok server', entry: INDEX, args: ['grok', 'server'], extra: {} },
      { label: 'cursor server', entry: INDEX, args: ['cursor', 'server'], extra: {} },
      {
        label: 'supervised worker',
        entry: INDEX,
        args: ['server'],
        extra: { TEAMCLAUDE_SUPERVISED_WORKER: '1' },
      },
    ];
    for (const c of cases) {
      const cfg = makeTempConfig(dir, {
        ...(c.args[0] && ['agy', 'grok', 'cursor', 'codex'].includes(c.args[0]) ? { provider: c.args[0] } : {}),
        proxy: { port: 0, host: '127.0.0.1', apiKey: '' },
        accounts: [],
      });
      const r = spawnSync(process.execPath, [c.entry, ...c.args], {
        cwd: ROOT,
        encoding: 'utf8',
        timeout: 5_000,
        env: cleanEnv({ TEAMCLAUDE_CONFIG: cfg, TEAMPROXY_NODE_VERSION: '24.19.0', ...c.extra }),
      });
      assert.notEqual(r.status, 0, `${c.label}: expected non-zero exit`);
      assertNode26ErrorLine(r.stderr, 'v24.19.0');
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('server allows Node 26+ (reaches normal startup checks without Node version error)', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-ok-'));
  try {
    // Empty apiKey triggers assertSafeProxyConfig right after the Node 26 guard, exiting fast without binding a port.
    const cfg = makeTempConfig(dir, { proxy: { port: 0, host: '127.0.0.1', apiKey: '' }, accounts: [] });
    for (const ver of ['26.0.0', '26.13.0', '27.0.0']) {
      const r = spawnSync(process.execPath, [INDEX, 'server'], {
        cwd: ROOT,
        encoding: 'utf8',
        timeout: 5_000,
        env: cleanEnv({ TEAMCLAUDE_CONFIG: cfg, TEAMPROXY_NODE_VERSION: ver }),
      });
      assert.notEqual(r.status, 0);
      assert.match(r.stderr, /proxy\.apiKey/, `expected normal config check for ${ver}, got:\n${r.stderr}`);
      assert.doesNotMatch(r.stderr, /Node 26/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('TEAMPROXY_NODE_VERSION override is ignored outside NODE_TEST_CONTEXT', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-prod-'));
  try {
    const cfg = makeTempConfig(dir, { proxy: { port: 0, host: '127.0.0.1', apiKey: '' }, accounts: [] });
    const env = cleanEnv({ TEAMCLAUDE_CONFIG: cfg, TEAMPROXY_NODE_VERSION: '24.19.0' });
    delete env.NODE_TEST_CONTEXT;
    const r = spawnSync(process.execPath, [INDEX, 'server'], {
      cwd: ROOT,
      encoding: 'utf8',
      timeout: 5_000,
      env,
    });
    assert.notEqual(r.status, 0);
    assert.match(r.stderr, /proxy\.apiKey/, `override must not apply without NODE_TEST_CONTEXT, got:\n${r.stderr}`);
    assert.doesNotMatch(r.stderr, /Node 26/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('client commands (status, accounts, help, --version) are not blocked on Node < 26', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-client-'));
  try {
    const cfg = makeTempConfig(dir, {
      proxy: { port: 1, host: '127.0.0.1', apiKey: 'test-key' },
      accounts: [{ name: 'acct-1', type: 'api_key', apiKey: 'sk-ant-test' }],
    });
    const env = cleanEnv({ TEAMCLAUDE_CONFIG: cfg, TEAMPROXY_NODE_VERSION: '20.19.0' });
    const statusRun = spawnSync(process.execPath, [INDEX, 'status'], { cwd: ROOT, encoding: 'utf8', timeout: 5_000, env });
    assert.match(statusRun.stdout, /not running/i, `expected normal status output, got:\n${statusRun.stdout}\n${statusRun.stderr}`);
    assert.doesNotMatch(statusRun.stderr, /Node 26/);

    for (const args of [['status', '--json'], ['accounts'], ['accounts', '--json'], ['help'], ['--version']]) {
      const r = spawnSync(process.execPath, [INDEX, ...args], { cwd: ROOT, encoding: 'utf8', timeout: 5_000, env });
      assert.equal(r.status, 0, `${args.join(' ')} failed on old node: ${r.stderr}`);
      assert.doesNotMatch(r.stderr, /Node 26/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('package.json engines.node requires >=26', () => {
  const pkg = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8'));
  assert.equal(pkg.engines?.node, '>=26');
});

test('parseNodeMajor and nodeVersionError handle boundaries and invalid strings fail-closed', () => {
  assert.equal(MIN_NODE_MAJOR, 26);
  assert.equal(parseNodeMajor('26.13.0'), 26);
  assert.equal(parseNodeMajor('v26.0.0-nightly.1'), 26);
  assert.equal(parseNodeMajor('27.0.0'), 27);
  assert.equal(parseNodeMajor('24.19.0'), 24);
  assert.equal(parseNodeMajor('26abc'), null);
  assert.equal(parseNodeMajor(''), null);
  assert.equal(parseNodeMajor(null), null);

  assert.equal(nodeVersionError('26.0.0'), null);
  assert.equal(nodeVersionError('v26.13.0'), null);
  assert.equal(nodeVersionError('27.1.0'), null);

  const err24 = nodeVersionError('24.19.0');
  assert.ok(err24 && !err24.includes('\n'));
  assertNode26ErrorLine(err24, 'v24.19.0');

  const errEmpty = nodeVersionError('');
  assert.ok(errEmpty && !errEmpty.includes('\n'));
  assertNode26ErrorLine(errEmpty, 'unknown');
});

test('unsupervised restart refuses Node < 26 without trying to start a new server', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-restart-'));
  try {
    const cfg = makeTempConfig(dir, { proxy: { port: 1, host: '127.0.0.1', apiKey: 'test-key' }, accounts: [] });
    const r = spawnSync(process.execPath, [INDEX, 'restart'], {
      cwd: ROOT,
      encoding: 'utf8',
      timeout: 5_000,
      env: cleanEnv({ TEAMCLAUDE_CONFIG: cfg, TEAMPROXY_NODE_VERSION: '24.19.0' }),
    });
    assert.notEqual(r.status, 0);
    assertNode26ErrorLine(r.stderr, 'v24.19.0');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('scripts/install-win.mjs refuses Node < 26 without writing wrappers, configs, or tasks', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-win-'));
  try {
    const home = join(dir, 'home');
    const local = join(home, 'AppData', 'Local');
    const fake = join(dir, 'schtasks');
    mkdirSync(join(fake, 'tasks'), { recursive: true });
    mkdirSync(home, { recursive: true });
    for (const args of [['--pools', 'claude', '--no-start'], ['--pools', 'claude', '--dry-run']]) {
      const r = spawnSync(process.execPath, [INSTALL_WIN, ...args], {
        cwd: ROOT,
        encoding: 'utf8',
        timeout: 15_000,
        env: cleanEnv({
          USERPROFILE: home,
          HOME: home,
          LOCALAPPDATA: local,
          USERDOMAIN: 'PC',
          USERNAME: 'me',
          Path: `${join(home, '.local', 'bin')};C:\\Windows`,
          TEAMPROXY_APP_PLATFORM: 'win32',
          TEAMPROXY_WIN_SCHTASKS: FAKE_SCHTASKS,
          FAKE_SCHTASKS_DIR: fake,
          TEAMPROXY_WIN_WHOAMI: '',
          TEAMPROXY_NODE_VERSION: '24.19.0',
        }),
      });
      assert.notEqual(r.status, 0, `expected install-win.mjs (${args.join(' ')}) to fail on Node 24.19.0\n${r.stdout}\n${r.stderr}`);
      assertNode26ErrorLine(r.stderr, 'v24.19.0');
    }
    assert.equal(existsSync(join(home, '.local', 'bin', 'teamclaude.cmd')), false, 'must not write wrapper');
    assert.equal(existsSync(join(home, '.config', 'teamclaude.json')), false, 'must not write config');
    assert.equal(existsSync(join(fake, 'calls.log')), false, 'must not call schtasks');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('scripts/install.py refuses Node < 26 and unparseable node -v, and accepts Node 26+', { skip: process.platform === 'win32' }, () => {
  const py = spawnSync('which', ['python3'], { encoding: 'utf8' }).stdout.trim();
  assert.ok(py, 'python3 must be available');
  const dir = mkdtempSync(join(tmpdir(), 'tp-node26-py-'));
  try {
    const home = join(dir, 'home');
    const prefix = join(home, '.local');
    const fakebin = join(dir, 'bin');
    const npmMarker = join(dir, 'npm-ran');
    mkdirSync(home, { recursive: true });
    mkdirSync(fakebin, { recursive: true });
    if (existsSync('/usr/bin/env')) symlinkSync('/usr/bin/env', join(fakebin, 'env'));

    const npmPath = join(fakebin, 'npm');
    writeFileSync(npmPath, `#!${py}\nimport pathlib, sys\npathlib.Path(${JSON.stringify(npmMarker)}).write_text('ran')\nentry = pathlib.Path(sys.argv[4]) / 'lib/node_modules/teamcodex/src/index.js'\nentry.parent.mkdir(parents=True, exist_ok=True)\nentry.write_text('stub')\n`);
    chmodSync(npmPath, 0o755);

    const gitPath = join(fakebin, 'git');
    writeFileSync(gitPath, '#!/bin/sh\nexit 0\n');
    chmodSync(gitPath, 0o755);

    const nodePath = join(fakebin, 'node');
    const runWithNodeScript = body => {
      writeFileSync(nodePath, body);
      chmodSync(nodePath, 0o755);
      return spawnSync(py, [INSTALL_PY], {
        cwd: ROOT,
        encoding: 'utf8',
        timeout: 15_000,
        env: cleanEnv({ HOME: home, PATH: fakebin, TEAMCODEX_HUD_PREFIX: prefix }),
      });
    };

    const r24 = runWithNodeScript('#!/bin/sh\nif [ "$1" = "-v" ] || [ "$1" = "--version" ]; then echo "v24.19.0"; exit 0; fi\nexit 0\n');
    assert.notEqual(r24.status, 0, `expected install.py to fail on Node 24.19.0\n${r24.stdout}\n${r24.stderr}`);
    assertNode26ErrorLine(r24.stderr, 'v24.19.0');
    assert.equal(existsSync(npmMarker), false, 'must not run npm install when node < 26');
    assert.equal(existsSync(join(prefix, 'bin', 'teamcodex')), false, 'must not write wrapper when node < 26');

    const rBroken = runWithNodeScript('#!/bin/sh\nexit 1\n');
    assert.notEqual(rBroken.status, 0, 'expected install.py to fail when node -v exits non-zero');
    assertNode26ErrorLine(rBroken.stderr, 'unknown');
    assert.equal(existsSync(npmMarker), false, 'must not run npm install when node -v fails');

    const r26 = runWithNodeScript('#!/bin/sh\nif [ "$1" = "-v" ] || [ "$1" = "--version" ]; then echo "v26.0.0"; exit 0; fi\nexit 0\n');
    assert.equal(r26.status, 0, `expected install.py to succeed on Node 26.0.0\n${r26.stdout}\n${r26.stderr}`);
    assert.equal(existsSync(join(prefix, 'bin', 'teamcodex')), true, 'wrapper must be created on Node 26');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
