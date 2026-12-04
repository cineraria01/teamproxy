// scripts/install-win.mjs (docs/install/INSTALL-WINDOWS.md): wrappers, server .cmd/.vbs, task XML, configs, takeover
// of a hand install, start, remote pool mode. Runs on any OS: TEAMPROXY_APP_PLATFORM=win32 and a fake schtasks
// (test/helpers/fake-schtasks.mjs) under node --test only; a temp USERPROFILE/LOCALAPPDATA. No real task, no pool.
import { test, beforeEach, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { execFile, spawnSync } from 'node:child_process';
import http from 'node:http';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { cmdPath, findGitBash, serverCmd, statusLineCmd, taskXml, wrapperCmd } from '../scripts/install-win.mjs';
import { STATUSLINE_ASSETS } from '../src/update.js';
import { shellWords } from '../src/hud/render.js';
import { CLOSED_PORT } from './helpers/ports.js';

const ROOT = resolve(fileURLToPath(new URL('..', import.meta.url)));
const INSTALL = join(ROOT, 'scripts', 'install-win.mjs');
const FAKE = join(ROOT, 'test', 'helpers', 'fake-schtasks.mjs');
const CLIS = { claude: 'teamclaude', codex: 'teamcodex', agy: 'teamagy', grok: 'teamgrok', cursor: 'teambuild' };
let t;

beforeEach(() => {
  const dir = mkdtempSync(join(tmpdir(), 'teamproxy-install-win-'));
  const home = join(dir, 'home');
  const local = join(home, 'AppData', 'Local');
  const fake = join(dir, 'schtasks');
  mkdirSync(join(fake, 'tasks'), { recursive: true });
  mkdirSync(home, { recursive: true });
  // CLAUDE_DIR would point the status-line step at a real Claude folder.
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('TEAMCLAUDE_') && !k.startsWith('TEAMPROXY_')
    && k !== 'CLAUDE_DIR'));
  Object.assign(env, {
    USERPROFILE: home, HOME: home, LOCALAPPDATA: local, USERDOMAIN: 'PC', USERNAME: 'me',
    Path: `${join(home, '.local', 'bin')};C:\\Windows`, NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT || 'child-v8',
    TEAMPROXY_APP_PLATFORM: 'win32', TEAMPROXY_WIN_SCHTASKS: FAKE, FAKE_SCHTASKS_DIR: fake,
    // No whoami answer unless a test gives one (WSL would otherwise reach the real Windows whoami.exe).
    TEAMPROXY_WIN_WHOAMI: '',
  });
  t = { dir, home, local, fake, env, tp: join(local, 'teamproxy'), bin: join(home, '.local', 'bin') };
});

afterEach(() => rmSync(t.dir, { recursive: true, force: true }));

const install = (args, env = {}) => new Promise(done => {
  execFile(process.execPath, [INSTALL, ...args], { env: { ...t.env, ...env }, timeout: 60_000 }, (error, stdout, stderr) => {
    done({ code: error ? (error.code ?? 1) : 0, out: stdout + stderr });
  });
});
const calls = () => (existsSync(join(t.fake, 'calls.log')) ? readFileSync(join(t.fake, 'calls.log'), 'utf8').trim().split('\n').map(l => JSON.parse(l)) : []);
const configOf = pool => join(t.home, '.config', `${CLIS[pool]}.json`);
const utf16 = file => readFileSync(file).toString('utf16le');

