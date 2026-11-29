import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { once } from 'node:events';
import { access, chmod, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { spawn, spawnSync } from 'node:child_process';

const entry = fileURLToPath(new URL('../src/index.js', import.meta.url));
const SESSION_ID = '01900000-0000-7000-8000-000000000001';
// The terminal app whose tab checkpoint `codex resume` used to read (removed 2026-11-29). A fake of it sits on PATH
// with its tab variable set, so every test also shows the launcher never asks it anything.
const TAB_CLI = ['c', 'mux'].join('');
const TAB_SURFACE_ENV = [TAB_CLI.toUpperCase(), 'SURFACE', 'ID'].join('_');
const NEEDS_ID = /\[TeamCodex\] 세션 ID가 필요합니다 — teamcodex resume <ID>/;

async function fixture({ port = 4567, codexExits = [0] } = {}) {
  const dir = await mkdtemp(join(tmpdir(), 'teamcodex-resume-'));
  const codexLog = join(dir, 'codex.jsonl');
  const tabLog = join(dir, 'tab-cli.json');
  await writeFile(join(dir, 'codex'), `#!/usr/bin/env node
import { appendFileSync, readFileSync } from 'node:fs';
// The status-line version probe (test/pool-statusline.test.js): too old, so no provider; not a launch.
if (process.argv[2] === '--version') { console.log('codex-cli 0.1.0'); process.exit(0); }
let calls = 0;
try { calls = readFileSync(process.env.CODEX_LOG, 'utf8').split('\\n').filter(Boolean).length; } catch {}
appendFileSync(process.env.CODEX_LOG, JSON.stringify({
  args: process.argv.slice(2),
  openaiValue: process.env[['OPENAI', 'API', 'KEY'].join('_')] ?? null,
  codexKeyValue: process.env[['CODEX', 'API', 'KEY'].join('_')] ?? null,
  codexSessionValue: process.env[['CODEX', 'ACCESS', 'TOKEN'].join('_')] ?? null,
}) + '\\n');
const exits = JSON.parse(process.env.CODEX_EXITS);
process.exit(exits[Math.min(calls, exits.length - 1)]);
`);
  await writeFile(join(dir, TAB_CLI), `#!/usr/bin/env node
import { writeFileSync } from 'node:fs';
writeFileSync(process.env.TAB_CLI_LOG, JSON.stringify(process.argv.slice(2)));
process.stdout.write(JSON.stringify({ resume_binding: { kind: 'codex', checkpoint_id: '${SESSION_ID}' } }));
`);
  await Promise.all([
    chmod(join(dir, 'codex'), 0o755),
    chmod(join(dir, TAB_CLI), 0o755),
    writeFile(join(dir, 'teamcodex.json'), JSON.stringify({
      provider: 'codex',
      proxy: { port, apiKey: 'proxy-key' },
    })),
  ]);
  return {
    dir,
    tabLog,
    async invocations() {
      try {
        return (await readFile(codexLog, 'utf8')).split('\n').filter(Boolean).map(line => JSON.parse(line));
      } catch {
        return [];
      }
    },
    env: {
      ...process.env,
      PATH: `${dir}:${process.env.PATH}`,
      TEAMCODEX_CODEX_BIN: join(dir, 'codex'),
      TEAMCLAUDE_CONFIG: join(dir, 'teamcodex.json'),
      CODEX_LOG: codexLog,
      CODEX_EXITS: JSON.stringify(codexExits),
      TAB_CLI_LOG: tabLog,
      [TAB_SURFACE_ENV]: 'surface-1',
      [['OPENAI', 'API', 'KEY'].join('_')]: 'must-not-reach-child',
      [['CODEX', 'API', 'KEY'].join('_')]: 'must-not-reach-child',
      [['CODEX', 'ACCESS', 'TOKEN'].join('_')]: 'must-not-reach-child',
    },
  };
}

async function exists(path) {
  try {
    await access(path);
    return true;
  } catch {
    return false;
  }
}

// The launcher reads its crash receipt from the proxy port, so the child must run while this process serves it.
async function runAsync(args, env) {
  const child = spawn(process.execPath, [entry, ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let stderr = '';
  child.stderr.on('data', chunk => { stderr += chunk; });
  child.stdout.resume();
  const [status] = await once(child, 'exit');
  return { status, stderr };
}

async function receiptServer(sessionId) {
  const server = http.createServer((req, res) => {
    if (req.method === 'POST' && req.url === '/teamclaude/codex-recovery/consume') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ sessionId }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server;
}

function resumeTail(args) {
  const index = args.indexOf('resume');
  return index === -1 ? [] : args.slice(index, index + 2);
}

test('codex resume launches an explicit session through TeamCodex', async () => {
  // Given
  const fx = await fixture();

  try {
    // When
    const result = spawnSync(
      process.execPath,
      [entry, 'codex', 'resume', SESSION_ID, '-c', 'model="gpt-5"'],
      { encoding: 'utf8', env: fx.env },
    );

    // Then
    assert.equal(result.status, 0, result.stderr);
    assert.equal(await exists(fx.tabLog), false);
    const [child, ...more] = await fx.invocations();
    assert.equal(more.length, 0);
    const providerIndex = child.args.indexOf('model_provider="teamcodex_proxy"');
    const modelIndex = child.args.indexOf('model="gpt-5"');
    assert.deepEqual(resumeTail(child.args), ['resume', SESSION_ID]);
    assert.ok(providerIndex > modelIndex);
    assert.equal(child.openaiValue, null);
    assert.equal(child.codexKeyValue, null);
    assert.equal(child.codexSessionValue, null);
  } finally {
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('codex resume rejects options that bypass TeamCodex provider routing', async () => {
  // Given
  const fx = await fixture();
  const unsafeArgs = [
    ['--remote', 'ws://127.0.0.1:9999'],
    ['--remote=ws://127.0.0.1:9999'],
    ['--remote-auth-token-env', 'REMOTE_TOKEN'],
    ['--remote-auth-token-env=REMOTE_TOKEN'],
    ['--oss'],
    ['--local-provider', 'ollama'],
    ['--local-provider=ollama'],
  ];

  try {
    for (const args of unsafeArgs) {
      // When
      const result = spawnSync(
        process.execPath,
        [entry, 'codex', 'resume', SESSION_ID, ...args],
        { encoding: 'utf8', env: fx.env },
      );

      // Then
      assert.notEqual(result.status, 0, args.join(' '));
      assert.match(result.stderr, /bypasses TeamCodex provider routing/);
      assert.deepEqual(await fx.invocations(), []);
    }
  } finally {
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('codex resume without a session ID asks for one and never picks a session itself', async () => {
  // Given
  const fx = await fixture();

  try {
    for (const args of [[], ['--'], ['--', '-c', 'model="gpt-5"'], ['-c', 'model="gpt-5"'], ['--last']]) {
      // When
      const result = spawnSync(
        process.execPath,
        [entry, 'codex', 'resume', ...args],
        { encoding: 'utf8', env: fx.env },
      );

      // Then
      assert.equal(result.status, 1, `${args.join(' ')}: ${result.stderr}`);
      assert.match(result.stderr, NEEDS_ID);
      assert.deepEqual(await fx.invocations(), [], args.join(' '));
      assert.equal(await exists(fx.tabLog), false, args.join(' '));
    }
  } finally {
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('codex resume still refuses a session ID that is not a UUID', async () => {
  // Given
  const fx = await fixture();

  try {
    // When
    const result = spawnSync(
      process.execPath,
      [entry, 'codex', 'resume', 'not-a-codex-session-id'],
      { encoding: 'utf8', env: fx.env },
    );

    // Then
    assert.equal(result.status, 1);
    assert.match(result.stderr, /\[TeamCodex\] Invalid Codex SESSION_ID\./);
    assert.deepEqual(await fx.invocations(), []);
    assert.equal(await exists(fx.tabLog), false);
  } finally {
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('a crashed codex resume of an exact ID resumes that session once', async () => {
  // Given
  const server = await receiptServer(SESSION_ID);
  const fx = await fixture({ port: server.address().port, codexExits: [1, 0] });

  try {
    // When
    const result = await runAsync(['codex', 'resume', SESSION_ID, '-c', 'model="gpt-5"'], fx.env);

    // Then
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stderr, /resuming its trusted exact session once/);
    const invocations = await fx.invocations();
    assert.equal(invocations.length, 2);
    assert.deepEqual(resumeTail(invocations[1].args), ['resume', SESSION_ID]);
    assert.ok(invocations[1].args.includes('model="gpt-5"'));
    assert.equal(await exists(fx.tabLog), false);
  } finally {
    server.close();
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('a wall-clock step while the launcher reads its crash receipt still resumes the session (monotonic 5 s)', async () => {
  // Given: every Date.now() in the launcher reads 3 s later than the one before (a WSL clock step on every call).
  const server = await receiptServer(SESSION_ID);
  const fx = await fixture({ port: server.address().port, codexExits: [1, 0] });
  const jump = join(fx.dir, 'wall-step.mjs');
  await writeFile(jump, 'const real = Date.now; let n = 0; Date.now = () => real() + 3000 * n++;\n');

  try {
    // When
    const result = await runAsync(['codex', 'resume', SESSION_ID],
      { ...fx.env, NODE_OPTIONS: `${process.env.NODE_OPTIONS || ''} --import=${pathToFileURL(jump).href}`.trim() });

    // Then
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stderr, /resuming its trusted exact session once/);
    assert.equal((await fx.invocations()).length, 2);
  } finally {
    server.close();
    await rm(fx.dir, { recursive: true, force: true });
  }
});

test('a crashed codex run without an exact resume ID is never resumed', async () => {
  // Given: the proxy holds a receipt, but the launch named no session.
  const server = await receiptServer(SESSION_ID);
  const fx = await fixture({ port: server.address().port, codexExits: [1, 0] });

  try {
    // When
    const result = await runAsync(['codex', 'run', '--', 'exec', 'probe'], fx.env);

    // Then
    assert.equal(result.status, 1, result.stderr);
    assert.doesNotMatch(result.stderr, /resuming/);
    const invocations = await fx.invocations();
    assert.equal(invocations.length, 1);
    assert.deepEqual(resumeTail(invocations[0].args), []);
    assert.equal(await exists(fx.tabLog), false);
  } finally {
    server.close();
    await rm(fx.dir, { recursive: true, force: true });
  }
});
