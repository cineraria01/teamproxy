// The Node account footer (src/hud/footer.js): keys → the existing /teamproxy commands, the table it draws, its
// pane size and its end when the launcher is gone. Acceptance criteria 1–8 of the 2026-11-29 footer design
// (switching accounts from the footer) are the tests named "기준 N".
process.env.TZ = 'Asia/Seoul';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const http = (await import('node:http')).default;
const { once } = await import('node:events');
const { spawn } = await import('node:child_process');
const { existsSync, mkdtempSync, readFileSync, writeFileSync } = await import('node:fs');
const { tmpdir } = await import('node:os');
const { join } = await import('node:path');
const { fileURLToPath } = await import('node:url');
const { setTimeout: delay } = await import('node:timers/promises');
const { createFooter, parseArgs, parseKeys } = await import('../src/hud/footer.js');
const { renderPool, claudeRows, claudeTheme, normalize } = await import('../src/hud/render.js');
const { listen, serveOnFreePort } = await import('./helpers/ports.js');
const { stopChild } = await import('./helpers/stop-child.js');

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const ENTRY = join(ROOT, 'src/index.js');
const scenarios = JSON.parse(readFileSync(join(ROOT, 'test/fixtures/footer-golden/scenarios.json'), 'utf8'));
const NOW = scenarios.now * 1000;
const KEY = 'tc-footer-proxy-key-0123456789';
const plain = text => text.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '');

/** A stand-in proxy: GET /teamclaude/status from `status`, POSTs recorded and answered by `answer`. */
async function fakeProxy(t, status, { answer = () => [200, { ok: true }], key = KEY } = {}) {
  const posts = []; const gets = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', chunk => { body += chunk; });
    req.on('end', () => {
      const send = (code, payload) => { res.writeHead(code, { 'content-type': 'application/json' }); res.end(JSON.stringify(payload)); };
      if (key && req.headers['x-api-key'] !== key) return send(401, { type: 'error', error: { type: 'authentication_error' } });
      if (req.method === 'GET' && req.url === '/teamclaude/status') { gets.push(req.headers); return send(200, status.current); }
      if (req.method === 'POST') {
        posts.push({ path: req.url, body: body ? JSON.parse(body) : null, headers: req.headers });
        const [code, payload] = answer(req.url, body ? JSON.parse(body) : null);
        return send(code, payload);
      }
      send(404, {});
    });
  });
  const port = await listen(server);
  t.after(() => new Promise(resolve => server.close(resolve)));
  const dir = mkdtempSync(join(tmpdir(), 'tp-footer-'));
  const configPath = join(dir, 'config.json');
  writeFileSync(configPath, JSON.stringify({ proxy: { port, ...(key ? { apiKey: key } : {}) }, accounts: [] }));
  return { port, posts, gets, configPath, dir };
}

function footerFor(pool, configPath, { columns = 120, rows = 0, now = () => NOW, color = false, ...rest } = {}) {
  const frames = [];
  const size = { columns, rows };
  const footer = createFooter({
    pool, configPath, color, now, env: { NO_COLOR: color ? undefined : '1' },
    io: { write: text => frames.push(text), columns: () => size.columns, rows: () => size.rows }, ...rest,
  });
  const screen = () => plain(frames.at(-1) ?? '').split('\n');
  return { footer, frames, size, screen };
}

const six = pool => structuredClone(scenarios.status[`${pool}/six`]);

test('keys: arrows (both cursor modes), j/k, Enter, Esc, digits, Ctrl+C', () => {
  assert.deepEqual(parseKeys(Buffer.from('\x1b[A\x1bOB' + 'jk\r\n5' + '\x1b' + '\x03')),
    ['up', 'down', 'down', 'up', 'enter', 'enter', '5', 'esc', 'quit']);
  assert.deepEqual(parseKeys(Buffer.from('\x1b[1;5C0eR')), ['0', 'e', 'R']);
  // A whole control sequence is one thing to drop — an SGR mouse report or paste marks never become digit keys.
  assert.deepEqual(parseKeys(Buffer.from('\x1b[<0;12;3M\x1b[<0;12;3m\x1b[200~x\x1b[201~\x1b[?1;2c\x1bOP')), ['x']);
  assert.equal(parseArgs(['--pool', 'nope']), null);
  assert.equal(parseArgs(['--pool', 'codex', '--parent-pid', 'x']), null);
  assert.deepEqual(parseArgs(['--pool', 'grok', '--parent-pid', '42', '--pane-file', '/p', '--pin', '2']),
    { pool: 'grok', config: null, parentPid: 42, paneFile: '/p', pin: 2, plain: false, once: false });
});

