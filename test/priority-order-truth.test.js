// tp-priority-order-truth (2026-11-23): the order every screen shows is the
// order selection really uses — explicit priority, then autoCompare — and
// tied priorities show the same badge number.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { AccountManager } from '../src/account-manager.js';
import { TUI } from '../src/tui.js';
import { buildTeamproxyStatus, parsePriority, applyAccountAction, tiedWith, HUD_HTML } from '../src/remote.js';
import { accountViews } from '../src/app-json.js';
import { sameAccounts } from '../src/update.js';
import { formatRemoteStatus } from '../src/remote-client.js';
import { spawnSync } from 'node:child_process';
import { mkdtemp, readFile, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ENTRY = fileURLToPath(new URL('../src/index.js', import.meta.url));

const H = 3600_000;
const oauth = (name, priority, weeklyInH, weekly = 0.3) => ({
  name, type: 'oauth', accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H, priority,
  _q: { unified7d: weekly, unified7dReset: Date.now() + weeklyInH * H, unified5h: 0.1, unified5hReset: Date.now() + 2 * H },
});

// The 11-23 Mac fleet: three accounts on priority 1 whose weekly resets differ
// (array order lt-2, lt-5, lt-6 but lt-6 renews first), then 2, 50, 99.
function fleet() {
  const defs = [
    oauth('lt-2', 1, 40), oauth('lt-5', 1, 140), oauth('lt-6', 1, 11),
    oauth('lt-1', 2, 20), oauth('lt-4', 50, 30), oauth('lt-3', 99, 5),
  ];
  const am = new AccountManager(defs.map(({ _q, ...a }) => a), 0.98, 0, 5);
  defs.forEach((d, i) => Object.assign(am.accounts[i].quota, d._q));
  return am;
}

function tuiFor(am) {
  const config = { accounts: am.accounts.map(a => ({ name: a.name, priority: a.priority })) };
  return new TUI({ accountManager: am, config, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
}

/** The order _selectBest really picks: best first, then excluding it, and so on. */
function pickOrder(am) {
  const exclude = new Set();
  const out = [];
  for (let a; (a = am._selectBest(exclude));) { out.push(a.name); exclude.add(a); }
  return out;
}

test('dashboard order equals the order _selectBest picks; tied priorities share a badge', () => {
  const am = fleet();
  const tui = tuiFor(am);
  const real = pickOrder(am);
  assert.deepEqual(real, ['lt-6', 'lt-2', 'lt-5', 'lt-1', 'lt-4', 'lt-3']);
  assert.deepEqual(tui._displayList().map(a => a.name), real);
  assert.deepEqual(tui._displayList().map(a => tui._rankOf(a)), [1, 1, 1, 2, 3, 4]);
});

test('status snapshot, phone JSON and status --json keep config order; order/rank say where each stands', () => {
  const am = fleet();
  const real = pickOrder(am);
  const configOrder = ['lt-2', 'lt-5', 'lt-6', 'lt-1', 'lt-4', 'lt-3'];
  const snap = am.getStatus({ includeIdentity: true });
  // Every machine-read array keeps config order (= account number); `order` is the selection order.
  assert.deepEqual(snap.accounts.map(a => a.name), configOrder);
  assert.deepEqual([...snap.accounts].sort((a, b) => a.order - b.order).map(a => a.name), real);
  assert.deepEqual(snap.accounts.map(a => a.rank), [1, 1, 1, 2, 3, 4]);

  const phone = buildTeamproxyStatus(snap, { pool: 'claude' });
  assert.deepEqual(phone.accounts.map(a => a.name), configOrder);
  assert.deepEqual(phone.accounts.map(a => a.n), [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(phone.accounts.map(a => a.order), [2, 3, 1, 4, 5, 6]);
  assert.deepEqual(phone.accounts.map(a => a.rank), [1, 1, 1, 2, 3, 4]);

  const config = { accounts: am.accounts.map(a => ({ name: a.name, type: 'oauth', priority: a.priority })) };
  const views = accountViews(config.accounts, snap);
  assert.deepEqual(views.map(v => v.name), configOrder);
  assert.deepEqual(views.map(v => v.n), [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(views.map(v => v.order), [2, 3, 1, 4, 5, 6]);
  assert.deepEqual(views.map(v => v.rank), [1, 1, 1, 2, 3, 4]);

  // The check every installed (old) updater runs after a restart — d8c7676 restartAndVerify, verbatim.
  const accountSnapshot = cfg => (cfg.accounts ?? []).map(a => [a.name, a.enabled !== false]);
  const status = { accounts: views };
  assert.equal(JSON.stringify(status.accounts.map(a => [a.name, a.enabled !== false])), JSON.stringify(accountSnapshot(config)));
});

test('updater check: same accounts and enabled flags in any order pass; a missing account or flag fails', () => {
  const before = [['a', true], ['b', false], ['c', true]];
  const shuffled = [{ name: 'c' }, { name: 'a', enabled: true }, { name: 'b', enabled: false }];
  assert.equal(sameAccounts(shuffled, before), true);
  assert.equal(sameAccounts(shuffled.slice(1), before), false);
  assert.equal(sameAccounts([{ name: 'c' }, { name: 'a' }, { name: 'b' }], before), false);
  assert.equal(sameAccounts([], []), true);
  assert.equal(sameAccounts(undefined, before), false);
});

test('screens built from the config-ordered arrays still draw selection order, numbered by n', () => {
  const am = fleet();
  const real = pickOrder(am);
  const phone = buildTeamproxyStatus(am.getStatus({ includeIdentity: true }), { pool: 'claude' });
  const rows = formatRemoteStatus(phone, 'https://x').split('\n').slice(2, 8);
  assert.deepEqual(rows.map(r => r.trim().replace(/^\*\s*/, '').split(/\s+/).slice(0, 2)),
    real.map(name => [String(phone.accounts.find(a => a.name === name).n), name]));
  // The phone page sorts a copy by `order` (then n) before drawing.
  assert.match(HUD_HTML, /d\.accounts\.slice\(\)\.sort\(byOrder\)\.forEach/);
});

test('an account at the switch threshold does not read "active"', () => {
  const am = fleet();
  am.accounts[0].quota.unified7d = 0.98; // lt-2: weekly 98%
  const tui = tuiFor(am);
  const row = tui._renderAcct(am.accounts[0], 0, 10, true, true);
  assert.doesNotMatch(row, /active/);
  assert.match(row, /limit/);
  assert.match(tui._renderAcct(am.accounts[1], 1, 10, true, true), /active/);
  assert.equal(am.getStatus().accounts[0].usable, false);
  assert.ok(!pickOrder(am).includes('lt-2'));
});

test('isUsableView (read only, what the dashboard paints) answers like _isUsableNow', () => {
  const past = Date.now() - 1000;
  const cases = {
    fresh: () => {},
    weekly98: q => { q.unified7d = 0.98; },
    session99: q => { q.unified5h = 0.99; },
    session99NoWindow: (q) => { q.unified5h = 0.99; q.sessionWindowStated = false; },
    weekly99PastReset: q => { q.unified7d = 0.99; q.unified7dReset = past; },
    session99PastReset: q => { q.unified5h = 0.99; q.unified5hReset = past; },
    tokens: q => { q.tokensLimit = 100; q.tokensRemaining = 1; q.tokensReset = new Date(Date.now() + H).toISOString(); },
    tokensPast: q => { q.tokensLimit = 100; q.tokensRemaining = 1; q.tokensReset = new Date(past).toISOString(); },
    throttled: (q, a) => { a.rateLimitedUntil = Date.now() + H; },
    disabled: (q, a) => { a.enabled = false; },
    error: (q, a) => { a.status = 'error'; },
    cooling: (q, a) => { a.capacityCooldown = new Map([['m', Date.now() + H]]); },
  };
  for (const [label, set] of Object.entries(cases)) {
    const am = fleet();
    const a = am.accounts[0];
    set(a.quota, a);
    const before = structuredClone(a.quota);
    const view = am.isUsableView(a);
    assert.deepEqual(a.quota, before, `${label}: the view changes nothing`);
    assert.equal(view, am._isUsableNow(a), label);
  }
});

test('priority top puts the account before every other; tiedWith names the accounts sharing a value', () => {
  assert.deepEqual(parsePriority('top'), { top: true });
  const cfg = fleet().accounts.map(a => ({ name: a.name, priority: a.priority }));
  const lt5 = cfg.find(a => a.name === 'lt-5');
  assert.deepEqual(tiedWith(cfg, lt5), ['lt-2', 'lt-6']);
  applyAccountAction(lt5, 'priority', parsePriority('top'), cfg);
  assert.equal(lt5.priority, 0);
  assert.deepEqual(tiedWith(cfg, lt5), []);

  const am = fleet();
  am.setPriority('lt-5', 0);
  assert.equal(am._selectBest().name, 'lt-5');
  // No other account ranked: top is 0.
  const solo = [{ name: 'a' }, { name: 'b' }];
  applyAccountAction(solo[1], 'priority', { top: true }, solo);
  assert.equal(solo[1].priority, 0);
  // Its own value does not count against itself.
  const self = [{ name: 'a', priority: -3 }, { name: 'b', priority: 4 }];
  applyAccountAction(self[0], 'priority', { top: true }, self);
  assert.equal(self[0].priority, 3);
});

test('CLI priority: a shared value prints the tie line; top goes ahead of everyone', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tp-priority-cli-'));
  const configPath = join(dir, 'config.json');
  await writeFile(configPath, JSON.stringify({ proxy: { port: 1 }, accounts: [
    { name: 'a', type: 'apikey', apiKey: 'k1', priority: 1 },
    { name: 'b', type: 'apikey', apiKey: 'k2' },
  ] }), { mode: 0o600 });
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  delete env.TEAMCLAUDE_SESSION_SUPERVISED;
  const cli = (...argv) => spawnSync(process.execPath, [ENTRY, ...argv], { env, encoding: 'utf8' });
  const tied = cli('priority', 'b', '1');
  assert.equal(tied.status, 0, tied.stderr);
  assert.match(tied.stdout, /"a"과 같은 순번 — 그 안에서는 주간 리셋 빠른 순/);
  const top = cli('priority', 'b', 'top');
  assert.equal(top.status, 0, top.stderr);
  assert.match(top.stdout, /Set priority of "b" to 0 .*ahead of every other account/);
  assert.doesNotMatch(top.stdout, /같은 순번/);
  assert.deepEqual(JSON.parse(await readFile(configPath, 'utf8')).accounts.map(a => a.priority), [1, 0]);
});

test('phone page: "이 계정 쓰기" is the manual switchover (no priority edit) and the badge shows the rank', () => {
  // tp-manual-switch (2026-11-29): the button that sent priority top now means "use this account now".
  assert.match(HUD_HTML, /이 계정 쓰기/);
  assert.match(HUD_HTML, /'\/use'/);
  assert.doesNotMatch(HUD_HTML, /priority:'top'|맨 앞으로/);
  assert.match(HUD_HTML, /순번 #/);
  assert.doesNotMatch(HUD_HTML, /우선 1/);
});

// ── add 6: a connection pinned behind the primary moves to it, once ─────────

/** Two measured accounts A (index 0) and B; identical quota unless changed. */
function pair(cap = 3) {
  const defs = [oauth('A', null, 50), oauth('B', null, 50)];
  const am = new AccountManager(defs.map(({ _q, ...a }) => a), 0.98, 0, cap);
  defs.forEach((d, i) => Object.assign(am.accounts[i].quota, d._q));
  return am;
}
const take = async (am, key, model = null, exclude = null) => {
  const a = await am.acquireAccount(exclude, 0, null, key, model);
  am.releaseAccount(a);
  return a.name;
};

test('affinity: a home strictly behind the primary moves to it and the home is rewritten', async () => {
  const am = pair();
  const [A, B] = am.accounts;
  am.currentIndex = 1;
  const key = {};
  assert.equal(await take(am, key), 'B');
  am.setPriority(A, 0);                         // A now ahead: the primary moves to A
  assert.equal(am.currentIndex, 0);
  assert.equal(await take(am, key), 'A', 'the pinned connection follows the primary');
  assert.equal(am._affinity.get(key), A, 'home rewritten');
  am.setPriority(A, null);                      // tie again: the home stays where it is now
  am.currentIndex = 1;
  assert.equal(await take(am, key), 'A');
  assert.equal(B.inflight + A.inflight, 0);
});

test('affinity: a tie, a full primary, a primary that cannot serve the model, or an excluded one keep the home', async () => {
  const am = pair(1);
  const [A, B] = am.accounts;
  am.currentIndex = 1;
  const key = {};
  assert.equal(await take(am, key), 'B');
  am.currentIndex = 0;                          // primary A, tied with B
  assert.equal(await take(am, key), 'B', 'tie: home kept');

  am.setPriority(A, 0);                         // A strictly ahead from here on
  const busy = await am.acquireAccount(null, 0, null, {});   // fills A's only slot
  assert.equal(busy, A);
  assert.equal(await take(am, key), 'B', 'primary full: home kept');
  am.releaseAccount(busy);
  assert.equal(am._affinity.get(key), B, 'and not rewritten');

  am.markModelUnsupported(0, 'claude-mythos-5-2', H);
  assert.equal(await take(am, key, 'claude-mythos-5-2'), 'B', 'primary cannot serve the model: home kept');
  assert.equal(am._affinity.get(key), B);
  assert.equal(await take(am, key, null, new Set([A])), 'B', 'primary excluded: home kept');
  assert.equal(am._affinity.get(key), B);
});

test('affinity: while the primary stays put, 100 requests move a pinned connection once', async () => {
  const am = pair();
  am.currentIndex = 1;
  const key = {};
  await take(am, key);
  am.setPriority(am.accounts[0], 0);
  const seen = [];
  for (let i = 0; i < 100; i++) seen.push(await take(am, key));
  assert.equal(seen.filter((n, i) => i > 0 && n !== seen[i - 1]).length + (seen[0] !== 'B' ? 1 : 0), 1);
  assert.ok(seen.every(n => n === 'A'));
});

test('affinity: agy moves to a strictly ahead primary like Claude; grok and cursor keep their home', async () => {
  const agy = new AccountManager([
    { name: 'A', type: 'oauth', provider: 'agy', accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H },
    { name: 'B', type: 'oauth', provider: 'agy', accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H },
  ], 0.98, 0, 3);
  agy.currentIndex = 1;
  const agyKey = {};
  assert.equal(await take(agy, agyKey), 'B', 'agy initial home');
  agy.setPriority(agy.accounts[0], 0);
  assert.equal(agy.currentIndex, 0, 'agy primary');
  assert.equal(await take(agy, agyKey), 'A', 'agy: moves to strictly ahead primary');
  assert.equal(agy._affinity.get(agyKey), agy.accounts[0], 'agy: home rewritten');

  for (const provider of ['grok', 'cursor']) {
    const am = new AccountManager([
      { name: 'A', type: 'oauth', provider, accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H },
      { name: 'B', type: 'oauth', provider, accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H },
    ], 0.98, 0, 3);
    am.currentIndex = 1;
    const key = {};
    assert.equal(await take(am, key), 'B', provider);
    am.setPriority(am.accounts[0], 0);
    assert.equal(am.currentIndex, 0, provider);
    assert.equal(await take(am, key), 'B', `${provider}: the home is kept`);
  }
});

test('affinity: sessionAffinity off and warm-up are unchanged (no key → plain selection)', async () => {
  const am = pair();
  am.currentIndex = 1;
  am.setPriority(am.accounts[0], 0);
  assert.equal(await take(am, null), 'A');
});

// ── add 7: a model-only problem does not move the pool's primary ────────────

test('a primary that cannot serve one model keeps the pool primary; only that model goes elsewhere', async () => {
  const am = pair();
  am.currentIndex = 0;
  am.markModelUnsupported(0, 'claude-mythos-5-2', H);
  assert.equal(await take(am, {}, 'claude-mythos-5-2'), 'B', 'the model request goes elsewhere');
  assert.equal(am.currentIndex, 0, 'the primary did not move');
  assert.equal(await take(am, {}, 'claude-opus-5-5'), 'A');
  assert.equal(await take(am, {}), 'A');
  // Unusable for every model: the primary moves as before.
  am.setEnabled(am.accounts[0], false);
  assert.equal(await take(am, {}, 'claude-opus-5-5'), 'B');
  assert.equal(am.currentIndex, 1);
});

test('no priorities, or distinct ones: order unchanged (auto drain order / priority order)', () => {
  const am = fleet();
  for (const a of am.accounts) am.setPriority(a, null);
  const tui = tuiFor(am);
  assert.deepEqual(tui._displayList().map(a => a.name), ['lt-3', 'lt-6', 'lt-1', 'lt-4', 'lt-2', 'lt-5']);
  assert.deepEqual(tui._displayList().map(a => a.name), pickOrder(am));
  assert.ok(tui._displayList().every(a => tui._rankOf(a) == null));
  am.accounts.forEach((a, i) => am.setPriority(a, 10 - i));
  assert.deepEqual(tui._displayList().map(a => a.name), ['lt-3', 'lt-4', 'lt-1', 'lt-6', 'lt-5', 'lt-2']);
  assert.deepEqual(tui._displayList().map(a => tui._rankOf(a)), [1, 2, 3, 4, 5, 6]);
});

// ── cross-leftovers 9: pools without the re-evaluation timer honor the configured priority at start ──

const pooled = (provider, defs) => new AccountManager(defs.map(([name, priority]) => ({
  name, type: 'oauth', provider, accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 10 * H, priority,
})), 0.98, 0, 3);

test('reevalIntervalMs 0 (agy, grok, cursor): the first pick is the configured priority account, the one order 1 shows', () => {
  for (const provider of ['agy', 'grok', 'cursor']) {
    const am = pooled(provider, [['a', null], ['b', 0]]);
    am.applyStartupPriority();
    assert.equal(am.getActiveAccount().name, 'b', provider);
    assert.equal(am.selectionOrder()[0].name, 'b', `${provider}: the screen's order 1 is the pick`);

    // A restored primary (snapshot) that a lower priority value outranks moves too.
    const restored = pooled(provider, [['a', 5], ['b', 1]]);
    restored.currentIndex = 0;
    restored.applyStartupPriority();
    assert.equal(restored.getActiveAccount().name, 'b', provider);
  }
});

test('start-up priority keeps a restored primary that no priority value outranks (server-side session state stays)', () => {
  for (const provider of ['agy', 'grok', 'cursor']) {
    const tie = pooled(provider, [['a', 0], ['b', 0]]);
    tie.currentIndex = 1;
    tie.applyStartupPriority();
    assert.equal(tie.getActiveAccount().name, 'b', `${provider}: a tie keeps the restored account`);

    const none = pooled(provider, [['a', null], ['b', null]]);
    none.currentIndex = 1;
    none.applyStartupPriority();
    assert.equal(none.getActiveAccount().name, 'b', `${provider}: no priority keeps the restored account`);

    // The priority account cannot serve: the restored primary stays.
    const off = pooled(provider, [['a', null], ['b', 0]]);
    off.setEnabled(off.accounts[1], false);
    off.currentIndex = 0;
    off.applyStartupPriority();
    assert.equal(off.getActiveAccount().name, 'a', provider);
  }
});

// ── cross-leftovers 15: the grok/cursor meters mirrored into unified5h are display only ──

test('grok and cursor meters do not order selection; the screen order follows the same comparator', () => {
  const grok = pooled('grok', [['a', null], ['b', null]]);
  grok.updateQuota(grok.accounts[0], new Headers({ 'x-ratelimit-limit-requests': '100', 'x-ratelimit-remaining-requests': '10' }));
  grok.updateQuota(grok.accounts[1], new Headers({ 'x-ratelimit-limit-requests': '100', 'x-ratelimit-remaining-requests': '90' }));
  assert.ok(grok.accounts[0].quota.unified5h > grok.accounts[1].quota.unified5h, 'the meters are there for display');
  assert.deepEqual(grok.selectionOrder().map(a => a.name), ['a', 'b'], 'config order, not the meter');
  // A full tie: _selectBest round-robins from the current account as for any tie, the meter plays no part.
  grok.currentIndex = 1;
  assert.equal(grok._selectBest().name, 'a', 'the high-meter account is not pushed back');

  const cursor = pooled('cursor', [['a', null], ['b', null]]);
  cursor.updateCursorUsage(cursor.accounts[0], { utilization: 0.9, cycleEnd: Date.now() + 20 * 24 * H });
  cursor.updateCursorUsage(cursor.accounts[1], { utilization: 0.1, cycleEnd: Date.now() + 2 * 24 * H });
  assert.deepEqual(cursor.selectionOrder().map(a => a.name), ['a', 'b'], 'config order, not the cycle or the meter');
  cursor.currentIndex = 1;
  assert.equal(cursor._selectBest().name, 'a');
  const tui = tuiFor(cursor);
  assert.deepEqual(tui._displayList().map(a => a.name), ['a', 'b']);
  // An explicit priority still orders them.
  cursor.setPriority(cursor.accounts[1], 0);
  assert.deepEqual(cursor.selectionOrder().map(a => a.name), ['b', 'a']);
});
