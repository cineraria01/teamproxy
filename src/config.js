import { readFile, readdir, mkdir, rmdir, rm, open, rename, link } from 'node:fs/promises';
import { existsSync, mkdirSync, openSync, writeSync, fsyncSync, closeSync, renameSync, rmSync, readdirSync, appendFileSync, statSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { homedir } from 'node:os';
import { randomBytes } from 'node:crypto';
import { format } from 'node:util';
import { importCredentials, normalizeExpiresAt } from './oauth.js';
import { importCodexCredentials } from './codex.js';
import { normalizeSubscriptionCancellation } from './subscription.js';

const DEFAULT_TOKEN_REFRESH_INTERVAL_MS = 300_000;
const MIN_TOKEN_REFRESH_INTERVAL_MS = 60_000;
const DEFAULT_CONTINUITY_MAX_WAIT_MS = 15 * 60 * 1000;

function stripUtf8Bom(text) {
  return String(text).replace(/^\uFEFF/, '');
}

export function parseJsonText(text) {
  return JSON.parse(stripUtf8Bom(text));
}

export function normalizeTokenRefreshIntervalMs(value) {
  if (!Number.isFinite(value)) return DEFAULT_TOKEN_REFRESH_INTERVAL_MS;
  if (value <= 0) return 0;
  return Math.max(MIN_TOKEN_REFRESH_INTERVAL_MS, value);
}

export function normalizeContinuityMaxWaitMs(value) {
  if (!Number.isFinite(value)) return DEFAULT_CONTINUITY_MAX_WAIT_MS;
  if (value <= 0) return 0;
  return Math.max(1, Math.floor(value));
}

export const MIN_NODE_MAJOR = 26;

export function parseNodeMajor(version) {
  const match = String(version ?? '').trim().match(/^v?(\d+)(?:\.|-|$)/);
  return match ? Number(match[1]) : null;
}

// Test-only override under `node --test` (mirrors src/platform.js TEAMPROXY_APP_PLATFORM).
export function runtimeNodeVersion(env = process.env, fallback = process.versions.node) {
  return (env.NODE_TEST_CONTEXT && env.TEAMPROXY_NODE_VERSION) || fallback;
}

export function nodeVersionError(version = runtimeNodeVersion()) {
  const major = parseNodeMajor(version);
  if (major !== null && major >= MIN_NODE_MAJOR) return null;
  const raw = String(version ?? '').trim();
  const shown = raw ? (raw.startsWith('v') ? raw : `v${raw}`) : 'unknown';
  return `Node ${MIN_NODE_MAJOR}+ required (current: ${shown}) — install Node ${MIN_NODE_MAJOR} on this machine and point the wrapper at it. / `
    + `Node ${MIN_NODE_MAJOR} 이상이 필요합니다(현재: ${shown}) — 이 기계에 Node ${MIN_NODE_MAJOR}을 깔고 래퍼가 그 node를 가리키게 하세요.`;
}

export function assertSafeProxyConfig(config) {
  if (typeof config?.proxy?.apiKey !== 'string' || config.proxy.apiKey.trim() === '') {
    throw new Error('Server startup requires a non-empty proxy.apiKey.');
  }
}

// Windows: an antivirus scanner or the search indexer briefly holding the target makes rename
// fail with EPERM/EBUSY/EACCES. Retry with a growing pause (about 1.4 s in all) before giving up.
// Elsewhere those codes are real permission errors and fail at once (`retry` is on for win32 only).
const RENAME_RETRY_CODES = new Set(['EPERM', 'EBUSY', 'EACCES']);
const RENAME_ATTEMPTS = 8;
const renameDelayMs = attempt => 50 * attempt;
const RETRY_RENAME = process.platform === 'win32';

export async function renameWithRetry(from, to, renameFn = rename, retry = RETRY_RENAME) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      return await renameFn(from, to);
    } catch (err) {
      if (!retry || attempt >= RENAME_ATTEMPTS || !RENAME_RETRY_CODES.has(err.code)) throw err;
      await new Promise(done => setTimeout(done, renameDelayMs(attempt)));
    }
  }
}

export function renameWithRetrySync(from, to, renameFn = renameSync, retry = RETRY_RENAME) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      return renameFn(from, to);
    } catch (err) {
      if (!retry || attempt >= RENAME_ATTEMPTS || !RENAME_RETRY_CODES.has(err.code)) throw err;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, renameDelayMs(attempt));
    }
  }
}

async function syncParentDirectory(path) {
  if (process.platform === 'win32') return;
  const directory = await open(dirname(path), 'r');
  try {
    await directory.sync();
  } finally {
    await directory.close();
  }
}

// Every persistent file here is written via write-to-temp → fsync → rename.
// A plain in-place write truncates first, so a process death mid-write (OOM
// kill, crash, power loss) leaves a 0-byte file — which is exactly how the
// whole account fleet's credentials were lost on 2026-07-27 under memory
// pressure. rename() on the same filesystem is atomic: readers (and the next
// boot) see either the old file or the new one, never a partial.
// `shouldCommit` (optional) is asked right before each rename attempt: false drops the write.
async function writeFileAtomic(path, data, mode = 0o600, shouldCommit = null) {
  const tmp = `${path}.tmp-${process.pid}-${randomBytes(4).toString('hex')}`;
  try {
    const fh = await open(tmp, 'w', mode);
    try {
      await fh.writeFile(data);
      await fh.sync();
    } finally {
      await fh.close();
    }
    await renameWithRetry(tmp, path, shouldCommit ? (from, to) => {
      if (!shouldCommit()) throw Object.assign(new Error('superseded by a newer write'), { code: 'ESUPERSEDED' });
      return rename(from, to);
    } : rename);
    await syncParentDirectory(path);
  } catch (err) {
    await rm(tmp, { force: true }).catch(() => {});
    throw err;
  }
}

