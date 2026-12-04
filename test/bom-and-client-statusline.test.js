// UTF-8 BOM resilience (Windows PowerShell 5.1 Set-Content -Encoding UTF8 / Notepad)
// and client-mode Claude status-line fallback when Claude Code runs without ANTHROPIC_BASE_URL.
import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { networkInterfaces, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  atomicConfigUpdate,
  getQuotaCachePath,
  getServerStatePath,
  loadConfig,
  parseJsonText,
  readQuotaCache,
  readServerState,
} from '../src/config.js';
import * as R from '../src/hud/render.js';
import { parseAgyStoredLogin } from '../src/agy.js';
import { parseGrokAuthFile } from '../src/grok.js';
import { parseCursorAuthFile } from '../src/cursor.js';
import { approveClaudeApiKey } from '../src/remote-client.js';

const ROOT = dirname(dirname(fileURLToPath(import.meta.url)));
const INDEX_JS = join(ROOT, 'src', 'index.js');
const STATUSLINE_JS = join(ROOT, 'statusline', 'statusline-teamclaude.mjs');
const INSTALL_WIN_JS = join(ROOT, 'scripts', 'install-win.mjs');
const FAKE_SCHTASKS = join(ROOT, 'test', 'helpers', 'fake-schtasks.mjs');

function outsideAddress() {
  for (const list of Object.values(networkInterfaces())) {
    for (const a of list ?? []) if (a.family === 'IPv4' && !a.internal) return a.address;
  }
  return null;
}

function runCli(argv, env) {
  return spawnSync(process.execPath, [INDEX_JS, ...argv], {
    encoding: 'utf8',
    env: { ...process.env, TEAMCLAUDE_PROVIDER: '', ...env },
    timeout: 15_000,
  });
}

function runStatusLine(input, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [STATUSLINE_JS], {
      env: { ...process.env, NO_COLOR: '1', TEAMCLAUDE_HUD: '', TEAMPROXY_HERDR_MOD: '0', ...env },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', d => { stdout += d; });
    child.stderr.on('data', d => { stderr += d; });
    child.on('error', reject);
    child.on('close', code => resolve({ code, stdout, stderr }));
    child.stdin.end(input);
  });
}

test('config.js reads UTF-8 BOM config/state/quota files and atomicConfigUpdate self-heals to BOM-free UTF-8', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-bom-cfg-'));
  const cfgPath = join(dir, 'teamagy.json');
  const prevCfg = process.env.TEAMCLAUDE_CONFIG;
  const prevProv = process.env.TEAMCLAUDE_PROVIDER;
  process.env.TEAMCLAUDE_CONFIG = cfgPath;
  process.env.TEAMCLAUDE_PROVIDER = 'agy';
  try {
    writeFileSync(cfgPath, `\uFEFF${JSON.stringify({ provider: 'agy', switchThreshold: 0.99, accounts: [] }, null, 2)}\n`);
    writeFileSync(getServerStatePath(), `\uFEFF${JSON.stringify({ pid: 12345, port: 3458 })}\n`);
    writeFileSync(getQuotaCachePath(), `\uFEFF${JSON.stringify({ version: 1, accounts: {} })}\n`);

    assert.equal(parseJsonText('\uFEFF{"ok":true}').ok, true);
    const loaded = await loadConfig();
    assert.equal(loaded.provider, 'agy');
    assert.equal(loaded.switchThreshold, 0.99);
    assert.equal((await readServerState()).port, 3458);
    assert.equal((await readQuotaCache()).version, 1);

    await atomicConfigUpdate(cfg => {
      cfg.maxConcurrentPerAccount = 20;
    });
    const raw = readFileSync(cfgPath);
    assert.notEqual(raw[0], 0xef, 'saved config must not keep UTF-8 BOM');
    const after = JSON.parse(raw.toString('utf8'));
    assert.equal(after.provider, 'agy');
    assert.equal(after.maxConcurrentPerAccount, 20);
  } finally {
    if (prevCfg === undefined) delete process.env.TEAMCLAUDE_CONFIG; else process.env.TEAMCLAUDE_CONFIG = prevCfg;
    if (prevProv === undefined) delete process.env.TEAMCLAUDE_PROVIDER; else process.env.TEAMCLAUDE_PROVIDER = prevProv;
    rmSync(dir, { recursive: true, force: true });
  }
});

