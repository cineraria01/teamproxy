#!/usr/bin/env node
// Account footer of the five pool launchers (src/hud/launcher.py opens it as a Herdr split under the CLI).
//
// A thin screen over the proxy's own API (the proxy is the only place that holds account state): every two seconds
// it reads GET /teamclaude/status and draws the table (src/hud/render.js, the drawing the Claude status line uses
// too); a key sends one of the existing commands — POST /teamproxy/accounts/<n>/use (Enter, 1–9: use this account
// now, the order unchanged) and POST /teamproxy/use/auto (0), the same running-state switch as `<pool> use`;
// POST /teamproxy/accounts/<n>/enable|disable and POST /teamproxy/reload, the same as `<pool> enable|disable|reload`
// and the phone page. Which account is the manual pick it reads from the status only (never remembers it itself).
// It never writes the config file. It calls 127.0.0.1 only, follows no redirect, uses no environment proxy, and
// shows no key, token or e-mail of its own.
//
// It also keeps itself honest about its pane: it ends when the launcher (--parent-pid) is gone (Herdr then closes
// the pane), and when its table needs another number of rows than the pane has, it asks Herdr to resize its own
// pane (layout.resize) — from the rows the terminal really has, not from a report that can lag.

import { execFile, execFileSync } from 'node:child_process';
import { closeSync, openSync, readFileSync, readSync, fstatSync, unlinkSync } from 'node:fs';
import { basename } from 'node:path';
import { pathToFileURL } from 'node:url';
import { fitLine } from '../tui.js';
import {
  POOLS, accountState, addLoginSubscriptions, addProfiles, asciiName, cacheRow, claudeRows, claudeTheme,
  displayAccountName, displayOrder, fetchStatus, localRequest, normalize, pinnedNumber, poolConfigPath, proxyTarget,
  readJson, renderPool, statusCachePath, untilLong,
} from './render.js';

const DEFAULT_PORTS = { claude: 3456, codex: 3457, agy: 3458, grok: 3459, cursor: 3460 };
const RESULT_MS = 10_000;
const CONFIRM_MS = 10_000;
// Herdr sizes panes in pixels: about 60 px of chrome plus 20 px a row (measured 2026-11-13).
const CHROME_PX = 60;
const ROW_PX = 20;
const MIN_ROW_PX = 10;
const MAX_ROW_PX = 32;
const MAX_FOOTER_PX = 420;
const RESIZE_TRIES = 4;
const RESIZE_WAIT_MS = 1000;

const GREEN = '\x1b[32m'; const RED = '\x1b[31m'; const DIM = '\x1b[2m'; const RESET = '\x1b[0m';

