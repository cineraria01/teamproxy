// The Claude Code status line (statusline/statusline-teamclaude.mjs + statusline-wrapper.mjs, drawn by
// src/hud/render.js). Moved from statusline/test_statusline.py on 2026-11-29, plus the audit's fixes: an expired
// rate limit is not shown, names are ASCII, a malformed status is "TC down", the cache is private.
process.env.TZ = 'UTC';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const http = (await import('node:http')).default;
const { spawn } = await import('node:child_process');
const { chmodSync, existsSync, mkdtempSync, readFileSync, statSync, symlinkSync, writeFileSync } = await import('node:fs');
const { networkInterfaces, tmpdir } = await import('node:os');
const { join } = await import('node:path');
const { fileURLToPath } = await import('node:url');
const R = await import('../src/hud/render.js');
const { commandScript, shellWords } = R;

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const now = 1_000_000_000; // ms
const plainEnv = { NO_COLOR: '1' };
const text = (data, { env = plainEnv, session = {}, at = now } = {}) => R.claudeStatusText(session, data, { now: at, env });
const lines = (data, opts) => text(data, opts).split('\n');

test('reset countdowns', () => {
  const s = 1000;
  assert.equal(R.untilLong(now + 3661 * s, now), '1h1m');
  assert.equal(R.untilLong(now + 4 * 3600 * s, now), '4h');
  assert.equal(R.untilLong(now + 90061 * s, now), '1d1h');
  assert.equal(R.untilLong(now, now), 'now');
  assert.equal(R.untilLong(null, now), null);
  assert.equal(R.ageLabel(now - 45 * 60_000, now), '45m ago');
  assert.equal(R.ageLabel(now - (2 * 3600 + 300) * 1000, now), '2h ago');
  assert.equal(R.ageLabel(now - 3 * 86_400_000, now), '3d ago');
});

test('client mode: the remote /teamproxy/status shape maps onto the local one; a local status passes through', () => {
  const remote = R.fromRemote({ pool: 'claude', accounts: [
    { n: 1, name: 'a@example.com', enabled: true, active: true, priority: null, state: 'busy',
      session: { pct: 20, resetsAt: '2026-11-19T10:00:00.000Z' }, weekly: { pct: 45, resetsAt: null },
      fable: { pct: 7, resetsAt: null }, end: '2026-12-01T00:00:00.000Z', stale: false },
    { n: 2, name: 'b@example.com', enabled: false, active: false, priority: 1, state: 'error',
      session: null, weekly: null, fable: null, end: null, stale: true },
  ], requests: { active: 1 } });
  assert.equal(remote.currentAccount, 'a@example.com');
  const [first, second] = remote.accounts;
  assert.deepEqual(first.quota, { unified5h: 0.2, unified5hReset: '2026-11-19T10:00:00.000Z', unified7d: 0.45,
    unified7dReset: null, unified7dFable: 0.07, unified7dFableReset: null });
  assert.deepEqual(first.subscription, { endsAt: '2026-12-01T00:00:00.000Z' });
  assert.equal(first.status, 'active');
  assert.deepEqual(second, { name: 'b@example.com', enabled: false, priority: 1, order: null, rank: null,
    usable: true, status: 'error', quota: {} });
  const ranked = R.fromRemote({ pool: 'claude', accounts: [
    { n: 1, name: 'a', priority: null, order: 2, rank: null, state: 'limit' },
    { n: 2, name: 'b', priority: 1, order: 1, rank: 1, state: 'ready' },
  ] });
  assert.deepEqual(ranked.accounts.map(a => a.name), ['a', 'b']);
  assert.equal(ranked.accounts[0].usable, false);
  assert.equal(R.fromRemote({ pool: 'claude', accounts: [{ n: 1, name: 'a', state: 'busy', usable: false }] }).accounts[0].usable, false);
  assert.deepEqual(R.displayOrder(ranked.accounts).map(({ n, account }) => [n, account.name]), [[2, 'b'], [1, 'a']]);
  assert.equal(R.normalize(remote).accounts[1].disabled, true);
  const local = { currentAccount: 'x', accounts: [{ name: 'x', quota: { unified5h: 0.5 } }] };
  assert.equal(R.fromRemote(local), local);
});

test('rows follow the proxy\'s selection order; numbers stay the account numbers; without `order`, config order', () => {
  const order = R.displayOrder([
    { order: 3, priority: 1 }, { order: 1, priority: 1 }, { order: 2, priority: 1 }, { order: 4, priority: null },
  ]);
  assert.deepEqual(order.map(({ n }) => n), [2, 3, 1, 4]);
  assert.deepEqual(R.displayOrder([{ n: 1, order: 2 }, { n: 2, order: 1 }]).map(({ n }) => n), [2, 1]);
  // A proxy from before 2026-11-23 sends no `order`: the rows keep config order (no second copy of autoCompare).
  assert.deepEqual(R.displayOrder([{ n: 5 }, { n: 7, order: 1 }, { n: 'x' }]).map(({ n }) => n), [5, 7, 3]);
});

test('normalize, plan label, renewal estimate', () => {
  const normalized = R.normalize({ accounts: [
    { name: 'legacy', enabled: false, quota: { modelWeekly: { '7d_oi': { utilization: 0.27, reset: 123 } } } },
    { name: 'modern', disabled: false, quota: { unified7dFable: 0.5, unified7dFableReset: 456 } },
  ] });
  const [legacy, modern] = normalized.accounts;
  assert.equal(legacy.disabled, true);
  assert.equal(legacy.quota.unified7dFable, 0.27);
  assert.equal(legacy.quota.unified7dFableReset, 123);
  assert.equal(modern.disabled, false);
  assert.equal(R.planLabel({ profile: { rateLimitTier: 'default_claude_max_20x' } }), 'Max 20x');
  assert.equal(R.planLabel({ profile: { hasClaudePro: true } }), 'Pro');
  assert.equal(R.planLabel({ profile: { hasClaudeMax: true } }), 'Max');
  assert.equal(R.planLabel({}), null);
  const T = R.claudeTheme(plainEnv);
  const at = iso => Date.parse(iso);
  assert.match(R.renewalCell({ profile: { subscriptionCreatedAt: '2025-01-31T12:00:00Z' } }, T, at('2026-02-10T12:00:00Z')), /~02\/28 D-18/);
  assert.match(R.renewalCell({ profile: { subscriptionCreatedAt: '2025-08-14T01:00:00Z' } }, T, at('2026-08-14T12:00:00Z')), /~08\/14 D-DAY/);
  assert.equal(R.renewalCell({ profile: { subscriptionStatus: 'canceled', subscriptionCreatedAt: '2025-01-01T00:00:00Z' } }, T, now), null);
  assert.equal(R.renewalCell({ profile: {} }, T, now), null);
  assert.match(R.renewalCell({ subscription: { endsAt: '2026-09-14T00:00:00Z' } }, T, at('2026-09-11T12:00:00Z')), /09\/14 D-3/);
  assert.match(R.renewalCell({ subscription: { endsAt: '2026-09-10T00:00:00Z' } }, T, at('2026-09-11T12:00:00Z')), /past/);
});

