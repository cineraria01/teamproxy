// The Node tables draw exactly what the Python footer (src/hud/statusline.py) and Claude status line
// (statusline/statusline-teamclaude.py) drew on 2026-11-29: test/fixtures/footer-golden (five pools, 0/1/6
// accounts, limit/error/off/no-5h accounts, widths 80/120/160, colors on and off, proxy down, not installed).
// One deliberate change since (tp-footer-hide-no-session): in the Claude table a column no row has a value for is
// not drawn and a row without a value leaves blanks — lt-5's `Ses none`, and `End [ - ]` on lt-2/lt-4/lt-6, in
// claude/six and claude/throttled (24 lines, the same text once those cells are removed). The other pools are
// still the Python renders byte for byte.
process.env.TZ = 'Asia/Seoul';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const { readFileSync } = await import('node:fs');
const { claudeStatusText, fromRemote, normalize, renderPool } = await import('../src/hud/render.js');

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
