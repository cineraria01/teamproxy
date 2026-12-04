// tp-pool-statusline: the account table in the status line of codex, agy, grok and cursor-agent outside Herdr
// (src/hud/pool-statusline.js), drawn to each CLI's line and width budget by fitPool (src/hud/render.js).
process.env.TZ = 'Asia/Seoul';

const { test } = await import('node:test');
const assert = (await import('node:assert/strict')).default;
const { spawn, spawnSync } = await import('node:child_process');
const fs = await import('node:fs');
const http = await import('node:http');
const { tmpdir } = await import('node:os');
const { delimiter, join } = await import('node:path');
const { fileURLToPath } = await import('node:url');
const { fitPool, nodeOnPath, renderPool, visibleLen } = await import('../src/hud/render.js');
const sl = await import('../src/hud/pool-statusline.js');
const { codexStatusLineArgs, codexStatusLineVersionOk, buildCodexProxyArgs } = await import('../src/codex.js');

const SCRIPT = fileURLToPath(new URL('../src/hud/pool-statusline.js', import.meta.url));
const ENTRY = fileURLToPath(new URL('../src/index.js', import.meta.url));
const scenarios = JSON.parse(fs.readFileSync(new URL('./fixtures/footer-golden/scenarios.json', import.meta.url), 'utf8'));
const NOW = scenarios.now * 1000;
const ANSI = /\x1b\[[0-9;]*m/g;
const tmp = () => fs.mkdtempSync(join(tmpdir(), 'tp-pool-sl-'));

/** A status of `count` accounts for `pool`, from the six-account golden scenario. */
function statusOf(pool, count) {
  const six = structuredClone(scenarios.status[`${pool}/six`]);
  const accounts = [];
  for (let i = 0; i < count; i++) {
    const a = structuredClone(six.accounts[i % six.accounts.length]);
    a.name = `${pool}-${i + 1}`; a.accountUuid = `uuid-${i + 1}`; a.order = i + 1;
    accounts.push(a);
  }
  return { ...six, accounts, currentAccount: accounts[0].name, currentAccountUuid: accounts[0].accountUuid };
}

// ── 1. fitPool ──

test('fitPool: 1, 6 and 12 accounts at widths 80 and 200 stay within 3, 5 and 20 lines and the width', () => {
  let checked = 0;
  for (const pool of ['codex', 'agy', 'grok', 'cursor']) {
    for (const count of [1, 6, 12]) {
      for (const width of [80, 200]) {
        for (const maxLines of [3, 5, 20]) {
          for (const color of [false, true]) {
            for (const lead of [null, 'gpt-5.5 high | Fast | ctx 63% left']) {
              const lines = fitPool(statusOf(pool, count), { pool, maxLines, width, color, now: NOW, lead });
              const where = `${pool} ${count} accounts, width ${width}, ${maxLines} lines, color ${color}, lead ${Boolean(lead)}`;
              assert.ok(lines.length >= 1 && lines.length <= maxLines, `${where}: ${lines.length} lines`);
              for (const line of lines) assert.ok(visibleLen(line) <= width, `${where}: ${visibleLen(line)} > ${width}: ${line}`);
              // grok cuts a line at 1024 characters, ANSI included.
              for (const line of lines) assert.ok(line.length <= 1024, `${where}: ${line.length} raw characters`);
              checked++;
            }
          }
        }
      }
    }
  }
  assert.equal(checked, 4 * 3 * 2 * 3 * 2 * 2);
});

test('fitPool: the full table when it fits, byte for byte renderPool', () => {
  const data = statusOf('agy', 6);
  assert.deepEqual(fitPool(data, { pool: 'agy', maxLines: 20, width: 200, now: NOW }),
    renderPool(statusOf('agy', 6), { pool: 'agy', width: 200, now: NOW }));
});

test('fitPool: compact rows keep every account the lines can hold and say how many are left out', () => {
  const lines = fitPool(statusOf('grok', 12), { pool: 'grok', maxLines: 3, width: 80, now: NOW });
  assert.equal(lines.length, 3);
  assert.match(lines[0], /^TeamGrok 12 \| FLEET RL \d+%/);
  const shown = lines.slice(1).join(' | ').split(' | ').filter(cell => /^[>* ]?\d+\./.test(cell));
  const more = Number(/\+(\d+)$/.exec(lines.at(-1))?.[1] ?? 0);
  assert.ok(more > 0);
  assert.equal(shown.length + more, 12);
  // `>` is the current account as in renderPool; the marker of a busy one is `*`.
  assert.match(lines[1], /^[>*]1\.grok-1 /);
});

test('fitPool: codex lead goes on the first line with the fleet', () => {
  const lines = fitPool(statusOf('codex', 6), { pool: 'codex', maxLines: 3, width: 120, now: NOW, lead: 'gpt-5.5 xhigh' });
  assert.equal(lines.length, 3);
  assert.match(lines[0], /^gpt-5\.5 xhigh \| TeamCodex 6 \| FLEET 5h \d+% 7d \d+%$/);
  assert.match(lines[1], /\d\.codex-\d 5h(\d+|-) 7d(\d+|-)/);
  assert.equal(lines.join('\n').replace(ANSI, ''), lines.join('\n'), 'plain text for codex');
});

test('fitPool: the manual pick keeps its tag in compact rows', () => {
  const data = { ...statusOf('cursor', 6), manualAccount: { name: 'cursor-3', n: 3 } };
  const text = fitPool(data, { pool: 'cursor', maxLines: 2, width: 200, now: NOW }).join('\n');
  assert.match(text, /3\.cursor-3[^|]* manual/);
});

// ── 2. command mode ──

/** A fake proxy answering /teamclaude/status with `data`. */
async function fakeProxy(data) {
  const server = http.createServer((req, res) => {
    if (req.url === '/teamclaude/status') { res.setHeader('content-type', 'application/json'); res.end(JSON.stringify(data)); return; }
    res.statusCode = 404; res.end();
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  return { port: server.address().port, close: () => new Promise(resolve => server.close(resolve)) };
}

/** Run the command mode as a CLI would: JSON on stdin, then time it. */
function runCommand(args, { input = '{}', env = {} } = {}) {
  return new Promise(resolve => {
    const started = process.hrtime.bigint();
    const child = spawn(process.execPath, [SCRIPT, ...args], {
      env: { PATH: process.env.PATH, HOME: process.env.HOME, ...env }, stdio: ['pipe', 'pipe', 'pipe'],
    });
    let out = ''; let err = '';
    child.stdout.on('data', c => { out += c; });
    child.stderr.on('data', c => { err += c; });
    child.on('close', code => resolve({ code, out, err, ms: Number(process.hrtime.bigint() - started) / 1e6 }));
    child.stdin.end(input);
  });
}

/** What `<pool> run` hands the CLI (buildGrokRunEnv / buildCursorRunEnv), which its status line inherits. */
const via = (pool, port) => (pool === 'grok' ? { GROK_CLI_CHAT_PROXY_BASE_URL: `http://127.0.0.1:${port}/v1` }
  : { CURSOR_API_ENDPOINT: `http://localhost:${port}` });

function poolConfig(dir, pool, port, extra = {}) {
  const path = join(dir, `team${pool}.json`);
  fs.writeFileSync(path, JSON.stringify({ provider: pool, proxy: { port }, accounts: [] , ...extra }));
  return path;
}

test('command mode: the table at the width the CLI says, nothing under the footer', async () => {
  const proxy = await fakeProxy(statusOf('agy', 6));
  const dir = tmp();
  try {
    const config = poolConfig(dir, 'agy', proxy.port);
    const shown = await runCommand(['--pool', 'agy', '--config', config], { input: JSON.stringify({ terminal_width: 90 }) });
    assert.equal(shown.code, 0, shown.err);
    const lines = shown.out.replace(/\n$/, '').split('\n');
    assert.equal(lines.length, 8);
    assert.match(lines[0], /TeamAgy \| 6 accounts/);
    for (const line of lines) assert.ok(visibleLen(line) <= 90);
    const hidden = await runCommand(['--pool', 'agy', '--config', config], { env: { TEAMCLAUDE_HUD: '1' } });
    assert.equal(hidden.code, 0);
    assert.equal(hidden.out, '');
    // cursor gives render_width_chars, grok COLUMNS with five lines at most.
    const cursorConfig = poolConfig(dir, 'cursor', proxy.port);
    const cursor = await runCommand(['--pool', 'cursor', '--config', cursorConfig], { input: JSON.stringify({ render_width_chars: 70 }), env: via('cursor', proxy.port) });
    assert.match(cursor.out.replace(ANSI, ''), /^TeamBuild \| 6 accounts/);
    for (const line of cursor.out.trimEnd().split('\n')) assert.ok(visibleLen(line) <= 70, line);
    const grokConfig = poolConfig(dir, 'grok', proxy.port);
    const grok = await runCommand(['--pool', 'grok', '--config', grokConfig], { env: { COLUMNS: '100', ...via('grok', proxy.port) } });
    assert.match(grok.out, /^TeamGrok 6 \|/);
    assert.ok(grok.out.trimEnd().split('\n').length <= 5);
    for (const line of grok.out.trimEnd().split('\n')) assert.ok(visibleLen(line) <= 100, line);
  } finally { await proxy.close(); }
});

test('command mode: proxy down → exit 0 within 1.5 s and nothing printed', async () => {
  const dir = tmp();
  // A port nothing listens on, and a "proxy" that never answers.
  const silent = http.createServer(() => {});
  await new Promise(resolve => silent.listen(0, '127.0.0.1', resolve));
  try {
    for (const port of [65000, silent.address().port]) {
      const config = poolConfig(dir, 'grok', port);
      const run = await runCommand(['--pool', 'grok', '--config', config], { env: via('grok', port) });
      assert.equal(run.code, 0);
      assert.equal(run.out, '');
      assert.ok(run.ms < 1500, `${run.ms} ms`);
    }
  } finally { silent.closeAllConnections?.(); await new Promise(resolve => silent.close(resolve)); }
});

test('command mode: the original command prints first; failing or hanging it does not stop ours', async () => {
  const proxy = await fakeProxy(statusOf('grok', 6));
  const dir = tmp();
  try {
    const config = poolConfig(dir, 'grok', proxy.port);
    const state = `${config}${sl.STATE_SUFFIX}`;
    const write = previous => fs.writeFileSync(state, JSON.stringify({ file: join(dir, 'config.toml'), command: 'x', previous }));
    const env = { COLUMNS: '120', ...via('grok', proxy.port) };
    // It reads the same stdin.
    write(`sh -c 'read line; echo "mine $line"'`);
    const first = await runCommand(['--pool', 'grok', '--config', config], { input: '{"a":1}\n', env });
    const lines = first.out.trimEnd().split('\n');
    assert.equal(lines[0], 'mine {"a":1}');
    assert.match(lines[1], /^TeamGrok 6 \|/);
    assert.ok(lines.length <= 5, 'the original line counts toward grok\'s five');
    write('exit 3');
    const failing = await runCommand(['--pool', 'grok', '--config', config], { env });
    assert.equal(failing.code, 0);
    assert.match(failing.out, /^TeamGrok 6 \|/);
    write('sleep 5; echo late');
    const hanging = await runCommand(['--pool', 'grok', '--config', config], { env });
    assert.equal(hanging.code, 0);
    assert.match(hanging.out, /^TeamGrok 6 \|/);
    assert.doesNotMatch(hanging.out, /late/);
    assert.ok(hanging.ms < 1500, `${hanging.ms} ms`);
    // Our own command saved as the original never runs again (and a nested copy prints nothing).
    write(`'${process.execPath}' '${SCRIPT}' --pool grok --config '${config}'`);
    const self = await runCommand(['--pool', 'grok', '--config', config], { env });
    assert.equal(self.out.match(/TeamGrok 6/g).length, 1);
    const nested = await runCommand(['--pool', 'grok', '--config', config], { env: { ...env, TEAMCLAUDE_STATUSLINE_WRAPPED: '1' } });
    assert.equal(nested.out, '');
  } finally { await proxy.close(); }
});

test('command mode: a grok / cursor-agent session not through this pool gets no table, the earlier line still shows', async () => {
  // The install lives in the user's own settings, so plain `grok` / `cursor-agent` runs call it too.
  const proxy = await fakeProxy(statusOf('grok', 6));
  const dir = tmp();
  try {
    for (const pool of ['grok', 'cursor']) {
      const config = poolConfig(dir, pool, proxy.port);
      fs.writeFileSync(`${config}${sl.STATE_SUFFIX}`, JSON.stringify({ previous: 'echo mine' }));
      const cases = [{}, via(pool, proxy.port + 1), pool === 'grok' ? { GROK_CLI_CHAT_PROXY_BASE_URL: 'https://cli-chat-proxy.grok.com/v1' }
        : { CURSOR_API_ENDPOINT: 'https://api2.cursor.sh' }, pool === 'grok' ? { GROK_CLI_CHAT_PROXY_BASE_URL: 'not a url' } : { CURSOR_API_ENDPOINT: '' }];
      for (const env of cases) {
        const run = await runCommand(['--pool', pool, '--config', config], { env: pool === 'cursor' ? { ...env } : { COLUMNS: '120', ...env } });
        assert.equal(run.code, 0);
        // cursor runs the earlier one without a shell: `echo mine` is still one program and its argument.
        assert.equal(run.out, 'mine\n', `${pool} ${JSON.stringify(env)}`);
      }
      const through = await runCommand(['--pool', pool, '--config', config], { env: via(pool, proxy.port) });
      assert.match(through.out.replace(ANSI, ''), /^mine\nTeam/);
    }
  } finally { await proxy.close(); }
});

test('command mode: cursor runs the original without a shell, split as cursor-agent splits it', async () => {
  // cursor-agent 2026.11.22 splits with string-argv 0.3.2 and expands a leading ~.
  assert.deepEqual(sl.cursorArgv(`node "/a b/c.js" --x 'y z' a"b c"d`), ['node', '/a b/c.js', '--x', 'y z', 'a"b c"d']);
  assert.deepEqual(sl.cursorArgv('  '), []);
  const proxy = await fakeProxy(statusOf('cursor', 1));
  const dir = tmp();
  try {
    const config = poolConfig(dir, 'cursor', proxy.port);
    fs.writeFileSync(`${config}${sl.STATE_SUFFIX}`, JSON.stringify({ previous: `${process.execPath} -e "process.stdout.write('one two')"` }));
    const run = await runCommand(['--pool', 'cursor', '--config', config], { input: '{"render_width_chars":120}', env: via('cursor', proxy.port) });
    assert.equal(run.out.split('\n')[0], 'one two');
    assert.match(run.out.replace(ANSI, '').split('\n')[1], /^TeamBuild/);
  } finally { await proxy.close(); }
});

// ── 3. MCP (codex) ──

function mcpSession({ port, width = 120 } = {}) {
  const dir = tmp();
  const config = poolConfig(dir, 'codex', port ?? 65000);
  const child = spawn(process.execPath, [SCRIPT, '--mcp', '--pool', 'codex', '--config', config, '--width', String(width)], {
    env: {}, stdio: ['pipe', 'pipe', 'pipe'],
  });
  const replies = []; let buffer = ''; const waiters = [];
  child.stdout.on('data', chunk => {
    buffer += chunk;
    let i;
    while ((i = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, i); buffer = buffer.slice(i + 1);
      if (!line.trim()) continue;
      const reply = JSON.parse(line);
      replies.push(reply);
      waiters.splice(0).forEach(w => w());
    }
  });
  const send = message => child.stdin.write(`${typeof message === 'string' ? message : JSON.stringify(message)}\n`);
  const reply = id => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no reply ${id}`)), 3000);
    const look = () => {
      const found = replies.find(r => r.id === id);
      if (found) { clearTimeout(timer); resolve(found); } else waiters.push(look);
    };
    look();
  });
  const close = () => new Promise(resolve => { child.on('close', resolve); child.stdin.end(); });
  return { send, reply, replies, close, child };
}

// The shape Codex 0.172.0 sent (measured 2026-11-29), plus two GUESSED fields it did not send: `reasoning_effort`
// (absent there) and `usage.context.percent_remaining` (`context` was `{}` before the first turn). They pin how
// codexModelLine reads such fields if Codex adds them; the real names are to be measured after a turn.
const SNAPSHOT = {
  'com.openai/codex-statusline-state': {
    account: { rate_limits: [] }, app: { cli_version: '0.172.0', display_mode: 'default' },
    config: { statusline_items: ['model-with-reasoning', 'context-remaining'] },
    thread: { id: 't', name: null, agent: { state: 'idle' }, model: { display_name: 'gpt-5.5', id: 'gpt-5.5', provider: 'teamcodex_proxy', service_tier: 'fast', reasoning_effort: 'xhigh' },
      workspace: { cwd: '/x' }, usage: { context: { percent_remaining: 63 } } },
  },
};

test('MCP: initialize → tools/list → resources/read draws from the cache, fast', async () => {
  const proxy = await fakeProxy(statusOf('codex', 6));
  const mcp = mcpSession({ port: proxy.port });
  try {
    mcp.send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'codex', version: '0.172.0' } } });
    const init = await mcp.reply(1);
    assert.equal(init.result.protocolVersion, '2025-06-18');
    assert.ok(init.result.capabilities.resources);
    mcp.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
    mcp.send({ jsonrpc: '2.0', id: 2, method: 'tools/list' });
    const tools = await mcp.reply(2);
    const tool = tools.result.tools[0];
    assert.equal(tool.name, 'statusline');
    const uri = tool._meta['openai/ui'].entrypoints[0].resourceUri;
    assert.equal(tool._meta['openai/ui'].entrypoints[0].type, 'statusline');
    // Let the first status read land (it starts at launch, then every two seconds).
    await new Promise(resolve => setTimeout(resolve, 300));
    const started = process.hrtime.bigint();
    mcp.send({ jsonrpc: '2.0', id: 3, method: 'resources/read', params: { uri, _meta: SNAPSHOT } });
    const read = await mcp.reply(3);
    const ms = Number(process.hrtime.bigint() - started) / 1e6;
    assert.ok(ms < 100, `read took ${ms} ms`);
    const text = JSON.parse(read.result.contents[0].text);
    const lines = text.split('\n');
    assert.equal(lines.length, 3);
    assert.match(lines[0], /^gpt-5\.5 xhigh \| Fast \| ctx 63% left \| TeamCodex 6 \| FLEET /);
    for (const line of lines) assert.ok(visibleLen(line) <= 120);
    assert.equal(text.replace(ANSI, ''), text);
    mcp.send({ jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'statusline', arguments: {} } });
    assert.equal((await mcp.reply(4)).result.content[0].text, uri);
    mcp.send({ jsonrpc: '2.0', id: 5, method: 'ping' });
    assert.deepEqual((await mcp.reply(5)).result, {});
    mcp.send({ jsonrpc: '2.0', id: 6, method: 'resources/list' });
    assert.equal((await mcp.reply(6)).result.resources[0].uri, uri);
  } finally { await mcp.close(); await proxy.close(); }
});

test('MCP: proxy down and odd input never get an error reply; only an unknown method does', async () => {
  const mcp = mcpSession({ port: 65000 });
  try {
    mcp.send('not json');
    mcp.send('[1,2');
    mcp.send('42');
    mcp.send({ jsonrpc: '2.0', id: 1, method: 'resources/read' });
    mcp.send({ jsonrpc: '2.0', id: 2, method: 'resources/read', params: null });
    mcp.send({ jsonrpc: '2.0', id: 3, method: 'resources/read', params: { _meta: { 'com.openai/codex-statusline-state': 'x' } } });
    mcp.send({ jsonrpc: '2.0', id: 4, method: 'resources/read', params: { _meta: { 'com.openai/codex-statusline-state': { thread: { model: 7 } } } } });
    mcp.send({ jsonrpc: '2.0', id: 5, method: 'tools/call', params: 'x' });
    mcp.send({ jsonrpc: '2.0', id: 6, method: 'initialize', params: [] });
    mcp.send({ jsonrpc: '2.0', id: 7, method: 'resources/subscribe', params: { uri: 'ui://teamproxy/footer' } });
    mcp.send({ jsonrpc: '2.0', id: 8, method: 'resources/read', params: { uri: 'ui://teamproxy/footer', _meta: SNAPSHOT } });
    mcp.send({ jsonrpc: '2.0', id: 9, method: 'no/such/method' });
    for (let id = 1; id <= 8; id++) {
      const reply = await mcp.reply(id);
      assert.equal(reply.error, undefined, `id ${id}: ${JSON.stringify(reply)}`);
    }
    for (const id of [1, 2, 3, 4, 8]) {
      const text = JSON.parse((await mcp.reply(id)).result.contents[0].text);
      assert.equal(typeof text, 'string');
      assert.ok(text.length > 0);
    }
    assert.match(JSON.parse((await mcp.reply(8)).result.contents[0].text), /^gpt-5\.5 xhigh/);
    assert.equal((await mcp.reply(9)).error.code, -32601);
    assert.equal(mcp.replies.filter(r => r.error).length, 1);
    assert.equal(mcp.replies.length, 9, 'nothing answers an unparsable line');
  } finally { await mcp.close(); }
});

// ── 4. launch arguments ──

test('codex: the status line provider arguments, only for an interactive run without the footer or a provider of its own', () => {
  const opts = { node: '/n/node', script: '/s/pool-statusline.js', configPath: '/c/teamcodex.json', width: 118 };
  const args = codexStatusLineArgs(opts);
  assert.deepEqual(args, [
    '-c', 'features.tui_extensions_statusline=true',
    '-c', 'mcp_servers.teamproxy_statusline.command="/n/node"',
    '-c', 'mcp_servers.teamproxy_statusline.args=["/s/pool-statusline.js","--mcp","--pool","codex","--config","/c/teamcodex.json","--width","118"]',
    '-c', 'tui.status_line_provider={ server = "teamproxy_statusline", tool = "statusline" }',
  ]);
  const wants = (userArgs, env = {}, userConfig = '') => sl.wantsStatusLine('codex', userArgs, { env, userConfig });
  assert.equal(wants([]), true);
  assert.equal(wants(['fix the bug']), true);
  assert.equal(wants(['-m', 'gpt-5.5', 'resume', 'b5a6a0d8-0000-4000-8000-000000000000']), true);
  assert.equal(wants([], { TEAMCLAUDE_HUD: '1' }), false);
  for (const oneshot of [['exec', 'hi'], ['e', 'hi'], ['login'], ['mcp', 'list'], ['--version'], ['-V'], ['--help'], ['apply', 'x'], ['review']]) {
    assert.equal(wants(oneshot), false, oneshot.join(' '));
  }
  assert.equal(wants(['-c', 'tui.status_line_provider="default"']), false);
  assert.equal(wants(['--config=tui.status_line_provider="default"']), false);
  assert.equal(wants([], {}, '[tui]\nstatus_line_provider = "default"\n'), false);
  assert.equal(wants([], {}, '# status_line_provider = "x"\n[tui]\nalt = 1\n'), true);
  // Version gate: measured on 0.172.0; an older or unreadable codex gets nothing.
  assert.equal(codexStatusLineVersionOk('codex-cli 0.172.0\n'), true);
  assert.equal(codexStatusLineVersionOk('codex-cli 0.180.1'), true);
  assert.equal(codexStatusLineVersionOk('codex-cli 1.0.0'), true);
  assert.equal(codexStatusLineVersionOk('codex-cli 0.171.9'), false);
  assert.equal(codexStatusLineVersionOk('{"args":["--version"]}'), false);
  // The overrides sit with the provider overrides: before a prompt, after `resume <ID>`.
  assert.deepEqual(buildCodexProxyArgs(1, ['hi'], { statusLine: ['-c', 'x=1'] }).slice(-3), ['-c', 'x=1', 'hi']);
  assert.deepEqual(buildCodexProxyArgs(1, ['resume', 'id'], { statusLine: ['-c', 'x=1'] }).slice(1, 3), ['resume', 'id']);
  assert.deepEqual(buildCodexProxyArgs(1, ['resume', 'id'], { statusLine: ['-c', 'x=1'] }).slice(-2), ['-c', 'x=1']);
});

test('agy: --settings in front for an interactive run without the footer or settings of its own', () => {
  const wants = (userArgs, env = {}) => sl.wantsStatusLine('agy', userArgs, { env });
  assert.equal(wants([]), true);
  assert.equal(wants(['--model', 'x']), true);
  assert.equal(wants([], { TEAMCLAUDE_HUD: '1' }), false);
  for (const no of [['-p', 'hi'], ['--print'], ['--prompt=x'], ['--version'], ['--settings', '{}'], ['--settings={}'], ['--help']]) {
    assert.equal(wants(no), false, no.join(' '));
  }
  const settings = sl.agySettingsArgs({ node: '/n b/node', script: '/s/pool-statusline.js', configPath: '/c/teamagy.json' });
  assert.equal(settings[0], '--settings');
  assert.deepEqual(JSON.parse(settings[1]), { statusLine: {
    type: 'command', command: `'/n b/node' /s/pool-statusline.js --pool agy --config /c/teamagy.json`, stack_with_default: true,
  } });
});

/** A fake CLI that prints its argv as JSON. `version` answers --version. */
function fakeCli(dir, name, version = null) {
  const path = join(dir, name);
  fs.writeFileSync(path, `#!${process.execPath}\nconst a = process.argv.slice(2);\n`
    + (version ? `if (a[0] === '--version') { console.log(${JSON.stringify(version)}); process.exit(0); }\n` : '')
    + 'console.log(JSON.stringify(a));\n');
  fs.chmodSync(path, 0o755);
  return path;
}

function runPool(pool, args, env) {
  return spawnSync(process.execPath, [ENTRY, pool, 'run', ...args], { encoding: 'utf8', env, timeout: 30_000 });
}

/** The same, without blocking this process (a fake proxy here must answer). */
function runPoolAsync(pool, args, env) {
  return new Promise(resolve => {
    const child = spawn(process.execPath, [ENTRY, pool, 'run', ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = ''; let stderr = '';
    child.stdout.on('data', c => { stdout += c; });
    child.stderr.on('data', c => { stderr += c; });
    child.on('close', status => resolve({ status, stdout, stderr }));
  });
}

test('teamcodex run: adds the provider for an interactive launch, not otherwise', async () => {
  const dir = tmp();
  const codex = fakeCli(dir, 'codex', 'codex-cli 0.172.0');
  const config = join(dir, 'teamcodex.json');
  fs.writeFileSync(config, JSON.stringify({ provider: 'codex', proxy: { port: 4567 } }));
  const home = join(dir, 'home'); fs.mkdirSync(home);
  const env = { PATH: process.env.PATH, HOME: home, TEAMCODEX_CODEX_BIN: codex, TEAMCLAUDE_CONFIG: config, CODEX_HOME: join(dir, 'codexhome') };
  const argsOf = (args, extra = {}) => {
    const r = runPool('codex', args, { ...env, ...extra });
    assert.equal(r.status, 0, r.stderr);
    return JSON.parse(r.stdout.trim().split('\n').at(-1));
  };
  const interactive = argsOf([]);
  const at = interactive.indexOf('tui.status_line_provider={ server = "teamproxy_statusline", tool = "statusline" }');
  assert.ok(at > 0, JSON.stringify(interactive));
  const argsValue = interactive.find(a => a.startsWith('mcp_servers.teamproxy_statusline.args='));
  const mcpArgs = JSON.parse(argsValue.slice(argsValue.indexOf('=') + 1));
  assert.equal(fs.realpathSync(mcpArgs[0]), fs.realpathSync(SCRIPT));
  assert.deepEqual(mcpArgs.slice(1, 6), ['--mcp', '--pool', 'codex', '--config', config]);
  assert.ok(interactive.includes(`mcp_servers.teamproxy_statusline.command=${JSON.stringify(process.execPath)}`));
  const has = a => a.some(x => x.includes('status_line_provider'));
  assert.equal(has(argsOf([], { TEAMCLAUDE_HUD: '1' })), false);
  assert.equal(has(argsOf(['--', 'exec', 'hi'])), false);
  assert.equal(has(argsOf(['--', '-c', 'tui.status_line_provider="default"'])), true, 'the user\'s own -c stays, ours is not added');
  assert.equal(argsOf(['--', '-c', 'tui.status_line_provider="default"']).filter(x => x.includes('status_line_provider')).length, 1);
  fs.mkdirSync(join(dir, 'codexhome'));
  fs.writeFileSync(join(dir, 'codexhome', 'config.toml'), '[tui]\nstatus_line_provider = "default"\n');
  assert.equal(has(argsOf([])), false);
  // An older codex gets nothing.
  const old = fakeCli(join(dir), 'codex-old', 'codex-cli 0.150.0');
  assert.equal(has(argsOf([], { TEAMCODEX_CODEX_BIN: old, CODEX_HOME: join(dir, 'none') })), false);
  // Windows (src/platform.js poolStatusLine; the test-only platform override) gets none of it.
  const fresh = { CODEX_HOME: join(dir, 'none') };
  assert.equal(has(argsOf([], fresh)), true);
  assert.equal(has(argsOf([], { ...fresh, NODE_TEST_CONTEXT: 'child-v8', TEAMPROXY_APP_PLATFORM: 'win32' })), false);
});

test('teamagy run: adds --settings for an interactive launch, not otherwise', async () => {
  const dir = tmp();
  const agy = fakeCli(dir, 'agy');
  // `agy run` needs a running pool: a stand-in answering a TeamClaude-shaped status (as test/agy-cli.test.js).
  const proxy = await fakeProxy({ accounts: [], switchThreshold: 0.98 });
  const config = join(dir, 'teamagy.json');
  try {
    fs.writeFileSync(config, JSON.stringify({ provider: 'agy', proxy: { port: proxy.port }, agyUpstream: 'http://127.0.0.1:9',
      agyQuotaRefresh: false, accounts: [{ name: 'a', provider: 'agy', type: 'oauth', accessToken: 'x', refreshToken: 'y' }] }));
    const env = { PATH: process.env.PATH, HOME: dir, XDG_CONFIG_HOME: join(dir, 'xdg'), TEAMAGY_AGY_BIN: agy, TEAMCLAUDE_CONFIG: config };
    const argsOf = async (args, extra = {}) => {
      const r = await runPoolAsync('agy', args, { ...env, ...extra });
      assert.equal(r.status, 0, r.stderr);
      return JSON.parse(r.stdout.trim().split('\n').at(-1));
    };
    const interactive = await argsOf([]);
    assert.equal(interactive[0], '--settings');
    const line = JSON.parse(interactive[1]).statusLine;
    assert.equal(line.stack_with_default, true);
    assert.match(line.command, /pool-statusline\.js --pool agy --config /);
    assert.ok(line.command.endsWith(config));
    assert.equal(interactive[2], '--dangerously-skip-permissions');
    assert.equal((await argsOf([], { TEAMCLAUDE_HUD: '1' }))[0], '--dangerously-skip-permissions');
    assert.equal((await argsOf(['--', '-p', 'hi'])).includes('--settings'), false);
    assert.equal((await argsOf(['--', '--settings', '{}'])).filter(a => a === '--settings').length, 1);
    // Windows gets a quote-free cmd /c command via src/platform.js agyStatusLine.
    const winArgs = await argsOf([], { NODE_TEST_CONTEXT: 'child-v8', TEAMPROXY_APP_PLATFORM: 'win32' });
    assert.equal(winArgs[0], '--settings');
    const winLine = JSON.parse(winArgs[1]).statusLine;
    assert.equal(winLine.stack_with_default, true);
    assert.doesNotMatch(winLine.command, /"/);
    assert.match(winLine.command, /^node /);
  } finally { await proxy.close(); }
});

test('pool-statusline env-var entry (Windows spaces/specials fallback): node -e import(...) draws the table', async () => {
  const dir = tmp();
  const proxy = await fakeProxy(statusOf('agy', 2));
  const config = join(dir, 'team agy&1.json');
  try {
    fs.writeFileSync(config, JSON.stringify({ proxy: { port: proxy.port } }));
    const { pathToFileURL } = await import('node:url');
    const r = await new Promise(resolve => {
      const child = spawn(process.execPath, [
        '-e', 'import(process.env.TEAMPROXY_STATUSLINE_URL).then(function(m){m.main(process.argv.slice(1))})',
        '--', '--pool', 'agy',
      ], {
        env: {
          PATH: process.env.PATH,
          HOME: dir,
          TEAMPROXY_STATUSLINE_URL: pathToFileURL(SCRIPT).href,
          TEAMPROXY_STATUSLINE_CONFIG: config,
        },
        stdio: ['pipe', 'pipe', 'pipe'],
      });
      let out = ''; let err = '';
      child.stdout.on('data', c => { out += c; });
      child.stderr.on('data', c => { err += c; });
      child.on('close', code => resolve({ code, out, err }));
      child.stdin.end(JSON.stringify({ terminal_width: 120 }));
    });
    assert.equal(r.code, 0, r.stderr);
    assert.match(r.out, /TeamAgy \| 2 accounts/);
    assert.match(r.out, /1\.agy-1/);
  } finally { await proxy.close(); }
});

test('teamgrok run / teamcursor run: the interactive launch installs once into the user\'s settings', async () => {
  const dir = tmp();
  const proxy = await fakeProxy({ accounts: [], switchThreshold: 0.98 });
  try {
    for (const pool of ['grok', 'cursor']) {
      const cli = fakeCli(dir, pool);
      const config = join(dir, `team${pool}.json`);
      fs.writeFileSync(config, JSON.stringify({ provider: pool, proxy: { port: proxy.port }, grokUpstream: 'http://127.0.0.1:9',
        cursorUpstream: 'http://127.0.0.1:9', accounts: [{ name: 'a', provider: pool, type: 'oauth', accessToken: 'x', refreshToken: 'y' }] }));
      const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome, { recursive: true });
      const cursorDir = join(dir, '.cursor'); fs.mkdirSync(cursorDir, { recursive: true });
      fs.writeFileSync(join(cursorDir, 'cli-config.json'), '{\n  "version": 1\n}\n');
      const env = { PATH: process.env.PATH, HOME: dir, XDG_CONFIG_HOME: '', TEAMGROK_GROK_BIN: cli, TEAMCURSOR_CURSOR_BIN: cli, TEAMCLAUDE_CONFIG: config };
      const file = pool === 'grok' ? join(grokHome, 'config.toml') : join(cursorDir, 'cli-config.json');
      const oneshot = await runPoolAsync(pool, ['--', '-p', 'hi'], env);
      assert.equal(oneshot.status, 0, oneshot.stderr);
      assert.equal(fs.existsSync(file) && /pool-statusline/.test(fs.readFileSync(file, 'utf8')), false, 'a print run installs nothing');
      const first = await runPoolAsync(pool, [], { ...env, TEAMCLAUDE_HUD: '1' });
      assert.equal(first.status, 0, first.stderr);
      assert.match(first.stderr, /Account table added/);
      assert.match(fs.readFileSync(file, 'utf8'), new RegExp(`pool-statusline\\.js --pool ${pool} --config `));
      const second = await runPoolAsync(pool, [], env);
      assert.doesNotMatch(second.stderr, /Account table added/);
    }
  } finally { await proxy.close(); }
});

// ── 5. install into grok / cursor-agent settings ──

const mode = path => fs.statSync(path).mode & 0o777;
const backups = (dir, name) => fs.readdirSync(dir).filter(f => f.startsWith(`${name}.bak-teamproxy-`));

test('grok install: once, with a backup, the rest byte for byte, the original recorded, not again after removal, 0600', () => {
  const dir = tmp();
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  const file = join(grokHome, 'config.toml');
  const original = '# my grok\nmodel = "grok-4"\n\n[ui.status_line]\ncommand = "echo \\"hi\\""  # mine\n\n[other]\nx = 1\n';
  fs.writeFileSync(file, original, { mode: 0o644 });
  const config = join(dir, 'teamgrok.json');
  const opts = { env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/pool-statusline.js', configPath: config, log: () => {} };
  const ours = `/n/node /s/pool-statusline.js --pool grok --config ${config}`;
  assert.equal(sl.installStatusLine('grok', opts).action, 'installed');
  const after = fs.readFileSync(file, 'utf8');
  // grok drops a [ui.status_line] without `type` (1.0.92 configWarnings: needs type = "builtin" or "command").
  assert.equal(after, original.replace('[ui.status_line]\ncommand = "echo \\"hi\\""  # mine', `[ui.status_line]\ntype = "command"\ncommand = ${JSON.stringify(ours)}`));
  assert.equal(mode(file), 0o600);
  assert.equal(backups(grokHome, 'config.toml').length, 1);
  assert.equal(fs.readFileSync(join(grokHome, backups(grokHome, 'config.toml')[0]), 'utf8'), original);
  const state = JSON.parse(fs.readFileSync(`${config}${sl.STATE_SUFFIX}`, 'utf8'));
  assert.equal(state.previous, 'echo "hi"');
  assert.equal(mode(`${config}${sl.STATE_SUFFIX}`), 0o600);
  // A second run changes nothing.
  assert.equal(sl.installStatusLine('grok', opts).action, 'present');
  assert.equal(fs.readFileSync(file, 'utf8'), after);
  assert.equal(backups(grokHome, 'config.toml').length, 1);
  // The user takes it out: it is not put back.
  const removed = after.replace(/command = .*\n/, 'command = "echo mine"\n');
  fs.writeFileSync(file, removed);
  assert.equal(sl.installStatusLine('grok', opts).action, 'removed-by-user');
  assert.equal(fs.readFileSync(file, 'utf8'), removed);
});

test('grok install: a new section with refresh_interval; unknown keys or other forms left alone with one line', () => {
  const dir = tmp();
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  const file = join(grokHome, 'config.toml');
  const opts = config => ({ env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/x/pool-statusline.js', configPath: join(dir, config), log: m => logs.push(m) });
  let logs = [];
  // No file yet: created with only our section.
  assert.equal(sl.installStatusLine('grok', opts('a.json')).action, 'installed');
  assert.equal(fs.readFileSync(file, 'utf8'), `[ui.status_line]\ntype = "command"\ncommand = "/n/node /s/x/pool-statusline.js --pool grok --config ${join(dir, 'a.json')}"\nrefresh_interval = 10\n`);
  assert.equal(mode(file), 0o600);
  const original = 'theme = "dark"';
  fs.writeFileSync(file, original);
  assert.equal(sl.installStatusLine('grok', opts('b.json')).action, 'installed');
  assert.equal(fs.readFileSync(file, 'utf8'), `${original}\n\n[ui.status_line]\ntype = "command"\ncommand = "/n/node /s/x/pool-statusline.js --pool grok --config ${join(dir, 'b.json')}"\nrefresh_interval = 10\n`);
  for (const [i, text] of ['[ui.status_line]\ncommand = "a"\nenabled = true\n', '[ui]\nstatus_line = { command = "a" }\n', 'ui.status_line.command = "a"\n',
    '[ui.status_line]\ncommand = """a"""\n'].entries()) {
    fs.writeFileSync(file, text);
    logs = [];
    assert.equal(sl.installStatusLine('grok', opts(`c${i}.json`)).action, 'skipped');
    assert.equal(fs.readFileSync(file, 'utf8'), text);
    assert.equal(logs.length, 1);
  }
});

test('grok install: an earlier install without `type` gets that one line on the next run, once; a type of the user\'s own stays', () => {
  const dir = tmp();
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  const file = join(grokHome, 'config.toml');
  const config = join(dir, 'teamgrok.json');
  const opts = { env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/pool-statusline.js', configPath: config, log: () => {} };
  const ours = `/n/node /s/pool-statusline.js --pool grok --config ${config}`;
  // What 595d603 wrote (record included), with the user's lines around it and the command in another spelling.
  const old = `model = "grok-4"\r\n\n[ui.status_line]  # teamproxy\ncommand = '${ours}'   # kept\nrefresh_interval = 10\n\n[other]\nx = 1`;
  fs.writeFileSync(file, old, { mode: 0o644 });
  fs.writeFileSync(`${config}${sl.STATE_SUFFIX}`, `${JSON.stringify({ file, command: ours, installedAt: '2026-11-29T00:00:00.000Z', previous: 'echo prev' }, null, 2)}\n`);
  assert.equal(sl.installStatusLine('grok', opts).action, 'updated');
  const fixed = fs.readFileSync(file, 'utf8');
  assert.equal(fixed, old.replace('[ui.status_line]  # teamproxy\n', '[ui.status_line]  # teamproxy\ntype = "command"\n'));
  assert.equal(mode(file), 0o600);
  assert.equal(backups(grokHome, 'config.toml').length, 1);
  assert.equal(fs.readFileSync(join(grokHome, backups(grokHome, 'config.toml')[0]), 'utf8'), old);
  assert.equal(JSON.parse(fs.readFileSync(`${config}${sl.STATE_SUFFIX}`, 'utf8')).previous, 'echo prev');
  // Again: nothing more.
  assert.equal(sl.installStatusLine('grok', opts).action, 'present');
  assert.equal(fs.readFileSync(file, 'utf8'), fixed);
  assert.equal(backups(grokHome, 'config.toml').length, 1);
  // A type the user wrote is theirs.
  const theirs = `[ui.status_line]\ncommand = ${JSON.stringify(ours)}\ntype = "builtin"\n`;
  fs.writeFileSync(file, theirs);
  assert.equal(sl.installStatusLine('grok', opts).action, 'present');
  assert.equal(fs.readFileSync(file, 'utf8'), theirs);
  // The same old install with its record lost is fixed too.
  fs.writeFileSync(file, `[ui.status_line]\ncommand = ${JSON.stringify(ours)}\nrefresh_interval = 10\n`);
  fs.unlinkSync(`${config}${sl.STATE_SUFFIX}`);
  assert.equal(sl.installStatusLine('grok', opts).action, 'updated');
  assert.equal(fs.readFileSync(file, 'utf8'), `[ui.status_line]\ntype = "command"\ncommand = ${JSON.stringify(ours)}\nrefresh_interval = 10\n`);
});

test('cursor install: once, with a backup, the rest byte for byte, the original recorded, not again after removal, 0600', () => {
  const dir = tmp();
  const cursorDir = join(dir, 'cc'); fs.mkdirSync(cursorDir);
  const file = join(cursorDir, 'cli-config.json');
  const original = '{\n  "version": 1,\n  "statusLine": {\n    "type": "command",\n    "command": "~/bin/my line",\n    "padding": 2\n  },\n  "permissions": {"allow": [], "deny": []}\n}\n';
  fs.writeFileSync(file, original, { mode: 0o644 });
  const config = join(dir, 'team cursor.json');
  const opts = { env: { HOME: dir, CURSOR_CONFIG_DIR: cursorDir }, node: '/n/node', script: '/s/pool-statusline.js', configPath: config, log: () => {} };
  assert.equal(sl.installStatusLine('cursor', opts).action, 'installed');
  const after = fs.readFileSync(file, 'utf8');
  const ours = `/n/node /s/pool-statusline.js --pool cursor --config "${config}"`;
  assert.deepEqual(sl.cursorArgv(ours), ['/n/node', '/s/pool-statusline.js', '--pool', 'cursor', '--config', config]);
  assert.equal(after, original.replace('"~/bin/my line"', JSON.stringify(ours)));
  assert.equal(mode(file), 0o600);
  assert.equal(backups(cursorDir, 'cli-config.json').length, 1);
  assert.equal(JSON.parse(fs.readFileSync(`${config}${sl.STATE_SUFFIX}`, 'utf8')).previous, '~/bin/my line');
  assert.equal(sl.installStatusLine('cursor', opts).action, 'present');
  assert.equal(backups(cursorDir, 'cli-config.json').length, 1);
  const removed = JSON.stringify({ version: 1 }, null, 2);
  fs.writeFileSync(file, removed);
  assert.equal(sl.installStatusLine('cursor', opts).action, 'removed-by-user');
  assert.equal(fs.readFileSync(file, 'utf8'), removed);
});

test('cursor install: no statusLine yet → one key added in front, the rest byte for byte; the folder order', () => {
  const dir = tmp();
  const xdg = join(dir, 'xdg'); fs.mkdirSync(join(xdg, 'cursor'), { recursive: true });
  const file = join(xdg, 'cursor', 'cli-config.json');
  const original = '{\n  "version": 1,\n  "editor": {"vimMode": false}\n}';
  fs.writeFileSync(file, original);
  const opts = { env: { HOME: dir, XDG_CONFIG_HOME: xdg }, node: '/n/node', script: '/s/pool-statusline.js', configPath: join(dir, 'c.json'), log: () => {} };
  assert.equal(sl.cursorConfigFile(opts.env), file);
  assert.equal(sl.cursorConfigFile({ HOME: dir }), join(dir, '.cursor', 'cli-config.json'));
  assert.equal(sl.cursorConfigFile({ HOME: dir, CURSOR_CONFIG_DIR: '/q', XDG_CONFIG_HOME: xdg }), '/q/cli-config.json');
  assert.equal(sl.installStatusLine('cursor', opts).action, 'installed');
  const after = fs.readFileSync(file, 'utf8');
  const cmd = `/n/node /s/pool-statusline.js --pool cursor --config ${join(dir, 'c.json')}`;
  assert.equal(after, `{\n  "statusLine": {"type": "command", "command": ${JSON.stringify(cmd)}},\n  "version": 1,\n  "editor": {"vimMode": false}\n}`);
  // An empty object, and a missing file (cursor-agent writes it on its first run: nothing then).
  fs.writeFileSync(file, '{}\n');
  fs.rmSync(`${opts.configPath}${sl.STATE_SUFFIX}`);
  assert.equal(sl.installStatusLine('cursor', opts).action, 'installed');
  assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')), { statusLine: { type: 'command', command: cmd } });
  assert.equal(sl.installStatusLine('cursor', { ...opts, env: { HOME: join(dir, 'nobody') }, configPath: join(dir, 'd.json') }).action, 'skipped');
  // A path cursor-agent could not split back is refused.
  assert.equal(sl.installStatusLine('cursor', { ...opts, configPath: join(dir, `e"f.json`) }).action, 'skipped');
});

test('install: the node on PATH (stable across Node upgrades, as `<pool> update`), not this process\'s versioned path', () => {
  const dir = tmp();
  const bin = join(dir, 'bin'); fs.mkdirSync(bin);
  fs.writeFileSync(join(bin, 'node'), '#!/bin/sh\n'); fs.chmodSync(join(bin, 'node'), 0o755);
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  const config = join(dir, 'teamgrok.json');
  assert.equal(sl.installStatusLine('grok', { env: { HOME: dir, GROK_HOME: grokHome, PATH: `${join(dir, 'none')}:${bin}` },
    script: '/s/pool-statusline.js', configPath: config, log: () => {} }).action, 'installed');
  assert.match(fs.readFileSync(join(grokHome, 'config.toml'), 'utf8'), new RegExp(`^command = "${join(bin, 'node')} /s/pool-statusline\\.js `, 'm'));
  // A relative PATH entry (here `bin`, run from `dir`) is never written into lasting settings.
  const cwd = process.cwd();
  try {
    process.chdir(dir);
    assert.equal(nodeOnPath({ PATH: `bin${delimiter}.` }), process.execPath);
    assert.equal(nodeOnPath({ PATH: `bin${delimiter}${bin}` }), join(bin, 'node'));
  } finally { process.chdir(cwd); }
  // No node on PATH: this process's own.
  const other = join(dir, '.grok2'); fs.mkdirSync(other);
  sl.installStatusLine('grok', { env: { HOME: dir, GROK_HOME: other, PATH: join(dir, 'none') }, script: '/s/pool-statusline.js',
    configPath: join(dir, 'b.json'), log: () => {} });
  assert.ok(fs.readFileSync(join(other, 'config.toml'), 'utf8').includes(`command = ${JSON.stringify(`${process.execPath} /s/pool-statusline.js`).slice(0, -1)}`));
});

test('install: a symlinked settings file stays a link, its target gets the edit and the backup', () => {
  const dir = tmp();
  const dot = join(dir, 'dotfiles'); fs.mkdirSync(dot);
  const real = join(dot, 'config.toml');
  fs.writeFileSync(real, 'theme = "dark"\n');
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  const link = join(grokHome, 'config.toml');
  fs.symlinkSync(real, link);
  const result = sl.installStatusLine('grok', { env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/pool-statusline.js',
    configPath: join(dir, 'g.json'), log: () => {} });
  assert.equal(result.action, 'installed');
  assert.ok(fs.lstatSync(link).isSymbolicLink());
  assert.match(fs.readFileSync(real, 'utf8'), /^theme = "dark"\n\n\[ui\.status_line\]\ntype = "command"\ncommand = "\/n\/node /);
  assert.equal(backups(dot, 'config.toml').length, 1);
  assert.equal(sl.installStatusLine('grok', { env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/pool-statusline.js',
    configPath: join(dir, 'g.json'), log: () => {} }).action, 'present');
});

test('install: a reason not to set it up is said once, not on every launch', () => {
  const dir = tmp();
  const grokHome = join(dir, '.grok'); fs.mkdirSync(grokHome);
  fs.writeFileSync(join(grokHome, 'config.toml'), '[ui.status_line]\ncommand = "a"\nenabled = true\n');
  const logs = [];
  const opts = { env: { HOME: dir, GROK_HOME: grokHome }, node: '/n/node', script: '/s/pool-statusline.js', configPath: join(dir, 'g.json'), log: m => logs.push(m) };
  assert.equal(sl.installStatusLine('grok', opts).action, 'skipped');
  assert.equal(sl.installStatusLine('grok', opts).action, 'skipped');
  assert.equal(logs.length, 1);
  // Once the user fixes it, it goes in.
  fs.writeFileSync(join(grokHome, 'config.toml'), '[ui.status_line]\ncommand = "a"\n');
  assert.equal(sl.installStatusLine('grok', opts).action, 'installed');
  assert.equal(JSON.parse(fs.readFileSync(`${opts.configPath}${sl.STATE_SUFFIX}`, 'utf8')).previous, 'a');
});

test('install runs for interactive grok and cursor launches only', () => {
  assert.equal(sl.wantsInstall('grok', []), true);
  assert.equal(sl.wantsInstall('grok', ['-p', 'x']), false);
  assert.equal(sl.wantsInstall('grok', ['models']), false);
  assert.equal(sl.wantsInstall('cursor', ['resume']), true);
  assert.equal(sl.wantsInstall('cursor', ['login']), false);
  assert.equal(sl.wantsInstall('cursor', ['--print', 'x']), false);
});

test('embedded Herdr Desktop HUD suppresses in-app status line inside Herdr panes, but preserves plain terminals', async () => {
  const dir = tmp();
  const appHome = join(dir, '.config', 'herdr-app');
  const stateHome = join(dir, '.local', 'state', 'herdr-core', 'default');
  fs.mkdirSync(join(appHome, 'mods', 'teamproxy-hud'), { recursive: true });
  fs.mkdirSync(join(appHome, 'layouts'), { recursive: true });
  fs.mkdirSync(stateHome, { recursive: true });
  fs.writeFileSync(join(appHome, 'mods', 'teamproxy-hud', 'main.js'), 'export default class {}\n');
  fs.writeFileSync(join(appHome, 'shared.json'), JSON.stringify({ layout: 'teamproxy' }));
  fs.writeFileSync(join(appHome, 'layouts', 'teamproxy.json'), JSON.stringify({
    id: 'root', type: 'column', children: [{ id: 'hud', type: 'block', content: { mod: 'teamproxy-hud' } }],
  }));
  fs.writeFileSync(join(stateHome, 'docs.json'), JSON.stringify({
    spaces: [{ tabs: [{ root: { content: { terminal: 't-desk' } } }] }],
  }));
  const baseEnv = { HOME: dir, HERDR_APP_HOME: appHome, XDG_STATE_HOME: join(dir, '.local', 'state') };
  // Inside a Herdr Desktop pane (in docs.json): suppress duplicate in-app status line.
  assert.equal(sl.wantsStatusLine('agy', [], { env: { ...baseEnv, HC_TERMINAL_ID: 't-desk' } }), false);
  assert.equal(sl.wantsStatusLine('codex', [], { env: { ...baseEnv, HC_TERMINAL_ID: 't-desk' } }), false);
  // Plain terminal (no HC_TERMINAL_ID) or attached hc terminal not in Herdr Desktop docs.json: keep status line.
  assert.equal(sl.wantsStatusLine('agy', [], { env: baseEnv }), true);
  assert.equal(sl.wantsStatusLine('agy', [], { env: { ...baseEnv, HC_TERMINAL_ID: 't-attached' } }), true);
  // Explicit opt-out restores in-app status line even in a desktop pane.
  assert.equal(sl.wantsStatusLine('agy', [], { env: { ...baseEnv, HC_TERMINAL_ID: 't-desk', TEAMPROXY_HERDR_MOD: '0' } }), true);
  // commandText also suppresses the table inside a Herdr Desktop pane while still drawing in plain terminals.
  const proxy = await fakeProxy(statusOf('agy', 6));
  try {
    const configPath = poolConfig(dir, 'agy', proxy.port);
    const desktopOut = await sl.commandText({
      pool: 'agy', configPath, payload: JSON.stringify({ terminal_width: 120 }),
      env: { ...baseEnv, HC_TERMINAL_ID: 't-desk', NO_COLOR: '1' },
    });
    assert.equal(desktopOut, '');
    const plainOut = await sl.commandText({
      pool: 'agy', configPath, payload: JSON.stringify({ terminal_width: 120 }),
      env: { ...baseEnv, NO_COLOR: '1' },
    });
    assert.match(plainOut, /^TeamAgy \| 6 accounts/);
  } finally {
    await proxy.close();
  }
});