test('fresh install --pools all: wrapper, server cmd/vbs, task and config per pool, in the shapes Windows reads', async () => {
  const r = await install(['--pools', 'all', '--no-start']);
  assert.equal(r.code, 0, r.out);
  for (const [pool, cli] of Object.entries(CLIS)) {
    const wrapper = readFileSync(join(t.bin, `${cli}.cmd`));
    assert.ok(wrapper.every(b => b < 0x80), `${cli}.cmd is ASCII`);
    const text = wrapper.toString('ascii');
    assert.ok(!/[^\r]\n/.test(text) && text.endsWith('\r\n'), `${cli}.cmd is CRLF`);
    assert.match(text, new RegExp(`set "TEAMCLAUDE_CONFIG=%USERPROFILE%[\\\\/]\\.config[\\\\/]${cli}\\.json"`));
    // A bare `exit /b` loses node's exit code under `cmd /c` (measured on Windows 2026-11-29); `call` keeps it.
    assert.match(text, new RegExp(`teamproxy-win32\\.js" ${pool} %\\* & call exit /b %%ERRORLEVEL%%\\r\\n$`), 'node and exit on the last line');

    const server = readFileSync(join(t.tp, `${cli}-server.cmd`), 'ascii');
    const prefix = pool === 'claude' ? '' : `${pool} `;
    assert.match(server, new RegExp(`index\\.js" ${prefix}server >> "%LOG%" 2>&1 & call exit /b %%ERRORLEVEL%%\\r\\n$`), 'the task sees a crash as a failure');
    assert.match(server, new RegExp(`set "LOG=%LOCALAPPDATA%[\\\\/]teamproxy[\\\\/]logs[\\\\/]${cli}\\.log"`));
    assert.match(server, /set "TEAMCLAUDE_PROVIDER="/);
    const vbs = readFileSync(join(t.tp, `${cli}-server.vbs`), 'ascii');
    const target = ['%LOCALAPPDATA%', 'teamproxy', `${cli}-server.cmd`].join(sep);
    assert.ok(vbs.includes(`WScript.Quit shell.Run("cmd.exe /d /s /c """"" & shell.ExpandEnvironmentStrings("${target}") & """""", 0, True)`), vbs);

    const xml = readFileSync(join(t.fake, 'tasks', `${cli}.xml`));
    assert.deepEqual([...xml.subarray(0, 2)], [0xff, 0xfe], 'UTF-16LE with BOM');
    const task = utf16(join(t.fake, 'tasks', `${cli}.xml`));
    for (const piece of ['<LogonTrigger>', '<UserId>PC\\me</UserId>', '<LogonType>InteractiveToken</LogonType>',
      '<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>', '<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>',
      '<Interval>PT1M</Interval>', '<Count>9999</Count>', '<Command>wscript.exe</Command>', `<Arguments>//B //Nologo "${join(t.tp, `${cli}-server.vbs`)}"</Arguments>`]) {
      assert.ok(task.includes(piece), `${cli} task has ${piece}`);
    }

    const config = JSON.parse(readFileSync(configOf(pool), 'utf8'));
    assert.equal(config.proxy.host, '127.0.0.1');
    assert.equal(config.proxy.allowNoAccounts, true);
    assert.equal(config.provider, pool === 'claude' ? 'anthropic' : pool);
    assert.deepEqual(config.accounts ?? [], []);
  }
  assert.deepEqual(calls().filter(c => c[0] === '/Create').map(c => c[2]).sort(), Object.values(CLIS).sort());
  assert.ok(!calls().some(c => c[0] === '/Run'), '--no-start starts nothing');
});

test('an ssh session (USERDOMAIN=WORKGROUP) still gets a task user that has a SID: whoami, else COMPUTERNAME', async () => {
  // chw2372 2026-12-03: WORKGROUP\ciner made schtasks /Create fail with "No mapping between account names and security IDs".
  const ssh = { USERDOMAIN: 'WORKGROUP', COMPUTERNAME: 'X', USERNAME: 'u' };
  const userOf = () => utf16(join(t.fake, 'tasks', 'teamagy.xml')).match(/<UserId>([^<]*)<\/UserId>/)[1];
  const r = await install(['--pools', 'agy', '--no-start'], { ...ssh, TEAMPROXY_WIN_WHOAMI: 'x\\u\r\n' });
  assert.equal(r.code, 0, r.out);
  assert.equal(userOf(), 'X\\u');
  assert.match(r.out, /주의: agy\(Antigravity CLI\)가 없습니다/);
  rmSync(join(t.fake, 'tasks', 'teamagy.xml'));
  // agy.exe where the official install puts it (not on this PATH): found the way teamagy finds it, no warning.
  // Windows paths only exist on Windows (CI windows-latest); test/win32.test.js covers the lookup on any OS.
  if (process.platform === 'win32') {
    mkdirSync(join(t.local, 'agy', 'bin'), { recursive: true });
    writeFileSync(join(t.local, 'agy', 'bin', 'agy.exe'), '');
  }
  const fallback = await install(['--pools', 'agy', '--no-start'], ssh);
  assert.equal(fallback.code, 0, fallback.out);
  assert.equal(userOf(), 'X\\u');
  if (process.platform === 'win32') assert.doesNotMatch(fallback.out, /agy\(Antigravity CLI\)/);
});

