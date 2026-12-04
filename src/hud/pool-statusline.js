#!/usr/bin/env node
// The account table inside the status line of the Codex CLI, agy, grok and cursor-agent — for a terminal with no
// Herdr account footer (src/hud/footer.js), the way the Claude Code status line already shows it
// (statusline/statusline-teamclaude.mjs). One table drawing: src/hud/render.js fitPool, fitted to each CLI's lines
// and width. Under the footer (TEAMCLAUDE_HUD set by src/hud/launcher.py) it draws nothing.
//
//   node pool-statusline.js --pool agy|grok|cursor --config <pool config>   a status-line command: session JSON on
//       stdin; prints the user's own earlier status line first (recorded at install), then the table. Always exit
//       0 within 1.5 s; prints nothing of ours while the proxy is down.
//   node pool-statusline.js --mcp --pool codex --config <pool config> [--width N]   Codex's status line provider:
//       line-delimited MCP over stdio; reads the proxy every two seconds and answers each read from that cache.
//       Never answers a JSON-RPC error except for an unknown method (one error stops Codex's status line for good).
//
// `<pool> run` puts it in place (src/index.js): Codex through `-c` overrides, agy through `--settings` (both for that
// session only), grok and cursor-agent once in the user's own settings file (no launch-time option exists), with a
// backup and the earlier command kept in `<pool config>.statusline.json`. Everything here uses Node built-ins only.

