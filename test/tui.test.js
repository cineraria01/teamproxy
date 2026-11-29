import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { AccountManager } from '../src/account-manager.js';
import { TUI, displayWidth, fitLine, applyTuiAccountMutation } from '../src/tui.js';

const maxFixture = (name, overrides = {}) => ({
  name,
  type: 'oauth',
  accessToken: 't',
  refreshToken: 'r',
  expiresAt: Date.now() + 3600_000,
  ...overrides,
});
const apiFixture = (name, overrides = {}) => ({
  name,
  type: 'apikey',
  apiKey: 'k',
  ...overrides,
});

test('CJK display width counts Korean as two terminal columns', () => {
  assert.equal(displayWidth('재인증 필요 [r]'), 15);
});

test('80-column footer with Korean reauthentication text never wraps quit', () => {
  const am = new AccountManager([{ name: 'a0', type: 'oauth', provider: 'codex', accessToken: 't', refreshToken: 'r', expiresAt: Date.now() + 3600_000 }], 0.98, 0, 5);
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
  am.accounts[0].status = 'error';
  am.accounts[0].errorReason = 'auth-revoked';
  const footer = tui._renderFooter();
  assert.ok(displayWidth(footer) <= 80);
  assert.match(footer, /q.*uit/);
  assert.match(fitLine(footer, 80), /q.*uit/);
});

// Build a TUI wired to a real AccountManager + a config copy, without start()
// (start() is what touches stdin/stdout — the constructor just sets fields). A
// mock saveConfig records that a persist happened.
function makeTUI(names = ['a0', 'a1', 'a2']) {
  const accts = names.map(n => ({ name: n, type: 'apikey', apiKey: n }));
  const am = new AccountManager(accts.map(a => ({ ...a })), 0.98, 0, 5);
  const config = { accounts: accts.map(a => ({ ...a })) };
  let saves = 0;
  const mutations = [];
  const tui = new TUI({
    accountManager: am,
    config,
    saveConfig: async (_snapshot, mutation) => { saves++; mutations.push(mutation); },
    syncAccounts: async () => 0,
    onQuit: () => {},
  });
  return { tui, am, config, saves: () => saves, mutations };
}

// ── normal-mode cursor: ↑/↓ select, action keys act on the selection ─────────

test('normal mode: ↑/↓ move a selection cursor over the accounts (clamped at ends)', () => {
  const { tui } = makeTUI(['a0', 'a1', 'a2']);
  tui.mode = 'normal'; tui.selIdx = 0;
  tui._keyNormal('down'); assert.equal(tui.selIdx, 1);
  tui._keyNormal('down'); assert.equal(tui.selIdx, 2);
  tui._keyNormal('down'); assert.equal(tui.selIdx, 2, 'clamped at the last account');
  tui._keyNormal('up');   assert.equal(tui.selIdx, 1);
  tui._keyNormal('up'); tui._keyNormal('up'); assert.equal(tui.selIdx, 0, 'clamped at the top');
});

const settle = () => new Promise(resolve => setImmediate(resolve));

test('normal mode: "s" uses the ↑/↓-selected account now (manual switchover): order, priorities and config untouched', async () => {
  const { tui, am, config, mutations } = makeTUI(['a0', 'a1', 'a2']);
  am.setPriority(am.accounts[0], 0); config.accounts[0].priority = 0; // a0 pinned #1 by the CLI
  const order = am.selectionOrder().map(a => a.name);
  tui.mode = 'normal'; tui.selAcct = am.accounts[2];
  tui._keyNormal('s');
  await settle();
  assert.equal(am.manualAccount, am.accounts[2]);
  assert.equal(am.currentIndex, 2, 'active account is the selected one');
  assert.deepEqual(am.accounts.map(a => a.priority), [0, null, null], 'no priority written');
  assert.deepEqual(am.selectionOrder().map(a => a.name), order);
  assert.equal(config.accounts[2].priority, undefined);
  await tui._saving;
  assert.equal(mutations.length, 0, 'nothing saved');
  assert.match(tui.log[0].msg, /Using "a2" now \(manual; the order is unchanged\)/);
  assert.match(tui._renderAcct(am.accounts[2], 1, 10, true), /manual/);
  assert.equal(tui.mode, 'normal');
});

test('normal mode: "s" on the account already picked releases it — back to the automatic order (audit atp9041 #4)', async () => {
  const { tui, am } = makeTUI(['a0', 'a1', 'a2']);
  am.useAccount('a2');
  tui.selAcct = am.accounts[2];
  assert.match(tui._renderFooter(), /s.* auto/, 'the key guide says s gives the pick back');
  tui._keyNormal('s');
  await settle();
  assert.match(tui._renderFooter(), /s.* use/);
  assert.equal(am.manualAccount, null);
  assert.match(tui.log.at(-1).msg, /Back to the automatic order \(released "a2"\)/);
});

