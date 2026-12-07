import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, mkdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { execFile } from 'node:child_process';
import { createServer } from 'node:http';

// The fake proxy below serves from THIS process's event loop, so the CLI must be
// spawned asynchronously — spawnSync would block the loop and the probe would
// time out as "not running".
function runCli(cliArgs, env) {
  return new Promise(resolve => {
    execFile(process.execPath, cliArgs, { encoding: 'utf8', env }, (err, stdout, stderr) =>
      resolve({ status: err ? (err.code ?? 1) : 0, stdout, stderr }));
  });
}

const entry = fileURLToPath(new URL('../src/index.js', import.meta.url));

function account(name, extra = {}) {
  return {
    name,
    accountUuid: `uuid-${name}`,
    type: 'oauth',
    provider: 'anthropic',
    status: 'active',
    errorReason: null,
    usable: true,
    enabled: true,
    priority: null,
    quota: {
      tokensLimit: null, tokensRemaining: null,
      requestsLimit: null, requestsRemaining: null,
      unified5h: 0.1, unified7d: 0.2,
      unified5hReset: null, unified7dReset: null,
      unifiedStatus: null, codexUsageAt: null,
      modelWeekly: {}, resetsAt: null, tokensReset: null, requestsReset: null,
    },
    usage: { totalInputTokens: 10, totalOutputTokens: 2, totalRequests: 3, lastUsed: null },
    inflight: 0,
    maxConcurrent: 3,
    rateLimitedUntil: null,
    ...extra,
  };
}

function requestWantsIdentity(req) {
  if (req.headers['x-api-key'] !== 'k') return false;
  return req.headers['x-teamcodex-status-identity'] === '1';
}

function publicStatusPayload(payload) {
  const body = structuredClone(payload);
  delete body.currentAccount;
  delete body.currentAccountUuid;
  for (const account of body.accounts) {
    delete account.name;
    delete account.accountUuid;
  }
  return body;
}

