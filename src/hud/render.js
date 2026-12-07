// Account tables of the pool footers (src/hud/footer.js) and the Claude Code status line
// (statusline/statusline-teamclaude.mjs), plus the status reads both make. One copy of the drawing:
// statusline/install.sh and `<pool> update` (src/update.js syncStatusline) copy this file into the Claude config
// folder as teamclaude-render.mjs, so it imports Node built-ins only.
//
// Cells stay ASCII (marker '>', 'x4', '!HH:MM'): ambiguous-width glyphs render two cells wide in CJK terminals and
// would break the columns. Account names are drawn with every character outside printable ASCII as '?', which also
// keeps terminal control sequences in a name from reaching the terminal.

import http from 'node:http';
import https from 'node:https';
import { spawn } from 'node:child_process';
import { accessSync, constants, readFileSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { basename, delimiter, dirname, isAbsolute, join } from 'node:path';
import { randomBytes } from 'node:crypto';

const ANSI = /\x1b\[[0-9;]*m/g;

// ── small helpers (Python-compatible formatting: the tables were drawn by Python until 2026-11-29) ──

const isNum = v => typeof v === 'number' && Number.isFinite(v);
/** Visible length in code points (no width table: every cell is ASCII). */
export const visibleLen = s => [...s.replace(ANSI, '')].length;
const ljust = (s, w) => s + ' '.repeat(Math.max(0, w - [...s].length));
const rjust = (s, w) => ' '.repeat(Math.max(0, w - [...s].length)) + s;
const slice = (s, n) => [...s].slice(0, Math.max(0, n)).join('');
/** str.center: the odd extra space goes left only when both the margin and the width are odd. */
function center(s, w) {
  const margin = w - [...s].length;
  if (margin <= 0) return s;
  const left = Math.floor(margin / 2) + (margin & w & 1);
  return ' '.repeat(left) + s + ' '.repeat(margin - left);
}
/** round() / format '.0f': ties go to the even neighbour. */
function roundHalfEven(x) {
  const floor = Math.floor(x);
  const diff = x - floor;
  if (diff === 0.5) return floor % 2 === 0 ? floor : floor + 1;
  return Math.round(x);
}
const pad2 = n => String(n).padStart(2, '0');
/** Printable ASCII only; '?' for everything else (control sequences, wide or combining characters). */
export function asciiName(value) {
  let out = '';
  for (const ch of String(value)) {
    const code = ch.codePointAt(0);
    out += code >= 32 && code < 127 ? ch : '?';
  }
  return out;
}

/** Bracketed label `[...]` of an account name when present, else the trimmed name (matches Herdr HUD). */
export function displayAccountName(value) {
  if (value == null) return '';
  const clean = String(value).trim();
  if (!clean) return '';
  const match = /\[([^[\]]+)\]/.exec(clean);
  if (match) {
    const inner = match[1].trim();
    if (inner) return `[${inner}]`;
  }
  return clean;
}

const ISO = /^\d{4}-\d{2}-\d{2}([T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?)?(Z|[+-]\d{2}(:?\d{2})?)?$/i;
/** Epoch ms of an epoch-ms number or an ISO string (a naive one is local time), else null. */
export function toMs(value) {
  if (isNum(value)) return value;
  if (typeof value !== 'string' || !ISO.test(value.trim())) return null;
  const text = value.trim();
  const ms = Date.parse(/^\d{4}-\d{2}-\d{2}$/.test(text) ? `${text}T00:00:00` : text);
  return Number.isFinite(ms) ? ms : null;
}
const localDay = ms => { const d = new Date(ms); return Date.UTC(d.getFullYear(), d.getMonth(), d.getDate()); };
const dayDiff = (a, b) => Math.round((localDay(a) - localDay(b)) / 86_400_000);
const monthDay = ms => { const d = new Date(ms); return `${pad2(d.getMonth() + 1)}/${pad2(d.getDate())}`; };

// ── pool footer (codex, agy, grok, cursor) ──

const paint = (text, code, on) => (on ? `\x1b[${code}m${text}\x1b[0m` : text);

/** "1d0h" / "2h5m" / "40m" / "<1m" / "now" until `value`. */
function untilShort(value, now) {
  const reset = toMs(value);
  if (reset == null) return '';
  const seconds = (reset - now) / 1000;
  if (seconds <= 0) return 'now';
  let minutes = Math.floor(seconds / 60);
  if (!minutes) return '<1m';
  const days = Math.floor(minutes / 1440); minutes %= 1440;
  const hours = Math.floor(minutes / 60); minutes %= 60;
  if (days) return `${days}d${hours}h`;
  return hours ? `${hours}h${minutes}m` : `${minutes}m`;
}

function poolBar(value, reset, now, color, width, track) {
  if (!isNum(value)) {
    const text = center('-', width);
    return color ? paint(text, `${track};37`, true) : `[${text}]`;
  }
  const ratio = Math.min(1, Math.max(0, value));
  const pct = `${roundHalfEven(ratio * 100)}%`;
  const label = `${pct} ${untilShort(reset, now)}`.trim();
  const text = center(label.length <= width ? label : pct, width);
  if (!color) return `[${text}]`;
  const filled = roundHalfEven(ratio * width);
  const bg = ratio < 0.7 ? 42 : ratio < 0.9 ? 43 : 41;
  return paint(text.slice(0, filled), `${bg};97`, true) + paint(text.slice(filled), `${track};37`, true);
}

/** [utilization, reset] of a quota window; "3p" is agy's Claude/GPT group (its fuller bucket binds). */
function quotaWindow(quota, key) {
  if (key !== '3p') return [quota[key], quota[`${key}Reset`]];
  const group = quota.agyGroups?.['3p'] || {};
  let binding = null;
  for (const w of [group.fiveHour, group.weekly]) {
    if (w && typeof w === 'object' && isNum(w.utilization) && (!binding || w.utilization > binding.utilization)) binding = w;
  }
  return [binding?.utilization, binding?.reset];
}

function poolAverage(accounts, key) {
  const values = []; const resets = [];
  for (const account of accounts) {
    const [value, reset] = quotaWindow(account.quota || {}, key);
    if (!isNum(value)) continue;
    values.push(Math.min(1, Math.max(0, value)));
    const at = toMs(reset);
    if (at != null) resets.push(at);
  }
  return [values.length ? values.reduce((a, b) => a + b, 0) / values.length : null, resets.length ? Math.min(...resets) : null];
}

function subscriptionBar(subscription, now, color, width) {
  const sub = subscription || {};
  const end = toMs(sub.endsAt);
  // A recorded cancellation uses the midnight AFTER its last usable day.
  const displayEnd = end != null && sub.source !== 'login'
    && ['cancellation-scheduled', 'end-date-reached', 'ended'].includes(sub.state) ? end - 1 : end;
  const valid = displayEnd != null && Number.isFinite(new Date(displayEnd).getTime());
  // Refreshed ID tokens can retain an old billing snapshot after renewal.
  if (!valid || (end <= now && sub.source === 'login')) {
    const text = center(valid ? 'check date' : '-', width);
    return color ? paint(text, '100;37', true) : `[${text}]`;
  }
  const days = dayDiff(displayEnd, now);
  const label = end <= now ? 'past' : days === 0 ? 'D-DAY' : `D-${days}`;
  const text = center(`${monthDay(displayEnd)} ${label}`, width);
  if (!color) return `[${text}]`;
  const start = toMs(sub.startsAt);
  const filled = start != null && start < end
    ? roundHalfEven(width * Math.min(1, Math.max(0, (now - start) / (end - start)))) : width;
  const bg = days <= 3 ? 41 : days <= 7 ? 43 : 42;
  return paint(text.slice(0, filled), `${bg};97`, true) + paint(text.slice(filled), '100;37', true);
}

// A model-capacity rejection parks the account ("cool"); the proxy retries it after its cooldown and reports "back"
// for a while once it serves again.
const RECOVERED_SHOW_MS = 600_000;

export function accountState(account, now = Date.now()) {
  if (account.enabled === false) return 'off';
  if (account.status === 'error') return 'error';
  const reset = toMs(account.rateLimitedUntil);
  if (reset != null && reset > now) return 'wait';
  const cooling = account.capacityCooling;
  if (cooling && typeof cooling === 'object' && Object.values(cooling).some(until => (toMs(until) ?? 0) > now)) return 'cool';
  if (isNum(account.inflight) && account.inflight > 0) return 'busy';
  if (account.usable === false) return 'limit';
  const recovered = account.capacityRecovered;
  if (recovered && typeof recovered === 'object'
      && Object.values(recovered).some(at => { const t = toMs(at) ?? 0; return now - RECOVERED_SHOW_MS <= t && t <= now; })) return 'back';
  return 'ready';
}

export const POOLS = {
  claude: { title: 'TeamClaude', command: 'teamclaude', addAccount: 'teamclaude login' },
  codex: { title: 'TeamCodex', command: 'teamcodex', addAccount: 'teamcodex login --name codex-1' },
  agy: { title: 'TeamAgy', command: 'teamagy', addAccount: 'teamagy import --name pro-1' },
  grok: { title: 'TeamGrok', command: 'teamgrok', addAccount: 'teamgrok login --name grok-1' },
  cursor: { title: 'TeamBuild', command: 'teambuild', addAccount: 'teambuild login --name cursor-1' },
};

/**
 * Display bucket: 0 = usable now, 1 = enabled but unavailable (limit/wait/cool/error), 2 = disabled.
 * Local status carries `status`/`usable`; `/teamproxy/status` (remote) carries `state` instead.
 */
function displayBucket(account) {
  if (account.enabled === false || account.disabled === true || account.state === 'off') return 2;
  if (account.usable === false || account.status === 'error' || ['limit', 'wait', 'cool', 'error'].includes(account.state)) return 1;
  return 0;
}

/**
 * Rows in display order: usable accounts first, then enabled-but-unavailable (limit/wait/cool/error),
 * then disabled; within each bucket, the proxy's selection `order` when every row has one, else received order
 * (only a proxy from before 2026-11-23 omits it). `n` is the account number (local status: the position).
 */
export function displayOrder(accounts) {
  const numbered = accounts.map((a, i) => ({ n: Number.isInteger(a.n) ? a.n : i + 1, account: a, idx: i }));
  const hasOrder = accounts.length > 0 && accounts.every(a => Number.isInteger(a.order));
  return numbered
    .sort((x, y) => {
      const bx = displayBucket(x.account);
      const by = displayBucket(y.account);
      if (bx !== by) return bx - by;
      if (hasOrder) return x.account.order - y.account.order || x.n - y.n;
      return x.idx - y.idx;
    })
    .map(({ n, account }) => ({ n, account }));
}

/** Is this row the pool's current account (`>`)? */
function isCurrent(data, account) {
  const id = data.currentAccountUuid;
  return id ? account.accountUuid === id : Boolean(data.currentAccount) && account.name === data.currentAccount;
}

/** Is this row the manual pick (`manualAccount`; a proxy before 2026-11-29 sends none)? */
function isManual(data, account) {
  const name = data.manualAccount?.name;
  return typeof name === 'string' && account.name === name;
}

// The footer's cursor: the account name cell drawn in reverse video (SGR 7/27, no layout change).
const cursorOn = (text, on) => (on ? `\x1b[7m${text}\x1b[27m` : text);

/**
 * Codex / agy / grok / cursor footer rows (`width` = terminal columns). `cursor` names the account under the
 * footer's cursor.
 */
export function renderPool(data, { now = Date.now(), color = false, width = 100, pool = 'codex', cursor = null } = {}) {
  const accounts = data.accounts;
  const agy = pool === 'agy'; const grok = pool === 'grok'; const cursorPool = pool === 'cursor';
  const threshold = isNum(data.switchThreshold) ? `${roundHalfEven(data.switchThreshold * 100)}%` : '-';
  const { title, addAccount } = POOLS[pool];
  const legend = agy ? ' | 5h 7d Gemini, 3p Claude/GPT' : grok ? ' | RL rate limit' : cursorPool ? ' | Use included usage' : '';
  const rows = [paint(slice(`${title} | ${accounts.length} accounts | switch ${threshold}${legend} | > selected, * busy`, width), '1;36', color)];
  if (!accounts.length) return [...rows, `No accounts. Run: ${addAccount}`];
  const eligible = accounts.filter(a => a.enabled !== false && a.status !== 'error');
  const narrow = width < 95;
  const nameWidth = narrow ? 9 : 15; const planWidth = narrow ? 4 : 7; const stateWidth = narrow ? 9 : 10;
  const barWidth = narrow ? 6 : 13; const endWidth = narrow ? 12 : 14;
  const clean = (value, w) => slice(asciiName(value || '-'), w);

  const row = ({ marker, label, plan, state, five, week, accent = '36', subscription, third, highlight = false, tag = null }) => {
    const bg = rows.length % 2 ? 235 : 239;
    const track = `48;5;${bg + 3}`;
    const prefix = `${marker} ${cursorOn(ljust(clean(label, nameWidth), nameWidth), highlight)} ${ljust(clean(plan, planWidth), planWidth)} ${ljust(state, stateWidth)}`;
    let rendered = paint(prefix, accent, color) + (grok ? ' RL ' : cursorPool ? ' Use ' : ' 5h ')
      + poolBar(five[0], five[1], now, color, barWidth, track)
      + (grok || cursorPool ? '' : ` 7d ${poolBar(week[0], week[1], now, color, barWidth, track)}`)
      + (third ? ` 3p ${poolBar(third[0], third[1], now, color, barWidth, track)}` : '')
      + (subscription !== undefined ? ` End ${subscriptionBar(subscription, now, color, endWidth)}` : '')
      // Last on the row (the Claude table's tag place), so a narrow pane clips it first.
      + (tag ? ` ${paint(tag, '35', color)}` : '');
    if (color) {
      const padding = ' '.repeat(Math.max(0, Math.min(width, 91) - visibleLen(rendered)));
      const background = `\x1b[48;5;${bg}m`;
      rendered = background + rendered.replaceAll('\x1b[0m', `\x1b[0m${background}`) + padding + '\x1b[0m';
    }
    return rendered;
  };

  // Arithmetic mean of measured enabled accounts, not pooled token capacity.
  if (accounts.length > 1) {
    rows.push(row({ marker: ' ', label: 'FLEET', plan: `x${eligible.length}`, state: 'avg',
      five: poolAverage(eligible, 'unified5h'), week: poolAverage(eligible, 'unified7d'), accent: '1',
      third: agy ? poolAverage(eligible, '3p') : null }));
  }
  for (const { n, account } of displayOrder(accounts)) {
    const quota = account.quota || {};
    const state = accountState(account, now);
    const busy = isNum(account.inflight) && account.inflight > 0;
    const marker = busy ? '*' : isCurrent(data, account) && (state === 'ready' || state === 'back') ? '>' : ' ';
    let label = state;
    if (state === 'cool') {
      const until = Math.max(...Object.values(account.capacityCooling).map(v => toMs(v) ?? 0));
      label = `cool ${untilShort(until, now)}`;
    }
    const name = displayAccountName(account.name) || `account-${n}`;
    // The dashboard's priority badge (tied priorities share it); the name gives way so it stays visible.
    const badge = Number.isInteger(account.rank) ? ` #${account.rank}` : '';
    rows.push(row({
      marker, label: clean(`${n}.${name}`, nameWidth - badge.length) + badge, plan: account.planType, state: label,
      five: [quota.unified5h, quota.unified5hReset], week: [quota.unified7d, quota.unified7dReset],
      accent: state === 'error' ? '31' : ['36', '32', '33', '35'][n % 4],
      // agy, grok and cursor have no subscription end date; agy's third bar is the Claude/GPT group.
      subscription: agy || grok || cursorPool ? undefined : account.subscription || {},
      third: agy ? quotaWindow(quota, '3p') : null,
      highlight: cursor != null && account.name === cursor,
      tag: isManual(data, account) ? 'manual' : null,
    }));
  }
  return rows;
}

// ── the pool table inside a CLI's own status line (src/hud/pool-statusline.js) ──

/** `line` cut to `width` visible cells; colors are closed when something was cut. */
export function clipLine(line, width) {
  let out = ''; let cells = 0; let painted = false;
  for (let i = 0; i < line.length;) {
    const sgr = /^\x1b\[[0-9;]*m/.exec(line.slice(i, i + 32));
    if (sgr) { out += sgr[0]; painted = true; i += sgr[0].length; continue; }
    const ch = String.fromCodePoint(line.codePointAt(i));
    if (cells >= width) return painted ? `${out}\x1b[0m` : out;
    out += ch; cells++; i += ch.length;
  }
  return out;
}

const pct = value => (isNum(value) ? `${roundHalfEven(Math.min(1, Math.max(0, value)) * 100)}` : '-');

/** The bars of each pool in few cells (renderPool's): label and quota key ('3p' = agy's Claude/GPT group). */
const COMPACT_GAUGES = {
  codex: [['5h', 'unified5h'], ['7d', 'unified7d']],
  agy: [['5h', 'unified5h'], ['7d', 'unified7d'], ['3p', '3p']],
  grok: [['RL', 'unified5h']],
  cursor: [['Use', 'unified5h']],
};

/**
 * The account table within `maxLines` lines of `width` cells: renderPool's table when it fits, else a compact one —
 * `TeamGrok 6 | FLEET RL 34%`, then accounts side by side (`>1.grok-1 RL34 | 2.grok-2 off RL80 | … +3`, `>` and `*`
 * as in renderPool, `+N` the accounts left out). `lead` (codex: model, effort, context) opens the first line.
 * The compact table is plain text: codex strips colors, and it is what a short status line has room for.
 */
export function fitPool(data, { pool = 'codex', maxLines = 20, width = 100, color = false, now = Date.now(), lead = null } = {}) {
  if (maxLines < 1 || width < 1) return [];
  const full = renderPool(data, { now, color, width, pool });
  if (full.length + (lead ? 1 : 0) <= maxLines) return [...(lead ? [lead] : []), ...full].map(line => clipLine(line, width));
  const accounts = data.accounts;
  const gauges = COMPACT_GAUGES[pool];
  const eligible = accounts.filter(a => a.enabled !== false && a.status !== 'error');
  let head = `${POOLS[pool].title} ${accounts.length}`;
  if (eligible.length) {
    head += ` | FLEET ${gauges.map(([label, key]) => {
      const [value] = poolAverage(eligible, key);
      return `${label} ${pct(value)}${isNum(value) ? '%' : ''}`;
    }).join(' ')}`;
  }
  const lines = [clipLine(lead ? `${lead} | ${head}` : head, width)];
  const cells = displayOrder(accounts).map(({ n, account }) => {
    const quota = account.quota || {};
    const state = accountState(account, now);
    const busy = isNum(account.inflight) && account.inflight > 0;
    const marker = busy ? '*' : isCurrent(data, account) && (state === 'ready' || state === 'back') ? '>' : '';
    const shownState = ['ready', 'busy', 'back'].includes(state) ? '' : ` ${state}`;
    const bars = gauges.map(([label, key]) => `${label}${pct(quotaWindow(quota, key)[0])}`).join(' ');
    const tag = isManual(data, account) ? ' manual' : '';
    return clipLine(`${marker}${n}.${slice(asciiName(displayAccountName(account.name) || `account-${n}`), 12)}${shownState} ${bars}${tag}`, width);
  });
  const SEP = ' | ';
  const joined = parts => parts.join(SEP);
  let next = 0; let last = null;
  for (let row = 1; row < maxLines && next < cells.length; row++) {
    last = [cells[next++]];
    while (next < cells.length && visibleLen(joined([...last, cells[next]])) <= width) last.push(cells[next++]);
    lines.push(joined(last));
  }
  if (next < cells.length && last) {
    // Room for `+N` on the last line: accounts at its end give way.
    let left = cells.length - next;
    while (last.length > 1 && visibleLen(`${joined(last)} +${left}`) > width) { last.pop(); left++; }
    const tail = `${joined(last)} +${left}`;
    lines[lines.length - 1] = visibleLen(tail) <= width ? tail : clipLine(`+${left}`, width);
  }
  return lines;
}

// ── Codex "Cache last" row ──

export function cacheRow(usage) {
  if (!usage || typeof usage !== 'object') return 'Cache last: waiting for usage';
  const total = usage.input_tokens; const cached = usage.cached_input_tokens;
  if (!isNum(total) || !isNum(cached) || total <= 0 || !(cached >= 0 && cached <= total)) return 'Cache last: unavailable';
  const group = v => String(Math.round(v)).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
  return `Cache last: ${(cached / total * 100).toFixed(1)}% | ${group(cached)}/${group(total)} in | new ${group(total - cached)}`;
}

// ── Claude rows (status line and the Claude footer) ──

/** Theme from the TC_SL_* variables and NO_COLOR (see statusline/README.md). */
export function claudeTheme(env = process.env) {
  const color = !env.NO_COLOR;
  const intOr = (raw, fallback) => (/^\s*[+-]?\d+\s*$/.test(raw ?? '') ? Number.parseInt(raw, 10) : fallback);
  const list = (raw, fallback) => (raw ?? fallback).split(',').map(c => c.trim()).filter(Boolean);
  const gap = !['0', '', 'no', 'off', 'false'].includes((env.TC_SL_ROW_GAP ?? '0').trim().toLowerCase());
  const codes = color ? {
    DIM: '\x1b[2m', RESET: '\x1b[0m', BOLD: '\x1b[1m', GREEN: '\x1b[32m', YELLOW: '\x1b[33m', RED: '\x1b[31m', MAGENTA: '\x1b[35m',
  } : { DIM: '', RESET: '', BOLD: '', GREEN: '', YELLOW: '', RED: '', MAGENTA: '' };
  return {
    color,
    ...codes,
    barWidth: Math.max(6, intOr(env.TC_SL_BAR_WIDTH, 12)),
    rowColors: color ? list(env.TC_SL_ROW_COLORS, '36,32,33,35,34,91').map(c => `\x1b[${c}m`) : [],
    // Claude Code drops blank status-line rows and trims leading spaces: the spacer is BRAILLE PATTERN BLANK.
    rowSep: gap ? `\n${codes.DIM}⠀${codes.RESET}\n` : '\n',
    rowBgs: color ? list(env.TC_SL_ROW_BG, '48;5;235,48;5;239').map(c => (c === '-' ? '' : `\x1b[${c}m`)) : [],
  };
}

const NAME_W = 13; const PLAN_W = 7; const STATUS_W = 7; const END_W = 14;
const DEFAULT_TRACK = '100';

/** SGR background of the unfilled gauge on a row painted `bg`: a 256-color gray stripe gets one three steps lighter. */
export function trackCode(bg) {
  const m = /^\x1b\[48;5;(\d+)m$/.exec(bg || '');
  if (m && Number(m[1]) >= 232 && Number(m[1]) <= 255) return `48;5;${Math.min(Number(m[1]) + 3, 255)}`;
  return DEFAULT_TRACK;
}

/** "1d16h", "4h", "2h3m", "<1m", "now" until `value`; null when unknown. */
export function untilLong(value, now) {
  if (!value) return null;
  const reset = toMs(value);
  if (reset == null) return null;
  const seconds = (reset - now) / 1000;
  if (seconds <= 0) return 'now';
  let minutes = Math.floor(seconds / 60);
  if (minutes === 0) return '<1m';
  const days = Math.floor(minutes / 1440); minutes %= 1440;
  const hours = Math.floor(minutes / 60); minutes %= 60;
  if (days) return hours ? `${days}d${hours}h` : `${days}d`;
  if (hours) return minutes ? `${hours}h${minutes}m` : `${hours}h`;
  return `${minutes}m`;
}

/** '2h ago': how long ago the proxy refreshed an account's numbers (src/tui.js quotaAge, kept here for the copy). */
export function ageLabel(updatedAt, now) {
  const m = Math.max(0, Math.floor((now - updatedAt) / 60000));
  return m < 60 ? `${m}m ago` : m < 1440 ? `${Math.floor(m / 60)}h ago` : `${Math.floor(m / 1440)}d ago`;
}

function hhmm(value) {
  if (!value) return null;
  const ms = toMs(value);
  if (ms == null) return null;
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

/** Billing-plan column ('Max 20x', 'Max 5x', 'Pro'), as the TUI's tierLabel. */
export function planLabel(account) {
  const profile = account.profile || {};
  const tier = typeof profile.rateLimitTier === 'string' ? profile.rateLimitTier : '';
  const multiplier = tier.split('_').pop();
  if (/^\d+x$/.test(multiplier)) return `Max ${multiplier}`;
  if (profile.hasClaudeMax || profile.orgType === 'claude_max') return 'Max';
  if (profile.hasClaudePro || profile.orgType === 'claude_pro') return 'Pro';
  return tier.replace(/^default_/, '') || null;
}

/** End-date gauge; '~' marks a monthly-anniversary estimate, not a recorded end. */
export function renewalCell(account, theme, now) {
  const profile = account.profile || {};
  const end = account.subscription?.endsAt;
  let candidate;
  if (end) {
    candidate = toMs(end);
    if (candidate == null) return null;
  } else {
    if (![undefined, null, 'active', 'trialing'].includes(profile.subscriptionStatus)) return null;
    const created = typeof profile.subscriptionCreatedAt === 'string' ? toMs(profile.subscriptionCreatedAt) : null;
    if (created == null) return null;
    const day = new Date(created).getDate();
    const today = new Date(now);
    let year = today.getFullYear(); let month = today.getMonth();
    const clamp = (y, m) => Math.min(day, new Date(y, m + 1, 0).getDate());
    candidate = new Date(year, month, clamp(year, month)).getTime();
    if (localDay(candidate) < localDay(now)) {
      month += 1;
      if (month > 11) { month = 0; year += 1; }
      candidate = new Date(year, month, clamp(year, month)).getTime();
    }
  }
  if (!Number.isFinite(new Date(candidate).getTime())) return null;
  const days = dayDiff(candidate, now);
  const label = days < 0 ? 'past' : days === 0 ? 'D-DAY' : `D-${days}`;
  const text = center(`${end ? '' : '~'}${monthDay(candidate)} ${label}`, END_W);
  if (!theme.color) return `[${text}]`;
  const bg = days <= 3 ? 41 : days <= 7 ? 43 : 42;
  return `\x1b[${bg};97m${text}${theme.RESET}`;
}

function claudeBar(theme, ratio, reset, now, { track = DEFAULT_TRACK, stale = false } = {}) {
  const width = theme.barWidth;
  const remaining = untilLong(reset, now);
  if (!isNum(ratio)) {
    const text = center(slice(remaining || '-', width), width);
    return theme.color ? `\x1b[${track};37m${text}${theme.RESET}` : `[${text}]`;
  }
  const r = Math.max(0, Math.min(1, ratio));
  const pct = `${roundHalfEven(r * 100)}%`;
  const label = remaining && pct.length + 1 + remaining.length <= width ? `${pct} ${remaining}` : pct;
  const text = center(slice(label, width), width);
  if (!theme.color) return `[${text}]`;
  const filled = stale ? 0 : roundHalfEven(r * width);
  const bg = r < 0.7 ? 42 : r < 0.9 ? 43 : 41;
  let out = '';
  if (filled) out += `\x1b[${bg};97m${text.slice(0, filled)}`;
  if (filled < width) out += `\x1b[${track};37m${text.slice(filled)}`;
  return out + theme.RESET;
}

/** The proxy stated this account has no 5-hour window (verified Ultra): quota.sessionWindowStated is false. */
const noSessionWindow = q => q.sessionWindowStated === false;

/** Cells of a gauge `width` wide: plain gauges are bracketed. */
const gaugeW = (theme, width) => width + (theme.color ? 0 : 2);

/** A cell of a column the table may leave out: nothing without the column, blanks where this row has no value. */
const optionalCell = (column, cell, width) => (!column ? '' : cell ?? ' '.repeat(width));

/** The Ses cell ("Ses " + the gauge + the space after it); null where the proxy stated there is no window. */
const sesCell = (theme, lc, noWindow, bar) => (noWindow ? null : `${lc}Ses${theme.RESET} ${bar} `);

function barsCell(theme, q, now, labelColor, track, stale, sesColumn) {
  const lc = labelColor ?? theme.DIM;
  let model = q.unified7dFable; let modelReset = q.unified7dFableReset;
  // Fable, falling back to the Sonnet window when that is all there is.
  if (model == null && q.unified7dSonnet != null) { model = q.unified7dSonnet; modelReset = q.unified7dSonnetReset; }
  const session = sesCell(theme, lc, noSessionWindow(q), claudeBar(theme, q.unified5h, q.unified5hReset, now, { track, stale }));
  return optionalCell(sesColumn, session, 5 + gaugeW(theme, theme.barWidth))
    + `${lc}Wk${theme.RESET} ${claudeBar(theme, q.unified7d, q.unified7dReset, now, { track, stale })} `
    + `${lc}Fbl${theme.RESET} ${claudeBar(theme, model, modelReset, now, { track, stale })}`;
}

function statusCell(theme, account, now) {
  const limited = toMs(account.rateLimitedUntil);
  // Only a block still ahead: the proxy clears an expired one only when it next looks at the account.
  if (limited != null && limited > now) {
    return `${theme.RED}${ljust(slice(`!${hhmm(account.rateLimitedUntil) || ''}`, STATUS_W), STATUS_W)}${theme.RESET}`;
  }
  if (account.disabled) return `${theme.DIM}${ljust('off', STATUS_W)}${theme.RESET}`;
  if (account.status != null && account.status !== 'active') {
    return `${theme.YELLOW}${ljust(slice(asciiName(account.status), STATUS_W), STATUS_W)}${theme.RESET}`;
  }
  // The proxy's `usable` (at the switch threshold, cooling …): skipped by selection, so not "active".
  if (account.usable === false) return `${theme.YELLOW}${ljust('limit', STATUS_W)}${theme.RESET}`;
  const sub = account.profile?.subscriptionStatus;
  if (sub && sub !== 'active' && sub !== 'trialing') return `${theme.RED}${ljust(slice(asciiName(sub), STATUS_W), STATUS_W)}${theme.RESET}`;
  return `${theme.GREEN}${ljust('active', STATUS_W)}${theme.RESET}`;
}

/** The fleet's quota as the TUI pools it: average over enabled, non-errored accounts, soonest reset. */
export function poolQuota(accounts) {
  const pool = accounts.filter(a => !a.disabled && a.status !== 'error');
  if (pool.length < 2) return null;
  const agg = (valueKey, resetKey, from = pool) => {
    const values = []; const resets = [];
    for (const account of from) {
      const q = account.quota || {};
      if (!isNum(q[valueKey])) continue;
      values.push(q[valueKey]);
      const ts = toMs(q[resetKey]);
      if (ts) resets.push(ts);
    }
    if (!values.length) return [null, null];
    return [values.reduce((a, b) => a + b, 0) / values.length, resets.length ? Math.min(...resets) : null];
  };
  // Accounts with no 5-hour window at all (verified Ultra) are left out of the session average.
  const withSession = pool.filter(a => !noSessionWindow(a.quota || {}));
  return {
    size: pool.length,
    off: accounts.length - pool.length,
    five: agg('unified5h', 'unified5hReset', withSession),
    noFive: !withSession.length,
    seven: agg('unified7d', 'unified7dReset'),
    fable: agg('unified7dFable', 'unified7dFableReset'),
  };
}

/** 'claude-mythos-5-2' → 'mythos-5.2', 'claude-sonnet-4-5-20250929' → 'sonnet-4.5': a model in few ASCII cells. */
function shortModel(model) {
  return asciiName(String(model).replace(/\[.*\]$/, '').replace(/^claude-/, '').replace(/-\d{8}$/, '')
    .replace(/-(\d+)-(\d+)$/, '-$1.$2'));
}

function paintRows(theme, rows) {
  if (!rows.length) return [];
  const width = Math.max(...rows.map(([row]) => visibleLen(row)));
  return rows.map(([row, bg]) => {
    const pad = ' '.repeat(width - visibleLen(row));
    return bg ? `${bg}${row.replaceAll(theme.RESET, theme.RESET + bg)}${pad}${theme.RESET}` : row + pad;
  });
}

/**
 * The Claude account table: a FLEET row, then one row per account in selection order. `pinned` is `claude N`'s
 * account number (TEAMCLAUDE_STATUSLINE_INDEX), `cursor` the footer's cursor account name.
 */
export function claudeRows(data, { now = Date.now(), theme = claudeTheme(), pinned = null, cursor = null } = {}) {
  const T = theme;
  const accounts = data.accounts;
  const pooled = poolQuota(accounts);
  const rows = [];
  const rowBg = () => (T.rowBgs.length ? T.rowBgs[rows.length % T.rowBgs.length] : '');
  // One rule for every optional column: a column no row has a value for is not drawn, and the plan column is as
  // wide as the widest text it shows (the FLEET size label "x3 +1 off", plan names cut at PLAN_W). Wk and Fbl
  // always stay: their `-` means "not measured yet" and turns into a number within minutes.
  const size = pooled ? `x${pooled.size}${pooled.off ? ` +${pooled.off} off` : ''}` : '';
  const plans = new Map(accounts.map(a => [a, slice(planLabel(a) || '', PLAN_W)]));
  const ends = new Map(accounts.map(a => [a, renewalCell(a, T, now)]));
  const cols = {
    plan: Math.max(size.length, ...accounts.map(a => plans.get(a).length)),
    // Only a window the proxy stated is missing counts: an unmeasured account keeps the column.
    ses: !accounts.every(a => noSessionWindow(a.quota || {})),
    end: accounts.some(a => ends.get(a)),
  };
  const planCell = (color, text) => (cols.plan ? `${color}${ljust(text, cols.plan)}${T.RESET} ` : '');
  if (pooled) {
    const bg = rowBg();
    const track = trackCode(bg);
    // The gutter is wrapped in ANSI codes so the raw line does not begin with whitespace (Claude Code trims it).
    rows.push([`${T.DIM}     ${T.RESET}${T.BOLD}${ljust('FLEET', NAME_W)}${T.RESET} `
      + planCell(T.DIM, size)
      + `${T.DIM}${ljust('pooled', STATUS_W)}${T.RESET} `
      + optionalCell(cols.ses, sesCell(T, T.DIM, pooled.noFive, claudeBar(T, ...pooled.five, now, { track })), 5 + gaugeW(T, T.barWidth))
      + `${T.DIM}Wk${T.RESET} ${claudeBar(T, ...pooled.seven, now, { track })} `
      + `${T.DIM}Fbl${T.RESET} ${claudeBar(T, ...pooled.fable, now, { track })}`, bg]);
  }
  // Requests for a model the primary cannot take go elsewhere (the proxy's modelRoutes; none from an older proxy).
  const routes = Array.isArray(data.modelRoutes) ? data.modelRoutes.filter(r => r && typeof r === 'object') : [];
  // A route without a model is a model weekly window: the Fbl gauge's.
  const routeName = r => (r.model ? shortModel(r.model) : 'Fbl');
  for (const { n, account } of displayOrder(accounts)) {
    // The badge stays visible: the name gives way to it.
    const badge = Number.isInteger(account.rank) ? ` #${account.rank}` : '';
    const name = slice(asciiName(displayAccountName(account.name) || '?'), NAME_W - badge.length) + badge;
    const current = pinned != null ? n === pinned : account.name === data.currentAccount;
    const accent = T.rowColors.length ? T.rowColors[(n - 1) % T.rowColors.length] : T.DIM;
    const bg = rowBg();
    // Same trim guard as the FLEET gutter for the blank marker cell.
    const marker = current ? `${accent}>${T.RESET}` : `${T.DIM} ${T.RESET}`;
    const shown = cursorOn(ljust(name, NAME_W), cursor != null && account.name === cursor);
    const nameCell = current ? `${T.BOLD}${accent}${shown}${T.RESET}` : `${accent}${shown}${T.RESET}`;
    const q = account.quota || {};
    // Numbers the proxy has not refreshed for a while (another machine may have used the account): gray, age at the end.
    const stale = account.quotaStale === true && isNum(q.updatedAt);
    const end = ends.get(account);
    let row = `${marker}${accent}${rjust(String(n), 2)}.${T.RESET} ${nameCell} `
      + `${planCell(accent, plans.get(account))}${statusCell(T, account, now)} `
      + `${barsCell(T, q, now, accent, trackCode(bg), stale, cols.ses)}`
      + optionalCell(cols.end, end && ` ${accent}End${T.RESET} ${end}`, 5 + gaugeW(T, END_W));
    if (stale) row += ` ${T.DIM}${ageLabel(q.updatedAt, now)}${T.RESET}`;
    // Last on the row, so a narrow pane clips it first. `>` stays on the primary, where most requests go.
    // `manual`: the account picked to use now (`<pool> use`, the footer's Enter) — the order is not changed.
    const tags = isManual(data, account) ? ['manual'] : [];
    if (account.name === data.currentAccount) {
      tags.push(...routes.map(r => `no ${routeName(r)}${r.account == null ? ' (no account)' : ''}`));
    }
    tags.push(...routes.filter(r => r.n === n).map(r => `${routeName(r)} here`));
    if (tags.length) row += ` ${T.MAGENTA}${tags.join(', ')}${T.RESET}`;
    rows.push([row, bg]);
  }
  return paintRows(T, rows);
}

/** `claude N`'s pin (TEAMCLAUDE_STATUSLINE_INDEX). */
export function pinnedNumber(env) {
  const raw = env.TEAMCLAUDE_STATUSLINE_INDEX ?? '';
  if (!/^\s*[+-]?\d+\s*$/.test(raw)) return null;
  const n = Number.parseInt(raw, 10);
  return n >= 1 ? n : null;
}

/**
 * What the Claude Code status line prints (no trailing newline). `data` is a status object, null (proxy down)
 * or 'missing' (teamclaude not installed).
 */
export function claudeStatusText(session, data, { now = Date.now(), env = process.env } = {}) {
  const T = claudeTheme(env);
  const model = session?.model?.display_name || '';
  const parts = model ? [`${T.MAGENTA}${model}${T.RESET}`] : [];
  // Under the account footer the footer already shows the table.
  if (env.TEAMCLAUDE_HUD) return parts.join(' │ ');
  if (data === 'missing') return [...parts, `${T.DIM}teamclaude not installed${T.RESET}`].join(' │ ');
  if (!data) return [...parts, `${T.RED}TC down${T.RESET}`].join(' │ ');
  return [...parts, ...claudeRows(data, { now, theme: T, pinned: pinnedNumber(env) })].join(T.rowSep);
}

// ── status shapes ──

/** A status object the tables can draw: an object whose `accounts` is a list of objects. */
export function validStatus(data) {
  return Boolean(data) && typeof data === 'object' && !Array.isArray(data) && Array.isArray(data.accounts)
    && data.accounts.every(a => a && typeof a === 'object' && !Array.isArray(a));
}

/**
 * Client mode (`teamclaude remote use`): `teamclaude status --json` prints the remote pool's /teamproxy/status.
 * Map it onto the local shape the rows read; anything else passes through. No age is known, so no gray rows.
 */
export function fromRemote(data) {
  const accounts = data?.accounts;
  if (!data || typeof data !== 'object' || !('pool' in data) || !Array.isArray(accounts)
      || !accounts.every(a => a && typeof a === 'object' && 'n' in a)) return data;
  // Rows number by position, so build in `n` order (the remote's config order).
  const out = [...accounts].sort((a, b) => a.n - b.n).map(a => {
    const q = {};
    for (const [field, key] of [['session', 'unified5h'], ['weekly', 'unified7d'], ['fable', 'unified7dFable']]) {
      const gauge = a[field];
      if (gauge && typeof gauge === 'object' && isNum(gauge.pct)) { q[key] = gauge.pct / 100; q[`${key}Reset`] = gauge.resetsAt ?? null; }
    }
    // An older pool sends no fiveHourWindow: unknown, so the Ses column stays.
    if (typeof a.fiveHourWindow === 'boolean') q.sessionWindowStated = a.fiveHourWindow;
    return {
      name: a.name ?? null, enabled: a.enabled !== false, priority: a.priority ?? null, order: a.order ?? null, rank: a.rank ?? null,
      usable: typeof a.usable === 'boolean' ? a.usable : !['limit', 'wait', 'cool'].includes(a.state),
      status: a.state === 'error' ? 'error' : 'active', quota: q,
      ...(a.end ? { subscription: { endsAt: a.end } } : {}),
    };
  });
  return {
    currentAccount: accounts.find(a => a.active)?.name ?? null,
    accounts: out,
    ...(Array.isArray(data.modelRoutes) ? { modelRoutes: data.modelRoutes } : {}),
    ...(data.manualAccount && typeof data.manualAccount === 'object' ? { manualAccount: data.manualAccount } : {}),
  };
}

/** Field names of older status JSON (disabled, modelWeekly 7d_oi) onto the ones the rows read. */
export function normalize(data) {
  for (const account of data.accounts) {
    if (!('disabled' in account) && 'enabled' in account) account.disabled = !account.enabled;
    const q = account.quota && typeof account.quota === 'object' ? account.quota : {};
    if (!('unified7dFable' in q)) {
      const weekly = q.modelWeekly?.['7d_oi'];
      if (weekly && typeof weekly === 'object' && 'utilization' in weekly) {
        q.unified7dFable = weekly.utilization;
        q.unified7dFableReset = weekly.reset;
        account.quota = q;
      }
    }
  }
  return data;
}

// ── the statusLine command (install.sh, uninstall.sh, statusline-wrapper.mjs and `<pool> update` share it) ──

export const STATUSLINE_NODE = ['statusline-wrapper.mjs', 'statusline-teamclaude.mjs'];
// What an install before 2026-11-29 registered.
export const STATUSLINE_PYTHON = ['statusline-wrapper.py', 'statusline-teamclaude.py'];

/** shlex.quote: unquoted when only safe characters. */
export const shellQuote = s => (/^[\w@%+=:,./-]+$/.test(s) ? s : `'${s.replace(/'/g, `'"'"'`)}'`);

/** The first `count` words of a POSIX shell command (shlex.split rules), or null when the quoting is broken. */
export function shellWords(command, count = 2) {
  const words = []; let word = null; let quote = null;
  for (let i = 0; i < command.length; i++) {
    const ch = command[i];
    if (quote === "'") { if (ch === "'") quote = null; else word += ch; continue; }
    if (quote === '"') {
      if (ch === '"') quote = null;
      else if (ch === '\\' && '\\"$`\n'.includes(command[i + 1] ?? '')) word += command[++i];
      else word += ch;
      continue;
    }
    if (/\s/.test(ch)) {
      if (word != null) { words.push(word); word = null; if (words.length === count) return words; }
      continue;
    }
    word ??= '';
    if (ch === "'" || ch === '"') quote = ch;
    else if (ch === '\\') { if (i + 1 < command.length) word += command[++i]; } else word += ch;
  }
  if (quote) return null;
  if (word != null) words.push(word);
  return words.slice(0, count);
}

/** The program a status-line command runs: its first word, or the script after a `node` first word. */
export function commandScript(command) {
  const words = typeof command === 'string' ? shellWords(command.trim()) : null;
  if (!words?.length) return null;
  return /^node(\.exe)?$/i.test(basename(words[0])) && words[1] ? words[1] : words[0];
}

/** realpath, or the real folder plus the name for a file that is not there (Python's os.path.realpath). */
function realPath(path) {
  try { return realpathSync(path); } catch {
    try { return join(realpathSync(dirname(path)), basename(path)); } catch { return path; }
  }
}

/**
 * Does `command` run one of our files in `dir` (default: the Node pair and the Python pair) under any spelling —
 * a link, ~, a trailing slash, quoting, `node` in front? Saving our own wrapper as the "previous" status line made
 * it re-run itself forever.
 */
export function isOurStatusLine(command, dir, names = [...STATUSLINE_NODE, ...STATUSLINE_PYTHON]) {
  const script = commandScript(command);
  if (!script) return false;
  const resolved = realPath(script.replace(/^~(?=\/|$)/, homedir()));
  return names.some(name => resolved === realPath(join(dir, name)));
}

/**
 * `node` on PATH (stable across Node upgrades, like install.sh's `command -v node`), else this Node: the node a
 * status-line command written into a settings file names (`<pool> update`, src/hud/pool-statusline.js install).
 */
export function nodeOnPath(env = process.env) {
  for (const folder of (env.PATH || '').split(delimiter)) {
    // A relative entry means another folder from another cwd: never written into lasting settings.
    for (const name of isAbsolute(folder) ? ['node', 'node.exe'] : []) {
      try { accessSync(join(folder, name), constants.X_OK); return join(folder, name); } catch { /* next */ }
    }
  }
  return process.execPath;
}

/** The statusLine command for the wrapper in `dir`, run by `node` (Claude Code runs it through a shell). */
export const statusLineCommand = (node, dir) => `${shellQuote(node)} ${shellQuote(join(dir, 'statusline-wrapper.mjs'))}`;

// ── reading the proxy ──

/** Pool config path the CLI uses (src/config.js): TEAMCLAUDE_CONFIG for Claude, else ~/.config/<command>.json. */
export function poolConfigPath(pool, env = process.env) {
  if (pool === 'claude') {
    return env.TEAMCLAUDE_CONFIG || join(env.XDG_CONFIG_HOME || join(homedir(), '.config'), 'teamclaude.json');
  }
  return join(homedir(), '.config', `${POOLS[pool].command}.json`);
}

export function readJson(path) {
  return JSON.parse(readFileSync(path, 'utf8').replace(/^\uFEFF/, ''));
}

/** Port and key of the local proxy in `config` (the key is sent, never shown). */
export function proxyTarget(config, defaultPort) {
  const proxy = config?.proxy && typeof config.proxy === 'object' ? config.proxy : {};
  const port = proxy.port ?? defaultPort;
  if (!Number.isInteger(port) || port < 1024 || port > 65535) throw new Error('invalid local proxy port');
  return { port, apiKey: typeof proxy.apiKey === 'string' && proxy.apiKey ? proxy.apiKey : null };
}

/**
 * One request to 127.0.0.1 (no environment proxy: a fresh agent; no redirect: http.request never follows one).
 * Resolves { status, body } with the body capped at `limit` bytes.
 */
export function localRequest(port, path, { method = 'GET', headers = {}, body = null, timeout = 2000, limit = 1_048_576 } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path, method, agent: false, timeout,
      headers: { host: `127.0.0.1:${port}`, ...headers, ...(body != null ? { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) } : {}) } },
    res => {
      const chunks = []; let size = 0;
      res.on('data', chunk => {
        size += chunk.length;
        if (size > limit) { req.destroy(new Error('response too large')); return; }
        chunks.push(chunk);
      });
      res.on('end', () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString('utf8') }));
      res.on('error', reject);
    });
    req.on('timeout', () => req.destroy(new Error('timed out')));
    req.on('error', reject);
    req.end(body ?? undefined);
  });
}