test('a task an older installer made (USERDOMAIN\\USERNAME) is left as is when whoami answers in lowercase', async () => {
  // The older installer spelled the user from the environment (no whoami): this run stands in for it.
  assert.equal((await install(['--pools', 'agy', '--no-start'])).code, 0);
  const before = calls().length;
  const again = await install(['--pools', 'agy', '--no-start'], { TEAMPROXY_WIN_WHOAMI: 'pc\\me\r\n' });
  assert.equal(again.code, 0, again.out);
  assert.match(again.out, /작업 teamagy 그대로/);
  assert.ok(!calls().slice(before).some(c => c[0] === '/Create'), again.out);
  assert.ok(!readdirSync(t.tp).some(f => f.includes('.bak-install-')), 'no backup');
});

test('default bundle is claude + codex; a second run changes nothing (no backups, no task re-create)', async () => {
  assert.equal((await install(['--no-start'])).code, 0);
  assert.deepEqual(readdirSync(t.bin).sort(), ['teamclaude.cmd', 'teamcodex.cmd']);
  const before = calls().length;
  const again = await install(['--no-start']);
  assert.equal(again.code, 0, again.out);
  assert.ok(!calls().slice(before).some(c => c[0] === '/Create'), again.out);
  assert.ok(![...readdirSync(t.bin), ...readdirSync(t.tp)].some(n => n.includes('.bak-install-')));
});

test('takes over a hand install: differing files and the task are backed up, the config (accounts) stays byte-identical', async () => {
  mkdirSync(t.bin, { recursive: true });
  writeFileSync(join(t.bin, 'teamcodex.cmd'), '@echo off\r\nrem hand-made\r\n');
  const config = `${JSON.stringify({ provider: 'codex', proxy: { port: 3457 }, accounts: [{ name: 'codex-1' }] }, null, 2)}\n`;
  mkdirSync(join(t.home, '.config'), { recursive: true });
  writeFileSync(configOf('codex'), config);
  writeFileSync(join(t.fake, 'tasks', 'teamcodex.xml'), '<Task>hand</Task>');

  const r = await install(['--pools', 'codex', '--no-start']);
  assert.equal(r.code, 0, r.out);
  assert.equal(readFileSync(configOf('codex'), 'utf8'), config);
  assert.match(r.out, /proxy\.host가 비어 있어/);
  const bak = readdirSync(t.bin).find(n => n.startsWith('teamcodex.cmd.bak-install-'));
  assert.equal(readFileSync(join(t.bin, bak), 'utf8'), '@echo off\r\nrem hand-made\r\n');
  const taskBak = readdirSync(t.tp).find(n => /^teamcodex\.task\.bak-install-.*\.xml$/.test(n));
  assert.equal(utf16(join(t.tp, taskBak)), '﻿<Task>hand</Task>', 'UTF-16 with BOM, as schtasks /Create /XML reads');
  assert.match(utf16(join(t.fake, 'tasks', 'teamcodex.xml')), /teamcodex-server\.vbs/);
});

test('start: a task whose port is free is run; a server already answering is left alone', async () => {
  const busy = http.createServer((_, res) => res.end('{"accounts":[]}'));
  await new Promise(done => busy.listen(0, '127.0.0.1', done));
  try {
    mkdirSync(join(t.home, '.config'), { recursive: true });
    writeFileSync(configOf('claude'), JSON.stringify({ proxy: { port: busy.address().port, host: '127.0.0.1' }, accounts: [] }));
    // Nobody answers there, so the task is run (the fake schtasks starts no server).
    writeFileSync(configOf('codex'), JSON.stringify({ provider: 'codex', proxy: { port: CLOSED_PORT, host: '127.0.0.1' }, accounts: [] }));
    const r = await install([]);
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(calls().filter(c => c[0] === '/Run').map(c => c[2]), ['teamcodex']);
    assert.match(r.out, /teamclaude: 서버가 이미 :\d+에서 응답합니다/);
  } finally {
    await new Promise(done => busy.close(done));
  }
});