test('normal mode: "s" takes the server\'s use path (the one POST /teamproxy/accounts/<n>/use takes)', async () => {
  const am = new AccountManager([{ name: 'a0', type: 'apikey', apiKey: 'k0' }, { name: 'a1', type: 'apikey', apiKey: 'k1' }], 0.98, 0, 5);
  const used = [];
  const tui = new TUI({
    accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {},
    useAccount: async account => { used.push(account.name); return { ok: false, reason: 'limit' }; },
  });
  tui.selAcct = am.accounts[1];
  tui._keyNormal('s');
  await settle();
  assert.deepEqual(used, ['a1']);
  assert.match(tui.log[0].msg, /"a1" cannot serve now \(limit\) — nothing changed/);
  assert.equal(am.manualAccount, null);
});

test('normal mode: "s" on an account that cannot serve changes nothing', async () => {
  const { tui, am, mutations } = makeTUI(['a0', 'a1']);
  am.markRateLimited(am.accounts[1], 60);
  tui.selAcct = am.accounts[1];
  tui._keyNormal('s');
  await settle();
  assert.equal(am.accounts[1].priority, null);
  assert.equal(am.manualAccount, null);
  assert.equal(mutations.length, 0);
  assert.match(tui.log.at(-1).msg, /cannot serve now \(throttled\)/);
});

test('normal mode: "e" toggles the ↑/↓-selected account directly', () => {
  const { tui, am } = makeTUI(['a0', 'a1']);
  tui.mode = 'normal'; tui.selIdx = 1;
  tui._keyNormal('e');
  assert.equal(am.accounts[1].enabled, false, 'selected account disabled directly');
});

test('normal mode: "o" grabs the ↑/↓-selected account into order (move) mode', () => {
  const { tui, am } = makeTUI(['a0', 'a1', 'a2']);
  tui.mode = 'normal'; tui.selIdx = 1;
  tui._keyNormal('o');
  assert.equal(tui.mode, 'order');
  assert.equal(tui.orderAccount, am.accounts[1], 'grabs the selected account');
});

test('normal mode: "d" asks for confirmation (enters select mode, not a direct delete)', () => {
  const { tui } = makeTUI(['a0', 'a1']);
  tui.mode = 'normal'; tui.selIdx = 1;
  tui._keyNormal('d');
  assert.equal(tui.mode, 'select', 'delete is destructive → confirmation step, not a direct action');
});

test('select-mode (delete) → Enter removes the cursor account, Esc cancels', async () => {
  const { tui, config } = makeTUI(['a0', 'a1', 'a2']);
  tui.mode = 'select'; tui.selIdx = 1;          // cursor on a1
  tui._keySelect('esc');
  assert.equal(tui.mode, 'normal');
  assert.deepEqual(config.accounts.map(a => a.name), ['a0', 'a1', 'a2'], 'Esc cancels — nothing removed');
  // Enter path delegates to _doRemove (awaited here to assert its effect deterministically).
  await tui._doRemove(tui._displayList()[1].index);
  assert.deepEqual(config.accounts.map(a => a.name), ['a0', 'a2'], 'a1 removed on confirm');
});

test('TUI saves scoped account mutations for toggle, order, and delete', async () => {
  const { tui, am, mutations } = makeTUI(['a0', 'a1']);
  await tui._doToggleEnabled(0);
  assert.equal(mutations.at(-1).type, 'patch');
  assert.equal(mutations.at(-1).account, am.accounts[0]);
  assert.deepEqual(mutations.at(-1).fields, { enabled: false });

  tui._moveOrder(am.accounts[1], -1);
  await tui._saving;
  assert.equal(mutations.at(-1).type, 'batchPatch');
  assert.deepEqual(mutations.at(-1).patches.map(p => p.account.name), ['a1'], 'only the account whose rank changed');

  await tui._doRemove(0);
  assert.equal(mutations.at(-1).type, 'remove');
  assert.equal(mutations.at(-1).account.name, 'a0');
});

// ── moving accounts in the order ────────────────────────────────────────────

test('moving an unranked account up ranks it (#1) and leaves the rest on use-or-lose', async () => {
  const { tui, am, config, saves } = makeTUI();
  tui._moveOrder(am.accounts[1], -1); // a1 up → becomes the only ranked account
  assert.equal(am.accounts[1].priority, 0, 'a1 is now ranked (priority 0, shown as #1)');
  assert.equal(config.accounts[1].priority, 0, 'persisted to config');
  assert.equal(am.accounts[0].priority, null, 'unranked accounts stay null (use-or-lose)');
  assert.equal(am.accounts[2].priority, null);
  assert.equal(tui._rankOf(am.accounts[1]), 1, 'rank badge is the 1-based position');
  assert.equal(saves() >= 1, true, 'saveConfig was called');
});

test('moving up swaps order among ranked; priorities stay contiguous', async () => {
  const { tui, am } = makeTUI();
  tui._moveOrder(am.accounts[0], -1); // a0 → #1 (priority 0)
  tui._moveOrder(am.accounts[1], -1); // a1 → #2 (priority 1)
  assert.deepEqual(am.accounts.map(a => a.priority), [0, 1, null]);
  tui._moveOrder(am.accounts[1], -1); // a1 up → swaps above a0
  assert.deepEqual(am.accounts.map(a => a.priority), [1, 0, null], 'a1 now #1, a0 #2');
});

