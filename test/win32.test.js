// Windows-only pieces of installed pools (src/win32.js, src/teamproxy-win32.js): the teamcodex exec -c guard, the
// pool entry, and stop/restart through the scheduled task. Runs on any OS (fake schtasks under node --test only).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  agyBin, agyStatusLine, codexExecConfigError, decodeSchtasksOutput, locateWinBinary, parseWinProcesses, taskLifecycle, taskServer,
  taskStart, taskUser,
} from '../src/win32.js';
import { quiesce } from '../src/update.js';
import { CLOSED_PORT } from './helpers/ports.js';

const ENTRY = fileURLToPath(new URL('../src/teamproxy-win32.js', import.meta.url));
const FAKE = fileURLToPath(new URL('./helpers/fake-schtasks.mjs', import.meta.url));

test('codexExecConfigError: refuses -c after exec, like the macOS teamcodex wrapper', () => {
  const refused = argv => codexExecConfigError(['run', '--', ...argv]) !== null;
  assert.equal(refused(['exec', '-c', 'x=1']), true);
  assert.equal(refused(['e', '-cx=1']), true);
  assert.equal(refused(['--yolo', 'exec', '--json', '--config=x=1']), true);
  // As in sh: a flag's value before the subcommand is not skipped (only -c/--config's is), so `o` is taken as it.
  assert.equal(refused(['-m', 'o', 'exec', '-c', 'x']), false);
  assert.equal(refused(['-c', 'model=x', 'exec', 'hi']), false, '-c before exec is the right order');
  assert.equal(refused(['-c', 'exec', 'resume']), false, "-c's value is not the subcommand");
  assert.equal(refused(['exec', '--', '-c']), false, 'after -- it is the prompt');
  assert.equal(refused(['resume', '-c', 'x']), false, 'other subcommands are not guarded');
  assert.equal(codexExecConfigError(['status', 'exec', '-c']), null, 'only the CLI path (run --)');
});

const node = (args, env = {}) => new Promise(done => {
  const clean = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('TEAMCLAUDE_') && !k.startsWith('TEAMPROXY_')));
  execFile(process.execPath, args, { env: { ...clean, ...env }, timeout: 30_000 }, (error, stdout, stderr) => {
    done({ code: error ? (error.code ?? 1) : 0, out: stdout + stderr });
  });
});