test('CLI: BOM-prefixed teamagy.json & teamcodex.json work; genuinely corrupt teamagy.json reports parse error instead of provider: unset', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-bom-cli-'));
  try {
    const agyCfg = join(dir, 'teamagy.json');
    const codexCfg = join(dir, 'teamcodex.json');
    writeFileSync(agyCfg, `\uFEFF${JSON.stringify({ provider: 'agy', proxy: { port: 3458, apiKey: 'tc-test' }, accounts: [] }, null, 4)}\r\n`);
    writeFileSync(codexCfg, `\uFEFF${JSON.stringify({ provider: 'codex', proxy: { port: 3457, apiKey: 'tc-test' }, accounts: [] }, null, 4)}\r\n`);

    const agyRes = runCli(['agy', 'accounts'], { TEAMCLAUDE_CONFIG: agyCfg });
    assert.equal(agyRes.status, 0, agyRes.stderr);
    assert.doesNotMatch(agyRes.stderr, /provider: unset/);

    const codexRes = runCli(['codex', 'accounts'], { TEAMCLAUDE_CONFIG: codexCfg });
    assert.equal(codexRes.status, 0, codexRes.stderr);

    const brokenBody = '{"provider": "agy", broken';
    writeFileSync(agyCfg, brokenBody);
    const badRes = runCli(['agy', 'accounts'], { TEAMCLAUDE_CONFIG: agyCfg });
    assert.equal(badRes.status, 1);
    assert.match(badRes.stderr, /Could not read .*refusing to use it/);
    assert.doesNotMatch(badRes.stderr, /provider: unset/);
    assert.equal(readFileSync(agyCfg, 'utf8'), brokenBody, 'corrupt config stays untouched');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('render.js readJson/readOwnJson tolerate UTF-8 BOM and loadClaudeStatus reads client-mode config when ANTHROPIC_BASE_URL is unset', async t => {
  const host = outsideAddress();
  if (!host) { t.skip('no non-loopback IPv4 address available'); return; }
  const REMOTE_KEY = 'client-token-0123456789abcdef';
  const seen = [];
  const server = http.createServer((req, res) => {
    seen.push({ url: req.url, key: req.headers['x-api-key'] });
    if (req.url !== '/teamproxy/status' || req.headers['x-api-key'] !== REMOTE_KEY) {
      res.writeHead(401);
      res.end();
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({
      pool: 'claude',
      accounts: [
        { n: 1, name: 'lt-1', enabled: true, active: true, state: 'busy', session: { pct: 12, resetsAt: null }, weekly: { pct: 45, resetsAt: null } },
        { n: 2, name: 'lt-2', enabled: true, active: false, state: 'ready', session: { pct: 30, resetsAt: null }, weekly: { pct: 60, resetsAt: null } },
      ],
    }));
  });
  await new Promise(resolve => server.listen(0, host, resolve));
  const dir = mkdtempSync(join(tmpdir(), 'tp-bom-sl-'));
  try {
    const base = `http://${host}:${server.address().port}`;
    const cfgPath = join(dir, 'teamclaude.json');
    const cachePath = join(dir, 'cache.json');
    writeFileSync(cfgPath, `\uFEFF${JSON.stringify({
      provider: 'anthropic',
      proxy: { port: 9 },
      accounts: [],
      client: { url: base, token: REMOTE_KEY },
    })}\n`);
    writeFileSync(join(dir, 'bom-own.json'), '\uFEFF{"accounts":[{"name":"a","quota":{}}]}\n');

    assert.equal(R.readJson(cfgPath).client.url, base);
    assert.equal(R.readOwnJson(join(dir, 'bom-own.json')).accounts[0].name, 'a');

    // Bare `claude` (no ANTHROPIC_BASE_URL, no `teamclaude` on PATH, no local proxy): reads config.client directly.
    const env = {
      TEAMCLAUDE_CONFIG: cfgPath,
      TC_SL_CACHE_FILE: cachePath,
      TC_SL_CACHE_TTL: '60',
      PATH: '/usr/bin:/bin',
      ANTHROPIC_BASE_URL: '',
      ANTHROPIC_API_KEY: '',
    };
    const out = await runStatusLine('{"model":{"display_name":"Opus 5.5"}}', env);
    assert.equal(out.code, 0, out.stderr);
    assert.match(out.stdout, /^Opus 5\.5\n {5}FLEET/);
    assert.match(out.stdout, /> 1\. lt-1 /);
    assert.doesNotMatch(out.stdout, /teamclaude not installed/);
    assert.deepEqual(seen, [{ url: '/teamproxy/status', key: REMOTE_KEY }]);
    assert.ok(!readFileSync(cachePath, 'utf8').includes(REMOTE_KEY), 'client token must never be cached');

    // Second render hits the cache.
    const cachedOut = await runStatusLine('{"model":{"display_name":"Opus 5.5"}}', env);
    assert.equal(cachedOut.code, 0, cachedOut.stderr);
    assert.match(cachedOut.stdout, /> 1\. lt-1 /);
    assert.equal(seen.length, 1);

    // An explicit ANTHROPIC_BASE_URL pointing at a failing remote must NOT fall back to a different config.client.
    const failing = http.createServer((_req, res) => { res.writeHead(500); res.end(); });
    await new Promise(resolve => failing.listen(0, host, resolve));
    try {
      const failBase = `http://${host}:${failing.address().port}`;
      const explicitFail = await runStatusLine('{}', {
        ...env,
        TC_SL_CACHE_FILE: join(dir, 'cache2.json'),
        TC_SL_CACHE_TTL: '0',
        ANTHROPIC_BASE_URL: failBase,
        ANTHROPIC_API_KEY: 'other-key-0123456789',
      });
      assert.equal(explicitFail.stdout, 'teamclaude not installed\n');
      assert.equal(seen.length, 1, 'config.client was not queried when an explicit remote failed');
    } finally {
      failing.closeAllConnections();
      failing.close();
    }
  } finally {
    server.closeAllConnections();
    server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test('install-win.mjs accepts a valid UTF-8 BOM-prefixed pool config', () => {
  const dir = mkdtempSync(join(tmpdir(), 'tp-bom-win-'));
  try {
    const home = join(dir, 'home');
    const localAppData = join(dir, 'localappdata');
    const fake = join(dir, 'fake');
    mkdirSync(join(home, '.config'), { recursive: true });
    mkdirSync(localAppData, { recursive: true });
    mkdirSync(fake, { recursive: true });
    writeFileSync(
      join(home, '.config', 'teamagy.json'),
      `\uFEFF${JSON.stringify({ provider: 'agy', proxy: { port: 3458, host: '127.0.0.1' }, accounts: [] })}\n`,
    );
    const res = spawnSync(process.execPath, [INSTALL_WIN_JS, '--pools', 'agy', '--no-start', '--dry-run'], {
      encoding: 'utf8',
      env: {
        ...process.env,
        TEAMPROXY_APP_PLATFORM: 'win32',
        TEAMPROXY_WIN_SCHTASKS: FAKE_SCHTASKS,
        FAKE_SCHTASKS_DIR: fake,
        USERPROFILE: home,
        LOCALAPPDATA: localAppData,
        HOME: home,
        USERNAME: 'ciner',
        USERDOMAIN: 'PC',
      },
      timeout: 15_000,
    });
    assert.equal(res.status, 0, res.stdout + res.stderr);
    assert.match(res.stdout, /teamagy: 설정 .* 그대로/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('auth file parsers and approveClaudeApiKey tolerate UTF-8 BOM', async () => {
  assert.deepEqual(parseAgyStoredLogin('\uFEFF{"token":{"access_token":"a"}}'), { token: { access_token: 'a' } });
  const grok = parseGrokAuthFile('\uFEFF{"https://accounts.x.ai::client":{"key":"tok","refresh_token":"ref"}}', 'client');
  assert.equal(grok.accessToken, 'tok');
  const cursor = parseCursorAuthFile('\uFEFF{"accessToken":"cur-tok","refreshToken":"cur-ref"}');
  assert.equal(cursor.accessToken, 'cur-tok');

  const dir = mkdtempSync(join(tmpdir(), 'tp-bom-claudejson-'));
  try {
    const p = join(dir, '.claude.json');
    writeFileSync(p, '\uFEFF{"numStartups":1}\n');
    const res = await approveClaudeApiKey('sk-remote-token-0123456789abcdef', p);
    assert.equal(res.error, undefined);
    assert.equal(res.changed, true);
    const saved = JSON.parse(readFileSync(p, 'utf8'));
    assert.equal(saved.numStartups, 1);
    assert.ok(saved.customApiKeyResponses.approved.includes('oken-0123456789abcdef'.slice(-20)));
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