const CONFIG_LOCK_TIMEOUT_MS = 120_000;

function isProcessAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

async function readConfigLockClaims(queuePath) {
  let names;
  try {
    names = await readdir(queuePath);
  } catch (err) {
    if (err.code === 'ENOENT') return [];
    throw err;
  }
  const claims = [];
  for (const name of names) {
    if (!name.startsWith('claim-') || !name.endsWith('.json')) continue;
    const claimPath = join(queuePath, name);
    try {
      claims.push({
        ...parseJsonText(await readFile(claimPath, 'utf8')),
        name,
        path: claimPath,
      });
    } catch (err) {
      if (err.code !== 'ENOENT') throw err;
    }
  }
  return claims;
}

/**
 * A filesystem bakery queue serializes stale-lock recovery before any writer
 * inspects or unlinks the shared lock pathname. Claims are uniquely named, so
 * reclaiming a dead process removes only that process's claim — never a live
 * writer that replaced a shared path between a read and an unlink.
 */
async function acquireConfigLockQueue(path, deadline) {
  const queuePath = `${path}.lock-queue`;
  const nonce = randomBytes(12).toString('hex');
  const name = `claim-${process.pid}-${nonce}.json`;
  const claimPath = join(queuePath, name);
  const cleanup = async () => {
    await rm(claimPath, { force: true }).catch(() => {});
    await rmdir(queuePath).catch(() => {});
  };

  // Another writer leaving the queue rmdirs it: that can land between this mkdir and the claim's temp file, or
  // inside the recursive mkdir itself (it then throws ENOENT), so both retry — until the lock's own deadline.
  while (true) {
    try {
      await mkdir(queuePath, { recursive: true });
      await writeFileAtomic(claimPath, JSON.stringify({
        pid: process.pid,
        nonce,
        ticket: null,
      }));
      break;
    } catch (err) {
      if (err.code !== 'ENOENT') throw err;
      if (Date.now() >= deadline) {
        await cleanup();
        throw new Error('Timed out waiting for config lock recovery queue');
      }
    }
  }

  try {
    let ticket = 1;
    for (const claim of await readConfigLockClaims(queuePath)) {
      if (claim.name === name) continue;
      if (!isProcessAlive(claim.pid)) {
        await rm(claim.path, { force: true }).catch(() => {});
      } else if (Number.isInteger(claim.ticket) && claim.ticket >= ticket) {
        ticket = claim.ticket + 1;
      }
    }
    await writeFileAtomic(claimPath, JSON.stringify({ pid: process.pid, nonce, ticket }));

    while (true) {
      let blocked = false;
      for (const claim of await readConfigLockClaims(queuePath)) {
        if (claim.name === name) continue;
        if (!isProcessAlive(claim.pid)) {
          await rm(claim.path, { force: true }).catch(() => {});
          continue;
        }
        if (!Number.isInteger(claim.ticket)
            || claim.ticket < ticket
            || (claim.ticket === ticket && claim.name < name)) {
          blocked = true;
        }
      }
      if (!blocked) return cleanup;
      if (Date.now() >= deadline) {
        throw new Error('Timed out waiting for config lock recovery queue');
      }
      await new Promise(resolve => setTimeout(resolve, 20 + Math.floor(Math.random() * 30)));
    }
  } catch (err) {
    await cleanup();
    throw err;
  }
}

/**
 * Serialize config read-modify-write cycles across processes.
 *
 * The candidate is fully written before link() publishes it as `<config>.lock`,
 * so a crash cannot leave a half-written owner record. A dead owner's lock is
 * recoverable; a live owner is never timed out and stolen.
 */
async function withConfigLock(operation) {
  const path = getConfigPath();
  const lockPath = `${path}.lock`;
  const nonce = randomBytes(12).toString('hex');
  const owner = JSON.stringify({ pid: process.pid, nonce });
  const deadline = Date.now() + CONFIG_LOCK_TIMEOUT_MS;
  await mkdir(dirname(path), { recursive: true });
  const releaseQueue = await acquireConfigLockQueue(path, deadline);

  try {
    while (true) {
      const candidate = `${lockPath}.candidate-${process.pid}-${randomBytes(4).toString('hex')}`;
      await writeFileAtomic(candidate, owner);
      try {
        await link(candidate, lockPath);
        await rm(candidate, { force: true }).catch(() => {});
        break;
      } catch (err) {
        await rm(candidate, { force: true }).catch(() => {});
        if (err.code !== 'EEXIST') throw err;

        let current = null;
        try {
          current = parseJsonText(await readFile(lockPath, 'utf8'));
        } catch (readErr) {
          if (readErr.code === 'ENOENT') continue;
        }
        if (current?.pid && !isProcessAlive(current.pid)) {
          await rm(lockPath, { force: true });
          continue;
        }
        if (Date.now() >= deadline) {
          throw new Error(`Timed out waiting for config lock held by pid ${current?.pid || 'unknown'}`);
        }
        await new Promise(resolve => setTimeout(resolve, 20 + Math.floor(Math.random() * 30)));
      }
    }

    try {
      return await operation();
    } finally {
      try {
        const current = parseJsonText(await readFile(lockPath, 'utf8'));
        if (current.pid === process.pid && current.nonce === nonce) {
          await rm(lockPath, { force: true });
        }
      } catch {}
    }
  } finally {
    await releaseQueue();
  }
}