/** GET /teamclaude/status with the identity headers (names are shown only to a local caller holding the key). */
export async function fetchStatus(config, defaultPort, { timeout = 2000 } = {}) {
  const { port, apiKey } = proxyTarget(config, defaultPort);
  const res = await localRequest(port, '/teamclaude/status', {
    timeout, headers: { 'x-teamcodex-status-identity': '1', ...(apiKey ? { 'x-api-key': apiKey } : {}) },
  });
  if (res.status < 200 || res.status > 299) throw new Error(`status HTTP ${res.status}`);
  const data = JSON.parse(res.body);
  if (!validStatus(data)) throw new Error('invalid status response');
  return data;
}

// Loopback by its spelling, after URL normalization (127.1 → 127.0.0.1, [::ffff:127.0.0.1] → [::ffff:7f00:1]).
const LOOPBACK_HOST = /^((.+\.)?localhost\.?|127\.\d+\.\d+\.\d+|0\.0\.0\.0|\[::1?\]|\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\])$/i;

/**
 * The status address of the pool Claude Code sends to when it is not this machine's: ANTHROPIC_BASE_URL (settings.json
 * `env`, or client-mode `teamclaude run`; the status line inherits Claude Code's environment) is a non-loopback
 * http(s) address and ANTHROPIC_API_KEY a key a header can carry. The status lives at that address's origin
 * (`/teamproxy/status`, src/remote.js). Else null.
 */
