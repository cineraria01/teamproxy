// scripts/rename-cursor-pool.mjs: a temporary HOME holds a hand-installed Cursor pool under the old names, and fake
// launchctl / hc / systemctl on PATH stand in for the supervisor (they start a tiny status server on the pool's
// port), so the machine's real proxies are never touched. src/platform.js (node --test only) picks macOS or Linux
// from TEAMPROXY_APP_PLATFORM.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import net from 'node:net';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = fileURLToPath(new URL('..', import.meta.url));
const SCRIPT = join(ROOT, 'scripts', 'rename-cursor-pool.mjs');
const STATUSLINE = join(ROOT, 'src', 'hud', 'pool-statusline.js');

// A status server for ~/.config/<pool>.json: the proxy's status path, and the state file a server writes.
const FAKE_SERVER = `
const fs = require('fs'); const http = require('http');
const cfgPath = process.argv[2]; const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
const state = cfgPath.replace(/\\.json$/, '.server.json');
http.createServer((req, res) => { res.setHeader('x-teamcodex-active-requests', '0'); res.end(JSON.stringify({ accounts: [] })); })
  .listen(cfg.proxy.port, '127.0.0.1', () => fs.writeFileSync(state, JSON.stringify({ pid: process.pid, port: cfg.proxy.port })));
process.on('SIGTERM', () => { try { fs.unlinkSync(state); } catch {} process.exit(0); });
`;
const COMMON = `
const fs = require('fs'); const path = require('path'); const { spawn } = require('child_process');
const D = process.env.FAKE_DIR;
const log = line => fs.appendFileSync(path.join(D, 'log'), line + '\\n');
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const pidIn = file => { try { const pid = Number(fs.readFileSync(file, 'utf8')); return alive(pid) ? pid : null; } catch { return null; } };
const kill = file => { const pid = pidIn(file); if (pid) process.kill(pid, 'SIGTERM'); fs.rmSync(file, { force: true });
  const until = Date.now() + 5000; while (pid && alive(pid) && Date.now() < until) {} };
// The supervisor starts the pool's server (its wrapper would read ~/.config/<pool>.json).
const start = (pool, record) => {
  if (process.env.FAKE_START_FAIL === pool) return;
  const c = spawn(process.execPath, [path.join(D, 'server.js'), path.join(process.env.HOME, '.config', pool + '.json')], { detached: true, stdio: 'ignore' });
  c.unref();
  fs.mkdirSync(path.dirname(record), { recursive: true });
  fs.writeFileSync(record, String(c.pid));
};
`;
// launchd: bootout ends the job, not the hc terminal it started (as with the real teamproxy-hc-server).
const FAKE_LAUNCHCTL = `#!/usr/bin/env node
${COMMON}
const a = process.argv.slice(2); const loaded = path.join(D, 'loaded'); fs.mkdirSync(loaded, { recursive: true });
if (a[0] === 'list') { console.log('PID\\tStatus\\tLabel'); for (const l of fs.readdirSync(loaded)) console.log('4242\\t0\\t' + l); }
else if (a[0] === 'print') process.exit(fs.existsSync(path.join(loaded, a[1].split('/').pop())) ? 0 : 113);
else if (a[0] === 'bootout') {
  const l = a[1].split('/').pop(); log('launchctl bootout ' + l);
  if (!fs.existsSync(path.join(loaded, l))) process.exit(3);
  fs.rmSync(path.join(loaded, l));
} else if (a[0] === 'bootstrap') {
  const t = fs.readFileSync(a[2], 'utf8'); const l = t.match(/<key>Label<\\/key>\\s*<string>([^<]+)/)[1];
  const args = [...t.match(/<key>ProgramArguments<\\/key>\\s*<array>([\\s\\S]*?)<\\/array>/)[1].matchAll(/<string>([^<]*)<\\/string>/g)].map(m => m[1]);
  log('launchctl bootstrap ' + l); fs.writeFileSync(path.join(loaded, l), '');
  start(args.at(-1), path.join(D, 'hc', args.at(-1) + '-proxy'));
} else process.exit(2);
`;
const FAKE_HC = `#!/usr/bin/env node
${COMMON}
const a = process.argv.slice(2); const file = path.join(D, 'hc', a[1] ?? '');
if (a[0] === 'get') { const pid = pidIn(file); if (!pid) process.exit(3); console.log(JSON.stringify({ name: a[1], state: 'live', pid, foreground: { pid } })); }
else if (a[0] === 'kill') { log('hc kill ' + a[1]); kill(file); }
else if (a[0] !== 'rm') process.exit(2);
`;
const FAKE_SYSTEMCTL = `#!/usr/bin/env node
${COMMON}
const a = process.argv.slice(2).filter(x => x !== '--user' && x !== '--quiet');
const now = a.includes('--now'); const [verb] = a; const unit = a.filter(x => x !== '--now').at(-1);
const active = path.join(D, 'active', unit); const enabled = path.join(D, 'enabled', unit);
if (verb === 'is-active') process.exit(pidIn(active) ? 0 : 3);
if (verb === 'is-enabled') process.exit(fs.existsSync(enabled) ? 0 : 1);
if (verb === 'show') { console.log(pidIn(active) ?? 0); process.exit(0); }
log('systemctl --user ' + process.argv.slice(3).join(' '));
if (verb === 'stop') kill(active);
else if (verb === 'disable') { fs.rmSync(enabled, { force: true }); if (now) kill(active); }
else if (verb === 'enable') {
  fs.mkdirSync(path.dirname(enabled), { recursive: true }); fs.writeFileSync(enabled, '');
  if (now) start(unit, active);
} else if (verb !== 'daemon-reload') process.exit(2);
`;
// What `teambuild status --json` says: the config's accounts, and whether its server runs.
const FAKE_STATUS = `
const fs = require('fs'); const cfgPath = process.env.TEAMCLAUDE_CONFIG;
const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
let pid = null; try { pid = JSON.parse(fs.readFileSync(cfgPath.replace(/\\.json$/, '.server.json'), 'utf8')).pid; process.kill(pid, 0); } catch { pid = null; }
console.log(JSON.stringify({ ok: true, running: Boolean(pid), port: cfg.proxy.port, pid, accounts: cfg.accounts.map(a => ({ name: a.name })) }));
`;