test('a refused /Create fails with the admin hint and leaves no marker, so the next run tries again', async () => {
  const r = await install(['--pools', 'claude', '--no-start'], { FAKE_SCHTASKS_DENY: '1' });
  assert.equal(r.code, 1, r.out);
  assert.match(r.out, /Access is denied[\s\S]*「관리자로 실행」한 PowerShell/);
  assert.equal(calls().filter(c => c[0] === '/Create').length, 1, 'a refused right is not retried with another count');
  assert.ok(!existsSync(join(t.tp, 'teamclaude.task.xml')));
  assert.ok(!existsSync(join(t.tp, 'teamclaude.task.xml.new')));
  const ok = await install(['--pools', 'claude', '--no-start']);
  assert.equal(ok.code, 0, ok.out);
  assert.ok(existsSync(join(t.fake, 'tasks', 'teamclaude.xml')));
});

test('--remote: teamclaude wrapper and remote use (client saved), no teamclaude task or local config; codex stays local', async () => {
  const token = join(t.dir, 'token.txt');
  writeFileSync(token, 'tp-remote-token-abcdefghijklmnop\n');
  const r = await install(['--pools', 'codex', '--remote', 'https://pool.example.ts.net:8456', '--token-file', token, '--no-check', '--no-start']);
  assert.equal(r.code, 0, r.out);
  assert.ok(existsSync(join(t.bin, 'teamclaude.cmd')));
  assert.ok(!existsSync(join(t.fake, 'tasks', 'teamclaude.xml')));
  assert.ok(!existsSync(join(t.tp, 'teamclaude-server.cmd')));
  assert.ok(existsSync(join(t.fake, 'tasks', 'teamcodex.xml')));
  const config = JSON.parse(readFileSync(configOf('claude'), 'utf8'));
  assert.equal(config.client?.url, 'https://pool.example.ts.net:8456');
  assert.ok(!r.out.includes('tp-remote-token-abcdefghijklmnop'), 'the token is never printed');
});

test('--remote failure never echoes the address argument (a token pasted there)', async () => {
  const r = await install(['--remote', 'FAKE-SECRET-tok-1234567890abcdef', '--no-check', '--no-start']);
  assert.equal(r.code, 1, r.out);
  assert.ok(!r.out.includes('FAKE-SECRET-tok-1234567890abcdef'), r.out);
  assert.match(r.out, /remote use <주소> 로 다시/);
});

test('an unreadable config stops before writing anything; a client-mode teamclaude config gets no task', async () => {
  mkdirSync(join(t.home, '.config'), { recursive: true });
  writeFileSync(configOf('claude'), '﻿{"accounts": [');
  const bad = await install(['--pools', 'claude', '--no-start']);
  assert.equal(bad.code, 1, bad.out);
  assert.match(bad.out, /JSON으로 읽지 못해 아무것도 바꾸지 않았습니다/);
  assert.ok(!existsSync(t.bin));

  const client = `${JSON.stringify({ client: { url: 'https://pool.example.ts.net:8456', token: 'x'.repeat(30) }, accounts: [] })}\n`;
  writeFileSync(configOf('claude'), client);
  const r = await install(['--pools', 'claude', '--no-start']);
  assert.equal(r.code, 0, r.out);
  assert.ok(existsSync(join(t.bin, 'teamclaude.cmd')));
  assert.ok(!existsSync(join(t.fake, 'tasks', 'teamclaude.xml')));
  assert.match(r.out, /원격 풀 모드\(client\)라 서버·작업을 만들지 않았습니다/);
  assert.equal(readFileSync(configOf('claude'), 'utf8'), client);

  // teamcodex/teamagy/teamgrok client mode too: their `server` is refused, a task would restart it every minute.
  const codexClient = `${JSON.stringify({ provider: 'codex', client: { url: 'https://pool.example.ts.net:8457', token: 'x'.repeat(30) }, accounts: [] })}\n`;
  writeFileSync(configOf('codex'), codexClient);
  const codex = await install(['--pools', 'codex', '--no-start']);
  assert.equal(codex.code, 0, codex.out);
  assert.ok(existsSync(join(t.bin, 'teamcodex.cmd')));
  assert.ok(!existsSync(join(t.fake, 'tasks', 'teamcodex.xml')));
  assert.match(codex.out, /teamcodex: 설정이 원격 풀 모드\(client\)라 서버·작업을 만들지 않았습니다 — 로컬 풀로 바꾸려면 teamcodex remote use --off/);
  assert.equal(readFileSync(configOf('codex'), 'utf8'), codexClient);
});

