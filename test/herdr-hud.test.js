import { test } from 'node:test';
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';

// Stub Herdr desktop host modules so the built ESM bundle can be imported and exercised in Node.
const hostState = {
  pool: 'claude',
};

globalThis.__HERDR_TEST_STATE__ = hostState;

const GPUI_KIT_SRC = `
function makeEl(kind) {
  const node = { kind, props: {}, children: [], handlers: {} };
  const api = {
    __node: node,
    id(v) { node.props.id = v; return api; },
    w(v) { node.props.w = v; return api; },
    h(v) { node.props.h = v; return api; },
    size(v) { node.props.size = v; return api; },
    w_full() { return api; },
    size_full() { return api; },
    min_w() { return api; },
    min_h() { return api; },
    px() { return api; },
    py() { return api; },
    p() { return api; },
    gap() { return api; },
    flex_none() { return api; },
    flex_1() { return api; },
    items_center() { return api; },
    rounded() { return api; },
    rounded_full() { return api; },
    bg() { return api; },
    border() { return api; },
    border_t() { return api; },
    border_b() { return api; },
    border_color() { return api; },
    text_size() { return api; },
    text_color() { return api; },
    text_right() { return api; },
    font_bold() { return api; },
    font_semibold() { return api; },
    font_medium() { return api; },
    truncate() { return api; },
    overflow_hidden() { return api; },
    overflow_y_scrollbar() { return api; },
    cursor_pointer() { return api; },
    spin() { return api; },
    hover() { return api; },
    on_mouse_down(_btn, fn) { node.handlers.mouseDown = fn; return api; },
    on_click(fn) { node.handlers.click = fn; return api; },
    when(cond, fn) { return cond ? fn(api) : api; },
    child(c) { node.children.push(c?.__node ?? c); return api; },
    children(list) { for (const c of list) node.children.push(c?.__node ?? c); return api; },
  };
  return api;
}
export class View {}
export const div = () => makeEl('div');
export const svg = (path) => { const el = makeEl('svg'); el.__node.props.path = path; return el; };
export const image = (path) => { const el = makeEl('image'); el.__node.props.path = path; return el; };
`;

const GPUI_BASE_SRC = `
import { div } from 'gpui-kit';
export const h_flex = () => div();
export const v_flex = () => div();
`;

const HERDR_SRC = `
const st = () => globalThis.__HERDR_TEST_STATE__;
export const checking = () => true;
export const layout = () => ({ id: 'root', children: [] });
export const run = () => {};
export const setShared = () => {};
export const shared = () => undefined;
export const window = () => ({ visible: true });
export const theme = () => ({
  background: '#111111',
  chrome: '#181818',
  border: '#333333',
  foreground: '#eeeeee',
  muted: '#aaaaaa',
  dim: '#777777',
  accent: '#5588ff',
  hover: '#222222',
  selected: '#2a2a2a',
  done: '#22aa55',
  working: '#ddaa22',
  blocked: '#dd4444',
  ansi1: '#dd4444',
  ansi2: '#22aa55',
  ansi3: '#ddaa22',
});
export const focused = () => ({ space: 'sp-1', tab: 'tab-1' });
export const hc = async () => ({ code: 1, stdout: '', stderr: '' });
export const home = () => '/tmp';
export const panes = () => [{ pane: 'p-1', tab: 'tab-1', terminal: 't-1', focused: true }];
export const readTextFile = async () => null;
export const spaces = () => [{ id: 'sp-1', active: true, machine: null, tabs: [{ id: 'tab-1', active: true }] }];
export const terminalRows = () => null;
export const terminals = () => [{ address: 't-1', state: 'live', labels: { 'teamproxy.pool': st().pool } }];
`;

const STUBS = {
  'gpui-kit': GPUI_KIT_SRC,
  'gpui-base': GPUI_BASE_SRC,
  herdr: HERDR_SRC,
};

