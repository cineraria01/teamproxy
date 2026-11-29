import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, writeFile, readFile, rm, readdir, stat } from 'node:fs/promises';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import {
  atomicConfigUpdate,
  createDefaultConfig,
  readQuotaCache,
  removeQuotaTempFilesSync,
  renameWithRetry,
  renameWithRetrySync,
  createTokenRefreshPersister,
  diskIsStaler,
  planOAuthImport,
  syncAccountsFromDisk,
  writeQuotaCache,
  writeQuotaCacheSync,
  writeServerState,
  readServerState,
  clearServerState,
  getServerStatePath,
  loadOrCreateConfig,
} from '../src/config.js';
import { applyTuiAccountMutation } from '../src/tui.js';
import { freezeDate } from './helpers/clock.js';
import { AccountManager } from '../src/account-manager.js';
import { importCredentials } from '../src/oauth.js';

// node --test runs each test file in its own process, so setting TEAMCLAUDE_CONFIG
// (and the module-level write chain) here doesn't leak into other test files.

test('default config bounds Claude connection recovery to fifteen minutes', () => {
  assert.equal(createDefaultConfig().continuityMaxWaitMs, 900000);
});

test('Claude defaults to fail-fast rate limits while Codex retains continuity', () => {
  const previous = process.env.TEAMCLAUDE_PROVIDER;
  try {
    process.env.TEAMCLAUDE_PROVIDER = 'anthropic';
    assert.equal(createDefaultConfig().continuityMode, false);
    process.env.TEAMCLAUDE_PROVIDER = 'codex';
    assert.equal(createDefaultConfig().continuityMode, true);
  } finally {
    if (previous === undefined) delete process.env.TEAMCLAUDE_PROVIDER;
    else process.env.TEAMCLAUDE_PROVIDER = previous;
  }
});

