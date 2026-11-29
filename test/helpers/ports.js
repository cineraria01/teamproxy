// Ports for tests. Several `npm test` runs share one machine (and one run runs files in parallel), so a port
// picked by "listen on 0, read the number, close" can be taken by someone else before the test uses it: the
// server then fails to start or, worse, the test talks to another test's server. So:
//   listen(server)          a server the test starts itself listens on 0 and reports the port it got;
//   serveOnFreePort(launch) a server whose port must be written into its config is started, proven to own
//                           that port, and started again on a new port when someone else holds it;
//   CLOSED_PORT             a port where nothing listens, for a config whose server never starts.
import net from 'node:net';
import { readFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { stopChild } from './stop-child.js';

// listen(0) never hands out a port below 1024, so no test server can take this one. 4 is unassigned and, unlike
// 9 (discard), not on fetch's bad-port list: a fetch there fails with ECONNREFUSED, as at any closed port.
export const CLOSED_PORT = 4;

/** Listen on `port` (0 = the kernel picks) and resolve with the port; reject (and close) when it cannot. */
export function listenOn(server, port, host = '127.0.0.1') {
  return new Promise((resolve, reject) => {
    const failed = err => { server.close(() => {}); reject(err); };
    server.once('error', failed);
    server.listen(port, host, () => {
      server.off('error', failed);
      resolve(server.address().port);
    });
  });
}

export const listen = (server, host) => listenOn(server, 0, host);

function inUse(port) {
  return new Promise(resolve => {
    const socket = net.connect({ port, host: '127.0.0.1', timeout: 1000 });
    const done = value => { socket.destroy(); resolve(value); };
    socket.once('connect', () => done(true));
    socket.once('error', () => done(false));
    socket.once('timeout', () => done(true));
  });
}

const readJson = path => readFile(path, 'utf8').then(JSON.parse, () => null);

// 'ours' = the state file beside our config records this port AND 127.0.0.1:port answers with that state's
// lifecycle id; 'theirs' = something else answers there; null = not up yet. The state file alone is not enough:
// on macOS a server binding every interface still starts when another process holds 127.0.0.1 on the same port,
// and 127.0.0.1 then reaches the other process.
async function owner(configPath, port) {
  const state = await readJson(configPath.replace(/\.json$/, '') + '.server.json');
  if (state?.port !== port || !state.lifecycle?.id) return null;
  const apiKey = (await readJson(configPath))?.proxy?.apiKey;
  if (!apiKey) throw new Error(`serveOnFreePort: ${configPath} needs a proxy.apiKey to ask the server who it is`);
  try {
    const res = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      headers: { 'x-api-key': apiKey, 'x-teamcodex-status-identity': '1' }, signal: AbortSignal.timeout(2000),
    });
    const body = res.ok ? await res.json().catch(() => null) : null;
    return body?.lifecycleId === state.lifecycle.id ? 'ours' : 'theirs';
  } catch {
    return null;
  }
}

/**
 * Start a server whose port goes into its config. `launch(port)` writes the config (with a proxy.apiKey) and
 * starts the server, returning either `{ configPath, child, ... }` for a CLI server (`child` may be a `run` that
 * auto-starts it) — ours once it answers 127.0.0.1:port as the server of that config — or anything else once its own
 * `listenOn(server, port)` succeeded (an in-process server; EADDRINUSE from it means try another port).
 * A launch that lost the port to another process is stopped and repeated on a new port; anything else throws.
 * Resolves with `{ port, ...whatLaunchReturned }`.
 */
export async function serveOnFreePort(launch, { timeoutMs = 15_000, tries = 5 } = {}) {
  for (let attempt = 1; ; attempt++) {
    const probe = net.createServer();
    const port = await listen(probe);
    await new Promise(resolve => probe.close(resolve));
    let launched;
    try {
      launched = await launch(port);
    } catch (err) {
      if (err?.code === 'EADDRINUSE' && attempt < tries) continue;
      throw err;
    }
    if (!launched?.configPath) return { ...launched, port };
    const { child, configPath } = launched;
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const who = await owner(configPath, port);
      if (who === 'ours') return { ...launched, port };
      if (who === 'theirs' || child?.exitCode != null || child?.signalCode != null || Date.now() > deadline) break;
      await delay(25);
    }
    if (child) await stopChild(child);
    const taken = await inUse(port);
    if (!taken || attempt >= tries) {
      throw new Error(`the server for ${configPath} did not take port ${port} (${taken ? 'another process holds it' : `exit ${child?.exitCode ?? child?.signalCode ?? 'none'}`}, attempt ${attempt})`);
    }
  }
}