export function remoteStatusUrl(env = process.env) {
  const key = env.ANTHROPIC_API_KEY;
  if (typeof key !== 'string' || !/^[\x21-\x7e]{1,4096}$/.test(key)) return null;
  let url;
  try { url = new URL(env.ANTHROPIC_BASE_URL); } catch { return null; }
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password || LOOPBACK_HOST.test(url.hostname)) return null;
  return new URL('/teamproxy/status', url.origin);
}

/**
 * GET the remote pool's /teamproxy/status with `key` (the one Claude Code already sends to that host) as
 * src/remote-client.js reads it: x-api-key, no redirect (it could carry the key elsewhere), one deadline for the whole
 * answer, at most `limit` bytes. Mapped onto the local shape (fromRemote); throws on anything else.
 */
export async function fetchRemoteStatus(url, key, { timeout = 3000, limit = 1_048_576 } = {}) {
  const res = await fetch(url, { headers: { 'x-api-key': key }, redirect: 'error', signal: AbortSignal.timeout(timeout) });
  if (!res.ok || !res.body) {
    await res.body?.cancel().catch(() => {});
    throw new Error(`status HTTP ${res.status}`);
  }
  const chunks = []; let size = 0;
  for await (const chunk of res.body) {
    size += chunk.length;
    if (size > limit) throw new Error('response too large'); // leaving the loop cancels the body
    chunks.push(chunk);
  }
  const data = fromRemote(JSON.parse(Buffer.concat(chunks).toString('utf8')));
  if (!validStatus(data)) throw new Error('invalid status response');
  return data;
}