test('plan profiles: fetched by exact account identity, cached privately without tokens, refreshed after an hour', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-sl-'));
  const cache = join(dir, 'status.profiles');
  const config = { accounts: [{ accountUuid: 'a', accessToken: 'secret-fixture' }] };
  const calls = [];
  let answer = { account: { uuid: 'a' }, organization: { rate_limit_tier: 'default_claude_max_20x',
    subscription_status: 'active', subscription_created_at: '2026-07-24T04:07:57Z' } };
  const fetch = async token => { calls.push(token); return answer; };
  const data = await R.addProfiles({ accounts: [{ accountUuid: 'a' }] }, config, cache, { now: now, fetch });
  assert.equal(R.planLabel(data.accounts[0]), 'Max 20x');
  assert.deepEqual(calls, ['secret-fixture']);
  await R.addProfiles({ accounts: [{ accountUuid: 'a' }] }, config, cache, { now: now + 1000, fetch });
  assert.equal(calls.length, 1, 'cached');
  assert.ok(!readFileSync(cache, 'utf8').includes('secret-fixture'));
  assert.equal(statSync(cache).mode & 0o777, 0o600);
  answer = { account: { uuid: 'different' } };
  const later = await R.addProfiles({ accounts: [{ accountUuid: 'a' }] }, config, cache, { now: now + 3601_000, fetch });
  assert.equal('profile' in later.accounts[0], false);
  assert.equal(calls.length, 2);
});

test('fleet pooling, no 5-hour window, gauges', () => {
  const pooled = R.poolQuota([
    { disabled: false, quota: { unified5h: 0.2, unified5hReset: 2_000_000_000, unified7d: 0.1, unified7dFable: null } },
    { disabled: true, quota: { unified5h: 0.9 } },
    { disabled: false, status: 'error', quota: { unified5h: 0.9 } },
    { disabled: false, quota: { unified5h: 0.4, unified5hReset: 1_999_999_000, unified7d: null, unified7dFable: 0.5 } },
  ]);
  assert.equal(pooled.size, 2); assert.equal(pooled.off, 2);
  assert.equal(Math.round(pooled.five[0] * 1e6) / 1e6, 0.3);
  assert.equal(pooled.five[1], 1_999_999_000);
  assert.deepEqual(pooled.seven, [0.1, null]);
  assert.deepEqual(pooled.fable, [0.5, null]);
  assert.equal(pooled.noFive, false);
  assert.equal(R.poolQuota([{ quota: {} }, { disabled: true, quota: {} }]), null);
  const ultra = { quota: { sessionWindowStated: false, unified5h: 0.99, unified5hReset: 2_000_000_000, unified7d: 0.5 } };
  const maxed = { quota: { sessionWindowStated: true, unified5h: 0.2, unified7d: 0.1 } };
  const mixed = R.poolQuota([ultra, maxed]);
  assert.deepEqual(mixed.five, [0.2, null]); assert.equal(mixed.noFive, false); assert.equal(mixed.seven[0], 0.3);
  const allUltra = R.poolQuota([ultra, ultra]);
  assert.equal(allUltra.noFive, true); assert.deepEqual(allUltra.five, [null, null]);
  const rows = lines({ currentAccount: 'u', accounts: [{ name: 'u', ...ultra }, { name: 'm', ...maxed }] });
  // Mixed: the column stays; the account without the window leaves its place blank (no `none`).
  assert.doesNotMatch(rows.join('\n'), /none/);
  assert.doesNotMatch(rows[1], /Ses/);
  assert.equal(rows[1].indexOf('Wk'), rows[2].indexOf('Wk'));
  assert.equal(rows[1].slice(rows[2].indexOf('Ses'), rows[2].indexOf('Wk')).trim(), '');
  // Plain gauges are a bracketed centred label of stable width.
  const one = lines({ accounts: [{ name: 'a', quota: { unified5h: 0.26, unified5hReset: now + 120_000, unified7d: 1.7 } }] })[0];
  assert.match(one, /Ses \[   26% 2m   \] Wk \[    100%    \] Fbl \[     -      \]/);
});