import { spawn } from 'node:child_process';
import { copyFileSync, chmodSync, readFileSync, realpathSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { randomBytes } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import {
  POOLS, addLoginSubscriptions, asciiName, fetchStatus, fitPool, herdrEmbeddedHudActive, nodeOnPath, proxyTarget, readJson, shellQuote, shellWords,
} from './render.js';

export const SCRIPT_PATH = fileURLToPath(import.meta.url);
/** Next to the pool config: what install put where, and the status line that was there before. */
export const STATE_SUFFIX = '.statusline.json';
// statusline-wrapper.mjs's mark: a command that reaches this script again under the earlier one prints nothing.
const WRAPPED = 'TEAMCLAUDE_STATUSLINE_WRAPPED';
const DEFAULT_PORTS = { codex: 3457, agy: 3458, grok: 3459, cursor: 3460 };
// Lines each CLI shows (measured 2026-11-29): codex 3, grok 5 (a sixth turns the fifth into "… N more"), agy and
// cursor-agent 20.
const MAX_LINES = { codex: 3, agy: 20, grok: 5, cursor: 20 };
const STATUS_TIMEOUT_MS = 1000;
const PREVIOUS_TIMEOUT_MS = 1000;
const STDIN_WAIT_MS = 200;
const DEADLINE_MS = 1450;
const MCP_REFRESH_MS = 2000;

// ── which launches get it ──

// Flags that print and exit, and subcommands that are not the chat screen (src/hud/launcher.py MODES and
// ONESHOT_SUBCOMMANDS, plus help). Codex: `codex --help` of 0.172.0; resume and fork open the chat screen.
const ONESHOT_FLAGS = {
  codex: ['V', 'version', 'h', 'help'],
  agy: ['p', 'print', 'prompt', 'version', 'h', 'help'],
  grok: ['p', 'single', 'prompt-file', 'prompt-json', 'v', 'version', 'h', 'help'],
  cursor: ['p', 'print', 'list-models', 'v', 'version', 'h', 'help'],
};
const ONESHOT_SUBCOMMANDS = {
  codex: ['agents', 'exec', 'e', 'review', 'login', 'logout', 'mcp', 'plugin', 'app-server', 'remote-control', 'completion',
    'update', 'doctor', 'sandbox', 'debug', 'apply', 'a', 'queue', 'archive', 'delete', 'migrate-rollouts', 'migrate-nfs-db',
    'unarchive', 'cloud', 'exec-server', 'features', 'help', 'mcp-server', 'app'],
  grok: ['agent', 'models', 'version'],
  cursor: ['about', 'bedrock', 'create-chat', 'generate-rule', 'help', 'install-shell-integration', 'login', 'logout', 'mcp',
    'models', 'persist', 'plugin', 'rule', 'status', 'team', 'uninstall-shell-integration', 'update', 'whoami', 'worker'],
};
// Codex options that take a value, so the word after them is not the subcommand.
const CODEX_VALUE_OPTIONS = new Set(['-c', '--config', '--enable', '--disable', '--remote', '--remote-auth-token-env', '-i',
  '--image', '-m', '--model', '--local-provider', '-p', '--profile', '-s', '--sandbox', '-a', '--ask-for-approval', '-C',
  '--cd', '--add-dir']);

const optionsOf = args => { const end = args.indexOf('--'); return end < 0 ? args : args.slice(0, end); };

/** Does `<pool> run <args>` open the CLI's chat screen (where a status line shows)? */
export function interactiveRun(pool, args) {
  const options = optionsOf(args);
  if (options.some(a => a.startsWith('-') && ONESHOT_FLAGS[pool].includes(a.replace(/^-+/, '').split('=')[0]))) return false;
  let first = options[0];
  if (pool === 'codex') {
    first = undefined;
    for (let i = 0; i < options.length; i++) {
      const a = options[i];
      if (CODEX_VALUE_OPTIONS.has(a)) { i++; continue; }
      if (!a.startsWith('-')) { first = a; break; }
    }
  }
  return !(first !== undefined && (ONESHOT_SUBCOMMANDS[pool] || []).includes(first));
}

/** Codex's own `tui.status_line_provider`, in its arguments or config.toml (comments aside). */
function codexHasProvider(args, userConfig) {
  const options = optionsOf(args);
  const named = options.some((a, i) => {
    const value = a === '-c' || a === '--config' ? options[i + 1] ?? ''
      : a.startsWith('--config=') ? a.slice(9) : a.startsWith('-c') ? a.slice(2) : null;
    return value != null && /^\s*tui\s*\.\s*status_line_provider\s*=/.test(value);
  });
  const configured = String(userConfig || '').split('\n').some(line => /status_line_provider/.test(line.replace(/#.*/, '')));
  return named || configured;
}

/**
 * Add the status line to a codex / agy launch? Only the chat screen, only without the footer (TEAMCLAUDE_HUD), and
 * not over the user's own choice (codex `tui.status_line_provider`, agy `--settings`, whose merge is unknown).
 */
export function wantsStatusLine(pool, args, { env = process.env, userConfig = '' } = {}) {
  if (env.TEAMCLAUDE_HUD || herdrEmbeddedHudActive(env) || !interactiveRun(pool, args)) return false;
  if (pool === 'codex') return !codexHasProvider(args, userConfig);
  if (pool === 'agy') return !optionsOf(args).some(a => a === '--settings' || a.startsWith('--settings='));
  return false;
}

/** Install into grok's / cursor-agent's settings? Every chat-screen launch, the footer or not (we hide ourselves). */
export const wantsInstall = (pool, args) => (pool === 'grok' || pool === 'cursor') && interactiveRun(pool, args);

// ── the commands ──

const commandWords = (node, script, pool, configPath) => [node, script, '--pool', pool, '--config', configPath];

/** A shell command (agy and grok run theirs through a shell). */
export const shellCommand = (node, script, pool, configPath) => commandWords(node, script, pool, configPath).map(shellQuote).join(' ');

/**
 * cursor-agent runs its command without a shell, split by string-argv 0.3.2 (whitespace; a word in matching quotes
 * loses them, quotes inside a word stay) with a leading `~` expanded (read in the 2026.11.22 bundle). Our words go
 * in double quotes when they hold whitespace; a word with a quote cannot be written back, so null.
 */
export function cursorCommand(node, script, configPath) {
  const words = commandWords(node, script, 'cursor', configPath);
  if (words.some(w => /["']/.test(w) || !w)) return null;
  return words.map(w => (/\s/.test(w) ? `"${w}"` : w)).join(' ');
}

/** string-argv 0.3.2, as cursor-agent splits its status-line command. */
export function cursorArgv(command) {
  const re = /([^\s'"]([^\s'"]*(['"])([^\3]*?)\3)+[^\s'"]*)|[^\s'"]+|(['"])([^\5]*?)\5/gi;
  const out = [];
  let m;
  while ((m = re.exec(command)) !== null) out.push([m[1], m[6], m[0]].find(v => typeof v === 'string'));
  return out;
}

/** Is `command` this script (any install, any spelling)? It is never chained to itself. */
function isOurCommand(pool, command) {
  const words = pool === 'cursor' ? cursorArgv(command) : shellWords(String(command).trim(), 2) ?? [];
  const script = /^node(\.exe)?$/i.test(basename(words[0] || '')) ? words[1] : words[0];
  return typeof script === 'string' && basename(script) === 'pool-statusline.js';
}

/** agy: `--settings` for this session only (agy never saves it); agy's own line stays above ours. */
export function agySettingsArgs({ node = process.execPath, script = SCRIPT_PATH, configPath }) {
  return ['--settings', JSON.stringify({
    statusLine: { type: 'command', command: shellCommand(node, script, 'agy', configPath), stack_with_default: true },
  })];
}

// ── install into grok's and cursor-agent's settings ──

/** grok reads `[ui.status_line]` only from `$GROK_HOME/config.toml` (default ~/.grok). */
export const grokConfigFile = (env = process.env) => join(env.GROK_HOME || join(env.HOME || homedir(), '.grok'), 'config.toml');

/** cursor-agent: CURSOR_CONFIG_DIR, else $XDG_CONFIG_HOME/cursor, else ~/.cursor (its own order). */
export function cursorConfigFile(env = process.env) {
  const dir = env.CURSOR_CONFIG_DIR?.trim() ? env.CURSOR_CONFIG_DIR
    : env.XDG_CONFIG_HOME?.trim() ? join(env.XDG_CONFIG_HOME, 'cursor') : join(env.HOME || homedir(), '.cursor');
  return join(dir, 'cli-config.json');
}

/** A single-line TOML string at the start of `text` and what follows it, or null (multi-line or broken). */
function tomlString(text) {
  if (text.startsWith("'''") || text.startsWith('"""')) return null;
  if (text[0] === "'") {
    const end = text.indexOf("'", 1);
    return end < 0 ? null : { value: text.slice(1, end), rest: text.slice(end + 1) };
  }
  if (text[0] !== '"') return null;
  const escapes = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' };
  let value = '';
  for (let i = 1; i < text.length; i++) {
    const ch = text[i];
    if (ch === '"') return { value, rest: text.slice(i + 1) };
    if (ch !== '\\') { value += ch; continue; }
    const next = text[++i];
    if (next in escapes) value += escapes[next];
    else if (next === 'u' || next === 'U') {
      const size = next === 'u' ? 4 : 8;
      const hex = text.slice(i + 1, i + 1 + size);
      if (!/^[0-9a-fA-F]+$/.test(hex) || hex.length !== size) return null;
      value += String.fromCodePoint(Number.parseInt(hex, 16));
      i += size;
    } else return null;
  }
  return null;
}

const SECTION = /^\s*\[\s*ui\s*\.\s*status_line\s*\]\s*(#.*)?$/;
const KNOWN_GROK_KEYS = new Set(['type', 'command', 'refresh_interval']);
// grok drops a [ui.status_line] without it (1.0.92 configWarnings: `needs type = "builtin" or "command"`).
const GROK_TYPE = 'type = "command"';

/**
 * grok config.toml: the command now in `[ui.status_line]` and the edit that puts `ours` there — a new section at the
 * end (with `type = "command"` and `refresh_interval = 10`; grok runs the command again only on events otherwise) or
 * that section's `command` line replaced, plus `type = "command"` under the header when the section has no `type`
 * (`addsType`: an install from before the type line gets just that line; a `type` the user wrote stays). Anything else
 * (other keys there, another spelling of the table) is left alone.
 */
function grokEdit(text, ours) {
  const lines = text.split(/(?<=\n)/).filter(l => l !== '');
  const bare = l => l.replace(/\r?\n$/, '');
  const headers = lines.map((l, i) => (SECTION.test(bare(l)) ? i : -1)).filter(i => i >= 0);
  if (headers.length > 1) return { skip: 'grok config.toml has [ui.status_line] twice' };
  if (!headers.length) {
    if (lines.some(l => /status_line/.test(bare(l).replace(/#.*/, '')))) return { skip: 'grok config.toml sets status_line another way' };
    const section = `[ui.status_line]\n${GROK_TYPE}\ncommand = ${JSON.stringify(ours)}\nrefresh_interval = 10\n`;
    const body = text && !text.endsWith('\n') ? `${text}\n` : text;
    return { current: null, text: `${body}${body.trim() ? '\n' : ''}${section}` };
  }
  const head = headers[0];
  let end = lines.findIndex((l, i) => i > head && /^\s*\[/.test(l));
  if (end < 0) end = lines.length;
  if (lines.some((l, i) => (i < head || i >= end) && /status_line/.test(bare(l).replace(/#.*/, '')))) {
    return { skip: 'grok config.toml sets status_line another way' };
  }
  let commandAt = -1; let current = null; let typed = false;
  for (let i = head + 1; i < end; i++) {
    const line = bare(lines[i]);
    if (!line.trim() || line.trim().startsWith('#')) continue;
    const m = /^(\s*)([A-Za-z0-9_-]+)\s*=\s*(.*)$/.exec(line);
    if (!m || !KNOWN_GROK_KEYS.has(m[2])) return { skip: `grok [ui.status_line] has a key teamproxy does not know (${asciiName(m?.[2] ?? line.trim()).slice(0, 40)})` };
    if (m[2] === 'type') typed = true;
    if (m[2] !== 'command') continue;
    const parsed = tomlString(m[3]);
    if (!parsed || !/^\s*(#.*)?$/.test(parsed.rest)) return { skip: 'grok [ui.status_line] command is not a one-line string' };
    commandAt = i; current = parsed.value;
  }
  const out = [...lines];
  // Our command already there (any spelling): its line keeps its bytes.
  if (commandAt >= 0 && current !== ours) {
    const ending = /\r?\n$/.exec(lines[commandAt])?.[0] ?? '';
    out[commandAt] = `${/^\s*/.exec(lines[commandAt])[0]}command = ${JSON.stringify(ours)}${ending}`;
  }
  const added = [...(typed ? [] : [GROK_TYPE]), ...(commandAt < 0 ? [`command = ${JSON.stringify(ours)}`] : [])];
  if (added.length) {
    const ending = /\r?\n$/.exec(lines[head])?.[0] || '\n';
    if (!/\n$/.test(lines[head])) out[head] = `${lines[head]}\n`;
    out.splice(head + 1, 0, ...added.map(line => `${line}${ending}`));
  }
  return { current, text: out.join(''), addsType: !typed };
}

/** The end of the JSON value starting at `i` (valid JSON only: the text was parsed first). */
function jsonValueEnd(text, i) {
  if (text[i] === '"') {
    for (i++; text[i] !== '"'; i++) if (text[i] === '\\') i++;
    return i + 1;
  }
  if (text[i] === '{' || text[i] === '[') {
    let depth = 0;
    for (; i < text.length; i++) {
      const ch = text[i];
      if (ch === '"') { i = jsonValueEnd(text, i) - 1; continue; }
      if (ch === '{' || ch === '[') depth++;
      else if ((ch === '}' || ch === ']') && --depth === 0) return i + 1;
    }
    return i;
  }
  return i + /^[^,\]}\s]*/.exec(text.slice(i))[0].length;
}

const skipSpace = (text, i) => i + /^\s*/.exec(text.slice(i))[0].length;

/** The members of the object at `open` with where their key and value sit. */
function jsonMembers(text, open) {
  const members = [];
  let i = skipSpace(text, open + 1);
  while (text[i] !== '}') {
    const keyStart = i;
    const keyEnd = jsonValueEnd(text, i);
    const key = JSON.parse(text.slice(keyStart, keyEnd));
    const valueStart = skipSpace(text, skipSpace(text, keyEnd) + 1);
    const valueEnd = jsonValueEnd(text, valueStart);
    members.push({ key, keyStart, valueStart, valueEnd });
    i = skipSpace(text, valueEnd);
    if (text[i] === ',') i = skipSpace(text, i + 1);
  }
  return { members, close: i };
}

const withoutStatusLine = object => JSON.stringify({ ...object, statusLine: undefined });

/**
 * cursor-agent cli-config.json: the command now in `statusLine` and the edit that puts `ours` there — only the
 * `command` string replaced, or a `statusLine` member added first; every other byte stays. cursor-agent re-reads
 * the file before it rewrites it, so the member survives.
 */
function cursorEdit(rawText, ours) {
  const text = rawText.replace(/^\uFEFF/, '');
  let parsed;
  try { parsed = JSON.parse(text); } catch { return { skip: 'cursor cli-config.json is not valid JSON' }; }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return { skip: 'cursor cli-config.json is not an object' };
  const open = skipSpace(text, 0);
  const { members, close } = jsonMembers(text, open);
  const line = parsed.statusLine;
  let edited; let current = null;
  if (line !== undefined) {
    if (!line || typeof line !== 'object' || line.type !== 'command' || typeof line.command !== 'string') {
      return { skip: 'cursor statusLine is not a command status line' };
    }
    current = line.command;
    const member = members.filter(m => m.key === 'statusLine').at(-1);
    const command = jsonMembers(text, member.valueStart).members.filter(m => m.key === 'command').at(-1);
    edited = text.slice(0, command.valueStart) + JSON.stringify(ours) + text.slice(command.valueEnd);
  } else {
    const ours_ = `"statusLine": {"type": "command", "command": ${JSON.stringify(ours)}}`;
    edited = members.length
      ? `${text.slice(0, open + 1)}${text.slice(open + 1, members[0].keyStart)}${ours_},${text.slice(open + 1)}`
      : `${text.slice(0, open)}{\n  ${ours_}\n}${text.slice(close + 1)}`;
  }
  try {
    const check = JSON.parse(edited);
    if (check.statusLine?.command !== ours || withoutStatusLine(check) !== withoutStatusLine(parsed)) throw new Error('changed');
  } catch {
    return { skip: 'cursor cli-config.json could not be edited in place' };
  }
  return { current, text: edited };
}

export function readState(configPath) {
  try {
    const state = JSON.parse(readFileSync(`${configPath}${STATE_SUFFIX}`, 'utf8').replace(/^\uFEFF/, ''));
    return state && typeof state === 'object' && !Array.isArray(state) ? state : null;
  } catch {
    return null;
  }
}

/** Write `text` to `path` through a 0600 temporary file in the same folder and a rename. */
function writeAtomic(path, text) {
  const temporary = join(dirname(path), `.${basename(path)}.${randomBytes(6).toString('hex')}.tmp`);
  try {
    writeFileSync(temporary, text, { mode: 0o600, flag: 'wx' });
    renameSync(temporary, path);
  } catch (err) {
    try { unlinkSync(temporary); } catch { /* not written */ }
    throw err;
  }
}

const stamp = date => date.toISOString().replace(/[-:]/g, '').replace(/\.\d+Z$/, 'Z');

/**
 * Put our command into grok's or cursor-agent's settings once. Returns { action, file }: installed, updated (our
 * own line under an older node path), present, removed-by-user (installed before and taken out since: never put
 * back), skipped (one line through `log`, once per reason). The settings outlive this Node, so the command names
 * the `node` on PATH (`nodeOnPath`), as `<pool> update` does for the Claude status line.
 */
export function installStatusLine(pool, { env = process.env, node = nodeOnPath(env), script = SCRIPT_PATH, configPath, log = line => console.error(line), now = new Date() }) {
  const title = POOLS[pool].title;
  const file = pool === 'grok' ? grokConfigFile(env) : cursorConfigFile(env);
  const state = readState(configPath);
  const statePath = `${configPath}${STATE_SUFFIX}`;
  const skip = why => {
    // Said once: every launch would repeat it until the user changes something.
    if (state?.notice !== why) {
      log(`[${title}] Status line not set up: ${why}.`);
      try { writeAtomic(statePath, `${JSON.stringify({ ...state, notice: why }, null, 2)}\n`); } catch { /* said again next time */ }
    }
    return { action: 'skipped', file };
  };
  const ours = pool === 'grok' ? shellCommand(node, script, pool, configPath) : cursorCommand(node, script, configPath);
  if (!ours) return skip('a path holds a quote cursor-agent cannot read back');
  // A settings file kept as a link (a dotfiles folder) stays one: read, back up and replace what it points at.
  let target = file;
  try { target = realpathSync(file); } catch { /* not there yet */ }
  let text = null;
  try { text = readFileSync(target, 'utf8'); } catch (err) {
    if (err.code !== 'ENOENT') return skip(`${file} could not be read (${err.code})`);
  }
  if (text == null) {
    if (pool === 'cursor') return skip(`${file} is not there yet (cursor-agent writes it on its first run)`);
    try { if (!statSync(dirname(file)).isDirectory()) throw new Error('not a folder'); } catch {
      return skip(`${dirname(file)} is not there (grok not set up)`);
    }
  }
  const edit = pool === 'grok' ? grokEdit(text ?? '', ours) : cursorEdit(text, ours);
  if (edit.skip) return skip(edit.skip);
  const mine = edit.current != null && isOurCommand(pool, edit.current);
  // Our line as it should be. A grok install from before `type = "command"` is not: it gets that line.
  const inPlace = edit.current === ours && !edit.addsType;
  if (state?.file === file) {
    if (!mine) return { action: 'removed-by-user', file };
    if (inPlace) return { action: 'present', file };
  }
  const record = { file, command: ours, installedAt: now.toISOString(),
    previous: state?.file === file ? state.previous ?? null : mine ? null : edit.current };
  // The record first: a crash between the two leaves a record without the line ("removed"), never our line
  // without the earlier command it replaced.
  writeAtomic(statePath, `${JSON.stringify(record, null, 2)}\n`);
  if (mine && inPlace) return { action: 'present', file };
  let backup = null;
  try {
    if (text != null) {
      backup = `${target}.bak-teamproxy-${stamp(now)}`;
      copyFileSync(target, backup);
      chmodSync(backup, 0o600);
    }
    writeAtomic(target, edit.text);
  } catch (err) {
    try { if (state) writeAtomic(statePath, `${JSON.stringify(state, null, 2)}\n`); else unlinkSync(statePath); } catch { /* kept */ }
    return skip(`${file} could not be written (${err.code || err.message})`);
  }
  const action = mine ? 'updated' : 'installed';
  if (action === 'installed') log(`[${title}] Account table added to the ${pool === 'grok' ? 'grok' : 'cursor-agent'} status line: ${file}${backup ? ` (backup ${backup})` : ''}.`);
  return { action, file, backup };
}

// ── drawing ──

/** The pool's status for the table, or null (down, refused, malformed). */
export async function loadPoolStatus(pool, configPath, timeout = STATUS_TIMEOUT_MS) {
  let config = {};
  try { config = readJson(configPath); } catch { /* defaults */ }
  try {
    const data = await fetchStatus(config, DEFAULT_PORTS[pool], { timeout });
    return pool === 'codex' ? addLoginSubscriptions(data, config) : data;
  } catch {
    return null;
  }
}

const positive = value => (Number.isInteger(value) && value > 0 ? value : null);

// What `<pool> run` hands grok / cursor-agent (buildGrokRunEnv / buildCursorRunEnv); their status line inherits it.
const POOL_ENDPOINT = { grok: 'GROK_CLI_CHAT_PROXY_BASE_URL', cursor: 'CURSOR_API_ENDPOINT' };

/**
 * Does this session go through the pool? grok and cursor-agent run the command installed in the user's settings in
 * every session, plain `grok` / `cursor-agent` too: the table belongs only under one whose endpoint is this pool's
 * loopback port. agy and codex get it per launch from `<pool> run` only.
 */
export function throughPool(pool, env, configPath) {
  const name = POOL_ENDPOINT[pool];
  if (!name) return true;
  let url;
  try { url = new URL(env[name]); } catch { return false; }
  if (!['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname)) return false;
  let config = {};
  try { config = readJson(configPath); } catch { /* defaults */ }
  try { return Number(url.port) === proxyTarget(config, DEFAULT_PORTS[pool]).port; } catch { return false; }
}

/** Run the user's earlier status line with the same stdin; '' when it fails, hangs or prints nothing. */
function runPrevious(pool, command, payload, env, timeout = PREVIOUS_TIMEOUT_MS) {
  return new Promise(resolve => {
    let file; let args;
    if (pool === 'cursor') {
      [file, ...args] = cursorArgv(command);
      if (!file) { resolve(''); return; }
      if (file === '~' || file.startsWith('~/')) file = join(homedir(), file.slice(1));
    } else {
      file = '/bin/sh'; args = ['-c', command];
    }
    let out = ''; let done = false;
    const finish = text => { if (!done) { done = true; clearTimeout(timer); resolve(text); } };
    let child;
    try {
      // Its own process group, so a timeout ends whatever it started too.
      child = spawn(file, args, { env: { ...env, [WRAPPED]: '1' }, stdio: ['pipe', 'pipe', 'ignore'], detached: true, shell: false });
    } catch { resolve(''); return; }
    const timer = setTimeout(() => {
      try { process.kill(-child.pid, 'SIGKILL'); } catch { /* gone */ }
      child.stdout.destroy();
      finish('');
    }, timeout);
    child.stdout.on('data', chunk => { if (out.length < 65_536) out += chunk; });
    child.on('error', () => finish(''));
    child.on('close', () => finish(out));
    child.stdin.on('error', () => {});
    child.stdin.end(payload);
  });
}

/** What the status-line command prints for one call (no trailing newline). */
export async function commandText({ pool, configPath, payload = '', env = process.env, status = null }) {
  if (env[WRAPPED]) return '';
  const statusRead = status ?? (env.TEAMCLAUDE_HUD || herdrEmbeddedHudActive(env) || !throughPool(pool, env, configPath)
    ? Promise.resolve(null) : loadPoolStatus(pool, configPath));
  let session = {};
  try {
    const parsed = JSON.parse(String(payload) || '{}');
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) session = parsed;
  } catch { /* no session JSON */ }
  const previous = readState(configPath)?.previous;
  const earlier = typeof previous === 'string' && previous.trim() && !isOurCommand(pool, previous)
    ? runPrevious(pool, previous, payload, env) : Promise.resolve('');
  const [data, before] = await Promise.all([statusRead, earlier]);
  const lines = before.replace(/\r/g, '').replace(/\n+$/, '');
  const shown = lines ? lines.split('\n') : [];
  if (data) {
    const width = positive(pool === 'agy' ? session.terminal_width : pool === 'cursor' ? session.render_width_chars
      : Number.parseInt(env.COLUMNS ?? '', 10)) ?? 80;
    shown.push(...fitPool(data, { pool, maxLines: MAX_LINES[pool] - shown.length, width, color: !env.NO_COLOR }));
  }
  return shown.join('\n');
}

// ── Codex: the status line provider (MCP over stdio) ──

const URI = 'ui://teamproxy/footer';
const SNAPSHOT_KEY = 'com.openai/codex-statusline-state';
const TOOL = {
  name: 'statusline', title: 'TeamProxy',
  description: 'TeamCodex account table for the Codex status line.',
  inputSchema: { type: 'object', properties: {} },
  _meta: { 'openai/ui': { entrypoints: [{ type: 'statusline', resourceUri: URI }] } },
};
const obj = v => (v && typeof v === 'object' && !Array.isArray(v) ? v : {});
const text = v => (typeof v === 'string' && v.trim() ? asciiName(v.trim()) : '');

/** The context left, in percent, from the snapshot's usage.context (null when it says nothing usable). */
function contextLeft(context) {
  const number = (...keys) => keys.map(k => context[k]).find(v => typeof v === 'number' && Number.isFinite(v));
  const left = number('percent_remaining', 'remaining_percent', 'percent_left', 'remaining_percentage');
  if (left != null) return Math.round(left);
  const used = number('percent_used', 'used_percent', 'used_percentage');
  if (used != null) return Math.round(100 - used);
  const tokens = number('used_tokens', 'tokens_used', 'used', 'total_tokens');
  const window = number('context_window', 'window', 'max_tokens', 'total');
  return tokens != null && window ? Math.round(100 - (tokens / window) * 100) : null;
}

/** Codex's own first status-line items, which our provider replaces: model + effort, Fast, context left. */
export function codexModelLine(snapshot) {
  const thread = obj(obj(snapshot).thread);
  const model = obj(thread.model);
  const name = [text(model.display_name) || text(model.id),
    text(model.reasoning_effort) || text(model.effort) || text(thread.reasoning_effort)].filter(Boolean).join(' ');
  const parts = [name];
  if (/^(fast|priority)$/i.test(String(model.service_tier ?? thread.service_tier ?? ''))) parts.push('Fast');
  const left = contextLeft(obj(obj(thread.usage).context));
  if (left != null) parts.push(`ctx ${Math.max(0, Math.min(100, left))}% left`);
  return parts.filter(Boolean).join(' | ');
}

/** One JSON-RPC exchange: the reply to one line, or null (a notification or a line that is not a request). */
export function createMcp({ width = 100, status = () => null } = {}) {
  const readResult = params => {
    let shown;
    try {
      const lead = codexModelLine(obj(obj(params)._meta)[SNAPSHOT_KEY]);
      const data = status();
      shown = data ? fitPool(data, { pool: 'codex', maxLines: MAX_LINES.codex, width, lead: lead || null }).join('\n') : lead;
    } catch { shown = ''; }
    return { contents: [{ uri: URI, mimeType: 'application/json', text: JSON.stringify(shown || POOLS.codex.title) }] };
  };
  const results = {
    initialize: () => ({ protocolVersion: '2025-06-18', capabilities: { tools: {}, resources: { subscribe: true, listChanged: true } },
      serverInfo: { name: 'teamproxy-statusline', version: '1' } }),
    ping: () => ({}),
    'tools/list': () => ({ tools: [TOOL] }),
    'tools/call': () => ({ content: [{ type: 'text', text: URI }] }),
    'resources/list': () => ({ resources: [{ name: 'footer', uri: URI, mimeType: 'application/json' }] }),
    'resources/templates/list': () => ({ resourceTemplates: [] }),
    'resources/subscribe': () => ({}),
    'resources/unsubscribe': () => ({}),
    'resources/read': readResult,
  };
  return line => {
    let message;
    try { message = JSON.parse(line); } catch { return null; }
    if (!message || typeof message !== 'object' || Array.isArray(message)) return null;
    const { id, method } = message;
    if (typeof id !== 'string' && typeof id !== 'number') return null;
    const answer = Object.hasOwn(results, method) ? results[method] : null;
    if (!answer) return { jsonrpc: '2.0', id, error: { code: -32601, message: 'Method not found' } };
    let result;
    try { result = answer(message.params); } catch { result = method === 'resources/read' ? readResult({}) : {}; }
    return { jsonrpc: '2.0', id, result };
  };
}

function serveMcp({ configPath, width }) {
  let data = null; let reading = false;
  const refresh = async () => {
    if (reading) return;
    reading = true;
    try { data = await loadPoolStatus('codex', configPath); } catch { data = null; } finally { reading = false; }
  };
  refresh();
  const timer = setInterval(refresh, MCP_REFRESH_MS);
  const reply = createMcp({ width, status: () => data });
  // An error here would end the server and, with it, Codex's status line for the session.
  process.on('uncaughtException', () => {});
  process.stdout.on('error', () => process.exit(0));
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  input.on('line', line => {
    const answer = reply(line);
    if (answer) process.stdout.write(`${JSON.stringify(answer)}\n`);
  });
  input.on('close', () => { clearInterval(timer); process.exit(0); });
}

// ── entry ──

function parseArgs(argv) {
  const out = { mcp: false, pool: null, config: null, width: null };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--mcp') out.mcp = true;
    else if (a === '--pool') out.pool = argv[++i];
    else if (a === '--config') out.config = argv[++i];
    else if (a === '--width') out.width = positive(Number.parseInt(argv[++i] ?? '', 10));
  }
  return out;
}

function readStdin(limitMs) {
  return new Promise(resolve => {
    const chunks = [];
    const done = () => { clearTimeout(timer); process.stdin.pause(); resolve(Buffer.concat(chunks)); };
    const timer = setTimeout(done, limitMs);
    process.stdin.on('data', chunk => chunks.push(chunk));
    process.stdin.on('end', done);
    process.stdin.on('error', done);
  });
}

export async function main(argv) {
  const { mcp, pool, config, width } = parseArgs(argv);
  if (!Object.hasOwn(MAX_LINES, pool)) process.exit(0);
  const configPath = config || process.env.TEAMPROXY_STATUSLINE_CONFIG || join(homedir(), '.config', `${POOLS[pool].command}.json`);
  if (mcp) { serveMcp({ configPath, width: width ?? 100 }); return; }
  // A status line must never fail or hang the CLI that runs it.
  setTimeout(() => process.exit(0), DEADLINE_MS).unref();
  let out = '';
  try {
    const env = process.env;
    const status = env.TEAMCLAUDE_HUD || env[WRAPPED] || !throughPool(pool, env, configPath) ? Promise.resolve(null)
      : loadPoolStatus(pool, configPath);
    const payload = await readStdin(STDIN_WAIT_MS);
    out = await commandText({ pool, configPath, payload, status });
  } catch { /* nothing to show */ }
  // Exit once the text is out (a pipe write can be asynchronous).
  if (out) process.stdout.write(`${out}\n`, () => process.exit(0));
  else process.exit(0);
}

const invoked = (() => { try { return realpathSync(process.argv[1] ?? '') === realpathSync(SCRIPT_PATH); } catch { return false; } })();
if (invoked) await main(process.argv.slice(2));