test('moving the last ranked account down un-ranks it (back to use-or-lose)', async () => {
  const { tui, am } = makeTUI(['a0', 'a1']);
  tui._moveOrder(am.accounts[0], -1); // a0 #1
  tui._moveOrder(am.accounts[1], -1); // a1 #2
  assert.deepEqual(am.accounts.map(a => a.priority), [0, 1]);
  tui._moveOrder(am.accounts[1], +1); // a1 is last ranked → down → un-rank
  assert.deepEqual(am.accounts.map(a => a.priority), [0, null], 'a1 back to auto (null)');
});

test('moving an account that is already top up, or an unranked account down, is a no-op', async () => {
  const { tui, am } = makeTUI(['a0', 'a1']);
  tui._moveOrder(am.accounts[0], -1);      // a0 #1
  tui._moveOrder(am.accounts[0], -1);      // already top → no change
  assert.deepEqual(am.accounts.map(a => a.priority), [0, null]);
  tui._moveOrder(am.accounts[1], +1);      // a1 unranked, down → no change
  assert.deepEqual(am.accounts.map(a => a.priority), [0, null]);
});

// ── display order ───────────────────────────────────────────────────────────

test('display list shows ranked accounts first (in order), then unranked', async () => {
  const { tui, am } = makeTUI(['a0', 'a1', 'a2']);
  tui._moveOrder(am.accounts[2], -1); // a2 #1
  tui._moveOrder(am.accounts[0], -1); // a0 #2
  assert.deepEqual(tui._displayList().map(a => a.name), ['a2', 'a0', 'a1'],
    'ranked (a2, a0) first by order, then unranked a1');
});

test('order mode: ↑ moves the grabbed account and the selection follows it', () => {
  const { tui, am } = makeTUI(['a0', 'a1', 'a2']);
  tui.orderAccount = am.accounts[2];
  tui.mode = 'order';
  tui.selIdx = tui._displayList().indexOf(am.accounts[2]); // 2 (unranked, bottom)
  tui._keyOrder('up'); // ranks a2 → it floats to the top of the (only) ranked group
  assert.equal(am.accounts[2].priority, 0, 'a2 became ranked');
  assert.equal(tui._displayList()[tui.selIdx], am.accounts[2], 'selection stays on the moved account');
});

test('order mode: "a" resets the ENTIRE order — every rank cleared to auto', () => {
  const { tui, am, config } = makeTUI(['a0', 'a1', 'a2']);
  tui._moveOrder(am.accounts[0], -1);            // a0 #1
  tui._moveOrder(am.accounts[1], -1);            // a1 #2
  assert.deepEqual(am.accounts.map(a => a.priority), [0, 1, null]);

  tui.orderAccount = am.accounts[2];
  tui.mode = 'order';
  tui._keyOrder('a');                             // reset the whole order
  assert.deepEqual(am.accounts.map(a => a.priority), [null, null, null], 'every account back to auto');
  // a0/a1 had ranks → explicit null persisted (so a stale disk value cannot
  // survive a merge); a2 was never ranked → its config entry stays untouched.
  assert.deepEqual(config.accounts.map(a => a.priority), [null, null, undefined]);
  assert.equal(tui.mode, 'order', 'stays in order mode (Enter/Esc to finish)');

  tui._keyOrder('a');                             // already all-auto → harmless no-op
  assert.deepEqual(am.accounts.map(a => a.priority), [null, null, null]);
});

test('order mode: "c" clears ONLY the grabbed account\'s rank', () => {
  const { tui, am, config } = makeTUI(['a0', 'a1', 'a2']);
  tui._moveOrder(am.accounts[0], -1);            // a0 #1
  tui._moveOrder(am.accounts[1], -1);            // a1 #2
  assert.deepEqual(am.accounts.map(a => a.priority), [0, 1, null]);

  tui.orderAccount = am.accounts[0];
  tui.mode = 'order';
  tui._keyOrder('c');                             // a0 → auto, a1 keeps its (renumbered) rank
  assert.equal(am.accounts[0].priority, null, 'grabbed account back to auto');
  assert.equal(am.accounts[1].priority, 0, 'remaining ranked renumbered contiguously');
  assert.equal(config.accounts[0].priority, null, 'persisted');
  assert.equal(tui._displayList()[tui.selIdx], am.accounts[0], 'selection follows the account');
});