const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (Object.hasOwn(STUBS, specifier)) {
      return { url: `herdr-stub:///${specifier}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url.startsWith('herdr-stub:///')) {
      const name = url.slice('herdr-stub:///'.length);
      return { format: 'module', source: STUBS[name], shortCircuit: true };
    }
    return nextLoad(url, context);
  },
});

const mod = await import('../src/hud/herdr-mods/dist/teamproxy-hud/main.js');
hooks.deregister();

const { default: TeamProxyHud, claudeFableWindow, displayAccountName, displayOrder, fleetAverages } = mod;

function collectStrings(node, out = []) {
  if (node == null) return out;
  if (typeof node === 'string') { out.push(node); return out; }
  if (typeof node === 'object' && Array.isArray(node.children)) {
    for (const child of node.children) collectStrings(child, out);
  }
  return out;
}

function findById(node, id) {
  if (!node || typeof node !== 'object') return null;
  if (node.props?.id === id) return node;
  if (Array.isArray(node.children)) {
    for (const child of node.children) {
      const hit = findById(child, id);
      if (hit) return hit;
    }
  }
  return null;
}

function findBars(node, out = []) {
  if (!node || typeof node !== 'object' || !Array.isArray(node.children)) return out;
  // renderBar structure: [div(label), div(bar w=barWidth), div(pct), optional div(left)]
  const [c0, c1, c2, c3] = node.children;
  if (
    c0 && typeof c0 === 'object' && typeof c0.children?.[0] === 'string'
    && c1 && typeof c1 === 'object' && typeof c1.props?.w === 'number' && c1.props?.h === 7
    && c2 && typeof c2 === 'object' && typeof c2.children?.[0] === 'string'
  ) {
    out.push({
      label: c0.children[0],
      width: c1.props.w,
      pct: c2.children[0],
      left: c3?.children?.[0] ?? '',
    });
  }
  for (const child of node.children) findBars(child, out);
  return out;
}

test('claudeFableWindow: unified7dFable, modelWeekly["7d_oi"], Sonnet fallback, and missing', () => {
  // 1) Direct unified7dFable wins (including 0)
  assert.deepEqual(
    claudeFableWindow({
      unified7dFable: 0,
      unified7dFableReset: 1797076800000,
      modelWeekly: { '7d_oi': { utilization: 0.4, reset: 1797000000000 } },
      unified7dSonnet: 0.8,
    }),
    { used: 0, reset: 1797076800000 },
  );

  // 2) Live coordinator proxy status JSON shape: modelWeekly["7d_oi"] -> Fbl 2%
  const liveSample = {
    quota: {
      unified7d: 0.21,
      unified7dReset: 1797076800000,
      modelWeekly: {
        '7d_oi': { utilization: 0.02, reset: 1797076800000, at: 1796631501399 },
      },
    },
  };
  assert.deepEqual(claudeFableWindow(liveSample.quota), { used: 0.02, reset: 1797076800000 });

  // 3) Sonnet fallback when neither unified7dFable nor modelWeekly["7d_oi"] is present
  assert.deepEqual(
    claudeFableWindow({
      unified7d: 0.21,
      unified7dSonnet: 0.37,
      unified7dSonnetReset: 1797100000000,
    }),
    { used: 0.37, reset: 1797100000000 },
  );

  // 4) Missing / null / empty
  assert.deepEqual(claudeFableWindow(null), { used: null, reset: null });
  assert.deepEqual(claudeFableWindow(undefined), { used: null, reset: null });
  assert.deepEqual(claudeFableWindow({ unified7d: 0.21, modelWeekly: {} }), { used: null, reset: null });
});

test('displayAccountName: brackets present, brackets absent, surrounding whitespace', () => {
  // 괄호 있음
  assert.equal(displayAccountName('lt-1 [cine]'), '[cine]');
  assert.equal(displayAccountName('lt-2 [한글계정]'), '[한글계정]');
  assert.equal(displayAccountName('[solo]'), '[solo]');
  // 괄호 없음
  assert.equal(displayAccountName('lt-1'), 'lt-1');
  // 앞뒤 공백 (괄호 있음/없음/안쪽 공백)
  assert.equal(displayAccountName('  lt-1 [cine]  '), '[cine]');
  assert.equal(displayAccountName('  lt-1  '), 'lt-1');
  assert.equal(displayAccountName('lt-1 [ cine ]'), '[cine]');
  // 빈 괄호·빈 값 안전 처리
  assert.equal(displayAccountName('lt-1 []'), 'lt-1 []');
  assert.equal(displayAccountName(''), '');
  assert.equal(displayAccountName(null), '');
});

test('fleetAverages: computes avgFable and soonFable while skipping disabled accounts', () => {
  const fleet = fleetAverages([
    {
      name: 'lt-1 [cine]',
      enabled: true,
      quota: {
        unified5h: 0.1,
        unified7d: 0.2,
        modelWeekly: { '7d_oi': { utilization: 0.02, reset: 1797076800000, at: 1796631501399 } },
      },
    },
    {
      name: 'lt-2 [other]',
      enabled: true,
      quota: {
        unified5h: 0.3,
        unified7d: 0.4,
        modelWeekly: { '7d_oi': { utilization: 0.18, reset: 1797000000000, at: 1796631501399 } },
      },
    },
    {
      name: 'lt-3 [off]',
      enabled: false,
      quota: {
        unified5h: 0.9,
        unified7d: 0.9,
        modelWeekly: { '7d_oi': { utilization: 0.99, reset: 1796900000000, at: 1796631501399 } },
      },
    },
  ]);

  assert.ok(Math.abs(fleet.avgFable - 0.1) < 1e-9);
  assert.equal(fleet.soonFable, 1797000000000);

  const empty = fleetAverages([
    { name: 'lt-1', enabled: true, quota: { unified7d: 0.2 } },
    { name: 'lt-2', enabled: true, quota: { unified7d: 0.4 } },
  ]);
  assert.equal(empty.avgFable, null);
  assert.equal(empty.soonFable, null);
});

test('TeamProxyHud render: Claude shows Fbl 2% bar, FLEET Fbl avg, [bracket] names, and other pools unchanged', () => {
  const hud = new TeamProxyHud();
  hostState.pool = 'claude';
  hud.pool = 'claude';
  hud.status = {
    currentAccount: 'lt-1 [cine]',
    manualAccount: { name: 'lt-1 [cine]', n: 1 },
    switchThreshold: 0.99,
    accounts: [
      {
        name: 'lt-1 [cine]',
        enabled: true,
        usable: true,
        priority: 0,
        order: 0,
        quota: {
          unified5h: 0.12,
          unified5hReset: Date.now() + 3_600_000,
          unified7d: 0.21,
          unified7dReset: 1797076800000,
          modelWeekly: { '7d_oi': { utilization: 0.02, reset: 1797076800000, at: 1796631501399 } },
        },
      },
      {
        name: 'lt-2',
        enabled: true,
        usable: true,
        order: 1,
        quota: {
          unified5h: 0.0,
          unified7d: 0.1,
          modelWeekly: {},
        },
      },
    ],
  };

  const tree = hud.render({}).__node;
  const row1 = findById(tree, 'tp-acc-claude-1');
  const row2 = findById(tree, 'tp-acc-claude-2');
  assert.ok(row1 && row2);

  // Account row 1: display name is 1.[cine] (not lt-1 [cine]), Fbl bar is 2% with barWidth 36, manual + #1 kept
  const row1Text = collectStrings(row1);
  assert.ok(row1Text.includes('1.[cine]'), `expected 1.[cine] in ${JSON.stringify(row1Text)}`);
  assert.ok(!row1Text.some((s) => s.includes('lt-1')), 'lt-1 prefix must not be displayed');
  assert.ok(row1Text.includes('manual'));
  assert.ok(row1Text.includes('#1'));

  const row1Bars = findBars(row1);
  assert.deepEqual(
    row1Bars.map((b) => [b.label, b.pct, b.width]),
    [['5h', '12%', 36], ['7d', '21%', 36], ['Fbl', '2%', 36]],
  );

  // Account row 2: no brackets -> keeps lt-2, missing Fable -> empty bar "--"
  const row2Text = collectStrings(row2);
  assert.ok(row2Text.includes('2.lt-2'));
  const row2Bars = findBars(row2);
  assert.deepEqual(
    row2Bars.map((b) => [b.label, b.pct, b.width]),
    [['5h', '0%', 36], ['7d', '10%', 36], ['Fbl', '--', 36]],
  );

  // FLEET row includes Fbl avg bar (2% from the single measured enabled account)
  const allBars = findBars(tree);
  const fleetFbl = allBars.find((b) => b.label === 'Fbl' && b.pct === '2%');
  assert.ok(fleetFbl, 'FLEET Fbl bar missing');
  assert.equal(allBars.filter((b) => b.label === 'Fbl').length, 3); // FLEET + 2 accounts

  // Other pool (codex): no Fbl bar, keeps default 46px bar width
  hostState.pool = 'codex';
  hud.pool = 'codex';
  hud.status = {
    currentAccount: 'codex-1 [work]',
    accounts: [
      {
        name: 'codex-1 [work]',
        enabled: true,
        usable: true,
        quota: { unified5h: 0.25, unified7d: 0.5 },
      },
    ],
  };
  const codexTree = hud.render({}).__node;
  const codexRow = findById(codexTree, 'tp-acc-codex-1');
  assert.ok(collectStrings(codexRow).includes('1.[work]'));
  assert.deepEqual(
    findBars(codexRow).map((b) => [b.label, b.pct, b.width]),
    [['5h', '25%', 46], ['7d', '50%', 46]],
  );
});

test('TeamProxyHud actions: display [bracket] in notices while sending raw account.name to proxy', async () => {
  const hud = new TeamProxyHud();
  hostState.pool = 'claude';
  hud.pool = 'claude';
  hud.config = { port: 3456, apiKey: null, remoteClient: false, configPath: '/tmp/teamclaude.json' };
  const acc1 = { name: 'lt-1 [cine]', enabled: true, usable: true, quota: {} };
  const acc2 = { name: 'lt-2 [beta]', enabled: true, usable: true, quota: {} };
  hud.status = { currentAccount: 'lt-1 [cine]', accounts: [acc1, acc2] };

  const posted = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url, init = {}) => {
    const u = String(url);
    if (init.method === 'POST') {
      posted.push({ url: u, body: init.body ? JSON.parse(init.body) : null });
      if (u.endsWith('/teamproxy/use/auto')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ released: 'lt-2 [beta]', current: 'lt-1 [cine]' }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }
    return {
      ok: true,
      status: 200,
      json: async () => hud.status,
    };
  };

  try {
    const pending = [];
    const cx = {
      notify() {},
      stop_propagation() {},
      spawn(fn) { pending.push(Promise.resolve(fn(cx))); },
    };

    // 1) Disable confirmation notice shows [cine], keeps raw name in confirmDisable
    hud.runAccountAction('disable', acc1, cx);
    assert.equal(hud.confirmDisable.name, 'lt-1 [cine]');
    assert.ok(hud.notice.text.includes('[cine]') && !hud.notice.text.includes('lt-1'));

    // 2) Switch to acc2: notice shows [beta] and [cine], POST sends raw 'lt-2 [beta]'
    hud.runAccountAction('use', acc2, cx);
    await Promise.all(pending.splice(0));
    assert.equal(posted.length, 1);
    assert.equal(posted[0].url, 'http://127.0.0.1:3456/teamproxy/accounts/2/use');
    assert.deepEqual(posted[0].body, { name: 'lt-2 [beta]' });
    assert.ok(hud.notice.text.includes('[beta]') && hud.notice.text.includes('[cine]'));
    assert.ok(!hud.notice.text.includes('lt-1') && !hud.notice.text.includes('lt-2'));

    // 3) Auto command notice shows [beta] and [cine]
    hud.runPoolCommand('auto', cx);
    await Promise.all(pending.splice(0));
    assert.ok(hud.notice.text.includes('[beta]') && hud.notice.text.includes('[cine]'));
    assert.ok(!hud.notice.text.includes('lt-1') && !hud.notice.text.includes('lt-2'));
  } finally {
    globalThis.fetch = origFetch;
  }
});

test('TeamProxyHud displayOrder: usable first, then unavailable, then disabled; keeps order within bucket and configIndex', () => {
  const mixed = [
    { name: 'lt-1 [cine]', enabled: true, usable: true, order: 4, quota: { unified7d: 0.2 } },
    { name: 'lt-2 [kimron]', enabled: true, usable: false, order: 2, quota: { unified7d: 0.99 } },
    { name: 'lt-3 [car]', enabled: true, usable: false, order: 1, quota: { unified7d: 0.99 } },
    { name: 'lt-4 [next]', enabled: true, usable: true, order: 5, quota: { unified7d: 0.3 } },
    { name: 'lt-5 [off]', enabled: false, usable: true, order: 3, quota: { unified7d: 0.1 } },
  ];

  assert.deepEqual(
    displayOrder(mixed).map(({ configIndex, account }) => [configIndex, account.name]),
    [
      [1, 'lt-1 [cine]'],
      [4, 'lt-4 [next]'],
      [3, 'lt-3 [car]'],
      [2, 'lt-2 [kimron]'],
      [5, 'lt-5 [off]'],
    ],
  );

  // Without `order` (older proxy): bucket order still applies; received array order kept within each bucket.
  const noOrder = mixed.map(({ order: _order, ...rest }) => rest);
  assert.deepEqual(
    displayOrder(noOrder).map(({ configIndex, account }) => [configIndex, account.name]),
    [
      [1, 'lt-1 [cine]'],
      [4, 'lt-4 [next]'],
      [2, 'lt-2 [kimron]'],
      [3, 'lt-3 [car]'],
      [5, 'lt-5 [off]'],
    ],
  );

  const hud = new TeamProxyHud();
  hostState.pool = 'claude';
  hud.pool = 'claude';
  hud.status = { currentAccount: 'lt-1 [cine]', switchThreshold: 0.99, accounts: mixed };
  const tree = hud.render({}).__node;

  const rowIds = [];
  const walk = (node) => {
    if (!node || typeof node !== 'object') return;
    if (typeof node.props?.id === 'string' && node.props.id.startsWith('tp-acc-claude-')) {
      rowIds.push([node.props.id, collectStrings(node).find((s) => /^\d+\./.test(s))]);
    }
    if (Array.isArray(node.children)) node.children.forEach(walk);
  };
  walk(tree);
  assert.deepEqual(rowIds, [
    ['tp-acc-claude-1', '1.[cine]'],
    ['tp-acc-claude-4', '4.[next]'],
    ['tp-acc-claude-3', '3.[car]'],
    ['tp-acc-claude-2', '2.[kimron]'],
    ['tp-acc-claude-5', '5.[off]'],
  ]);
  // Original accounts array order is untouched.
  assert.deepEqual(hud.status.accounts.map((a) => a.name), mixed.map((a) => a.name));
});