const worlds = [];
after(() => {
  for (const w of worlds) {
    for (const dir of ['hc', 'active']) {
      for (const f of existsSync(join(w.fake, dir)) ? readdirSync(join(w.fake, dir)) : []) {
        try { process.kill(Number(readFileSync(join(w.fake, dir, f), 'utf8')), 'SIGKILL'); } catch { /* gone */ }
      }
    }
  }
});

const freePort = () => new Promise(resolve => {
  const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => resolve(port)); });
});

const wrapperText = (home, statusJs) => `#!/bin/sh
# Cursor pool (:3460). Own install (${home}/.local/share/teamcursor-global), cineraria01/teamproxy fork.
PKG=${home}/.local/share/teamcursor-global/lib/node_modules/teamcodex
exec env -u TEAMCLAUDE_SESSION_SUPERVISED TEAMCLAUDE_PROVIDER=cursor TEAMCLAUDE_CONFIG=${home}/.config/teamcursor.json TEAMCURSOR_CURSOR_BIN=${home}/.local/bin/cursor-agent '${process.execPath}' '${statusJs}' "$@"
`;
const plistText = home => `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>KeepAlive</key>
	<true/>
	<key>Label</key>
	<string>com.tester.teamcursor</string>
	<key>ProgramArguments</key>
	<array>
		<string>${home}/.local/bin/teamproxy-hc-server</string>
		<string>teamcursor</string>
	</array>
	<key>StandardOutPath</key>
	<string>${home}/.local/state/teamcursor/server.log</string>
</dict>
</plist>
`;
const unitText = `[Unit]
Description=TeamCursor account proxy (Cursor, teamproxy)

[Service]
Type=simple
ExecStart=%h/.local/bin/teamcursor server
Restart=always

[Install]
WantedBy=default.target
`;