test('display list sorts unranked accounts by the automatic drain order (weekly reset soonest first)', () => {
  const am = new AccountManager([
    maxFixture('far'),
    maxFixture('soon'),
    maxFixture('pin', { priority: 0 }),
  ], 0.98, 0, 5);
  const now = Date.now();
  const HOUR = 3600_000;
  am.accounts[0].quota.unified7d = 0.4; am.accounts[0].quota.unified7dReset = now + 6 * 24 * HOUR;
  am.accounts[1].quota.unified7d = 0.4; am.accounts[1].quota.unified7dReset = now + 1 * 24 * HOUR;
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
  assert.deepEqual(tui._displayList().map(a => a.name), ['pin', 'soon', 'far'],
    'ranked first, then unranked by weekly reset soonest (drain order)');
});

// Regression (user report): auto ordering is a continuous MODE, not a set-time
// snapshot — when a reset time rolls over, the display order must follow at
// once, without any settings operation and without waiting for a traffic sweep.
test('the display order follows a reset rollover without any set operation', () => {
  const am = new AccountManager([
    maxFixture('A'),
    maxFixture('B'),
  ], 0.98, 0, 5);
  const now = Date.now(), DAY = 86400_000;
  am.accounts[0].quota.unified7d = 0.4; am.accounts[0].quota.unified7dReset = now + 1 * DAY;
  am.accounts[1].quota.unified7d = 0.4; am.accounts[1].quota.unified7dReset = now + 3 * DAY;
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
  assert.deepEqual(tui._displayList().map(a => a.name), ['A', 'B'], 'A drains first (soonest weekly)');

  // A's week rolls over (its reset timestamp is now in the past) — its fresh
  // window is unknown, so it must drop below B immediately, pre-sweep.
  am.accounts[0].quota.unified7dReset = now - 1000;
  assert.deepEqual(tui._displayList().map(a => a.name), ['B', 'A'],
    'rolled-over account no longer pinned at the top by its past timestamp');
});

// Regression (adversarial review CRITICAL): the display list re-sorts live
// (quota updates reorder the auto group), so an index-based cursor could let a
// background reorder retarget a pending delete onto a NEIGHBORING account.
// The cursor must anchor the account OBJECT, not the row index.
test('a live display reorder cannot retarget a pending delete (cursor anchors the object)', () => {
  const am = new AccountManager([
    maxFixture('a0'),
    maxFixture('a1'),
  ], 0.98, 0, 5);
  const now = Date.now(), DAY = 86400_000;
  // a0 drains first (soonest weekly reset) → display order [a0, a1]
  am.accounts[0].quota.unified7d = 0.4; am.accounts[0].quota.unified7dReset = now + 1 * DAY;
  am.accounts[1].quota.unified7d = 0.4; am.accounts[1].quota.unified7dReset = now + 3 * DAY;
  const config = { accounts: [{ name: 'a0' }, { name: 'a1' }] };
  const tui = new TUI({ accountManager: am, config, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });

  tui.selIdx = 0;
  tui._keyNormal('d');                 // anchor the cursor on a0, enter delete-confirm
  assert.equal(tui.selAcct.name, 'a0', 'cursor anchored on the account object');

  // Background quota update flips the auto order: a1 now resets sooner → [a1, a0]
  am.accounts[1].quota.unified7dReset = now + 3600_000;
  assert.equal(tui._displayList()[0].name, 'a1', 'display order flipped under the cursor');

  tui._keySelect('enter');
  tui.inputBuf = 'DELETE a0';
  tui._keyInput('enter');             // confirm the anchored account by name
  assert.deepEqual(am.accounts.map(a => a.name), ['a1'], 'the anchored account was deleted, not its neighbor');
  assert.deepEqual(config.accounts.map(a => a.name), ['a1']);
});

// ── normalization of legacy / duplicate priority values ─────────────────────

test('duplicate / legacy priority values share a badge and normalize on a move', async () => {
  const am = new AccountManager([
    apiFixture('a0', { priority: 1 }),
    apiFixture('a1', { priority: 0 }),
    apiFixture('a2', { priority: 1 }), // duplicate "1"
  ], 0.98, 0, 5);
  const config = { accounts: am.accounts.map(a => ({ name: a.name, priority: a.priority })) };
  const tui = new TUI({ accountManager: am, config, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });

  // Duplicate raw values share a badge (#1 #2 #2): selection treats them as one
  // rank and picks between them by the auto order (here a full tie → array order).
  assert.deepEqual(tui._displayList().map(a => a.name), ['a1', 'a0', 'a2'], 'sorted by (priority, auto order)');
  assert.equal(tui._rankOf(am.accounts[1]), 1);
  assert.equal(tui._rankOf(am.accounts[0]), 2);
  assert.equal(tui._rankOf(am.accounts[2]), 2);

  // A move renumbers everyone to contiguous values (no more duplicates).
  tui._moveOrder(am.accounts[2], -1); // a2 up one (swap with a0)
  assert.deepEqual(am.accounts.map(a => a.priority), [2, 0, 1], 'contiguous 0,1,2 — duplicates gone');
});

test('a config priority of null loads as "unset" (use-or-lose)', () => {
  const am = new AccountManager([
    apiFixture('a0', { priority: null }),
    apiFixture('a1'),
  ], 0.98, 0, 5);
  assert.equal(am.accounts[0].priority, null, 'null priority loads as unset');
  assert.equal(am._priority(am.accounts[0]), Infinity, 'unset sentinel — no preference');
});