/** Serve one fixed /teamclaude/status payload; returns { port, close }. */
async function startFakeProxy(payload, onRequest = null) {
  const server = createServer((req, res) => {
    onRequest?.(req);
    if (!req.url.startsWith('/teamclaude/status')) { res.writeHead(404); res.end(); return; }
    const body = requestWantsIdentity(req) ? payload : publicStatusPayload(payload);
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(body));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return {
    port: server.address().port,
    close: () => new Promise(resolve => server.close(resolve)),
  };
}

async function runStatusAgainst(payload, { onRequest = null } = {}) {
  const proxy = await startFakeProxy(payload, onRequest);
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-statuscli-'));
  const configPath = join(dir, 'teamclaude.json');
  await writeFile(configPath, JSON.stringify({
    provider: 'anthropic',
    proxy: { port: proxy.port, apiKey: 'k' },
    accounts: [],
  }, null, 2));

  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_PROVIDER;
  try {
    return await runCli([entry, 'status'], env);
  } finally {
    await proxy.close();
    await rm(dir, { recursive: true, force: true });
  }
}

const basePayload = accounts => ({
  currentAccount: accounts[0].name,
  currentAccountUuid: accounts[0].accountUuid,
  switchThreshold: 0.98,
  usableCount: accounts.filter(a => a.usable).length,
  totalCount: accounts.length,
  accounts,
});

// Regression: an account parked as 'error' made statusCommand read the
// module-level ERROR_REASON_LABELS while the top-level command dispatch was
// still running — a TDZ ReferenceError swallowed by the catch, which printed
// the misleading "Server: unreachable" and exited 1 mid-listing.
test('status renders an error account reason instead of dying as "unreachable"', async () => {
  const res = await runStatusAgainst(basePayload([
    account('revoked@example.com', { status: 'error', errorReason: 'auth-revoked', usable: false }),
    account('good@example.com'),
  ]));

  assert.equal(res.status, 0, `exit ${res.status}\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
  assert.doesNotMatch(res.stdout, /unreachable/, 'must not report a live server as unreachable');
  assert.match(res.stdout, /revoked@example\.com/);
  assert.match(res.stdout, /인증무효/, 'error reason label must be rendered');
  // Listing must continue past the error account.
  assert.match(res.stdout, /good@example\.com/);
});

// tp-priority-order-truth: accounts in selection order (`order`), badge and tie
// on the priority line, and an active account that is not usable reads "limit".
test('status lists in selection order, shows the badge, and says limit for an unusable active account', async () => {
  const res = await runStatusAgainst(basePayload([
    account('full@example.com', { usable: false, priority: 1, order: 3, rank: 1 }),
    account('lead@example.com', { priority: 1, order: 1, rank: 1 }),
    account('auto@example.com', { order: 2 }),
  ]));
  assert.equal(res.status, 0, res.stderr);
  const at = name => res.stdout.search(new RegExp(`\\n  \\d+\\. ${name}`)); // the account's own block, not the "Active account" line
  assert.ok(at('lead@') < at('auto@') && at('auto@') < at('full@'), res.stdout);
  const full = res.stdout.slice(at('full@'));
  assert.match(full, /Status:\s+limit \(not usable now\)/);
  assert.match(full, /Priority: 1 \(#1, lower = preferred; shared with 1 other, weekly reset soonest first\)/);
  assert.match(res.stdout.slice(at('lead@'), at('auto@')), /Status:\s+active/);
});

test('status lists healthy accounts with quota lines', async () => {
  const res = await runStatusAgainst(basePayload([account('a@example.com'), account('b@example.com')]));

  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /Usable now:\s+2\/2 accounts/);
  assert.match(res.stdout, /Session:\s+10\.0% used\s+Weekly: 20\.0% used/);
  assert.match(res.stdout, /b@example\.com/);
});

// Numbers the proxy has not refreshed for a while (quotaStale) carry their
// age; fresh lines print exactly as before (no ANSI off a terminal).
test('status appends the age to a stale account and leaves fresh lines alone', async () => {
  const at = Date.now() - (2 * 3600_000 + 5 * 60_000);
  const quota = account('x').quota;
  const res = await runStatusAgainst(basePayload([
    account('fresh@example.com', { quota: { ...quota, updatedAt: Date.now() } }),
    account('stale@example.com', { quotaStale: true, quota: { ...quota, updatedAt: at } }),
    account('api@example.com', {
      type: 'apikey', quotaStale: true,
      quota: { ...quota, unified5h: null, unified7d: null, tokensLimit: 100, tokensRemaining: 50, updatedAt: at },
    }),
  ]));

  assert.equal(res.status, 0, res.stderr);
  const block = name => res.stdout.split('\n\n').find(b => b.includes(`${name} (`));
  assert.match(block('fresh@example.com'), /\n {4}Session: {2}10\.0% used {4}Weekly: 20\.0% used\n/);
  assert.match(block('stale@example.com'), /\n {4}Session: {2}10\.0% used {4}Weekly: 20\.0% used {4}\(2h ago\)\n/);
  assert.match(block('api@example.com'), /\n {4}Tokens: {3}50\.0% used {4}Requests: - used {4}\(2h ago\)\n/);
  assert.doesNotMatch(res.stdout, /\x1b\[/, 'no ANSI when stdout is not a terminal');
});

test('reload and status finish when lsof hangs and ignores SIGTERM', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-lsof-timeout-'));
  const bin = join(dir, 'bin');
  await mkdir(bin);
  await writeFile(join(bin, 'lsof'), `#!${process.execPath}
process.on('SIGTERM', () => {});
setInterval(() => {}, 1000);
`, { mode: 0o755 });
  const payload = basePayload([account('idle')]);
  let reloads = 0;
  const proxy = createServer((req, res) => {
    res.setHeader('content-type', 'application/json');
    if (req.url === '/teamclaude/reload') {
      assert.equal(req.method, 'POST');
      reloads += 1;
      res.end(JSON.stringify({ targets: 1, measured: 1, total: 1 }));
    } else {
      res.end(JSON.stringify(payload));
    }
  });
  await new Promise(resolve => proxy.listen(0, '127.0.0.1', resolve));
  const configPath = join(dir, 'config.json');
  await writeFile(configPath, JSON.stringify({
    provider: 'anthropic', proxy: { port: proxy.address().port, apiKey: 'k' }, accounts: [],
  }));
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath, PATH: `${bin}:${process.env.PATH}` };
  delete env.TEAMCLAUDE_PROVIDER;
  try {
    const result = await new Promise(resolve => {
      execFile(process.execPath, [entry, 'reload'], { env, timeout: 8000 }, (err, stdout, stderr) =>
        resolve({ err, stdout, stderr }));
    });
    assert.equal(result.err, null, result.stderr);
    assert.equal(reloads, 1);
    assert.match(result.stdout, /Re-measured 1\/1 account/);
    assert.match(result.stdout, /Server:\s+running/);
    assert.match(result.stdout, /idle/);
  } finally {
    await new Promise(resolve => proxy.close(resolve));
    await rm(dir, { recursive: true, force: true });
  }
});

test('reload names the accounts it could not measure, and --json carries them', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-reload-unmeasured-'));
  const unmeasured = [{ name: 'lt-2', reason: 'probe 404 (model not granted)' }, { name: 'lt-4', reason: 'error (auth-revoked)' }];
  const payload = basePayload([account('lt-1'), account('lt-2'), account('lt-4')]);
  const proxy = createServer((req, res) => {
    res.setHeader('content-type', 'application/json');
    res.end(JSON.stringify(req.url === '/teamclaude/reload' ? { targets: 3, measured: 1, total: 3, unmeasured } : payload));
  });
  await new Promise(resolve => proxy.listen(0, '127.0.0.1', resolve));
  const configPath = join(dir, 'config.json');
  await writeFile(configPath, JSON.stringify({
    provider: 'anthropic', proxy: { port: proxy.address().port, apiKey: 'k' }, accounts: [],
  }));
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_PROVIDER;
  const run = (...cliArgs) => new Promise(resolve => {
    execFile(process.execPath, [entry, ...cliArgs], { env, timeout: 8000 }, (err, stdout, stderr) => resolve({ err, stdout, stderr }));
  });
  try {
    const text = await run('reload');
    assert.equal(text.err, null, text.stderr);
    assert.match(text.stdout, /Re-measured 1\/3 account\(s\) — not measured: "lt-2" \(probe 404 \(model not granted\)\), "lt-4" \(error \(auth-revoked\)\)\n/);
    const json = await run('reload', '--json');
    assert.equal(json.err, null, json.stderr);
    assert.deepEqual(JSON.parse(json.stdout), { ok: true, measured: 1, targets: 3, total: 3, unmeasured });
  } finally {
    await new Promise(resolve => proxy.close(resolve));
    await rm(dir, { recursive: true, force: true });
  }
});

test('status CLI requests the trusted local identity payload', async () => {
  const headers = [];
  const res = await runStatusAgainst(
    basePayload([account('operator@example.com')]),
    { onRequest: req => headers.push(req.headers) },
  );

  assert.equal(res.status, 0, res.stderr);
  assert.ok(
    headers.some(h => h['x-api-key'] === 'k' && h['x-teamcodex-status-identity'] === '1'),
    'status CLI must present both local capability headers for the name-bearing payload',
  );
  assert.match(res.stdout, /operator@example\.com/);
});

test('status distinguishes scheduled cancellation, ended subscription, auth, and organization policy', async () => {
  const res = await runStatusAgainst(basePayload([
    account('scheduled@example.com', {
      provider: 'codex',
      subscription: { state: 'cancellation-scheduled', endsAt: '2026-09-06T15:00:00.000Z' },
    }),
    account('ended@example.com', {
      provider: 'codex', status: 'error', errorReason: 'subscription-ended', usable: false,
      subscription: { state: 'ended', endsAt: null, endedAt: '2026-08-31T00:00:00.000Z' },
    }),
    account('auth@example.com', { status: 'error', errorReason: 'auth-revoked', usable: false }),
    account('policy@example.com', { status: 'error', errorReason: 'subscription-disabled', usable: false }),
  ]));

  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /해지 예정.*2026-09-06/);
  assert.match(res.stdout, /구독 종료/);
  assert.match(res.stdout, /인증무효/);
  assert.match(res.stdout, /조직의 Claude Code 접근 차단/);
});

test('status shows bracketed labels only in human output, keeping raw names in --json and accounts', async () => {
  const accounts = [
    account('lt-1 [cine]', { order: 1 }),
    account('  lt-2 [ work ]  ', { order: 2 }),
    account('lt-3', { order: 3 }),
  ];
  const payload = basePayload(accounts);
  const proxy = await startFakeProxy(payload);
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-status-bracket-'));
  const configPath = join(dir, 'teamclaude.json');
  await writeFile(configPath, JSON.stringify({
    provider: 'anthropic',
    proxy: { port: proxy.port, apiKey: 'k' },
    accounts: accounts.map(a => ({ name: a.name, accountUuid: a.accountUuid, type: 'apikey', apiKey: 'sk-test' })),
  }, null, 2));

  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_PROVIDER;
  try {
    const human = await runCli([entry, 'status'], env);
    assert.equal(human.status, 0, human.stderr);
    assert.match(human.stdout, /^Active account: \[cine\]$/m);
    assert.match(human.stdout, /^  1\. \[cine\] \(oauth\) \*$/m);
    assert.match(human.stdout, /^  2\. \[work\] \(oauth\)$/m);
    assert.match(human.stdout, /^  3\. lt-3 \(oauth\)$/m);
    assert.doesNotMatch(human.stdout, /lt-1|lt-2/);

    const json = await runCli([entry, 'status', '--json'], env);
    assert.equal(json.status, 0, json.stderr);
    const parsed = JSON.parse(json.stdout);
    assert.equal(parsed.currentAccount, 'lt-1 [cine]');
    assert.deepEqual(parsed.accounts.map(a => a.name), ['lt-1 [cine]', '  lt-2 [ work ]  ', 'lt-3']);

    const list = await runCli([entry, 'accounts'], env);
    assert.equal(list.status, 0, list.stderr);
    assert.match(list.stdout, /lt-1 \[cine\]/);
    assert.match(list.stdout, /lt-2 \[ work \]/);
    assert.match(list.stdout, /lt-3/);
  } finally {
    await proxy.close();
    await rm(dir, { recursive: true, force: true });
  }
});

test('status orders usable accounts first, then unavailable, then disabled, keeping order within bucket and raw --json array', async () => {
  const accounts = [
    account('lt-1 [cine]', { enabled: true, usable: true, order: 4, priority: 2, rank: 2 }),
    account('lt-2 [kimron]', { enabled: true, usable: false, order: 2, priority: 1, rank: 1 }),
    account('lt-3 [car]', { enabled: true, usable: false, order: 1, priority: 1, rank: 1 }),
    account('lt-4 [next]', { enabled: true, usable: true, order: 5 }),
    account('lt-5 [off]', { enabled: false, usable: true, order: 3 }),
  ];
  const payload = basePayload(accounts);
  const proxy = await startFakeProxy(payload);
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-status-order-'));
  const configPath = join(dir, 'teamclaude.json');
  await writeFile(configPath, JSON.stringify({
    provider: 'anthropic',
    proxy: { port: proxy.port, apiKey: 'k' },
    accounts: accounts.map(a => ({ name: a.name, accountUuid: a.accountUuid, type: 'apikey', apiKey: 'sk-test', enabled: a.enabled, priority: a.priority })),
  }, null, 2));

  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_PROVIDER;
  try {
    const human = await runCli([entry, 'status'], env);
    assert.equal(human.status, 0, human.stderr);
    const headers = [...human.stdout.matchAll(/^  (\d+)\. (\[[^\]]+\]|\S+) \(oauth\)/gm)].map(m => [Number(m[1]), m[2]]);
    assert.deepEqual(headers, [[1, '[cine]'], [4, '[next]'], [3, '[car]'], [2, '[kimron]'], [5, '[off]']]);

    const json = await runCli([entry, 'status', '--json'], env);
    assert.equal(json.status, 0, json.stderr);
    const parsed = JSON.parse(json.stdout);
    assert.deepEqual(
      parsed.accounts.map(a => [a.name, a.order, a.rank]),
      [
        ['lt-1 [cine]', 4, 2],
        ['lt-2 [kimron]', 2, 1],
        ['lt-3 [car]', 1, 1],
        ['lt-4 [next]', 5, null],
        ['lt-5 [off]', 3, null],
      ],
    );
  } finally {
    await proxy.close();
    await rm(dir, { recursive: true, force: true });
  }
});

// `n` is the config number (`use N`), not the row's place after usable-first sorting.
test('status numbers stay the config number when a limit account sorts later', async () => {
  const accounts = [
    account('lt-1 [full]', { usable: false, order: 2 }),
    account('lt-2 [cine]', { usable: true, order: 1 }),
  ];
  const payload = basePayload(accounts);
  payload.currentAccount = accounts[1].name;
  payload.currentAccountUuid = accounts[1].accountUuid;
  const res = await runStatusAgainst(payload);
  assert.equal(res.status, 0, res.stderr);
  assert.match(res.stdout, /^Active account: \[cine\]$/m);
  assert.match(res.stdout, /^  2\. \[cine\] \(oauth\) \*$/m);
  assert.match(res.stdout, /^  1\. \[full\] \(oauth\)$/m);
  const cineAt = res.stdout.search(/^  2\. \[cine\]/m);
  const fullAt = res.stdout.search(/^  1\. \[full\]/m);
  assert.ok(cineAt !== -1 && cineAt < fullAt, res.stdout);
});
