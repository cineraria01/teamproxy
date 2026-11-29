import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { CLOSED_PORT, serveOnFreePort } from './helpers/ports.js';
import { stopChild } from './helpers/stop-child.js';

const cliPath = fileURLToPath(new URL('../src/index.js', import.meta.url));

async function startServer(host, port) {
  const dir = await mkdtemp(join(tmpdir(), 'teamclaude-host-'));
  const configPath = join(dir, 'config.json');
  await writeFile(configPath, JSON.stringify({
    proxy: { port, apiKey: 'tc-test', ...(host ? { host } : {}) },
    upstream: 'http://127.0.0.1:9',
    activeWarmup: false,
    accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'sk-ant-test' }],
  }));
  const child = spawn(process.execPath, [cliPath, 'server'], {
    env: { ...process.env, TEAMCLAUDE_PROVIDER: 'anthropic', TEAMCLAUDE_CONFIG: configPath },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', chunk => { stderr += chunk; });
  return { child, port, configPath, stderr: () => stderr };
}

async function waitStatus(port) {
  for (let i = 0; i < 100; i += 1) {
    const ok = await new Promise(resolve => {
      http.get({ host: '127.0.0.1', port, path: '/teamclaude/status' }, res => {
        res.resume();
        resolve(true);
      }).on('error', () => resolve(false));
    });
    if (ok) return true;
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  return false;
}

test('proxy.host is the bind address: loopback serves, a non-local address fails to bind', async () => {
  // The bind fails, so nothing ever serves CLOSED_PORT; a picked port could be another test's server.
  const bad = await startServer('203.0.113.1', CLOSED_PORT); // TEST-NET-3, never a local interface
  const [code] = await once(bad.child, 'exit');
  assert.equal(code, 1);
  assert.match(bad.stderr(), /Failed to listen on port \d+: .*(EADDRNOTAVAIL|203\.0\.113\.1)/);

  const ok = await serveOnFreePort(port => startServer('127.0.0.1', port));
  try {
    assert.equal(await waitStatus(ok.port), true, ok.stderr());
  } finally {
    await stopChild(ok.child); // a server that already ended has no 'exit' left to wait for
  }
});