// ── generated names stay unique (identity key for credential-less accounts) ──

test('generated api names are collision-free after a delete (no duplicate)', async () => {
  const { tui, config } = makeTUI([]); // start empty
  await tui._doAddKey('sk-1');         // api-1
  await tui._doAddKey('sk-2');         // api-2
  assert.deepEqual(config.accounts.map(a => a.name), ['api-1', 'api-2']);
  await tui._doRemove(0);              // delete api-1
  assert.deepEqual(config.accounts.map(a => a.name), ['api-2']);
  await tui._doAddKey('sk-3');         // must reuse the freed api-1, NOT a 2nd api-2
  const names = config.accounts.map(a => a.name).sort();
  assert.equal(new Set(names).size, names.length, 'no duplicate account names');
  assert.deepEqual(names, ['api-1', 'api-2']);
});

// ── model-scoped weekly (Fable) quota bar ────────────────────────────────────

const stripAnsi = s => s.replace(/\x1b\[[0-9;]*m/g, '');

test('a wide row renders a third "Fbl" bar for an OAuth account', () => {
  const am = new AccountManager([
    maxFixture('max-1'),
  ], 0.98, 0, 5);
  const now = Date.now();
  am.updateQuota(0, {
    'anthropic-ratelimit-unified-5h-utilization': '0.54',
    'anthropic-ratelimit-unified-5h-reset': String(Math.floor((now + 3600_000) / 1000)),
    'anthropic-ratelimit-unified-7d-utilization': '0.73',
    'anthropic-ratelimit-unified-7d-reset': String(Math.floor((now + 86400_000) / 1000)),
    'anthropic-ratelimit-unified-7d_oi-utilization': '0.94',
    'anthropic-ratelimit-unified-7d_oi-reset': String(Math.floor((now + 86400_000) / 1000)),
  });
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });

  const wide = stripAnsi(tui._renderAcct(am.accounts[0], 0, 10, true, true));
  assert.match(wide, /Ses .*Wk .*Fbl .*94%/s, 'third bar labelled Fbl with the 7d_oi utilization');

  const mid = stripAnsi(tui._renderAcct(am.accounts[0], 0, 10, true, false));
  assert.doesNotMatch(mid, /Fbl/);
});

test('the Fbl bar prefers the 7d_oi window when multiple model windows exist', () => {
  const am = new AccountManager([
    maxFixture('max-1'),
  ], 0.98, 0, 5);
  // Insert an unknown window FIRST, then 7d_oi — the bar must still show 7d_oi.
  am.accounts[0].quota.modelWeekly['7d_xx'] = { utilization: 0.11, reset: Date.now() + 86400_000 };
  am.accounts[0].quota.modelWeekly['7d_oi'] = { utilization: 0.94, reset: Date.now() + 86400_000 };
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
  const row = stripAnsi(tui._renderAcct(am.accounts[0], 0, 10, true, true));
  assert.match(row, /Fbl .*94%/s);
});

test('unmeasured Fable and API rows keep aligned columns', () => {
  const am = new AccountManager([
    maxFixture('max-1'),
    apiFixture('api-1'),
  ], 0.98, 0, 5);
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });

  const maxRow = stripAnsi(tui._renderAcct(am.accounts[0], 0, 10, true, true));
  assert.match(maxRow, /Fbl/, 'OAuth row always shows the Fbl label (with "-" until measured)');

  const apiRow = stripAnsi(tui._renderAcct(am.accounts[1], 1, 10, true, true));
  assert.doesNotMatch(apiRow, /Fbl/, 'API-key accounts have no Fable window');
  assert.equal(maxRow.length, apiRow.length, 'slot padded so columns stay aligned');
});

// ── Reload (R) re-measures quota, not just accounts ──────────────────────────

test('R (sync) also triggers the fleet quota re-measure and logs the count', async () => {
  const { tui } = makeTUI(['a0']);
  let called = 0;
  tui.refreshQuota = async () => { called++; return { targets: 1, measured: 1 }; };
  await tui._doSync();
  assert.equal(called, 1, 'refreshQuota invoked by the reload path');
  assert.equal(tui.log.some(l => /Quota re-measured for all 1 account/.test(l.msg)), true,
    'result surfaced in the activity log');
});

test('a partial refresh is reported honestly as M/N, not a blanket success', async () => {
  const { tui } = makeTUI(['a0']);
  tui.refreshQuota = async () => ({ targets: 11, measured: 3 });
  await tui._doSync();
  assert.equal(tui.log.some(l => /Quota re-measured for 3\/11 account/.test(l.msg)), true,
    'partial result surfaced with the failed/skipped remainder called out');
});