test('기준 6: without keys the table is the one the footer drew before, plus the key line, every tick', async t => {
  for (const pool of ['codex', 'agy', 'grok', 'cursor']) {
    const status = { current: six(pool) };
    const { configPath } = await fakeProxy(t, status);
    const { footer, screen, frames } = footerFor(pool, configPath, { columns: 120 });
    await footer.tick();
    const want = renderPool(six(pool), { now: NOW, color: false, width: 120, pool });
    assert.deepEqual(screen().slice(0, -1), want, pool);
    assert.match(screen().at(-1), /↑↓ 고르기 · Enter 이 계정 쓰기 · 1~6 바로 · 0 자동으로 · e 켜기\/끄기 · R 다시 재기 · Esc 숨기기/);
    assert.equal(screen().length, want.length + 1);
    // Each tick reads the proxy again and redraws.
    status.current.accounts[0].quota.unified5h = 0.5;
    await footer.tick();
    assert.equal(frames.length, 2);
    assert.match(screen().find(l => l.includes('1.lt-1')), /50%/);
  }
  // Claude: the status line's own table (the same function draws both).
  const status = { current: six('claude') };
  const { configPath } = await fakeProxy(t, status);
  const { footer, screen, size } = footerFor('claude', configPath, { columns: 160 });
  await footer.tick();
  const want = claudeRows(normalize(six('claude')), { now: NOW, theme: claudeTheme({ NO_COLOR: '1' }) });
  assert.deepEqual(screen().slice(0, -1), want);
  // A resized pane draws at its new width at once (main() redraws on the terminal's resize event).
  size.columns = 60;
  footer.draw();
  assert.ok(screen().at(-1).length <= 60);
});

test('no 5-hour window on any account: no Ses column, so the row tail fits a pane the old table clipped', async t => {
  // The user's six accounts (all Ultra) with a model route on the primary (lt-5): the tail is the last thing on the row.
  const ultra = keep => {
    const data = six('claude');
    data.accounts.forEach((a, i) => { a.quota = { ...a.quota, sessionWindowStated: i === keep ? undefined : false }; });
    data.modelRoutes = [{ model: 'claude-mythos-5-2', reason: 'unsupported', account: 'lt-1', n: 1 }];
    return data;
  };
  const rowOf = lines => lines.find(l => l.includes(' lt-5 '));
  const all = rowOf(claudeRows(normalize(ultra(-1)), { now: NOW, theme: claudeTheme({ NO_COLOR: '1' }) })).trimEnd();
  // lt-2 has nothing measured (no stated window): the column stays, exactly one column wider.
  const kept = rowOf(claudeRows(normalize(ultra(1)), { now: NOW, theme: claudeTheme({ NO_COLOR: '1' }) })).trimEnd();
  assert.doesNotMatch(all, /Ses|none/);
  assert.equal(kept.length - all.length, 'Ses [            ] '.length);
  // The terminal clips what is wider than the pane: in a pane of `all.length` cells the tail shows only without the column.
  for (const [data, fits] of [[ultra(-1), true], [ultra(1), false]]) {
    const { configPath } = await fakeProxy(t, { current: data });
    const { footer, screen } = footerFor('claude', configPath, { columns: all.length });
    await footer.tick();
    const row = rowOf(screen()).trimEnd();
    assert.ok(row.endsWith('no mythos-5.2'), row);
    assert.equal(row.length <= all.length, fits, row);
  }
});

test('기준 7: five pools, same keys; all five say "다음 요청부터"', async t => {
  for (const pool of ['claude', 'codex', 'agy', 'grok', 'cursor']) {
    const status = { current: six(pool) };
    const { configPath, posts } = await fakeProxy(t, status);
    const { footer, screen } = footerFor(pool, configPath);
    await footer.tick();
    await footer.key('1');
    assert.deepEqual(posts.map(p => [p.path, p.body]), [['/teamproxy/accounts/1/use', { name: 'lt-1' }]], pool);
    assert.equal(posts[0].headers['x-api-key'], KEY);
    const line = screen().at(-1);
    assert.match(line, /✓ 이 계정 쓰기: lt-1 — 다음 요청부터 lt-1 \(처리 중인 요청은 lt-5에서 끝남\)/, pool);
    await footer.key('esc');
    await footer.key('0'); // no cursor needed: back to the automatic order for the whole pool
    await footer.key('R');
    assert.deepEqual(posts.slice(1).map(p => [p.path, p.body]), [
      ['/teamproxy/use/auto', null],
      ['/teamproxy/reload', null],
    ], pool);
  }
});