// Sync twin for the process-'exit' handler, where async I/O never completes.
function syncParentDirectorySync(path) {
  if (process.platform === 'win32') return;
  const fd = openSync(dirname(path), 'r');
  try {
    fsyncSync(fd);
  } finally {
    closeSync(fd);
  }
}

function writeFileAtomicSync(path, data, mode = 0o600) {
  const tmp = `${path}.tmp-${process.pid}-${randomBytes(4).toString('hex')}`;
  try {
    const fd = openSync(tmp, 'w', mode);
    try {
      writeSync(fd, data);
      fsyncSync(fd);
    } finally {
      closeSync(fd);
    }
    renameWithRetrySync(tmp, path);
    syncParentDirectorySync(path);
  } catch (err) {
    try { rmSync(tmp, { force: true }); } catch { /* best-effort */ }
    throw err;
  }
}

export function getConfigPath() {
  if (process.env.TEAMCLAUDE_CONFIG) return process.env.TEAMCLAUDE_CONFIG;
  const configDir = process.env.XDG_CONFIG_HOME || join(homedir(), '.config');
  const provider = process.env.TEAMCLAUDE_PROVIDER;
  const fileName = provider === 'codex' ? 'teamcodex.json'
    : provider === 'agy' ? 'teamagy.json'
      : provider === 'grok' ? 'teamgrok.json'
        : provider === 'cursor' ? 'teambuild.json'
          : 'teamclaude.json';
  return poolConfigPath(configDir, fileName.replace(/\.json$/, ''));
}

// 2026-12-03 the Cursor pool's commands became teambuild (Cursor was renamed Grok Build). A machine that
// scripts/rename-cursor-pool.mjs has not moved yet keeps its config, launchd job / systemd unit and wrapper under
// the old name, so the new code must still find them there (src/platform.js supervisorOf, src/update.js).
export const OLD_POOL_NAMES = Object.freeze({ teambuild: 'teamcursor' });

/** `<dir>/<pool>.json`, or the old name's file while only that one exists. */
export function poolConfigPath(dir, pool) {
  const path = join(dir, `${pool}.json`);
  const old = Object.hasOwn(OLD_POOL_NAMES, pool) ? join(dir, `${OLD_POOL_NAMES[pool]}.json`) : null;
  return old && !existsSync(path) && existsSync(old) ? old : path;
}

// Runtime state for the running server (pid/port), written next to the config so
// `teamcodex status` / `stop` / `restart` can find and signal it without the
// user hunting for the PID. One file per config, so different configs (and ports)
// never collide.
export function getServerStatePath() {
  return getConfigPath().replace(/\.json$/, '') + '.server.json';
}

export async function writeServerState(state) {
  const path = getServerStatePath();
  await mkdir(dirname(path), { recursive: true });
  await writeFileAtomic(path, JSON.stringify(state, null, 2) + '\n');
}

export async function readServerState() {
  try {
    return parseJsonText(await readFile(getServerStatePath(), 'utf-8'));
  } catch {
    return null; // missing or unreadable → treat as "no recorded server"
  }
}

export async function clearServerState() {
  try { await rm(getServerStatePath(), { force: true }); } catch { /* best-effort */ }
}

// Per-account quota snapshot (credential-free), written next to the config so a
// restarted server starts from the last known quota/throttle state instead of a
// blank dashboard. Unlike the server-state file this survives exit on purpose.
export function getQuotaCachePath() {
  return getConfigPath().replace(/\.json$/, '') + '.quota.json';
}

// ── server activity log (`<config>.events.log`) ─────────────

/**
 * The server's activity lines (switches, upstream errors, probe failures, the
 * supervisor's worker restarts and the signal that stopped it) outlive the
 * screen they scroll off: the supervisor and the worker append every console
 * line here, stamped. Past EVENT_LOG_MAX_BYTES the file becomes `.1` (the one
 * old copy kept) and starts again.
 */
export function getEventLogPath() {
  return getConfigPath().replace(/\.json$/, '') + '.events.log';
}