test('the TUI\'s own activity lines reach the events log; console lines (teed already) and per-request lines do not twice', () => {
  const { tui } = makeTUI(['a0']);
  const written = [];
  tui.eventLog = line => written.push(line);
  tui._addLog('Disabled "a0"');                                   // a key action, said by the TUI itself
  tui._addLog('[TeamClaude] Switched to account "a0"', { file: false }); // what the console redirect passes
  tui.onRequestStart(1, { method: 'POST', path: '/v1/messages' });
  tui.onRequestEnd(1, { method: 'POST', path: '/v1/messages', status: 200, account: 'a0' });
  assert.deepEqual(written, ['Disabled "a0"']);
  assert.equal(tui.log.length, 3, 'every line still shows in the pane');
});

test('a partial refresh names each account it could not measure, and why', async () => {
  const { tui } = makeTUI(['a0']);
  tui.refreshQuota = async () => ({
    targets: 3, measured: 1,
    unmeasured: [{ name: 'lt-2', reason: 'probe 404 (model not granted)' }, { name: 'lt-4', reason: 'error (auth-revoked)' }],
  });
  await tui._doSync();
  assert.equal(tui.log.some(l => l.msg === 'Quota re-measured for 1/3 account(s) — not measured: "lt-2" (probe 404 (model not granted)), "lt-4" (error (auth-revoked))'), true,
    tui.log.map(l => l.msg).join('\n'));
});

test('R without traffic yet logs an honest skip; no refreshQuota wiring stays harmless', async () => {
  const { tui } = makeTUI(['a0']);
  tui.refreshQuota = async () => -1;                    // server has no probe template
  await tui._doSync();
  assert.equal(tui.log.some(l => /no request has flowed/.test(l.msg)), true,
    'skip reason surfaced instead of a silent no-op');

  const bare = makeTUI(['a0']).tui;                     // no refreshQuota (legacy wiring)
  await bare._doSync();                                  // must not throw
  assert.equal(bare.log.some(l => /Config reloaded/.test(l.msg)), true);
});

// ── enable/disable (unchanged) ──────────────────────────────────────────────

test('TUI "e" toggle disables/enables the selected account and persists it', async () => {
  const { tui, am, config } = makeTUI();
  await tui._doToggleEnabled(0);
  assert.equal(am.accounts[0].enabled, false, 'disabled in AccountManager');
  assert.equal(config.accounts[0].enabled, false, 'persisted to config');
  await tui._doToggleEnabled(0);
  assert.equal(am.accounts[0].enabled, true, 'toggled back on');
  assert.equal(config.accounts[0].enabled, true);
});

for (const input of ['', 'd', 'DELETE a0', 'DELETE a1']) {
  test(`delete requires exact account-name confirmation: ${JSON.stringify(input)}`, () => {
    const { tui, am } = makeTUI(['a0', 'a1']);
    tui.selIdx = 1;
    tui._keyNormal('d');
    tui._keySelect('enter');
    assert.equal(am.accounts.length, 2);
    assert.equal(tui.mode, 'input');
    tui.inputBuf = input;
    tui._keyInput('enter');
    assert.deepEqual(am.accounts.map(a => a.name), input === 'DELETE a1' ? ['a0'] : ['a0', 'a1']);
  });
}

// ── 2026-11-29 audit (tp-fix-tui) ────────────────────────────────────────────

const stripTerm = s => s.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '');

// Draw one frame into a string with a fake W×H terminal (render() is sync).
function renderFrame(tui, W, H) {
  const out = process.stdout;
  const cols = Object.getOwnPropertyDescriptor(out, 'columns');
  const rows = Object.getOwnPropertyDescriptor(out, 'rows');
  const write = out.write;
  const frames = [];
  Object.defineProperty(out, 'columns', { value: W, configurable: true });
  Object.defineProperty(out, 'rows', { value: H, configurable: true });
  out.write = s => { frames.push(s); return true; };
  const wasRunning = tui.running;
  tui.running = true;
  try { tui.render(); } finally {
    tui.running = wasRunning;
    out.write = write;
    delete out.columns; delete out.rows;
    if (cols) Object.defineProperty(out, 'columns', cols);
    if (rows) Object.defineProperty(out, 'rows', rows);
  }
  return frames;
}

function failingSaveTUI(names) {
  const t = makeTUI(names);
  t.tui.saveConfig = async () => { throw new Error('Timed out waiting for config lock held by pid 123'); };
  return t;
}

for (const [label, act] of [
  ['e (toggle)', tui => tui._doToggleEnabled(0)],
  ['delete', tui => tui._doRemove(0)],
  ['API key add', tui => tui._doAddKey('sk-x')],
]) {
  test(`a failing config save on ${label} is logged, never a rejected promise`, async () => {
    const { tui } = failingSaveTUI(['a0', 'a1']);
    await assert.doesNotReject(act(tui));
    assert.ok(tui.log.some(l => /^Save failed: Timed out/.test(l.msg)), 'failure surfaced in the activity log');
  });
}