test('a Windows that refuses RestartOnFailure 9999 gets 255, and a rerun keeps it (no re-create)', async () => {
  const r = await install(['--pools', 'codex', '--no-start'], { FAKE_SCHTASKS_MAXCOUNT: '255' });
  assert.equal(r.code, 0, r.out);
  assert.match(utf16(join(t.fake, 'tasks', 'teamcodex.xml')), /<Count>255<\/Count>/);
  assert.match(r.out, /9999번을 받지 않아 255번으로/);
  const before = calls().length;
  assert.equal((await install(['--pools', 'codex', '--no-start'], { FAKE_SCHTASKS_MAXCOUNT: '255' })).code, 0);
  assert.ok(!calls().slice(before).some(c => c[0] === '/Create'));
});

test('--dry-run writes nothing; bad arguments and non-Windows are refused', async () => {
  const dry = await install(['--pools', 'all', '--dry-run']);
  assert.equal(dry.code, 0, dry.out);
  assert.ok(!existsSync(t.bin) && !existsSync(t.tp) && !existsSync(join(t.home, '.config')) && !existsSync(join(t.home, '.claude')));
  assert.ok(!calls().some(c => c[0] === '/Create' || c[0] === '/Run'));
  assert.equal((await install(['--pools', 'claude,nope'])).code, 1);
  assert.equal((await install(['--token-file', 'x'])).code, 1);
  assert.equal((await install([], { TEAMPROXY_APP_PLATFORM: 'linux' })).code, 2);
});

// ── the Claude Code status line (tp-claude-statusline-everywhere): install.sh's files, rules and names ──

const claudeDir = () => join(t.home, '.claude');
const backups = () => readdirSync(claudeDir()).filter(n => n.startsWith('settings.json.bak-')).sort();
const slConfig = () => JSON.parse(readFileSync(join(claudeDir(), 'teamclaude-statusline-config.json'), 'utf8'));