test('atomicConfigUpdate serializes concurrent writers (no lost update / no resurrection)', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  try {
    await writeFile(cfgPath, JSON.stringify({
      proxy: { port: 1 },
      accounts: [
        { name: 'A', type: 'apikey', apiKey: 'a' },
        { name: 'B', type: 'apikey', apiKey: 'b' },
      ],
    }, null, 2) + '\n', { mode: 0o600 });

    // Two concurrent read-modify-write cycles: one DELETES A (like a TUI delete),
    // the other UPDATES B's token (like a background token refresh). Each reads the
    // whole file and writes it all back — without serialization the later write
    // clobbers the earlier (either resurrecting A or losing B's update).
    await Promise.all([
      atomicConfigUpdate(c => { c.accounts = c.accounts.filter(a => a.name !== 'A'); }),
      atomicConfigUpdate(c => { const b = c.accounts.find(a => a.name === 'B'); if (b) b.apiKey = 'b-new'; }),
    ]);

    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(a => a.name), ['B'], 'A stays deleted (not resurrected)');
    assert.equal(final.accounts[0].apiKey, 'b-new', "B's concurrent update is not lost");
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

test('TUI account patch preserves an account added by an external writer', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-tui-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  const snapshot = {
    accounts: [{ name: 'A', type: 'apikey', apiKey: 'a' }],
  };
  const accountManager = {
    accounts: [{ name: 'A', type: 'apikey', credential: 'a' }],
  };
  try {
    await writeFile(cfgPath, JSON.stringify({
      proxy: { port: 1 },
      accounts: snapshot.accounts,
    }, null, 2) + '\n', { mode: 0o600 });

    await atomicConfigUpdate(config => {
      config.accounts.push({ name: 'B', type: 'apikey', apiKey: 'b' });
    });
    await atomicConfigUpdate(diskConfig => {
      applyTuiAccountMutation(diskConfig, snapshot, accountManager, {
        type: 'patch',
        account: snapshot.accounts[0],
        fields: { enabled: false },
      });
    });

    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(account => account.name), ['A', 'B']);
    assert.equal(final.accounts[0].enabled, false);
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

test('TUI account mutations do not resurrect removals or delete UUID replacements', () => {
  const staleSnapshot = {
    accounts: [
      { name: 'A', type: 'oauth', accountUuid: 'old-a', accessToken: 'old-a-token' },
      { name: 'B', type: 'apikey', apiKey: 'b' },
    ],
  };
  const accountManager = {
    accounts: [
      { name: 'A', type: 'oauth', accountUuid: 'old-a', credential: 'old-a-token' },
      { name: 'B', type: 'apikey', credential: 'b' },
    ],
  };
  const afterExternalRemoval = {
    accounts: [{ name: 'B', type: 'apikey', apiKey: 'b' }],
  };
  applyTuiAccountMutation(afterExternalRemoval, staleSnapshot, accountManager, {
    type: 'batchPatch',
    patches: staleSnapshot.accounts.map(account => ({
      account,
      fields: { priority: 0 },
    })),
  });
  assert.deepEqual(afterExternalRemoval.accounts.map(account => account.name), ['B']);
  assert.equal(afterExternalRemoval.accounts[0].priority, 0);

  const afterExternalReplacement = {
    accounts: [{ name: 'A', type: 'oauth', accountUuid: 'new-a', accessToken: 'new-a-token' }],
  };
  applyTuiAccountMutation(afterExternalReplacement, staleSnapshot, accountManager, {
    type: 'remove',
    account: staleSnapshot.accounts[0],
  });
  assert.deepEqual(afterExternalReplacement.accounts, [
    { name: 'A', type: 'oauth', accountUuid: 'new-a', accessToken: 'new-a-token' },
  ]);

  const afterExternalAddition = {
    accounts: [
      staleSnapshot.accounts[0],
      { name: 'C', type: 'apikey', apiKey: 'c' },
    ],
  };
  const reimportSnapshot = {
    accounts: [{ name: 'A', type: 'oauth', accountUuid: 'new-a', accessToken: 'new-a-token' }],
  };
  applyTuiAccountMutation(afterExternalAddition, reimportSnapshot, {
    accounts: [{ name: 'A', type: 'oauth', accountUuid: 'new-a', credential: 'new-a-token' }],
  }, {
    type: 'upsert',
    account: reimportSnapshot.accounts[0],
    previous: staleSnapshot.accounts[0],
  });
  assert.deepEqual(afterExternalAddition.accounts.map(account => account.name), ['A', 'C']);
  assert.equal(afterExternalAddition.accounts[0].accountUuid, 'new-a');
  assert.equal(afterExternalAddition.accounts[0].accessToken, 'new-a-token');
});

test('stale TUI upsert does not revive an externally replaced or removed UUID', () => {
  const oldAccount = {
    name: 'A',
    type: 'oauth',
    accountUuid: 'old-a',
    accessToken: 'old-a-token',
  };
  const snapshot = { accounts: [oldAccount] };
  const accountManager = {
    accounts: [{ ...oldAccount, credential: 'old-a-token' }],
  };
  const mutation = {
    type: 'upsert',
    account: oldAccount,
    previous: oldAccount,
  };

  const externallyReplaced = {
    accounts: [{
      name: 'A',
      type: 'oauth',
      accountUuid: 'new-a',
      accessToken: 'new-a-token',
    }],
  };
  applyTuiAccountMutation(externallyReplaced, snapshot, accountManager, mutation);
  assert.deepEqual(externallyReplaced.accounts, [{
    name: 'A',
    type: 'oauth',
    accountUuid: 'new-a',
    accessToken: 'new-a-token',
  }]);

  const externallyRemoved = { accounts: [] };
  applyTuiAccountMutation(externallyRemoved, snapshot, accountManager, mutation);
  assert.deepEqual(externallyRemoved.accounts, []);
});

test('config.js offers no write that skips re-reading the disk', async () => {
  const configModule = await import('../src/config.js');
  assert.equal('saveConfig' in configModule, false, 'every config write goes through atomicConfigUpdate');
});

test('config/quota writes are atomic: valid content, 0600, no temp leftovers', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  try {
    // Pre-existing file simulates the overwrite path (the dangerous one:
    // an in-place write would truncate it before writing).
    await writeFile(cfgPath, JSON.stringify({ accounts: [{ name: 'old' }] }) + '\n', { mode: 0o600 });

    await atomicConfigUpdate(config => {
      config.proxy = { port: 1 };
      config.accounts = [{ name: 'A', type: 'apikey', apiKey: 'a' }];
    });
    const cfg = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.equal(cfg.accounts[0].name, 'A');
    // Windows has no POSIX mode bits (the profile ACL keeps it private there).
    if (process.platform !== 'win32') assert.equal((await stat(cfgPath)).mode & 0o777, 0o600, 'config stays private');

    writeQuotaCacheSync({ savedAt: 1, accounts: [] });
    assert.deepEqual(await readQuotaCache(), { savedAt: 1, accounts: [] });

    const leftovers = (await readdir(dir)).filter(f => f.includes('.tmp-'));
    assert.deepEqual(leftovers, [], 'no temp files left behind');
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

test('atomic config and quota renames fsync their parent directory', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-durability-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const moduleUrl = new URL('../src/config.js', import.meta.url).href;
  try {
    await writeFile(cfgPath, JSON.stringify({ accounts: [] }) + '\n', { mode: 0o600 });
    const source = `
      import fs from 'node:fs';
      import { syncBuiltinESMExports } from 'node:module';
      const directory = ${JSON.stringify(dir)};
      let asyncDirectorySyncs = 0;
      let syncDirectorySyncs = 0;
      const directoryFds = new Set();
      const originalOpen = fs.promises.open.bind(fs.promises);
      fs.promises.open = async (path, ...args) => {
        const handle = await originalOpen(path, ...args);
        if (path === directory) {
          const originalSync = handle.sync.bind(handle);
          handle.sync = async () => {
            asyncDirectorySyncs += 1;
            return originalSync();
          };
        }
        return handle;
      };
      const originalOpenSync = fs.openSync.bind(fs);
      const originalFsyncSync = fs.fsyncSync.bind(fs);
      fs.openSync = (path, ...args) => {
        const fd = originalOpenSync(path, ...args);
        if (path === directory) directoryFds.add(fd);
        return fd;
      };
      fs.fsyncSync = fd => {
        if (directoryFds.has(fd)) syncDirectorySyncs += 1;
        return originalFsyncSync(fd);
      };
      syncBuiltinESMExports();
      const { atomicConfigUpdate, writeQuotaCacheSync } = await import(${JSON.stringify(moduleUrl)});
      await atomicConfigUpdate(config => { config.accounts = [{ name: 'A', type: 'apikey', apiKey: 'masked' }]; });
      writeQuotaCacheSync({ savedAt: 1, accounts: [] });
      process.stdout.write(JSON.stringify({ asyncDirectorySyncs, syncDirectorySyncs }));
    `;
    const result = await new Promise((resolve, reject) => {
      const child = spawn(process.execPath, ['--input-type=module', '--eval', source], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: cfgPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      const stdout = [];
      const stderr = [];
      child.stdout.on('data', chunk => stdout.push(chunk));
      child.stderr.on('data', chunk => stderr.push(chunk));
      child.once('error', reject);
      child.once('exit', code => {
        if (code === 0) {
          resolve(JSON.parse(Buffer.concat(stdout).toString()));
        } else {
          reject(new Error(`durability probe exited ${code}: ${Buffer.concat(stderr).toString()}`));
        }
      });
    });
    if (process.platform !== 'win32') { // Windows cannot fsync a directory, so config.js skips it there
      assert.ok(result.asyncDirectorySyncs > 0, 'async rename must fsync its directory');
      assert.ok(result.syncDirectorySyncs > 0, 'sync rename must fsync its directory');
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('atomicConfigUpdate serializes independent processes without losing accounts', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-process-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const moduleUrl = new URL('../src/config.js', import.meta.url).href;
  try {
    await writeFile(cfgPath, JSON.stringify({ proxy: { port: 1 }, accounts: [] }) + '\n', { mode: 0o600 });
    const runWriter = (name, holdMs) => new Promise((resolve, reject) => {
      const source = `
        import { atomicConfigUpdate } from ${JSON.stringify(moduleUrl)};
        await atomicConfigUpdate(async config => {
          await new Promise(resolve => setTimeout(resolve, ${holdMs}));
          config.accounts.push({ name: ${JSON.stringify(name)}, type: 'apikey', apiKey: 'test' });
        });
      `;
      const child = spawn(process.execPath, ['--input-type=module', '--eval', source], {
        env: { ...process.env, TEAMCLAUDE_CONFIG: cfgPath },
        stdio: ['ignore', 'ignore', 'pipe'],
      });
      let stderr = '';
      child.stderr.on('data', chunk => { stderr += chunk; });
      child.once('error', reject);
      child.once('exit', code => {
        if (code === 0) resolve();
        else reject(new Error(`writer ${name} exited ${code}: ${stderr}`));
      });
    });

    await Promise.all([runWriter('A', 120), runWriter('B', 0)]);

    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(a => a.name).sort(), ['A', 'B']);
    assert.equal((await readdir(dir)).some(name => name.includes('.lock')), false,
      'lock and candidate files are cleaned up');
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('stale-lock recovery never removes a concurrently acquired live lock', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-stale-race-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const lockPath = `${cfgPath}.lock`;
  const moduleUrl = new URL('../src/config.js', import.meta.url).href;
  const children = [];
  const pendingMessages = [];
  const waitForMessage = (child, type) => {
    const pending = new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        cleanup();
        reject(new Error(`timed out waiting for ${type}`));
      }, 3_000);
      const onMessage = message => {
        if (message?.type !== type) return;
        cleanup();
        resolve(message);
      };
      const onExit = code => {
        cleanup();
        reject(new Error(`writer exited ${code} before ${type}: ${child.stderrText || ''}`));
      };
      const cleanup = () => {
        clearTimeout(timer);
        child.removeListener('message', onMessage);
        child.removeListener('exit', onExit);
      };
      child.on('message', onMessage);
      child.once('exit', onExit);
    });
    pendingMessages.push(pending);
    return pending;
  };
  const spawnWriter = (name, pauseBeforeStaleRemove) => {
    const source = `
      import fs from 'node:fs';
      import { syncBuiltinESMExports } from 'node:module';
      const lockPath = ${JSON.stringify(lockPath)};
      if (${pauseBeforeStaleRemove}) {
        const originalRm = fs.promises.rm.bind(fs.promises);
        let paused = false;
        fs.promises.rm = async (target, options) => {
          if (!paused && target === lockPath) {
            paused = true;
            process.send({ type: 'before-stale-remove' });
            await new Promise(resolve => process.once('message', resolve));
          }
          return originalRm(target, options);
        };
        syncBuiltinESMExports();
      }
      const { atomicConfigUpdate } = await import(${JSON.stringify(moduleUrl)});
      await atomicConfigUpdate(async config => {
        process.send({ type: 'entered' });
        await new Promise(resolve => process.once('message', resolve));
        config.accounts.push({ name: ${JSON.stringify(name)}, type: 'apikey', apiKey: 'test' });
      });
      process.send({ type: 'done' });
    `;
    const child = spawn(process.execPath, ['--input-type=module', '--eval', source], {
      env: { ...process.env, TEAMCLAUDE_CONFIG: cfgPath },
      stdio: ['ignore', 'ignore', 'pipe', 'ipc'],
    });
    child.stderrText = '';
    child.stderr.on('data', chunk => { child.stderrText += chunk; });
    children.push(child);
    return child;
  };

  try {
    await writeFile(cfgPath, JSON.stringify({ proxy: { port: 1 }, accounts: [] }) + '\n',
      { mode: 0o600 });
    await writeFile(lockPath, JSON.stringify({ pid: 2_147_483_647, nonce: 'dead' }),
      { mode: 0o600 });

    const writerA = spawnWriter('A', true);
    const aBeforeRemove = waitForMessage(writerA, 'before-stale-remove');
    const aEntered = waitForMessage(writerA, 'entered');
    const aDone = waitForMessage(writerA, 'done');
    await aBeforeRemove;

    const writerB = spawnWriter('B', false);
    const bEntered = waitForMessage(writerB, 'entered');
    const bDone = waitForMessage(writerB, 'done');
    const bWasBlocked = await Promise.race([
      bEntered.then(() => false),
      new Promise(resolve => setTimeout(() => resolve(true), 150)),
    ]);
    assert.equal(bWasBlocked, true,
      'a competing recovery must wait before it can replace the stale lock');

    writerA.send('remove-stale-lock');
    await aEntered;
    writerA.send('write');
    await aDone;

    await bEntered;
    writerB.send('write');
    await bDone;

    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(account => account.name).sort(), ['A', 'B']);
  } finally {
    for (const child of children) {
      if (child.exitCode == null) child.kill('SIGKILL');
    }
    await Promise.allSettled(pendingMessages);
    await rm(dir, { recursive: true, force: true });
  }
});

test('atomicConfigUpdate recovers a lock whose owner process is dead', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-stale-lock-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  try {
    await writeFile(cfgPath, JSON.stringify({ proxy: { port: 1 }, accounts: [] }) + '\n', { mode: 0o600 });
    await writeFile(`${cfgPath}.lock`, JSON.stringify({ pid: 2_147_483_647, nonce: 'dead' }), { mode: 0o600 });

    await atomicConfigUpdate(config => {
      config.accounts.push({ name: 'recovered', type: 'apikey', apiKey: 'test' });
    });

    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(account => account.name), ['recovered']);
    assert.equal((await readdir(dir)).some(name => name.includes('.lock')), false);
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

// Another writer's cleanup removes `<config>.lock-queue` (rmdir) when it leaves the queue. A recursive mkdir that
// finds the directory and then loses it before its own stat throws ENOENT (measured on Node 26: two makers against
// two removers, 2540 ENOENT in 4 s). Under parallel test load the slow second writer of the stale-lock test arrived
// exactly then and exited 1. Here the race is made deterministic: the first mkdir of the queue sees the other
// writer's directory vanish and throws what Node throws.
test('atomicConfigUpdate retries when another writer removes the lock queue during its mkdir', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-queue-race-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const queuePath = `${cfgPath}.lock-queue`;
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  const realMkdir = fs.promises.mkdir;
  let raced = 0;
  fs.promises.mkdir = async (target, options) => {
    if (target === queuePath && raced === 0) {
      raced++;
      await realMkdir(target, options);
      await fs.promises.rmdir(target); // the other writer's cleanup
      throw Object.assign(new Error(`ENOENT: no such file or directory, mkdir '${target}'`), { code: 'ENOENT' });
    }
    return realMkdir(target, options);
  };
  syncBuiltinESMExports();
  try {
    await writeFile(cfgPath, JSON.stringify({ proxy: { port: 1 }, accounts: [] }) + '\n', { mode: 0o600 });
    await atomicConfigUpdate(config => {
      config.accounts.push({ name: 'after-race', type: 'apikey', apiKey: 'test' });
    });
    assert.equal(raced, 1, 'the queue mkdir raced once');
    const final = JSON.parse(await readFile(cfgPath, 'utf8'));
    assert.deepEqual(final.accounts.map(account => account.name), ['after-race']);
    assert.equal((await readdir(dir)).some(name => name.includes('.lock')), false);
  } finally {
    fs.promises.mkdir = realMkdir;
    syncBuiltinESMExports();
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

test('the lock queue mkdir retry stops at the lock deadline instead of looping on ENOENT forever', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cfg-queue-deadline-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const queuePath = `${cfgPath}.lock-queue`;
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  const clock = freezeDate(t);
  const realMkdir = fs.promises.mkdir;
  let calls = 0;
  fs.promises.mkdir = async (target, options) => {
    if (target !== queuePath) return realMkdir(target, options);
    // Pathological: another writer removes the queue every time. Each try is one lock period (120 s) later; past
    // 50 tries the stub stops with another code so a loop that never looks at the deadline fails instead of hanging.
    if (++calls > 50) throw Object.assign(new Error('the retry loop never checked its deadline'), { code: 'EIO' });
    clock.tick(120_000);
    throw Object.assign(new Error(`ENOENT: no such file or directory, mkdir '${target}'`), { code: 'ENOENT' });
  };
  syncBuiltinESMExports();
  try {
    await writeFile(cfgPath, JSON.stringify({ proxy: { port: 1 }, accounts: [] }) + '\n', { mode: 0o600 });
    await assert.rejects(atomicConfigUpdate(() => {}), /Timed out waiting for config lock recovery queue/);
    assert.equal(calls, 1, 'one try, then the deadline it already had');
  } finally {
    fs.promises.mkdir = realMkdir;
    syncBuiltinESMExports();
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

test('rename retries a briefly locked target (EPERM/EBUSY/EACCES, as antivirus causes on Windows) and nothing else; only on Windows', async () => {
  const flaky = codes => {
    const calls = [];
    return { calls, fn: (from, to) => { calls.push([from, to]); const code = codes.shift(); if (code) throw Object.assign(new Error(code), { code }); } };
  };
  const a = flaky(['EPERM', 'EBUSY', 'EACCES']);
  await renameWithRetry('a', 'b', a.fn, true);
  assert.equal(a.calls.length, 4);
  const s = flaky(['EBUSY']);
  renameWithRetrySync('a', 'b', s.fn, true);
  assert.equal(s.calls.length, 2);
  const other = flaky(['ENOENT']);
  await assert.rejects(renameWithRetry('a', 'b', other.fn, true), { code: 'ENOENT' });
  assert.equal(other.calls.length, 1);
  const stuck = flaky(Array(8).fill('EPERM'));
  assert.throws(() => renameWithRetrySync('a', 'b', stuck.fn, true), { code: 'EPERM' });
  assert.equal(stuck.calls.length, 8);
  // Off Windows (the default there) EPERM is a real permission error: no retry.
  const posix = flaky(['EPERM']);
  await assert.rejects(renameWithRetry('a', 'b', posix.fn, false), { code: 'EPERM' });
  assert.equal(posix.calls.length, 1);
});

test('quota snapshots land in order: a sync write wins over an async one in flight; exit removes our temp files', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-quota-order-'));
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = join(dir, 'teamclaude.json');
  try {
    // async writes run one at a time, in call order
    await Promise.all([writeQuotaCache({ n: 1 }), writeQuotaCache({ n: 2 })]);
    assert.deepEqual(await readQuotaCache(), { n: 2 });
    // the minute timer's write is in flight when the reset-credit ledger writes synchronously
    const periodic = writeQuotaCache({ n: 3 });
    const followUp = writeQuotaCacheSync({ n: 4 });
    await Promise.all([periodic, followUp]);
    assert.deepEqual(await readQuotaCache(), { n: 4 }, 'the older async snapshot must not land over the newer one');

    const ours = `teamclaude.quota.json.tmp-${process.pid}-dead`;
    const other = `teamclaude.quota.json.tmp-${process.pid + 1}-live`;
    for (const name of [ours, other]) await writeFile(join(dir, name), '{}');
    removeQuotaTempFilesSync();
    const names = await readdir(dir);
    assert.equal(names.includes(ours), false);
    assert.equal(names.includes(other), true, 'another process\'s write is left alone');
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
});

// ── credential sync (config.js account helpers) ─────────────

async function withConfigFile(content, fn) {
  const dir = await mkdtemp(join(tmpdir(), 'tc-cred-sync-'));
  const cfgPath = join(dir, 'teamclaude.json');
  const prev = process.env.TEAMCLAUDE_CONFIG;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  const write = value => writeFile(cfgPath,
    typeof value === 'string' ? value : JSON.stringify(value, null, 2) + '\n', { mode: 0o600 });
  try {
    await write(content);
    return await fn({ cfgPath, write, read: async () => JSON.parse(await readFile(cfgPath, 'utf8')) });
  } finally {
    if (prev === undefined) delete process.env.TEAMCLAUDE_CONFIG;
    else process.env.TEAMCLAUDE_CONFIG = prev;
    await rm(dir, { recursive: true, force: true });
  }
}

function tokenGenerations() {
  const now = Date.now();
  return [
    { accessToken: 'at0', refreshToken: 'rt0', expiresAt: now - 1000 },
    { accessToken: 'at1', refreshToken: 'rt1', expiresAt: now + 3600_000 },
    { accessToken: 'at2', refreshToken: 'rt2', expiresAt: now + 7200_000 },
  ];
}

function oauthDisk(tokens, extra = {}) {
  return { proxy: { port: 1 }, accounts: [{ name: 'lt-1', type: 'oauth', accountUuid: 'u1', ...tokens, ...extra }] };
}

// What ensureTokenFresh does on a successful refresh: swap the live tokens, then await the callback.
async function liveRefresh(am, persist, from, to) {
  const live = am.accounts[0];
  live.credential = to.accessToken;
  live.refreshToken = to.refreshToken;
  live.expiresAt = to.expiresAt;
  await persist(0, to, from);
}

test('a refreshed token whose save failed is not replaced by the older disk token on the next refresh', async () => {
  const [t0, t1, t2] = tokenGenerations();
  await withConfigFile(oauthDisk(t0), async ({ write, read }) => {
    const memConfig = oauthDisk(t0);
    const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
    const persist = createTokenRefreshPersister(am, memConfig, { retryMs: 3_600_000 });

    await write('{ broken');                    // the save of t1 fails (mid hand edit)
    await liveRefresh(am, persist, t0, t1);
    await write(oauthDisk(t0));                 // disk is readable again, one generation behind
    await liveRefresh(am, persist, t1, t2);

    assert.equal(am.accounts[0].credential, 'at2', 'the live token must stay the newest one');
    assert.equal(am.accounts[0].refreshToken, 'rt2');
    assert.equal((await read()).accounts[0].refreshToken, 'rt2', 'the newest token reaches disk');
    assert.equal(memConfig.accounts[0].refreshToken, 'rt2');
  });
});

test('a refreshed token whose save failed is saved again later', async () => {
  const [t0, t1] = tokenGenerations();
  await withConfigFile(oauthDisk(t0), async ({ write, read }) => {
    const memConfig = oauthDisk(t0);
    const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
    const persist = createTokenRefreshPersister(am, memConfig, { retryMs: 20 });

    await write('{ broken');
    await liveRefresh(am, persist, t0, t1);
    await write(oauthDisk(t0));
    let disk;
    for (let i = 0; i < 100; i++) {
      disk = await read();
      if (disk.accounts[0].refreshToken === 'rt1') break;
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    assert.equal(disk.accounts[0].refreshToken, 'rt1', 'a restart now would not lose t1');
    assert.equal(am.accounts[0].credential, 'at1');
  });
});

test('disk sync applies a newer credential whose expiresAt is in seconds', async () => {
  const [t0, t1] = tokenGenerations();
  const memConfig = oauthDisk(t0);
  const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
  am.accounts[0].expiresAt = t0.expiresAt; // live, in milliseconds
  const diskConfig = oauthDisk({ ...t1, expiresAt: Math.floor(t1.expiresAt / 1000) });

  await syncAccountsFromDisk(diskConfig, memConfig, am);

  assert.equal(am.accounts[0].credential, 'at1', 'a seconds value is not "older" than a milliseconds one');
});

test('disk sync still keeps a live credential newer than the disk one', async () => {
  const [, t1, t2] = tokenGenerations();
  const memConfig = oauthDisk(t2);
  const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
  const diskConfig = oauthDisk({ ...t1, expiresAt: Math.floor(t1.expiresAt / 1000) });

  await syncAccountsFromDisk(diskConfig, memConfig, am);

  assert.equal(am.accounts[0].credential, 'at2');
});

test('disk sync carries a rename of the same accountUuid into the live account and config copy', async () => {
  const [, t1] = tokenGenerations();
  const memConfig = oauthDisk(t1, { name: 'account-2' });
  const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);

  await syncAccountsFromDisk(oauthDisk(t1, { name: 'me@example.com' }), memConfig, am);

  assert.equal(am.accounts.length, 1);
  assert.equal(am.accounts[0].name, 'me@example.com');
  assert.equal(memConfig.accounts[0].name, 'me@example.com');
});

test('disk sync does not write a credential it just read from disk back to disk', async () => {
  const [t0, t1] = tokenGenerations();
  const memConfig = oauthDisk(t0);
  const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
  const saves = [];
  am.onTokenRefresh((...callArgs) => { saves.push(callArgs); });

  await syncAccountsFromDisk(oauthDisk(t1), memConfig, am);

  assert.equal(am.accounts[0].credential, 'at1');
  assert.equal(saves.length, 0);
  assert.equal(memConfig.accounts[0].refreshToken, 'rt1', 'the config copy follows the disk');
});

test('diskIsStaler compares expiries in milliseconds and needs both', () => {
  const now = Date.now();
  assert.equal(diskIsStaler({ expiresAt: now }, { expiresAt: now + 1 }), true);
  assert.equal(diskIsStaler({ expiresAt: Math.floor((now + 3600_000) / 1000) }, { expiresAt: now }), false);
  assert.equal(diskIsStaler({ expiresAt: Math.floor(now / 1000) }, { expiresAt: now + 3600_000 }), true);
  assert.equal(diskIsStaler({ expiresAt: now + 1 }, { expiresAt: now + 1 }), false);
  assert.equal(diskIsStaler({}, { expiresAt: now }), false);
  assert.equal(diskIsStaler({ expiresAt: now }, {}), false);
});

test('import without a profile updates the account already holding the same refresh chain', () => {
  const accounts = [
    { name: 'lt-1', type: 'oauth', accountUuid: 'u1', accessToken: 'at0', refreshToken: 'rt0', expiresAt: 1, enabled: false, priority: 2, maxConcurrent: 4 },
  ];
  const creds = { accessToken: 'at0', refreshToken: 'rt0', expiresAt: 2 };
  const plan = planOAuthImport(accounts, { profile: { error: 'network down' }, creds, source: 'import' });

  assert.equal(plan.index, 0, 'no second account on the same refresh token');
  assert.equal(plan.previous, accounts[0]);
  assert.equal(plan.account.name, 'lt-1');
  assert.equal(plan.account.accountUuid, 'u1');
  assert.equal(plan.account.enabled, false);
  assert.equal(plan.account.priority, 2);
  assert.equal(plan.account.maxConcurrent, 4);
});

test('import by name without a profile keeps the stored accountUuid', () => {
  const accounts = [{ name: 'lt-1', type: 'oauth', accountUuid: 'u1', accessToken: 'old', refreshToken: 'old-r', expiresAt: 1 }];
  const plan = planOAuthImport(accounts, {
    name: 'lt-1', profile: null, creds: { accessToken: 'new', refreshToken: 'new-r', expiresAt: 2 }, source: 'import',
  });

  assert.equal(plan.index, 0);
  assert.equal(plan.account.accountUuid, 'u1');
  assert.equal(plan.account.refreshToken, 'new-r');
});

test('import with a profile matches by accountUuid, else adds the first free account-N', () => {
  const accounts = [
    { name: 'account-1', type: 'oauth', accountUuid: 'u1', accessToken: 'a', refreshToken: 'r', expiresAt: 1 },
    { name: 'account-3', type: 'oauth', accountUuid: 'u3', accessToken: 'c', refreshToken: 'q', expiresAt: 1 },
  ];
  const byUuid = planOAuthImport(accounts, {
    name: 'me@example.com', profile: { accountUuid: 'u3', email: 'me@example.com' },
    creds: { accessToken: 'n', refreshToken: 'nr', expiresAt: 2 }, source: 'login',
  });
  assert.equal(byUuid.index, 1);
  assert.equal(byUuid.account.name, 'me@example.com');
  assert.equal(byUuid.account.source, 'login');

  const fresh = planOAuthImport(accounts, {
    profile: { error: 'down' }, creds: { accessToken: 'x', refreshToken: 'xr', expiresAt: 2 }, source: 'import',
  });
  assert.equal(fresh.index, -1);
  assert.equal(fresh.previous, null);
  assert.equal(fresh.account.name, 'account-2');
  assert.equal(fresh.account.accountUuid, null);
});

test('a same refresh token held under another accountUuid is not taken over', () => {
  const accounts = [{ name: 'other', type: 'oauth', accountUuid: 'u9', accessToken: 'a', refreshToken: 'r', expiresAt: 1 }];
  const plan = planOAuthImport(accounts, {
    name: 'me@example.com', profile: { accountUuid: 'u1', email: 'me@example.com' },
    creds: { accessToken: 'a', refreshToken: 'r', expiresAt: 2 }, source: 'import',
  });
  assert.equal(plan.index, -1);
});

test('import stores expiresAt in milliseconds', async () => {
  const plan = planOAuthImport([], {
    profile: null, creds: { accessToken: 'a', refreshToken: 'r', expiresAt: 1798000000 }, source: 'import',
  });
  assert.equal(plan.account.expiresAt, 1798000000000);

  const dir = await mkdtemp(join(tmpdir(), 'tc-import-'));
  try {
    const file = join(dir, '.credentials.json');
    await writeFile(file, JSON.stringify({ claudeAiOauth: { accessToken: 'a', refreshToken: 'r', expiresAt: 1798000000 } }));
    assert.equal((await importCredentials(file)).expiresAt, 1798000000000);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('server state file: written 0600 next to the config, read back, unreadable reads as none, cleared', async () => {
  await withConfigFile({ accounts: [] }, async ({ cfgPath }) => {
    assert.equal(getServerStatePath(), cfgPath.replace(/\.json$/, '.server.json'));
    assert.equal(await readServerState(), null, 'no file → no recorded server');
    const state = { pid: 101, workerPid: 102, port: 45991, startedAt: '2026-11-29T00:00:00.000Z' };
    await writeServerState(state);
    assert.deepEqual(await readServerState(), state);
    assert.equal((await stat(getServerStatePath())).mode & 0o777, 0o600);
    await writeFile(getServerStatePath(), '{ half');
    assert.equal(await readServerState(), null, 'a torn file is not a server');
    await clearServerState();
    assert.deepEqual((await readdir(dirname(cfgPath))).sort(), ['teamclaude.json']);
    await clearServerState(); // twice is fine
  });
});

test('loadOrCreateConfig: creates one 0600 default when missing, otherwise returns the file untouched', async () => {
  await withConfigFile({ accounts: [{ name: 'kept', type: 'apikey', apiKey: 'sk' }] }, async ({ cfgPath, read }) => {
    const before = await readFile(cfgPath, 'utf8');
    assert.equal((await loadOrCreateConfig()).accounts[0].name, 'kept');
    assert.equal(await readFile(cfgPath, 'utf8'), before);
    await rm(cfgPath);
    const saved = process.env.TEAMCLAUDE_PROVIDER;
    delete process.env.TEAMCLAUDE_PROVIDER;
    try {
      const [first, second] = await Promise.all([loadOrCreateConfig(), loadOrCreateConfig()]);
      assert.equal(first.proxy.apiKey, second.proxy.apiKey, 'concurrent first runs agree on one file');
      assert.equal((await read()).proxy.apiKey, first.proxy.apiKey);
      assert.equal((await stat(cfgPath)).mode & 0o777, 0o600);
    } finally {
      if (saved !== undefined) process.env.TEAMCLAUDE_PROVIDER = saved;
    }
  });
});

test('a config created for any of the five pools listens on 127.0.0.1 only', () => {
  const saved = process.env.TEAMCLAUDE_PROVIDER;
  try {
    for (const provider of [undefined, 'codex', 'agy', 'grok', 'cursor']) {
      if (provider === undefined) delete process.env.TEAMCLAUDE_PROVIDER; else process.env.TEAMCLAUDE_PROVIDER = provider;
      const created = createDefaultConfig();
      assert.equal(created.provider, provider ?? 'anthropic');
      assert.equal(created.proxy.host, '127.0.0.1', provider ?? 'anthropic');
    }
  } finally {
    if (saved === undefined) delete process.env.TEAMCLAUDE_PROVIDER; else process.env.TEAMCLAUDE_PROVIDER = saved;
  }
});

test('the first CLI write creates the config with proxy.host 127.0.0.1; an existing config without it is left alone', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tc-host-'));
  const run = (configPath, ...cliArgs) => new Promise(resolve => {
    const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath, HOME: dir };
    delete env.TEAMCLAUDE_PROVIDER;
    delete env.TEAMCLAUDE_SESSION_SUPERVISED;
    const child = spawn(process.execPath, [new URL('../src/index.js', import.meta.url).pathname, ...cliArgs], { env });
    child.on('close', resolve);
  });
  try {
    const fresh = join(dir, 'fresh.json');
    await run(fresh, 'disable', 'nobody'); // loads-or-creates the config, then finds no such account
    assert.equal(JSON.parse(await readFile(fresh, 'utf8')).proxy.host, '127.0.0.1');

    const existing = join(dir, 'existing.json');
    // `disable` ends with a status probe of the config's port: hold that port here, so the probe
    // reaches this test's own listener and never another test's server on a fixed number.
    const held = createServer((req, res) => { res.writeHead(404); res.end(); });
    await new Promise(resolve => held.listen(0, '127.0.0.1', resolve));
    await writeFile(existing, JSON.stringify({ proxy: { port: held.address().port, apiKey: 'k' }, accounts: [{ name: 'a', type: 'apikey', apiKey: 'sk' }] }));
    try {
      assert.equal(await run(existing, 'disable', 'a'), 0);
    } finally {
      await new Promise(resolve => held.close(resolve));
    }
    const after = JSON.parse(await readFile(existing, 'utf8'));
    assert.equal(after.accounts[0].enabled, false);
    assert.equal(after.proxy.host, undefined, 'the runtime rule "no host = every interface" is not rewritten');
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('disk sync of a new API key heals a parked API-key account and wakes a queued request', async () => {
  const apikey = (key, extra = {}) => ({ name: 'k', type: 'apikey', apiKey: key, maxConcurrent: 1, ...extra });
  const memConfig = { accounts: [apikey('sk-old'), { name: 'busy', type: 'apikey', apiKey: 'sk-busy', maxConcurrent: 1 }] };
  const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
  const [k, busy] = am.accounts;
  am.markAuthenticationError(k, 'auth-revoked', Date.now(), false);
  assert.equal(k.status, 'error');
  assert.equal(await am.acquireAccount(), busy);   // busy is now at its cap
  const waiter = am.acquireAccount(null, 5_000);    // queued: k parked, busy full

  await syncAccountsFromDisk({ accounts: [apikey('sk-new'), memConfig.accounts[1]] }, memConfig, am);

  assert.equal(k.credential, 'sk-new');
  assert.equal(k.status, 'active');
  assert.equal(k.errorReason, undefined);
  assert.equal(await waiter, k, 'the queued request is served by the healed account at once');
  assert.equal(memConfig.accounts[0].apiKey, 'sk-new', 'the config copy follows the disk');
});

test('a refresh result still yields to a newer credential another process saved', async () => {
  const [t0, t1, t2] = tokenGenerations();
  await withConfigFile(oauthDisk(t2), async ({ read }) => {
    const memConfig = oauthDisk(t0);
    const am = new AccountManager(structuredClone(memConfig.accounts), 0.98, 0);
    const persist = createTokenRefreshPersister(am, memConfig, { retryMs: 3_600_000 });

    await liveRefresh(am, persist, t0, t1);

    assert.equal(am.accounts[0].credential, 'at2');
    assert.equal((await read()).accounts[0].refreshToken, 'rt2');
    assert.equal(memConfig.accounts[0].refreshToken, 'rt2');
  });
});