test('input mode: a pasted chunk is typed in whole (API key, emoji)', () => {
  const { tui } = makeTUI(['a0']);
  tui.mode = 'input'; tui.inputBuf = '';
  tui._onData('sk-abc');
  assert.equal(tui.inputBuf, 'sk-abc');
  tui._onData('😀');
  assert.equal(tui.inputBuf, 'sk-abc😀');
});

test('a pasted DELETE confirmation removes the account', () => {
  const { tui, am } = makeTUI(['a0', 'a1']);
  tui.selIdx = 1;
  tui._keyNormal('d');
  tui._keySelect('enter');
  tui._onData('DELETE a1');
  tui._onData('\r');
  assert.deepEqual(am.accounts.map(a => a.name), ['a0']);
});

test('a paste or Alt+key outside the input line is not run as shortcuts (no quit, no saves)', () => {
  const { tui, mutations } = makeTUI(['a0', 'a1']);
  let quits = 0;
  tui.onQuit = () => { quits++; };
  tui.stop = () => {};
  tui._onData('see the queue');
  tui._onData('\x1bq');
  assert.equal(quits, 0);
  assert.equal(mutations.length, 0);
  assert.equal(tui.mode, 'normal');
});

test('input line: what follows Enter in a pasted chunk is dropped, not run as shortcuts', () => {
  const { tui } = makeTUI(['a0']);
  let quits = 0, got = null;
  tui.onQuit = () => { quits++; };
  tui.stop = () => {};
  tui.mode = 'input'; tui.inputBuf = ''; tui.inputCb = v => { got = v; };
  tui._onData('sk-x\rq');
  assert.equal(got, 'sk-x');
  assert.equal(quits, 0);
});

test('keys that arrive together (two ↓) are each handled', () => {
  const { tui } = makeTUI(['a0', 'a1', 'a2']);
  tui._onData('\x1b[B\x1b[B');
  assert.equal(tui.selIdx, 2);
});

test('many in-flight requests never push the footer or the input line off screen', () => {
  const { tui } = makeTUI(['a0', 'a1', 'a2', 'a3', 'a4', 'a5']);
  for (let i = 0; i < 20; i++) tui.active.set(i, { method: 'POST', path: '/v1/messages', t: '00:00:00', started: Date.now(), account: null });
  let rows = stripTerm(renderFrame(tui, 100, 24).join('')).split('\r\n');
  assert.equal(rows.length, 24);
  assert.match(rows[23], /q.*uit/, 'footer help on the last row');
  assert.match(rows.join('\n'), /\+\d+ more/, 'the rest of the in-flight requests are summarized');
  tui.mode = 'input'; tui.inputPrompt = 'Type DELETE a1 to remove account';
  rows = stripTerm(renderFrame(tui, 100, 24).join('')).split('\r\n');
  assert.match(rows[23], /Type DELETE a1/, 'delete prompt visible');
});

test('a multi-line log message stays on one row', () => {
  const { tui } = makeTUI(['a0']);
  tui._addLog('Token refresh failed: <html>\n<body>\r\nBad\tGateway</body>');
  assert.doesNotMatch(tui.log[0].msg, /[\r\n\t]/);
  const frame = renderFrame(tui, 100, 24).join('');
  assert.equal(frame.split('\n').length, 24, 'exactly H rows');
});

test('Korean account names keep the quota bars column-aligned', () => {
  const am = new AccountManager([maxFixture('한국어계정이름'), maxFixture('english')], 0.98, 0, 5);
  const tui = new TUI({ accountManager: am, config: { accounts: [] }, saveConfig: async () => {}, syncAccounts: async () => 0, onQuit: () => {} });
  const col = a => { const row = stripAnsi(tui._renderAcct(a, 0, 10, true, true)); return displayWidth(row.slice(0, row.indexOf('Ses'))); };
  assert.equal(col(am.accounts[0]), col(am.accounts[1]));
});

test('saving a new order writes only the accounts it changed (a CLI priority on disk survives)', async () => {
  const am = new AccountManager([apiFixture('X'), apiFixture('Y'), apiFixture('Z')], 0.98, 0, 5);
  const config = { accounts: am.accounts.map(a => ({ name: a.name, type: 'apikey', apiKey: 'k' })) };
  // Meanwhile `teamclaude priority X 0` wrote the disk; this process has not reloaded.
  const disk = structuredClone(config); disk.accounts[0].priority = 0;
  const tui = new TUI({
    accountManager: am, config,
    saveConfig: async (snapshot, mutation) => applyTuiAccountMutation(disk, snapshot, am, mutation),
    syncAccounts: async () => 0, onQuit: () => {},
  });
  tui._moveOrder(am.accounts[1], -1); // Y → #1
  tui._moveOrder(am.accounts[2], -1); // Z → #2, coalesced into the same save
  await tui._saving;
  assert.deepEqual(disk.accounts.map(a => a.priority), [0, 0, 1]);
});