/** A machine with the Cursor pool installed by hand under the old names, its supervisor running. */
async function makeWorld(platform, { statusLine = 'ours' } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'tp-rename-'));
  const home = join(root, 'home');
  const fake = join(root, 'fake');
  const bin = join(root, 'bin');
  for (const d of [join(home, '.config'), join(home, '.local', 'bin'), join(home, '.local', 'state', 'teamcursor'), join(home, '.cursor'), fake, bin]) mkdirSync(d, { recursive: true });
  for (const [name, body] of [['launchctl', FAKE_LAUNCHCTL], ['hc', FAKE_HC], ['systemctl', FAKE_SYSTEMCTL]]) {
    writeFileSync(join(bin, name), body);
    chmodSync(join(bin, name), 0o755);
  }
  writeFileSync(join(fake, 'server.js'), FAKE_SERVER);
  writeFileSync(join(fake, 'status.js'), FAKE_STATUS);
  const port = await freePort();
  const config = join(home, '.config', 'teamcursor.json');
  writeFileSync(config, JSON.stringify({ provider: 'cursor', proxy: { port, apiKey: 'test-key-not-secret' }, accounts: [{ name: 'cursor-1' }, { name: 'cursor-2' }] }), { mode: 0o600 });
  writeFileSync(`${config.slice(0, -5)}.quota.json`, '{}');
  writeFileSync(`${config.slice(0, -5)}.events.log`, 'line\n');
  mkdirSync(`${config.slice(0, -5)}.openai/home`, { recursive: true }); // the OpenAI lane's HOME (src/server.js)
  writeFileSync(join(home, '.local', 'state', 'teamcursor', 'server.log'), 'old log\n');
  // The wrapper's install (PKG), already updated to code that knows the old names (src/config.js OLD_POOL_NAMES).
  const pkgConfig = join(home, '.local/share/teamcursor-global/lib/node_modules/teamcodex/src/config.js');
  mkdirSync(join(pkgConfig, '..'), { recursive: true });
  writeFileSync(pkgConfig, "export const OLD_POOL_NAMES = Object.freeze({ teambuild: 'teamcursor' });\n");
  const wrapper = join(home, '.local', 'bin', 'teamcursor');
  writeFileSync(wrapper, wrapperText(home, join(fake, 'status.js')), { mode: 0o755 });
  // cursor-agent's settings: our status line (with its install record) or someone else's.
  const ours = `${process.execPath} ${STATUSLINE} --pool cursor --config ${config}`;
  const cli = join(home, '.cursor', 'cli-config.json');
  writeFileSync(cli, `{\n  "version": 1,\n  "statusLine": {"type": "command", "command": ${JSON.stringify(statusLine === 'ours' ? ours : 'my-own-line.sh')}},\n  "editor": {"vimMode": false}\n}\n`);
  if (statusLine === 'ours') writeFileSync(`${config}.statusline.json`, JSON.stringify({ file: cli, command: ours, previous: null }));
  const w = { root, home, fake, bin, port, config, wrapper, cli, platform, pkgConfig };
  if (platform === 'darwin') {
    const agents = join(home, 'Library', 'LaunchAgents');
    mkdirSync(agents, { recursive: true });
    w.plist = join(agents, 'com.tester.teamcursor.plist');
    writeFileSync(w.plist, plistText(home), { mode: 0o600 });
    tool(w, 'launchctl', ['bootstrap', 'gui/501', w.plist]);
  } else {
    const units = join(home, '.config', 'systemd', 'user');
    mkdirSync(units, { recursive: true });
    w.unit = join(units, 'teamcursor.service');
    writeFileSync(w.unit, unitText);
    tool(w, 'systemctl', ['--user', 'enable', '--now', 'teamcursor']);
  }
  writeFileSync(join(fake, 'log'), '');
  await until(() => up(port), 'the old supervisor\'s server');
  worlds.push(w);
  return w;
}

function envFor(w, extra = {}) {
  const env = { ...process.env, HOME: w.home, PATH: `${w.bin}:${process.env.PATH}`, FAKE_DIR: w.fake, TEAMPROXY_APP_PLATFORM: w.platform, ...extra };
  for (const k of ['XDG_CONFIG_HOME', 'CURSOR_CONFIG_DIR', 'TEAMCLAUDE_PROVIDER', 'TEAMCLAUDE_CONFIG', 'TEAMCLAUDE_SESSION_SUPERVISED']) if (!(k in extra)) delete env[k];
  return env;
}
const tool = (w, name, args) => assert.equal(spawnSync(join(w.bin, name), args, { env: envFor(w) }).status, 0, `${name} ${args.join(' ')}`);
const script = (w, args = [], extra = {}) => {
  const r = spawnSync(process.execPath, [SCRIPT, ...args], { env: envFor(w, extra), encoding: 'utf8', timeout: 120_000 });
  return { status: r.status, out: r.stdout + r.stderr };
};
const up = async port => {
  try { return (await fetch(`http://127.0.0.1:${port}/teamclaude/status`, { signal: AbortSignal.timeout(1000) })).ok; } catch { return false; }
};
async function until(check, what) {
  for (let i = 0; i < 100; i++) {
    if (await check()) return;
    await new Promise(r => setTimeout(r, 100));
  }
  assert.fail(`timed out: ${what}`);
}
const fakeLog = w => readFileSync(join(w.fake, 'log'), 'utf8');
/** Every file under HOME with its bytes (and mode), to prove a run changed nothing. */
function snapshot(dir, out = {}) {
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    const st = statSync(p);
    if (st.isDirectory()) { out[p] = 'dir'; snapshot(p, out); } else if (!name.endsWith('.server.json')) out[p] = `${(st.mode & 0o777).toString(8)} ${readFileSync(p, 'utf8')}`;
  }
  return out;
}