test('status line: install.sh\'s files in %USERPROFILE%\\.claude, statusLine on our wrapper, the earlier one kept, run first, backed up', async () => {
  mkdirSync(claudeDir(), { recursive: true });
  // The OMC HUD that was chw2372's only status line (its real shape is node + a script; here a printf).
  const earlier = { type: 'command', command: 'printf OMC', padding: 0 };
  const original = `${JSON.stringify({ model: 'opus', env: { X: '1' }, statusLine: earlier }, null, 2)}\n`;
  writeFileSync(join(claudeDir(), 'settings.json'), original);
  const r = await install(['--pools', 'claude', '--no-start']);
  assert.equal(r.code, 0, r.out);
  // The commit's bytes (what `update` compares against), not the working tree's.
  for (const [name, [from]] of Object.entries(STATUSLINE_ASSETS)) {
    assert.deepEqual(readFileSync(join(claudeDir(), name)), spawnSync('git', ['-C', ROOT, 'cat-file', 'blob', `HEAD:${from}`]).stdout, name);
  }
  const settings = JSON.parse(readFileSync(join(claudeDir(), 'settings.json'), 'utf8'));
  assert.equal(settings.model, 'opus');
  assert.deepEqual(settings.env, { X: '1' });
  const command = statusLineCmd(process.execPath, claudeDir());
  assert.deepEqual(settings.statusLine, { type: 'command', command, refreshInterval: 30 });
  assert.equal(backups().length, 1);
  assert.equal(readFileSync(join(claudeDir(), backups()[0]), 'utf8'), original);
  assert.deepEqual(slConfig().previousStatusLine, earlier);
  const head = spawnSync('git', ['-C', ROOT, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).stdout.trim();
  assert.equal(readFileSync(join(claudeDir(), 'teamclaude-statusline-installed-sha'), 'utf8').trim(), head);
  assert.match(r.out, /상태 줄/);

  // The registered command draws (as a shell reads it): the earlier status line first, then ours (no pool here).
  writeFileSync(join(t.dir, 'down.json'), JSON.stringify({ proxy: { port: 9 } }));
  const drawn = spawnSync(command, { shell: true, input: '{}', encoding: 'utf8', env: { PATH: '/usr/bin:/bin', HOME: t.home,
    NO_COLOR: '1', TEAMCLAUDE_CONFIG: join(t.dir, 'down.json'), TC_SL_CACHE_FILE: join(t.dir, 'cache.json') } });
  assert.equal(drawn.status, 0, drawn.stderr);
  assert.equal(drawn.stdout, 'OMC\nteamclaude not installed\n');

  // Again: nothing changes — no second backup, ours never saved as the earlier one.
  const again = await install(['--pools', 'claude', '--no-start']);
  assert.equal(again.code, 0, again.out);
  assert.equal(backups().length, 1);
  assert.deepEqual(slConfig().previousStatusLine, earlier);
  assert.deepEqual(JSON.parse(readFileSync(join(claudeDir(), 'settings.json'), 'utf8')), settings);
  assert.ok(!readdirSync(claudeDir()).some(n => n.includes('.bak-install-')), 'the copies were already current');
});

test('status line: no Claude folder yet → made with only our statusLine; --remote installs it too; a broken settings.json is left alone', async () => {
  const token = join(t.dir, 'token.txt');
  writeFileSync(token, 'tp-remote-token-abcdefghijklmnop\n');
  const r = await install(['--remote', 'https://pool.example.ts.net:8456', '--token-file', token, '--no-check', '--no-start']);
  assert.equal(r.code, 0, r.out);
  assert.deepEqual(JSON.parse(readFileSync(join(claudeDir(), 'settings.json'), 'utf8')),
    { statusLine: { type: 'command', command: statusLineCmd(process.execPath, claudeDir()), refreshInterval: 30 } });
  assert.equal(slConfig().previousStatusLine, null);
  assert.deepEqual(backups(), []);

  writeFileSync(join(claudeDir(), 'settings.json'), '{"statusLine": ');
  const broken = await install(['--pools', 'claude', '--no-start']);
  assert.equal(broken.code, 0, broken.out);
  assert.equal(readFileSync(join(claudeDir(), 'settings.json'), 'utf8'), '{"statusLine": ');
  assert.match(broken.out, /settings\.json을 JSON으로 읽지 못해/);
  assert.deepEqual(backups(), []);

  // Notepad's BOM is read through (the rest of the file kept).
  writeFileSync(join(claudeDir(), 'settings.json'), '\ufeff{"model": "opus"}\n');
  assert.equal((await install(['--pools', 'claude', '--no-start'])).code, 0);
  assert.equal(JSON.parse(readFileSync(join(claudeDir(), 'settings.json'), 'utf8')).model, 'opus');
  assert.equal(backups().length, 1);
});

test('status line: the earlier status line runs in Claude Code\'s Git Bash — its path recorded as data for the wrapper', async () => {
  // Claude Code on Windows runs statusLine commands with Git Bash (its /statusline guidance: "the command is executed
  // through Git Bash"), so the earlier command is bash syntax; cmd.exe would break ~, $VAR and single quotes.
  mkdirSync(claudeDir(), { recursive: true });
  writeFileSync(join(claudeDir(), 'settings.json'), JSON.stringify({ statusLine: { type: 'command', command: 'bash ~/x.sh' } }));
  const bash = join(t.dir, 'Git', 'bin', 'bash.exe');
  mkdirSync(join(t.dir, 'Git', 'bin'), { recursive: true });
  writeFileSync(bash, '');
  const r = await install(['--pools', 'claude', '--no-start'], { CLAUDE_CODE_GIT_BASH_PATH: bash });
  assert.equal(r.code, 0, r.out);
  assert.equal(slConfig().previousStatusLineShell, bash);
  assert.equal(slConfig().previousStatusLine.command, 'bash ~/x.sh');
  // No Git Bash found: nothing recorded (the wrapper's own shell), and the summary says the earlier line may not run.
  const none = await install(['--pools', 'claude', '--no-start'], { CLAUDE_CODE_GIT_BASH_PATH: join(t.dir, 'missing.exe') });
  assert.equal(none.code, 0, none.out);
  assert.equal('previousStatusLineShell' in slConfig(), false);
  assert.match(none.out, /Git Bash를 찾지 못해/);
});

test('Git Bash lookup: CLAUDE_CODE_GIT_BASH_PATH, then bin\\bash.exe beside the Git install of git.exe', () => {
  const root = join(t.dir, 'Git');
  for (const d of ['cmd', 'bin', join('mingw64', 'bin')]) mkdirSync(join(root, d), { recursive: true });
  const bash = join(root, 'bin', 'bash.exe');
  writeFileSync(bash, '');
  const exists = p => existsSync(p);
  assert.equal(findGitBash({ env: { CLAUDE_CODE_GIT_BASH_PATH: bash }, gits: [], exists }), bash);
  assert.equal(findGitBash({ env: {}, gits: [join(root, 'cmd', 'git.exe')], exists }), bash);
  assert.equal(findGitBash({ env: {}, gits: [join(root, 'mingw64', 'bin', 'git.exe')], exists }), bash);
  assert.equal(findGitBash({ env: { CLAUDE_CODE_GIT_BASH_PATH: join(root, 'nope.exe') }, gits: [join(t.dir, 'elsewhere', 'git.exe')], exists }), null);
});

test('status line command: double quotes cmd.exe and Git Bash read alike, the script with forward slashes; no unsafe path', () => {
  assert.equal(statusLineCmd('C:\\Program Files\\nodejs\\node.exe', 'C:\\Users\\me\\.claude'),
    '"C:/Program Files/nodejs/node.exe" "C:/Users/me/.claude/statusline-wrapper.mjs"');
  // Git Bash reads it as the same two words (no backslash for it to eat): what isOurStatusLine reads too.
  assert.deepEqual(shellWords(statusLineCmd('C:\\Program Files\\nodejs\\node.exe', 'C:\\Users\\me\\.claude')),
    ['C:/Program Files/nodejs/node.exe', 'C:/Users/me/.claude/statusline-wrapper.mjs']);
  for (const bad of ['C:\\100%\\node.exe', 'C:\\a"b\\node.exe', 'C:\\$x\\node.exe', 'C:\\`x\\node.exe']) {
    assert.equal(statusLineCmd(bad, 'C:\\Users\\me\\.claude'), null, bad);
  }
});

test('template builders: %USERPROFILE%/%LOCALAPPDATA% spelling, ASCII-only .cmd, claude has no prefix', () => {
  const L = { home: 'C:\\Users\\홍길동', local: 'C:\\Users\\홍길동\\AppData\\Local', dir: 'C:\\Users\\홍길동\\AppData\\Local\\teamproxy' };
  assert.equal(cmdPath('C:\\Users\\홍길동\\src\\teamproxy', L), '%USERPROFILE%\\src\\teamproxy');
  assert.equal(cmdPath('c:\\users\\홍길동\\AppData\\Local\\teamproxy\\x.cmd', L), '%LOCALAPPDATA%\\teamproxy\\x.cmd');
  assert.equal(cmdPath('C:\\Program Files\\nodejs\\node.exe', L), 'C:\\Program Files\\nodejs\\node.exe');
  // A Korean user name is fine (it hides behind %USERPROFILE%); a Korean path outside it is refused, not mangled.
  const ok = { node: 'C:\\Program Files\\nodejs\\node.exe', root: 'C:\\Users\\홍길동\\src\\teamproxy', config: 'C:\\Users\\홍길동\\.config\\teamclaude.json', L };
  assert.ok(wrapperCmd('claude', ok).every(b => b < 0x80));
  assert.match(serverCmd('claude', ok).toString('ascii'), /src[\\/]index\.js" server >>/);
  assert.throws(() => wrapperCmd('claude', { ...ok, node: 'D:\\도구\\node.exe' }), /ASCII 밖 글자/);
  assert.throws(() => wrapperCmd('claude', { ...ok, node: 'D:\\100%\\node.exe' }), /% 또는 "/);
  assert.match(taskXml('codex', { user: 'PC\\홍길동', L }).toString('utf16le'), /<UserId>PC\\홍길동<\/UserId>/);
});
