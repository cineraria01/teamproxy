// The Node tables draw exactly what the Python footer (src/hud/statusline.py) and Claude status line
// (statusline/statusline-teamclaude.py) drew on 2026-11-29: test/fixtures/footer-golden (five pools, 0/1/6
// accounts, limit/error/off/no-5h accounts, widths 80/120/160, colors on and off, proxy down, not installed).
// One deliberate change since (tp-footer-hide-no-session): in the Claude table a column no row has a value for is
// not drawn and a row without a value leaves blanks — lt-5's `Ses none`, and `End [ - ]` on lt-2/lt-4/lt-6, in
// claude/six and claude/throttled (24 lines, the same text once those cells are removed). Another deliberate change
// (tp-order-usable-first): displayOrder groups usable accounts above enabled-but-unavailable ones (and disabled last),
// keeping selection order within each bucket — in claude/throttled, active lt-6 moves above throttled lt-1. The other
// pools are still the Python renders byte for byte.
process.env.TZ = 'Asia/Seoul';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const { readFileSync } = await import('node:fs');
const { claudeRows, claudeStatusText, claudeTheme, displayAccountName, displayOrder, fitPool, fromRemote, normalize, renderPool } = await import('../src/hud/render.js');

const here = new URL('./fixtures/footer-golden/', import.meta.url);
const scenarios = JSON.parse(readFileSync(new URL('scenarios.json', here), 'utf8'));
const golden = JSON.parse(readFileSync(new URL('golden.json', here), 'utf8'));
const NOW = scenarios.now * 1000;
const clone = value => structuredClone(value);
const colorEnv = color => (color ? {} : { NO_COLOR: '1' });
const claude = (status, color, model) => claudeStatusText(model ? { model: { display_name: model } } : {},
  status === null || status === 'missing' ? status : normalize(clone(status)), { now: NOW, env: colorEnv(color) }).split('\n');

test('golden: every captured render is drawn byte for byte', () => {
  let checked = 0;
  for (const [key, want] of Object.entries(golden)) {
    const parts = key.split('/');
    const [pool, kind] = parts;
    const color = parts.includes('color');
    let got;
    if (pool === 'claude') {
      const status = kind === 'down' ? null : kind === 'missing' ? 'missing' : scenarios.status[`${pool}/${kind}`];
      got = claude(status, color, parts.at(-1) === 'model' ? 'Opus 5.5' : null);
    } else {
      got = renderPool(clone(scenarios.status[`${pool}/${kind}`]), { now: NOW, color, width: Number(parts[2]), pool });
    }
    assert.deepEqual(got, want, key);
    checked++;
  }
  assert.equal(checked, 92);
});