test('macOS: moves config, files beside it, wrapper, launchd job and log folder; teamcursor stays as an alias; a second run is a no-op', async () => {
  const w = await makeWorld('darwin');
  const r = script(w);
  assert.equal(r.status, 0, r.out);
  const cfg = join(w.home, '.config');
  assert.deepEqual(readdirSync(cfg).filter(n => n.startsWith('team')).sort(),
    ['teambuild.events.log', 'teambuild.json', 'teambuild.json.statusline.json', 'teambuild.openai', 'teambuild.quota.json', 'teambuild.server.json']);
  assert.equal(statSync(join(cfg, 'teambuild.json')).mode & 0o777, 0o600);
  // The new wrapper is the old one with the config path renamed; the install folder and the binary variable stay.
  const wrapper = readFileSync(join(w.home, '.local/bin/teambuild'), 'utf8');
  assert.match(wrapper, /TEAMCLAUDE_CONFIG=\S+\/\.config\/teambuild\.json /);
  assert.match(wrapper, /\.local\/share\/teamcursor-global\/lib/);
  assert.match(wrapper, /TEAMCURSOR_CURSOR_BIN=/);
  assert.equal(readFileSync(w.wrapper, 'utf8').split('\n').at(-2), `exec '${join(w.home, '.local/bin/teambuild')}' "$@"`);
  // launchd: the same plist under the new label, pool argument and log folder; the old one out of LaunchAgents.
  const plist = readFileSync(join(w.home, 'Library/LaunchAgents/com.tester.teambuild.plist'), 'utf8');
  assert.match(plist, /<string>com\.tester\.teambuild<\/string>/);
  assert.match(plist, /<string>teambuild<\/string>\n\t<\/array>/);
  assert.match(plist, /\.local\/state\/teambuild\/server\.log/);
  assert.equal(existsSync(w.plist), false);
  assert.equal(readFileSync(join(w.home, '.local/state/teambuild/server.log'), 'utf8'), 'old log\n');
  assert.match(fakeLog(w), /launchctl bootout com\.tester\.teamcursor\nhc kill teamcursor-proxy\nlaunchctl bootstrap com\.tester\.teambuild\n/);
  assert.ok(await up(w.port), 'the pool answers on its port under the new supervisor');
  assert.match(r.out, /8\. 확인: teambuild running, 포트 \d+, 계정 2개 같음, 감독 launchd com\.tester\.teambuild/);
  // cursor-agent's status line: only --config changed, a backup beside it, every other member kept.
  const cli = JSON.parse(readFileSync(w.cli, 'utf8'));
  assert.equal(cli.statusLine.command, `${process.execPath} ${STATUSLINE} --pool cursor --config ${join(cfg, 'teambuild.json')}`);
  assert.deepEqual(cli.editor, { vimMode: false });
  assert.equal(readdirSync(join(w.home, '.cursor')).filter(n => n.startsWith('cli-config.json.bak-teamproxy-')).length, 1);
  const journal = readdirSync(join(w.home, '.local/state/teamproxy-rename'));
  assert.equal(journal.length, 1);
  assert.ok(JSON.parse(readFileSync(join(w.home, '.local/state/teamproxy-rename', journal[0], 'undo.json'), 'utf8')).length > 5);

  const before = snapshot(w.home);
  const again = script(w);
  assert.equal(again.status, 0, again.out);
  assert.match(again.out, /이미 옮김/);
  assert.deepEqual(snapshot(w.home), before, 'the second run changes nothing');
});