test('delete confirm: an account synced away under the cursor cancels instead of retargeting a neighbor', () => {
  const { tui, am } = makeTUI(['a', 'b']);
  tui.selIdx = 1;
  tui._keyNormal('d');
  assert.equal(tui.selAcct.name, 'b');
  am.removeAccount(1);              // a config reload dropped b
  renderFrame(tui, 100, 24);        // a frame is drawn before the next key
  tui._key('enter');
  assert.equal(tui.mode, 'normal');
  assert.doesNotMatch(tui.inputPrompt, /DELETE a/);
  assert.ok(tui.log.some(l => /deletion cancelled/i.test(l.msg)));
});

test('render() is re-entry guarded: a log line written while drawing does not draw a nested frame', () => {
  const { tui } = makeTUI(['a0']);
  const footer = tui._renderFooter.bind(tui);
  let once = true;
  tui._renderFooter = () => { if (once) { once = false; tui._addLog('logged while drawing'); } return footer(); };
  assert.equal(renderFrame(tui, 100, 24).length, 1);
});

test('start() twice then stop() restores console and leaks no handler or timer', () => {
  const { tui } = makeTUI(['a0']);
  const stdin = process.stdin, out = process.stdout;
  const saved = { setRawMode: stdin.setRawMode, resume: stdin.resume, pause: stdin.pause, setEncoding: stdin.setEncoding, write: out.write, setInterval: globalThis.setInterval };
  const log = console.log, err = console.error;
  const dataBefore = stdin.listenerCount('data'), resizeBefore = out.listenerCount('resize');
  const timers = [];
  Object.assign(stdin, { setRawMode() {}, resume() { return this; }, pause() { return this; }, setEncoding() { return this; } });
  out.write = () => true;
  globalThis.setInterval = (fn, ms) => { const t = saved.setInterval(fn, ms); t.unref(); timers.push(t); return t; };
  try {
    tui.start();
    tui.start();
    tui.stop();
    tui.stop(); // a second stop (Ctrl-C then SIGTERM) is harmless
    assert.equal(console.log, log);
    assert.equal(console.error, err);
    assert.equal(stdin.listenerCount('data'), dataBefore);
    assert.equal(out.listenerCount('resize'), resizeBefore);
    assert.equal(timers.length, 1, 'one render timer');
  } finally {
    for (const t of timers) clearInterval(t);
    console.log = log; console.error = err;
    for (const k of ['setRawMode', 'resume', 'pause', 'setEncoding']) stdin[k] = saved[k];
    out.write = saved.write;
    globalThis.setInterval = saved.setInterval;
  }
});

// TUI `a` → `i` with a temp HOME holding Claude Code's credentials and a stubbed profile endpoint.
async function tuiImport({ entry, profileStatus, profile }) {
  const home = mkdtempSync(join(tmpdir(), 'tui-import-'));
  mkdirSync(join(home, '.claude'));
  writeFileSync(join(home, '.claude', '.credentials.json'), JSON.stringify({
    claudeAiOauth: { accessToken: 'a2', refreshToken: 'r', expiresAt: Date.now() + 7200_000 },
  }));
  const am = new AccountManager([structuredClone(entry)], 0.98, 0, 5);
  const config = { accounts: [structuredClone(entry)] };
  const file = { accounts: [structuredClone(entry)] }; // the config file on disk
  const tui = new TUI({
    accountManager: am, config,
    saveConfig: async (snapshot, mutation) => applyTuiAccountMutation(file, snapshot, am, mutation),
    syncAccounts: async () => 0, onQuit: () => {},
  });
  const savedHome = process.env.HOME, savedFetch = globalThis.fetch;
  process.env.HOME = home;
  globalThis.fetch = async () => new Response(JSON.stringify(profile ?? {}), { status: profileStatus });
  try { await tui._doImport(); } finally { process.env.HOME = savedHome; globalThis.fetch = savedFetch; }
  return { am, config, file: JSON.parse(JSON.stringify(file)) };
}

test('TUI import with a failed profile fetch updates the account on the same refresh chain (no duplicate, uuid kept)', async () => {
  const { am, config, file } = await tuiImport({ entry: maxFixture('lt-1', { accountUuid: 'U1' }), profileStatus: 503 });
  assert.deepEqual(config.accounts.map(a => [a.name, a.accountUuid]), [['lt-1', 'U1']]);
  assert.deepEqual(file.accounts.map(a => [a.name, a.accountUuid, a.accessToken]), [['lt-1', 'U1', 'a2']]);
  assert.equal(am.accounts.length, 1);
  assert.equal(am.accounts[0].accountUuid, 'U1');
  assert.equal(am.accounts[0].credential, 'a2');
});

test('TUI re-import clears the subscription-disabled flag live and on disk', async () => {
  const { am, file } = await tuiImport({
    entry: maxFixture('lt-3', { accountUuid: 'U3', subscriptionDisabled: true }),
    profileStatus: 200, profile: { account: { uuid: 'U3', email: 'lt-3' } },
  });
  assert.equal(am.accounts[0].subscriptionDisabled, undefined);
  assert.equal(am.accounts[0].status, 'active');
  assert.equal(file.accounts[0].subscriptionDisabled, undefined);
});