test('cursor: drawn on the account name, follows the name when the order changes, Esc hides it', async t => {
  const status = { current: six('codex') };
  const { configPath, posts } = await fakeProxy(t, status);
  const { footer, frames, screen } = footerFor('codex', configPath, { color: true });
  await footer.tick();
  await footer.key('up'); // starts on the current account (lt-5, row "> 5.")
  assert.match(frames.at(-1), /\x1b\[7m5\.lt-5 #1 +\x1b\[27m/);
  await footer.key('down');
  assert.match(frames.at(-1), /\x1b\[7m1\.lt-1 +\x1b\[27m/);
  // lt-1 moves to the end of the order: the cursor stays on lt-1, and Enter sends lt-1's number.
  status.current.accounts[0].order = 9;
  await footer.tick();
  assert.match(frames.at(-1), /\x1b\[7m1\.lt-1 +\x1b\[27m/);
  // Its number changes too (the config was reordered): the POST uses the number in a status read at the key.
  status.current.accounts.push(status.current.accounts.shift());
  await footer.key('enter');
  assert.deepEqual(posts.map(p => [p.path, p.body.name]), [['/teamproxy/accounts/6/use', 'lt-1']]);
  await footer.key('esc');
  assert.doesNotMatch(frames.at(-1), /\x1b\[7m/);
  assert.ok(!screen().some(l => l.includes('고르기')), 'the key line is hidden too');
});

test('claude N\'s pin (--pin) marks that row (as the status line)', async t => {
  const status = { current: { currentAccount: 'a',
    accounts: [{ name: 'a', quota: {} }, { name: 'b', quota: {} }] } };
  const { configPath } = await fakeProxy(t, status);
  const pinned = footerFor('claude', configPath, { pin: 2 });
  await pinned.footer.tick();
  assert.ok(pinned.screen().some(l => l.startsWith('> 2. b')), pinned.screen().join('\n'));
});

test('기준 3: Enter on an account at its limit asks the proxy (which measures it once) and says why, with the reset; off/error ask nothing',
  async t => {
  const status = { current: six('claude') };
  const { configPath, posts } = await fakeProxy(t, status, {
    answer: (path, body) => [409, { error: 'account_unusable', n: 3, name: body.name, reason: 'limit' }],
  });
  const before = readFileSync(configPath, 'utf8');
  const { footer, screen } = footerFor('claude', configPath);
  await footer.tick();
  await footer.key('3'); // lt-3: usable false, 5h 99% (40m), 7d 98% (2d1h)
  assert.deepEqual(posts.map(p => [p.path, p.body]), [['/teamproxy/accounts/3/use', { name: 'lt-3' }]]);
  assert.equal(readFileSync(configPath, 'utf8'), before);
  assert.match(screen().at(-1), /✗ lt-3: 지금 못 씀 — 한도\(99%\) — 리셋 40m 뒤 \(방금 다시 쟀음\)/);
  posts.length = 0;
  await footer.key('2'); // disabled
  assert.match(screen().at(-1), /✗ lt-2: 지금 못 씀 — 꺼진 계정 — e로 먼저 켜세요/);
  await footer.key('4'); // error
  assert.match(screen().at(-1), /✗ lt-4: 지금 못 씀 — 오류 상태\(auth-revoked\)/);
  assert.deepEqual(posts, []);
});

test('the result line goes after 10 seconds; e asks once more before disabling, enables at once', async t => {
  let clock = NOW;
  const status = { current: six('codex') };
  const { configPath, posts } = await fakeProxy(t, status);
  const { footer, screen } = footerFor('codex', configPath, { now: () => clock });
  await footer.tick();
  await footer.key('1');
  assert.match(screen().at(-1), /✓ 이 계정 쓰기/);
  clock += 9_000; footer.draw();
  assert.match(screen().at(-1), /✓ 이 계정 쓰기/);
  clock += 1_000; footer.draw();
  assert.match(screen().at(-1), /↑↓ 고르기/);
  await footer.key('e');
  assert.match(screen().at(-1), /e를 한 번 더 누르면 lt-1 끔/);
  assert.equal(posts.length, 1);
  await footer.key('e');
  assert.deepEqual(posts.at(-1), { ...posts.at(-1), path: '/teamproxy/accounts/1/disable', body: { name: 'lt-1' } });
  assert.match(screen().at(-1), /✓ 끔: lt-1/);
  // Another key between the two presses cancels.
  await footer.key('e'); await footer.key('down'); await footer.key('e');
  assert.equal(posts.length, 2);
  await footer.key('up'); // back from lt-6 to lt-1
  status.current.accounts[0].enabled = false;
  await footer.tick();
  await footer.key('e');
  assert.equal(posts.at(-1).path, '/teamproxy/accounts/1/enable');
});

test('a proxy that answers 409 account_changed: "다시 고르세요"; a proxy without the name check: done', async t => {
  const status = { current: six('codex') };
  const { configPath, posts } = await fakeProxy(t, status, {
    answer: () => [409, { error: 'account_changed', message: 'account 1 is no longer lt-1' }],
  });
  const { footer, screen } = footerFor('codex', configPath);
  await footer.tick();
  await footer.key('1');
  assert.equal(posts.length, 1);
  assert.match(screen().at(-1), /✗ 계정 목록이 바뀌었습니다 — 다시 고르세요/);
  // The same answer in the proxy's usual error shape.
  const other = await fakeProxy(t, status, { answer: () => [409, { type: 'error', error: { type: 'account_changed' } }] });
  const second = footerFor('codex', other.configPath);
  await second.footer.tick();
  await second.footer.key('1');
  assert.match(second.screen().at(-1), /계정 목록이 바뀌었습니다/);
  // A name that is no longer in the status at the key: nothing is sent.
  const third = footerFor('codex', configPath);
  await third.footer.tick();
  await third.footer.key('up');
  status.current.accounts = status.current.accounts.filter(a => a.name !== 'lt-5');
  await third.footer.key('enter');
  assert.equal(posts.length, 1);
  assert.match(third.screen().at(-1), /계정 목록이 바뀌었습니다/);
});

test('the footer resizes its own pane to its rows (the rows the terminal has, not a lagging report)', async t => {
  const status = { current: six('codex') };
  const { configPath } = await fakeProxy(t, status);
  let clock = NOW;
  const sent = [];
  let paneId = null;
  const term = {};
  // Like Herdr: rows = (px - chrome) / row height, at least one; here 13 px rows (an app zoomed out), not 20.
  const herdr = { resize(pane, px) { sent.push([pane, px]); term.size.rows = Math.max(1, Math.floor((px - 60) / 13)); } };
  const { footer, size, screen } = footerFor('codex', configPath, { rows: 15, now: () => clock, herdr, pane: () => paneId });
  term.size = size;
  await footer.tick();
  assert.deepEqual(sent, [], 'no pane id yet (the launcher writes it after the split): nothing sent');
  paneId = 'p-foot';
  footer.draw();
  const want = screen().length;
  assert.equal(want, 9);
  assert.deepEqual(sent, [['p-foot', 60 + 20 * want]]);
  assert.equal(size.rows, 13);
  footer.draw();
  assert.equal(sent.length, 1, 'waits for a resize to land before judging it');
  clock += 1_000; footer.draw();
  assert.equal(size.rows, want, `corrected from the rows it really got: ${JSON.stringify(sent)}`);
  clock += 1_000; footer.draw();
  assert.equal(sent.length, 2, 'right size: nothing more');
  // The table grows (a new account): the pane follows; so it does when it shrinks.
  status.current.accounts.push({ ...status.current.accounts[0], name: 'lt-7', accountUuid: 'uuid-7', order: 7 });
  await footer.tick();
  clock += 1_000; footer.draw();
  assert.equal(size.rows, want + 1);
  status.current.accounts.pop();
  await footer.tick();
  clock += 1_000; footer.draw();
  assert.equal(size.rows, want);
  // A Herdr that never applies a resize: at most four tries for one size, and never exponential blow-up.
  herdr.resize = (pane, px) => { sent.push([pane, px]); };
  status.current.accounts.pop();
  const count = sent.length;
  await footer.tick();
  for (let i = 0; i < 8; i++) { clock += 1_000; footer.draw(); }
  assert.equal(sent.length - count, 4);
  for (const [, px] of sent.slice(count)) assert.ok(px <= 420, `unexpected runaway px: ${px}`);
});

test('fit() never blows up exponentially when Herdr ignores or delays resizes on a short/background pane', async t => {
  const status = { current: { currentAccount: 'a-1', accounts: [
    { name: 'a-1', quota: {} }, { name: 'a-2', quota: {} },
  ] } };
  const { configPath } = await fakeProxy(t, status);
  let clock = NOW;
  const sent = [];
  // Herdr never changes `rows` (stays 2 while table needs 5 rows — exact reproduction of the 1158px runaway bug).
  const herdr = { resize(pane, px) { sent.push([pane, px]); } };
  const { footer, size, screen } = footerFor('agy', configPath, { rows: 2, now: () => clock, herdr, pane: () => 'p-agy' });
  await footer.tick();
  const want = screen().length;
  assert.equal(want, 5);
  for (let i = 0; i < 6; i++) { clock += 1_000; footer.draw(); }
  assert.equal(sent.length, 4);
  // Every retry must stay bounded at the formula height (160px), never compounding into 372 -> 746 -> 1158px.
  assert.deepEqual(sent.map(([, px]) => px), [160, 160, 160, 160]);
  // Once the pane actually responds to a resize later (e.g. tab comes back to foreground and emits resize),
  // calibration resumes cleanly and stays within hard upper bounds.
  footer.state.resize.tries = 0;
  footer.state.resize.until = 0;
  size.rows = 1; // changed from 2 -> 1 (extreme giant font / tiny pane)
  footer.draw();
  assert.ok(sent.at(-1)[1] <= 60 + 32 * want && sent.at(-1)[1] <= 420, `capped height expected, got ${sent.at(-1)[1]}`);
});

test('the footer ends when the launcher is gone (SIGKILL, OOM): no orphan pane', async t => {
  const status = { current: six('grok') };
  const { configPath } = await fakeProxy(t, status);
  const child = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 60000)']);
  const exits = [];
  const { footer } = footerFor('grok', configPath, { parentPid: child.pid, onExit: (code, why) => exits.push([code, why]) });
  await footer.tick();
  assert.deepEqual(exits, []);
  child.kill('SIGKILL');
  await once(child, 'exit');
  await footer.tick();
  assert.deepEqual(exits, [[0, 'parent']], 'the program then closes its own pane (test/hud/test_lifecycle.py)');
  // The real program: a dead --parent-pid ends it within about a second, Codex's cache row included.
  const gone = spawn(process.execPath, ['-e', '0']);
  await once(gone, 'exit');
  const footerProcess = spawn(process.execPath, [join(ROOT, 'src/hud/footer.js'), '--pool', 'codex', '--config', configPath,
    '--parent-pid', String(gone.pid)], { stdio: ['ignore', 'pipe', 'pipe'] });
  const started = performance.now();
  const [code] = await once(footerProcess, 'exit');
  assert.equal(code, 0);
  assert.ok(performance.now() - started < 5000);
});

test('one-shot print: the table, no key line; exit 1 when the proxy does not answer', async t => {
  const status = { current: six('grok') };
  const { configPath, dir } = await fakeProxy(t, status);
  const run = config => new Promise(resolve => {
    const child = spawn(process.execPath, [join(ROOT, 'src/hud/footer.js'), '--pool', 'grok', '--config', config, '--once'],
      { env: { ...process.env, COLUMNS: '120' } });
    let out = '';
    child.stdout.on('data', chunk => { out += chunk; });
    child.on('exit', code => resolve({ code, out }));
  });
  const ok = await run(configPath);
  assert.equal(ok.code, 0);
  assert.match(ok.out, /^TeamGrok \| 6 accounts/);
  assert.doesNotMatch(ok.out, /고르기/);
  const closed = join(dir, 'closed.json');
  writeFileSync(closed, JSON.stringify({ proxy: { port: 9 } }));
  const down = await run(closed);
  assert.equal(down.code, 1);
  assert.equal(down.out, 'TeamGrok: proxy unavailable or invalid status. Run: teamgrok server\n');
  const missing = await run(join(dir, 'missing.json'));
  assert.equal(missing.out, 'TeamGrok: config missing. Run: teamgrok login --name grok-1\n');
});

test('기준 8: the Python footer and its test are gone', () => {
  assert.equal(existsSync(join(ROOT, 'src/hud/statusline.py')), false);
  assert.equal(existsSync(join(ROOT, 'test/hud/test_statusline.py')), false);
  // Stage 2: the Claude status line too.
  for (const gone of ['statusline/statusline-teamclaude.py', 'statusline/statusline-wrapper.py', 'statusline/test_statusline.py']) {
    assert.equal(existsSync(join(ROOT, gone)), false, gone);
  }
  const scripts = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8')).scripts;
  assert.doesNotMatch(scripts['test:hud'], /test_statusline\.py/);
});

// ── against the real proxy (supervisor + worker, a fake upstream) ──

const SEVEN_DAYS = 7 * 86400;

/** Start `node src/index.js server` with six API-key accounts lt-1..lt-6 in front of a fake upstream. */
async function realProxy(t, { accounts, reevalIntervalMs = 300_000, quota = null } = {}) {
  const seen = [];
  const upstream = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      const key = req.headers['x-api-key'];
      seen.push(key);
      const k = Number(String(key).split('-').pop()) || 9;
      const reset = Math.floor(Date.now() / 1000) + SEVEN_DAYS - 3600 * (10 - k);
      res.writeHead(200, {
        'content-type': 'application/json',
        'anthropic-ratelimit-unified-status': 'allowed',
        'anthropic-ratelimit-unified-5h-utilization': '0.1',
        'anthropic-ratelimit-unified-5h-reset': String(Math.floor(Date.now() / 1000) + 3600),
        // lt-1's week resets first, so use-or-lose picks it.
        'anthropic-ratelimit-unified-7d-utilization': '0.2',
        'anthropic-ratelimit-unified-7d-reset': String(reset + 3600 * 2 * k),
      });
      res.end(JSON.stringify({ id: 'msg', type: 'message', role: 'assistant', content: [], model: 'claude-test',
        stop_reason: 'end_turn', usage: { input_tokens: 1, output_tokens: 1 } }));
    });
  });
  const upstreamPort = await listen(upstream);
  t.after(() => new Promise(resolve => upstream.close(resolve)));
  const dir = mkdtempSync(join(tmpdir(), 'tp-footer-real-'));
  const configPath = join(dir, 'config.json');
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  for (const name of ['TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_SESSION_SUPERVISED', 'TEAMCLAUDE_HUD']) delete env[name];
  let child = null;
  let log = '';
  t.after(() => child && stopChild(child));
  // The port is proven ours before any request: a number another test's proxy took would hang a keep-alive here.
  const { port } = await serveOnFreePort(async port => {
    writeFileSync(configPath, JSON.stringify({
      proxy: { port, host: '127.0.0.1', apiKey: KEY },
      upstream: `http://127.0.0.1:${upstreamPort}`,
      activeWarmup: false, tokenRefreshIntervalMs: 0, reevalIntervalMs,
      accounts: accounts ?? [1, 2, 3, 4, 5, 6].map(k => ({ name: `lt-${k}`, type: 'apikey', apiKey: `fixture-${k}` })),
    }), { mode: 0o600 });
    // The last run's quota snapshot (what a restart reads).
    if (quota) writeFileSync(join(dir, 'config.quota.json'), JSON.stringify(quota), { mode: 0o600 });
    child = spawn(process.execPath, [ENTRY, 'server'], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    log = '';
    child.stdout.on('data', c => { log += c; });
    child.stderr.on('data', c => { log += c; });
    return { configPath, child };
  }).catch(err => { throw new Error(`proxy did not start: ${err.message}\n${log}`); });
  const call = (path, { agent = false, method = 'GET', headers = {}, body } = {}) => new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path, method, agent, headers }, res => {
      let text = '';
      res.on('data', c => { text += c; });
      res.on('end', () => resolve({ status: res.statusCode, body: text }));
    });
    req.setTimeout(10_000, () => req.destroy(new Error(`no answer to ${method} ${path} in 10 s`))); // fail, never hang
    req.on('error', reject);
    req.end(body);
  });
  const message = agent => call('/v1/messages', { agent, method: 'POST', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: 'claude-test', max_tokens: 1, messages: [{ role: 'user', content: 'hi' }] }) });
  return { port, configPath, seen, call, message, log: () => log };
}