test('--dry-run reads the real layout, prints every step and changes nothing', async () => {
  const w = await makeWorld('darwin');
  const before = snapshot(w.home);
  const r = script(w, ['--dry-run']);
  assert.equal(r.status, 0, r.out);
  for (const step of ['2. 요청 비우기', '3. 옛 감독 정지: launchctl bootout', '4. 이름 바꾸기', '5. 새 래퍼', '6. 새 감독', '7. 시작', '8. 확인', '9. ']) {
    assert.ok(r.out.includes(`(dry-run) ${step}`), `${step}\n${r.out}`);
  }
  assert.match(r.out, /아무것도 바꾸지 않았습니다/);
  assert.deepEqual(snapshot(w.home), before);
  assert.equal(fakeLog(w), '', 'no supervisor command ran');
  assert.ok(await up(w.port));
});

test('a new supervisor that never starts a server: everything is put back and the old one runs again', async () => {
  const w = await makeWorld('darwin');
  const before = snapshot(w.home);
  const r = script(w, [], { FAKE_START_FAIL: 'teambuild', TEAMPROXY_RENAME_START_MS: '1500' });
  assert.equal(r.status, 1, r.out);
  assert.match(r.out, /실패: 새 감독이 1\.5초 안에/);
  assert.match(r.out, /되돌립니다/);
  assert.match(fakeLog(w), /launchctl bootstrap com\.tester\.teambuild\nlaunchctl bootout com\.tester\.teambuild\n(hc kill teambuild-proxy\n)?launchctl bootstrap com\.tester\.teamcursor\n/);
  await until(() => up(w.port), 'the old supervisor\'s server again');
  const after_ = snapshot(w.home);
  // Only the journal of the failed run is new.
  for (const p of Object.keys(after_)) if (p.includes('teamproxy-rename')) delete after_[p];
  assert.deepEqual(after_, before);
});

test('Linux: the systemd unit moves to teambuild.service; someone else\'s cursor status line is left byte for byte', async () => {
  const w = await makeWorld('linux', { statusLine: 'theirs' });
  const cliBefore = readFileSync(w.cli, 'utf8');
  const r = script(w);
  assert.equal(r.status, 0, r.out);
  const unit = readFileSync(join(w.home, '.config/systemd/user/teambuild.service'), 'utf8');
  assert.match(unit, /^Description=TeamBuild account proxy/m);
  assert.match(unit, /^ExecStart=%h\/\.local\/bin\/teambuild server$/m);
  assert.equal(existsSync(w.unit), false);
  assert.match(fakeLog(w), /systemctl --user stop teamcursor\nsystemctl --user disable teamcursor\nsystemctl --user daemon-reload\nsystemctl --user enable --now teambuild\n/);
  assert.match(r.out, /감독 systemd user unit teambuild/);
  assert.ok(await up(w.port));
  assert.equal(readFileSync(w.cli, 'utf8'), cliBefore);
  assert.match(r.out, /우리 상태 줄이 아니거나 없음 — 그대로 둠/);
  assert.equal(readdirSync(join(w.home, '.cursor')).length, 1, 'no backup either');
});

// The wrong order: moving before the install is updated would leave the old code's supervisorOf blind to a
// teambuild.json supervisor (restart/run would start a server beside launchd), so the script stops first.
test('an install still on the old code (no OLD_POOL_NAMES): stops, says to update first, changes nothing', async () => {
  const w = await makeWorld('darwin');
  writeFileSync(w.pkgConfig, "export function getConfigPath() { return 'teamcursor.json'; }\n");
  const before = snapshot(w.home);
  const r = script(w);
  assert.equal(r.status, 1, r.out);
  assert.match(r.out, /멈춤: 설치본 ~\/\.local\/share\/teamcursor-global\/lib\/node_modules\/teamcodex이 아직 옛 코드입니다 — 먼저 teamcursor update --all/);
  assert.deepEqual(snapshot(w.home), before);
  assert.equal(fakeLog(w), '', 'no supervisor command ran');
  assert.equal(script(w, ['--dry-run']).status, 1, 'the dry run says so too');
});

test('an app-mode install (selvi) is not moved', async () => {
  const w = await makeWorld('darwin');
  writeFileSync(w.wrapper, '#!/bin/sh\n# teamproxy-app (teambuild, pool cursor); removed by install-app.mjs --uninstall\nexec true\n');
  const before = snapshot(w.home);
  const r = script(w);
  assert.equal(r.status, 0, r.out);
  assert.match(r.out, /앱 모드 설치본/);
  assert.deepEqual(snapshot(w.home), before);
  assert.equal(fakeLog(w), '');
});