// tp-footer-hide-no-session (2026-11-29 user: 「5시간이 없는 것들은 5시간 부분은 안보여줘도 될듯한대」).
const ultraQ = { sessionWindowStated: false, unified7d: 0.5, unified7dReset: now + 86_400_000 };
const sesQ = { sessionWindowStated: true, unified5h: 0.2, unified5hReset: now + 120_000, unified7d: 0.1 };
const strip = row => row.replace(/\x1b\[[0-9;]*m/g, '');

test('no 5-hour window anywhere: the Ses column is gone from FLEET and every row, plain and painted', () => {
  for (const env of [plainEnv, {}]) {
    const all = lines({ currentAccount: 'a', accounts: ['a', 'b', 'c'].map(name => ({ name, quota: { ...ultraQ } })) }, { env }).map(strip);
    assert.equal(all.length, 4);
    for (const row of all) { assert.doesNotMatch(row, /Ses|none/, row); assert.match(row, /Wk/); }
    assert.equal(new Set(all.map(r => r.indexOf('Wk'))).size, 1, all.join('\n'));
    // Exactly the column ("Ses " + the gauge + one space) narrower than with one unmeasured account.
    const kept = lines({ currentAccount: 'a', accounts: [...['a', 'b'].map(name => ({ name, quota: { ...ultraQ } })),
      { name: 'c', quota: {} }] }, { env }).map(strip);
    const gauge = env === plainEnv ? 14 : 12;
    assert.equal(kept[1].indexOf('Wk') - all[1].indexOf('Wk'), 4 + gauge + 1);
    assert.equal(kept[0].indexOf('Wk') - all[0].indexOf('Wk'), 4 + gauge + 1);
  }
});

test('some accounts without the window: the column stays, their place is blank, columns line up', () => {
  for (const env of [plainEnv, {}]) {
    const rows = lines({ currentAccount: 'a', accounts: [
      { name: 'a', quota: { ...sesQ } }, { name: 'u', quota: { ...ultraQ } }, { name: 'b', quota: { ...sesQ, unified5h: 0.4 } },
    ] }, { env }).map(strip);
    assert.doesNotMatch(rows.join('\n'), /none/);
    assert.match(rows[0], /Ses .*30%/); // FLEET: the average of the accounts that have the window
    assert.doesNotMatch(rows[2], /Ses/);
    const ses = rows[1].indexOf('Ses');
    assert.equal(rows[3].indexOf('Ses'), ses);
    assert.equal(new Set(rows.map(r => r.indexOf('Wk'))).size, 1, rows.join('\n'));
    assert.equal(rows[2].slice(ses, rows[2].indexOf('Wk')), ' '.repeat(rows[1].indexOf('Wk') - ses));
  }
});

test('an unmeasured account is not "no window": the column stays and it draws -', () => {
  const rows = lines({ accounts: [{ name: 'u', quota: { ...ultraQ } }, { name: 'n', quota: {} }] });
  assert.match(rows[2], /Ses \[     -      \]/);
  assert.doesNotMatch(rows[1], /Ses/);
  assert.match(rows[0], /Ses \[     -      \]/); // FLEET: nothing measured yet among accounts that may have the window
  // One account alone (no FLEET row), stated: no column.
  assert.doesNotMatch(lines({ accounts: [{ name: 'u', quota: { ...ultraQ } }] })[0], /Ses|none/);
});

// 지휘 추가 결정 1 (2026-11-29 user: 「다른 빈 공간도 필요 없거나 하면 숨김 처리로 처리」): one rule — a column no row
// has a value for is not drawn, the plan column is as wide as what it shows. Wk and Fbl always stay.
const endsAt = { endsAt: new Date(now + 5 * 86_400_000).toISOString() };

test('End column: gone when no account has a date, blank where one account has none, plain and painted', () => {
  for (const env of [plainEnv, {}]) {
    const none = lines({ accounts: [{ name: 'a', quota: {} }, { name: 'b', quota: {} }] }, { env }).map(strip);
    // Nothing after the Fbl gauge (the old row ended in "End [      -       ]").
    for (const row of none) { assert.doesNotMatch(row, /End/, row); assert.match(row, /Fbl (\[ {5}- {6}\]| {5}- {6}) *$/, row); }
    const mixed = lines({ accounts: [{ name: 'a', quota: {}, subscription: endsAt }, { name: 'b', quota: {} }] }, { env }).map(strip);
    assert.match(mixed[1], /End .*D-5/);
    assert.doesNotMatch(mixed[2], /End/);
    // The blank is as wide as " End " + the cell, so whatever follows lines up.
    assert.equal(mixed[2].length, mixed[1].length);
    assert.equal(mixed[2].slice(mixed[1].indexOf(' End')).trim(), '');
  }
});

test('plan column: as wide as the widest plan name or the FLEET label; gone with neither', () => {
  const max = tier => ({ profile: { rateLimitTier: `default_claude_max_${tier}` } });
  // Plan names: "Max 20x" (7) is wider than the FLEET label "x2".
  let rows = lines({ accounts: [{ name: 'a', quota: {}, ...max('20x') }, { name: 'b', quota: {}, ...max('5x') }] });
  assert.match(rows[0], /^ {5}FLEET {9}x2 {6}pooled /);
  assert.match(rows[1], /^ {2}1\. a {13}Max 20x active /);
  assert.match(rows[2], /^ {2}2\. b {13}Max 5x  active /);
  // No plan names: the FLEET label's width ("x3 +1 off" → 9, "x2" → 2).
  rows = lines({ accounts: [{ name: 'a', quota: {} }, { name: 'b', quota: {} }, { name: 'c', quota: {} }, { name: 'd', quota: {}, disabled: true }] });
  assert.match(rows[0], /^ {5}FLEET {9}x3 \+1 off pooled /);
  assert.match(rows[1], /^ {2}1\. a {13} {10}active /); // name pad + space, then an empty 9-wide plan cell + space
  rows = lines({ accounts: [{ name: 'a', quota: {} }, { name: 'b', quota: {} }] });
  assert.match(rows[0], /^ {5}FLEET {9}x2 pooled /);
  assert.match(rows[1], /^ {2}1\. a {13} {3}active /);
  // One account, no plan name: no FLEET row, no plan column.
  assert.match(lines({ accounts: [{ name: 'a', quota: {} }] })[0], /^ {2}1\. a {13}active /);
});

test('status column: limit, off, error, canceled; an expired rate limit is not shown (audit)', () => {
  // One account, no plan name: no plan column, the status cell right after the name.
  const cell = account => lines({ accounts: [{ name: 'a', quota: {}, ...account }] })[0].slice(19, 26).trim();
  assert.equal(cell({}), 'active');
  assert.equal(cell({ status: 'active', usable: false }), 'limit');
  assert.equal(cell({ status: 'active', usable: false, disabled: true }), 'off');
  assert.equal(cell({ status: 'error' }), 'error');
  assert.equal(cell({ profile: { subscriptionStatus: 'canceled' } }), 'cancele');
  assert.equal(cell({ rateLimitedUntil: new Date(now + 3_600_000).toISOString() }), '!14:46');
  // Yesterday's block, still in the status of an idle account: the proxy clears it only when it next looks.
  assert.equal(cell({ rateLimitedUntil: new Date(now - 86_400_000).toISOString() }), 'active');
});

test('names: every character outside printable ASCII is ? — Korean keeps the columns, ESC never reaches the terminal (audit)', () => {
  const data = { accounts: [
    { name: 'plain', quota: {} }, { name: '한글계정이름', quota: {} }, { name: 'evil\u001b]0;pwned\u0007', quota: {} },
  ] };
  for (const env of [plainEnv, {}]) {
    const out = text(data, { env });
    assert.ok(!out.includes('\u001b]') && !out.includes('\u0007'), JSON.stringify(out));
    const rows = out.split('\n').slice(1).map(r => r.replace(/\x1b\[[0-9;]*m/g, ''));
    assert.equal(new Set(rows.map(r => r.indexOf('Ses'))).size, 1, rows.join('\n'));
  }
  assert.match(text(data), / 2\. \?{6} /);
  assert.match(text(data), / 3\. evil\?\]0;pwned /); // 13 characters, the name cell
});

test('a malformed status is "TC down", never a traceback or an empty line (audit)', async () => {
  for (const bad of [{ accounts: null }, { accounts: [null] }, [], 'x', { accounts: [1] }]) assert.equal(R.validStatus(bad), false);
  // String numbers are not numbers: no crash, the gauge shows unmeasured.
  const row = lines({ accounts: [{ name: 'a', quota: { unified5h: '0.5', unified7d: 0.1 } }, { name: 'b', quota: { unified5h: '0.9' } }] });
  assert.match(row[1], /Ses \[     -      \]/);
  // Through the program: a proxy answering {"accounts": null} (and a `teamclaude status --json` that fails) is down.
  const server = http.createServer((req, res) => { res.writeHead(200, { 'content-type': 'application/json' }); res.end('{"accounts":null}'); });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const dir = mkdtempSync(join(tmpdir(), 'tp-sl-'));
    writeFileSync(join(dir, 'config.json'), JSON.stringify({ proxy: { port: server.address().port } }));
    writeFileSync(join(dir, 'teamclaude'), '#!/bin/sh\nexit 1\n');
    chmodSync(join(dir, 'teamclaude'), 0o755);
    const out = await runStatusLine('{}', { TEAMCLAUDE_CONFIG: join(dir, 'config.json'), TC_SL_CACHE_FILE: join(dir, 'cache.json'),
      PATH: `${dir}:/usr/bin:/bin` });
    assert.equal(out.stdout, 'TC down\n');
  } finally {
    server.close();
  }
});

