// Remote pool client mode (src/remote-client.js, `teamclaude remote use`). A fake remote surface on loopback,
// temp HOME/config, no real network. Runs on macOS/Linux and natively on Windows CI; the Windows lifecycle
// branch also runs anywhere via TEAMPROXY_APP_PLATFORM=win32 (honored under node --test only).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { execFile, spawn } from 'node:child_process';
import { chmod, lstat, mkdir, mkdtemp, readFile, rm, stat, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import {
  approveClaudeApiKey, clientChildEnv, clientOf, formatRemoteStatus, normalizeClientUrl, resolveAccount,
} from '../src/remote-client.js';
import { unverifiedServerHint, wrapperArgs } from '../src/win32.js';
import { claudeStatusText, fromRemote, normalize } from '../src/hud/render.js';
import { AccountManager } from '../src/account-manager.js';
import { buildTeamproxyStatus } from '../src/remote.js';
import { CLOSED_PORT, serveOnFreePort } from './helpers/ports.js';
import { stopChild } from './helpers/stop-child.js';

const index = fileURLToPath(new URL('../src/index.js', import.meta.url));
const entry = fileURLToPath(new URL('../src/teamclaude.js', import.meta.url));
const winEntry = fileURLToPath(new URL('../src/teamclaude-win32.js', import.meta.url));
const winCmd = fileURLToPath(new URL('../scripts/win32/teamclaude.cmd', import.meta.url));
const TOKEN = 'rt-0123456789abcdefghijklmnopqrstuvwxyzABCD';
const WIN = process.platform === 'win32';

const STATUS = {
  pool: 'claude',
  version: 'abc12345',
  accounts: [
    { n: 1, name: 'claude-main', enabled: true, active: true, priority: null, state: 'busy',
      session: { pct: 20, resetsAt: null }, weekly: { pct: 45, resetsAt: null }, fable: { pct: 7, resetsAt: null }, stale: false },
    { n: 2, name: 'claude-spare', enabled: false, active: false, priority: 1, state: 'off',
      session: null, weekly: null, fable: null, stale: true },
    { n: 3, name: 'work', enabled: true, active: false, priority: null, state: 'ready',
      session: null, weekly: { pct: 1, resetsAt: null }, fable: null, stale: false },
  ],
  requests: { active: 2 },
  updatedAt: new Date().toISOString(),
};

// The remote surface: token check, status, reload, account actions; every request is recorded.
async function fakeRemote({ status = STATUS, reject = null, renamed = null } = {}) {
  const seen = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', c => { body += c; });
    req.on('end', () => {
      seen.push({ method: req.method, url: req.url, key: req.headers['x-api-key'], body });
      const send = (code, payload) => {
        res.writeHead(code, { 'content-type': 'application/json' });
        res.end(JSON.stringify(payload));
      };
      if (reject) return send(reject.status, { type: 'error', error: { type: 'x', message: reject.message } });
      if (req.headers['x-api-key'] !== TOKEN) return send(401, { type: 'error', error: { message: 'Invalid remote token' } });
      if (req.method === 'GET' && req.url === '/teamproxy/status') return send(200, status);
      if (req.method === 'POST' && req.url === '/teamproxy/reload') return send(200, { targets: 3, measured: 2, total: 3 });
      if (req.method === 'POST' && req.url === '/teamproxy/use/auto') return send(200, { ok: true, released: 'work', current: 'claude-main' });
      const m = /^\/teamproxy\/accounts\/(\d+)\/(enable|disable|priority|use)$/.exec(req.url);
      if (req.method === 'POST' && m) {
        const a = status.accounts[Number(m[1]) - 1];
        const parsed = body ? JSON.parse(body) : {};
        // The server contract (tp-fix-server-forward): a `name` that is not account <n>'s any more → 409.
        const now = renamed?.[a.n] ?? a.name;
        if (parsed.name !== undefined && parsed.name !== now) return send(409, { error: 'account_changed', n: a.n, name: now });
        // Manual switchover (tp-manual-switch): an account that cannot serve → 409 account_unusable.
        if (m[2] === 'use') {
          return a.enabled ? send(200, { ok: true, n: a.n, name: a.name, manual: true })
            : send(409, { error: 'account_unusable', n: a.n, name: a.name, reason: 'disabled' });
        }
        return send(200, { ok: true, n: a.n, name: a.name, enabled: m[2] === 'disable' ? false : m[2] === 'enable' ? true : a.enabled,
          priority: m[2] === 'priority' ? (parsed.priority === 'auto' ? null : parsed.priority === 'top' ? -1 : parsed.priority) : a.priority,
          tiedWith: parsed.priority === 2 ? ['claude-main'] : [] });
      }
      send(404, { type: 'error', error: { message: 'Unknown teamproxy resource.' } });
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return { url: `http://127.0.0.1:${server.address().port}`, seen, close: () => new Promise(r => server.close(r)) };
}

async function sandbox(config = null) {
  const home = await mkdtemp(join(tmpdir(), 'tp-remote-client-'));
  const configPath = join(home, 'teamclaude.json');
  if (config) await writeFile(configPath, JSON.stringify(config));
  // A clean environment: nothing inherited from a supervised session or the real config.
  const env = {
    PATH: process.env.PATH, HOME: home, USERPROFILE: home, TEAMCLAUDE_CONFIG: configPath,
    CLAUDE_CONFIG_DIR: join(home, 'claude'),
    ...(WIN ? { SystemRoot: process.env.SystemRoot, TEMP: process.env.TEMP, TMP: process.env.TMP } : {}),
  };
  return { home, configPath, env, cleanup: () => rm(home, { recursive: true, force: true }) };
}

function cli(argv, env, { input = null, script = entry } = {}) {
  return new Promise(resolve => {
    const child = execFile(process.execPath, [script, ...argv], { env, encoding: 'utf8', timeout: 20_000 },
      (err, stdout, stderr) => resolve({ code: err ? (err.code ?? 1) : 0, stdout, stderr }));
    child.stdin.end(input ?? '');
  });
}

const noToken = (r, label) => {
  assert.ok(!r.stdout.includes(TOKEN) && !r.stderr.includes(TOKEN), `${label}: token printed`);
  assert.ok(!r.stdout.includes(TOKEN.slice(-20)) && !r.stderr.includes(TOKEN.slice(-20)), `${label}: token tail printed`);
};

// ── pure helpers ────────────────────────────────────────────

test('normalizeClientUrl: https origin, loopback http only, no path or credentials', () => {
  assert.equal(normalizeClientUrl('https://pool.example.ts.net:8456/'), 'https://pool.example.ts.net:8456');
  assert.equal(normalizeClientUrl('http://127.0.0.1:9999'), 'http://127.0.0.1:9999');
  assert.equal(normalizeClientUrl('http://localhost:9999'), 'http://localhost:9999');
  for (const bad of ['http://pool.example.ts.net:8456', 'ftp://x', 'nonsense', 'https://u:p@h.ts.net', 'https://h.ts.net/v1', 'https://h.ts.net?k=1']) {
    assert.throws(() => normalizeClientUrl(bad), Error, bad);
  }
});

test('wrapperArgs: the sh wrapper rule (no args / -… → Claude, -- → subcommand, word → proxy)', () => {
  assert.deepEqual(wrapperArgs([]), ['run', '--']);
  assert.deepEqual(wrapperArgs(['-p', 'hi']), ['run', '--', '-p', 'hi']);
  assert.deepEqual(wrapperArgs(['--model', 'x']), ['run', '--', '--model', 'x']);
  assert.deepEqual(wrapperArgs(['--', 'mcp', 'list']), ['run', '--', 'mcp', 'list']);
  assert.deepEqual(wrapperArgs(['status']), ['status']);
  assert.deepEqual(wrapperArgs(['--help']), ['--help']);
  assert.deepEqual(wrapperArgs(['-h']), ['-h']);
});

test('win32 unverifiedServerHint: only for an unverified/pid-less server, names the pid or the port', () => {
  assert.equal(unverifiedServerHint({ reason: 'not-running' }, 'stop', 'teamclaude'), null);
  assert.equal(unverifiedServerHint({ reason: 'eperm', pid: 5 }, 'stop', 'teamclaude'), null);
  assert.match(unverifiedServerHint({ reason: 'unverified-lifecycle', pid: 42 }, 'stop', 'teamclaude').join('\n'), /taskkill \/PID 42 \/T \/F/);
  const noPid = unverifiedServerHint({ reason: 'no-pid', port: 3456 }, 'restart', 'teamclaude').join('\n');
  assert.match(noPid, /다시 띄우지 않았습니다/);
  assert.match(noPid, /findstr :3456/);
});

test('scripts/win32/teamclaude.cmd: runs the Windows entry from its own checkout with the Claude config', async () => {
  const text = await readFile(winCmd, 'utf8');
  assert.match(text, /node "%~dp0\.\.\\\.\.\\src\\teamclaude-win32\.js" %\*/);
  assert.match(text, /set "TEAMCLAUDE_CONFIG=%USERPROFILE%\\\.config\\teamclaude\.json"/);
  assert.match(text, /^setlocal/m);
  // node and exit on one line (cmd re-reads the file after node returns; git pull may have rewritten it).
  // A bare `exit /b` (and `exit /b %ERRORLEVEL%`, expanded when the line is read) ends with 0 under `cmd /c`;
  // `call` re-expands %%ERRORLEVEL%% after node returns (measured on Windows 2026-11-29) — and the real cmd.exe below.
  assert.match(text, /teamclaude-win32\.js" %\* & call exit \/b %%ERRORLEVEL%%\r\n$/);
});

test('teamclaude.cmd on Windows: status reaches the remote pool through the real .cmd', { skip: !WIN && 'cmd.exe only' }, async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await mkdir(join(box.home, '.config'), { recursive: true });
    await writeFile(join(box.home, '.config', 'teamclaude.json'), JSON.stringify({ accounts: [], client: { url: remote.url, token: TOKEN } }));
    const cmd = verb => new Promise(resolve => execFile(process.env.ComSpec || 'cmd.exe', ['/d', '/s', '/c', `"${winCmd}" ${verb}`],
      { env: { ...box.env, TEAMCLAUDE_CONFIG: '' }, encoding: 'utf8', timeout: 20_000, windowsVerbatimArguments: true },
      (err, stdout, stderr) => resolve({ code: err ? (err.code ?? 1) : 0, stdout, stderr })));
    const r = await cmd('status');
    assert.equal(r.code, 0, r.stderr);
    assert.match(r.stdout, /claude-main/);
    noToken(r, 'teamclaude.cmd status');
    // A refused command (not in client mode) exits 1 through the .cmd: `call exit /b %%ERRORLEVEL%%` kept node's code.
    assert.equal((await cmd('logout')).code, 1);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('clientOf / clientChildEnv: API-key mode, local OAuth dropped', () => {
  assert.equal(clientOf(null), null);
  assert.equal(clientOf({ client: { url: 'https://x' } }), null);
  const client = clientOf({ client: { url: 'https://x.ts.net:8456', token: TOKEN } });
  const env = clientChildEnv({ ANTHROPIC_AUTH_TOKEN: 'o', CLAUDE_CODE_OAUTH_TOKEN: 'o', ANTHROPIC_BASE_URL: 'http://localhost:3456', KEEP: '1' }, client);
  assert.equal(env.ANTHROPIC_BASE_URL, 'https://x.ts.net:8456');
  assert.equal(env.ANTHROPIC_API_KEY, TOKEN);
  assert.equal(env.ANTHROPIC_AUTH_TOKEN, undefined);
  assert.equal(env.CLAUDE_CODE_OAUTH_TOKEN, undefined);
  assert.equal(env.TEAMCLAUDE_SESSION_SUPERVISED, '1');
  assert.equal(env.KEEP, '1');
});

test('resolveAccount: number, exact name, unique prefix; ambiguous and missing refused', () => {
  assert.equal(resolveAccount(STATUS.accounts, '3').name, 'work');
  assert.equal(resolveAccount(STATUS.accounts, 'work').n, 3);
  assert.equal(resolveAccount(STATUS.accounts, 'claude-s').n, 2);
  assert.throws(() => resolveAccount(STATUS.accounts, 'claude'), /여럿/);
  assert.throws(() => resolveAccount(STATUS.accounts, 'nope'), /없습니다/);
  assert.throws(() => resolveAccount(STATUS.accounts, '9'), /9번/);
});

test('formatRemoteStatus: one row per account, active mark, priority, stale', () => {
  const text = formatRemoteStatus(STATUS, 'https://x.ts.net:8456');
  const lines = text.split('\n');
  assert.match(lines[0], /원격 풀 claude · https:\/\/x\.ts\.net:8456 · 판 abc12345 · 처리 중 요청 2/);
  assert.match(lines[2], /^\*\s+1\s+claude-main\s+사용 중\s+45%\s+7%\s+20%\s+자동$/);
  // Off accounts go last (usable first, then unavailable, then off).
  assert.match(lines[3], /^\s+3\s+work\s+대기\s/);
  assert.match(lines[4], /^\s+2\s+claude-spare\s+꺼짐\s+-\s+-\s+-\s+1\s+오래된 값$/);
  assert.equal(lines.length, 6);
});

test('formatRemoteStatus: bracketed labels as names, usable accounts above limited ones whatever their order', () => {
  const accounts = [
    { n: 1, name: 'lt-1 [cine]', enabled: true, active: true, order: 3, state: 'ready', usable: true },
    { n: 2, name: 'lt-2 [kimron]', enabled: true, active: false, order: 2, state: 'limit', usable: false },
    { n: 3, name: 'lt-3 [car]', enabled: true, active: false, order: 1, state: 'limit', usable: false },
    { n: 4, name: 'plain', enabled: true, active: false, order: 4, state: 'wait', usable: false },
    { n: 5, name: 'lt-5 [off]', enabled: false, active: false, order: 5, state: 'off', usable: false },
    { n: 6, name: 'spare', enabled: true, active: false, order: 6, state: 'ready', usable: true },
  ];
  const lines = formatRemoteStatus({ pool: 'claude', accounts, requests: { active: 0 },
    manualAccount: { name: 'lt-1 [cine]', n: 1 } }, 'https://x.ts.net:8456').split('\n');
  const rows = lines.slice(2, 8).map(l => l.trim().split(/\s{2,}/).slice(0, 3));
  assert.deepEqual(rows, [
    ['*', '1', '[cine]'], ['6', 'spare', '대기'], ['3', '[car]', '한도'],
    ['2', '[kimron]', '한도'], ['4', 'plain', '한도 대기'], ['5', '[off]', '꺼짐'],
  ]);
  // The manual mark still compares the full name.
  assert.match(lines[2], /\(수동\)/);
});

test('approveClaudeApiKey: adds the 20-char tail once, keeps other fields, leaves a broken file alone', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'tp-approve-'));
  try {
    const path = join(dir, '.claude.json');
    await writeFile(path, JSON.stringify({ numStartups: 4, customApiKeyResponses: { approved: ['old'], rejected: [TOKEN.slice(-20)] } }));
    assert.deepEqual(await approveClaudeApiKey(TOKEN, path), { changed: true });
    const after = JSON.parse(await readFile(path, 'utf8'));
    assert.equal(after.numStartups, 4);
    assert.deepEqual(after.customApiKeyResponses, { approved: ['old', TOKEN.slice(-20)], rejected: [] });
    assert.deepEqual(await approveClaudeApiKey(TOKEN, path), { changed: false });
    const fresh = join(dir, 'missing', '..', 'fresh.json');
    assert.deepEqual(await approveClaudeApiKey(TOKEN, fresh), { changed: true });
    assert.deepEqual(JSON.parse(await readFile(fresh, 'utf8')).customApiKeyResponses.approved, [TOKEN.slice(-20)]);
    await writeFile(path, '{broken');
    assert.ok((await approveClaudeApiKey(TOKEN, path)).error);
    assert.equal(await readFile(path, 'utf8'), '{broken');
    // A symlinked ~/.claude.json (dotfiles repo) stays a link; the approval lands in the file it points at.
    // (Windows needs a privilege to make a symlink.)
    if (!WIN) {
      const real = join(dir, 'real.json');
      const link = join(dir, 'link.json');
      await writeFile(real, JSON.stringify({ keep: 1 }), { mode: 0o600 });
      await symlink(real, link);
      assert.deepEqual(await approveClaudeApiKey(TOKEN, link), { changed: true });
      assert.equal((await lstat(link)).isSymbolicLink(), true);
      assert.deepEqual(JSON.parse(await readFile(real, 'utf8')),
        { keep: 1, customApiKeyResponses: { approved: [TOKEN.slice(-20)], rejected: [] } });
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

// ── remote use ─────────────────────────────────────────────

test('remote use: token from stdin or --token-file is checked, saved 0600, never printed; --off removes it', async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    const bad = await cli(['remote', 'use', remote.url], box.env, { input: 'wrong-token\n' });
    assert.equal(bad.code, 1);
    assert.match(bad.stderr, /원격 토큰이 맞지 않습니다\(401\)/);
    assert.match(bad.stderr, /저장하지 않았습니다/);
    await assert.rejects(readFile(box.configPath, 'utf8'));

    const ok = await cli(['remote', 'use', remote.url + '/'], box.env, { input: `${TOKEN}\n` });
    assert.equal(ok.code, 0, ok.stderr);
    noToken(ok, 'use');
    assert.match(ok.stdout, /계정 3개/);
    const saved = JSON.parse(await readFile(box.configPath, 'utf8'));
    assert.deepEqual(saved.client, { url: remote.url, token: TOKEN });
    if (!WIN) assert.equal((await stat(box.configPath)).mode & 0o777, 0o600);
    assert.ok(remote.seen.every(r => r.url === '/teamproxy/status'));

    const shown = await cli(['remote', 'use'], box.env);
    assert.match(shown.stdout, /클라이언트 모드: http:\/\/127\.0\.0\.1:\d+ \(토큰 있음/);
    noToken(shown, 'use (show)');
    const status = await cli(['remote', 'status'], box.env);
    assert.equal(status.code, 0);
    noToken(status, 'remote status');
    const token = await cli(['remote', 'token'], box.env);
    assert.equal(token.code, 1);
    noToken(token, 'remote token');

    const file = join(box.home, 'token.txt');
    await writeFile(file, `  ${TOKEN}\r\n`);
    const fromFile = await cli(['remote', 'use', remote.url, '--token-file', file], box.env);
    assert.equal(fromFile.code, 0, fromFile.stderr);
    noToken(fromFile, 'use --token-file');
    // --token-file=PATH: the file, not standard input (which holds a wrong token here).
    const joined = await cli(['remote', 'use', remote.url, `--token-file=${file}`], box.env, { input: 'wrong-token\n' });
    assert.equal(joined.code, 0, joined.stderr);
    noToken(joined, 'use --token-file=');
    const missing = await cli(['remote', 'use', remote.url, '--token-file='], box.env);
    assert.equal(missing.code, 1);
    assert.match(missing.stderr, /파일 경로/);

    const off = await cli(['remote', 'use', '--off'], box.env);
    assert.equal(off.code, 0);
    assert.equal(JSON.parse(await readFile(box.configPath, 'utf8')).client, undefined);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('remote use refuses a config with local accounts, a non-Claude pool, and an unreachable address', async () => {
  const codexPool = await fakeRemote({ status: { ...STATUS, pool: 'codex' } });
  const withAccounts = await sandbox({ proxy: { port: 3456 }, accounts: [{ name: 'a', type: 'apikey', apiKey: 'k' }] });
  const empty = await sandbox();
  try {
    const local = await cli(['remote', 'use', codexPool.url], withAccounts.env, { input: TOKEN });
    assert.equal(local.code, 1);
    assert.match(local.stderr, /로컬 계정 1개/);
    const codex = await cli(['remote', 'use', codexPool.url], empty.env, { input: TOKEN });
    assert.equal(codex.code, 1);
    assert.match(codex.stderr, /codex 풀입니다/);
    const down = await cli(['remote', 'use', `http://127.0.0.1:${CLOSED_PORT}`], empty.env, { input: TOKEN });
    assert.equal(down.code, 1);
    assert.match(down.stderr, /원격 풀에 못 닿습니다\(http:\/\/127\.0\.0\.1:\d+\): ECONNREFUSED/);
    const empty2 = await cli(['remote', 'use', codexPool.url], empty.env, { input: '\n' });
    assert.equal(empty2.code, 1);
    assert.match(empty2.stderr, /토큰이 비었거나/);
    const plain = await cli(['remote', 'use', 'http://pool.example.ts.net:8456'], empty.env, { input: TOKEN });
    assert.equal(plain.code, 1);
    assert.match(plain.stderr, /https:\/\//);
    // A UTF-16 token file (Windows Set-Content -Encoding Unicode) leaves NULs: refused before fetch could quote it.
    const utf16 = join(empty.home, 'token-utf16.txt');
    await writeFile(utf16, Buffer.from(TOKEN, 'utf16le'));
    const nul = await cli(['remote', 'use', codexPool.url, '--token-file', utf16], empty.env);
    assert.equal(nul.code, 1);
    assert.match(nul.stderr, /제어 문자/);
    const spaced = TOKEN.split('').join('\u0000');
    assert.ok(!nul.stderr.includes(spaced) && !nul.stdout.includes(spaced));
    // A token typed on the command line is refused (and the user is told it is in the shell history).
    const typed = await cli(['remote', 'use', codexPool.url, TOKEN], empty.env, { input: TOKEN });
    assert.equal(typed.code, 1);
    assert.match(typed.stderr, /명령줄에 넣지 않습니다/);
    // The token pasted where the address goes: refused without echoing it.
    const asAddress = await cli(['remote', 'use', TOKEN], empty.env, { input: '' });
    assert.equal(asAddress.code, 1);
    assert.match(asAddress.stderr, /주소가 아닙니다.*remote token --rotate/);
    for (const r of [local, codex, down, nul, asAddress]) noToken(r, 'refusal');
    assert.equal(codexPool.seen.length, 1, 'only the codex-pool check reached the remote');
  } finally {
    await codexPool.close();
    await withAccounts.cleanup();
    await empty.cleanup();
  }
});

// ── commands in client mode ─────────────────────────────────

test('client mode: status, accounts --json, reload, restart, enable/disable/priority go to the remote pool', async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    const status = await cli(['status'], box.env);
    assert.equal(status.code, 0, status.stderr);
    assert.match(status.stdout, /claude-main/);
    assert.match(status.stdout, /오래된 값/);
    const json = await cli(['accounts', '--json'], box.env);
    assert.equal(JSON.parse(json.stdout).accounts.length, 3);

    const reload = await cli(['reload'], box.env);
    assert.match(reload.stdout, /2\/3 계정\(전체 3\) — 원격 풀 전체에 적용/);
    const restart = await cli(['restart'], box.env);
    assert.equal(restart.code, 0);
    assert.match(restart.stdout, /이 기계에는 서버가 없습니다/);
    assert.match(restart.stdout, /사용량 다시 잼/);

    const enable = await cli(['enable', 'claude-s'], box.env);
    assert.match(enable.stdout, /원격 풀 전체에 적용: 2\. claude-spare 켬/);
    const disable = await cli(['disable', '1'], box.env);
    assert.match(disable.stdout, /1\. claude-main 끔/);
    const prio = await cli(['priority', 'work', '2'], box.env);
    assert.match(prio.stdout, /3\. work 우선 2/);
    assert.match(prio.stdout, /claude-main과 같은 순번 — 그 안에서는 주간 리셋 빠른 순/);
    const top = await cli(['priority', 'work', 'top'], box.env);
    assert.match(top.stdout, /3\. work 우선 -1/);
    assert.doesNotMatch(top.stdout, /같은 순번/);
    const auto = await cli(['priority', 'work', 'auto'], box.env);
    assert.match(auto.stdout, /3\. work 자동 순서/);
    const usage = await cli(['priority', 'work'], box.env);
    assert.equal(usage.code, 1);
    const ambiguous = await cli(['disable', 'claude'], box.env);
    assert.equal(ambiguous.code, 1);
    assert.match(ambiguous.stderr, /여럿/);

    const posts = remote.seen.filter(r => r.method === 'POST').map(r => `${r.url} ${r.body}`);
    assert.deepEqual(posts, [
      '/teamproxy/reload {}', '/teamproxy/reload {}',
      '/teamproxy/accounts/2/enable {"name":"claude-spare"}', '/teamproxy/accounts/1/disable {"name":"claude-main"}',
      '/teamproxy/accounts/3/priority {"name":"work","priority":2}', '/teamproxy/accounts/3/priority {"name":"work","priority":"top"}',
      '/teamproxy/accounts/3/priority {"name":"work","priority":"auto"}',
    ]);
    assert.ok(remote.seen.every(r => r.key === TOKEN));
    for (const r of [status, json, reload, restart, enable, disable, prio, auto, usage, ambiguous]) noToken(r, 'client command');
    assert.equal(json.stdout.includes(TOKEN), false);
    // Nothing local was started or recorded.
    await assert.rejects(stat(join(box.home, 'teamclaude.server.json')));
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('client mode --json: one JSON object on stdout, ok/running, failures {ok:false,error,message}', async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    const one = r => {
      const lines = r.stdout.trim().split('\n');
      assert.equal(lines.length, 1, r.stdout);
      noToken(r, 'json');
      return JSON.parse(lines[0]);
    };
    const status = one(await cli(['status', '--json'], box.env));
    assert.equal(status.ok, true);
    assert.equal(status.running, true);
    assert.equal(status.remote, remote.url);
    assert.deepEqual(status.accounts.map(a => a.name), ['claude-main', 'claude-spare', 'work']);
    const accounts = one(await cli(['accounts', '--json'], box.env));
    assert.equal(accounts.ok, true);
    assert.equal(accounts.accounts.length, 3);
    assert.deepEqual(one(await cli(['reload', '--json'], box.env)), { ok: true, measured: 2, targets: 3, total: 3 });
    const restart = await cli(['restart', '--json'], box.env);
    assert.equal(one(restart).ok, true);
    assert.match(restart.stderr, /이 기계에는 서버가 없습니다/);
    assert.deepEqual(one(await cli(['disable', '1', '--json'], box.env)),
      { ok: true, account: 'claude-main', enabled: false, applied: 'live' });
    assert.deepEqual(one(await cli(['priority', 'work', 'auto', '--json'], box.env)),
      { ok: true, account: 'work', priority: null, tiedWith: [], applied: 'live' });
    const usage = await cli(['priority', 'work', '--json'], box.env);
    assert.equal(usage.code, 1);
    assert.equal(one(usage).error, 'usage');
    const refused = await cli(['remove', 'work', '--json'], box.env);
    assert.equal(refused.code, 1);
    const r = one(refused);
    assert.equal(r.ok, false);
    assert.equal(r.error, 'remote_client');
    assert.match(r.message, /원격 풀 클라이언트/);
  } finally {
    await remote.close();
  }
  const failing = await fakeRemote({ reject: { status: 502, message: 'bad gateway' } });
  await writeFile(box.configPath, JSON.stringify({ accounts: [], client: { url: failing.url, token: TOKEN } }));
  const r = await cli(['status', '--json'], box.env);
  assert.equal(r.code, 1);
  assert.deepEqual(JSON.parse(r.stdout), { ok: false, error: 'remote_error', message: '원격 오류 HTTP 502: bad gateway' });
  await failing.close();
  await box.cleanup();
});

// tp-client-status-passthrough: status --json hands the remote answer on whole (a field picked one by one was lost
// twice: fiveHourWindow, then modelRoutes); only ok/running/remote are the client's, and they win.
test('client mode status --json: the remote answer passes through, new fields included; ok/running/remote stay ours', async () => {
  const routes = [{ model: 'claude-mythos-5-2', reason: 'unsupported', account: 'work', n: 3 }];
  const status = {
    ...STATUS,
    accounts: STATUS.accounts.map(a => ({ ...a, fiveHourWindow: a.n === 1 ? true : null })),
    modelRoutes: routes,
    futureField: { kept: 1 },
    ok: false, running: false, remote: 'x',
  };
  const remote = await fakeRemote({ status });
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    const r = await cli(['status', '--json'], box.env);
    assert.equal(r.code, 0, r.stderr);
    noToken(r, 'status --json');
    const out = JSON.parse(r.stdout);
    assert.equal(out.ok, true);
    assert.equal(out.running, true);
    assert.equal(out.remote, remote.url);
    assert.deepEqual(out.modelRoutes, routes);
    assert.deepEqual(out.futureField, { kept: 1 });
    assert.deepEqual(out.accounts.map(a => a.fiveHourWindow), [true, null, null]);
    assert.equal(out.version, 'abc12345');
    // accounts --json keeps its contract shape.
    assert.deepEqual(Object.keys(JSON.parse((await cli(['accounts', '--json'], box.env)).stdout)),
      ['ok', 'running', 'remote', 'pool', 'accounts']);
    // The Claude status line on this machine draws that output (loadClaudeStatus → fromRemote) with both tails.
    const lines = claudeStatusText({}, normalize(fromRemote(out)), { env: { NO_COLOR: '1' } }).split('\n')
      .map(l => l.trimEnd());
    assert.match(lines.find(l => l.includes(' claude-main')), / no mythos-5\.2$/);
    assert.match(lines.find(l => l.includes(' work')), / mythos-5\.2 here$/);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

// What status --json now hands on whole: the pool's /teamproxy/status, built from the identity status. No credential
// or stable ID reaches it, whatever the accounts hold.
test('the /teamproxy/status answer a client passes through carries no token, key or account UUID', () => {
  const secrets = ['sk-ant-oat01-ACCESS-secret', 'sk-ant-ort01-REFRESH-secret', 'sk-ant-api03-APIKEY-secret', 'uuid-0000-secret'];
  const am = new AccountManager([
    { name: 'lt-1', type: 'oauth', accessToken: secrets[0], refreshToken: secrets[1], expiresAt: Date.now() + 3_600_000,
      accountUuid: secrets[3], priority: 1 },
    { name: 'lt-2', type: 'apikey', apiKey: secrets[2] },
  ], 0.98, 0, 5);
  am.markModelUnsupported(0, 'claude-mythos-5-2', 3_600_000);
  const status = buildTeamproxyStatus(am.getStatus({ includeIdentity: true }), { pool: 'claude' });
  assert.equal(status.modelRoutes.length, 1);
  const text = JSON.stringify(status);
  for (const secret of secrets) assert.equal(text.includes(secret), false, secret);
  assert.doesNotMatch(text, /token|apiKey|credential|accountUuid/i);
});

test('client mode: an account action names the account; a 409 account_changed re-reads the list and says so', async () => {
  // Between our status read and the POST, account 2 became another account.
  const remote = await fakeRemote({ renamed: { 2: 'newcomer' } });
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    const r = await cli(['disable', 'claude-spare'], box.env);
    assert.equal(r.code, 1);
    assert.match(r.stderr, /계정 목록이 바뀌었습니다.*2번은 지금 newcomer.*다시 고르세요/);
    assert.match(r.stdout, /claude-main/, 'the fresh list is shown');
    const gets = remote.seen.filter(s => s.method === 'GET').length;
    assert.equal(gets, 2, 'status read, then re-read after the 409');
    const json = await cli(['enable', '2', '--json'], box.env);
    assert.equal(json.code, 1);
    const out = JSON.parse(json.stdout);
    assert.equal(out.ok, false);
    assert.equal(out.error, 'account_changed');
    assert.match(out.message, /다시 고르세요/);
    noToken(r, 'changed');
    noToken(json, 'changed json');
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('client mode use: the pick goes to the remote pool (name with <n>), auto releases it, an unusable account is refused', async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    const use = await cli(['use', 'work'], box.env);
    assert.equal(use.code, 0, use.stderr);
    assert.match(use.stdout, /원격 풀 전체에 적용: 지금 3\. work 사용 \(순서는 그대로\)/);
    const json = await cli(['use', '3', '--json'], box.env);
    assert.deepEqual(JSON.parse(json.stdout), { ok: true, account: 'work', n: 3, manual: true, applied: 'live' });
    const auto = await cli(['use', 'auto'], box.env);
    assert.match(auto.stdout, /자동 순서로 \(work 수동 풀림, 지금 claude-main\)/);
    const autoJson = await cli(['use', 'auto', '--json'], box.env);
    assert.deepEqual(JSON.parse(autoJson.stdout), { ok: true, released: 'work', account: 'claude-main', manual: false, applied: 'live' });
    const off = await cli(['use', 'claude-spare'], box.env);
    assert.equal(off.code, 1);
    assert.match(off.stderr, /claude-spare: 지금 쓸 수 없습니다 — 꺼진 계정\(먼저 켜세요\)\. 아무것도 바꾸지 않았습니다\./);
    const offJson = await cli(['use', '2', '--json'], box.env);
    assert.equal(JSON.parse(offJson.stdout).error, 'account_unusable');
    const usage = await cli(['use'], box.env);
    assert.equal(usage.code, 1);
    assert.match(usage.stderr, /사용법: teamclaude use <번호\|이름>/);
    assert.deepEqual(remote.seen.filter(r => r.method === 'POST').map(r => `${r.url} ${r.body}`), [
      '/teamproxy/accounts/3/use {"name":"work"}', '/teamproxy/accounts/3/use {"name":"work"}',
      '/teamproxy/use/auto {}', '/teamproxy/use/auto {}',
      '/teamproxy/accounts/2/use {"name":"claude-spare"}', '/teamproxy/accounts/2/use {"name":"claude-spare"}',
    ]);
    for (const r of [use, json, auto, autoJson, off, offJson, usage]) noToken(r, 'use');
    // The table marks the pick (the status carries manualAccount).
    const table = formatRemoteStatus({ ...STATUS, manualAccount: { name: 'work', n: 3 } }, remote.url).split('\n');
    assert.match(table.find(l => / work /.test(l)), /대기\(수동\)/);
    assert.doesNotMatch(table.find(l => /claude-main/.test(l)), /수동/);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('client mode: what only the pool machine can do is refused with guidance; remote errors are one line, exit 1', async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: remote.url, token: TOKEN } }));
    // `update` is not refused: it updates this machine's install (see test/update.test.js).
    for (const cmd of [['login'], ['logout'], ['remove', 'x'], ['server'], ['stop'], ['import'], ['env'], [], ['remote', 'on']]) {
      const r = await cli(cmd, box.env);
      assert.equal(r.code, 1, cmd.join(' '));
      assert.match(r.stdout + r.stderr, /풀 기계/, cmd.join(' '));
      noToken(r, cmd.join(' ') || '(no args)');
    }
    assert.equal(remote.seen.length, 0);
    const help = await cli(['help'], box.env);
    assert.equal(help.code, 0);
    assert.match(help.stdout, /remote use <URL>/);
  } finally {
    await remote.close();
  }
  for (const [reject, pattern] of [
    [{ status: 403, message: 'This Tailscale login is not allowed.' }, /403.*remote\.allowLogins/],
    [{ status: 403, message: 'Remote access is off on this proxy.' }, /403.*remote on/],
    [{ status: 502, message: 'bad gateway' }, /HTTP 502: bad gateway/],
  ]) {
    const failing = await fakeRemote({ reject });
    await writeFile(box.configPath, JSON.stringify({ accounts: [], client: { url: failing.url, token: TOKEN } }));
    const r = await cli(['status'], box.env);
    assert.equal(r.code, 1);
    assert.match(r.stderr, pattern);
    assert.equal(r.stderr.trim().split('\n').length, 1);
    noToken(r, 'remote error');
    await failing.close();
  }
  await box.cleanup();
});

// ── run ─────────────────────────────────────────────────────

// A stand-in for claude: records argv and the routing environment. A shebang script cannot stand in for
// claude.exe on Windows (spawn without a shell), so these two tests run on macOS/Linux; the env they check is
// built by clientChildEnv, tested above on every OS.
async function fakeClaude(dir) {
  const bin = join(dir, 'fake-claude');
  const out = join(dir, 'claude-call.json');
  await writeFile(bin, `#!${process.execPath}\nrequire('fs').writeFileSync(${JSON.stringify(out)}, JSON.stringify({ argv: process.argv.slice(2),
    base: process.env.ANTHROPIC_BASE_URL, key: process.env.ANTHROPIC_API_KEY, auth: process.env.ANTHROPIC_AUTH_TOKEN ?? null,
    oauth: process.env.CLAUDE_CODE_OAUTH_TOKEN ?? null, supervised: process.env.TEAMCLAUDE_SESSION_SUPERVISED }));\nprocess.exit(7);\n`);
  await chmod(bin, 0o755);
  return { bin, read: async () => JSON.parse(await readFile(out, 'utf8')) };
}

test('client mode run: Claude Code gets the remote URL and token, yolo, an approved key, no local proxy', { skip: WIN }, async () => {
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ proxy: { port: 3456 }, accounts: [], client: { url: 'https://pool.example.ts.net:8456', token: TOKEN } }));
    await mkdir(box.env.CLAUDE_CONFIG_DIR, { recursive: true });
    await writeFile(join(box.env.CLAUDE_CONFIG_DIR, '.claude.json'), JSON.stringify({ theme: 'dark' }));
    const claude = await fakeClaude(box.home);
    const env = { ...box.env, TEAMCLAUDE_CLAUDE_BIN: claude.bin, ANTHROPIC_AUTH_TOKEN: 'local-oauth', CLAUDE_CODE_OAUTH_TOKEN: 'local' };

    const r = await cli(['run', '--', '-p', 'hello', '--model', 'claude-opus-5-5'], env);
    assert.equal(r.code, 7, r.stderr);
    noToken(r, 'run');
    assert.doesNotMatch(r.stderr, /starting it automatically|waiting for the configured proxy/);
    const call = await claude.read();
    assert.deepEqual(call.argv, ['--dangerously-skip-permissions', '-p', 'hello', '--model', 'claude-opus-5-5']);
    assert.equal(call.base, 'https://pool.example.ts.net:8456');
    assert.equal(call.key, TOKEN);
    assert.equal(call.auth, null);
    assert.equal(call.oauth, null);
    assert.equal(call.supervised, '1');
    const claudeJson = JSON.parse(await readFile(join(box.env.CLAUDE_CONFIG_DIR, '.claude.json'), 'utf8'));
    assert.equal(claudeJson.theme, 'dark');
    assert.deepEqual(claudeJson.customApiKeyResponses.approved, [TOKEN.slice(-20)]);

    const sub = await cli(['run', '--', 'mcp', 'list'], env);
    assert.equal(sub.code, 7);
    assert.deepEqual((await claude.read()).argv, ['mcp', 'list']);
    const ask = await cli(['run', '--', '--permission-mode', 'plan'], env);
    assert.equal(ask.code, 7);
    assert.deepEqual((await claude.read()).argv, ['--permission-mode', 'plan']);

    const nested = await cli(['run'], { ...env, TEAMCLAUDE_SESSION_SUPERVISED: '1' });
    assert.equal(nested.code, 75);
    // A hand-edited token with a control character: one line, no spawn error quoting the value.
    const broken = `${TOKEN}\u0000x`;
    await writeFile(box.configPath, JSON.stringify({ accounts: [], client: { url: 'https://pool.example.ts.net:8456', token: broken } }));
    for (const cmd of [['run'], ['status']]) {
      const bad = await cli(cmd, env);
      assert.equal(bad.code, 1, cmd[0]);
      assert.match(bad.stderr, /원격 토큰이 올바르지 않습니다/);
      noToken(bad, `broken token ${cmd[0]}`);
    }
    await assert.rejects(stat(join(box.home, 'teamclaude.server.json')));
  } finally {
    await box.cleanup();
  }
});

test('Windows entry (teamclaude-win32.js): no args and Claude flags open Claude, -- a subcommand, words stay proxy commands', { skip: WIN }, async () => {
  const remote = await fakeRemote();
  const box = await sandbox();
  try {
    await writeFile(box.configPath, JSON.stringify({ accounts: [], client: { url: remote.url, token: TOKEN } }));
    const claude = await fakeClaude(box.home);
    const env = { ...box.env, TEAMCLAUDE_CLAUDE_BIN: claude.bin };
    const win = argv => cli(argv, env, { script: winEntry });
    assert.equal((await win([])).code, 7);
    assert.deepEqual((await claude.read()).argv, ['--dangerously-skip-permissions']);
    assert.equal((await win(['-p', 'x'])).code, 7);
    assert.deepEqual((await claude.read()).argv, ['--dangerously-skip-permissions', '-p', 'x']);
    assert.equal((await win(['--', 'doctor'])).code, 7);
    assert.deepEqual((await claude.read()).argv, ['doctor']);
    const status = await win(['status']);
    assert.equal(status.code, 0);
    assert.match(status.stdout, /claude-main/);
    // The common entry keeps its own meaning: no args is still a (here refused) proxy command, not Claude.
    const plain = await cli([], env);
    assert.equal(plain.code, 1);
    assert.match(plain.stderr, /풀 기계/);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

// ── Windows local pool: stop/restart never signal an unverified pid, and say what to do ─────

test('Windows stop/restart: an unverifiable server is left running and the exact steps are printed', async () => {
  const box = await sandbox();
  let server = null;
  try {
    const { port } = await serveOnFreePort(async port => {
      await writeFile(box.configPath, JSON.stringify({
        proxy: { port, host: '127.0.0.1', apiKey: 'tc-test' }, upstream: 'http://127.0.0.1:9', activeWarmup: false,
        accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'sk-ant-test' }],
      }));
      server = spawn(process.execPath, [index, 'server'], { env: box.env, stdio: 'ignore' });
      return { configPath: box.configPath, child: server };
    });
    const up = async () => new Promise(resolve => {
      http.get({ host: '127.0.0.1', port, path: '/teamclaude/status' }, res => { res.resume(); resolve(true); })
        .once('error', () => resolve(false));
    });
    const deadline = Date.now() + 15_000;
    while (!(await up())) {
      assert.ok(Date.now() < deadline && server.exitCode === null, 'server did not start');
      await delay(50);
    }
    const winEnv = { ...box.env, NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT || 'child-v8', TEAMPROXY_APP_PLATFORM: 'win32' };
    for (const command of ['stop', 'restart']) {
      const r = await cli([command], winEnv, { script: index });
      assert.equal(r.code, 1, `${command}: ${r.stdout}${r.stderr}`);
      assert.match(r.stderr, /Windows에서는 서버 프로세스의 신원을 확인할 수 없어/);
      assert.match(r.stderr, /taskkill \/PID \d+ \/T \/F/);
      assert.ok(await up(), `${command} must leave the server running`);
    }
  } finally {
    if (server) await stopChild(server);
    await box.cleanup();
  }
});