/** Codex: the subscription end recorded in each account's local ID token, for display only (never for routing). */
export function addLoginSubscriptions(data, config) {
  const configured = new Map((Array.isArray(config?.accounts) ? config.accounts : [])
    .filter(a => a && a.accountUuid).map(a => [a.accountUuid, a]));
  for (const account of data.accounts) {
    const local = configured.get(account.accountUuid);
    if (!local || account.subscription?.endsAt) continue;
    try {
      const payload = local.idToken.split('.')[1];
      const claims = JSON.parse(Buffer.from(payload.replace(/-/g, '+').replace(/_/g, '/'), 'base64').toString('utf8'));
      const auth = claims['https://api.openai.com/auth'] || {};
      if (auth.chatgpt_account_id !== (local.accountId || local.accountUuid)) continue;
      if (toMs(auth.chatgpt_subscription_active_until) != null) {
        account.subscription = { ...(account.subscription || {}), endsAt: auth.chatgpt_subscription_active_until,
          startsAt: auth.chatgpt_subscription_active_start, source: 'login', checkedAt: auth.chatgpt_subscription_last_checked };
      }
    } catch { /* no usable token metadata */ }
  }
  return data;
}

// ── Claude plan / billing metadata ──

/** GET the OAuth profile of one account (the proxy's status carries no plan). Exact account identity only. */
function fetchProfile(token, { timeout = 1500 } = {}) {
  return new Promise(resolve => {
    const req = https.request({ host: 'api.anthropic.com', path: '/api/oauth/profile', agent: false, timeout,
      headers: { Authorization: `Bearer ${token}` } }, res => {
      const chunks = []; let size = 0;
      res.on('data', chunk => { size += chunk.length; if (size > 262_144) req.destroy(); else chunks.push(chunk); });
      res.on('end', () => {
        if (res.statusCode < 200 || res.statusCode > 299) return resolve(null);
        try { resolve(JSON.parse(Buffer.concat(chunks).toString('utf8'))); } catch { resolve(null); }
      });
      res.on('error', () => resolve(null));
    });
    req.on('timeout', () => req.destroy());
    req.on('error', () => resolve(null));
    req.end();
  });
}