test('teamproxy-win32.js: pool prefix and the wrapper rule; teamcodex exec -c exits 2; an unknown pool exits 2', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'teamproxy-win32-'));
  try {
    writeFileSync(join(dir, 'agy.json'), JSON.stringify({ provider: 'agy', proxy: { port: CLOSED_PORT }, accounts: [] }));
    const help = await node([ENTRY, 'agy', '-h'], { TEAMCLAUDE_CONFIG: join(dir, 'agy.json') });
    assert.equal(help.code, 0, help.out);
    assert.match(help.out, /Usage: teamagy/);
    const guard = await node([ENTRY, 'codex', '--', 'exec', '-c', 'x=1'], { TEAMCLAUDE_CONFIG: join(dir, 'codex.json') });
    assert.equal(guard.code, 2, guard.out);
    assert.match(guard.out, /exec 뒤의 '-c'/);
    assert.equal((await node([ENTRY, 'bogus', 'status'])).code, 2);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('stop through the task (win32): no server → nothing ended; without the task the usual path answers', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'teamproxy-win32-task-'));
  try {
    mkdirSync(join(dir, 'fake', 'tasks'), { recursive: true });
    // No server may answer here: `stop` would end another test's proxy found on the port.
    writeFileSync(join(dir, 'grok.json'), JSON.stringify({ provider: 'grok', proxy: { port: CLOSED_PORT }, accounts: [] }));
    const env = {
      TEAMCLAUDE_CONFIG: join(dir, 'grok.json'), NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT || 'child-v8',
      TEAMPROXY_APP_PLATFORM: 'win32', TEAMPROXY_WIN_SCHTASKS: FAKE, FAKE_SCHTASKS_DIR: join(dir, 'fake'),
    };
    const none = await node([ENTRY, 'grok', 'stop'], env);
    assert.equal(none.code, 0, none.out);
    assert.match(none.out, /No TeamClaude server is running/);
    writeFileSync(join(dir, 'fake', 'tasks', 'teamgrok.xml'), '<Task/>');
    const viaTask = await node([ENTRY, 'grok', 'stop'], env);
    assert.equal(viaTask.code, 0, viaTask.out);
    assert.match(viaTask.out, /\[teamgrok\] 떠 있는 서버가 없습니다/);
    const calls = readFileSync(join(dir, 'fake', 'calls.log'), 'utf8').trim().split('\n').map(l => JSON.parse(l));
    assert.deepEqual(calls.map(c => c[0]), ['/Query', '/Query']);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

/**
 * A scripted schtasks: /End takes the server down, /Run brings it up (unless told otherwise). taskkill is logged as
 * `taskkill <args>` and takes the server down when `killWorks`.
 */
function fakeRun({
  task = true, endWorks = true, endStatus = 0, runStatus = 0, startsServer = true, up = true, killWorks = true, killStatus = 0,
} = {}) {
  const state = { up, calls: [] };
  state.run = (cmd, args) => {
    if (cmd === 'taskkill') {
      state.calls.push(`taskkill ${args.join(' ')}`);
      if (killWorks) state.up = false;
      return { status: killStatus };
    }
    state.calls.push(args[0]);
    if (args[0] === '/Query') return { status: task ? 0 : 1 };
    if (args[0] === '/End' && endStatus) return { status: endStatus };
    if (args[0] === '/End' && endWorks) state.up = false;
    if (args[0] === '/Run') { if (runStatus === 0 && startsServer) state.up = true; return { status: runStatus }; }
    return { status: 0 };
  };
  state.isUp = async () => state.up;
  return state;
}

test('taskLifecycle: no task → null; restart = End, wait down, Run, wait up; failures are lines, never a pid signal', async () => {
  const opts = s => ({ cli: 'teamcodex', isUp: s.isUp, run: s.run, say: () => {}, stopMs: 300, startMs: 300 });
  let s = fakeRun({ task: false });
  assert.equal(await taskLifecycle('restart', opts(s)), null);
  assert.deepEqual(s.calls, ['/Query']);

  s = fakeRun();
  assert.equal(await taskLifecycle('restart', opts(s)), '');
  assert.deepEqual(s.calls, ['/Query', '/End', '/Run']);
  assert.equal(s.up, true);

  s = fakeRun();
  assert.equal(await taskLifecycle('stop', opts(s)), '');
  assert.deepEqual(s.calls, ['/Query', '/End']);
  assert.equal(s.up, false);

  s = fakeRun({ up: false });
  assert.equal(await taskLifecycle('restart', opts(s)), '', 'a stopped pool is just started');
  assert.deepEqual(s.calls, ['/Query', '/Run']);

  s = fakeRun({ endWorks: false });
  assert.match(await taskLifecycle('restart', { ...opts(s), processes: () => null, endMs: 50 }), /계속 응답합니다.*taskkill/);
  assert.deepEqual(s.calls, ['/Query', '/End'], 'not started again over a server it did not stop');

  s = fakeRun({ runStatus: 1 });
  assert.match(await taskLifecycle('restart', opts(s)), /schtasks \/Run \/TN teamcodex 실패/);

  s = fakeRun({ startsServer: false });
  assert.match(await taskLifecycle('restart', opts(s)), /응답하지 않습니다.*teamcodex\.log/);

  // /End is hard: the drain runs first, and a busy pool is said to be cut, not waited on forever.
  s = fakeRun();
  const order = [];
  const said = [];
  const busy = async () => { order.push(s.calls.length); return { ok: false, active: 2 }; };
  assert.equal(await taskLifecycle('stop', { ...opts(s), quiesce: busy, say: line => said.push(line) }), '');
  assert.deepEqual(order, [1], 'quiesce ran after /Query, before /End');
  assert.match(said[0], /진행 중 요청 2개가 끊깁니다/);

  // /End itself refused: say so at once (not 15 s later as "not this task's server") and lift the drain.
  s = fakeRun({ endStatus: 1 });
  let released = 0;
  const fenced = async () => ({ ok: true, release: async () => { released += 1; } });
  const started = performance.now();
  assert.match(await taskLifecycle('restart', { ...opts(s), stopMs: 5000, quiesce: fenced }), /schtasks \/End \/TN teamcodex 실패\(종료 1\)/);
  assert.ok(performance.now() - started < 1000, 'no wait for a server that was never asked to stop');
  assert.equal(released, 1, 'the drain is lifted so the live server serves again');
  assert.deepEqual(s.calls, ['/Query', '/End']);
});

// chw2372 2026-12-03: `schtasks /End` ended only the task's first process (wscript); cmd running team<pool>-server.cmd
// and node `index.js <prefix> server` under it kept the port. What the PC showed, as the process query returns it.
const ROOT = 'C:\\Users\\ciner\\src\\teamproxy';
const SERVER_CMD = { pid: 23808, ppid: 17604, name: 'cmd.exe', cmd: 'C:\\Windows\\system32\\cmd.exe /d /s /c ""C:\\Users\\ciner\\AppData\\Local\\teamproxy\\teamagy-server.cmd""' };
const SERVER_NODE = { pid: 15108, ppid: 23808, name: 'node.exe', cmd: '"C:\\Program Files\\nodejs\\\\node.exe" "C:\\Users\\ciner\\src\\teamproxy\\src\\index.js" agy server' };
const WORKER = { pid: 15300, ppid: 15108, name: 'node.exe', cmd: '"C:\\Program Files\\nodejs\\node.exe" C:\\Users\\ciner\\src\\teamproxy\\src\\index.js agy server' };
const left = (overrides = {}) => ({ listen: [15108], procs: [SERVER_CMD, { ...SERVER_NODE, ...overrides }, WORKER] });

test('taskLifecycle: /End leaves the task\'s cmd + node on the port → that tree (verified pids only) is ended, then started', async () => {
  const s = fakeRun({ endWorks: false });
  const said = [];
  const asked = [];
  const processes = port => { asked.push(port); return left(); };
  const failure = await taskLifecycle('restart', {
    cli: 'teamagy', port: 3458, root: ROOT, processes, isUp: s.isUp, run: s.run, say: line => said.push(line), endMs: 50, stopMs: 300, startMs: 300,
  });
  assert.equal(failure, '');
  assert.deepEqual(asked, [3458]);
  assert.deepEqual(s.calls, ['/Query', '/End', 'taskkill /PID 23808 /T /F', '/Run']);
  assert.match(said.join('\n'), /남은 서버.*cmd pid 23808.*node pid 15108/);
  assert.equal(s.up, true);

  // stop: same, and nothing started.
  const t = fakeRun({ endWorks: false });
  assert.equal(await taskLifecycle('stop', {
    cli: 'teamagy', port: 3458, root: ROOT, processes: () => left(), isUp: t.isUp, run: t.run, say: () => {}, endMs: 50, stopMs: 300,
  }), '');
  assert.deepEqual(t.calls, ['/Query', '/End', 'taskkill /PID 23808 /T /F']);
  assert.equal(t.up, false);

  // taskkill went through but the port still answers: say so, start nothing.
  const u = fakeRun({ endWorks: false, killWorks: false, killStatus: 128 });
  assert.match(await taskLifecycle('restart', {
    cli: 'teamagy', port: 3458, root: ROOT, processes: () => left(), isUp: u.isUp, run: u.run, say: () => {}, endMs: 50, stopMs: 300,
  }), /taskkill \/PID 23808 \/T \/F.*종료 128.*계속 응답합니다/);
  assert.deepEqual(u.calls, ['/Query', '/End', 'taskkill /PID 23808 /T /F']);
});

test('taskLifecycle: a server it cannot verify as the task\'s is never killed, and the line says why', async () => {
  const cases = {
    'process list unreadable': () => null,
    'another clone': () => left({ cmd: '"C:\\Program Files\\nodejs\\node.exe" "D:\\other\\src\\index.js" agy server' }),
    'another pool': () => left({ cmd: SERVER_NODE.cmd.replace(' agy server', ' codex server') }),
    'extra argument': () => left({ cmd: `${SERVER_NODE.cmd} --tui` }),
    'not node': () => left({ name: 'python.exe' }),
    'started by run, not the task': () => ({ listen: [15108], procs: [
      { ...SERVER_CMD, cmd: 'C:\\Windows\\system32\\cmd.exe /c C:\\Users\\ciner\\.local\\bin\\teamagy.cmd run' }, SERVER_NODE] }),
    'another pool\'s server.cmd': () => ({ listen: [15108], procs: [
      { ...SERVER_CMD, cmd: SERVER_CMD.cmd.replace('teamagy-server', 'teamgrok-server') }, SERVER_NODE] }),
    'parent gone': () => ({ listen: [15108], procs: [SERVER_NODE] }),
    'nobody listens': () => ({ listen: [], procs: [SERVER_CMD, SERVER_NODE] }),
    'two listeners': () => ({ listen: [15108, 999], procs: [SERVER_CMD, SERVER_NODE] }),
  };
  for (const [name, processes] of Object.entries(cases)) {
    const s = fakeRun({ endWorks: false });
    const failure = await taskLifecycle('restart', {
      cli: 'teamagy', port: 3458, root: ROOT, processes, isUp: s.isUp, run: s.run, say: () => {}, endMs: 50, stopMs: 300,
    });
    assert.deepEqual(s.calls, ['/Query', '/End'], `${name}: no taskkill, no /Run`);
    assert.match(failure, /확인하지 못해 끄지 않았습니다/, name);
    assert.doesNotMatch(failure, /이 작업이 띄운 서버가 아닙니다/, `${name}: the old claim is not made`);
    assert.match(failure, /taskkill \/PID <pid> \/T \/F/, name);
  }
});

test('taskServer: claude has no prefix; case, slashes and doubled backslashes do not matter', () => {
  const claude = {
    listen: [7],
    procs: [
      { pid: 6, ppid: 1, name: 'CMD.EXE', cmd: 'cmd.exe /d /s /c ""c:\\users\\ciner\\appdata\\local\\teamproxy\\TEAMCLAUDE-server.cmd""' },
      { pid: 7, ppid: 6, name: 'node.exe', cmd: '"C:\\Program Files\\nodejs\\node.exe" "c:/users/ciner/src/teamproxy\\\\src\\index.js"  server ' },
    ],
  };
  assert.deepEqual(taskServer(claude, { cli: 'teamclaude', root: ROOT }), { tree: 6, server: 7 });
  assert.match(taskServer(claude, { cli: 'teamcodex', root: ROOT }).why, /index\.js codex server가 아님/);
  const codexLine = { ...claude, procs: [claude.procs[0], { ...claude.procs[1], cmd: `${claude.procs[1].cmd}`.replace(' server', ' codex server') }] };
  assert.deepEqual(taskServer(codexLine, { cli: 'teamcodex', root: ROOT }), {
    why: 'node pid 7의 부모(pid 6)가 teamcodex-server.cmd를 돌리는 cmd.exe가 아님',
  }, 'teamclaude-server.cmd is not teamcodex\'s');
  // "server" alone is not "agy server" — and a clone whose path merely starts with ROOT is another clone.
  assert.ok(taskServer(claude, { cli: 'teamagy', root: ROOT }).why);
  const longer = { ...claude, procs: [claude.procs[0], { ...claude.procs[1], cmd: 'node "C:\\Users\\ciner\\src\\teamproxy2\\src\\index.js" server' }] };
  assert.ok(taskServer(longer, { cli: 'teamclaude', root: ROOT }).why);
});

test('parseWinProcesses: the PowerShell query\'s JSON (BOM, one-element shapes), null on anything else', () => {
  const text = '\ufeff{"procs":[{"cmd":"C:\\\\Windows\\\\system32\\\\cmd.exe /d /s /c g","pid":27256,"ppid":25964,"name":"cmd.exe"},'
    + '{"cmd":null,"pid":4,"ppid":0,"name":"node.exe"}],"listen":[15108,15108]}\r\n';
  assert.deepEqual(parseWinProcesses(text), {
    listen: [15108],
    procs: [{ pid: 27256, ppid: 25964, name: 'cmd.exe', cmd: 'C:\\Windows\\system32\\cmd.exe /d /s /c g' }, { pid: 4, ppid: 0, name: 'node.exe', cmd: '' }],
  });
  assert.deepEqual(parseWinProcesses('{"procs":{"pid":1,"ppid":0,"name":"cmd.exe","cmd":"x"},"listen":5}'),
    { listen: [5], procs: [{ pid: 1, ppid: 0, name: 'cmd.exe', cmd: 'x' }] });
  assert.deepEqual(parseWinProcesses('{"procs":[],"listen":[]}'), { listen: [], procs: [] });
  assert.equal(parseWinProcesses(''), null);
  assert.equal(parseWinProcesses('#< CLIXML'), null);
  assert.equal(parseWinProcesses('[]'), null);
});

test('quiesce (src/update.js) hands back release(): the drain it engaged is lifted again', async () => {
  const seen = [];
  const server = http.createServer((req, res) => {
    seen.push(`${req.method} ${req.url}`);
    res.setHeader('content-type', 'application/json');
    if (req.url === '/teamclaude/status') {
      res.setHeader('x-teamcodex-active-requests', '0');
      return res.end('{"accounts":[]}');
    }
    res.end(JSON.stringify({ draining: req.method === 'POST', activeRequests: 0 }));
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    const pool = { config: { proxy: { apiKey: 'k' } }, port: server.address().port, lifecycleId: 'life' };
    const quiet = await quiesce([pool], 5000, 10);
    assert.equal(quiet.ok, true);
    assert.deepEqual(seen.filter(l => l.includes('drain')), ['POST /teamclaude/deployment/drain']);
    await quiet.release();
    assert.deepEqual(seen.filter(l => l.includes('drain')), ['POST /teamclaude/deployment/drain', 'DELETE /teamclaude/deployment/drain']);
  } finally {
    server.close();
  }
});

test('taskStart: /Run only for an existing task; decodeSchtasksOutput reads UTF-16, UTF-8 and CP949', () => {
  assert.equal(taskStart('teamgrok', fakeRun({ task: false }).run), false);
  const s = fakeRun({ up: false });
  assert.equal(taskStart('teamgrok', s.run), true);
  assert.deepEqual(s.calls, ['/Query', '/Run']);

  const xml = '<UserId>PC\\홍길동</UserId>';
  assert.equal(decodeSchtasksOutput(Buffer.from(`﻿${xml}`, 'utf16le')), xml);
  assert.equal(decodeSchtasksOutput(Buffer.from(xml, 'utf8')), xml);
  const cp949 = Buffer.from([...Buffer.from('<UserId>PC\\'), 0xc8, 0xab, 0xb1, 0xe6, 0xb5, 0xbf, ...Buffer.from('</UserId>')]);
  assert.equal(decodeSchtasksOutput(cp949), xml);
});

test('taskUser: the logged-on account from whoami, not USERDOMAIN (an ssh session says WORKGROUP)', () => {
  const ssh = { USERDOMAIN: 'WORKGROUP', COMPUTERNAME: 'X', USERNAME: 'u' };
  const whoami = out => () => ({ status: 0, stdout: Buffer.from(out) });
  // chw2372 2026-12-03: OpenSSH on a workgroup PC sets USERDOMAIN=WORKGROUP, and WORKGROUP\u maps to no SID.
  // whoami lowercases; the environment's spelling is kept when only case differs (an older install's task stays equal).
  assert.equal(taskUser(ssh, whoami('x\\u\r\n')), 'X\\u');
  assert.equal(taskUser({ USERDOMAIN: 'CORP', COMPUTERNAME: 'X', USERNAME: 'u' }, whoami('corp\\u\r\n')), 'CORP\\u', 'a domain account');
  // A domain account over ssh: USERDOMAIN says WORKGROUP, whoami names the real domain.
  assert.equal(taskUser(ssh, whoami('corp\\u\r\n')), 'corp\\u');
  // The name is USERNAME: whoami prints it in the OEM code page — 949 on Korean Windows, 850 (ü = 0x81) elsewhere.
  const cp949 = Buffer.from([0x78, 0x5c, 0xc8, 0xab, 0xb1, 0xe6, 0xb5, 0xbf, 0x0d, 0x0a]);
  assert.equal(taskUser({ ...ssh, USERNAME: '홍길동' }, () => ({ status: 0, stdout: cp949 })), 'X\\홍길동');
  const cp850 = Buffer.from([0x70, 0x63, 0x5c, 0x6a, 0x81, 0x72, 0x67, 0x65, 0x6e, 0x0d, 0x0a]);
  assert.equal(taskUser({ USERDOMAIN: 'PC', COMPUTERNAME: 'PC', USERNAME: 'Jürgen' }, () => ({ status: 0, stdout: cp850 })), 'PC\\Jürgen');
  assert.equal(taskUser({ COMPUTERNAME: 'X' }, whoami('x\\u\r\n')), 'X\\u', 'no USERNAME: whoami\'s name');
  // No usable whoami answer: the environment, with the workgroup name replaced by the computer's.
  const gone = () => ({ status: null, error: new Error('spawnSync whoami.exe ENOENT'), stdout: null });
  assert.equal(taskUser(ssh, gone), 'X\\u');
  assert.equal(taskUser({ USERDOMAIN: 'workgroup', COMPUTERNAME: 'X', USERNAME: 'u' }, gone), 'X\\u');
  assert.equal(taskUser({ USERDOMAIN: 'PC', COMPUTERNAME: 'PC', USERNAME: 'me' }, gone), 'PC\\me');
  assert.equal(taskUser({ USERNAME: 'me' }, gone), 'me');
  assert.equal(taskUser({}, gone), null);
  assert.equal(taskUser(ssh, whoami('garbage')), 'X\\u', 'an answer that is not DOMAIN\\name is not used');
  assert.equal(taskUser(ssh, () => ({ status: 1, stdout: Buffer.from('x\\u') })), 'X\\u', 'a failed whoami is not used');
});

test('agy on Windows: TEAMAGY_AGY_BIN as typed, the official install folder, agy.exe on PATH', () => {
  const local = 'C:\\Users\\u\\AppData\\Local';
  const exe = `${local}\\agy\\bin\\agy.exe`;
  const only = (...paths) => path => paths.includes(path);
  // The official install (antigravity.google/cli/install.ps1) puts it here; a task-started server may predate its PATH change.
  assert.equal(agyBin({ env: { LOCALAPPDATA: local, PATH: 'C:\\Windows' }, exists: only(exe) }), exe);
  assert.equal(agyBin({ env: { TEAMAGY_AGY_BIN: 'D:\\a\\agy.exe', LOCALAPPDATA: local }, exists: only(exe) }), 'D:\\a\\agy.exe');
  assert.equal(agyBin({ env: { LOCALAPPDATA: local }, exists: () => false }), 'agy', 'else spawn searches PATH itself');
  // The file the OAuth client is read from: a backslash path is a path; a bare name is searched with spawn's .com/.exe.
  assert.equal(locateWinBinary('D:\\a\\agy.exe', { env: {}, exists: only('D:\\a\\agy.exe') }), 'D:\\a\\agy.exe');
  assert.equal(locateWinBinary('D:\\a\\agy.exe', { env: {}, exists: () => false }), null);
  assert.equal(locateWinBinary('C:/x/agy.exe', { env: {}, exists: only('C:/x/agy.exe') }), 'C:/x/agy.exe');
  const path = `C:\\Windows;${local}\\agy\\bin;`;
  assert.equal(locateWinBinary('agy', { env: { PATH: path }, exists: only(exe) }), exe);
  assert.equal(locateWinBinary('agy', { env: { Path: path }, exists: only(exe) }), exe, 'an env object spelled Path');
  assert.equal(locateWinBinary('agy', { env: { PATH: path }, exists: only(`${local}\\agy\\bin\\agy`) }), null, 'no extension-less file');
  assert.equal(locateWinBinary('agy.exe', { env: { PATH: path }, exists: only(exe) }), exe);
  assert.equal(locateWinBinary('agy', { env: { PATH: `"${local}\\agy\\bin"` }, exists: only(exe) }), exe, 'a quoted PATH entry');
});

test('agyStatusLine on Windows: quote-free cmd /c command, PATH fixup, and env fallback for spaces/specials/Unicode', () => {
  const nodeDir = 'C:\\Program Files\\nodejs';
  const nodeExe = `${nodeDir}\\node.exe`;
  const script = 'C:\\Users\\ciner\\src\\teamproxy\\src\\hud\\pool-statusline.js';
  const config = 'C:\\Users\\ciner\\.config\\teamagy.json';
  const only = (...paths) => p => paths.includes(p);

  // Clean ASCII paths with node already first on PATH: direct command, zero quotes, zero env overrides.
  const clean = agyStatusLine({ node: nodeExe, script, configPath: config, env: { Path: `C:\\Windows;${nodeDir}` }, exists: only(nodeExe) });
  assert.equal(clean.args[0], '--settings');
  const parsedClean = JSON.parse(clean.args[1]);
  assert.equal(parsedClean.statusLine.type, 'command');
  assert.equal(parsedClean.statusLine.stack_with_default, true);
  assert.equal(parsedClean.statusLine.command, `node ${script} --pool agy --config ${config}`);
  assert.doesNotMatch(parsedClean.statusLine.command, /"/, 'agy.exe Go exec.Command cmd /c escapes double quotes');
  assert.deepEqual(clean.env, {});

  // Node missing from PATH (or another node comes first): node.exe folder is prepended to the existing Path key.
  const other = 'C:\\Other\\node.exe';
  const prepended = agyStatusLine({ node: nodeExe, script, configPath: config, env: { Path: 'C:\\Other' }, exists: only(other, nodeExe) });
  assert.deepEqual(prepended.env, { Path: `${nodeDir};C:\\Other` });

  // Paths with spaces, cmd metacharacters or Korean: zero quotes/specials in command, passed through env vars.
  const spacedScript = 'C:\\Users\\John Doe\\src\\teamproxy\\src\\hud\\pool-statusline.js';
  const unicodeConfig = 'C:\\Users\\홍길동\\.config\\teamagy&1.json';
  const special = agyStatusLine({
    node: nodeExe, script: spacedScript, configPath: unicodeConfig, env: { PATH: nodeDir }, exists: only(nodeExe),
  });
  const cmd = JSON.parse(special.args[1]).statusLine.command;
  assert.doesNotMatch(cmd, /["'&|<>^%!;=]/, 'no double quotes or cmd metacharacters');
  assert.equal(cmd, 'node -e import(process.env.TEAMPROXY_STATUSLINE_URL).then(function(m){m.main(process.argv.slice(1))}) -- --pool agy');
  assert.equal(special.env.TEAMPROXY_STATUSLINE_URL, 'file:///C:/Users/John%20Doe/src/teamproxy/src/hud/pool-statusline.js');
  assert.equal(special.env.TEAMPROXY_STATUSLINE_CONFIG, unicodeConfig);
});
