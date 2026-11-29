// Ports for tests. Several `npm test` runs share one machine (and one run runs files in parallel), so a port
// picked by "listen on 0, read the number, close" can be taken by someone else before the test uses it: the
// server then fails to start or, worse, the test talks to another test's server. So:
//   listen(server)          a server the test starts itself listens on 0 and reports the port it got;
//   serveOnFreePort(launch) a server whose port must be written into its config is started, proven to own
//                           that port, and started again on a new port when someone else holds it;
//   CLOSED_PORT             a port where nothing listens, for a config whose server never starts.
import net from 'node:net';
import { after } from 'node:test';
import { readFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { stopChild } from './stop-child.js';

// Only for a config whose server never starts. listen(0) never hands out a port below 1024, so no test server gets
// it by chance; but a server started on it can bind it — macOS lets an unprivileged process listen on `::` below
// 1024 (127.0.0.1 is refused) and a config without proxy.host listens on every interface — and then another
// test that counts on ECONNREFUSED here talks to that server. 4 is unassigned and, unlike 9 (discard), not on
// fetch's bad-port list: a fetch there fails with ECONNREFUSED, as at any closed port.
export const CLOSED_PORT = 4;

// A test that fails before its own close() leaves its servers listening, and one with a stalled upstream stream
// keeps the test file's process alive: `npm test` then hangs until it is killed (2026-11-29: concurrency.test.js,
// an 80 ms assumption failed under load and the file ran into the 1200 s cap). Every server listened through here is
// tracked, and whatever is still open when the file's tests end is closed — connections first.
const openServers = new Set();
after(() => {
  for (const server of openServers) {
    server.closeAllConnections?.();
    server.close(() => {});
  }
  openServers.clear();
});

/** Listen on `port` (0 = the kernel picks) and resolve with the port; reject (and close) when it cannot. */
export function listenOn(server, port, host = '127.0.0.1') {
  return new Promise((resolve, reject) => {
    const failed = err => { server.close(() => {}); reject(err); };
    server.once('error', failed);
    server.listen(port, host, () => {
      server.off('error', failed);
      openServers.add(server);
      server.once('close', () => openServers.delete(server));
      resolve(server.address().port);
    });
  });
}

export const listen = (server, host) => listenOn(server, 0, host);

/**
 * For a launch whose server ends by itself (e.g. no accounts): it lost the port when its output says so, and
 * throwing EADDRINUSE makes serveOnFreePort start it again on a new port.
 */
export function throwIfPortTaken(output) {
  if (/is already in use|A server is already running/.test(output)) throw Object.assign(new Error(output), { code: 'EADDRINUSE' });
}

// A file being written can be read half-done: that reads as "not there yet".
const readJson = path => readFile(path, 'utf8').then(text => JSON.parse(text)).catch(() => null);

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
 * A launch that does not end up owning its port is stopped and repeated on a new port, up to `tries` times.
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
    // Not "is the port held now?": the process that took it may already have let it go. A server that cannot
    // start at all fails every attempt the same way and is reported after the last one.
    if (attempt >= tries) {
      throw new Error(`the server for ${configPath} did not take a port in ${tries} attempts (last ${port}, exit ${child?.exitCode ?? child?.signalCode ?? 'none'})`);
    }
  }
}