/** Write `text` to `path` through a private (0600) temporary file in the same folder. */
export function writePrivate(path, text) {
  const temporary = join(dirname(path), `.${randomBytes(6).toString('hex')}.tmp`);
  try {
    writeFileSync(temporary, text, { mode: 0o600, flag: 'wx' });
    renameSync(temporary, path);
  } catch {
    try { unlinkSync(temporary); } catch { /* not written */ }
  }
}

/** Read a JSON file only when this user owns it (a cache in a shared /tmp could be planted by someone else). */
export function readOwnJson(path, maxAgeMs = Infinity) {
  try {
    const st = statSync(path);
    if (typeof process.getuid === 'function' && st.uid !== process.getuid()) return null;
    if (Date.now() - st.mtimeMs >= maxAgeMs) return null;
    return JSON.parse(readFileSync(path, 'utf8').replace(/^\uFEFF/, ''));
  } catch {
    return null;
  }
}

/** Restore plan and billing metadata the proxy omits (cached an hour, 60 s after a miss; no credentials cached). */
export async function addProfiles(data, config, cachePath, { now = Date.now(), fetch = fetchProfile } = {}) {
  const cached = readOwnJson(cachePath);
  const cache = cached && typeof cached === 'object' && !Array.isArray(cached) ? cached : {};
  const configured = new Map((Array.isArray(config?.accounts) ? config.accounts : [])
    .filter(a => a && a.accountUuid).map(a => [a.accountUuid, a]));
  const seconds = now / 1000;
  await Promise.all(data.accounts.map(async account => {
    const uuid = account.accountUuid;
    const local = configured.get(uuid);
    if (account.profile || !local || !local.accessToken) return;
    let entry = cache[uuid] && typeof cache[uuid] === 'object' ? cache[uuid] : {};
    const ttl = entry.profile ? 3600 : 60;
    const age = seconds - (isNum(entry.checkedAt) ? entry.checkedAt : 0);
    if (!(age >= 0 && age < ttl)) {
      entry = { checkedAt: seconds };
      const profile = await fetch(local.accessToken);
      if (profile?.account?.uuid === uuid) {
        const org = profile.organization || {};
        entry.profile = { orgType: org.organization_type, rateLimitTier: org.rate_limit_tier,
          subscriptionStatus: org.subscription_status, subscriptionCreatedAt: org.subscription_created_at };
      }
    }
    cache[uuid] = entry;
    if (entry.profile) account.profile = entry.profile;
  }));
  const kept = JSON.stringify(Object.fromEntries(Object.entries(cache).filter(([k]) => configured.has(k))));
  // The footer reads every two seconds: write only what changed.
  if (kept !== JSON.stringify(cached)) writePrivate(cachePath, kept);
  return data;
}