function runStatusLine(payload, env, script = join(ROOT, 'statusline/statusline-teamclaude.mjs')) {
  return new Promise(resolve => {
    const child = spawn(process.execPath, [script], { env: { NO_COLOR: '1', HOME: tmpdir(), ...env } });
    let stdout = ''; let stderr = '';
    child.stdout.on('data', c => { stdout += c; });
    child.stderr.on('data', c => { stderr += c; });
    child.on('close', code => resolve({ code, stdout, stderr }));
    child.stdin.end(payload);
  });
}

test('the status line program: reads the proxy, writes a private cache (0600), trusts only its own cache', async () => {
  const status = { currentAccount: 'one', accounts: [{ name: 'one', quota: { unified5h: 0.5 } }, { name: 'two', quota: {} }] };
  let served = 0;
  const identity = [];
  const server = http.createServer((req, res) => {
    // The kernel may hand this server a port another test released and still polls (2026-11-29, chw-wsl: a request
    // without the identity header failed this test once in 15 concurrent runs; the program always sends it). Only a
    // request carrying this config's key is the program's; anything else is answered 404 and not counted.
    if (req.headers['x-api-key'] !== 'k-0123456789') { res.writeHead(404); res.end(); return; }
    served++;
    identity.push(req.headers['x-teamcodex-status-identity']);
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(status));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    // Such a stray probe (no key, no identity header) changes nothing.
    assert.equal((await fetch(`http://127.0.0.1:${server.address().port}/teamclaude/status`)).status, 404);
    const dir = mkdtempSync(join(tmpdir(), 'tp-sl-'));
    writeFileSync(join(dir, 'config.json'), JSON.stringify({ proxy: { port: server.address().port, apiKey: 'k-0123456789' } }));
    const env = { TEAMCLAUDE_CONFIG: join(dir, 'config.json'), TC_SL_CACHE_FILE: join(dir, 'cache.json'), PATH: '/usr/bin:/bin' };
    const first = await runStatusLine('{"model":{"display_name":"Fable 5"}}', env);
    assert.equal(first.code, 0, first.stderr);
    const rows = first.stdout.trimEnd().split('\n');
    assert.equal(rows[0], 'Fable 5');
    assert.match(rows[1], /^ {5}FLEET/);
    assert.match(rows[2], /^> 1\. one {10}/);
    assert.equal(statSync(join(dir, 'cache.json')).mode & 0o777, 0o600);
    assert.ok(!readFileSync(join(dir, 'cache.json'), 'utf8').includes('k-0123456789'));
    await runStatusLine('{}', env);
    assert.equal(served, 1, 'the second render used the cache');
    assert.deepEqual(identity, ['1'], 'the program asks for the identity view');
    // A cache file of another user (a planted /tmp file) is never trusted: this process claims another uid.
    const planted = { accounts: [{ name: 'planted', quota: {} }] };
    writeFileSync(join(dir, 'cache.json'), JSON.stringify(planted));
    const uid = process.getuid;
    process.getuid = () => uid() + 1;
    try {
      assert.equal(R.readOwnJson(join(dir, 'cache.json')), null);
    } finally {
      process.getuid = uid;
    }
    assert.deepEqual(R.readOwnJson(join(dir, 'cache.json')), planted);
    // Under the account footer only the model line stays, with no status read.
    const hud = await runStatusLine('{"model":{"display_name":"Fable 5"}}', { ...env, TEAMCLAUDE_HUD: '1', TC_SL_CACHE_TTL: '0' });
    assert.equal(hud.stdout, 'Fable 5\n');
    assert.equal(served, 1);
    // No teamclaude on PATH and no proxy: "teamclaude not installed".
    writeFileSync(join(dir, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
    const missing = await runStatusLine('{}', { ...env, TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_TTL: '0' });
    assert.equal(missing.stdout, 'teamclaude not installed\n');
  } finally {
    server.close();
  }
});

// ── a remote pool (tp-claude-statusline-everywhere): Claude Code's own ANTHROPIC_BASE_URL + ANTHROPIC_API_KEY ──

test('remote target: only a non-loopback http(s) address with a printable key; the status lives at its origin', () => {
  const key = 'remote-key-0123456789';
  const at = (base, k = key) => R.remoteStatusUrl({ ANTHROPIC_BASE_URL: base, ANTHROPIC_API_KEY: k })?.href ?? null;
  assert.equal(at('https://pool.example.ts.net:8456'), 'https://pool.example.ts.net:8456/teamproxy/status');
  assert.equal(at('https://pool.example.ts.net:8456/byok/'), 'https://pool.example.ts.net:8456/teamproxy/status');
  assert.equal(at('http://100.64.0.9:3456'), 'http://100.64.0.9:3456/teamproxy/status');
  for (const local of ['http://127.0.0.1:3456', 'http://localhost:3456', 'http://LOCALHOST.:3456', 'http://127.1:3456',
    'http://127.9.8.7', 'http://[::1]:3456', 'http://[::ffff:127.0.0.1]:3456', 'http://0.0.0.0:3456', 'http://a.localhost']) {
    assert.equal(at(local), null, local);
  }
  for (const bad of ['', 'pool.example.ts.net', 'ftp://pool.example.ts.net', 'https://u:p@pool.example.ts.net', undefined]) {
    assert.equal(at(bad), null, String(bad));
  }
  assert.equal(at('https://pool.example.ts.net', ''), null, 'no key');
  assert.equal(R.remoteStatusUrl({ ANTHROPIC_BASE_URL: 'https://pool.example.ts.net' }), null, 'no key');
  assert.equal(at('https://pool.example.ts.net', 'bad\nkey'), null, 'a key no header can carry');
  assert.equal(R.remoteStatusUrl({}), null);
});

/** An IPv4 address of this machine that is not loopback: a "remote" pool the tests can still serve. */
function outsideAddress() {
  for (const list of Object.values(networkInterfaces())) {
    for (const a of list ?? []) if (a.family === 'IPv4' && !a.internal) return a.address;
  }
  return null;
}
// A loopback base never takes the remote path, so without such an address (a sandbox with no network) these cannot run.
const NO_OUTSIDE = 'no non-loopback IPv4 address on this machine (e.g. --network none): the remote-pool path needs one';

const REMOTE_KEY = 'remote-key-0123456789abcdef';
const remoteStatus = { pool: 'claude', accounts: [
  { n: 1, name: 'lt-1', enabled: true, active: false, state: 'ready', session: { pct: 10, resetsAt: null }, weekly: { pct: 20, resetsAt: null } },
  { n: 2, name: 'lt-2', enabled: true, active: true, state: 'busy', session: { pct: 30, resetsAt: null }, weekly: { pct: 40, resetsAt: null } },
] };

/** A fake pool on `host`; `answer(req, res)` replies. Records each request's method, path and key. */
async function fakePool(host, answer) {
  const seen = [];
  const server = http.createServer((req, res) => {
    seen.push({ method: req.method, url: req.url, key: req.headers['x-api-key'] });
    answer(req, res);
  });
  await new Promise(resolve => server.listen(0, host, resolve));
  const name = host.includes(':') ? `[${host}]` : host;
  return { server, seen, base: `http://${name}:${server.address().port}`, close: () => { server.closeAllConnections(); server.close(); } };
}

function remoteEnv(dir, base, extra = {}) {
  writeFileSync(join(dir, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
  return { TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_FILE: join(dir, 'cache.json'), TC_SL_CACHE_TTL: '0',
    PATH: '/usr/bin:/bin', ANTHROPIC_BASE_URL: base, ANTHROPIC_API_KEY: REMOTE_KEY, ...extra };
}

test('remote pool: no local proxy, Claude Code on a non-loopback pool address with a key → the table from its /teamproxy/status', async t => {
  if (!outsideAddress()) { t.skip(NO_OUTSIDE); return; }
  const pool = await fakePool(outsideAddress(), (req, res) => {
    if (req.url !== '/teamproxy/status' || req.headers['x-api-key'] !== REMOTE_KEY) { res.writeHead(401); res.end(); return; }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify(remoteStatus));
  });
  try {
    const dir = mkdtempSync(join(tmpdir(), 'tp-sl-remote-'));
    const out = await runStatusLine('{"model":{"display_name":"Opus 5.5"}}', remoteEnv(dir, pool.base));
    assert.equal(out.code, 0, out.stderr);
    const rows = out.stdout.trimEnd().split('\n');
    assert.equal(rows[0], 'Opus 5.5');
    assert.match(rows[1], /^ {5}FLEET/);
    assert.ok(rows.some(r => /^> 2\. lt-2 /.test(r)), out.stdout);
    assert.deepEqual(pool.seen, [{ method: 'GET', url: '/teamproxy/status', key: REMOTE_KEY }]);
    assert.ok(!readFileSync(join(dir, 'cache.json'), 'utf8').includes(REMOTE_KEY), 'the key is never cached');
  } finally {
    pool.close();
  }
});

test('remote pool: no key, a loopback address, a redirect, a slow, huge, failing or non-status answer → no table, quietly and in time', async t => {
  const host = outsideAddress();
  if (!host) { t.skip(NO_OUTSIDE); return; }
  const elsewhere = await fakePool(host, (req, res) => { res.writeHead(200, { 'content-type': 'application/json' }); res.end(JSON.stringify(remoteStatus)); });
  const answers = {
    redirect: (req, res) => { res.writeHead(302, { location: `${elsewhere.base}/teamproxy/status` }); res.end(); },
    slow: () => { /* never answers */ },
    huge: (req, res) => { res.writeHead(200, { 'content-type': 'application/json' }); res.end(JSON.stringify({ ...remoteStatus, pad: 'x'.repeat(2 * 1024 * 1024) })); },
    error: (req, res) => { res.writeHead(500); res.end('{"error":"x"}'); },
    garbage: (req, res) => { res.writeHead(200); res.end('<html>'); },
    shape: (req, res) => { res.writeHead(200); res.end('{"pool":"claude","accounts":null}'); },
  };
  const pools = {};
  try {
    for (const [name, answer] of Object.entries(answers)) pools[name] = await fakePool(host, answer);
    const loopback = await fakePool('127.0.0.1', (req, res) => { res.writeHead(200); res.end(JSON.stringify(remoteStatus)); });
    pools.loopback = loopback;
    const cases = [
      ['no key', elsewhere.base, { ANTHROPIC_API_KEY: '' }],
      ['loopback', loopback.base, {}],
      ...Object.keys(answers).map(name => [name, pools[name].base, {}]),
    ];
    for (const [name, base, extra] of cases) {
      const dir = mkdtempSync(join(tmpdir(), 'tp-sl-remote-'));
      const started = Date.now();
      const out = await runStatusLine('{}', remoteEnv(dir, base, extra));
      const took = Date.now() - started;
      assert.equal(out.code, 0, `${name}: ${out.stderr}`);
      assert.equal(out.stdout, 'teamclaude not installed\n', name);
      assert.equal(out.stderr, '', name);
      assert.ok(took < 6000, `${name}: ${took} ms`);
    }
    assert.equal(elsewhere.seen.length, 0, 'no key: nothing asked; a redirect is never followed');
    assert.equal(loopback.seen.length, 0, 'a loopback base is the local pool, already read');
  } finally {
    elsewhere.close();
    for (const p of Object.values(pools)) p.close();
  }
});

test('remote pool: read before a running local pool (mini-m6-3·4: an empty local pool, Claude Code on the remote one); loopback or none keeps the local', async t => {
  if (!outsideAddress()) { t.skip(NO_OUTSIDE); return; }
  let remoteUp = true;
  const remote = await fakePool(outsideAddress(), (req, res) => {
    if (!remoteUp) { res.writeHead(503); res.end(); return; }
    res.writeHead(200); res.end(JSON.stringify(remoteStatus));
  });
  // The local pool with no account, as it stays up on mini-m6-3·4.
  let localAccounts = [];
  const local = await fakePool('127.0.0.1', (req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ currentAccount: localAccounts[0]?.name ?? null, accounts: localAccounts }));
  });
  try {
    const dir = mkdtempSync(join(tmpdir(), 'tp-sl-remote-'));
    writeFileSync(join(dir, 'up.json'), JSON.stringify({ proxy: { port: Number(new URL(local.base).port) } }));
    const env = { ...remoteEnv(dir, remote.base), TEAMCLAUDE_CONFIG: join(dir, 'up.json') };
    const out = await runStatusLine('{}', env);
    assert.equal(out.code, 0, out.stderr);
    assert.ok(out.stdout.split('\n').some(r => /^> 2\. lt-2 /.test(r)), out.stdout);
    assert.equal(remote.seen.length, 1);
    assert.equal(local.seen.length, 0, 'the local pool is not the one Claude Code sends to');
    // The remote not answering: the order before it (local pool, then `teamclaude status --json`).
    remoteUp = false;
    localAccounts = [{ name: 'here', quota: { unified5h: 0.5 } }];
    const fallback = await runStatusLine('{}', env);
    assert.match(fallback.stdout, /> 1\. here /);
    assert.equal(local.seen.length, 1);
    // Claude Code on the local pool (loopback base, or none): the local table, the remote never asked.
    remoteUp = true;
    const asked = remote.seen.length;
    for (const extra of [{ ANTHROPIC_BASE_URL: local.base }, { ANTHROPIC_BASE_URL: '' }]) {
      const mine = await runStatusLine('{}', { ...env, ...extra });
      assert.match(mine.stdout, /> 1\. here /);
    }
    assert.equal(remote.seen.length, asked);
    assert.equal(local.seen.length, 3);
  } finally {
    remote.close();
    local.close();
  }
});