test('기준 1·2: key 5 → the same keep-alive connection\'s next request reaches the upstream with lt-5, and stays after re-evaluation',
  { timeout: 40_000 }, async t => {
    const proxy = await realProxy(t, { reevalIntervalMs: 200 });
    // Cold start: each unmeasured account takes one request (separate connections) before priority applies.
    for (let i = 0; i < 6; i++) assert.equal((await proxy.message(false)).status, 200);
    assert.deepEqual([...new Set(proxy.seen)].sort(), [1, 2, 3, 4, 5, 6].map(k => `fixture-${k}`));
    await delay(250);
    const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
    t.after(() => agent.destroy());
    await proxy.message(agent);
    assert.equal(proxy.seen.at(-1), 'fixture-1', 'use-or-lose: lt-1 resets first');
    const config = readFileSync(proxy.configPath, 'utf8');
    const { footer, screen } = footerFor('claude', proxy.configPath, { now: () => Date.now() });
    await footer.tick();
    const rows = () => screen().slice(1, -1); // account rows, FLEET and the key line left out
    const names = () => rows().map(l => /\d\. (lt-\d)/.exec(l)?.[1]);
    const before = names();
    assert.ok(rows().find(l => l.includes('lt-1')).startsWith('>'), screen().join('\n'));
    await footer.key('5');
    assert.match(screen().at(-1), /✓ 이 계정 쓰기: lt-5 — 다음 요청부터 lt-5 \(처리 중인 요청은 lt-1에서 끝남\)/);
    // One status read later `>` is on lt-5 with the manual tag; the order and the badges are as they were.
    const lt5 = rows().find(l => l.includes('lt-5'));
    assert.ok(lt5.startsWith('>') && / manual$/.test(lt5), screen().join('\n'));
    assert.deepEqual(names(), before);
    assert.ok(!screen().some(l => /#\d/.test(l)), 'no priority badge');
    await proxy.message(agent);
    assert.equal(proxy.seen.at(-1), 'fixture-5', 'the same connection moved to lt-5');
    assert.match(proxy.log(), /Connection moved from "lt-1" to "lt-5" \(the manual account\)/);
    // 기준 2: past the re-evaluation time it stays on lt-5.
    await delay(500);
    await proxy.message(agent);
    await delay(300);
    await proxy.message(agent);
    assert.deepEqual(proxy.seen.slice(-2), ['fixture-5', 'fixture-5']);
    assert.equal(readFileSync(proxy.configPath, 'utf8'), config, 'the config file is not touched');
  });

test('기준 4: 0 → back to the automatic order at once, the tag leaves; a priority set by hand stays; the config is never written',
  { timeout: 30_000 }, async t => {
    const proxy = await realProxy(t, {
      accounts: [1, 2, 3].map(k => ({ name: `lt-${k}`, type: 'apikey', apiKey: `fixture-${k}`, ...(k === 2 ? { priority: 0 } : {}) })),
    });
    const config = readFileSync(proxy.configPath, 'utf8');
    const { footer, screen } = footerFor('claude', proxy.configPath, { now: () => Date.now() });
    await footer.tick();
    assert.ok(screen().some(l => /^> 2\. lt-2 #1/.test(l)), screen().join('\n'));
    await footer.key('3');
    assert.ok(screen().some(l => /^> 3\. lt-3 .* manual$/.test(l)), screen().join('\n'));
    assert.ok(screen().some(l => /^ {2}2\. lt-2 #1/.test(l)), 'the hand-set priority keeps its badge');
    await footer.key('0');
    assert.match(screen().at(-1), /✓ 자동으로: lt-3 수동 풀림 — 지금 lt-2/);
    assert.ok(!screen().some(l => l.includes('manual')), screen().join('\n'));
    assert.ok(screen().some(l => /^> 2\. lt-2 #1/.test(l)), screen().join('\n'));
    await footer.key('0');
    assert.match(screen().at(-1), /✓ 이미 자동 순서입니다 \(지금 lt-2\)/);
    assert.equal(readFileSync(proxy.configPath, 'utf8'), config);
  });

test('기준 5: a keyed pool refuses a POST without the key (401); the footer\'s gets 200; no key, token or e-mail on screen; control characters as ?',
  { timeout: 30_000 }, async t => {
    const evil = 'evil\u001b]0;pwned\u0007x';
    const proxy = await realProxy(t, {
      accounts: [
        { name: 'one@example.com', type: 'apikey', apiKey: 'fixture-secret-1' },
        { name: evil, type: 'apikey', apiKey: 'fixture-secret-2' },
      ],
    });
    for (const path of ['/teamproxy/accounts/2/use', '/teamproxy/use/auto']) {
      assert.equal((await proxy.call(path, { method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ name: evil }) })).status, 401, path);
    }
    const config = readFileSync(proxy.configPath, 'utf8');
    const { footer, frames, screen } = footerFor('claude', proxy.configPath, { now: () => Date.now(), color: true });
    await footer.tick();
    await footer.key('2');
    assert.match(screen().at(-1), /✓ 이 계정 쓰기: evil\?\]0;pwned\?x/);
    assert.equal(readFileSync(proxy.configPath, 'utf8'), config);
    const everything = frames.join('');
    for (const secret of [KEY, 'fixture-secret-1', 'fixture-secret-2', '\u001b]0;', '\u0007']) {
      assert.ok(!everything.includes(secret), `screen carries ${JSON.stringify(secret)}`);
    }
    assert.ok(screen().some(l => l.includes('evil?]0;pwne')));
    assert.ok(!proxy.log().includes(KEY));
  });

// ── manual switchover (tp-manual-switch, 2026-11-29): the tag, `<pool> use`, a restart ──

test('the manual tag: last on the picked row in every pool (where a narrow pane clips first); none from an older proxy', () => {
  for (const pool of ['codex', 'agy', 'grok', 'cursor']) {
    const data = six(pool);
    const plainRows = renderPool(data, { now: NOW, width: 120, pool });
    const tagged = renderPool({ ...data, manualAccount: { name: 'lt-1', n: 1 } }, { now: NOW, width: 120, pool });
    const at = plainRows.findIndex(l => l.includes('1.lt-1'));
    assert.equal(tagged[at], `${plainRows[at]} manual`, pool);
    assert.deepEqual(tagged.filter((_, i) => i !== at), plainRows.filter((_, i) => i !== at), pool);
  }
  const theme = claudeTheme({ NO_COLOR: '1' });
  const data = normalize(six('claude'));
  const plainRows = claudeRows(data, { now: NOW, theme });
  const tagged = claudeRows({ ...data, manualAccount: { name: 'lt-1', n: 1 } }, { now: NOW, theme });
  const at = plainRows.findIndex(l => /\d\. lt-1 /.test(l));
  assert.match(tagged[at], / manual$/);
  assert.equal(tagged[at].replace(/ manual$/, ''), plainRows[at].trimEnd());
});

/** `node src/index.js <args>` against the proxy's config (clean env). */
function poolCli(configPath, argv) {
  const env = { ...process.env, TEAMCLAUDE_CONFIG: configPath };
  for (const name of ['TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_SESSION_SUPERVISED', 'TEAMCLAUDE_HUD']) delete env[name];
  return new Promise(resolve => {
    const child = spawn(process.execPath, [ENTRY, ...argv], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = ''; let stderr = '';
    child.stdout.on('data', c => { stdout += c; });
    child.stderr.on('data', c => { stderr += c; });
    child.on('close', code => resolve({ code, stdout, stderr }));
  });
}

test('teamclaude use <n|name> · use auto (local): the running server\'s pick, the status shows it, the config is never written',
  { timeout: 40_000 }, async t => {
    const proxy = await realProxy(t, {
      accounts: [1, 2, 3].map(k => ({ name: `lt-${k}`, type: 'apikey', apiKey: `fixture-${k}`, ...(k === 2 ? { enabled: false } : {}) })),
    });
    const config = readFileSync(proxy.configPath, 'utf8');
    const use = await poolCli(proxy.configPath, ['use', '3']);
    assert.equal(use.code, 0, use.stderr);
    assert.match(use.stdout, /Using "lt-3" now \(manual; the order is unchanged\)/);
    const status = await poolCli(proxy.configPath, ['status', '--json']);
    const parsed = JSON.parse(status.stdout);
    assert.deepEqual(parsed.manualAccount, { name: 'lt-3', n: 3 });
    assert.equal(parsed.currentAccount, 'lt-3');
    const byName = await poolCli(proxy.configPath, ['use', 'lt-1', '--json']);
    assert.deepEqual(JSON.parse(byName.stdout), { ok: true, account: 'lt-1', n: 1, manual: true, applied: 'live' });
    const off = await poolCli(proxy.configPath, ['use', 'lt-2']);
    assert.equal(off.code, 1);
    assert.match(off.stderr, /"lt-2" cannot be used now: it is disabled \(enable it first\)\. Nothing was changed\./);
    const offJson = await poolCli(proxy.configPath, ['use', '2', '--json']);
    assert.equal(JSON.parse(offJson.stdout).error, 'account_unusable');
    const missing = await poolCli(proxy.configPath, ['use', 'nope']);
    assert.equal(missing.code, 1);
    assert.match(missing.stderr, /Account "nope" not found \(1\.lt-1, 2\.lt-2, 3\.lt-3\)/);
    const auto = await poolCli(proxy.configPath, ['use', 'auto', '--json']);
    // Unmeasured accounts tie, and a tie rotates (_selectBest): either enabled account is the order's pick.
    const back = JSON.parse(auto.stdout);
    assert.deepEqual({ ...back, account: null }, { ok: true, released: 'lt-1', account: null, manual: false, applied: 'live' });
    assert.match(back.account, /^lt-[13]$/);
    const again = await poolCli(proxy.configPath, ['use', 'auto']);
    assert.match(again.stdout, new RegExp(`Already on the automatic order \\(now "${back.account}"\\)`));
    assert.equal(JSON.parse((await poolCli(proxy.configPath, ['status', '--json'])).stdout).manualAccount, null);
    assert.match(proxy.log(), /Manual account "lt-3" selected/);
    assert.match(proxy.log(), /Manual account "lt-1" selected \(was "lt-3"\)/);
    assert.match(proxy.log(), /Manual account "lt-1" released: auto requested/);
    assert.equal(readFileSync(proxy.configPath, 'utf8'), config);
    for (const r of [use, status, byName, off, auto]) assert.ok(!(r.stdout + r.stderr).includes(KEY));
  });

test('teamclaude use without a running server: refused, exit 1, nothing saved', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-use-down-'));
  const configPath = join(dir, 'config.json');
  const probe = http.createServer();
  const port = await listen(probe);
  await new Promise(resolve => probe.close(resolve)); // a port nothing listens on now
  writeFileSync(configPath, JSON.stringify({ proxy: { port, host: '127.0.0.1', apiKey: KEY }, accounts: [
    { name: 'lt-1', type: 'apikey', apiKey: 'fixture-1' }] }), { mode: 0o600 });
  const before = readFileSync(configPath, 'utf8');
  const r = await poolCli(configPath, ['use', '1']);
  assert.equal(r.code, 1);
  assert.match(r.stderr, /The server is not running/);
  const json = await poolCli(configPath, ['use', '1', '--json']);
  assert.equal(JSON.parse(json.stdout).error, 'not_running');
  assert.equal(readFileSync(configPath, 'utf8'), before);
});

test('restart: the pick comes back from the quota snapshot; one that cannot serve any more is dropped quietly',
  { timeout: 40_000 }, async t => {
    const accounts = [1, 2, 3].map(k => ({ name: `lt-${k}`, type: 'apikey', apiKey: `fixture-${k}` }));
    const kept = await realProxy(t, { accounts, quota: { manualAccount: { name: 'lt-3', accountUuid: null }, accounts: [] } });
    const status = JSON.parse((await poolCli(kept.configPath, ['status', '--json'])).stdout);
    assert.deepEqual(status.manualAccount, { name: 'lt-3', n: 3 });
    assert.equal(status.currentAccount, 'lt-3');
    assert.match(kept.log(), /Manual account "lt-3" restored from the last run/);
    const dropped = await realProxy(t, {
      accounts: accounts.map(a => (a.name === 'lt-3' ? { ...a, enabled: false } : a)),
      quota: { manualAccount: { name: 'lt-3', accountUuid: null }, accounts: [] },
    });
    assert.equal(JSON.parse((await poolCli(dropped.configPath, ['status', '--json'])).stdout).manualAccount, null);
    assert.doesNotMatch(dropped.log(), /Manual account/);
  });

test('footer: bracketed names show [label] in table and notices while sending raw account.name to proxy', async t => {
  const status = {
    current: {
      currentAccount: 'lt-1 [cine]',
      switchThreshold: 0.98,
      accounts: [
        { name: 'lt-1 [cine]', accountUuid: 'u1', enabled: true, usable: true, status: 'active', order: 1, quota: { unified5h: 0.1, unified7d: 0.2 } },
        { name: 'lt-2 [beta]', accountUuid: 'u2', enabled: true, usable: true, status: 'active', order: 2, quota: { unified5h: 0.2, unified7d: 0.3 } },
        { name: 'lt-3', accountUuid: 'u3', enabled: true, usable: true, status: 'active', order: 3, quota: { unified5h: 0.3, unified7d: 0.4 } },
      ],
    },
  };
  const { configPath, posts } = await fakeProxy(t, status, {
    answer: path => (path === '/teamproxy/use/auto'
      ? [200, { ok: true, released: 'lt-2 [beta]', current: 'lt-1 [cine]' }]
      : [200, { ok: true }]),
  });
  const { footer, screen } = footerFor('claude', configPath, { columns: 160 });
  await footer.tick();
  const tableText = screen().slice(0, -1).join('\n');
  assert.match(tableText, /> 1\. \[cine\]/);
  assert.match(tableText, /2\. \[beta\]/);
  assert.match(tableText, /3\. lt-3/);
  assert.doesNotMatch(tableText, /lt-1|lt-2/);

  // 2: manual use posts raw 'lt-2 [beta]' while notice displays [beta] and [cine]
  await footer.key('2');
  assert.deepEqual(posts[0], { path: '/teamproxy/accounts/2/use', body: { name: 'lt-2 [beta]' }, headers: posts[0].headers });
  assert.match(screen().at(-1), /✓ 이 계정 쓰기: \[beta\] — 다음 요청부터 \[beta\] \(처리 중인 요청은 \[cine\]에서 끝남\)/);

  // e (first press): disable confirmation shows [cine]
  await footer.key('up');
  await footer.key('e');
  assert.match(screen().at(-1), /e를 한 번 더 누르면 \[cine\] 끔/);

  // 0: auto release notice shows [beta] and [cine]
  await footer.key('0');
  assert.match(screen().at(-1), /✓ 자동으로: \[beta\] 수동 풀림 — 지금 \[cine\]/);
});