/** Status line cache file (TC_SL_CACHE_FILE, else $TMPDIR/tc-statusline-cache-<uid>.json). */
export function statusCachePath(env = process.env) {
  const uid = typeof process.getuid === 'function' ? process.getuid() : 0;
  return env.TC_SL_CACHE_FILE || join(tmpdir(), `tc-statusline-cache-${uid}.json`);
}

function runStatusJson(env) {
  return new Promise(resolve => {
    let out = '';
    let child;
    try {
      child = spawn('teamclaude', ['status', '--json'], { env, stdio: ['ignore', 'pipe', 'ignore'] });
    } catch {
      resolve({ code: 1, out: '' });
      return;
    }
    const timer = setTimeout(() => child.kill('SIGKILL'), 5000);
    child.stdout.on('data', chunk => { out += chunk; });
    child.on('error', err => { clearTimeout(timer); resolve({ missing: err.code === 'ENOENT', code: 1, out: '' }); });
    child.on('close', code => { clearTimeout(timer); resolve({ code, out }); });
  });
}

/**
 * The Claude pool's status for the status line: the cache when fresh (TC_SL_CACHE_TTL, default 15 s), else the pool
 * Claude Code sends to when that is another machine's (remoteStatusUrl: read first, because a machine may keep an
 * empty local pool running beside it, 2026-11-30), else the running local proxy (+ plan profiles), else the remote
 * pool saved in `teamclaude.json` client mode (`client.url`/`client.token`, when Claude Code itself has no remote
 * ANTHROPIC_BASE_URL — e.g. bare `claude` on Windows), else `teamclaude status --json` (an older build). A remote
 * that does not answer falls through to the local order. Returns the status, null (down or malformed) or 'missing'
 * (no teamclaude).
 */