// tp-footer-model-route: the primary (lt-5 here) cannot take one model; the proxy sends just those requests to
// another account and says so in `modelRoutes`. Both rows get a tail after everything else on them.
const routed = routes => ({ ...clone(scenarios.status['claude/six']), modelRoutes: routes });
const plain = claude(scenarios.status['claude/six'], false);
const rowOf = (lines, name) => lines.findIndex(l => l.replace(/\x1b\[[0-9;]*m/g, '').includes(` ${name} `));

test('model routes: the primary row says the model is not served here, the receiving row says it is', () => {
  const lines = claude(routed([{ model: 'claude-mythos-5-2', reason: 'unsupported', account: 'lt-1', n: 1 }]), false);
  const primary = rowOf(lines, 'lt-5'); const target = rowOf(lines, 'lt-1');
  assert.ok(lines[primary].startsWith('>'));
  assert.equal(lines[primary].trimEnd(), `${plain[primary].trimEnd()} no mythos-5.2`);
  assert.equal(lines[target].trimEnd(), `${plain[target].trimEnd()} mythos-5.2 here`);
  // Every other row is the old row (padding aside): the tail is the first thing a narrow pane clips.
  lines.forEach((line, i) => {
    if (i !== primary && i !== target) assert.equal(line.trimEnd(), plain[i].trimEnd(), `row ${i}`);
    assert.ok(line.startsWith(plain[i].trimEnd()), `row ${i} keeps its cells in front`);
  });
});

test('model routes: no receiving account, the Fable window, several routes, short names, colors', () => {
  let lines = claude(routed([{ model: 'claude-mythos-5-2', reason: 'unsupported', account: null, n: null }]), false);
  assert.match(lines[rowOf(lines, 'lt-5')].trimEnd(), / no mythos-5\.2 \(no account\)$/);

  lines = claude(routed([
    { model: 'claude-sonnet-4-5-20250929', reason: 'unsupported', account: 'lt-3', n: 3 },
    { model: null, window: '7d_oi', reason: 'weekly', account: 'lt-3', n: 3 },
  ]), false);
  assert.match(lines[rowOf(lines, 'lt-5')].trimEnd(), / no sonnet-4\.5, no Fbl$/);
  assert.match(lines[rowOf(lines, 'lt-3')].trimEnd(), / sonnet-4\.5 here, Fbl here$/);

  // Painted: the tail is magenta, the cells before it unchanged.
  const colored = claude(routed([{ model: 'claude-fable-5[1m]', reason: 'unsupported', account: 'lt-1', n: 1 }]), true);
  const before = claude(scenarios.status['claude/six'], true);
  const i = rowOf(colored, 'lt-1');
  assert.ok(colored[i].includes('\x1b[35mfable-5 here\x1b[0m'));
  assert.equal(colored[i].replace(/ \x1b\[35mfable-5 here\x1b\[0m(\x1b\[48;5;\d+m)?/, '').replace(/ *(\x1b\[0m)?$/, ''),
    before[i].replace(/ *(\x1b\[0m)?$/, ''));

  // An old proxy (no field) and an empty list draw the golden table.
  assert.deepEqual(claude(routed([]), false), plain);
});

test('model routes ride client mode: fromRemote keeps them', () => {
  const remote = {
    pool: 'claude',
    accounts: [{ n: 1, name: 'lt-1', active: false, state: 'ready' }, { n: 2, name: 'lt-3', active: true, state: 'ready' }],
    modelRoutes: [{ model: 'claude-mythos-5-2', reason: 'unsupported', account: 'lt-1', n: 1 }],
  };
  assert.deepEqual(fromRemote(remote).modelRoutes, remote.modelRoutes);
});

test('client mode: fiveHourWindow false on every account drops the Ses column; an unmeasured one or an old proxy keeps it', () => {
  const account = (n, extra) => ({ n, name: `lt-${n}`, active: n === 1, state: 'ready', usable: true,
    session: null, weekly: { pct: 10 * n, resetsAt: null }, fable: null, end: null, ...extra });
  const draw = accounts => claudeStatusText({}, normalize(fromRemote({ pool: 'claude', accounts })),
    { now: NOW, env: colorEnv(false) }).split('\n');
  const allUltra = draw([1, 2, 3, 4, 5, 6].map(n => account(n, { fiveHourWindow: false })));
  assert.equal(allUltra.length, 7);
  assert.ok(allUltra.every(row => !row.includes('Ses')), allUltra.join('\n'));
  // One account not measured yet (null): the column stays, that row draws Ses [ - ].
  const mixed = draw([account(1, { fiveHourWindow: false }), account(2, { fiveHourWindow: null })]);
  assert.equal(mixed.filter(row => row.includes('Ses [')).length, 2, mixed.join('\n'));
  // An old proxy sends no fiveHourWindow: the same table as before, every row keeps Ses [ - ].
  const old = draw([account(1), account(2)]);
  assert.equal(old.filter(row => row.includes('Ses [')).length, 3, old.join('\n'));
  assert.equal('sessionWindowStated' in fromRemote({ pool: 'claude', accounts: [account(1)] }).accounts[0].quota, false);
  // true rides along too (the same value app JSON carries).
  assert.equal(fromRemote({ pool: 'claude', accounts: [account(1, { fiveHourWindow: true })] }).accounts[0].quota
    .sessionWindowStated, true);
});

test('displayAccountName: brackets present, absent, whitespace, empty brackets', () => {
  assert.equal(displayAccountName('lt-1 [cine]'), '[cine]');
  assert.equal(displayAccountName('lt-2 [한글계정]'), '[한글계정]');
  assert.equal(displayAccountName('[solo]'), '[solo]');
  assert.equal(displayAccountName('lt-1 [a] [b]'), '[a]');
  assert.equal(displayAccountName('lt-1'), 'lt-1');
  assert.equal(displayAccountName('  lt-1 [cine]  '), '[cine]');
  assert.equal(displayAccountName('  lt-1  '), 'lt-1');
  assert.equal(displayAccountName('lt-1 [ cine ]'), '[cine]');
  assert.equal(displayAccountName('lt-1 []'), 'lt-1 []');
  assert.equal(displayAccountName('lt-1 [   ]'), 'lt-1 [   ]');
  assert.equal(displayAccountName(''), '');
  assert.equal(displayAccountName('   '), '');
  assert.equal(displayAccountName(null), '');
  assert.equal(displayAccountName(undefined), '');
});

test('bracketed display names in renderPool, fitPool, and claudeRows keep raw names for selection and cursor', () => {
  const mkAccount = (name, order, extra = {}) => ({
    name,
    accountUuid: `uuid-${order}`,
    enabled: true,
    usable: true,
    status: 'active',
    order,
    planType: 'pro',
    quota: { unified5h: 0.1 * order, unified7d: 0.2 * order, unified7dFable: 0.05 * order },
    ...extra,
  });
  const data = {
    currentAccount: 'lt-1 [cine]',
    manualAccount: { name: '  lt-2 [ work ]  ', n: 2 },
    switchThreshold: 0.98,
    accounts: [
      mkAccount('lt-1 [cine]', 1, { rank: 1 }),
      mkAccount('  lt-2 [ work ]  ', 2),
      mkAccount('lt-3', 3),
    ],
  };

  // renderPool: displays [cine] / [work] / lt-3 with number prefix; matches current, manual and cursor by raw name
  const poolRows = renderPool(data, { now: NOW, color: false, width: 120, pool: 'codex', cursor: '  lt-2 [ work ]  ' });
  const poolText = poolRows.map(l => l.replace(/\x1b\[[0-9;]*m/g, '')).join('\n');
  assert.match(poolText, /^> 1\.\[cine\] #1 /m);
  assert.match(poolText, /^  2\.\[work\] .* manual$/m);
  assert.match(poolText, /^  3\.lt-3 /m);
  assert.doesNotMatch(poolText, /lt-1|lt-2/);
  assert.match(poolRows.find(l => l.includes('2.[work]')), /\x1b\[7m2\.\[work\] +\x1b\[27m/);

  // fitPool compact: displays [cine] / [work] / lt-3 with number prefix
  const compact = fitPool(data, { now: NOW, pool: 'codex', maxLines: 2, width: 120 }).join('\n');
  assert.match(compact, />1\.\[cine\] /);
  assert.match(compact, /2\.\[work\] .* manual/);
  assert.match(compact, /3\.lt-3 /);
  assert.doesNotMatch(compact, /lt-1|lt-2/);

  // claudeRows: displays [cine] / [work] / lt-3; matches current, cursor, manual and modelRoutes by raw name
  const claudeData = normalize({
    ...structuredClone(data),
    modelRoutes: [{ model: 'claude-mythos-5-2', reason: 'unsupported', account: 'lt-3', n: 3 }],
  });
  const cRows = claudeRows(claudeData, { now: NOW, theme: claudeTheme({ NO_COLOR: '1' }), cursor: '  lt-2 [ work ]  ' });
  const cText = cRows.map(l => l.replace(/\x1b\[[0-9;]*m/g, '').trimEnd()).join('\n');
  assert.match(cText, /^> 1\. \[cine\] #1 /m);
  assert.match(cText, /^> 1\. \[cine\].*no mythos-5\.2$/m);
  assert.match(cText, /^  2\. \[work\] .* manual$/m);
  assert.match(cText, /^  3\. lt-3 .* mythos-5\.2 here$/m);
  assert.doesNotMatch(cText, /lt-1|lt-2/);
  assert.match(cRows.find(l => l.includes('2. ')), /\x1b\[7m\[work\] +\x1b\[27m/);
});

test('displayOrder: usable first, then unavailable (limit/wait/cool/error), then disabled; preserves order within bucket and n', () => {
  const mixed = [
    { name: 'lt-1 [cine]', enabled: true, usable: true, status: 'active', order: 4, rank: 2, quota: { unified5h: 0.1, unified7d: 0.2 } },
    { name: 'lt-2 [kimron]', enabled: true, usable: false, status: 'active', order: 2, rank: 1, quota: { unified5h: 0.99, unified7d: 0.99 } },
    { name: 'lt-3 [car]', enabled: true, usable: false, status: 'active', order: 1, rank: 1, quota: { unified5h: 0.99, unified7d: 0.99 } },
    { name: 'lt-4 [next]', enabled: true, usable: true, status: 'active', order: 5, quota: { unified5h: 0.2, unified7d: 0.3 } },
    { name: 'lt-5 [off]', enabled: false, usable: true, status: 'active', order: 3, quota: { unified5h: 0.0, unified7d: 0.1 } },
  ];
  assert.deepEqual(
    displayOrder(mixed).map(({ n, account }) => [n, account.name]),
    [
      [1, 'lt-1 [cine]'],
      [4, 'lt-4 [next]'],
      [3, 'lt-3 [car]'],
      [2, 'lt-2 [kimron]'],
      [5, 'lt-5 [off]'],
    ],
  );
  // Without `order`: bucket order still applies; received array order kept within each bucket.
  const noOrder = mixed.map(({ order: _order, ...rest }) => rest);
  assert.deepEqual(
    displayOrder(noOrder).map(({ n, account }) => [n, account.name]),
    [
      [1, 'lt-1 [cine]'],
      [4, 'lt-4 [next]'],
      [2, 'lt-2 [kimron]'],
      [3, 'lt-3 [car]'],
      [5, 'lt-5 [off]'],
    ],
  );

  const data = { currentAccount: 'lt-1 [cine]', switchThreshold: 0.99, accounts: mixed };
  const cLines = claudeRows(normalize(structuredClone(data)), { now: NOW, theme: claudeTheme({ NO_COLOR: '1' }) });
  assert.ok(cLines[0].includes('FLEET'), 'FLEET stays first');
  assert.deepEqual(
    cLines.slice(1).map(l => /^\s*[> ]?\s*(\d+\.\s+\[[^\]]+\])/.exec(l)?.[1]),
    ['1. [cine]', '4. [next]', '3. [car]', '2. [kimron]', '5. [off]'],
  );

  const pLines = renderPool(structuredClone(data), { now: NOW, color: false, width: 120, pool: 'codex' });
  assert.ok(pLines[1].includes('FLEET'), 'FLEET stays under header');
  assert.deepEqual(
    pLines.slice(2).map(l => /^[> ] (\d+\.\[[^\]]+\])/.exec(l)?.[1]),
    ['1.[cine]', '4.[next]', '3.[car]', '2.[kimron]', '5.[off]'],
  );

  const compact = fitPool(structuredClone(data), { now: NOW, color: false, maxLines: 2, width: 200, pool: 'codex' });
  assert.deepEqual(
    compact[1].split(' | ').map(c => /^[>*]?(\d+\.\[[^\]]+\])/.exec(c)?.[1]),
    ['1.[cine]', '4.[next]', '3.[car]', '2.[kimron]', '5.[off]'],
  );
});