test('remote pool and the cache: a cached table is used only for the same pool; a failed remote waits one cache period', async t => {
  if (!outsideAddress()) { t.skip(NO_OUTSIDE); return; }
  let answer = 200;
  const remote = await fakePool(outsideAddress(), (req, res) => { res.writeHead(answer); res.end(JSON.stringify(remoteStatus)); });
  const local = await fakePool('127.0.0.1', (req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ currentAccount: 'here', accounts: [{ name: 'here', quota: { unified5h: 0.5 } }] }));
  });
  try {
    const dir = mkdtempSync(join(tmpdir(), 'tp-sl-remote-'));
    writeFileSync(join(dir, 'up.json'), JSON.stringify({ proxy: { port: Number(new URL(local.base).port) } }));
    const env = { ...remoteEnv(dir, remote.base), TEAMCLAUDE_CONFIG: join(dir, 'up.json'), TC_SL_CACHE_TTL: '60' };
    assert.match((await runStatusLine('{}', env)).stdout, /> 2\. lt-2 /);
    assert.match((await runStatusLine('{}', env)).stdout, /> 2\. lt-2 /);
    assert.equal(remote.seen.length, 1, 'the second render used the cache');
    // Another session of this user on the local pool: the remote pool's cached table is not its table.
    const mine = await runStatusLine('{}', { ...env, ANTHROPIC_BASE_URL: '' });
    assert.match(mine.stdout, /> 1\. here /);
    assert.equal(local.seen.length, 1);
    // The remote failing: asked once, then left alone for the cache period (each try may cost its deadline).
    const fresh = { ...env, TC_SL_CACHE_FILE: join(dir, 'other-cache.json') };
    answer = 500;
    for (let i = 0; i < 3; i++) assert.match((await runStatusLine('{}', fresh)).stdout, /> 1\. here /);
    assert.equal(remote.seen.length, 2);
  } finally {
    remote.close();
    local.close();
  }
});