const EVENT_LOG_MAX_BYTES = 5 * 1024 * 1024;
const REDACTED = '[redacted]';
// Same bar as the --log-to dumps (credential headers never written): a
// token-shaped string, or the value of a credential field, never lands here.
const SECRET_PATTERNS = [
  [/((?:^|[^\w-])(?:access_token|refresh_token|id_token|accessToken|refreshToken|idToken|apiKey|api_key|client_secret|clientSecret|password)"?\s*[:=]\s*"?)[^"\s,}&]+/g, `$1${REDACTED}`],
  [/\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}/gi, `$1 ${REDACTED}`],
  [/\bsk-[A-Za-z0-9_-]{16,}/g, REDACTED],
  [/\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*/g, REDACTED],
  [/\bya29\.[A-Za-z0-9._-]+/g, REDACTED],
  [/(^|[^\w/])1\/\/[A-Za-z0-9_-]{16,}/g, `$1${REDACTED}`],
  [/\bGOCSPX-[A-Za-z0-9_-]+/g, REDACTED],
  [/\btc-[A-Za-z0-9_-]{24,}/g, REDACTED],
];

export function redactLogLine(text) {
  let out = String(text);
  for (const [pattern, replacement] of SECRET_PATTERNS) out = out.replace(pattern, replacement);
  return out;
}

const EVENT_LOG_TEE = Symbol('teamproxy.eventLog');

/**
 * Tee console.log/error/warn into the events log as `<ISO time> <role>[pid] <line>`
 * (newlines folded to ⏎, credentials redacted). Call it again right after the
 * TUI takes over the console (it redirects into its activity pane): the TUI's
 * function is teed then, and the one it restores on stop still is. A console
 * function already teed is left alone. A failed write (full disk, read-only
 * folder) is dropped and never reaches the caller.
 */
export function teeConsoleToEventLog(role, { path = getEventLogPath(), maxBytes = EVENT_LOG_MAX_BYTES } = {}) {
  let size = null;
  const append = message => {
    if (!String(message).trim()) return; // a blank banner line says nothing
    try {
      const line = `${new Date().toISOString()} ${role}[${process.pid}] ${redactLogLine(message).replace(/^[\r\n]+|[\r\n]+$/g, '').replace(/[\r\n]+/g, ' ⏎ ')}\n`;
      const bytes = Buffer.byteLength(line);
      if (size == null) { try { size = statSync(path).size; } catch { size = 0; } }
      if (size + bytes > maxBytes) {
        // The other process (supervisor / worker) appends too: rotate only on the real size.
        try { size = statSync(path).size; } catch { size = 0; }
        if (size > 0 && size + bytes > maxBytes) {
          renameSync(path, `${path}.1`);
          size = 0;
        }
      }
      appendFileSync(path, line, { mode: 0o600 });
      size += bytes;
    } catch { /* the log is best-effort */ }
  };
  for (const name of ['log', 'error', 'warn']) {
    const inner = console[name];
    if (inner?.[EVENT_LOG_TEE]) continue;
    const teed = (...args) => {
      append(format(...args));
      return inner.apply(console, args);
    };
    teed[EVENT_LOG_TEE] = true;
    console[name] = teed;
  }
  return append;
}

export async function readQuotaCache() {
  try {
    return parseJsonText(await readFile(getQuotaCachePath(), 'utf-8'));
  } catch {
    return null; // missing or unreadable → start unmeasured, exactly as before
  }
}

// Snapshot order. Async writes (the minute timer) run one at a time. A sync write (reset-credit ledger,
// exit) is newer than any async write still pending or in flight: those drop their write before the
// rename instead of landing an older snapshot over it, and the sync data is written once more behind
// them in case a rename was already under way.
let quotaWriteChain = Promise.resolve();
let quotaSyncWrites = 0;
let quotaAsyncPending = 0;

/** The periodic snapshot: async, so a slow rename (Windows retries) never blocks the event loop. */
export function writeQuotaCache(data) {
  const generation = quotaSyncWrites;
  const current = () => generation === quotaSyncWrites;
  quotaAsyncPending += 1;
  const run = quotaWriteChain.then(async () => {
    try {
      if (!current()) return;
      const path = getQuotaCachePath();
      await mkdir(dirname(path), { recursive: true });
      await writeFileAtomic(path, JSON.stringify(data, null, 2) + '\n', 0o600, current);
    } catch { /* best-effort — a failed or superseded snapshot must never break the proxy */ } finally {
      quotaAsyncPending -= 1;
    }
  });
  quotaWriteChain = run;
  return run;
}

/**
 * Synchronous on purpose: the last write happens inside a process 'exit'
 * handler, where async I/O never completes. The snapshot is small (a few KB).
 */
export function writeQuotaCacheSync(data) {
  const behindAsync = quotaAsyncPending > 0;
  quotaSyncWrites += 1;
  try {
    const path = getQuotaCachePath();
    mkdirSync(dirname(path), { recursive: true });
    writeFileAtomicSync(path, JSON.stringify(data, null, 2) + '\n');
  } catch { /* best-effort — a failed snapshot must never break the proxy */ }
  // Lands after the in-flight one, whatever its rename did (returned for tests; callers need not wait).
  return behindAsync ? writeQuotaCache(data) : undefined;
}

/** Exit: an async snapshot cut short leaves this process's temp file behind; remove it. */
export function removeQuotaTempFilesSync() {
  try {
    const path = getQuotaCachePath();
    const prefix = `${path.slice(dirname(path).length + 1)}.tmp-${process.pid}-`;
    for (const name of readdirSync(dirname(path))) {
      if (name.startsWith(prefix)) rmSync(join(dirname(path), name), { force: true });
    }
  } catch { /* best-effort */ }
}

export function createDefaultConfig() {
  const envProvider = process.env.TEAMCLAUDE_PROVIDER;
  const provider = ['codex', 'agy', 'grok', 'cursor'].includes(envProvider) ? envProvider : 'anthropic';
  return {
    provider,
    proxy: {
      port: { codex: 3457, agy: 3458, grok: 3459, cursor: 3460 }[provider] ?? 3456,
      // Every NEW config (any pool, any first write) listens on loopback only
      // (user decision 2026-11-13). A config without the key keeps the runtime
      // rule (every interface), so existing files behave as before.
      host: '127.0.0.1',
      apiKey: 'tc-' + randomBytes(24).toString('base64url'),
    },
    upstream: provider === 'codex' ? 'https://chatgpt.com/backend-api/codex'
      : provider === 'agy' ? 'https://daily-cloudcode-pa.googleapis.com'
        : provider === 'grok' ? 'https://cli-chat-proxy.grok.com'
          : provider === 'cursor' ? 'https://api2.cursor.sh'
            : 'https://api.anthropic.com',
    switchThreshold: 0.99,
    tokenRefreshIntervalMs: DEFAULT_TOKEN_REFRESH_INTERVAL_MS,
    // Max simultaneous in-flight requests per account before load spreads to the
    // next account (per-account `maxConcurrent` overrides this). All five pools
    // default to 20 (matching Claude's production setting) so parallel subagents,
    // background monitors and control calls stay on the primary account instead
    // of spilling onto a second one.
    maxConcurrentPerAccount: 20,
    // Keep one client connection's sequential requests on the same account so
    // Anthropic's per-account prompt cache stays warm (a session's turns reuse
    // the keep-alive socket). Soft: concurrent overflow still spreads to other
    // accounts. Set false to route every request purely by use-or-lose priority.
    sessionAffinity: true,
    // How long (ms) a request waits for a free slot when every account is at its
    // cap, before returning 429. 0 = never queue.
    overflowQueueTimeoutMs: 15000,
    // Bound requests accepted by the stable supervisor while its worker is
    // still starting or being replaced.
    workerReadyTimeoutMs: 30000,
    // Keep client requests inside the proxy while quota/cooldowns recover rather
    // than surfacing a 429 that interrupts an interactive Claude Code session.
    // A zero max wait retains the legacy fixed retry-count behavior.
    continuityMode: provider === 'codex',
    continuityMaxWaitMs: DEFAULT_CONTINUITY_MAX_WAIT_MS,
    continuityMaxSleepMs: 30000,
    continuityJitterMs: 500,
    // Maximum buffered upstream response per request. Transactional SSE spills
    // to disk after 1 MiB; non-SSE and OAuth responses remain memory-bounded.
    maxResponseBytes: 64 * 1024 * 1024,
    // Process-wide bytes retained across all buffered responses, including
    // transactional SSE spill files and non-SSE/OAuth response bodies.
    maxBufferedResponseBytes: 256 * 1024 * 1024,
    // Total deadline for upstream response headers and buffered response bodies.
    // Long-lived SSE bodies are exempt after their response headers arrive.
    upstreamResponseTimeoutMs: 300000,
    // Hard ceiling for one SSE response even when upstream keepalive/ping chunks
    // keep resetting the idle deadline. This fires before Claude Code's own
    // request timeout so the client receives a retryable overload response.
    streamTotalTimeoutMs: provider === 'anthropic' ? 900000 : null,
    // One alternate account distinguishes a per-account rate cap from a global
    // limit without multiplying one request across the whole fleet.
    rateLimitFailovers: 1,
    // When the whole fleet is out of quota for a requested model, rewrite the
    // request to these fallback models (in order) instead of surfacing the 429.
    // Keys and targets are plain API model IDs (no "[1m]"-style suffixes); a
    // suffixed incoming model falls back to its suffix-stripped entry.
    // e.g. { "claude-fable-5": ["claude-opus-4-8", "claude-sonnet-5"] }
    modelFallbacks: provider === 'codex'
      ? { 'gpt-5.6-sol': ['gpt-5.6-terra'] }
      : {},
    activeWarmup: provider === 'anthropic',
    launchModel: null,
    autoResumeClaude: true,
    claudeAutoResumeMaxRetries: 3,
    claudeAutoResumeBackoffMs: 2000,
    codexFallbackOnExhaustion: false,
    // Codex mode: redeem the account's ChatGPT rate-limit reset credits (the
    // free "Full reset" grants the Codex CLI lists under /usage) automatically
    // when the pool is out of quota. Policy 'fleet' redeems only when NO pooled
    // account can serve (the quota dead end that otherwise fails fast);
    // 'account' additionally redeems on the account that just got an
    // exhaustion 429 and retries it. Per-account cooldown after any attempt;
    // `reserve` keeps that many credits untouched. Ignored unless provider=codex.
    codexResetCredits: false,
    codexResetCreditsPolicy: 'fleet',
    codexResetCreditsCooldownMs: 1800000,
    codexResetCreditsReserve: 0,
    codexResetCreditsTimeoutMs: 10000,
    // Hard caps that bound proxy memory under a request flood.
    overflowQueueMaxDepth: 256,        // max queued requests before 429
    maxRequestBytes: 33554432,         // 32 MiB max buffered request body, else 413
    requestBodyTimeoutMs: 30000,        // total time allowed to receive one request body
    maxBufferedRequestBytes: 268435456, // 256 MiB request-buffer budget
    accounts: [],
  };
}

export async function loadConfig() {
  const path = getConfigPath();
  try {
    return parseJsonText(await readFile(path, 'utf-8'));
  } catch (err) {
    if (err.code === 'ENOENT') return null;
    throw err;
  }
}

export async function loadOrCreateConfig() {
  let config = await loadConfig();
  if (!config) {
    config = await enqueueConfigWrite(() => withConfigLock(async () => {
      // Another process may have created (and populated) the file between the
      // optimistic read above and lock acquisition. Re-read under the lock so a
      // first-run CLI cannot overwrite those newly-added accounts with defaults.
      const existing = await loadConfig();
      if (existing) return existing;
      const created = createDefaultConfig();
      await saveConfigUnlocked(created);
      console.log(`Created config at ${getConfigPath()}`);
      return created;
    }));
  }
  return config;
}

async function saveConfigUnlocked(config) {
  const path = getConfigPath();
  await mkdir(dirname(path), { recursive: true });
  await writeFileAtomic(path, JSON.stringify(config, null, 2) + '\n');
}

/**
 * Atomically update the config: re-reads from disk, calls updater(config),
 * then saves. Returns the updated config. This prevents overwriting changes
 * made by other processes (e.g. `teamcodex import` while the server runs).
 *
 * Calls are SERIALIZED within this process (via the chain below): atomicConfigUpdate
 * re-reads the whole file, mutates, and writes it all back, so two concurrent callers
 * — e.g. a background token refresh and a TUI save/delete — would each read the same
 * snapshot and the later write would clobber the earlier one's change (resurrecting a
 * just-deleted account, or dropping a freshly-refreshed token). The lock above extends
 * the same guarantee across processes, including a running server and concurrent CLI.
 */
let _configWriteChain = Promise.resolve();

function enqueueConfigWrite(run) {
  // Run after the previous cycle settles (success OR failure) so one failed update
  // can't stall the queue; keep the chain itself non-rejecting and surface the
  // result/error only to this caller.
  const result = _configWriteChain.then(run, run);
  _configWriteChain = result.then(() => {}, () => {});
  return result;
}

export function atomicConfigUpdate(updater) {
  return enqueueConfigWrite(() => withConfigLock(async () => {
    const config = await loadConfig() || createDefaultConfig();
    await updater(config);
    await saveConfigUnlocked(config);
    return config;
  }));
}

// ── account identity and credential sync ────────────────────

/**
 * Accounts with two different UUIDs are replacements, even when names match.
 * Name remains the fallback when either side has no stable UUID.
 */
export function sameAccountIdentity(a, b) {
  if (a.accountUuid && b.accountUuid) return a.accountUuid === b.accountUuid;
  return a.name === b.name;
}

export function findConfigAccount(diskConfig, account) {
  return diskConfig.accounts.findIndex(a => sameAccountIdentity(a, account));
}

export function findAccountByIdentity(accounts, account) {
  return accounts.find(candidate => sameAccountIdentity(candidate, account));
}

export function storedCredentialMatches(account, previousTokens) {
  if (!previousTokens) return true;
  return (account.accessToken ?? null) === (previousTokens.accessToken ?? null)
    && (account.refreshToken ?? null) === (previousTokens.refreshToken ?? null);
}

/**
 * The one rule for "the disk credential is older than the live one": both
 * expiries known and the disk's strictly earlier, compared in milliseconds
 * (`expiresAt` arrives in seconds or milliseconds). Used by the disk sync
 * (never apply an older disk credential over the live one) and by the refresh
 * save (a disk one generation behind is our own failed save, not a newer
 * credential from another process).
 */
export function diskIsStaler(diskTokens, liveTokens) {
  const disk = normalizeExpiresAt(diskTokens?.expiresAt);
  const live = normalizeExpiresAt(liveTokens?.expiresAt);
  return Boolean(disk && live && disk < live);
}

export function applyOAuthTokens(account, tokens) {
  account.accessToken = tokens.accessToken;
  account.refreshToken = tokens.refreshToken;
  account.expiresAt = tokens.expiresAt;
  if (tokens.idToken) account.idToken = tokens.idToken;
  if (tokens.accountId) {
    account.accountId = tokens.accountId;
    account.accountUuid = tokens.accountId;
  }
  if (tokens.email) account.email = tokens.email;
  if (tokens.planType) account.planType = tokens.planType;
}

/**
 * Sync accounts from disk config: add new accounts and refresh credentials
 * for existing ones (handles re-imported OAuth tokens, rotated API keys, etc.).
 * Returns the number of new accounts added.
 */
export async function syncAccountsFromDisk(diskConfig, memConfig, accountManager) {
  let added = 0;

  // Disk is authoritative for the account set. Without this removal pass, a CLI
  // `remove` changed only the file while the running worker kept routing traffic
  // through the deleted live credential until a full restart.
  for (let i = memConfig.accounts.length - 1; i >= 0; i--) {
    const memAcct = memConfig.accounts[i];
    const stillOnDisk = diskConfig.accounts.some(a => sameAccountIdentity(a, memAcct));
    if (stillOnDisk) continue;

    const mgr = accountManager.accounts.find(a => sameAccountIdentity(a, memAcct));
    if (mgr) accountManager.removeAccount(mgr.index);
    memConfig.accounts.splice(i, 1);
    console.log(`[TeamClaude] Removed account "${memAcct.name}" from live config`);
  }

  for (const diskAcct of diskConfig.accounts) {
    const memIdx = memConfig.accounts.findIndex(a => sameAccountIdentity(a, diskAcct));

    if (memIdx < 0) {
      // New account discovered on disk — add to running server
      memConfig.accounts.push(diskAcct);
      accountManager.addAccount(diskAcct);
      added++;
      console.log(`[TeamClaude] Picked up new account "${diskAcct.name}" from config`);
      continue;
    }

    const mgr = accountManager.accounts.find(a => sameAccountIdentity(a, diskAcct));

    // Apply enable/disable + priority from disk FIRST — independent of credential
    // re-resolution below. A failed re-import (freshCred null) must NOT strand a
    // `teamcodex disable`/`priority` set while the server runs. setEnabled drains
    // the overflow queue when re-enabling so a freed-up account is used at once.
    if (mgr) {
      const wantEnabled = diskAcct.enabled !== false;
      if (mgr.enabled !== wantEnabled) accountManager.setEnabled(mgr, wantEnabled);
      const diskPriority = Number.isFinite(diskAcct.priority) ? Math.floor(diskAcct.priority) : null;
      if (mgr.priority !== diskPriority) accountManager.setPriority(mgr, diskPriority);
      const diskCancellation = normalizeSubscriptionCancellation(diskAcct.subscriptionCancellation);
      if (JSON.stringify(normalizeSubscriptionCancellation(mgr.subscriptionCancellation))
          !== JSON.stringify(diskCancellation)) {
        accountManager.setSubscriptionCancellation(mgr, diskCancellation, false);
      }
      // Informational plan label (codex usage-limit body); a re-import may have
      // learned it after the live account was constructed.
      if (typeof diskAcct.planType === 'string' && diskAcct.planType && mgr.planType !== diskAcct.planType) {
        mgr.planType = diskAcct.planType;
      }
      if (mgr.provider === 'agy') mgr.projectId = diskAcct.projectId || null;
      if (mgr.provider === 'grok' || mgr.provider === 'cursor') {
        mgr.email = diskAcct.email || null;
        mgr.teamId = diskAcct.teamId || null;
      }
      // A rename on disk (`accounts` names an account by its profile email);
      // the match was by accountUuid, so it is the same account.
      if (mgr.name !== diskAcct.name) mgr.name = diskAcct.name;
      // Mirror the applied state into the in-memory config copy too. Otherwise a
      // later TUI saveConfig (for any unrelated op) would spread the pre-sync
      // enabled/priority over the disk value and silently revert a CLI change.
      // Subscription-lapse flag from disk, both directions: a CLI
      // `subscription <name> disabled|ok` while the server runs must park /
      // free the live account on reload. persist=false — the change came FROM
      // disk, so echoing it back would only churn the config.
      const wantLapsed = diskAcct.subscriptionDisabled === true;
      if (mgr.provider === 'anthropic' && (mgr.subscriptionDisabled === true) !== wantLapsed) {
        accountManager.setSubscriptionDisabled(mgr, wantLapsed, false);
      }
      const memAcct = memConfig.accounts[memIdx];
      if (memAcct) {
        memAcct.name = diskAcct.name;
        if (wantEnabled) delete memAcct.enabled; else memAcct.enabled = false;
        if (diskPriority === null) delete memAcct.priority; else memAcct.priority = diskPriority;
        if (wantLapsed) memAcct.subscriptionDisabled = true; else delete memAcct.subscriptionDisabled;
        if (diskCancellation) memAcct.subscriptionCancellation = diskCancellation;
        else delete memAcct.subscriptionCancellation;
      }
    }

    // Existing account — resolve fresh credentials from disk
    let freshCred = null;
    if (diskAcct.type === 'oauth' && diskAcct.importFrom) {
      try {
        const creds = diskAcct.provider === 'codex'
          ? await importCodexCredentials(diskAcct.importFrom)
          : await importCredentials(diskAcct.importFrom);
        freshCred = {
          accessToken: creds.accessToken,
          refreshToken: creds.refreshToken,
          expiresAt: creds.expiresAt,
          idToken: creds.idToken,
          accountId: creds.accountId,
          planType: creds.planType,
        };
      } catch (err) {
        console.error(`[TeamClaude] Re-import failed for "${diskAcct.name}": ${err.message}`);
      }
    } else if (diskAcct.type === 'oauth' && diskAcct.accessToken) {
      freshCred = {
        accessToken: diskAcct.accessToken,
        refreshToken: diskAcct.refreshToken,
        expiresAt: diskAcct.expiresAt,
        idToken: diskAcct.idToken,
        accountId: diskAcct.accountId,
        planType: diskAcct.planType,
      };
    } else if (diskAcct.type === 'apikey' && diskAcct.apiKey) {
      freshCred = { apiKey: diskAcct.apiKey };
    }

    if (!freshCred || !mgr) continue;

    if (freshCred.accessToken) {
      const changed = mgr.credential !== freshCred.accessToken ||
        mgr.refreshToken !== freshCred.refreshToken ||
        (freshCred.accountId && mgr.accountId !== freshCred.accountId);
      // Don't overwrite in-memory credentials with staler ones from disk
      // (e.g. after a TUI import updated the AM before saveConfig wrote to disk)
      if (changed && !diskIsStaler(freshCred, mgr)) {
        // Only a re-import (`importFrom`) brings a credential the config lacks.
        // One read from the config is already there: saving it again only
        // raced the CAS against itself (a false "Kept newer disk credential").
        const fromConfig = !diskAcct.importFrom;
        accountManager.updateAccountTokens(mgr.index, freshCred, !fromConfig);
        const memAcct = memConfig.accounts[memIdx];
        if (fromConfig && memAcct) applyOAuthTokens(memAcct, freshCred);
        console.log(`[TeamClaude] Refreshed credentials for "${mgr.name}"`);
      }
    } else if (freshCred.apiKey && mgr.credential !== freshCred.apiKey) {
      // The manager heals the park and drains the overflow queue (a field
      // write here left queued requests waiting out their timeout).
      accountManager.updateAccountTokens(mgr.index, { accessToken: freshCred.apiKey }, false);
      const memAcct = memConfig.accounts[memIdx];
      if (memAcct) memAcct.apiKey = freshCred.apiKey;
    }
  }
  return added;
}

/**
 * Where an imported Anthropic OAuth credential goes (CLI `import`/`login`, TUI
 * import). The target is the entry with the profile's `accountUuid`; else an
 * entry already holding the same refresh (or access) token — the same refresh
 * chain, so a failed profile lookup cannot add a second account on it (two
 * accounts rotating one chain revoke each other); else the entry named `name`.
 * The name is `name`, else the profile email, else the target's name, else the
 * first free `account-N`. The new entry keeps the target's routing settings and
 * its `accountUuid` when the profile brought none; `expiresAt` is stored in ms.
 * Returns `{ index, account, previous }`: `index` -1 / `previous` null = append.
 */
export function planOAuthImport(accounts, { name, profile, creds, source }) {
  const uuid = profile?.accountUuid || null;
  let index = uuid ? accounts.findIndex(a => a.accountUuid === uuid) : -1;
  if (index < 0) {
    index = accounts.findIndex(a => a.type === 'oauth'
      && (!uuid || !a.accountUuid)
      && ((creds.refreshToken && a.refreshToken === creds.refreshToken)
        || (creds.accessToken && a.accessToken === creds.accessToken)));
  }
  name ||= profile?.email || (index >= 0 ? accounts[index].name : null);
  if (!name) {
    // First FREE account-N (not `count + 1`, which collides after a delete).
    let n = 1;
    do { name = `account-${n++}`; } while (accounts.some(a => a.name === name));
  }
  if (index < 0) index = accounts.findIndex(a => a.name === name);
  const previous = index >= 0 ? accounts[index] : null;
  const account = {
    name,
    type: 'oauth',
    source,
    accountUuid: uuid || previous?.accountUuid || null,
    accessToken: creds.accessToken,
    refreshToken: creds.refreshToken,
    expiresAt: normalizeExpiresAt(creds.expiresAt),
  };
  // Manual routing settings survive a re-import (the new entry omits them).
  for (const key of ['enabled', 'priority', 'maxConcurrent', 'subscriptionCancellation']) {
    if (previous?.[key] !== undefined) account[key] = previous[key];
  }
  return { index, account, previous };
}

const TOKEN_SAVE_RETRY_MS = 60_000;

/**
 * The server's `onTokenRefresh` callback: persist a refreshed credential to
 * disk (re-read under the lock, identity match), then mirror the stored value
 * into the long-lived in-memory config copy and, when another process already
 * replaced the credential we started from with a newer one, into the live
 * account manager. A failed save is tried again every `retryMs` while the live
 * account still holds that credential, so a restart cannot lose it.
 */
export function createTokenRefreshPersister(accountManager, memConfig, { retryMs = TOKEN_SAVE_RETRY_MS } = {}) {
  const save = (account, newTokens, previousTokens) => {
    let conflict = false;
    return atomicConfigUpdate(diskConfig => {
      // Persist ONLY the refreshed account's tokens. We deliberately do NOT ingest
      // disk-only accounts here: that loop existed to keep the old INDEX-based
      // matching aligned, but matching is identity-based now (findConfigAccount),
      // so it's unnecessary — and re-adding every disk account would resurrect one
      // the TUI just deleted (whose save may not have committed yet). External
      // account discovery stays in syncAccountsFromDisk (TUI R / restart).
      // Match by UUID first, then by name — index may have shifted.
      const cfgIdx = findConfigAccount(diskConfig, account);
      if (cfgIdx >= 0) {
        const diskAccount = diskConfig.accounts[cfgIdx];
        // OAuth refresh tokens rotate. If another process already replaced the
        // credential we started from, this late refresh result is stale and must
        // not overwrite the newer disk state. A disk credential OLDER than ours
        // (the disk sync's rule) is our own earlier save that failed, not a
        // newer one: adopting it would put a spent refresh token back live.
        if (!storedCredentialMatches(diskAccount, previousTokens)
            && !diskIsStaler(diskAccount, newTokens)) {
          conflict = true;
          return;
        }
        applyOAuthTokens(diskAccount, newTokens);
      }
    }).then(diskConfig => {
      const diskIdx = findConfigAccount(diskConfig, account);
      if (diskIdx < 0) return;
      const diskAccount = diskConfig.accounts[diskIdx];

      // The just-serialized disk value is authoritative for both the long-lived
      // config copy and, on a CAS conflict, the live account manager.
      const memIdx = findConfigAccount(memConfig, account);
      if (memIdx >= 0) applyOAuthTokens(memConfig.accounts[memIdx], diskAccount);
      if (conflict && diskAccount.accessToken) {
        accountManager.updateAccountTokens(account, diskAccount, false);
        console.log(`[TeamClaude] Kept newer disk credential for account "${account.name}"`);
      }
    }).catch(err => {
      console.error(`[TeamClaude] Failed to save refreshed token: ${err.message}`);
      const retry = setTimeout(() => {
        // A later refresh or import replaced the credential (and saves its own),
        // or the account is gone: nothing of ours is left to save.
        if (accountManager.accounts[account.index] !== account
            || account.credential !== newTokens.accessToken
            || account.refreshToken !== newTokens.refreshToken) return;
        save(account, newTokens, previousTokens);
      }, retryMs);
      retry.unref?.();
    });
  };
  return (idx, newTokens, previousTokens) => {
    const account = accountManager.accounts[idx];
    if (!account) return;
    return save(account, newTokens, previousTokens);
  };
}