export async function loadClaudeStatus({ env = process.env, now = Date.now() } = {}) {
  const cachePath = statusCachePath(env);
  const ttl = Number.parseFloat(env.TC_SL_CACHE_TTL ?? '15');
  const ttlMs = (Number.isFinite(ttl) ? ttl : 15) * 1000;
  const remote = remoteStatusUrl(env);
  // A remote pool's table is cached with its origin: another session of this user on another pool never draws it.
  const cached = readOwnJson(cachePath, ttlMs);
  if (validStatus(cached) && (cached.statusSource ?? null) === (remote?.origin ?? null)) return cached;
  let data = null;
  // A remote that just failed is left alone for one cache period: each try may cost its whole deadline.
  const failedPath = `${cachePath}.remote-failed`;
  if (remote && readOwnJson(failedPath, ttlMs)?.origin !== remote.origin) {
    try {
      data = { ...await fetchRemoteStatus(remote, env.ANTHROPIC_API_KEY), statusSource: remote.origin };
    } catch {
      data = null;
      writePrivate(failedPath, JSON.stringify({ origin: remote.origin }));
    }
  }
  let config = {};
  if (!data) {
    try {
      try { config = readJson(poolConfigPath('claude', env)); } catch { /* defaults */ }
      data = await addProfiles(await fetchStatus(config, 3456, { timeout: 3000 }), config, `${cachePath}.profiles`, { now });
    } catch {
      data = null;
    }
  }
  if (!data && !remote) {
    const client = config?.client;
    const clientRemote = client && typeof client === 'object'
      ? remoteStatusUrl({ ANTHROPIC_BASE_URL: client.url, ANTHROPIC_API_KEY: client.token })
      : null;
    if (clientRemote && readOwnJson(failedPath, ttlMs)?.origin !== clientRemote.origin) {
      try {
        data = { ...await fetchRemoteStatus(clientRemote, client.token), statusSource: null };
      } catch {
        data = null;
        writePrivate(failedPath, JSON.stringify({ origin: clientRemote.origin }));
      }
    }
  }
  if (!data) {
    const run = await runStatusJson(env);
    if (run.missing) return 'missing';
    try { data = run.code === 0 ? fromRemote(JSON.parse(run.out.replace(/^\uFEFF/, ''))) : null; } catch { data = null; }
  }
  if (!validStatus(data)) return null;
  normalize(data);
  writePrivate(cachePath, JSON.stringify(data));
  return data;
}