test('the whole table: pin, columns, +1 off, row gap, stale rows, colors', () => {
  const two = { currentAccount: 'two@example.com', accounts: [{ name: 'one@example.com', quota: {} }, { name: 'two@example.com', quota: {} }] };
  let rows = lines(two, { session: { model: { display_name: 'Fable 5' } }, env: { ...plainEnv, TEAMCLAUDE_STATUSLINE_INDEX: '1' } });
  assert.equal(rows[0], 'Fable 5');
  assert.match(rows[1], /^\s+FLEET/);
  assert.ok(rows[2].startsWith('> 1. one@example.c'));
  assert.ok(rows[3].startsWith('  2. two@example.c'));
  assert.equal(new Set(rows.slice(1).map(r => r.indexOf('Ses'))).size, 1);
  rows = lines({ currentAccount: 'one@example.com', accounts: [
    { name: 'one@example.com', quota: {} }, { name: 'two@example.com', quota: {} }, { name: 'off@example.com', disabled: true, quota: {} },
  ] });
  assert.match(rows[0], /\+1 off/);
  assert.equal(new Set(rows.map(r => r.indexOf('Ses'))).size, 1);
  // Row gap: a BRAILLE PATTERN BLANK spacer (non-whitespace, invisible) between rows.
  rows = lines({ currentAccount: 'one@example.com', accounts: two.accounts },
    { session: { model: { display_name: 'Fable 5' } }, env: { ...plainEnv, TC_SL_ROW_GAP: '1' } });
  assert.deepEqual([rows[0], rows[1], rows[3], rows[5], rows.length], ['Fable 5', '⠀', '⠀', '⠀', 7]);
  assert.ok(rows[4].startsWith('> 1. one@example.c') && rows[6].startsWith('  2. two@example.c'));
  // Stale numbers: same columns, the age at the end.
  const gauge = { unified5h: 0.26, unified5hReset: now + 120_000, unified7d: 0.5 };
  const [fleet, one, second] = lines({ currentAccount: 'one@example.com', accounts: [
    { name: 'one@example.com', quotaStale: false, quota: { ...gauge, updatedAt: now } },
    { name: 'two@example.com', quotaStale: true, quota: { ...gauge, updatedAt: now - 7_500_000 } },
  ] });
  assert.ok(!one.includes('ago') && second.endsWith(' 2h ago'), second);
  assert.equal(one.indexOf('Ses'), second.indexOf('Ses'));
  assert.equal(`${one.slice(one.indexOf('Ses')).trimEnd()} 2h ago`, second.slice(second.indexOf('Ses')));
  assert.equal(new Set([fleet, one, second].map(R.visibleLen)).size, 1);
  // Row backgrounds: cycled, every reset re-arms the row color, rows padded to one width; "-" leaves a row bare.
  const env = { TC_SL_ROW_GAP: '1', TC_SL_ROW_BG: '48;5;236,-' };
  rows = lines({ currentAccount: 'one@example.com', accounts: [
    { name: 'one@example.com', quota: { unified5h: 0.5 }, profile: { subscriptionCreatedAt: '2025-01-01T00:00:00Z' } },
    { name: 'two@example.com', quota: {} }, { name: 'three@example.com', quota: {} },
  ] }, { session: { model: { display_name: 'Fable 5' } }, env });
  const BG = '\x1b[48;5;236m';
  assert.ok(!rows[0].startsWith(BG));
  assert.equal(rows[1], '\x1b[2m⠀\x1b[0m');
  const [f, a, b, c] = [rows[2], rows[4], rows[6], rows[8]];
  assert.ok(f.startsWith(BG) && f.endsWith('\x1b[0m'));
  assert.ok(!a.startsWith(BG) && b.startsWith(BG) && !c.startsWith(BG));
  const inner = f.slice(BG.length, -'\x1b[0m'.length);
  assert.ok(!inner.replaceAll(`\x1b[0m${BG}`, '').includes('\x1b[0m'));
  assert.equal(new Set([f, a, b, c].map(R.visibleLen)).size, 1);
  assert.equal(R.trackCode('\x1b[48;5;236m'), '48;5;239');
  assert.equal(R.trackCode('\x1b[48;5;254m'), '48;5;255');
  assert.equal(R.trackCode(''), '100');
  assert.equal(R.trackCode('\x1b[44m'), '100');
  assert.ok(f.includes('\x1b[48;5;239;37m') && !f.includes('\x1b[100;37m'));
  assert.ok(a.includes('\x1b[100;37m') && !a.includes('\x1b[48;5;239;37m'));
  // A stale gauge keeps its label and width but drops the colored fill.
  const fresh = text({ accounts: [{ name: 'x', quota: { unified5h: 0.5 } }] }, { env: {} });
  const grayed = text({ accounts: [{ name: 'x', quotaStale: true, quota: { unified5h: 0.5, updatedAt: now - 7_500_000 } }] }, { env: {} });
  assert.ok(fresh.includes('\x1b[42;97m') && !grayed.includes('\x1b[42;97m') && grayed.includes('50%'));
});

