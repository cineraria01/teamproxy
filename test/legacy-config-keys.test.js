import { test } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { access, chmod, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn } from 'node:child_process';
import { setTimeout as delay } from 'node:timers/promises';
import { stopChild } from './helpers/stop-child.js';

const entry = fileURLToPath(new URL('../src/index.js', import.meta.url));
// The terminal-tab session rescue was removed on 2026-11-29; machines' configs still carry its two keys.
const TAB_CLI = ['c', 'mux'].join('');
const RESCUE_KEY = `${TAB_CLI}SessionRescue`;
const RESCUE_INTERVAL_KEY = `${TAB_CLI}SessionRescueIntervalMs`;

async function unusedPort() {
  const holder = http.createServer();
  holder.listen(0, '127.0.0.1');
  await new Promise(resolve => holder.once('listening', resolve));
  const { port } = holder.address();
  await new Promise(resolve => holder.close(resolve));
  return port;
}

async function waitForStatus(port, timeoutMs = 8000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`);
      if (response.ok) return response.json();
    } catch {}
    await delay(25);
  }
  throw new Error('proxy did not start');
}

async function exists(path) {
  try {
    await access(path);
    return true;
  } catch {
    return false;
  }
}

for (const rescue of [false, true]) {
  test(`a config still holding the removed tab-rescue keys (${rescue}) starts the server as usual and stays untouched`, { timeout: 20000 }, async () => {
    // Given
    const dir = await mkdtemp(join(tmpdir(), 'teamclaude-legacy-keys-'));
    const home = join(dir, 'home');
    await mkdir(home);
    const configPath = join(dir, 'config.json');
    const tabLog = join(dir, 'tab-cli.json');
    await writeFile(join(dir, TAB_CLI), `#!/usr/bin/env node
import { writeFileSync } from 'node:fs';
writeFileSync(process.env.TAB_CLI_LOG, JSON.stringify(process.argv.slice(2)));
`);
    await chmod(join(dir, TAB_CLI), 0o755);
    const port = await unusedPort();
    const configText = `${JSON.stringify({
      proxy: { port, apiKey: 'tc-test' },
      upstream: 'http://127.0.0.1:9',
      activeWarmup: false,
      tokenRefreshIntervalMs: 0,
      [RESCUE_KEY]: rescue,
      [RESCUE_INTERVAL_KEY]: 1000,
      accounts: [{ name: 'api-test', type: 'apikey', apiKey: 'test-api-key' }],
    }, null, 2)}\n`;
    await writeFile(configPath, configText);
    const child = spawn(process.execPath, [entry, 'server'], {
      env: {
        ...process.env,
        HOME: home,
        PATH: `${dir}:${process.env.PATH}`,
        TEAMCLAUDE_CONFIG: configPath,
        TAB_CLI_LOG: tabLog,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let output = '';
    child.stdout.on('data', chunk => { output += chunk; });
    child.stderr.on('data', chunk => { output += chunk; });

    try {
      // When
      const status = await waitForStatus(port);
      await delay(1500);

      // Then
      assert.equal(status.accounts.length, 1, output);
      assert.equal(await readFile(configPath, 'utf8'), configText);
      assert.doesNotMatch(output, new RegExp(`${TAB_CLI}|SessionRescue|unknown|ignored`, 'i'));
      assert.equal(await exists(tabLog), false);
    } finally {
      await stopChild(child);
      await rm(dir, { recursive: true, force: true });
    }
  });
}