/** Key presses in one chunk of terminal input. */
export function parseKeys(data) {
  const keys = [];
  const text = data.toString('utf8');
  for (let i = 0; i < text.length; i++) {
    const rest = text.slice(i);
    const arrow = /^\x1b[[O]([ABCD])/.exec(rest);
    if (arrow) { keys.push({ A: 'up', B: 'down', C: 'right', D: 'left' }[arrow[1]]); i += 2; continue; }
    // Any other whole sequence is dropped as one: CSI (parameter bytes 0x30-0x3F, so `<`/`?` too: mouse reports,
    // paste marks, replies) and SS3 (function keys).
    const other = /^\x1b(\[[0-?]*[ -/]*[@-~]|O.)/.exec(rest);
    if (other) { i += other[0].length - 1; continue; }
    const ch = text[i];
    if (ch === '\x1b') keys.push('esc');
    else if (ch === '\r' || ch === '\n') keys.push('enter');
    else if (ch === '\x03' || ch === '\x04') keys.push('quit');
    else if (ch === 'k') keys.push('up');
    else if (ch === 'j') keys.push('down');
    else keys.push(ch);
  }
  return keys;
}

// Why the proxy refused `use` (AccountManager._manualBlock codes) when the status read has no better words.
const UNUSABLE = {
  disabled: '꺼진 계정 — e로 먼저 켜세요', error: '오류 상태', throttled: '잠시 막힘', cooling: '모델 용량 대기 중',
  limit: '한도', removed: '계정 목록에 없음',
};

/** Why an account cannot be used right now ('' when it can). */
function unusableReason(account, data, now) {
  const state = accountState(account, now);
  if (state === 'off') return '꺼진 계정 — e로 먼저 켜세요';
  if (state === 'error') return `오류 상태(${asciiName(account.errorReason || account.status || 'error')})`;
  if (state === 'wait') {
    const left = untilLong(account.rateLimitedUntil, now);
    return `잠시 막힘${left ? ` — ${left} 뒤 풀림` : ''}`;
  }
  if (account.usable !== false) return '';
  if (state === 'cool') return '모델 용량 대기 중';
  const q = account.quota || {};
  const threshold = typeof data.switchThreshold === 'number' ? data.switchThreshold : 0.99;
  // The window that binds: the fullest one at the threshold.
  const windows = [[q.unified5h, q.unified5hReset], [q.unified7d, q.unified7dReset]]
    .filter(([used]) => typeof used === 'number' && used >= threshold).sort((a, b) => b[0] - a[0]);
  if (!windows.length) return '지금 고를 수 없음';
  const [used, reset] = windows[0];
  const left = untilLong(reset, now);
  return `한도(${Math.round(used * 100)}%)${left ? ` — 리셋 ${left} 뒤` : ''}`;
}

/**
 * One footer. `io`: { write(text), columns(), rows() }. `herdr`: { resize(pane, px) } or null; `pane()` gives the
 * footer's own pane id (null until the launcher has written it).
 */
export function createFooter({
  pool, configPath, io, color = false, env = process.env, now = () => Date.now(), pin = null, parentPid = null,
  herdr = null, pane = () => null, codexPid = null, onExit = () => {}, watch = true,
}) {
  const { title, command, addAccount } = POOLS[pool];
  const theme = claudeTheme(color ? env : { ...env, NO_COLOR: '1' });
  const state = {
    data: null, failure: null, cursor: null, quiet: false, result: null, confirm: null, cache: null, busy: false,
    resize: { want: null, tries: 0, px: null, lastGot: null, pending: false, until: 0 },
  };

  async function load() {
    let config;
    try {
      config = readJson(configPath);
    } catch (err) {
      return { failure: err.code === 'ENOENT' ? 'config' : 'down' };
    }
    try {
      let data = await fetchStatus(config, DEFAULT_PORTS[pool]);
      if (pool === 'codex') data = addLoginSubscriptions(data, config);
      if (pool === 'claude') data = normalize(await addProfiles(data, config, `${statusCachePath(env)}.profiles`, { now: now() }));
      return { data, config };
    } catch {
      return { failure: 'down' };
    }
  }

  function table() {
    if (state.failure === 'config') return [`${title}: config missing. Run: ${addAccount}`];
    if (!state.data) return [`${title}: proxy unavailable or invalid status. Run: ${command} server`];
    const cursor = state.quiet ? null : state.cursor;
    if (pool === 'claude') {
      // One rule with the status line: --pin stands for TEAMCLAUDE_STATUSLINE_INDEX.
      const pinned = pinnedNumber(pin ? { ...env, TEAMCLAUDE_STATUSLINE_INDEX: String(pin) } : env);
      return claudeRows(state.data, { now: now(), theme, pinned, cursor });
    }
    return renderPool(state.data, { now: now(), color, width: io.columns(), pool, cursor });
  }

  function guide() {
    const count = Math.min(9, state.data?.accounts.length || 0);
    const digits = count > 1 ? `1~${count} 바로` : count === 1 ? '1 바로' : null;
    return ' ' + ['↑↓ 고르기', 'Enter 이 계정 쓰기', digits, '0 자동으로', 'e 켜기/끄기', 'R 다시 재기', 'Esc 숨기기']
      .filter(Boolean).join(' · ');
  }

  function lines() {
    const out = [...table()];
    // fitLine clips by display width (Korean is two cells); without colors its closing reset goes too.
    const clip = line => fitLine(line, io.columns()).replace(/\x1b\[[0-9;]*m/g, '').trimEnd();
    if (pool === 'codex' && codexPid) out.push(clip(state.cache ?? 'Cache last: waiting for usage'));
    if (state.result && now() >= state.result.until) state.result = null;
    if (state.confirm && now() >= state.confirm.until) state.confirm = null;
    if (watch && !state.quiet) {
      const line = state.confirm ? ` e를 한 번 더 누르면 ${asciiName(displayAccountName(state.confirm.name))} 끔 (다른 키: 그대로 둠)`
        : state.result ? ` ${state.result.text}` : guide();
      const paintCode = state.confirm || state.result?.ok === false ? RED : state.result ? GREEN : DIM;
      out.push(color ? `${paintCode}${clip(line)}${RESET}` : clip(line));
    }
    return out;
  }

  function fit(want) {
    const got = io.rows();
    const r = state.resize;
    if (!herdr || !got) return;
    if (r.pending && got !== r.lastGot) r.pending = false;
    if (got === want) { r.tries = 0; r.want = want; r.lastGot = got; r.pending = false; return; }
    if (want !== r.want) { r.want = want; r.tries = 0; }
    if (r.tries >= RESIZE_TRIES || now() < r.until) return;
    const id = pane();
    if (!id) return;
    const minPx = CHROME_PX + MIN_ROW_PX;
    const maxPx = Math.min(MAX_FOOTER_PX, CHROME_PX + MAX_ROW_PX * Math.max(1, want));
    // First the formula; after that, infer the true row height only when the previous request actually changed `got`.
    // When Herdr ignores or delays a resize (e.g. a background tab), reusing the unapplied `r.px` against an unchanged
    // small `got` would multiply `r.px` exponentially and let the footer cover the CLI above it.
    let px;
    if (r.px != null && !r.pending) {
      const rowPx = Math.min(MAX_ROW_PX, Math.max(MIN_ROW_PX, (r.px - CHROME_PX) / (got + 0.5)));
      px = Math.round(CHROME_PX + rowPx * (want + 0.5));
    } else {
      px = CHROME_PX + ROW_PX * want;
    }
    r.px = Math.min(maxPx, Math.max(minPx, px));
    r.lastGot = got;
    r.pending = true;
    r.tries += 1;
    r.until = now() + RESIZE_WAIT_MS;
    herdr.resize(id, r.px);
  }

  function draw() {
    const out = lines();
    // Autowrap off: in a narrow pane a long row is clipped instead of pushing rows out of view.
    if (watch) {
      io.write(`\x1b[?7l\x1b[H\x1b[J${out.join('\n')}`);
      fit(out.length);
    } else io.write(`${out.join('\n')}\n`);
    return out;
  }

  function parentGone() {
    if (!parentPid) return false;
    try {
      process.kill(parentPid, 0);
      return false;
    } catch (err) {
      return err.code === 'ESRCH';
    }
  }

  async function refreshCache() {
    if (pool !== 'codex' || !codexPid) return;
    try {
      const path = await sessionLog(codexPid);
      state.cache = cacheRow(path ? lastUsage(path) : null);
    } catch {
      state.cache = 'Cache last: unavailable';
    }
  }

  async function tick() {
    if (parentGone()) { onExit(0, 'parent'); return null; }
    const loaded = await load();
    state.data = loaded.data ?? null;
    state.failure = loaded.failure ?? null;
    await refreshCache();
    return draw();
  }

  const say = (ok, text) => { state.result = { ok, text: `${ok ? '✓' : '✗'} ${text}`, until: now() + RESULT_MS }; };

  function orderedNames() {
    return state.data ? displayOrder(state.data.accounts).map(({ account }) => account.name) : [];
  }

  function moveCursor(step) {
    const names = orderedNames();
    if (!names.length) return;
    const at = names.indexOf(state.cursor);
    if (at < 0) {
      const current = state.data.accounts.find(a => (state.data.currentAccountUuid
        ? a.accountUuid === state.data.currentAccountUuid : a.name === state.data.currentAccount));
      state.cursor = current?.name ?? names[0];
      return;
    }
    state.cursor = names[Math.min(names.length - 1, Math.max(0, at + step))];
  }

  /** 0: drop the manual pick, back to the automatic order (the proxy picks at once). */
  async function useAuto() {
    let config;
    try { config = readJson(configPath); } catch { say(false, '설정 파일이 없음'); return; }
    const res = await post(config, '/teamproxy/use/auto', null);
    if (!res) return;
    if (!res.released) say(true, `이미 자동 순서입니다${res.current ? ` (지금 ${asciiName(displayAccountName(res.current))})` : ''}`);
    else say(true, `자동으로: ${asciiName(displayAccountName(res.released))} 수동 풀림${res.current ? ` — 지금 ${asciiName(displayAccountName(res.current))}` : ''}`);
  }

  /** POST one action for the account named `name`, its number looked up in a status read now. */
  async function act(action, name) {
    const loaded = await load();
    if (!loaded.data) { say(false, loaded.failure === 'config' ? '설정 파일이 없음' : '프록시에 닿지 못함'); return; }
    const { data, config } = loaded;
    const index = data.accounts.findIndex(a => a.name === name);
    if (index < 0) { say(false, '계정 목록이 바뀌었습니다 — 다시 고르세요'); state.cursor = null; return; }
    const account = data.accounts[index];
    const shown = asciiName(displayAccountName(name));
    // Off, errored, rate limited or cooling: nothing to ask. At its limit: the proxy measures it once first
    // (an operator may just have reset it upstream).
    if (action === 'use' && ['off', 'error', 'wait', 'cool'].includes(accountState(account, now()))) {
      say(false, `${shown}: 지금 못 씀 — ${unusableReason(account, data, now())}`);
      return;
    }
    const res = await post(config, `/teamproxy/accounts/${index + 1}/${action}`, { name });
    if (!res) return;
    if (res.unusable) {
      const fresh = await load();
      const measured = fresh.data?.accounts.find(a => a.name === name);
      const why = (measured && unusableReason(measured, fresh.data, now()))
        || UNUSABLE[res.unusable.reason] || asciiName(String(res.unusable.reason));
      say(false, `${shown}: 지금 못 씀 — ${why}${res.unusable.reason === 'limit' ? ' (방금 다시 쟀음)' : ''}`);
      return;
    }
    const was = data.accounts.find(a => (data.currentAccountUuid ? a.accountUuid === data.currentAccountUuid
      : a.name === data.currentAccount))?.name;
    if (action === 'use') {
      say(true, `이 계정 쓰기: ${shown} — 다음 요청부터 ${shown}${was && was !== name ? ` (처리 중인 요청은 ${asciiName(displayAccountName(was))}에서 끝남)` : ''}`);
    } else say(true, `${action === 'enable' ? '켬' : '끔'}: ${shown}`);
  }

  /** Send a POST; on failure say why and return null. */
  async function post(config, path, body) {
    let res;
    try {
      const { port, apiKey } = proxyTarget(config, DEFAULT_PORTS[pool]);
      res = await localRequest(port, path, {
        method: 'POST', timeout: 15_000, headers: apiKey ? { 'x-api-key': apiKey } : {},
        body: body == null ? null : JSON.stringify(body),
      });
    } catch {
      say(false, '프록시에 닿지 못함');
      return null;
    }
    if (res.status >= 200 && res.status < 300) {
      try { return JSON.parse(res.body); } catch { return {}; }
    }
    let error = null;
    try { error = JSON.parse(res.body)?.error; } catch { /* not JSON */ }
    const type = typeof error === 'string' ? error : error?.type;
    // `use` of an account that cannot serve: the caller words it from a fresh status read.
    if (res.status === 409 && type === 'account_unusable') {
      try { return { unusable: JSON.parse(res.body) }; } catch { return { unusable: {} }; }
    }
    if (res.status === 409 && type === 'account_changed') { say(false, '계정 목록이 바뀌었습니다 — 다시 고르세요'); state.cursor = null; }
    else if (res.status === 409 && type === 'quota_reload_unavailable') say(false, '아직 프록시를 지난 요청이 없어 다시 잴 수 없음');
    else if (res.status === 401) say(false, '프록시 키가 맞지 않음 (설정 파일의 proxy.apiKey)');
    else say(false, `실패 (HTTP ${res.status})`);
    return null;
  }

  async function reload() {
    let config;
    try { config = readJson(configPath); } catch { say(false, '설정 파일이 없음'); return; }
    say(true, '다시 재는 중…');
    draw();
    const res = await post(config, '/teamproxy/reload', null);
    if (!res) return;
    const measured = typeof res.measured === 'number' && typeof res.targets === 'number' ? ` (${res.measured}/${res.targets}개 계정)` : '';
    say(true, `다시 쟀음${measured}`);
  }

  /** Handle one key; resolves when its command (if any) is done and the table redrawn. */
  async function key(name) {
    if (name === 'quit') { onExit(0); return; }
    if (name !== 'e') state.confirm = null;
    if (name === 'esc') { state.quiet = true; state.cursor = null; state.result = null; draw(); return; }
    state.quiet = false;
    if (state.busy) return;
    if (name === 'up' || name === 'down') { moveCursor(name === 'up' ? -1 : 1); draw(); return; }
    let task = null;
    if (name === '0') task = useAuto;
    else if (name === 'enter' || name === 'e') {
      if (!state.cursor || !orderedNames().includes(state.cursor)) {
        say(false, '↑↓로 먼저 계정을 고르세요');
        state.cursor = null;
      } else if (name === 'enter') task = () => act('use', state.cursor);
      else {
        const account = state.data.accounts.find(a => a.name === state.cursor);
        if (account.enabled === false) task = () => act('enable', state.cursor);
        else if (state.confirm?.name === state.cursor) { state.confirm = null; task = () => act('disable', state.cursor); }
        else state.confirm = { name: state.cursor, until: now() + CONFIRM_MS };
      }
    } else if (/^[1-9]$/.test(name)) {
      const account = state.data?.accounts[Number(name) - 1];
      if (!account) say(false, `${name}번 계정이 없음`);
      else { state.cursor = account.name; task = () => act('use', account.name); }
    } else if (name === 'R') task = reload;
    else { draw(); return; }
    if (task) {
      state.busy = true;
      try { await task(); } finally { state.busy = false; }
      return tick();
    }
    draw();
  }

  return { tick, draw, key, lines, state };
}

// ── Codex: the cache use of the latest request of the CLI under the launcher ──

function run(file, args) {
  return new Promise((resolve, reject) => {
    execFile(file, args, { encoding: 'utf8', timeout: 2000, maxBuffer: 8 * 1024 * 1024 }, (err, stdout) => {
      if (err && !stdout) reject(err); else resolve(stdout);
    });
  });
}

/** The Codex CLI log (rollout-*.jsonl, a "cli" session) of the one codex process under `pid`; never a guess. */
export async function sessionLog(pid) {
  const entries = (await run('ps', ['-axo', 'pid=,ppid=,comm='])).split('\n').filter(l => l.trim())
    .map(l => l.trim().split(/\s+/)).map(([p, parent, ...cmd]) => [Number(p), Number(parent), cmd.join(' ')]);
  const codex = new Set(entries.filter(([, , c]) => basename(c) === 'codex').map(([p]) => p));
  const descendants = new Set([pid]);
  for (;;) {
    // Stop at the launcher's CLI: nested exec/login processes are not its session.
    const children = entries.filter(([, parent]) => descendants.has(parent) && !codex.has(parent)).map(([p]) => p);
    if (children.every(c => descendants.has(c))) break;
    for (const c of children) descendants.add(c);
  }
  const mine = [...descendants].filter(p => codex.has(p));
  if (!mine.length) return null;
  if (mine.length !== 1) throw new Error('ambiguous launcher CLI');
  let opened = '';
  try { opened = await run('lsof', ['-n', '-P', '-p', String(mine[0]), '-Fn']); } catch { opened = ''; }
  const candidates = new Set();
  for (const line of opened.split('\n')) {
    if (!line.startsWith('n/') || !line.endsWith('.jsonl') || !basename(line.slice(1)).startsWith('rollout-')) continue;
    const path = line.slice(1);
    const meta = JSON.parse(readFileSync(path, 'utf8').split('\n', 1)[0]);
    if (meta.type === 'session_meta' && meta.payload?.source === 'cli') candidates.add(path);
  }
  if (candidates.size > 1) throw new Error('ambiguous CLI log');
  return candidates.size ? [...candidates][0] : null;
}

/** The last token_count usage in a Codex log, read backwards in blocks; an unfinished last line is skipped. */
export function lastUsage(path) {
  const fd = openSync(path, 'r');
  try {
    let position = fstatSync(fd).size;
    let pending = Buffer.alloc(0);
    while (position) {
      const size = Math.min(position, 65536);
      position -= size;
      const block = Buffer.alloc(size);
      readSync(fd, block, 0, size, position);
      const parts = Buffer.concat([block, pending]).toString('latin1').split('\n');
      pending = position ? Buffer.from(parts.shift(), 'latin1') : Buffer.alloc(0);
      for (const raw of parts.reverse()) {
        if (!raw.includes('"token_count"')) continue;
        let event;
        try { event = JSON.parse(Buffer.from(raw, 'latin1').toString('utf8')); } catch { continue; }
        const payload = event?.payload || {};
        if (event.type === 'event_msg' && payload.type === 'token_count' && payload.info) return payload.info.last_token_usage;
      }
    }
    return null;
  } finally {
    closeSync(fd);
  }
}

// ── command line ──

const USAGE = `Usage: footer.js --pool claude|codex|agy|grok|cursor [--config PATH] [--parent-pid PID] [--pane-file PATH]
                 [--pin N] [--plain] [--once]
  Draws the pool's account table every two seconds and takes keys:
  ↑↓ (k/j) choose · Enter / 1-9 use this account now (the order unchanged) · 0 back to automatic · e enable/disable
  (disable asks twice) · R re-measure · Esc hide the cursor and the key line.
  --once prints the table one time and exits (1 when the proxy did not answer).`;

export function parseArgs(argv) {
  const opts = { pool: null, config: null, parentPid: null, paneFile: null, pin: null, plain: false, once: false };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const value = () => argv[++i];
    if (a === '--pool') opts.pool = value();
    else if (a === '--config') opts.config = value();
    else if (a === '--parent-pid') opts.parentPid = Number(value());
    else if (a === '--pane-file') opts.paneFile = value();
    else if (a === '--pin') opts.pin = Number(value());
    else if (a === '--plain') opts.plain = true;
    else if (a === '--once') opts.once = true;
    else return null;
  }
  if (!POOLS[opts.pool]) return null;
  if (opts.parentPid != null && !(Number.isInteger(opts.parentPid) && opts.parentPid > 0)) return null;
  if (opts.pin != null && !(Number.isInteger(opts.pin) && opts.pin > 0)) return null;
  return opts;
}

async function main(argv) {
  const opts = parseArgs(argv);
  if (!opts) { console.error(USAGE); return 2; }
  const out = process.stdout;
  const color = Boolean(out.isTTY) && !('NO_COLOR' in process.env) && !opts.plain;
  let paneId = null;
  const footer = createFooter({
    pool: opts.pool,
    configPath: opts.config || poolConfigPath(opts.pool),
    color,
    pin: opts.pin,
    parentPid: opts.parentPid,
    codexPid: opts.pool === 'codex' ? opts.parentPid : null,
    io: { write: text => out.write(text), columns: () => out.columns || Number(process.env.COLUMNS) || 80, rows: () => out.rows || 0 },
    herdr: {
      resize(pane, px) {
        execFile('herdr-app', ['do', 'layout.resize', JSON.stringify({ id: pane, px })], { timeout: 5000 }, () => {});
      },
    },
    pane() {
      if (paneId || !opts.paneFile) return paneId;
      try { paneId = readFileSync(opts.paneFile, 'utf8').trim() || null; } catch { /* not written yet */ }
      return paneId;
    },
    onExit: (code, why) => finish(code, why),
    watch: !opts.once,
  });
  if (opts.once) {
    await footer.tick();
    return footer.state.data ? 0 : 1;
  }
  function finish(code, why) {
    if (out.isTTY) out.write('\x1b[?7h\n');
    if (process.stdin.isTTY) { try { process.stdin.setRawMode(false); } catch { /* closed */ } }
    if (why === 'parent') {
      // The launcher died without its finally (SIGKILL, OOM): close this pane ourselves rather than count on Herdr
      // closing a pane whose program ended, and remove the pane file the launcher would have removed.
      let id = paneId;
      if (!id && opts.paneFile) { try { id = readFileSync(opts.paneFile, 'utf8').trim() || null; } catch { /* never written */ } }
      if (opts.paneFile) { try { unlinkSync(opts.paneFile); } catch { /* gone */ } }
      if (id) {
        try {
          execFileSync('herdr-app', ['do', 'pane.close', JSON.stringify({ pane: id })], { timeout: 3000, stdio: 'ignore' });
        } catch { /* no herdr-app, or the pane is gone: ending is enough */ }
      }
    }
    process.exit(code);
  }
  for (const sig of ['SIGTERM', 'SIGHUP', 'SIGINT']) process.on(sig, () => finish(0));
  // A resized pane redraws at once (and lets the size check see the new rows, even after earlier retries timed out).
  out.on('resize', () => { footer.state.resize.until = 0; footer.state.resize.tries = 0; footer.draw(); });
  if (process.stdin.isTTY) {
    process.stdin.setRawMode(true);
    process.stdin.on('data', async data => {
      for (const k of parseKeys(data)) await footer.key(k);
    });
  } else process.stdin.on('error', () => {});
  let running = false;
  const tick = async () => {
    if (running) return;
    running = true;
    try { await footer.tick(); } finally { running = false; }
  };
  await tick();
  setInterval(tick, 2000);
  // The launcher can die without closing the pane (SIGKILL, OOM): look every second.
  if (opts.parentPid) {
    setInterval(() => {
      try { process.kill(opts.parentPid, 0); } catch (err) { if (err.code === 'ESRCH') finish(0, 'parent'); }
    }, 1000);
  }
  return null;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const code = await main(process.argv.slice(2));
  if (code != null) process.exit(code);
}
