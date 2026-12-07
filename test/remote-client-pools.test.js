// Remote pool client mode for the Codex, agy and grok pools (`teamcodex|teamagy|teamgrok remote use`): the same
// remote surface as Claude's (test/remote-client.test.js), plus `run` through the session-only loopback relay
// (startRemoteRelay) that keeps the remote token out of the CLI's environment and argv. Cursor (teambuild) stays
// refused. A fake remote on loopback, temp HOME/config, fake CLIs; no real network.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { once } from 'node:events';
import { execFile } from 'node:child_process';
import { chmod, mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { formatRemoteStatus, remoteUseCommand, startRemoteRelay } from '../src/remote-client.js';
import { CLOSED_PORT } from './helpers/ports.js';

const index = fileURLToPath(new URL('../src/index.js', import.meta.url));
const fakeSchtasks = fileURLToPath(new URL('./helpers/fake-schtasks.mjs', import.meta.url));
const TOKEN = 'rt-pools-0123456789abcdefghijklmnopqrstuvwxyzAB';
const WIN = process.platform === 'win32';
const POOLS = {
  codex: { cli: 'teamcodex', file: 'teamcodex.json', other: 'claude', port: 8457 },
  agy: { cli: 'teamagy', file: 'teamagy.json', other: 'codex', port: 8458 },
  grok: { cli: 'teamgrok', file: 'teamgrok.json', other: 'agy', port: 8459 },
};

const statusFor = pool => ({
  pool,
  version: 'abc12345',
  accounts: [
    { n: 1, name: `${pool}-main`, enabled: true, active: true, priority: null, state: 'busy',
      session: { pct: 20, resetsAt: null }, weekly: pool === 'grok' ? null : { pct: 45, resetsAt: null },
      fable: null, thirdParty: pool === 'agy' ? { pct: 61, resetsAt: null } : null, stale: false },
    { n: 2, name: `${pool}-spare`, enabled: false, active: false, priority: 1, state: 'off',
      session: null, weekly: null, fable: null, thirdParty: null, stale: false },
  ],
  requests: { active: 1 },
});

// The remote: the teamproxy surface, and every other path answers like an upstream with a streamed SSE reply.
async function fakeRemote(status) {
  const seen = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', c => { body += c; });
    req.on('end', () => {
      seen.push({ method: req.method, url: req.url, headers: req.headers, body });
      const send = (code, payload) => {
        res.writeHead(code, { 'content-type': 'application/json' });
        res.end(JSON.stringify(payload));
      };
      if (req.headers['x-api-key'] !== TOKEN) return send(401, { type: 'error', error: { message: 'Invalid remote token' } });
      if (req.method === 'GET' && req.url === '/teamproxy/status') return send(200, status);
      if (req.method === 'POST' && req.url === '/teamproxy/reload') return send(200, { targets: 2, measured: 1, total: 2 });
      if (req.method === 'POST' && req.url === '/teamproxy/use/auto') return send(200, { released: status.accounts[0].name, current: status.accounts[0].name });
      const m = /^\/teamproxy\/accounts\/(\d+)\/(enable|disable|priority|use)$/.exec(req.url);
      if (req.method === 'POST' && m) {
        const a = status.accounts[Number(m[1]) - 1];
        const parsed = JSON.parse(body || '{}');
        return send(200, { ok: true, n: a.n, name: a.name, enabled: m[2] !== 'disable', manual: m[2] === 'use',
          priority: m[2] === 'priority' ? parsed.priority : a.priority, tiedWith: [] });
      }
      if (req.url.startsWith('/teamproxy/')) return send(404, { type: 'error', error: { message: 'unknown' } });
      // An upstream-like streamed answer: two SSE events with a pause between them.
      res.writeHead(200, { 'content-type': 'text/event-stream', 'x-upstream': 'yes' });
      res.write('event: one\ndata: {"n":1}\n\n');
      setTimeout(() => res.end('event: two\ndata: {"n":2}\n\n'), 50);
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return { url: `http://127.0.0.1:${server.address().port}`, seen, close: () => new Promise(r => { server.closeAllConnections(); server.close(r); }) };
}

async function sandbox(pool, config = null) {
  const home = await mkdtemp(join(tmpdir(), `tp-remote-${pool}-`));
  const configPath = join(home, POOLS[pool]?.file ?? 'teambuild.json');
  if (config) await writeFile(configPath, JSON.stringify(config));
  const env = {
    PATH: process.env.PATH, HOME: home, USERPROFILE: home, TEAMCLAUDE_CONFIG: configPath,
    // `remote status` asks tailscale: none here, whatever this machine has.
    TEAMPROXY_TAILSCALE_BIN: join(home, 'no-tailscale'),
    ...(WIN ? { SystemRoot: process.env.SystemRoot, TEMP: process.env.TEMP, TMP: process.env.TMP } : {}),
  };
  return { home, configPath, env, cleanup: () => rm(home, { recursive: true, force: true }) };
}

function cli(pool, argv, env, input = '') {
  return new Promise(resolve => {
    const child = execFile(process.execPath, [index, pool, ...argv], { env, encoding: 'utf8', timeout: 20_000 },
      (err, stdout, stderr) => resolve({ code: err ? (err.code ?? 1) : 0, stdout, stderr }));
    child.stdin.end(input);
  });
}

const noToken = (r, label) => {
  for (const text of [r.stdout, r.stderr]) {
    assert.ok(!text.includes(TOKEN) && !text.includes(TOKEN.slice(-20)), `${label}: token printed`);
  }
};

// ── remote use / commands ───────────────────────────────────

for (const [pool, meta] of Object.entries(POOLS)) {
  test(`${meta.cli} remote use: wrong pool and local accounts refused, saved 0600 with provider, --off removes it`, async () => {
    const remote = await fakeRemote(statusFor(pool));
    const wrong = await fakeRemote(statusFor(meta.other));
    const withAccounts = await sandbox(pool, { provider: pool, proxy: { port: 3999 }, accounts: [{ name: 'a', type: 'oauth' }] });
    const box = await sandbox(pool);
    try {
      const local = await cli(pool, ['remote', 'use', remote.url], withAccounts.env, TOKEN);
      assert.equal(local.code, 1);
      assert.match(local.stderr, /로컬 계정 1개/);
      const mismatch = await cli(pool, ['remote', 'use', wrong.url], box.env, TOKEN);
      assert.equal(mismatch.code, 1);
      assert.match(mismatch.stderr, new RegExp(`${meta.other} 풀입니다.*:${meta.port}`));
      await assert.rejects(readFile(box.configPath, 'utf8'), 'nothing saved');

      const ok = await cli(pool, ['remote', 'use', remote.url], box.env, `${TOKEN}\n`);
      assert.equal(ok.code, 0, ok.stderr);
      assert.match(ok.stdout, new RegExp(`계정 2개[\\s\\S]*${meta.cli}가 원격 풀로`));
      const saved = JSON.parse(await readFile(box.configPath, 'utf8'));
      assert.deepEqual(saved.client, { url: remote.url, token: TOKEN });
      assert.equal(saved.provider, pool);
      if (!WIN) assert.equal((await stat(box.configPath)).mode & 0o777, 0o600);

      const shown = await cli(pool, ['remote', 'use'], box.env);
      assert.match(shown.stdout, /클라이언트 모드: http:\/\/127\.0\.0\.1:\d+ \(토큰 있음/);
      for (const r of [local, mismatch, ok, shown]) noToken(r, 'remote use');

      const off = await cli(pool, ['remote', 'use', '--off'], box.env);
      assert.equal(off.code, 0, off.stderr);
      const after = JSON.parse(await readFile(box.configPath, 'utf8'));
      assert.equal(after.client, undefined);
      assert.equal(after.provider, pool);
    } finally {
      await remote.close();
      await wrong.close();
      await withAccounts.cleanup();
      await box.cleanup();
    }
  });

  test(`${meta.cli} client mode: status columns, --json, reload, account actions go to the remote; pool-machine commands refused`, async () => {
    const remote = await fakeRemote(statusFor(pool));
    const box = await sandbox(pool, { provider: pool, accounts: [], client: { url: remote.url, token: TOKEN } });
    try {
      const status = await cli(pool, ['status'], box.env);
      assert.equal(status.code, 0, status.stderr);
      const head = status.stdout.split('\n')[1];
      const expected = { codex: /주간\s+5시간\s+우선/, agy: /주간\s+5시간\s+3p\s+우선/, grok: /이름\s+상태\s+RL\s+우선/ }[pool];
      assert.match(head, expected);
      assert.doesNotMatch(head, /Fable/);
      if (pool === 'agy') assert.match(status.stdout, /61%/);

      const json = JSON.parse((await cli(pool, ['status', '--json'], box.env)).stdout);
      assert.equal(json.ok, true);
      assert.equal(json.pool, pool);
      assert.equal(json.remote, remote.url);
      const accounts = JSON.parse((await cli(pool, ['accounts', '--json'], box.env)).stdout);
      assert.deepEqual(accounts.accounts.map(a => a.name), [`${pool}-main`, `${pool}-spare`]);

      const reload = await cli(pool, ['reload'], box.env);
      assert.match(reload.stdout, /1\/2 계정/);
      const disable = await cli(pool, ['disable', '1'], box.env);
      assert.match(disable.stdout, new RegExp(`1\\. ${pool}-main 끔`));
      const enable = await cli(pool, ['enable', `${pool}-spare`], box.env);
      assert.match(enable.stdout, /2\. .*켬/);
      const priority = await cli(pool, ['priority', '1', '3'], box.env);
      assert.match(priority.stdout, /우선 3/);
      const use = await cli(pool, ['use', '1'], box.env);
      assert.match(use.stdout, new RegExp(`지금 1\\. ${pool}-main 사용[\\s\\S]*${meta.cli} use auto`));
      const auto = await cli(pool, ['use', 'auto'], box.env);
      assert.equal(auto.code, 0);
      const usage = await cli(pool, ['priority', '1'], box.env);
      assert.match(usage.stderr, new RegExp(`사용법: ${meta.cli} priority`));
      const posted = remote.seen.filter(r => r.method === 'POST').map(r => r.url);
      assert.deepEqual(posted, ['/teamproxy/reload', '/teamproxy/accounts/1/disable', '/teamproxy/accounts/2/enable',
        '/teamproxy/accounts/1/priority', '/teamproxy/accounts/1/use', '/teamproxy/use/auto']);
      assert.ok(remote.seen.every(r => r.headers['x-api-key'] === TOKEN));

      const before = remote.seen.length;
      // `update` is not refused: it updates this machine's install (see test/update.test.js).
      for (const cmd of [['login'], ['server'], ['stop'], ['import'], ['remove', 'x']]) {
        const r = await cli(pool, cmd, box.env);
        assert.equal(r.code, 1, cmd.join(' '));
        assert.match(r.stderr, new RegExp(`${meta.cli} ${cmd[0]}: 이 기계는 원격 풀 클라이언트`));
        assert.match(r.stderr, new RegExp(`클라이언트 모드 끄기: ${meta.cli} remote use --off`));
        noToken(r, cmd.join(' '));
      }
      assert.equal(remote.seen.length, before, 'refused commands reach nothing');
      for (const r of [status, reload, disable, enable, priority, use, auto, usage]) noToken(r, 'client command');
      assert.deepEqual((await readdir(box.home)).filter(f => f.includes('server')), [], 'no local server state');
    } finally {
      await remote.close();
      await box.cleanup();
    }
  });
}

test('remote use refuses while a supervisor or server runs this pool (client mode would restart it forever); nothing saved', async () => {
  const remote = await fakeRemote(statusFor('codex'));
  const said = [];
  let updated = false;
  const code = await remoteUseCommand([remote.url], {
    config: null, configPath: '/x/teamcodex.json', pool: 'codex', update: async () => { updated = true; },
    out: l => said.push(l), err: l => said.push(l), stdin: null,
    localServer: async () => ({ label: 'launchd com.example.teamcodex', off: 'launchctl bootout gui/501/com.example.teamcodex' }),
  });
  assert.equal(code, 1);
  assert.equal(updated, false);
  assert.match(said.join('\n'), /launchd com\.example\.teamcodex이\(가\) teamcodex 서버를 돌립니다[\s\S]*먼저 내리세요: launchctl bootout/);
  assert.equal(remote.seen.length, 0, 'no token read, no remote call');
  await remote.close();

});

// The real check (src/platform.js poolService) with fake supervisor tools: refused with an off line, and once that
// line is followed (and a login/reboot passes), `remote use` goes through.
const offLine = stderr => stderr.match(/먼저 내리세요: (.+?)\s{3}/)?.[1];

test('Windows: a teamcodex task refuses remote use; after the printed schtasks /Disable it goes through', async () => {
  const remote = await fakeRemote(statusFor('codex'));
  const box = await sandbox('codex');
  try {
    const fake = join(box.home, 'schtasks');
    await mkdir(join(fake, 'tasks'), { recursive: true });
    // A task as install-win.mjs writes it (UTF-16 with BOM): the logon trigger's Enabled comes first, Settings' later.
    const xml = '<Task><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>'
      + '<Settings><IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd></IdleSettings><Enabled>true</Enabled></Settings></Task>';
    await writeFile(join(fake, 'tasks', 'teamcodex.xml'), Buffer.concat([Buffer.from([0xff, 0xfe]), Buffer.from(xml, 'utf16le')]));
    const configPath = join(box.home, '.config', 'teamcodex.json');
    const env = { ...box.env, TEAMCLAUDE_CONFIG: configPath, NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT,
      TEAMPROXY_APP_PLATFORM: 'win32', TEAMPROXY_WIN_SCHTASKS: fakeSchtasks, FAKE_SCHTASKS_DIR: fake };
    const r = await cli('codex', ['remote', 'use', remote.url], env, TOKEN);
    assert.equal(r.code, 1, r.stderr);
    assert.match(r.stderr, /예약 작업 teamcodex이\(가\)/);
    const off = offLine(r.stderr);
    assert.equal(off, 'schtasks /Change /TN teamcodex /Disable');
    await assert.rejects(readFile(configPath, 'utf8'));
    noToken(r, 'supervised');

    // Follow the line (the fake keeps the task, as Task Scheduler does: /Query still finds it).
    const [, ...offArgs] = off.split(' ');
    await new Promise(resolve => execFile(process.execPath, [fakeSchtasks, ...offArgs], { env }, resolve));
    assert.match((await readFile(join(fake, 'tasks', 'teamcodex.xml'))).subarray(2).toString('utf16le'),
      /<LogonTrigger><Enabled>true<\/Enabled>[\s\S]*<Settings>[\s\S]*<Enabled>false<\/Enabled>/);
    const again = await cli('codex', ['remote', 'use', remote.url], env, TOKEN);
    assert.equal(again.code, 0, again.stderr);
    assert.equal(JSON.parse(await readFile(configPath, 'utf8')).client.url, remote.url);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('macOS: a launchd job refuses remote use; the printed line turns it off for good (survives a login)', { skip: WIN }, async () => {
  const remote = await fakeRemote(statusFor('codex'));
  const box = await sandbox('codex');
  try {
    const bin = join(box.home, 'bin');
    await mkdir(bin);
    // launchctl: the job is listed until booted out; a login (rm booted-out) loads it again unless it was disabled.
    await writeFile(join(bin, 'launchctl'), `#!/bin/sh
case "$1" in
  list) echo "PID	Status	Label"; [ -f "$FAKE_DIR/booted-out" ] || [ -f "$FAKE_DIR/disabled" ] || echo "-	0	com.example.teamcodex" ;;
  bootout) touch "$FAKE_DIR/booted-out" ;;
  disable) touch "$FAKE_DIR/disabled" ;;
esac
`);
    await chmod(join(bin, 'launchctl'), 0o755);
    const configPath = join(box.home, '.config', 'teamcodex.json');
    const env = { ...box.env, PATH: `${bin}:${box.env.PATH}`, TEAMCLAUDE_CONFIG: configPath, FAKE_DIR: box.home,
      NODE_TEST_CONTEXT: process.env.NODE_TEST_CONTEXT, TEAMPROXY_APP_PLATFORM: 'darwin' };
    const r = await cli('codex', ['remote', 'use', remote.url], env, TOKEN);
    assert.equal(r.code, 1, r.stderr);
    const off = offLine(r.stderr);
    assert.match(off, /^launchctl bootout gui\/\d+\/com\.example\.teamcodex && launchctl disable gui\/\d+\/com\.example\.teamcodex$/);
    await new Promise(resolve => execFile('/bin/sh', ['-c', off], { env }, resolve));
    await rm(join(box.home, 'booted-out')); // a login: the plist loads again, unless disabled
    const again = await cli('codex', ['remote', 'use', remote.url], env, TOKEN);
    assert.equal(again.code, 0, again.stderr);
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('teamclaude codex … (the Claude config, whose client is a Claude pool) is not codex client mode', async () => {
  const remote = await fakeRemote(statusFor('claude'));
  const box = await sandbox('codex', { proxy: { port: CLOSED_PORT }, accounts: [], client: { url: remote.url, token: TOKEN } });
  try {
    const r = await cli('codex', ['status'], box.env);
    assert.doesNotMatch(r.stdout, /원격 풀/);
    assert.equal(remote.seen.length, 0);
    noToken(r, 'claude config under codex');
  } finally {
    await remote.close();
    await box.cleanup();
  }
});

test('teambuild (Cursor): remote use is refused (h2c); remote status names :8460, never :undefined', async () => {
  const box = await sandbox('cursor');
  try {
    const use = await cli('cursor', ['remote', 'use', 'https://pool.example.ts.net:8460'], box.env, TOKEN);
    assert.equal(use.code, 1);
    assert.match(use.stderr, /teambuild remote use: .*h2c/);
    const status = await cli('cursor', ['remote', 'status'], box.env);
    assert.match(status.stdout, /ts\.net:8460/);
    assert.doesNotMatch(status.stdout + status.stderr, /undefined/);
  } finally {
    await box.cleanup();
  }
});

test('formatRemoteStatus: Claude keeps its nine columns; codex, agy and grok get their own', () => {
  const head = pool => formatRemoteStatus(statusFor(pool), 'u').split('\n')[1].split(/\s{2,}/).filter(Boolean);
  assert.deepEqual(head('claude'), ['#', '이름', '상태', '주간', 'Fable', '5시간', '우선']);
  assert.deepEqual(formatRemoteStatus({ ...statusFor('claude'), pool: undefined }, 'u').split('\n')[1],
    formatRemoteStatus(statusFor('claude'), 'u').split('\n')[1]);
  assert.deepEqual(head('codex'), ['#', '이름', '상태', '주간', '5시간', '우선']);
  assert.deepEqual(head('agy'), ['#', '이름', '상태', '주간', '5시간', '3p', '우선']);
  assert.deepEqual(head('grok'), ['#', '이름', '상태', 'RL', '우선']);
});

// ── the relay ───────────────────────────────────────────────

test('startRemoteRelay: adds the token, drops client credentials and hop-by-hop headers, streams; 502 without the token', async () => {
  const remote = await fakeRemote(statusFor('codex'));
  const relay = await startRemoteRelay({ url: remote.url, token: TOKEN }, 'codex');
  try {
    // http.request, not fetch: fetch will not send a Connection header naming another header.
    const req = http.request(`${relay.url}/codex/responses?x=1`, {
      method: 'POST',
      headers: { authorization: 'Bearer local-secret', 'x-api-key': 'local-key', 'x-openai-internal-codex-actor-authorization': 'teamcodex',
        'user-agent': 'fake/1', 'x-drop-me': 'gone', connection: 'x-drop-me', 'content-type': 'application/json' },
    });
    req.end('{"hello":1}');
    const [res] = await once(req, 'response');
    assert.equal(res.statusCode, 200);
    assert.equal(res.headers['x-upstream'], 'yes');
    let text = '';
    for await (const chunk of res) text += chunk;
    assert.equal(text, 'event: one\ndata: {"n":1}\n\nevent: two\ndata: {"n":2}\n\n');
    const got = remote.seen.at(-1);
    assert.equal(got.url, '/codex/responses?x=1');
    assert.equal(got.body, '{"hello":1}');
    assert.equal(got.headers['x-api-key'], TOKEN);
    assert.equal(got.headers.authorization, undefined);
    assert.equal(got.headers['x-drop-me'], undefined);
    assert.equal(got.headers['x-openai-internal-codex-actor-authorization'], 'teamcodex');
    assert.equal(got.headers['user-agent'], 'fake/1');
    assert.equal(got.headers.host, new URL(remote.url).host);
  } finally {
    await relay.close();
    await remote.close();
  }
  // The remote unreachable: a whole JSON 502 naming only the error code.
  const down = await startRemoteRelay({ url: `http://127.0.0.1:${CLOSED_PORT}`, token: TOKEN }, 'grok');
  try {
    const res = await fetch(`${down.url}/v1/responses`, { method: 'POST', body: 'x' });
    assert.equal(res.status, 502);
    const text = await res.text();
    assert.ok(!text.includes(TOKEN));
    assert.deepEqual(JSON.parse(text).error, { type: 'remote_error', message: '원격 풀 연결 오류: ECONNREFUSED' });
    // A target that is not origin-form never leaves the relay.
    const raw = net.connect(down.port, '127.0.0.1');
    raw.end('GET //evil.example/x HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n');
    let reply = '';
    for await (const chunk of raw) reply += chunk;
    assert.match(reply, /^HTTP\/1\.1 400/);
  } finally {
    await down.close();
  }
  await assert.rejects(startRemoteRelay({ url: 'http://127.0.0.1:1', token: 'bad token' }, 'agy'), /원격 토큰이 올바르지 않습니다.*teamagy/);
});

// A stand-in CLI: finds the relay address the way the real one does, POSTs with its own local credential, reads
// the streamed answer to the end, and records what it saw. Shebang scripts: macOS/Linux only.
async function fakeCli(dir, pool) {
  const bin = join(dir, `fake-${pool}`);
  const out = join(dir, `${pool}-call.json`);
  const base = {
    codex: "(process.argv.join(' ').match(/base_url = \"([^\"]+)\"/) || [])[1]",
    agy: 'process.env.CLOUD_CODE_URL',
    grok: 'process.env.GROK_CLI_CHAT_PROXY_BASE_URL',
  }[pool];
  const path = { codex: '/responses', agy: '/v1internal:streamGenerateContent?alt=sse', grok: '/responses' }[pool];
  await writeFile(bin, `#!${process.execPath}
const base = ${base};
(async () => {
  const res = await fetch(base + ${JSON.stringify(path)}, { method: 'POST',
    headers: { authorization: 'Bearer local-secret', 'content-type': 'application/json', 'user-agent': 'fake-${pool}/1' },
    body: JSON.stringify({ model: 'm', stream: true }) });
  const text = await res.text();
  require('fs').writeFileSync(${JSON.stringify(out)}, JSON.stringify({ argv: process.argv.slice(2), env: process.env, base,
    status: res.status, type: res.headers.get('content-type'), text }));
  process.stdout.write('fake ${pool} done\\n');
  process.exit(7);
})();
`);
  await chmod(bin, 0o755);
  return { bin, read: async () => JSON.parse(await readFile(out, 'utf8')) };
}

const BIN_ENV = { codex: 'TEAMCODEX_CODEX_BIN', agy: 'TEAMAGY_AGY_BIN', grok: 'TEAMGROK_GROK_BIN' };

for (const [pool, meta] of Object.entries(POOLS)) {
  test(`${meta.cli} run in client mode: the CLI streams through the loopback relay; the token stays out of it`, { skip: WIN }, async () => {
    const remote = await fakeRemote(statusFor(pool));
    const box = await sandbox(pool, { provider: pool, accounts: [], client: { url: remote.url, token: TOKEN } });
    try {
      const fake = await fakeCli(box.home, pool);
      const env = { ...box.env, [BIN_ENV[pool]]: fake.bin, OPENAI_API_KEY: 'sk-local' };
      const r = await cli(pool, ['run', '--', '--model', 'm'], env);
      assert.equal(r.code, 7, r.stderr);
      assert.match(r.stdout, new RegExp(`fake ${pool} done`));
      noToken(r, 'run');
      const call = await fake.read();
      assert.equal(call.status, 200);
      assert.equal(call.type, 'text/event-stream');
      assert.match(call.text, /event: one[\s\S]*event: two/);
      assert.match(call.base, /^http:\/\/127\.0\.0\.1:\d+/);
      const dump = JSON.stringify({ argv: call.argv, env: call.env });
      assert.ok(!dump.includes(TOKEN) && !dump.includes(TOKEN.slice(-20)), 'token in the CLI env/argv');
      // Default yolo, then the user's own arguments.
      const yolo = { codex: '--dangerously-bypass-approvals-and-sandbox', agy: '--dangerously-skip-permissions', grok: '--always-approve' }[pool];
      assert.equal(call.argv[0] === '--no-daemon' ? call.argv[1] : call.argv[0], yolo);
      assert.deepEqual(call.argv.slice(-2), ['--model', 'm']);
      if (pool === 'codex') {
        assert.equal(call.env.OPENAI_API_KEY, undefined);
        assert.equal(call.env.TEAMCLAUDE_SESSION_SUPERVISED, '1');
        assert.match(call.env.TEAMCODEX_INVOCATION_ID, /^[0-9a-f-]{36}$/);
      } else {
        assert.equal(call.env.TEAMCLAUDE_PROVIDER, undefined);
        assert.equal(call.env.TEAMCLAUDE_CONFIG, undefined);
      }
      const got = remote.seen.find(s => !s.url.startsWith('/teamproxy/'));
      assert.equal(got.headers['x-api-key'], TOKEN);
      assert.equal(got.headers.authorization, undefined);
      assert.equal(got.headers['user-agent'], `fake-${pool}/1`);
      assert.equal(got.url, { codex: '/codex/responses', agy: '/v1internal:streamGenerateContent?alt=sse', grok: '/v1/responses' }[pool]);
      // The relay ended with the CLI.
      const port = Number(new URL(call.base).port);
      const refused = await new Promise(resolve => {
        const s = net.connect(port, '127.0.0.1');
        s.once('connect', () => { s.destroy(); resolve(false); });
        s.once('error', e => resolve(e.code === 'ECONNREFUSED'));
      });
      assert.ok(refused, 'relay port still open');
      assert.deepEqual((await readdir(box.home)).filter(f => f.includes('server')), [], 'no local server started');
    } finally {
      await remote.close();
      await box.cleanup();
    }
  });
}

test('teamcodex run in client mode: unsafe Codex arguments are refused before anything starts', { skip: WIN }, async () => {
  const box = await sandbox('codex', { provider: 'codex', accounts: [], client: { url: 'https://pool.example.ts.net:8457', token: TOKEN } });
  try {
    const r = await cli('codex', ['run', '--', '-c', 'model_provider=x'], { ...box.env, TEAMCODEX_CODEX_BIN: join(box.home, 'none') });
    assert.equal(r.code, 1);
    assert.match(r.stderr, /bypasses TeamCodex provider routing/);
    const missing = await cli('codex', ['run'], { ...box.env, TEAMCODEX_CODEX_BIN: join(box.home, 'none') });
    assert.equal(missing.code, 1);
    assert.match(missing.stderr, /none/);
    noToken(missing, 'missing codex');
  } finally {
    await box.cleanup();
  }
});