function layoutHasMod(node, modName) {
  if (!node || typeof node !== 'object') return false;
  if (Array.isArray(node)) return node.some(item => layoutHasMod(item, modName));
  if (node.content && typeof node.content === 'object' && node.content.mod === modName) return true;
  return Array.isArray(node.children) && node.children.some(child => layoutHasMod(child, modName));
}

function docsHasTerminal(node, terminalId) {
  if (!node || typeof node !== 'object') return false;
  if (Array.isArray(node)) return node.some(item => docsHasTerminal(item, terminalId));
  if (node.content && typeof node.content === 'object' && node.content.terminal === terminalId) return true;
  return Object.values(node).some(v => typeof v === 'object' && v !== null && docsHasTerminal(v, terminalId));
}

/**
 * True when this process runs inside a Herdr Desktop pane whose active layout already embeds the native
 * `teamproxy-hud` mod. Plain terminals (no HC_TERMINAL_ID, or an attached hc terminal with no Herdr desktop pane)
 * return false so they keep their own terminal status-line table.
 */
export function herdrEmbeddedHudActive(env = process.env, modName = 'teamproxy-hud') {
  const override = String(env.TEAMPROXY_HERDR_MOD ?? '').trim().toLowerCase();
  if (override === '0' || override === 'false' || override === 'no' || override === 'off') return false;
  if (override === '1' || override === 'true' || override === 'yes' || override === 'on') return true;
  const me = env.HC_TERMINAL_ID;
  if (!me) return false;
  const home = env.HOME || homedir();
  const appHome = env.HERDR_APP_HOME || join(home, '.config', 'herdr-app');
  try {
    statSync(join(appHome, 'mods', modName, 'main.js'));
  } catch { return false; }
  let layoutName = 'main';
  try {
    const shared = readJson(join(appHome, 'shared.json'));
    if (typeof shared?.layout === 'string' && shared.layout) layoutName = shared.layout;
  } catch { return false; }
  if (layoutName.includes('/') || layoutName.includes('\\') || layoutName.includes('..')) return false;
  let layoutDoc;
  try {
    layoutDoc = readJson(join(appHome, 'layouts', `${layoutName}.json`));
  } catch { return false; }
  if (!layoutHasMod(layoutDoc, modName)) return false;
  const stateHome = env.XDG_STATE_HOME || join(home, '.local', 'state');
  const session = env.HC_SESSION || 'default';
  try {
    const docs = readJson(join(stateHome, 'herdr-core', session, 'docs.json'));
    return docsHasTerminal(docs, me);
  } catch { return false; }
}