test('an old Python install, then `<pool> update`: settings run the Node wrapper and it draws the table', async () => {
  const { spawnSync } = await import('node:child_process');
  const { mkdirSync } = await import('node:fs');
  const { syncStatusline } = await import('../src/update.js');
  const root = mkdtempSync(join(tmpdir(), 'tp-sl-update-'));
  const repo = join(root, 'repo');
  const git = (...args) => {
    const r = spawnSync('git', ['-C', repo, ...args], { encoding: 'utf8' });
    assert.equal(r.status, 0, r.stderr);
    return r.stdout.trim();
  };
  mkdirSync(join(repo, 'statusline'), { recursive: true });
  mkdirSync(join(repo, 'src/hud'), { recursive: true });
  git('init', '-q', '-b', 'main');
  git('config', 'user.email', 'test@example.invalid'); git('config', 'user.name', 'test');
  const old = { 'statusline-wrapper.py': '#!/bin/sh\necho OLD WRAPPER\n', 'statusline-teamclaude.py': '#!/bin/sh\necho OLD\n' };
  for (const [name, body] of Object.entries(old)) writeFileSync(join(repo, 'statusline', name), body);
  git('add', '-A'); git('commit', '-qm', 'python era');
  git('rm', '-q', 'statusline/statusline-wrapper.py', 'statusline/statusline-teamclaude.py');
  mkdirSync(join(repo, 'statusline'), { recursive: true });
  // This checkout's real Node files.
  for (const path of ['src/hud/render.js', 'statusline/statusline-teamclaude.mjs', 'statusline/statusline-wrapper.mjs',
    'statusline/teamclaude-selector.sh', 'statusline/statusline-autoupdate.sh']) writeFileSync(join(repo, path), readFileSync(join(ROOT, path)));
  git('add', '-A'); git('commit', '-qm', 'node');
  const commit = git('rev-parse', 'HEAD');
  git('update-ref', 'refs/remotes/origin/main', commit);
  const dir = join(root, 'claude');
  mkdirSync(dir);
  for (const [name, body] of Object.entries(old)) { writeFileSync(join(dir, name), body); chmodSync(join(dir, name), 0o755); }
  writeFileSync(join(dir, 'settings.json'), JSON.stringify({ statusLine: { type: 'command', command: join(dir, 'statusline-wrapper.py'), refreshInterval: 30 } }));
  const said = [];
  const before = process.env.CLAUDE_DIR;
  process.env.CLAUDE_DIR = dir;
  let result;
  try {
    result = syncStatusline({ gitDir: repo, commit, dryRun: false, say: line => said.push(line) });
  } finally {
    if (before === undefined) delete process.env.CLAUDE_DIR; else process.env.CLAUDE_DIR = before;
  }
  assert.equal(result.result, 'updated', said.join('\n'));
  assert.equal(result.settings, 'switched');
  const command = JSON.parse(readFileSync(join(dir, 'settings.json'), 'utf8')).statusLine.command;
  assert.ok(command.endsWith('statusline-wrapper.mjs'), command);
  // Draw through the registered command: the proxy is down, `teamclaude status --json` answers.
  const bin = join(root, 'bin');
  mkdirSync(bin);
  writeFileSync(join(bin, 'teamclaude'), '#!/bin/sh\necho \'{"accounts":[{"name":"one"},{"name":"two"}],"currentAccount":"two"}\'\n');
  chmodSync(join(bin, 'teamclaude'), 0o755);
  writeFileSync(join(root, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
  const drawn = spawnSync('/bin/sh', ['-c', command], { input: '{"model":{"display_name":"Opus 5.5"}}', encoding: 'utf8',
    env: { PATH: `${bin}:/usr/bin:/bin`, HOME: root, NO_COLOR: '1', TEAMCLAUDE_CONFIG: join(root, 'down.json'),
      TC_SL_CACHE_FILE: join(root, 'cache.json') } });
  assert.equal(drawn.status, 0, drawn.stderr);
  const rows = drawn.stdout.trimEnd().split('\n');
  assert.equal(rows[0], 'Opus 5.5');
  assert.match(rows[1], /^ {5}FLEET/);
  assert.match(rows[3], /^> 2\. two /);
  assert.ok(!drawn.stdout.includes('OLD'));
});

test('wrapper: the command\'s program (or the script after node) under shell quoting', () => {
  assert.deepEqual(shellWords(`'/a b/node' "/x/statusline-wrapper.mjs" --flag`), ['/a b/node', '/x/statusline-wrapper.mjs']);
  assert.deepEqual(shellWords(`/x/it\\ s.py`), ['/x/it s.py']);
  assert.equal(shellWords(`'broken`), null);
  assert.equal(commandScript(`'/usr/local/bin/node' '/h/.claude/statusline-wrapper.mjs'`), '/h/.claude/statusline-wrapper.mjs');
  assert.equal(commandScript('/h/.claude/statusline-wrapper.py'), '/h/.claude/statusline-wrapper.py');
  assert.equal(commandScript('echo hi'), 'echo');
  assert.equal(commandScript(''), null);
});

test('wrapper: the preserved status line runs through the platform shell (cmd.exe on Windows), with the session JSON and the mark', async () => {
  // Node's `shell: true` is /bin/sh -c <command> here (the same call as before) and cmd.exe /d /s /c on Windows, where
  // a hard-coded /bin/sh does not exist (chw2372, 2026-11-30).
  const source = readFileSync(join(ROOT, 'statusline/statusline-wrapper.mjs'), 'utf8');
  assert.match(source, /spawnSync\(command, \{\s*shell[,:]/);
  assert.doesNotMatch(source, /['"]\/bin\/sh['"]|process\.platform/);
  const dir = mkdtempSync(join(tmpdir(), 'tp-sl-wrap-'));
  for (const [from, to] of [['statusline/statusline-wrapper.mjs', 'statusline-wrapper.mjs'],
    ['statusline/statusline-teamclaude.mjs', 'statusline-teamclaude.mjs'], ['src/hud/render.js', 'teamclaude-render.mjs']]) {
    writeFileSync(join(dir, to), readFileSync(join(ROOT, from)));
  }
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), JSON.stringify({ previousStatusLine: { type: 'command',
    command: `printf 'got:'; cat; printf ' mark=%s\\n\\n' "$TEAMCLAUDE_STATUSLINE_WRAPPED"; exit 3` } }));
  writeFileSync(join(dir, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
  const out = await runStatusLine('{"model":{"display_name":"Fable 5"}}', { TEAMCLAUDE_CONFIG: join(dir, 'down.json'),
    TC_SL_CACHE_FILE: join(dir, 'c.json'), PATH: '/usr/bin:/bin' }, join(dir, 'statusline-wrapper.mjs'));
  assert.equal(out.code, 0, out.stderr);
  assert.equal(out.stdout, 'got:{"model":{"display_name":"Fable 5"}} mark=1\nFable 5 │ teamclaude not installed\n');

  // A shell recorded as data (scripts/install-win.mjs writes Git Bash's path: Claude Code runs status lines with Git
  // Bash on Windows, so the earlier command is bash syntax — audit atp9v60 #2) runs the command as `<shell> -c`.
  const shell = join(dir, 'fake-shell');
  writeFileSync(shell, '#!/bin/sh\nprintf "shell %s [%s]\\n" "$1" "$2"\n');
  chmodSync(shell, 0o755);
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), JSON.stringify({ previousStatusLine: { type: 'command',
    command: 'echo ~/x' }, previousStatusLineShell: shell }));
  const viaShell = await runStatusLine('{}', { TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_FILE: join(dir, 'c.json'),
    PATH: '/usr/bin:/bin' }, join(dir, 'statusline-wrapper.mjs'));
  assert.equal(viaShell.stdout, 'shell -c [echo ~/x]\nteamclaude not installed\n', viaShell.stderr);
});

test('wrapper: the preserved status line first, ours once even when the preserved one reaches the wrapper again', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-sl-wrap-'));
  // An installed copy: the three Node files side by side, the renderer under its installed name.
  for (const [from, to] of [['statusline/statusline-wrapper.mjs', 'statusline-wrapper.mjs'],
    ['statusline/statusline-teamclaude.mjs', 'statusline-teamclaude.mjs'], ['src/hud/render.js', 'teamclaude-render.mjs']]) {
    writeFileSync(join(dir, to), readFileSync(join(ROOT, from)));
    chmodSync(join(dir, to), 0o755);
  }
  const link = join(dir, 'link.mjs');
  symlinkSync(join(dir, 'statusline-wrapper.mjs'), link);
  const count = join(dir, 'count');
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), JSON.stringify({ previousStatusLine: { type: 'command',
    command: `printf x >> '${count}'; echo ORCA; [ $(wc -c < '${count}') -le 5 ] && exec '${process.execPath}' '${link}'` } }));
  writeFileSync(join(dir, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
  const out = await runStatusLine('{"model":{"display_name":"Fable 5"}}', {
    TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_FILE: join(dir, 'c.json'), PATH: '/usr/bin:/bin' },
  join(dir, 'statusline-wrapper.mjs'));
  assert.equal(out.code, 0, out.stderr);
  assert.equal(readFileSync(count, 'utf8'), 'x', 'the preserved command ran once');
  assert.equal(out.stdout, 'ORCA\nFable 5 │ teamclaude not installed\n');
  // Our own wrapper saved as "previous" (any spelling, node in front) is never run.
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), JSON.stringify({ previousStatusLine: { type: 'command',
    command: `'${process.execPath}' '${link}'` }, autoUpdate: false }));
  const again = await runStatusLine('{}', { TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_FILE: join(dir, 'c.json'),
    PATH: '/usr/bin:/bin' }, join(dir, 'statusline-wrapper.mjs'));
  assert.equal(again.stdout, 'teamclaude not installed\n');
  assert.equal(existsSync(join(dir, 'teamclaude-statusline-update-stamp')), false);
  // Our part broken (the renderer gone): the preserved status line still prints.
  writeFileSync(join(dir, 'teamclaude-statusline-config.json'), JSON.stringify({ previousStatusLine: { type: 'command', command: 'echo ORCA' } }));
  const { unlinkSync } = await import('node:fs');
  unlinkSync(join(dir, 'teamclaude-render.mjs'));
  const broken = await runStatusLine('{}', { TEAMCLAUDE_CONFIG: join(dir, 'down.json'), TC_SL_CACHE_FILE: join(dir, 'c.json'),
    PATH: '/usr/bin:/bin' }, join(dir, 'statusline-wrapper.mjs'));
  assert.equal(broken.stdout, 'ORCA\n', broken.stderr);
});
