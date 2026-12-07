import http from 'node:http';
import http2 from 'node:http2';
import https from 'node:https';
import { mkdir, open, unlink } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { createHash, randomUUID, timingSafeEqual } from 'node:crypto';
import {
  brotliDecompressSync,
  createBrotliDecompress,
  createGunzip,
  createInflate,
  gunzipSync,
  inflateSync,
} from 'node:zlib';
import { isTokenExpiringSoon } from './oauth.js';
import { modelQuotaLabel } from './account-manager.js';
import { createHostTracker } from './system-metrics.js';
import { SseFramer, sseErrorEvent, isEventStream } from './sse.js';
import {
  normalizeByokConfig,
  matchByokSurface,
  hasUnsafeSegments,
  applyByokRequest,
  answerByokPreflight,
  admitByok,
  CLAUDE_CODE_SYSTEM_MARKER,
} from './byok.js';
import { getConfigPath, normalizeContinuityMaxWaitMs } from './config.js';
import {
  applyCodexResetCreditOutcome,
  codexResetCreditEligibility,
  codexResetCreditOutcomeKind,
  consumeCodexResetCredit,
  describeCodexResetCreditCandidates,
  normalizeCodexResetCreditsConfig,
  rankCodexResetCreditCandidates,
  withinCodexResetCreditGrace,
} from './codex-reset-credits.js';
import {
  CODEX_ACTOR_AUTHORIZATION_HEADER,
  CODEX_INVOCATION_HEADER,
  CODEX_RECOVERY_SESSION_HEADER,
  codexRecoveryIdentity,
  isCodexResponsesPath,
} from './codex-recovery.js';
import {
  hasClaudeRecoveryMarker,
  parseClaudeRecoveryAccount,
} from './claude-auth.js';
import {
  AGY_DEFAULT_PROJECT,
  AGY_DEFAULT_UPSTREAM,
  AGY_DEFAULT_USER_AGENT,
  AGY_EXHAUSTED_FALLBACK_MS,
  agyAffinityKey,
  agyExhaustedBody,
  agyModelGroup,
  agyUsageFromResponse,
  classifyAgy429,
  isAgyInferencePath,
  parseAgyQuotaSummary,
  rewriteAgyProject,
} from './agy.js';
import {
  GROK_DEFAULT_CLIENT_VERSION,
  GROK_DEFAULT_UPSTREAM,
  GROK_EXHAUSTED_FALLBACK_MS,
  fetchGrokUser,
  grokAffinityKey,
  grokExhaustedBody,
  isGrokInferencePath,
  rewriteGrokIdentityHeaders,
} from './grok.js';
import {
  CURSOR_DEFAULT_AGENT_UPSTREAM,
  CURSOR_DEFAULT_UPSTREAM,
  CURSOR_EXHAUSTED_FALLBACK_MS,
  classifyCursorFailure,
  connectErrorFrame,
  cursorAffinityKey,
  cursorExhaustedMessage,
  fetchCursorUsage,
  isCursorAgentPath,
  peekConnectFrame,
} from './cursor.js';
import { createCursorOpenAI, cursorPoolProblem, isCursorOpenAIPath, stripCursorLane } from './cursor-openai.js';
import { HUD_HTML, buildTeamproxyStatus, isServeRequest, isTeamproxyPath, parsePriority, tiedWith } from './remote.js';

// Native fetch captured before tests may replace globalThis.fetch.
const NATIVE_FETCH = fetch;
const UNDICI_GLOBAL_DISPATCHER_RE = /^undici\.globalDispatcher\.(\d+)$/;
const LEGACY_DISPATCHER_SYMBOL = Symbol.for('undici.globalDispatcher.1');
const http1PinnedDispatchers = new WeakSet();
let loggedGlobalHttp1Warning = false;

function findUndiciDispatcherSymbol(target) {
  let bestSym = null;
  let bestVersion = -1;
  for (const sym of Object.getOwnPropertySymbols(target)) {
    const desc = sym.description;
    if (typeof desc !== 'string') continue;
    const match = UNDICI_GLOBAL_DISPATCHER_RE.exec(desc);
    if (!match || Symbol.for(desc) !== sym) continue;
    const version = Number(match[1]);
    if (version > bestVersion && target[sym] != null) {
      bestVersion = version;
      bestSym = sym;
    }
  }
  return bestSym;
}

function readExposedAllowH2(dispatcher) {
  const readOptions = obj => {
    if (!obj || typeof obj !== 'object') return null;
    for (const key of Reflect.ownKeys(obj)) {
      if (typeof key === 'symbol' && key.description === 'options') {
        const val = obj[key];
        if (val && typeof val === 'object') return val;
      }
    }
    return null;
  };
  const direct = readOptions(dispatcher);
  if (direct) return { found: true, allowH2: direct.allowH2 };
  for (const key of Reflect.ownKeys(dispatcher)) {
    if (typeof key === 'symbol' && key.description === 'no proxy agent') {
      const inner = readOptions(dispatcher[key]);
      if (inner) return { found: true, allowH2: inner.allowH2 };
    }
  }
  return { found: false, allowH2: undefined };
}

/**
 * Pin Node's built-in undici fetch dispatcher to an HTTP/1.1 keep-alive
 * connection pool (`allowH2: false`). Node 26 (undici 8.x) enables HTTP/2 by
 * default, multiplexing every upstream request onto one TCP/TLS connection so
 * a single broken h2 session fails the whole account pool.
 *
 * Uses zero runtime dependencies by reconstructing the built-in global
 * dispatcher constructor with `{ allowH2: false }`. If a future Node version
 * breaks this internal symbol/constructor contract, logs a startup warning
 * instead of silently falling back to HTTP/2.
 */
export function configureHttp1FetchDispatcher({
  target = globalThis,
  log = console.error,
  trigger,
} = {}) {
  const warn = reason => {
    if (target !== globalThis || !loggedGlobalHttp1Warning) {
      if (target === globalThis) loggedGlobalHttp1Warning = true;
      log?.(`[TeamClaude] Warning: could not pin upstream fetch to HTTP/1.1 (${reason}); built-in fetch may multiplex upstream requests over HTTP/2`);
    }
    return { ok: false, reason };
  };

  let sym = findUndiciDispatcherSymbol(target);
  if (!sym) {
    // Node loads built-in undici lazily on first Web Fetch API access.
    try { void target.Headers; } catch { /* ignore */ }
    sym = findUndiciDispatcherSymbol(target);
  }
  if (!sym) {
    try {
      if (typeof trigger === 'function') {
        trigger();
      } else if (target === globalThis && typeof NATIVE_FETCH === 'function') {
        NATIVE_FETCH('http://127.0.0.1', { signal: AbortSignal.abort() }).catch(() => {});
      }
    } catch { /* ignore */ }
    sym = findUndiciDispatcherSymbol(target);
  }
  if (!sym) return warn('global undici dispatcher symbol not found');

  const current = target[sym];
  if (http1PinnedDispatchers.has(current)) {
    return { ok: true, alreadyPinned: true, symbol: sym.description };
  }
  if (!current || typeof current !== 'object' || typeof current.constructor !== 'function' || current.constructor === Object) {
    return warn('unsupported global dispatcher constructor');
  }

  let next;
  try {
    next = new current.constructor({ allowH2: false });
  } catch (err) {
    return warn(`dispatcher construction failed: ${err?.message || err}`);
  }
  if (!next || typeof next.dispatch !== 'function') {
    try { next?.close?.()?.catch?.(() => {}); } catch { /* best-effort */ }
    return warn('constructed dispatcher lacks dispatch()');
  }
  const exposed = readExposedAllowH2(next);
  if (exposed.found && exposed.allowH2 !== false) {
    try { next.close?.()?.catch?.(() => {}); } catch { /* best-effort */ }
    return warn(`dispatcher did not accept allowH2: false (got ${String(exposed.allowH2)})`);
  }

  try {
    target[sym] = next;
  } catch (err) {
    try { next.close?.()?.catch?.(() => {}); } catch { /* best-effort */ }
    return warn(`failed to install dispatcher: ${err?.message || err}`);
  }
  http1PinnedDispatchers.add(next);

  // In undici 8 (Node 26), undici.globalDispatcher.1 is a Dispatcher1Wrapper
  // around globalDispatcher.2; re-wrap so legacy consumers share the new pool.
  if (sym !== LEGACY_DISPATCHER_SYMBOL) {
    const legacy = target[LEGACY_DISPATCHER_SYMBOL];
    if (legacy && typeof legacy.constructor === 'function' && legacy.constructor.name === 'Dispatcher1Wrapper') {
      try {
        target[LEGACY_DISPATCHER_SYMBOL] = new legacy.constructor(next);
      } catch { /* best-effort */ }
    }
  }
  try { current.close?.()?.catch?.(() => {}); } catch { /* best-effort */ }
  return { ok: true, alreadyPinned: false, symbol: sym.description };
}

// "Failed authentication for this request": parked, or it refused the request
// (`refused`: account → dispatch time). The HTTP/1.1 path and the cursor h2
// path judge "every account failed authentication" with this one predicate.
const failedAuthFor = refused => account => account.status === 'error' || refused.has(account);

const HOP_BY_HOP_HEADERS = new Set([
  'host', 'connection', 'keep-alive', 'transfer-encoding',
  'te', 'trailer', 'upgrade', 'proxy-connection',
  'proxy-authorization', 'proxy-authenticate',
]);
const CODEX_ERROR_INSPECTION_MAX_BYTES = 16 * 1024;
// How long an Anthropic account that answered "model: <id>" 404 is skipped for
// that model. Entitlements change rarely; the TTL lets a new grant show up.
const ANTHROPIC_MODEL_NOT_FOUND_TTL_MS = 6 * 60 * 60 * 1000;
// The longest wait an upstream may name (retry-after, agy RetryInfo): agy's weekly window is the longest real one.
// Past it the account is not parked for decades, and a Date stays valid (toISOString would throw).
const UPSTREAM_WAIT_CAP_MS = 7 * 24 * 60 * 60 * 1000;
// [local patch: client-credential paths] see the relayRaw branch in the request
// handler. Anthropic mode only.
const CLIENT_CREDENTIAL_PATHS = ['/v1/code/', '/api/oauth/files/', '/api/oauth/file_upload', '/api/oauth/validate'];
// Worker control paths the supervisor (index.js) fences by exact match.
const CONTROL_PATHS = new Set(['/teamclaude/status', '/teamclaude/rotate', '/teamclaude/reload', '/teamclaude/accounts/sync']);

function connectionHeaderNames(value) {
  return new Set(
    String(value || '').split(',').map(name => name.trim().toLowerCase()).filter(Boolean),
  );
}

// The response as a web stream, by hand instead of Readable.toWeb: on Node 18, 20.0–20.18 and 22.0–22.9 a toWeb
// stream cancelled before the end (the 401 path's body.cancel()) closes its controller again on the message's
// 'close' — an uncaught ERR_INVALID_STATE that ended the worker. Nothing is enqueued or closed after a cancel here.
function webBody(response) {
  let done = false;
  return new ReadableStream({
    start(controller) {
      response.on('data', chunk => {
        if (done) return;
        controller.enqueue(chunk);
        if (controller.desiredSize <= 0) response.pause();
      });
      response.once('end', () => { if (!done) { done = true; controller.close(); } });
      response.once('error', err => { if (!done) { done = true; controller.error(err); } });
    },
    pull() { response.resume(); },
    cancel() {
      done = true;
      response.destroy();
    },
  });
}

function requestUpstreamRaw(url, { method, headers, body, signal }) {
  return new Promise((resolve, reject) => {
    const parsed = new URL(url);
    const transport = parsed.protocol === 'https:' ? https : http;
    const request = transport.request(parsed, { method, headers, signal }, response => {
      const responseHeaders = new Headers();
      for (let index = 0; index < response.rawHeaders.length; index += 2) {
        responseHeaders.append(response.rawHeaders[index], response.rawHeaders[index + 1]);
      }
      resolve({
        status: response.statusCode || 502,
        headers: responseHeaders,
        body: webBody(response),
      });
    });
    request.once('error', reject);
    request.end(body);
  });
}

function decodeBodyForInspection(body, contentEncoding, maxBytes) {
  if (body.length > maxBytes) return null;
  const encodings = String(contentEncoding || '')
    .split(',')
    .map(value => value.trim().toLowerCase())
    .filter(value => value && value !== 'identity');
  let decoded = body;
  try {
    for (const encoding of encodings.reverse()) {
      const options = { maxOutputLength: maxBytes };
      if (encoding === 'gzip' || encoding === 'x-gzip') {
        decoded = gunzipSync(decoded, options);
      } else if (encoding === 'deflate') {
        decoded = inflateSync(decoded, options);
      } else if (encoding === 'br') {
        decoded = brotliDecompressSync(decoded, options);
      } else {
        return null;
      }
      if (decoded.length > maxBytes) return null;
    }
    return decoded;
  } catch {
    return null;
  }
}

function createEncodedSseObserver(contentEncoding, reserveBytes, releaseBytes) {
  const encodings = String(contentEncoding || '')
    .split(',')
    .map(value => value.trim().toLowerCase())
    .filter(value => value && value !== 'identity');
  if (encodings.length !== 1) return null;

  let decoder;
  if (encodings[0] === 'gzip' || encodings[0] === 'x-gzip') decoder = createGunzip();
  else if (encodings[0] === 'deflate') decoder = createInflate();
  else if (encodings[0] === 'br') decoder = createBrotliDecompress();
  else return null;

  const framer = new SseFramer({ reserveBytes, releaseBytes });
  let failed = false;
  let settled = false;
  let resolveFinished;
  const finished = new Promise(resolve => { resolveFinished = resolve; });
  const settle = didFail => {
    failed ||= didFail;
    if (settled) return;
    settled = true;
    resolveFinished();
  };

  decoder.on('data', chunk => {
    if (failed) return;
    const frames = framer.push(chunk);
    if (framer.limitExceeded) {
      failed = true;
      decoder.destroy();
      return;
    }
    if (frames?.length) framer.releaseForwarded(frames.length);
  });
  decoder.once('end', () => settle(false));
  decoder.once('error', () => settle(true));
  decoder.once('close', () => settle(!decoder.readableEnded));

  return {
    async push(chunk) {
      if (failed || decoder.destroyed || decoder.writableEnded) return;
      if (decoder.write(chunk)) return;
      await Promise.race([
        new Promise(resolve => decoder.once('drain', resolve)),
        finished,
      ]);
    },
    async finish() {
      if (!failed && !decoder.destroyed && !decoder.writableEnded) decoder.end();
      await finished;
    },
    get sawResponseCompleted() {
      return !failed && framer.sawResponseCompleted;
    },
    dispose() {
      decoder.destroy();
      framer.dispose();
    },
  };
}

function isCodexInferenceRequest(req) {
  if (req.method !== 'POST') return false;
  const path = req.url.split('?')[0];
  return /^\/(?:codex\/)?responses(?:\/compact)?$/.test(path);
}

function isCompletedCodexResponse(body) {
  if (!body?.length) return false;
  try {
    const response = JSON.parse(body.toString('utf8'));
    return typeof response?.id === 'string' && response.id.length > 0
      && response.object === 'response'
      && response.status === 'completed';
  } catch {
    return false;
  }
}

// Legacy ceiling for model-tier polling when continuityMaxWaitMs is 0. Deadline
// mode uses the request's overall continuity deadline instead.
const MODEL_EXHAUST_WAIT_PASSES = 10;
const TRANSACTION_MEMORY_BYTES = 1024 * 1024;
const DEFAULT_MAX_RESPONSE_BYTES = 64 * 1024 * 1024;
// Capacity-probe hold budget. response.created / response.in_progress echo the
// request's instructions and tools verbatim, so a real Codex turn (MCP tool
// schemas) passes 64 KiB before any output or rejection frame arrives. Size the
// hold to the request — two echoes plus headroom, never below 1 MiB — instead
// of a fixed cap that silently abandons the probe on every large session.
const CAPACITY_PROBE_DEFAULT_MAX_BYTES = 64 * 1024;
const CAPACITY_PROBE_MIN_BYTES = 1024 * 1024;
const CAPACITY_PROBE_HEADROOM_BYTES = 256 * 1024;
const capacityProbeBudget = requestBytes =>
  Math.max(CAPACITY_PROBE_MIN_BYTES, requestBytes * 2 + CAPACITY_PROBE_HEADROOM_BYTES);
const EMPTY_BYTES = Buffer.alloc(0);
const LF = 0x0a;
const CR = 0x0d;

/**
 * Append `bytes` to the pending raw SSE buffer and split off every complete
 * event on the byte-level blank-line boundary ("\n\n", or the CRLF form the
 * Codex backend also emits — a CRLF-only overload frame must still be seen).
 * Returns the complete events (raw bytes, boundary stripped) and the remaining
 * incomplete tail — always a copy for the tail so the concatenated chunk can be
 * garbage-collected. Splitting on bytes keeps this exact for any UTF-8 payload:
 * the boundary is ASCII, so it can never fall inside a multi-byte character (a
 * text-level split cannot say the same once a chunk ends mid-character).
 */
function splitSseEvents(pending, bytes) {
  const joined = pending.length === 0
    ? Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    : Buffer.concat([pending, bytes]);
  const events = [];
  let start = 0;
  let scan = 0;
  for (let idx = joined.indexOf(LF, scan); idx !== -1; idx = joined.indexOf(LF, scan)) {
    let end = idx + 1;
    if (joined[end] === CR) end++;
    if (joined[end] !== LF) { scan = idx + 1; continue; }
    const eventEnd = idx > start && joined[idx - 1] === CR ? idx - 1 : idx;
    events.push(joined.subarray(start, eventEnd));
    start = end + 1;
    scan = start;
  }
  const rest = start === joined.length ? EMPTY_BYTES : Buffer.from(joined.subarray(start));
  return { events, rest };
}
const DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS = 5 * 60 * 1000;
const DEFAULT_STREAM_IDLE_TIMEOUT_MS = 5 * 60 * 1000;
const DEFAULT_STREAM_TOTAL_TIMEOUT_MS = 15 * 60 * 1000;
const DEFAULT_MAX_BUFFERED_REQUEST_BYTES = 256 * 1024 * 1024;
const DEFAULT_MAX_BUFFERED_RESPONSE_BYTES = 256 * 1024 * 1024;
const REQUEST_LOG_BODY_BYTES = 16 * 1024;

// Per account+model memory of a Codex capacity rejection. Selection steers a
// request away from a cooling account until its deadline, so the client's own
// retry of a mid-stream overload lands elsewhere. After the cooldown the next
// real request probes the account again: success clears the mark
// ("recovered"), another rejection renews it.
const CAPACITY_COOLDOWN_MS = (() => {
  const n = Number.parseInt(process.env.TEAMCODEX_CAPACITY_COOLDOWN_MS ?? '', 10);
  return Number.isFinite(n) && n >= 0 ? n : 600_000;
})();
function noteCapacityRejection(account, model) {
  if (!account || typeof model !== 'string' || !model) return;
  if (!(account.capacityCooldown instanceof Map)) account.capacityCooldown = new Map();
  account.capacityCooldown.set(model, Date.now() + CAPACITY_COOLDOWN_MS);
  account.capacityRecovered?.delete(model);
}
// True once when a previously rejected account completes a response for the model.
function markCapacityRecovered(account, model, dispatchedAt) {
  if (!(account?.capacityCooldown instanceof Map) || !account.capacityCooldown.has(model)) return false;
  // A response already in flight before rejection cannot cancel the cooldown.
  if (dispatchedAt < account.capacityCooldown.get(model)) return false;
  account.capacityCooldown.delete(model);
  if (!(account.capacityRecovered instanceof Map)) account.capacityRecovered = new Map();
  account.capacityRecovered.set(model, Date.now());
  return true;
}
// Codex overload rejection codes. The CLI maps both to "Selected model is at
// capacity"; the code may sit at the event root, under `error`, or under
// `response.error` (response.failed).
const isOverloadCode = code => code === 'server_is_overloaded' || code === 'slow_down';
function isOverloadEvent(event) {
  return (event.type === 'error' && (isOverloadCode(event.code) || isOverloadCode(event.error?.code)))
    || (event.type === 'response.failed' && isOverloadCode(event.response?.error?.code));
}
// True for a complete SSE frame (text) whose event is a Codex overload rejection.
function isOverloadFrame(frame) {
  if (!/server_is_overloaded|slow_down/.test(frame)) return false;
  const data = frame.split(/\r?\n/).filter(line => line.startsWith('data:'))
    .map(line => line.slice(5).trimStart()).join('\n');
  if (!data) return false;
  let event;
  try { event = JSON.parse(data); } catch { return false; }
  return Boolean(event) && typeof event === 'object' && isOverloadEvent(event);
}
// Capacity-probe vocabulary. While the probe holds a Responses stream nothing
// has reached the client, so any structural event may still be followed by an
// overload rejection; only model output (or a terminal event the client must
// see verbatim) releases the hold.
const CAPACITY_OUTPUT_EVENT = /^response\.(?:output_text|output_text_annotation|refusal|reasoning_text|reasoning_summary_text|function_call_arguments|custom_tool_call_input|mcp_call_arguments|mcp_call|mcp_list_tools|web_search_call|file_search_call|code_interpreter_call|image_generation_call|audio|content_part|text)\b/;
const isCapacityOutputEvent = type => CAPACITY_OUTPUT_EVENT.test(type)
  || type === 'response.output_item.added' || type === 'response.output_item.done';
const isCapacityTerminalEvent = type =>
  ['error', 'response.failed', 'response.completed', 'response.incomplete'].includes(type);
function isCapacityStructuralEvent(type, event) {
  if (['keepalive', 'ping', 'response.created', 'response.in_progress', 'response.queued',
    'response.reasoning_summary_part.added', 'response.reasoning_summary_part.done'].includes(type)) return true;
  if ((type === 'response.output_item.added' || type === 'response.output_item.done')
      && event.item?.type === 'reasoning') {
    const parts = [
      ...(Array.isArray(event.item.summary) ? event.item.summary : []),
      ...(Array.isArray(event.item.content) ? event.item.content : []),
    ];
    return !parts.some(part => typeof part?.text === 'string' && part.text.length > 0);
  }
  return false;
}

// Where to read an OAuth account's own usage report. `false` disables it; a
// string names the endpoint (tests point it at a fixture); otherwise it is
// derived only when the upstream is the real Anthropic API, so a custom or
// fixture upstream never receives an unexpected GET.
export function resolveAnthropicUsageUrl(configured, upstream) {
  if (configured === false) return null;
  if (typeof configured === 'string' && configured) return configured;
  try {
    const url = new URL(upstream);
    if (url.protocol === 'https:' && url.hostname === 'api.anthropic.com') {
      return `${url.origin}/api/oauth/usage`;
    }
  } catch { /* not a URL — no usage endpoint */ }
  return null;
}

/**
 * True for an origin-form request target ("/path?query"), the only shape the
 * proxy glues onto an upstream base. Node's HTTP server also accepts "*",
 * "*x/" and absolute-form targets; joined to the base they make a URL fetch
 * refuses (ERR_INVALID_URL), which once parked every account as `send-failed`.
 * "//..." is refused too: it is the rule `apiCommand` (index.js) already
 * applies, where `new URL(path, base)` would read it as another host.
 */
export function isOriginFormTarget(target) {
  return typeof target === 'string' && target.startsWith('/') && !target.startsWith('//');
}

function isBuildableUpstreamUrl(url) {
  try {
    const parsed = new URL(url);
    return parsed.username === '' && parsed.password === '';
  } catch {
    return false;
  }
}

/** Constant-time proxy-key check (a missing or differently sized key is simply a mismatch). */
export function keyMatches(given, expected) {
  if (typeof given !== 'string' || typeof expected !== 'string') return false;
  const a = Buffer.from(given);
  const b = Buffer.from(expected);
  return a.length === b.length && timingSafeEqual(a, b);
}


const TEAMPROXY_POOLS = { anthropic: 'claude', codex: 'codex', agy: 'agy', grok: 'grok', cursor: 'cursor' };

function readSmallJson(req, limit = 1024) {
  return new Promise(resolve => {
    let size = 0;
    const chunks = [];
    req.on('data', chunk => {
      size += chunk.length;
      if (size > limit) { resolve(undefined); req.destroy(); return; }
      chunks.push(chunk);
    });
    req.once('end', () => {
      if (!size) { resolve(null); return; }
      try { resolve(JSON.parse(Buffer.concat(chunks).toString('utf8'))); } catch { resolve(undefined); }
    });
    req.once('error', () => resolve(undefined));
  });
}

export function createProxyServer(accountManager, config, hooks = {}) {
  configureHttp1FetchDispatcher();
  const provider = ['codex', 'agy', 'grok', 'cursor'].includes(config.provider)
    ? config.provider
    : 'anthropic';
  accountManager.singleActiveAccount = provider === 'codex';
  const upstream = provider === 'agy'
    ? config.agyUpstream || config.upstream || AGY_DEFAULT_UPSTREAM
    : provider === 'grok' ? config.grokUpstream || config.upstream || GROK_DEFAULT_UPSTREAM
    : provider === 'cursor' ? config.cursorUpstream || config.upstream || CURSOR_DEFAULT_UPSTREAM
    : config.upstream || (provider === 'codex'
      ? 'https://chatgpt.com/backend-api/codex'
      : 'https://api.anthropic.com');
  const hostTracker = createHostTracker(); // host CPU/RAM for /teamclaude/status
  const proxyApiKey = config.proxy?.apiKey;
  const logDir = config.logDir || null;
  // How long a request may wait for a per-account concurrency slot to free when
  // every available account is at its cap, before giving up with a 429. 0 = never
  // queue (fail fast). Default 15s.
  const queueTimeoutMs = Number.isFinite(config.overflowQueueTimeoutMs)
    ? Math.max(0, config.overflowQueueTimeoutMs)
    : 15000;
  // Cap the buffered request body. The proxy must buffer the whole body to replay
  // it across accounts on a 429/5xx, so an unbounded body is an unbounded buffer.
  const maxBodyBytes = Number.isFinite(config.maxRequestBytes) && config.maxRequestBytes > 0
    ? config.maxRequestBytes
    : 32 * 1024 * 1024;
  const requestBodyTimeoutMs = Number.isFinite(config.requestBodyTimeoutMs)
      && config.requestBodyTimeoutMs > 0
    ? Math.max(1, Math.floor(config.requestBodyTimeoutMs))
    : 30_000;
  const maxBufferedRequestBytes = Number.isFinite(config.maxBufferedRequestBytes)
      && config.maxBufferedRequestBytes > 0
    ? config.maxBufferedRequestBytes
    : DEFAULT_MAX_BUFFERED_REQUEST_BYTES;
  const supervisedWorker = Boolean(process.env.TEAMCLAUDE_SUPERVISOR_PID);
  // Connection affinity: keep one client connection's sequential requests on the
  // same account for prompt-cache locality (HTTP/1.1 keep-alive reuses the socket
  // for a session's sequential turns). Soft — overflow still spreads. Set
  // `sessionAffinity: false` to route purely by use-or-lose every request instead.
  const sessionAffinity = config.sessionAffinity !== false;
  // Continuity mode keeps Claude Code requests inside the proxy while capacity
  // or upstream rate limits recover, instead of surfacing a terminal-stopping
  // 429. Unit tests can leave it off; the CLI server enables it by default.
  const continuityMode = config.continuityMode === true;
  const continuityMaxWaitMs = normalizeContinuityMaxWaitMs(config.continuityMaxWaitMs);
  const continuityMaxSleepMs = Number.isFinite(config.continuityMaxSleepMs)
    ? Math.max(10, config.continuityMaxSleepMs)
    : 30_000;
  const continuityJitterMs = Number.isFinite(config.continuityJitterMs)
    ? Math.max(0, config.continuityJitterMs)
    : 500;
  const rateLimitFailovers = Number.isFinite(config.rateLimitFailovers)
    ? Math.max(0, Math.floor(config.rateLimitFailovers))
    : 1;
  // Mid-stream recovery: relay SSE one whole event at a time and convert an
  // abnormal upstream end (network death / silent truncation without a terminal
  // event) into a well-formed retryable `overloaded_error` SSE event instead of
  // killing the client socket. Claude Code auto-retries that; it does NOT retry
  // a raw mid-stream connection loss ("Connection closed mid-response").
  // Anthropic-only: the Codex backend's in-stream error contract differs, so
  // codex mode keeps the legacy passthrough. `streamRecovery: false` opts out.
  const streamRecovery = provider === 'anthropic' && config.streamRecovery !== false;
  const maxResponseBytes = Number.isFinite(config.maxResponseBytes) && config.maxResponseBytes > 0
    ? Math.floor(config.maxResponseBytes)
    : DEFAULT_MAX_RESPONSE_BYTES;
  const maxBufferedResponseBytes = Number.isFinite(config.maxBufferedResponseBytes)
      && config.maxBufferedResponseBytes > 0
    ? Math.floor(config.maxBufferedResponseBytes)
    : DEFAULT_MAX_BUFFERED_RESPONSE_BYTES;
  const upstreamResponseTimeoutMs = Number.isFinite(config.upstreamResponseTimeoutMs)
      && config.upstreamResponseTimeoutMs > 0
    ? Math.floor(config.upstreamResponseTimeoutMs)
    : DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS;
  const streamIdleTimeoutMs = Number.isFinite(config.streamIdleTimeoutMs)
      && config.streamIdleTimeoutMs > 0
    ? Math.floor(config.streamIdleTimeoutMs)
    : DEFAULT_STREAM_IDLE_TIMEOUT_MS;
  const streamTotalTimeoutMs = Number.isFinite(config.streamTotalTimeoutMs)
      && config.streamTotalTimeoutMs > 0
    ? Math.floor(config.streamTotalTimeoutMs)
    : provider === 'anthropic' ? DEFAULT_STREAM_TOTAL_TIMEOUT_MS : null;
  // BYOK compatibility surface (see src/byok.js). Disabled unless the config
  // both enables it and carries its own key — it must not inherit the localhost
  // auth bypass, since any local process can reach the port.
  const byokConfig = normalizeByokConfig(config.byok);
  if (byokConfig.error) {
    console.error(`[TeamClaude] BYOK surface disabled: ${byokConfig.error}`);
  }
  const byokStats = { inflight: 0, admitted: 0, rejected: 0, injected: 0 };

  let globalCooldownUntil = 0;

  const continuity = {
    enabled: continuityMode,
    rateLimitFailovers,
    maxWaitMs: continuityMaxWaitMs,
    maxSleepMs: continuityMaxSleepMs,
    deferMs(milliseconds) {
      const delay = Math.min(Math.max(10, milliseconds), continuityMaxSleepMs);
      globalCooldownUntil = Math.max(globalCooldownUntil, Date.now() + delay);
    },
    async waitGlobal(signal, requestContext = null) {
      const cooldownRemaining = globalCooldownUntil - Date.now();
      if (cooldownRemaining <= 0) return true;
      const deadlineAt = requestContext == null ? null : startContinuityDeadline(requestContext);
      const deadlineRemaining = deadlineAt == null ? Infinity : deadlineAt - Date.now();
      if (deadlineRemaining <= 0) return false;
      const remaining = Math.min(cooldownRemaining, deadlineRemaining);
      if (remaining > 0) await sleepOrAbort(remaining, signal);
      if (remaining > 0 && !signal?.aborted && continuityJitterMs > 0) {
        const jitterRemaining = deadlineAt == null ? Infinity : deadlineAt - Date.now();
        if (jitterRemaining > 0) {
          await sleepOrAbort(
            Math.min(Math.floor(Math.random() * continuityJitterMs), jitterRemaining),
            signal,
          );
        }
      }
      return !signal?.aborted && (deadlineAt == null || Date.now() < deadlineAt);
    },
    async waitFor(seconds, signal, deadlineAt = null) {
      return this.waitForMs(seconds * 1000, signal, deadlineAt);
    },
    async waitForMs(milliseconds, signal, deadlineAt = null) {
      const deadlineRemaining = deadlineAt == null ? Infinity : deadlineAt - Date.now();
      if (deadlineRemaining <= 0) return false;
      const delay = Math.min(
        Math.max(10, milliseconds),
        continuityMaxSleepMs,
        deadlineRemaining,
      );
      await sleepOrAbort(delay, signal);
      return !signal?.aborted && (deadlineAt == null || Date.now() < deadlineAt);
    },
  };
  let requestCounter = 0;
  let inFlightProxied = 0; // proxied (non-status/oauth) requests currently being handled
  let bufferedRequestBytes = 0;
  let bufferedResponseBytes = 0;

  if (logDir) {
    mkdir(logDir, { recursive: true }).catch(() => {});
  }

  // ── Active warm-up ─────────────────────────────────────────────────────────
  // Quota is only learned from real upstream rate-limit headers (Anthropic has no
  // "get my quota" endpoint), so a freshly (re)started proxy shows the whole fleet
  // as "—" until client traffic happens to flow through every account. Active
  // warm-up fixes that: it stages a request template from the first genuine
  // /v1/messages and COMMITS it only after upstream accepts that request (2xx) —
  // so a model/header combo upstream would reject can't seed a template that makes
  // every probe fail. The committed template (exact model + anthropic-version +
  // anthropic-beta + Claude-Code system) is replayed as a minimal probe
  // (max_tokens: 1) against each still-unmeasured account to populate its quota.
  // It fans out once the instant the template commits (right after the first
  // post-restart request) AND periodically (config.warmupIntervalMs, default 5m;
  // 0 = startup-only). Each probe is best-effort and side-effect-light: it never
  // refreshes tokens or mutates account status, never pushes an account over
  // maxConcurrent (an idle account takes no slot, a busy one a real slot or no
  // probe — see warmupAccount), and only learns from a 2xx (or an
  // account-level quota 429). `config.activeWarmup: false` disables it all.
  const activeWarmup = provider === 'anthropic' && config.activeWarmup !== false;
  // OAuth usage endpoint (anthropic): the account's own quota report, which
  // carries the Fable weekly window in limits[] — so idle OAuth accounts are
  // measured without spending a probe request, and a missing model window is
  // recovered reliably instead of hoping a probe's headers report it. Enabled
  // only against the real Anthropic upstream (or an explicit URL); tests and
  // custom upstreams keep the probe-based warm-up.
  const anthropicUsageUrl = activeWarmup ? resolveAnthropicUsageUrl(config.oauthUsageUrl, upstream) : null;
  const codexUsageRefresh = provider === 'codex' && config.codexUsageRefresh !== false;
  // agy polls a quota summary per account on this cadence — keep that
  // proxy-originated traffic low by default.
  const warmupIntervalMs = Number.isFinite(config.warmupIntervalMs)
    ? Math.max(0, config.warmupIntervalMs)
    : provider === 'agy' || provider === 'cursor' ? 10 * 60 * 1000 : 5 * 60 * 1000;
  // Idle re-measure (Claude mode): the warm-up timer re-probes a measured
  // account whose numbers are older than this (remeasureStale). 0/false = off.
  // `quotaProbeSeconds`, left in some configs, is deliberately not read.
  const quotaMaxAgeMs = config.quotaMaxAgeMs === false ? 0
    : Number.isFinite(config.quotaMaxAgeMs) ? Math.max(0, config.quotaMaxAgeMs) : 15 * 60 * 1000;
  // Display: twice the re-measure age, 30 min when the re-measure cannot run.
  if (activeWarmup && warmupIntervalMs > 0 && quotaMaxAgeMs > 0) accountManager.quotaStaleMs = 2 * quotaMaxAgeMs;
  // A structured organization-access 403 is authoritative for that moment,
  // but external billing/policy changes can restore the account later. Keep it
  // out of client rotation while periodically rechecking with the known-good
  // minimal probe shape. 0 disables only the automatic recheck; TUI R remains
  // an explicit recovery path.
  const subscriptionRecheckIntervalMs = Number.isFinite(config.subscriptionRecheckIntervalMs)
    ? Math.max(0, config.subscriptionRecheckIntervalMs)
    : 15 * 60 * 1000;
  // Active fast lane (codex): max age of an account's authoritative usage data
  // before a completed request on it triggers a background wham/usage re-fetch.
  // 0 disables the fast lane (periodic + startup refresh stay on).
  const codexUsageActiveMs = Number.isFinite(config.codexUsageActiveMs)
    ? Math.max(0, config.codexUsageActiveMs)
    : 60_000;
  // Reset credits (codex): automatic redemption policy. `enabled` gates only
  // the automatic triggers; the local operator endpoint always works in codex
  // mode. See src/codex-reset-credits.js + docs/specs/2026-09-05-codex-reset-credits.md.
  const resetCredits = normalizeCodexResetCreditsConfig(config, provider);
  // Auto-quarantine (codex): consecutive terminal (401/403) auth failures on
  // the wham/usage poll before the proxy escalates to a forced token refresh
  // plus a confirm re-poll. In-memory streak; the poll cadence is the pacing.
  const codexAuthFailureThreshold = Number.isFinite(config.codexAuthFailureThreshold)
    && config.codexAuthFailureThreshold >= 1
    ? Math.floor(config.codexAuthFailureThreshold)
    : 3;
  const WARMUP_PROBE_TIMEOUT_MS = 15_000;
  // Model for the Fable (7d_oi) top-up probe when the committed template can't
  // elicit that window (no Fable traffic through the pool). Model names are
  // otherwise never hardcoded; this is only a config DEFAULT, overridable by
  // `modelWeeklyProbeModel`, because the window only appears on Fable-tier
  // responses (verified 2026-10-31: claude-fable-5-1, max_tokens 1 → 200 with
  // 7d_oi headers). Empty string / false turns the probe off.
  const modelWeeklyProbeModel = config.modelWeeklyProbeModel === undefined ? 'claude-fable-5-1'
    : typeof config.modelWeeklyProbeModel === 'string' && config.modelWeeklyProbeModel.trim()
      ? config.modelWeeklyProbeModel.trim() : null;
  // Committed probe templates { model, version, beta, system } — only after a
  // 2xx. Two slots: the shape whose own response carried a model-scoped weekly
  // window (Fable), and the other accepted one. An account not granted the
  // window shape's model is measured with the other (probeTemplateFor).
  let windowTemplate = null;
  let plainTemplate = null;
  const hasProbeTemplate = () => windowTemplate !== null || plainTemplate !== null;
  let warmupInFlight = false; // guard against overlapping fan-outs
  let codexRefreshPromise = null;
  let warmupClosed = false;   // set on server close: stop scheduling, abort in-flight probes
  const warmupAbort = new AbortController();

  // Stage a candidate template from a genuine /v1/messages request WITHOUT
  // committing — we only trust the shape once upstream has accepted it (see
  // commitProbeTemplate). Path-exact so /v1/messages/count_tokens isn't taken for
  // inference. Returns the candidate (or null). Called AFTER the response (the
  // caller decides whether a commit/upgrade is even possible), so the body
  // parse is only ever paid for the one or two requests that actually commit.
  function stageProbeTemplate(req, body) {
    if (!activeWarmup) return null;
    if (req.method !== 'POST' || req.url.split('?')[0] !== '/v1/messages') return null;
    let json;
    try { json = JSON.parse(body.toString()); } catch { return null; }
    if (!json || typeof json.model !== 'string') return null;
    return {
      model: json.model,
      version: req.headers['anthropic-version'] || '2023-06-01',
      beta: req.headers['anthropic-beta'] || null,
      system: json.system ?? null,
    };
  }

  // Whether a request whose response did (not) carry a 7d_* window may still
  // commit a template: its slot is empty or holds a restored (provisional) one.
  // Asked BEFORE staging, so the body parse is paid only when it can commit.
  function probeTemplateWanted(elicitsModelWeekly) {
    const slot = elicitsModelWeekly ? windowTemplate : plainTemplate;
    return !slot || slot._restored === true;
  }

  // Commit a staged template once its request succeeded (2xx), then fan out so
  // the rest of the fleet is measured within seconds of the first post-restart
  // request. The MODEL matters beyond acceptance: model-scoped weekly windows
  // (7d_oi — the "Fable" weekly limit) only appear on responses to requests for
  // that model tier, so probes replaying e.g. a haiku-shaped template can never
  // refresh the Fbl numbers. A shape whose own response carried a 7d_* window
  // (elicitsModelWeekly) fills the window slot, which probes prefer; any other
  // fills the other slot, kept for the accounts not granted the window
  // shape's model (2026-11-29: claude-mythos-5-2 on two of six). No model names
  // are hardcoded — the slots converge to what traffic actually sends.
  function commitProbeTemplate(candidate, status, elicitsModelWeekly = false) {
    if (!activeWarmup || warmupClosed) return;
    if (!(status >= 200 && status < 300)) return; // only trust an accepted shape
    // A template RESTORED from the last run's snapshot is provisional: it let
    // probes work before any traffic, but upstream accepted it in a previous
    // process — the model may have been retired since. The first freshly
    // accepted shape of its kind therefore replaces it (fresh evidence wins).
    if (!probeTemplateWanted(elicitsModelWeekly)) return;
    const committed = { ...candidate, _elicitsModelWeekly: elicitsModelWeekly };
    if (elicitsModelWeekly) windowTemplate = committed;
    else plainTemplate = committed;
    setImmediate(() => {
      warmupUnmeasured();
      recheckSubscriptionDisabled();
    });
    // Note: the already-measured accounts still missing their Fable window are
    // healed by the periodic top-up pass (topUpModelWeekly) and by an on-demand
    // R — NOT here. Kicking a top-up off this commit would race a concurrent R's
    // refreshQuotaAll (both set `_warming`), skewing its M/N count for no real
    // gain, since the periodic pass fills the same windows within one interval.
  }

  // OAuth needs a system prompt, but only its Claude Code identity line
  // (measured 2026-11-11, Fable 5.1/5.2 and Opus 5.5: that line alone → 200
  // with the same windows, 34 input tokens; no system → a header-less 429).
  // A template carrying the line is replayed with the line alone instead of the
  // whole prompt (17 KB from Claude Code); any other system is replayed as is —
  // except on a model-swapped OAuth probe (`claudeCodeLine`): the template's
  // own system was accepted for its own model only (150, 2026-11-11: an SDK
  // Haiku request without the line), so the swapped model gets the line.
  function buildProbeBody(t, claudeCodeLine = false) {
    const b = { model: t.model, max_tokens: 1, messages: [{ role: 'user', content: 'ping' }] };
    const startsWithMarker = s => typeof s === 'string' && s.startsWith(CLAUDE_CODE_SYSTEM_MARKER);
    if (claudeCodeLine || startsWithMarker(t.system)
        || (Array.isArray(t.system) && t.system.some(block => startsWithMarker(block?.text)))) {
      b.system = CLAUDE_CODE_SYSTEM_MARKER;
    } else if (t.system != null) {
      b.system = t.system;
    }
    return JSON.stringify(b);
  }

  // A probe fetch is bounded by BOTH a timeout and server-close, so a scheduled or
  // in-flight probe can't keep sending a credentialed request after teardown.
  // Returns { signal, cleanup }: the caller MUST call cleanup() when the probe
  // settles (success OR failure) so a fast probe doesn't leave its 15s timer and
  // its warmupAbort listener dangling until the timeout fires.
  function probeSignal() {
    const ac = new AbortController();
    if (warmupAbort.signal.aborted) { ac.abort(); return { signal: ac.signal, cleanup() {} }; }
    const onClose = () => ac.abort();
    warmupAbort.signal.addEventListener('abort', onClose, { once: true });
    const t = setTimeout(() => ac.abort(), WARMUP_PROBE_TIMEOUT_MS);
    t.unref?.();
    let cleaned = false;
    const cleanup = () => {
      if (cleaned) return;
      cleaned = true;
      clearTimeout(t);
      warmupAbort.signal.removeEventListener('abort', onClose);
    };
    return { signal: ac.signal, cleanup };
  }

  function codexUsageEndpoint() {
    const url = new URL(upstream);
    url.pathname = `${url.pathname.replace(/\/codex\/?$/, '').replace(/\/$/, '')}/wham/usage`;
    url.search = '';
    url.hash = '';
    return url.toString();
  }

  async function refreshCodexAccount(account) {
    if (warmupClosed || !account.credential) return false;
    const outcome = await fetchCodexUsageOnce(account);
    await watchCodexAuthOutcome(account, outcome);
    const ok = outcome.applied;
    // Failure visibility without 60s-cadence spam: log once per failure STREAK
    // (first failure after a success), and once on recovery. A teardown abort
    // (warmupClosed) or a removed account is not a data-staleness signal.
    if (ok) {
      if (account._usageRefreshFailed) {
        account._usageRefreshFailed = false;
        console.log(`[TeamClaude] Codex usage refresh recovered for "${account.name}"`);
      }
    } else if (!warmupClosed
        && accountManager.accounts[account.index] === account
        && !account._usageRefreshFailed) {
      account._usageRefreshFailed = true;
      console.error(`[TeamClaude] Codex usage refresh failed for "${account.name}" — usage data stays stale until a refresh succeeds`);
    }
    return ok;
  }

  async function fetchCodexUsageOnce(account) {
    const probe = probeSignal();
    const startedAt = Date.now();
    try {
      const headers = {
        accept: 'application/json',
        authorization: `Bearer ${account.credential}`,
      };
      if (account.accountId) headers['chatgpt-account-id'] = account.accountId;
      const res = await fetch(codexUsageEndpoint(), { headers, signal: probe.signal });
      if (!res.ok) {
        await res.body?.cancel();
        // 401/403 are credential verdicts from the backend — the only terminal
        // auth evidence a poll can carry. 5xx/429/anything else is transient
        // noise and (as before) never mutates account state.
        return {
          applied: false,
          authOk: false,
          terminalAuth: res.status === 401 || res.status === 403,
          startedAt,
        };
      }
      const payload = await res.json();
      if (accountManager.accounts[account.index] !== account) {
        return { applied: false, authOk: false, terminalAuth: false };
      }
      const applied = accountManager.updateCodexUsage(account, payload);
      if (applied) {
        accountManager.markAccountSuccess(account);
        await accountManager.waitForAccountFlag(account).catch(err => {
          console.error(`[TeamClaude] Failed to persist subscription recovery for "${account.name}": ${err.message}`);
        });
      }
      return { applied, authOk: true, terminalAuth: false };
    } catch {
      // Network error / timeout / unparseable 2xx body: non-terminal.
      return { applied: false, authOk: false, terminalAuth: false };
    } finally {
      probe.cleanup();
    }
  }

  // Auto subscription-termination detection: usage polls double as credential
  // health checks. Only a streak of terminal (401/403) poll failures — never a
  // single one, and never 5xx/network noise — escalates, and even then the
  // account is parked only after a forced refresh + confirm re-poll agrees.
  // Accounts parked here are tagged `_errorFromUsagePoll`, which scopes the
  // automatic poll-success recovery in markAccountSuccess to THIS quarantine
  // (request-path 401 parks keep their stricter healing rules). Streaks are
  // in-memory only; a restart starts clean. Any positive auth evidence resets
  // the streak: a valid poll here, and a completed inference / applied poll via
  // markAccountSuccess — so an account that is actively serving traffic cannot
  // be quarantined by usage-endpoint-only 401/403s.
  async function watchCodexAuthOutcome(account, outcome) {
    if (warmupClosed || accountManager.accounts[account.index] !== account) return;
    if (outcome.authOk) {
      account._usageAuthStreak = 0;
      delete account._usageAuthStepAt;
      return;
    }
    if (!outcome.terminalAuth) return; // transient noise: streak neither grows nor resets
    if (account.status === 'error') return; // already parked — polls continue only for recovery
    // The periodic poll cadence paces the streak: the fast lane (after every completed request), reload and the
    // account sync poll more often, but grow it at most once per warmupIntervalMs (by poll start; 10% slack for
    // timer jitter). Without a cadence (warmupIntervalMs 0) every terminal poll counts.
    if (warmupIntervalMs > 0 && outcome.startedAt - (account._usageAuthStepAt ?? -Infinity) < warmupIntervalMs * 0.9) return;
    account._usageAuthStepAt = outcome.startedAt;
    const streak = (account._usageAuthStreak ?? 0) + 1;
    account._usageAuthStreak = streak;
    if (streak < codexAuthFailureThreshold) return;
    // Escalating consumes the streak: whatever the verdict below, the next
    // escalation needs a fresh streak (the poll interval is the pacing).
    account._usageAuthStreak = 0;
    await confirmCodexAuthFailure(account);
  }

  async function confirmCodexAuthFailure(account) {
    // Step 1: one forced token refresh. A terminal refresh failure (401 /
    // invalid_grant) parks the account inside ensureTokenFresh — including the
    // r7 delegation to subscription-ended when a declared cancellation is due.
    await accountManager.ensureTokenFresh(account, true)
      .catch(() => { /* terminal failures are handled inside ensureTokenFresh */ });
    if (warmupClosed || accountManager.accounts[account.index] !== account) return;
    if (account.status === 'error') {
      // Attribute the park precisely: during the awaited refresh the
      // request-path 401 handler may have parked this account itself
      // ('auth-revoked', `_errorFromRefresh` false). Only a refresh-caused
      // park (`_errorFromRefresh` true — set by ensureTokenFresh's terminal
      // failure, including the r7 subscription-ended delegation's
      // refresh-failed entry) belongs to THIS escalation; claiming a
      // request-path park would make it poll-healable, breaking the pinned
      // "request-path parks keep their stricter healing" contract.
      if (account._errorFromRefresh === true) account._errorFromUsagePoll = true;
      return;
    }
    // Step 2: re-poll once with the (possibly refreshed) credential. Terminal
    // again = a live token the backend still rejects → quarantine. A healthy
    // or inconclusive confirm leaves the account alone.
    const confirm = await fetchCodexUsageOnce(account);
    if (warmupClosed || accountManager.accounts[account.index] !== account) return;
    if (confirm.authOk || !confirm.terminalAuth) return;
    // Parked by another path while the re-poll was in flight: that park keeps
    // its own healing rules — never re-mark or re-tag it here.
    if (account.status === 'error') return;
    // Circuit breaker: poll-only evidence must never park the LAST available
    // account. If the whole fleet is truly dead, real request traffic (or a
    // terminal token refresh) still parks the final account on request-path
    // evidence; a usage-endpoint-only outage must not empty an idle pool.
    // The streak stays consumed — the next threshold re-judges availability.
    if (!accountManager.hasOtherAvailableAccount(account)) {
      console.error(`[TeamClaude] Codex account "${account.name}" failed the usage-poll auth confirmation, but it is the last available account — quarantine deferred (re-judged on the next failure streak)`);
      return;
    }
    accountManager.markAuthenticationError(account, 'auth-revoked');
    // Tag synchronously with the park (no await in between): a concurrent
    // request-path park can never be mistaken for this one.
    if (account.status === 'error') account._errorFromUsagePoll = true;
    console.error(`[TeamClaude] Codex account "${account.name}" quarantined: usage polls and a fresh token both rejected (auto-recovers on a valid usage poll)`);
    await accountManager.waitForAccountFlag(account).catch(err => {
      console.error(`[TeamClaude] Failed to persist subscription metadata for "${account.name}": ${err.message}`);
    });
  }

  async function refreshCodexQuotaAll() {
    if (!codexUsageRefresh || warmupClosed) return -1;
    if (codexRefreshPromise) return codexRefreshPromise;
    codexRefreshPromise = (async () => {
      while (!warmupClosed) {
        const targets = accountManager.accounts.filter(a => a.provider === 'codex' && a.credential);
        const outcomes = await Promise.all(targets.map(refreshCodexAccount));
        const current = accountManager.accounts.filter(a => a.provider === 'codex' && a.credential);
        if (targets.length === current.length && targets.every((account, i) => account === current[i])) {
          return {
            targets: targets.length,
            measured: outcomes.filter(Boolean).length,
          };
        }
      }
      return -1;
    })();
    try {
      return await codexRefreshPromise;
    } finally {
      codexRefreshPromise = null;
    }
  }

  // Active fast lane: called from the request-completion path (the finally that
  // releases the concurrency slot — runs for SSE and non-SSE alike) with the
  // account that served the request. When that account's authoritative usage
  // stamp (quota.codexUsageAt — set only by the wham/usage apply, never by
  // per-response headers) is older than codexUsageActiveMs, kick a background
  // refreshCodexAccount. Fire-and-forget: it must never block, delay, or fail
  // the response path, and _usageRefreshing keeps it single-flight per account.
  // A failed attempt doesn't stamp freshness, but its attempt time
  // (_usageRefreshAttemptAt) paces the next one: once per codexUsageActiveMs
  // while the endpoint keeps failing, not once per completed request.
  function maybeRefreshCodexUsage(account) {
    if (!codexUsageRefresh || warmupClosed || codexUsageActiveMs <= 0) return;
    if (!account || account.provider !== 'codex' || account._usageRefreshing) return;
    if (accountManager.accounts[account.index] !== account) return;
    const lastAt = Math.max(account.quota?.codexUsageAt ?? 0, account._usageRefreshAttemptAt ?? 0);
    if (Date.now() - lastAt < codexUsageActiveMs) return;
    account._usageRefreshAttemptAt = Date.now();
    account._usageRefreshing = true;
    Promise.resolve()
      .then(() => refreshCodexAccount(account))
      .catch(() => { /* refreshCodexAccount is already best-effort */ })
      .finally(() => { account._usageRefreshing = false; });
  }

  // ── Antigravity (agy) quota ─────────────────────────────────────────────────
  // agy reports no quota headers; each account's `retrieveUserQuotaSummary`
  // (5h + weekly per model group) is polled at startup, every
  // warmupIntervalMs, after a completed inference once the data is older than
  // agyUsageActiveMs, and right after an exhaustion 429. Proxy-originated calls
  // carry the latest real agy user-agent.
  const agyQuotaRefresh = provider === 'agy' && config.agyQuotaRefresh !== false;
  const agyUsageActiveMs = Number.isFinite(config.agyUsageActiveMs)
    ? Math.max(0, config.agyUsageActiveMs)
    : 120_000;
  const agyAffinityKeys = new Map();
  let agyUserAgent = null;
  let agyRefreshPromise = null;

  async function refreshAgyAccount(account, exhaustedGroup = null) {
    if (warmupClosed || !account.credential) return false;
    await accountManager.ensureTokenFresh(account).catch(() => { /* surfaces via status */ });
    if (warmupClosed || accountManager.accounts[account.index] !== account) return false;
    const probe = probeSignal();
    try {
      const res = await fetch(`${upstream.replace(/\/$/, '')}/v1internal:retrieveUserQuotaSummary`, {
        method: 'POST',
        headers: {
          authorization: `Bearer ${account.credential}`,
          'content-type': 'application/json',
          'user-agent': agyUserAgent || AGY_DEFAULT_USER_AGENT,
        },
        body: JSON.stringify({ project: account.projectId || AGY_DEFAULT_PROJECT }),
        signal: probe.signal,
      });
      if (!res.ok) {
        await res.body?.cancel();
        return false;
      }
      const payload = await res.json();
      if (accountManager.accounts[account.index] !== account) return false;
      return accountManager.updateAgyQuota(account, parseAgyQuotaSummary(payload), exhaustedGroup);
    } catch {
      return false; // network / timeout / unparseable: data stays as it was
    } finally {
      probe.cleanup();
    }
  }

  async function refreshAgyQuotaAll() {
    if (!agyQuotaRefresh || warmupClosed) return -1;
    if (agyRefreshPromise) return agyRefreshPromise;
    agyRefreshPromise = (async () => {
      // Disabled and parked accounts are not polled: proxy-originated traffic
      // stays on accounts that can actually serve. An account a live sync adds while this runs
      // (a caller then gets this same promise) is measured in another pass, as the codex refresh does.
      const seen = new Set();
      let measured = 0;
      for (;;) {
        const targets = accountManager.accounts.filter(a => a.provider === 'agy' && a.credential
          && a.enabled !== false && a.status !== 'error' && !seen.has(a));
        if (!targets.length || warmupClosed) break;
        for (const a of targets) seen.add(a);
        const outcomes = await Promise.all(targets.map(a => refreshAgyAccount(a)));
        measured += outcomes.filter(Boolean).length;
      }
      return { targets: seen.size, measured };
    })();
    try {
      return await agyRefreshPromise;
    } finally {
      agyRefreshPromise = null;
    }
  }

  // Fire-and-forget, single-flight per account (never delays a response). An
  // exhaustion refresh that arrives while another refresh is in flight is
  // queued and runs right after it — that in-flight one was dispatched before
  // the 429 and cannot say which bucket is spent.
  function refreshAgyInBackground(account, exhaustedGroup = null) {
    if (!agyQuotaRefresh || warmupClosed || account?.provider !== 'agy') return;
    if (accountManager.accounts[account.index] !== account) return;
    if (account._usageRefreshing) {
      if (exhaustedGroup) (account._agyPendingExhausted ??= new Set()).add(exhaustedGroup);
      return;
    }
    account._usageRefreshing = true;
    refreshAgyAccount(account, exhaustedGroup)
      .catch(() => { /* best-effort */ })
      .finally(() => {
        account._usageRefreshing = false;
        const pending = account._agyPendingExhausted;
        delete account._agyPendingExhausted;
        for (const group of pending ?? []) refreshAgyInBackground(account, group);
      });
  }

  function maybeRefreshAgyQuota(account) {
    if (agyUsageActiveMs <= 0) return;
    if (Date.now() - (account?.quota?.agyQuotaAt ?? 0) < agyUsageActiveMs) return;
    refreshAgyInBackground(account);
  }

  // Exhaustion 429 on (account, group): block it at once so this request's
  // failover skips it, then let the fresh summary say until when.
  const agyExhausted = provider === 'agy'
    ? (account, group, retryDelayMs) => {
        accountManager.blockAgyGroup(account, group, retryDelayMs > 0 ? Math.min(retryDelayMs, UPSTREAM_WAIT_CAP_MS) : AGY_EXHAUSTED_FALLBACK_MS);
        refreshAgyInBackground(account, group);
      }
    : null;

  // String session key → stable object, so the socket-keyed affinity WeakMap
  // can pin an agy trajectory/session (or a grok session) regardless of which
  // connection carries it.
  function agyAffinityObject(key) {
    let value = agyAffinityKeys.get(key);
    if (value) {
      agyAffinityKeys.delete(key);
      agyAffinityKeys.set(key, value);
      return value;
    }
    value = {};
    agyAffinityKeys.set(key, value);
    // ponytail: LRU of 1024 sessions; an evicted one just follows sticky selection.
    if (agyAffinityKeys.size > 1024) agyAffinityKeys.delete(agyAffinityKeys.keys().next().value);
    return value;
  }

  // ── Grok ────────────────────────────────────────────────────────────────────
  // Upstream answers 426 to a request without x-grok-client-version; a client
  // that is not grok borrows the version last seen from grok itself.
  let grokClientVersion = null;
  const grokFallbackVersion = typeof config.grokClientVersion === 'string' && config.grokClientVersion
    ? config.grokClientVersion
    : GROK_DEFAULT_CLIENT_VERSION;

  // `reload`: nothing to poll for quota (it rides on response headers), so it
  // re-reads each account's tier from /v1/user?include=subscription.
  async function refreshGrokTierAll() {
    if (warmupClosed) return -1;
    const targets = accountManager.accounts.filter(a => a.provider === 'grok' && a.credential
      && a.enabled !== false && a.status !== 'error');
    const outcomes = await Promise.all(targets.map(async account => {
      await accountManager.ensureTokenFresh(account).catch(() => { /* surfaces via status */ });
      try {
        const user = await fetchGrokUser(account.credential, {
          upstream, clientVersion: grokClientVersion || grokFallbackVersion,
        });
        if (user.tier) account.planType = user.tier;
        return true;
      } catch {
        return false;
      }
    }));
    return { targets: targets.length, measured: outcomes.filter(Boolean).length };
  }

  // ── Cursor ──────────────────────────────────────────────────────────────────
  // No quota headers: each account's GetCurrentPeriodUsage (+ GetPlanInfo) is
  // polled at startup, every warmupIntervalMs, after a completed agent stream
  // once older than cursorUsageActiveMs, and on reload. Display only.
  const cursorUsageRefresh = provider === 'cursor' && config.cursorUsageRefresh !== false;
  const cursorUsageActiveMs = Number.isFinite(config.cursorUsageActiveMs)
    ? Math.max(0, config.cursorUsageActiveMs)
    : 120_000;
  const cursorAgentUpstream = config.cursorAgentUpstream || CURSOR_DEFAULT_AGENT_UPSTREAM;
  // OpenAI surface (/v1/models, /v1/chat/completions, and /openai/v1) and the lane its cursor-agent children dial (docs/specs/2026-10-25-cursor-openai.md).
  const cursorOpenAI = provider === 'cursor' && config.cursorOpenAI?.enabled !== false
    ? createCursorOpenAI({
      config,
      accountManager,
      port: config.proxy?.port ?? 3460,
      dir: config.cursorOpenAI?.dir || getConfigPath().replace(/\.json$/, '') + '.openai',
      env: hooks.cursorOpenAIEnv || process.env,
      spawn: hooks.cursorOpenAISpawn,
    })
    : null;
  let cursorRefreshPromise = null;

  async function refreshCursorAccount(account) {
    if (warmupClosed || !account.credential) return false;
    const probe = probeSignal();
    try {
      const usage = await fetchCursorUsage(account.credential, { upstream, signal: probe.signal });
      if (accountManager.accounts[account.index] !== account) return false;
      return accountManager.updateCursorUsage(account, usage);
    } catch {
      return false; // network / auth / unparseable: data stays as it was
    } finally {
      probe.cleanup();
    }
  }

  async function refreshCursorUsageAll() {
    if (!cursorUsageRefresh || warmupClosed) return -1;
    if (cursorRefreshPromise) return cursorRefreshPromise;
    cursorRefreshPromise = (async () => {
      const targets = accountManager.accounts.filter(a => a.provider === 'cursor' && a.credential
        && a.enabled !== false && a.status !== 'error');
      const outcomes = await Promise.all(targets.map(a => refreshCursorAccount(a)));
      return { targets: targets.length, measured: outcomes.filter(Boolean).length };
    })();
    try {
      return await cursorRefreshPromise;
    } finally {
      cursorRefreshPromise = null;
    }
  }

  function maybeRefreshCursorUsage(account) {
    if (!cursorUsageRefresh || warmupClosed || account._usageRefreshing) return;
    if (Date.now() - (account.quota?.cursorUsage?.at ?? 0) < cursorUsageActiveMs) return;
    account._usageRefreshing = true;
    refreshCursorAccount(account)
      .catch(() => { /* best-effort */ })
      .finally(() => { account._usageRefreshing = false; });
  }

  // cursor-agent's agent stream (POST /agent.v1.AgentService/Run) is a Connect
  // bidi stream over h2c; the supervisor tunnels those connections here. Each
  // stream is relayed to the upstream over HTTP/2 with the account's bearer,
  // bodies untouched both ways. Until the first response frame is known the
  // request bytes are kept, so an exhausted / unauthenticated answer can be
  // replayed on another account (the client has seen nothing yet).
  const cursorSessions = new Map();
  const cursorStreams = new Set();
  // Deployment drain (`update`): the supervisor cannot see h2 streams, so the
  // worker reports their count (hooks.onCursorStreams) and refuses new ones
  // while the supervisor says it is draining (server.setDraining).
  let cursorDraining = false;
  const reportCursorStreams = () => hooks.onCursorStreams?.(cursorStreams.size);

  function cursorSession(origin) {
    let session = cursorSessions.get(origin);
    if (session && !session.closed && !session.destroyed) return session;
    session = http2.connect(origin);
    session.on('error', () => { /* surfaces on its streams */ });
    const forget = () => { if (cursorSessions.get(origin) === session) cursorSessions.delete(origin); };
    session.once('close', forget);
    session.once('goaway', forget);
    // A silently dead connection (NAT dropped the flow, laptop woke up elsewhere) raises no event: PING it while
    // streams are open and destroy it when no ACK comes within the HTTP/1.1 path's upstream response deadline, so
    // its uncommitted streams replay on a new session (upstreamLost). PING, not a first-byte limit: a model may
    // think long before its first byte, while the peer's h2 layer ACKs at once.
    let pinging = false;
    const keepAlive = setInterval(() => {
      if (pinging || !cursorStreams.size || session.closed || session.destroyed) return;
      pinging = true;
      const dead = setTimeout(() => session.destroy(), upstreamResponseTimeoutMs);
      dead.unref?.();
      const sent = session.ping(() => { pinging = false; clearTimeout(dead); });
      if (!sent) { pinging = false; clearTimeout(dead); }
    }, upstreamResponseTimeoutMs);
    keepAlive.unref?.();
    session.once('close', () => clearInterval(keepAlive));
    cursorSessions.set(origin, session);
    return session;
  }

  function closeCursorH2() {
    for (const stream of cursorStreams) stream.close(http2.constants.NGHTTP2_CANCEL);
    for (const session of cursorSessions.values()) session.destroy();
    cursorSessions.clear();
    server.cursorH2.close();
  }

  function handleCursorStream(stream, headers) {
    // h2 is this machine's cursor-agent only. A stream carrying `tailscale serve`
    // markers came from the tailnet (serve dials loopback and proxies gRPC-typed
    // HTTP/2 as h2c, which the supervisor's sniffer tunnels here byte for byte,
    // past the HTTP/1.1 remote gate): refuse it before any account is touched.
    if (isServeRequest(headers)) {
      const message = 'Remote HTTP/2 is not served; use the HTTP/1.1 surface with the remote token.';
      if (String(headers['content-type'] || '').startsWith('application/connect+')) {
        stream.respond({ ':status': 200, 'content-type': headers['content-type'] });
        stream.end(connectErrorFrame('permission_denied', message));
      } else {
        stream.respond({ ':status': 403, 'content-type': 'application/json' });
        stream.end(JSON.stringify({ code: 'permission_denied', message }));
      }
      return;
    }
    // The OpenAI lane's children carry its prefix; upstream gets the plain path.
    const { path, lane } = stripCursorLane(headers[':path'] || '/');
    const agent = isCursorAgentPath(path);
    const origin = agent ? cursorAgentUpstream : upstream;
    const streaming = String(headers['content-type'] || '').startsWith('application/connect+');
    const chatKey = cursorAffinityKey(headers);
    const affinityKey = !sessionAffinity ? null : chatKey ? agyAffinityObject(chatKey) : stream.session;
    // A lane stream belongs to an admitted /openai/v1 completion (h2 is loopback-only): let it finish, like the
    // supervisor does for the lane's HTTP/1.1 calls.
    if (cursorDraining && !lane) {
      // Same answer as the supervisor's HTTP/1.1 drain 503, in Connect's shape.
      const message = 'Proxy is draining for a verified deployment';
      if (streaming) {
        stream.respond({ ':status': 200, 'content-type': headers['content-type'], 'retry-after': '1' });
        stream.end(connectErrorFrame('unavailable', message));
      } else {
        stream.respond({ ':status': 503, 'content-type': 'application/json', 'retry-after': '1' });
        stream.end(JSON.stringify({ code: 'unavailable', message }));
      }
      return;
    }
    const reqId = ++requestCounter;
    hooks.onRequestStart?.(reqId, { method: headers[':method'], path });
    cursorStreams.add(stream);
    reportCursorStreams();

    // Request bytes kept for a replay; dropped once committed or past the body cap.
    let kept = [];
    let keptBytes = 0;
    let requestEnded = false;
    let upstreamStream = null;
    let committed = false;
    let finished = false;
    const tried = new Set();
    // 401 evidence rule, same as the HTTP/1.1 path: account → dispatch time of
    // each refusal; judged by noteAuthAccepted when an account accepts.
    const authRefused = new Map();
    // Exhaustion failovers per request are bounded by rateLimitFailovers (at
    // least one), so one odd request cannot bench the whole pool.
    let exhaustedFailovers = 0;
    let networkFailures = 0;
    let emptyEnds = 0; // of those, upstream answers that ended without a byte (it was reached)
    let trailers = null; // of the committed attempt
    const abort = new AbortController();
    stream.on('wantTrailers', () => {
      const extra = {};
      for (const [key, value] of Object.entries(trailers ?? {})) if (!key.startsWith(':')) extra[key] = value;
      stream.sendTrailers(extra);
    });
    stream.on('data', chunk => {
      if (kept) {
        kept.push(chunk);
        keptBytes += chunk.length;
        if (keptBytes > maxBodyBytes) {
          kept = null; // ponytail: no replay past the body cap
          // Between attempts nothing carries these bytes upstream: dropping them would corrupt the stream.
          if (!upstreamStream) {
            stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR);
            return;
          }
        }
      }
      upstreamStream?.write(chunk);
    });
    stream.on('end', () => {
      requestEnded = true;
      upstreamStream?.end();
    });
    stream.on('error', () => { /* handled by close */ });
    const finish = (account, status) => {
      if (finished) return;
      finished = true;
      hooks.onRequestEnd?.(reqId, { method: headers[':method'], path, account: account?.name ?? null, status });
    };
    stream.on('close', () => {
      cursorStreams.delete(stream);
      reportCursorStreams();
      abort.abort();
      if (upstreamStream && !upstreamStream.closed) upstreamStream.close(http2.constants.NGHTTP2_CANCEL);
      finish(null, 499); // the client went away first (no-op when the stream already finished)
    });

    // No account (left): the proxy's own answer, in Connect's shape.
    const deadEnd = (code, message, retryAfter) => {
      if (stream.destroyed || stream.headersSent) return;
      const status = code === 'unauthenticated' ? 401 : code === 'unavailable' ? 503 : 429;
      if (streaming) {
        stream.respond({ ':status': 200, 'content-type': headers['content-type'], 'retry-after': String(retryAfter) });
        stream.end(connectErrorFrame(code, message));
      } else {
        stream.respond({ ':status': status, 'content-type': 'application/json', 'retry-after': String(retryAfter) });
        stream.end(JSON.stringify({ code, message }));
      }
      finish(null, status);
    };

    const attempt = async () => {
      const account = await accountManager.acquireAccount(tried, queueTimeoutMs, abort.signal, affinityKey);
      if (stream.destroyed) {
        if (account) accountManager.releaseAccount(account);
        return;
      }
      if (!account) {
        // This request's own parks, or logins that were all expired/parked before it (not "out of usage").
        const poolAuth = cursorPoolProblem(accountManager.accounts);
        // Only when every account this stream tried refused it or is parked: a
        // refusal plus a lost upstream is a reach problem (below), not a login one.
        if (authRefused.size && [...tried].every(failedAuthFor(authRefused))
          && !accountManager.anyUsable(tried) && !accountManager.anyCapped(tried)) {
          accountManager.noteAuthUnaccepted(authRefused);
          return deadEnd('unauthenticated', 'TeamBuild: every account failed authentication. Sign in again (teambuild login).', 60);
        }
        if (poolAuth?.status === 401) return deadEnd('unauthenticated', poolAuth.message, 60); // names TeamBuild itself
        const now = Date.now();
        const throttles = accountManager.accounts
          .filter(a => a.enabled !== false && a.status !== 'error' && a.rateLimitedUntil > now)
          .map(a => a.rateLimitedUntil - now);
        if (networkFailures && !throttles.length) {
          return deadEnd('unavailable', emptyEnds >= networkFailures
            ? `TeamBuild: ${origin} ended every attempt without an answer.`
            : `TeamBuild: could not reach ${origin}.`, 5);
        }
        const waitMs = accountManager.anyCapped(tried) ? 1000 : throttles.length ? Math.min(...throttles) : 60_000;
        const retryAfter = Math.max(1, Math.ceil(waitMs / 1000));
        return deadEnd('resource_exhausted', cursorExhaustedMessage(retryAfter), retryAfter);
      }
      let released = false;
      const release = () => {
        if (released) return;
        released = true;
        accountManager.releaseAccount(account);
      };
      await accountManager.ensureTokenFresh(account);
      if (account.status === 'error') {
        release();
        tried.add(account);
        return attempt();
      }
      const out = {};
      for (const [key, value] of Object.entries(headers)) {
        if (key.startsWith(':') || HOP_BY_HOP_HEADERS.has(key)) continue;
        if (key === 'authorization' || key === 'x-api-key' || key === 'cookie') continue;
        out[key] = value;
      }
      out[':method'] = headers[':method'];
      out[':path'] = path;
      out.authorization = `Bearer ${account.credential}`;
      let up;
      const dispatchedAt = Date.now();
      try {
        up = cursorSession(origin).request(out);
      } catch {
        cursorSessions.delete(origin); // a session that just got GOAWAY: the next attempt opens a new one
        release();
        if (kept === null) return stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR); // nothing left to replay
        networkFailures++;
        tried.add(account);
        return attempt();
      }
      upstreamStream = up;
      for (const chunk of kept ?? []) up.write(chunk);
      if (requestEnded) up.end();

      let responseHeaders = null;
      let held = [];
      let heldBytes = 0;

      const commit = () => {
        if (committed || stream.destroyed) return;
        committed = true;
        kept = null;
        const headersOut = { ':status': responseHeaders[':status'] };
        for (const [key, value] of Object.entries(responseHeaders)) {
          if (!key.startsWith(':') && !HOP_BY_HOP_HEADERS.has(key)) headersOut[key] = value;
        }
        stream.respond(headersOut, { waitForTrailers: true });
        for (const chunk of held) stream.write(chunk);
        held = null;
      };

      // Move to another account (this one is spent or refused) while the client has seen nothing.
      const failOver = () => {
        for (const event of ['data', 'end', 'error', 'close', 'trailers']) up.removeAllListeners(event);
        up.on('error', () => {});
        up.close(http2.constants.NGHTTP2_CANCEL);
        upstreamStream = null;
        release();
        tried.add(account);
        attempt().catch(() => stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR));
      };

      // The upstream stream ended or broke with nothing committed to the client.
      const upstreamLost = () => {
        release();
        if (upstreamStream !== up) return; // already handled (failover, client gone)
        upstreamStream = null;
        if (!committed && !stream.destroyed && kept !== null) {
          // Before anything reached the client: another account (no account state).
          networkFailures++;
          tried.add(account);
          attempt().catch(() => stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR));
          return;
        }
        finish(account, 502);
        if (!stream.destroyed) stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR);
      };

      // Decide once the status (and, for a 200 stream, the first frame) is known.
      const decide = endStreamCode => {
        if (!responseHeaders) return upstreamLost();
        const status = Number(responseHeaders[':status']);
        const failure = agent ? classifyCursorFailure(status, endStreamCode) : null;
        const canReplay = kept !== null && !stream.destroyed;
        if (failure === 'exhausted') {
          const waitMs = parseRetryAfterMs(responseHeaders['retry-after']) || CURSOR_EXHAUSTED_FALLBACK_MS;
          accountManager.markRateLimited(account, Math.max(1, Math.ceil(waitMs / 1000)));
          const others = new Set([...tried, account]);
          if (canReplay && exhaustedFailovers < Math.max(1, rateLimitFailovers)
              && (accountManager.anyUsable(others) || accountManager.anyCapped(others))) {
            exhaustedFailovers++;
            console.log(`[TeamBuild] "${account.name}" is out of usage — switching account`);
            return failOver();
          }
          console.log(`[TeamBuild] "${account.name}" is out of usage — passing it through`);
        } else if (failure === 'auth') {
          // Nobody is parked here: the refusal is judged when another account
          // accepts this stream. One parked meanwhile by its own evidence is no refuser.
          if (account.status !== 'error') authRefused.set(account, dispatchedAt);
          // Try every other account (`tried` bounds it): only an acceptance makes the refusals evidence.
          if (canReplay) {
            console.log(`[TeamBuild] "${account.name}" was refused (unauthenticated) — switching account`);
            return failOver();
          }
          accountManager.noteAuthUnaccepted(authRefused);
        } else if (status >= 200 && status < 300) {
          accountManager.noteAuthAccepted(account, authRefused);
        }
        commit();
      };

      up.on('response', responseHeadersIn => {
        responseHeaders = responseHeadersIn;
        const status = Number(responseHeaders[':status']);
        // A non-200 or a unary answer is decided by its status alone.
        if (status !== 200 || !streaming || !agent) decide(null);
      });
      up.on('data', chunk => {
        if (committed) {
          stream.write(chunk);
          return;
        }
        held.push(chunk);
        heldBytes += chunk.length;
        const frame = peekConnectFrame(Buffer.concat(held, heldBytes), responseHeaders?.['connect-content-encoding']);
        if (frame) decide(frame.endStream ? frame.code : null);
        else if (heldBytes > 4 * 1024 * 1024) decide(null); // a huge first frame: just pass it on
      });
      up.on('trailers', t => { if (committed) trailers = t; });
      up.on('end', () => {
        // A 200 stream commits only once its first Connect envelope is readable, so an end before that (no byte,
        // or a truncated envelope) would hand cursor-agent a 200 without an end frame — treat it like a lost upstream.
        if (!committed && responseHeaders && streaming && agent) {
          if (upstreamStream === up) emptyEnds++;
          return upstreamLost();
        }
        if (!committed) decide(null); // no headers yet → upstreamLost
        if (!committed || upstreamStream !== up) return; // replaying elsewhere, or handled
        stream.end();
        release();
        accountManager.updateQuota(account, {});
        finish(account, Number(responseHeaders?.[':status']) || 0);
        if (agent) maybeRefreshCursorUsage(account);
      });
      up.on('error', upstreamLost);
      up.on('close', () => {
        release(); // also when the client went away first (its close cancels this stream)
        if (upstreamStream === up && !stream.destroyed && !stream.writableEnded) upstreamLost();
      });
    };

    attempt().catch(err => {
      console.error(`[TeamBuild] Stream error: ${err.message}`);
      if (!stream.destroyed) stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR);
    });
  }

  // Codex reset credits. One redemption attempt per account at a time; the
  // outcome is folded into the account at once (a "reset" makes it routable
  // again immediately) and an authoritative wham/usage refresh follows shortly
  // after so the meter reflects the backend's view. Best-effort throughout —
  // a failure here never breaks the request path, it just falls through to the
  // existing exhaustion handling.
  const RESET_CREDIT_REFRESH_DELAY_MS = 1500;
  const RESET_CREDIT_NO_CANDIDATE_LOG_MS = 60_000;
  let resetCreditNoCandidateLoggedAt = 0;
  const NO_RESET = Object.freeze({ reset: false, kind: 'no-spend', outcome: null });

  function resetCreditEligibilityOptions(model = null) {
    return {
      reserve: resetCredits.reserve,
      cooldownMs: resetCredits.cooldownMs,
      isExhausted: candidate => accountManager.isExhausted(candidate),
      // A reset on an account quarantined for the requested model restores
      // quota nobody can use for this request.
      canServe: candidate => !accountManager._isModelUnsupported(candidate, model),
    };
  }

  function scheduleResetCreditUsageRefresh(account) {
    if (!codexUsageRefresh || warmupClosed) return;
    const timer = setTimeout(() => {
      if (warmupClosed || accountManager.accounts[account.index] !== account) return;
      refreshCodexAccount(account).catch(() => { /* best-effort */ });
    }, RESET_CREDIT_REFRESH_DELAY_MS);
    timer.unref?.();
  }

  // One redemption attempt on one account. Returns { reset, kind, outcome }:
  // `reset` = routable again; `kind` classifies the attempt for the fleet walk
  // (see codexResetCreditOutcomeKind). `enforceEligibility` applies the
  // automatic-policy guards (credits known/reserve/cooldown/exhausted/can
  // serve); the operator endpoint passes false. Single-flight per account.
  async function redeemCodexResetCredit(account, reason, { enforceEligibility = true, model = null } = {}) {
    if (provider !== 'codex' || !account || account.provider !== 'codex') return NO_RESET;
    if (enforceEligibility) {
      const verdict = codexResetCreditEligibility(account, resetCreditEligibilityOptions(model));
      if (!verdict.eligible) return NO_RESET;
    }
    if (account._resetCreditPromise) return account._resetCreditPromise;
    account._resetCreditPromise = (async () => {
      try {
        // ensureTokenFresh never throws — a failed refresh only logs and may
        // park the account — so judge the result, not an exception.
        await accountManager.ensureTokenFresh(account);
        if (accountManager.accounts[account.index] !== account) return NO_RESET;
        if (!account.credential || account.status === 'error' || account.authRevoked === true
            || isTokenExpiringSoon(account.expiresAt)) {
          const outcome = { ok: false, code: 'token_refresh_failed', windowsReset: null, status: null, error: null };
          applyCodexResetCreditOutcome(account, outcome);
          console.error(`[TeamCodex] Reset credit on "${account.name}" (${reason}) skipped — credential unusable (status ${account.status})`);
          return { reset: false, kind: 'no-spend', outcome };
        }
        // Durable intent BEFORE the POST: stamp the cooldown as "pending" and
        // ask the host to persist the quota snapshot now. If the process dies
        // after the backend consumed the credit but before the outcome lands,
        // a restart still sees the cooldown (and the poll reconciles the
        // count) instead of redeeming this account a second time.
        account.quota.codexResetCreditLastAt = Date.now();
        account.quota.codexResetCreditLastOutcome = 'pending';
        hooks.onResetCreditLedger?.(account);
        const outcome = await consumeCodexResetCredit({
          account,
          upstream,
          timeoutMs: resetCredits.timeoutMs,
        });
        const reset = applyCodexResetCreditOutcome(account, outcome);
        const kind = codexResetCreditOutcomeKind(outcome);
        // …and persist the real outcome right away (the periodic snapshot is
        // 60 s apart and the exit handler does not run on SIGKILL).
        hooks.onResetCreditLedger?.(account);
        if (reset) {
          console.log(`[TeamCodex] Reset credit redeemed on "${account.name}" (${reason}): windows_reset=${outcome.windowsReset ?? '?'}, credits left=${account.quota.codexResetCredits ?? '?'}`);
        } else if (kind === 'spent-no-reset') {
          console.error(`[TeamCodex] Reset credit SPENT on "${account.name}" (${reason}) but the backend reset no windows (windows_reset=0); credits left=${account.quota.codexResetCredits ?? '?'}`);
        } else if (kind === 'indeterminate') {
          console.error(`[TeamCodex] Reset credit on "${account.name}" (${reason}) indeterminate: ${outcome.code}${outcome.error ? ` — ${outcome.error}` : ''}; refreshing usage, not trying other accounts this pass`);
        } else {
          console.log(`[TeamCodex] Reset credit NOT applied on "${account.name}" (${reason}): ${outcome.code}${outcome.error ? ` — ${outcome.error}` : ''}`);
        }
        // Re-read the authoritative meter after ANY attempt: a reset must be
        // confirmed, and an indeterminate/unexpected answer may have changed
        // the backend state without telling us.
        scheduleResetCreditUsageRefresh(account);
        return { reset, kind, outcome };
      } finally {
        account._resetCreditPromise = null;
      }
    })();
    return account._resetCreditPromise;
  }

  // Fleet-level automatic redemption: walk the eligible exhausted accounts
  // (most credits first). Stops at the first reset, and ALSO after any
  // attempt that may have spent a credit (spent-no-reset / indeterminate) —
  // moving on to the next account after those is the double-spend path.
  // Returns true when at least one account is routable again.
  // Returns { redeemed, chargePass }: `chargePass` is true when at least one
  // attempt may have spent a credit (reset / spent-no-reset / indeterminate),
  // so the caller charges the request's single pass only for spend-capable
  // work — a walk with no eligible candidate leaves the pass unspent.
  async function redeemCodexResetCreditForFleet(accounts, reason, model = null, resolved = null) {
    const nothing = { redeemed: false, chargePass: false };
    if (!resetCredits.enabled || warmupClosed) return nothing;
    // "Has the dead end been resolved by someone else?" — judged with the
    // CALLER's request scope (credential-type exclusions etc.), never with a
    // pool-wide view that could see an account this request cannot use.
    const deadEndResolved = typeof resolved === 'function'
      ? resolved
      : () => accountManager.anyUsable(null, model) || accountManager.anyCapped(null, model);
    const options = resetCreditEligibilityOptions(model);
    const candidates = rankCodexResetCreditCandidates(accounts, options);
    if (candidates.length === 0) {
      const now = Date.now();
      if (now - resetCreditNoCandidateLoggedAt >= RESET_CREDIT_NO_CANDIDATE_LOG_MS) {
        resetCreditNoCandidateLoggedAt = now;
        console.log(`[TeamCodex] Reset credit: no eligible account at the quota dead end (${describeCodexResetCreditCandidates(accounts, options).join(', ') || 'no codex accounts'})`);
      }
      return nothing;
    }
    // A walk that never reached the backend (every candidate re-judged as
    // ineligible) leaves the pass unspent; one that made ANY real attempt —
    // even a definite no-spend answer — charges it, so a request cannot
    // re-POST consume on every wait-loop iteration (cooldown 0 has no other
    // brake). The local NO_RESET sentinel is the "no attempt" marker.
    let attempted = false;
    for (const candidate of candidates) {
      // Re-judge right before acting: another request or the operator
      // endpoint may have redeemed (or exhausted the credits of) this
      // candidate while an earlier candidate's consume was in flight.
      const result = await redeemCodexResetCredit(candidate, reason, { enforceEligibility: true, model });
      if (result !== NO_RESET) attempted = true;
      if (result.reset) return { redeemed: true, chargePass: true };
      if (result.kind !== 'no-spend') return { redeemed: false, chargePass: true };
      // The dead end may have been resolved by someone else (operator reset,
      // another request's pass, a window rollover) while this attempt was in
      // flight: yield to the routable account instead of spending on the next.
      if (deadEndResolved()) return { redeemed: true, chargePass: attempted };
    }
    return { redeemed: false, chargePass: attempted };
  }

  // Handed to forwardRequest through ctx: null when automatic redemption is
  // off, so the request path stays byte-identical to the pre-feature behavior.
  const resetCreditController = resetCredits.enabled
    ? {
        policy: resetCredits.policy,
        fleet: redeemCodexResetCreditForFleet,
        // Returns the full { reset, kind } so the 429 branch can charge the
        // request's single pass for ANY outcome that may have spent a credit.
        account: (account, reason, model = null) =>
          redeemCodexResetCredit(account, reason, { enforceEligibility: true, model }),
      }
    : null;

  // Probe one account: send a minimal /v1/messages with its own auth and fold the
  // rate-limit headers into its quota. Best-effort and side-effect-light:
  //  - Never refreshes tokens — a background refresh failure could mark the account
  //    'error' and pull it from rotation before any real request proved auth. An
  //    OAuth account with an expiring token is left to the client path (which has
  //    the proper 401 → forced-refresh → error handling).
  //  - Does NOT reserve a client concurrency slot. The hard rule is "client traffic
  //    must not break". A probe that shared the per-account cap would inevitably
  //    subtract one client slot, which — with the overflow queue disabled — lets
  //    the proxy itself 429 a client when every slot is momentarily taken (no
  //    account to fail over to). So the cap is left entirely to clients; a probe is
  //    at most ONE extra concurrent request on an account that was idle when it
  //    started (warmupCandidates requires inflight===0; real traffic
  //    concentrates on the *measured* sticky account, not here). The one probe
  //    that reaches a BUSY account — the Fable refresh, whose window that
  //    account's own responses never bring — takes a real slot instead, and
  //    stands down when none is free. maxConcurrent is a
  //    conservative soft cap kept under Anthropic's real per-account limit (see
  //    CLAUDE.md, "the cap is not a hard binding"), so that transient +1 stays
  //    safe — and in the unlikely event it did cause a client rate-429, the
  //    existing 429 failover transparently recovers it, whereas a probe-induced
  //    capacity 429 could not.
  //  - Learns ONLY from a response upstream accepted (2xx) or an account-level
  //    quota 429 ('rejected') — a 4xx / non-exhaustion 429 / 5xx never mutates state.
  // OAuth usage reports Fable in limits[]. Response headers alone leave idle
  // accounts stale and cannot recover a missing model window reliably.
  async function refreshAnthropicUsage(account, force = false) {
    if (!anthropicUsageUrl || !activeWarmup || warmupClosed) return false;
    if (account.type !== 'oauth' || account.subscriptionDisabled) return false;
    if (account._anthropicUsagePromise) return account._anthropicUsagePromise;
    // Backoff binds forced refreshes too: Retry-After is the server's call, an
    // early retry only earns another 429, and returning false lets
    // warmupAccount measure 5h/7d with the message probe instead.
    if (Date.now() < (account._anthropicUsageBackoff?.until || 0)) return false;
    // A credential without the user:profile scope (long-lived setup tokens) can
    // never read the report; skip until the credential changes (re-login/swap).
    if (account._anthropicUsageScopeless
        && account._anthropicUsageScopeless === credentialFingerprint(account.credential)) return false;
    if (!force && Date.now() - (account._anthropicUsageCheckedAt || 0) < 60_000) return false;
    // Never refreshes a token (like the message probe): after downtime every
    // token may be lapsed, and one refresh per account at once would burst the
    // token endpoint and park whichever fail. The keep-alive sweep (one at a
    // time) and R (refreshQuotaAll refreshes first) own refreshing.
    if (isTokenExpiringSoon(account.expiresAt)) return false;
    account._anthropicUsageCheckedAt = Date.now();
    account._anthropicUsagePromise = (async () => {
      const probe = probeSignal();
      try {
        const res = await fetch(anthropicUsageUrl, {
          headers: { authorization: `Bearer ${account.credential}`, 'anthropic-beta': 'oauth-2025-04-20' },
          redirect: 'error', signal: probe.signal,
        });
        if (res.status === 403) {
          const text = await res.text().catch(() => '');
          let err = null;
          try { err = JSON.parse(text)?.error; } catch { /* not JSON */ }
          if (err?.type === 'permission_error' && (err.details?.error_code === 'oauth_scope_insufficient'
              || (Array.isArray(err.details?.required_scopes) && err.details.required_scopes.includes('user:profile')))) {
            account._anthropicUsageScopeless = credentialFingerprint(account.credential);
            delete account._anthropicUsageBackoff;
            if (!warmupClosed) console.error(`[TeamClaude] OAuth usage report unavailable for "${account.name}": token lacks the user:profile scope — not calling it again until the credential changes (message probe measures quota)`);
            return false;
          }
          backOffAnthropicUsage(account, 403);
          return false;
        }
        if (res.status === 429) {
          await res.body?.cancel();
          backOffAnthropicUsage(account, 429, res.headers.get('retry-after'));
          return false;
        }
        if (!res.ok) { await res.body?.cancel(); throw new Error(`HTTP ${res.status}`); }
        const data = await res.json();
        const headers = {};
        const put = (label, percent, reset) => {
          const at = typeof reset === 'string' ? Date.parse(reset) : NaN;
          if (typeof percent !== 'number' || !Number.isFinite(percent) || percent < 0 || percent > 100
              || !Number.isFinite(at) || at <= Date.now()) return;
          headers[`anthropic-ratelimit-unified-${label}-utilization`] = String(percent / 100);
          headers[`anthropic-ratelimit-unified-${label}-reset`] = String(Math.ceil(at / 1000));
        };
        put('5h', data.five_hour?.utilization, data.five_hour?.resets_at);
        put('7d', data.seven_day?.utilization, data.seven_day?.resets_at);
        for (const limit of Array.isArray(data.limits) ? data.limits : []) {
          if (limit?.kind === 'weekly_scoped' && !limit.scope?.surface
              && /^fable(?:\s|$)/i.test(limit.scope?.model?.display_name || '')) {
            put('7d_oi', limit.percent, limit.resets_at);
          }
        }
        if (!Object.keys(headers).length) throw new Error('No valid quota windows');
        if (warmupClosed || accountManager.accounts[account.index] !== account) return false;
        headers['anthropic-ratelimit-unified-status'] = account.quota.unifiedStatus;
        // `five_hour: null` (key present, value null) is how the usage endpoint
        // reports an account with no 5-hour window (verified Ultra, 2026-10-30);
        // with a valid 7d it feeds the same "accepted, 7d but no 5h" rule as a
        // /v1/messages response. A five_hour object whose reset is missing (an
        // idle window) is dropped by put() — passing no status there keeps the
        // flag unchanged instead of falsely stating "no 5h window".
        const noFiveHour = Object.hasOwn(data, 'five_hour') && data.five_hour === null;
        accountManager.updateQuota(account, headers, noFiveHour ? { status: res.status } : {});
        delete account._anthropicUsageBackoff;
        delete account._anthropicUsageScopeless;
        return true;
      } catch (err) {
        if (!warmupClosed) console.error(`[TeamClaude] OAuth usage refresh failed for "${account.name}": ${err.message}`);
        return false;
      } finally {
        probe.cleanup();
      }
    })();
    try { return await account._anthropicUsagePromise; }
    finally { delete account._anthropicUsagePromise; }
  }

  // Per-account backoff for the usage endpoint, memory only (a restart costs
  // one call that re-learns it). The same tokens are shared by several
  // machines, so a 0-60 s jitter keeps them from retrying in lockstep. 429
  // follows Retry-After (seconds or HTTP date; 5 min if absent/invalid, 1 h
  // cap); 403 is deterministic and waits 1 h. Logged once per failure streak.
  function credentialFingerprint(credential) {
    return createHash('sha256').update(String(credential ?? '')).digest('hex').slice(0, 16);
  }

  function backOffAnthropicUsage(account, status, retryAfter) {
    let wait = 3600_000;
    if (status === 429) {
      const secs = Number(retryAfter);
      const at = Date.parse(retryAfter ?? '');
      wait = retryAfter && Number.isFinite(secs) && secs > 0 ? secs * 1000
        : Number.isFinite(at) && at > Date.now() ? at - Date.now() : 300_000;
      wait = Math.min(wait, 3600_000);
    }
    wait += Math.floor(Math.random() * 60_000);
    const prev = account._anthropicUsageBackoff;
    if (prev?.status !== status && !warmupClosed) {
      console.error(`[TeamClaude] OAuth usage refresh for "${account.name}" got HTTP ${status} — backing off ${Math.round(wait / 1000)}s (message probe measures 5h/7d meanwhile)`);
    }
    account._anthropicUsageBackoff = { status, until: Date.now() + wait };
  }

  function refreshAnthropicQuotaAll() {
    if (!anthropicUsageUrl) return Promise.resolve([]);
    return Promise.all(accountManager.accounts.filter(a =>
      a.type === 'oauth' && a.enabled !== false && a.status !== 'error')
      .map(a => refreshAnthropicUsage(a)));
  }

  // The probe shape for one account — the one place warm-up, the timer passes
  // and R choose it: the window template unless this account was refused its
  // model (the entitlement 404, marked unsupported like the request path
  // does), else the other accepted template; null when it can use neither.
  function probeTemplateFor(account) {
    for (const t of [windowTemplate, plainTemplate]) {
      if (t && !accountManager._isModelUnsupported(account, t.model)) return t;
    }
    return null;
  }

  // Why the last probe of this account measured nothing — R's result names it.
  const probeSkipped = (account, why) => { account._probeOutcome = why; return false; };

  // A probe that reached upstream and measured nothing: one line per streak
  // of such probes of one model on one account (a probe of that model that
  // measures ends it), with the HTTP code and error.type only — never the
  // body or a credential.
  function noteFruitlessProbe(account, modelName, status, errType, note = '') {
    const why = `HTTP ${status}${errType ? ` ${errType}` : ''}`;
    account._probeOutcome = why;
    account._fruitlessProbes ??= new Set();
    if (account._fruitlessProbes.has(modelName) || warmupClosed) return;
    account._fruitlessProbes.add(modelName);
    console.error(`[TeamClaude] Warm-up probe for "${account.name}" measured nothing (${why}, model ${modelName})${note}`);
  }

  async function warmupAccount(account, { force = false, model = null, again = false } = {}) {
    // The usage report measures an OAuth account outright; fall back to the
    // probe only when it is unavailable (custom upstream, endpoint failure).
    // `again` = the immediate re-probe after a refused model: the report was
    // just asked.
    if (!again && await refreshAnthropicUsage(account, force)) {
      delete account._probeOutcome;
      return true;
    }
    if (!hasProbeTemplate() || warmupClosed) return probeSkipped(account, 'no probe template yet');
    if (account._warming) return probeSkipped(account, 'a probe was already running');
    // `model` swaps only the model (Fable top-up). Its base may be a template
    // whose own model this account was refused: the swap keeps only its
    // version/beta (an OAuth swap sends the Claude Code line as its system).
    const base = probeTemplateFor(account) ?? (model ? windowTemplate ?? plainTemplate : null);
    if (!base) {
      return probeSkipped(account, `no probe shape it can use (${[windowTemplate, plainTemplate]
        .filter(Boolean).map(t => t.model).join(', ')} not available to it)`);
    }
    const template = model ? { ...base, model } : base;
    // Don't refresh from a background probe; skip an OAuth account that needs one.
    if (account.type === 'oauth' && isTokenExpiringSoon(account.expiresAt)) {
      return probeSkipped(account, 'token about to expire');
    }
    // Re-confirm it's still an available, unmeasured, idle candidate — unless
    // this is a FORCED re-measure (TUI Reload), which deliberately probes
    // already-measured (and even throttled/near-quota) accounts to pull fresh
    // upstream numbers. The idle/enabled screening for that path lives in
    // refreshQuotaAll.
    if (!force && !accountManager.warmupCandidates().includes(account)) return probeSkipped(account, 'no longer a warm-up candidate');
    // An account already serving requests (the Fable refresh and R reach those)
    // gets a real slot for the probe, or none at all when it is full, so a
    // probe never takes it past its cap. An idle one keeps the no-slot rule.
    // The price of a real slot: with `overflowQueueTimeoutMs: 0` (no overflow
    // queue) and every account full, a client that arrives during the probe
    // (well under a second for max_tokens 1) gets the proxy's own 429; with the
    // default 15 s queue it waits for the slot instead.
    const reserved = account.inflight > 0;
    if (reserved && !accountManager._hasCapacity(account)) return probeSkipped(account, 'no free slot');
    if (reserved) account.inflight++;
    account._warming = true;
    const probe = probeSignal();
    // Set when the probe was refused its model and another shape can measure.
    let measureAgain = false;
    try {
      const headers = { 'content-type': 'application/json', 'anthropic-version': template.version };
      if (template.beta) headers['anthropic-beta'] = template.beta;
      if (account.type === 'oauth') headers['authorization'] = `Bearer ${account.credential}`;
      else headers['x-api-key'] = account.credential;

      const res = await fetch(`${upstream}/v1/messages`, {
        method: 'POST', headers, body: buildProbeBody(template, !!model && account.type === 'oauth'), signal: probe.signal,
      });
      // A completed 2xx is authoritative proof that this organization can use
      // Claude Code again. Clear the durable quarantine before folding quota so
      // the account immediately returns to selection and the config flag is
      // removed through onAccountFlag.
      if (res.ok && account.subscriptionDisabled
          && accountManager.accounts[account.index] === account) {
        console.log(`[TeamClaude] Subscription access recheck succeeded for "${account.name}" — returning account to rotation`);
        accountManager.setSubscriptionDisabled(account, false);
        delete account._subscriptionRecheckAt;
      }
      // Any probe 2xx is the backend accepting this credential: it clears a 401
      // suspicion (and the forced-refresh skip) like a proxied 2xx would.
      if (res.ok) accountManager.clearAuthDoubt(account, 'answered a probe');
      if (res.ok && accountManager.accounts[account.index] === account && accountManager.clearAuthPark(account)) {
        console.log(`[TeamClaude] Auth recheck succeeded for "${account.name}" — returning account to rotation`);
        delete account._subscriptionRecheckAt;
      }
      const rl = {};
      for (const [k, v] of res.headers.entries()) {
        if (k.startsWith('anthropic-ratelimit-')) rl[k] = v;
      }
      // An error body is small: read it for the entitlement verdict and its
      // error.type. A 2xx body (a stream) is cancelled unread.
      let text = '';
      if (res.ok) await res.body?.cancel();
      else text = await res.text().catch(() => '');
      // Learn ONLY from a response upstream accepted (2xx) or an *account-level*
      // quota 429 — one whose `unified-status` is `rejected` (the account is
      // genuinely over its limit). A non-exhaustion 429 (request-rate / global /
      // transient) carries rate-limit headers too but is NOT account state;
      // folding it in would wrongly mark the account measured/unavailable and
      // break best-effort. updateQuota by OBJECT is reindex-safe; still skip a
      // detached (removed-mid-fetch) account.
      const accountExhausted429 = res.status === 429
        && rl['anthropic-ratelimit-unified-status'] === 'rejected';
      if ((res.ok || accountExhausted429) && Object.keys(rl).length
          && accountManager.accounts[account.index] === account) {
        accountManager.updateQuota(account, rl, { status: res.status });
        // A Fable-shaped probe rejected for that model's window alone (5h/7d
        // under the threshold) is not the account's exhaustion: don't leave the
        // per-response `rejected` that isExhausted() reads (a recovery request
        // would drop its account pin for it until the next response).
        if (accountExhausted429 && (model || template._elicitsModelWeekly)
            && accountManager.isModelExhausted(account, template.model)
            && !accountManager._isNearQuota(account)) {
          account.quota.unifiedStatus = null;
        }
        // Convergence accounting: a probe that leaves the account fully
        // measured resets the fruitless-probe counter; one that leaves it
        // half-measured (a header family missing) counts toward the cap.
        if (accountManager._fullyMeasured(account)) {
          account._partialProbes = 0;
        } else {
          account._partialProbes = (account._partialProbes || 0) + 1;
          account._lastFruitlessProbeAt = Date.now(); // paces the slow retry backstop
        }
        // Model-weekly (Fable) budget: a response carrying a 7d_* window
        // clears it; a Fable-shaped probe whose response did NOT (this account
        // just doesn't report it) counts toward the cap so the Fable pass below
        // doesn't probe it forever. A lower-tier probe says nothing either way.
        if (Object.keys(rl).some(k => k.startsWith('anthropic-ratelimit-unified-7d_'))) {
          account._mwProbes = 0;
        } else if (model || template._elicitsModelWeekly) {
          account._mwProbes = (account._mwProbes || 0) + 1;
        }
        account._fruitlessProbes?.delete(template.model); // a later failure starts a new streak
        delete account._probeOutcome;
        console.log(`[TeamClaude] Warm-up measured account "${account.name}"`);
        return true; // quota actually folded — the forced-refresh path counts these
      }
      if (accountManager.accounts[account.index] !== account) return probeSkipped(account, 'removed');
      // The probe reached upstream and measured nothing.
      let errType = null;
      try { errType = JSON.parse(text)?.error?.type; } catch { /* not JSON */ }
      errType = typeof errType === 'string' && /^[a-z_]{1,64}$/.test(errType) ? errType : null;
      let note = '';
      // Not granted this model: the request path's verdict and mark, then
      // measure at once with the shape this account can use, if any.
      if (res.status === 404 && isAnthropicModelNotFound(text, template.model)) {
        accountManager.markModelUnsupported(account, template.model, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS);
        // A refused window template was no Fable attempt: the next tick's
        // Fable pass measures that window with the swap instead.
        if (!model && template._elicitsModelWeekly) delete account._mwProbeAt;
        const next = model ? null : probeTemplateFor(account);
        measureAgain = next !== null;
        note = ` — model not available to this account, marked for ${ANTHROPIC_MODEL_NOT_FOUND_TTL_MS / 3_600_000} h`
          + (model ? '' : next ? `; measuring with ${next.model}` : '; no other probe shape yet');
      }
      if (res.ok || (res.status >= 400 && res.status < 500 && res.status !== 429)) {
        // The probe COMPLETED with a DETERMINISTIC fruitless outcome — a 2xx
        // with no rate-limit headers (contract violation that will repeat), or
        // a 4xx (bad shape / revoked auth / a model not granted — same next
        // time). Count it toward the convergence cap so such an
        // upstream/account is not probed every interval forever. Transient
        // trouble — 5xx, a non-exhaustion 429, or a network failure (the catch
        // below) — is deliberately NOT counted: a fully unmeasured account has
        // no reset timestamp, so no sweep would ever clear its counter, and
        // counting a passing blip would abandon it permanently even after
        // upstream recovers.
        if (model) {
          // The swapped model was refused (e.g. 400 unknown model): spend the
          // whole Fable top-up budget instead of retrying it every interval.
          account._mwProbes = accountManager.maxWarmupTries;
          note += ' — Fable probe model (modelWeeklyProbeModel) refused: Fable weekly refresh paused for this account until R or its weekly reset';
        } else {
          account._partialProbes = (account._partialProbes || 0) + 1;
          account._lastFruitlessProbeAt = Date.now(); // paces the slow retry backstop
        }
      }
      noteFruitlessProbe(account, template.model, res.status, errType, note);
    } catch (err) {
      // Best-effort: leave the account unmeasured (exactly as before warm-up).
      account._probeOutcome = `probe failed: ${err.message}`;
      console.error(`[TeamClaude] Warm-up probe failed for "${account.name}": ${err.message}`);
    } finally {
      probe.cleanup(); // clear the timeout + warmupAbort listener now (not 15s later)
      account._warming = false;
      if (reserved) accountManager.releaseAccount(account);
    }
    // Refused its model with another shape left: measure now, not next age.
    // Bounded: the refused model is marked, so the retry picks another shape.
    if (measureAgain && !warmupClosed) return warmupAccount(account, { force: true, again: true });
    return false; // skipped, fruitless, or failed — nothing was measured
  }

  // Forced fleet re-measure (TUI Reload / R): probe EVERY idle account —
  // measured or not, ENABLED OR DISABLED — so the dashboard reflects fresh
  // upstream numbers on demand. Usage spent from other devices/sessions never
  // flows through this proxy, so the displayed values can drift until the next
  // organic measurement or idle re-measure (remeasureStale, enabled accounts
  // only). Disabled accounts are out of *rotation*, not
  // out of *monitoring*: R is an explicit "show me everything" action, and a
  // probe is read-only (it routes no client traffic), so refreshing a disabled
  // account's dashboard row is safe and is what the user expects.
  // Throttled/near-quota accounts are included on purpose (their exhausted-429
  // responses still carry authoritative quota headers). An account with a
  // request in flight is skipped (that response refreshes it anyway) unless a
  // Fable-shaped probe can run — its responses may never bring that window —
  // and then probes in a real slot (warmupAccount). OAuth accounts get the
  // Fable-shaped probe (one response carries every window), and the template as
  // committed when that measured nothing (e.g. the swapped model refused) and
  // the account was idle when R started. The
  // convergence budgets are renewed first — an explicit user action is a fresh
  // reason to probe. Returns { targets, measured }, or -1 when no probe template
  // exists yet (nothing has flowed through the proxy, so there is no
  // known-accepted request shape to replay).
  const sendJson = (res, status, payload) => {
    res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
    res.end(JSON.stringify(payload));
  };
  const teamproxyError = (res, status, type, message) => sendJson(res, status, { type: 'error', error: { type, message } });

  // One account's numbers now (a `use` of an account at its limit): the
  // measurement R takes for it, nothing more. grok has no quota to poll.
  async function remeasureAccount(account) {
    try {
      if (provider === 'codex') return Boolean(await refreshCodexAccount(account));
      if (provider === 'agy') return await refreshAgyAccount(account);
      if (provider === 'cursor') return await refreshCursorAccount(account);
      if (provider === 'grok') return false;
      return await warmupAccount(account, { force: true });
    } catch {
      return false;
    }
  }

  // Manual switchover (AccountManager.useAccount): use `account` now, the order
  // untouched. One at its limit only (not off, errored, throttled or cooling)
  // is measured once first — an operator may just have reset it upstream, which
  // the numbers here cannot know yet.
  async function useAccountNow(account) {
    const first = accountManager.useAccount(account);
    if (first.ok || first.reason !== 'limit') return first;
    await remeasureAccount(account);
    return accountManager.useAccount(account);
  }

  // GET /teamproxy/status | /teamproxy/hud, POST /teamproxy/reload,
  // POST /teamproxy/accounts/<n>/{enable,disable,priority,use}, POST /teamproxy/use/auto.
  // enable/disable/priority write the config exactly like `<pool> enable|disable|priority`
  // and reload the accounts the same way (hooks.onAccountAction); use and
  // use/auto change only the running state (manual switchover, no config
  // write); reload is the `<pool> reload` probe.
  async function handleTeamproxy(req, res) {
    const path = req.url.split('?', 1)[0];
    const pool = TEAMPROXY_POOLS[provider];
    if (req.method === 'GET' && path === '/teamproxy/status') {
      sendJson(res, 200, buildTeamproxyStatus(accountManager.getStatus({ includeIdentity: true }),
        { pool, version: hooks.teamproxyVersion ?? null }));
      return;
    }
    if (req.method === 'GET' && path === '/teamproxy/hud') {
      res.writeHead(200, {
        'Content-Type': 'text/html; charset=utf-8',
        'Cache-Control': 'no-store',
        'Referrer-Policy': 'no-referrer',
        'X-Content-Type-Options': 'nosniff',
        'Content-Security-Policy': "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
      });
      res.end(HUD_HTML);
      return;
    }
    if (req.method !== 'POST') {
      teamproxyError(res, path === '/teamproxy/status' || path === '/teamproxy/hud' ? 405 : 404, 'not_found_error', 'Unknown teamproxy resource.');
      return;
    }
    if (path === '/teamproxy/reload') {
      const result = await joinQuotaReload();
      if (result === -1 || result == null) {
        teamproxyError(res, 409, 'quota_reload_unavailable',
          'No request has flowed through the proxy yet, so there is nothing to re-measure with.');
        return;
      }
      sendJson(res, 200, { ...result, total: accountManager.accounts.length });
      return;
    }
    if (path === '/teamproxy/use/auto') {
      const released = accountManager.releaseManual();
      const current = accountManager.accounts[accountManager.currentIndex];
      sendJson(res, 200, { ok: true, released: released?.name ?? null, current: current?.name ?? null });
      return;
    }
    const match = /^\/teamproxy\/accounts\/([1-9]\d{0,3})\/(enable|disable|priority|use)$/.exec(path);
    if (!match) {
      teamproxyError(res, 404, 'not_found_error', 'Unknown teamproxy resource.');
      return;
    }
    const account = accountManager.accounts[Number(match[1]) - 1];
    if (!account) {
      teamproxyError(res, 404, 'not_found_error', `No account number ${match[1]}.`);
      return;
    }
    const action = match[2];
    const body = await readSmallJson(req);
    // A screen that names the account it means: a number that now points at
    // another account (the list changed under a stale screen) changes nothing.
    // No `name` = an older client, served by number as before.
    if (body && typeof body === 'object' && typeof body.name === 'string' && body.name !== account.name) {
      sendJson(res, 409, { error: 'account_changed', n: Number(match[1]), name: account.name });
      return;
    }
    let priority = null;
    if (action === 'priority') {
      priority = body && typeof body === 'object' ? parsePriority(body.priority ?? null) : null;
      if (!priority || body?.priority === undefined) {
        teamproxyError(res, 400, 'invalid_request_error', 'Send {"priority": <number|"top"|"auto">}.');
        return;
      }
    } else if (body === undefined) {
      teamproxyError(res, 400, 'invalid_request_error', 'Invalid body.');
      return;
    }
    if (action === 'use') {
      const verdict = await useAccountNow(account);
      if (!verdict.ok) {
        // reason: disabled | error | throttled | cooling | limit | removed (AccountManager._manualBlock).
        sendJson(res, 409, { error: 'account_unusable', n: Number(match[1]), name: account.name, reason: verdict.reason });
        return;
      }
      sendJson(res, 200, { ok: true, n: Number(match[1]), name: account.name, manual: true });
      return;
    }
    if (!hooks.onAccountAction) {
      teamproxyError(res, 404, 'not_found_error', 'Account actions are not available here.');
      return;
    }
    try {
      const found = await hooks.onAccountAction(account.name, action, priority);
      if (!found) {
        teamproxyError(res, 404, 'not_found_error', `Account "${account.name}" is not in the config.`);
        return;
      }
      const after = accountManager.accounts.find(a => a.name === account.name);
      sendJson(res, 200, {
        ok: true,
        n: Number(match[1]),
        name: account.name,
        enabled: after ? after.enabled !== false : null,
        priority: after?.priority ?? null,
        tiedWith: after ? tiedWith(accountManager.accounts, after) : [],
      });
    } catch (err) {
      teamproxyError(res, 500, 'account_action_failed', err.message);
    }
  }

  async function refreshQuotaAll() {
    if (provider === 'codex') return refreshCodexQuotaAll();
    if (provider === 'agy') return refreshAgyQuotaAll();
    if (provider === 'grok') return refreshGrokTierAll();
    if (provider === 'cursor') return refreshCursorUsageAll();
    if (!activeWarmup || warmupClosed || (!hasProbeTemplate() && !anthropicUsageUrl)) return -1;
    // Per account: the Fable model depends on the template it can use.
    const fableModels = new Map(accountManager.accounts.map(a => [a, modelWeeklyModel(a)]));
    const fableShaped = a => a.type === 'oauth' && fableModels.get(a) !== undefined;
    const targets = accountManager.accounts.filter(a =>
      (a.status !== 'error' || a.errorReason === 'subscription-disabled')
      && (a.inflight === 0 || fableShaped(a)) && !a._warming);
    // Busy now: their own responses refresh 5h/7d, so only the Fable probe goes.
    const busy = new Set(targets.filter(a => a.inflight > 0));
    // Revive lapsed tokens FIRST. Background probes never refresh tokens (a
    // background failure could mark an account 'error' before any real request
    // proved auth), so an account that has sat idle past its token lifetime
    // gets silently skipped by warmupAccount's expiring-token guard — the
    // no.1 reason a fleet-wide refresh would quietly update almost nothing.
    // An explicit user action (R) is the right moment to pay that refresh:
    // failures are the same actionable truth the client path would surface.
    await Promise.all(targets.map(a =>
      accountManager.ensureTokenFresh(a).catch(() => { /* surfaces via status/error below */ })));
    const alive = targets.filter(a =>
      a.status !== 'error' || a.errorReason === 'subscription-disabled');
    // Renew both probe budgets — R is an explicit "measure everything now".
    const now = Date.now();
    for (const a of alive) { a._partialProbes = 0; a._mwProbes = 0; delete a._probeOutcome; }
    const outcomes = new Map(await Promise.all(alive.map(async a => {
      if (!fableShaped(a)) return [a, await warmupAccount(a, { force: true })];
      const fableModel = fableModels.get(a);
      a._mwProbeAt = now; // the timer's Fable pass then waits a full age
      return [a, await warmupAccount(a, { force: true, model: fableModel })
        || (fableModel !== null && !busy.has(a) && await warmupAccount(a, { force: true }))];
    })));
    // Honest accounting: `targets` is what the user asked to refresh, `measured`
    // is what actually got fresh data — the TUI reports M/N, never a blanket
    // "refreshed N" while probes silently skipped or failed — and `unmeasured`
    // names the rest and why (also logged, one line).
    const unmeasured = targets.filter(a => !outcomes.get(a)).map(a => ({
      name: a.name,
      reason: !outcomes.has(a) ? `error (${a.errorReason || 'token refresh failed'})`
        : a._probeOutcome || 'not measured',
    }));
    if (unmeasured.length && !warmupClosed) {
      console.error(`[TeamClaude] Quota re-measure: not measured — ${unmeasured
        .map(u => `"${u.name}" (${u.reason})`).join(', ')}`);
    }
    return {
      targets: targets.length,
      measured: [...outcomes.values()].filter(Boolean).length,
      unmeasured,
    };
  }

  // The model a Fable-window (7d_*) probe sends: null = the template as
  // committed (its own response carried the window), a string = the template
  // with only the model swapped to the configured Fable probe model (real Fable
  // traffic still upgrades the template itself via commitProbeTemplate, after
  // which no swap is needed), undefined = no such probe (none committed, or
  // the probe model is turned off). Per account: one refused the window
  // template's model is measured with the other one, which brings no window.
  function modelWeeklyModel(account) {
    if (!hasProbeTemplate()) return undefined;
    return probeTemplateFor(account)?._elicitsModelWeekly ? null : modelWeeklyProbeModel ?? undefined;
  }

  // Model-weekly (Fable) refresh: the 7d_oi window only arrives on Fable-tier
  // responses, so neither lower-tier traffic nor a lower-tier probe ever
  // refreshes it, and quota.updatedAt (which those keep fresh) can't tell. An
  // account fully measured for 5h/7d whose Fable window is missing — or, with
  // quotaMaxAgeMs, older than that by its own stamp — gets one Fable-shaped
  // probe per quotaMaxAgeMs (`needsModelWeekly`, bounded by _mwProbes), so
  // every proxy sharing an account shows the upstream number within an age
  // and a tick. The response carries 5h/7d too, so it also counts as the idle
  // re-measure (that pass runs later on the tick and stands down). Accounts
  // serving requests are included — their own responses never bring the
  // window — and probe in a real slot (warmupAccount). Force-probes so the
  // fully-measured guard doesn't exclude them; skips disabled/error accounts
  // and, like the idle re-measure, a token about to expire.
  async function topUpModelWeekly() {
    if (!activeWarmup || warmupClosed) return;
    const now = Date.now();
    // Per account: the template it can use decides whether the Fable probe is
    // that template (null) or the swap (a string).
    const models = new Map(accountManager.accounts.map(a => [a, modelWeeklyModel(a)]));
    // A full account is left for a later tick, not charged an attempt.
    const targets = accountManager.accounts.filter(a => models.get(a) !== undefined
      && accountManager._keepsMeasured(a) && !a._warming
      && (a.inflight === 0 || accountManager._hasCapacity(a))
      && !(a.type === 'oauth' && isTokenExpiringSoon(a.expiresAt))
      && accountManager.needsModelWeekly(a, quotaMaxAgeMs, now));
    for (const a of targets) a._mwProbeAt = now;
    await Promise.all(targets.map(async a => {
      const model = models.get(a);
      if (await warmupAccount(a, { force: true, model }) || !model || quotaMaxAgeMs <= 0) return;
      // The swapped probe measured nothing (5xx, a 429 without `rejected`, a
      // refused model, a timeout). The idle re-measure stood down for it this
      // tick and, paced by _remeasureAt, would stand down every tick it fails,
      // so 5h/7d would never refresh: send the template, under that pass's own
      // conditions (needsRemeasure minus the pacing this tick already set).
      if (a.inflight === 0 && accountManager._keepsMeasured(a) && accountManager._fullyMeasured(a)
          && Date.now() - (a.quota.updatedAt || 0) >= quotaMaxAgeMs) {
        await warmupAccount(a, { force: true });
      }
    }));
  }

  // Partial-quota top-up: after a restart the lazy sweep clears an expired
  // session (5h) window while a still-future weekly (7d) window survives, so an
  // account is measured for one window only. `_isMeasured` (any-data) is already
  // true, so warmupUnmeasured skips it; it isn't fully measured, so
  // needsModelWeekly skips it too — and if the surviving weekly window is
  // exhausted, no real traffic reaches it. Its session/Fable numbers stay a
  // permanent blank. Re-probe such accounts (bounded by _partialProbes) so one
  // response repopulates both windows. Force-probes so the near-quota guard
  // doesn't exclude an exhausted account (its exhausted-429 still carries
  // authoritative 5h/7d headers); still skips in-flight/disabled/error accounts.
  // Unlike topUpModelWeekly this needs no window-eliciting template — any
  // accepted probe shape repopulates the unified windows.
  async function topUpPartialQuota() {
    if (!activeWarmup || warmupClosed || !hasProbeTemplate()) return;
    const targets = accountManager.accounts.filter(a =>
      a.enabled !== false && a.status !== 'error' && a.inflight === 0 && !a._warming
      && accountManager.needsPartialRemeasure(a));
    if (!targets.length) return;
    // Revive lapsed tokens FIRST (same rationale as refreshQuotaAll): a partial
    // account is typically weekly-exhausted → out of rotation → zero client
    // traffic → its OAuth token lapses past the 8h lifetime, and warmupAccount
    // deliberately skips expiring-token accounts (background probes never
    // refresh). Without this step the re-probe silently never happens and the
    // session/Fable blanks persist (measured 2026-07-22: 6 accounts stuck).
    // A refresh failure marks the account 'error', which drops it from future
    // targets — no retry loop; a success is one refresh per ~8h, negligible.
    await Promise.all(targets.map(a =>
      accountManager.ensureTokenFresh(a).catch(() => { /* surfaces via status */ })));
    const alive = targets.filter(a => a.status !== 'error');
    if (!alive.length) return;
    await Promise.all(alive.map(a => warmupAccount(a, { force: true })));
  }

  // Idle re-measure: usage spent from another machine never flows through this
  // proxy, so an account it leaves idle keeps its old numbers until it is used
  // again (2026-11-10: an account read 0% here while other machines had spent
  // 38% of it). Re-probe accounts whose numbers are older than quotaMaxAgeMs
  // through R's own path (warmupAccount force). Unlike R it never refreshes a
  // token — an expiring one is left to the keep-alive sweep and picked up on a
  // later tick — so a failure leaves the account exactly as it was. Runs last
  // on the timer, so when the Fable top-up probes the same account this tick,
  // its probe goes first and this one stands down (warmupAccount's _warming).
  async function remeasureStale() {
    if (!activeWarmup || warmupClosed || !hasProbeTemplate() || quotaMaxAgeMs <= 0) return;
    const now = Date.now();
    const targets = accountManager.accounts.filter(a => !a._warming
      && !(a.type === 'oauth' && isTokenExpiringSoon(a.expiresAt))
      && accountManager.needsRemeasure(a, quotaMaxAgeMs, now));
    // A template that brings the Fable window makes this probe Fable-shaped
    // too: count it as the Fable attempt, so a failed one isn't followed by a
    // second Fable-shaped probe from topUpModelWeekly inside the same age.
    for (const a of targets) {
      a._remeasureAt = now;
      if (probeTemplateFor(a)?._elicitsModelWeekly) a._mwProbeAt = now;
    }
    await Promise.all(targets.map(a => warmupAccount(a, { force: true })));
  }

  // Revalidate the two quarantines a known probe can disprove: the narrowly
  // classified organization-access 403, and an Anthropic request-path
  // 'auth-revoked' park (the 401 evidence rule's — it can be wrong under a
  // partial upstream flutter). A probe's 2xx returns the account (in
  // warmupAccount); a 401 leaves it and is no evidence about anyone. A revoked
  // credential cannot answer 2xx, so it never returns; refresh-failed parks
  // keep their own healing (the token sweep). Each account is paced before
  // dispatch so overlapping timer/template triggers cannot duplicate probes.
  const rechecked = a => (a.subscriptionDisabled === true && a.errorReason === 'subscription-disabled')
    || (a.provider === 'anthropic' && a.status === 'error' && a.errorReason === 'auth-revoked');
  async function recheckSubscriptionDisabled() {
    if (!activeWarmup || warmupClosed || !hasProbeTemplate()
        || subscriptionRecheckIntervalMs <= 0) return;
    const now = Date.now();
    const targets = accountManager.accounts.filter(a =>
      a.enabled !== false && rechecked(a)
      && a.inflight === 0 && !a._warming
      && (!a._subscriptionRecheckAt || now >= a._subscriptionRecheckAt));
    if (!targets.length) return;
    for (const account of targets) {
      account._subscriptionRecheckAt = now + subscriptionRecheckIntervalMs;
    }
    await Promise.all(targets.map(async account => {
      await accountManager.ensureTokenFresh(account)
        .catch(() => { /* keep quarantined; the next interval retries */ });
      if (!rechecked(account)) return false;
      // `again`: skip the OAuth usage report — only the probe request's own
      // answer says whether this credential is accepted for inference.
      return warmupAccount(account, { force: true, again: account.errorReason === 'auth-revoked' });
    }));
  }

  // Probe every currently-unmeasured idle account in parallel. Guarded so two
  // triggers (first-commit + the interval) can't run overlapping fan-outs.
  async function warmupUnmeasured() {
    if (!activeWarmup || warmupClosed || !hasProbeTemplate() || warmupInFlight) return;
    warmupInFlight = true;
    try {
      await Promise.all(accountManager.warmupCandidates().map(a => warmupAccount(a)));
    } finally {
      warmupInFlight = false;
    }
  }

  // Periodic warm-up: re-measures any account that is still unmeasured — including
  // one whose quota window just reset (its utilization is cleared, so the
  // dashboard reads "—" again) — without waiting for client traffic to reach it.
  let warmupTimer = null;
  if (activeWarmup && warmupIntervalMs > 0) {
    warmupTimer = setInterval(() => {
      // Sweep expired quota windows first: a rolled-over window keeps its
      // account "measured" (with stale values) until some request-path sweep
      // runs, and warm-up only probes UNMEASURED accounts — so without this an
      // idle proxy would never re-measure after a reset. Sweep → unmeasured →
      // the fan-out below re-probes → fresh data → ordering/display update.
      accountManager.sweepExpired();
      refreshAnthropicQuotaAll();
      warmupUnmeasured();
      topUpPartialQuota(); // heal half-measured accounts (a window swept, the other survives)
      topUpModelWeekly(); // heal fully-measured accounts still missing their Fable window
      remeasureStale(); // re-measure idle accounts whose numbers are older than quotaMaxAgeMs
    }, warmupIntervalMs);
    warmupTimer.unref(); // never keep the process alive just for warm-up
  }
  // Subscription recovery has its OWN scheduler. It must not inherit
  // `warmupIntervalMs: 0` (quota startup-only mode), or a later organization
  // access 403 would be parked forever even though automatic rechecks remain
  // enabled. Tick at least once a minute; `_subscriptionRecheckAt` above keeps
  // the configured per-account interval authoritative and prevents early probes.
  let subscriptionRecheckTimer = null;
  if (activeWarmup && subscriptionRecheckIntervalMs > 0) {
    const tickMs = Math.min(subscriptionRecheckIntervalMs, 60_000);
    subscriptionRecheckTimer = setInterval(() => {
      recheckSubscriptionDisabled();
    }, tickMs);
    subscriptionRecheckTimer.unref();
  }
  let codexUsageTimer = null;
  if (codexUsageRefresh) {
    setImmediate(() => { refreshCodexQuotaAll(); });
    if (warmupIntervalMs > 0) {
      codexUsageTimer = setInterval(() => { refreshCodexQuotaAll(); }, warmupIntervalMs);
      codexUsageTimer.unref();
    }
  }
  let cursorUsageTimer = null;
  if (cursorUsageRefresh) {
    setImmediate(() => { refreshCursorUsageAll(); });
    if (warmupIntervalMs > 0) {
      cursorUsageTimer = setInterval(() => { refreshCursorUsageAll(); }, warmupIntervalMs);
      cursorUsageTimer.unref();
    }
  }
  let agyQuotaTimer = null;
  if (agyQuotaRefresh) {
    setImmediate(() => { refreshAgyQuotaAll(); });
    if (warmupIntervalMs > 0) {
      agyQuotaTimer = setInterval(() => { refreshAgyQuotaAll(); }, warmupIntervalMs);
      agyQuotaTimer.unref();
    }
  }

  function rejectEarlyRequest(req, res, statusCode, headers, payload) {
    req.pause();
    res.shouldKeepAlive = false;
    res.once('finish', () => req.destroy());
    res.writeHead(statusCode, { ...headers, connection: 'close' });
    res.end(JSON.stringify(payload));
  }

  // The handler's guarantee layer: after any failure the client gets an
  // answer (502 while headers are unsent) or a closed socket — never a
  // response left open. A response already ended (or gone) is left alone.
  function endFailedResponse(res) {
    if (res.writableEnded || res.destroyed) return;
    if (res.headersSent) {
      res.destroy();
      return;
    }
    try {
      res.writeHead(502, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        type: 'error',
        error: { type: 'proxy_error', message: 'Internal proxy error' },
      }));
    } catch {
      res.destroy();
    }
  }

  function startRequestBodyDeadline(req, res) {
    let timedOut = false;
    let timer = null;
    const cleanup = () => {
      if (timer) clearTimeout(timer);
      req.off('end', cleanup);
      req.off('aborted', cleanup);
      req.off('error', cleanup);
    };
    const onTimeout = () => {
      timedOut = true;
      cleanup();
      if (!res.headersSent && !res.destroyed) {
        rejectEarlyRequest(req, res, 408, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'invalid_request_error', message: 'Request body timed out' },
        });
      } else if (!req.destroyed) {
        req.destroy();
      }
    };
    req.once('end', cleanup);
    req.once('aborted', cleanup);
    req.once('error', cleanup);
    timer = setTimeout(onTimeout, requestBodyTimeoutMs);
    timer.unref();
    return { cleanup, didTimeout: () => timedOut };
  }

  const server = http.createServer(async (req, res) => {
    let bodyDeadline = null;
    try {
      // Before anything else may touch an account: only an origin-form target
      // can be forwarded (see isOriginFormTarget).
      if (!isOriginFormTarget(req.url)) {
        rejectEarlyRequest(req, res, 400, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'invalid_request_error', message: 'The request target must be a path starting with "/".' },
        });
        return;
      }
      // Auth check — skip for localhost connections
      const clientKey = req.headers['x-api-key'];
      const authorization = req.headers.authorization;
      const hasRecoveryMarker = provider === 'anthropic'
        && hasClaudeRecoveryMarker(authorization);
      const recoveryAccountUuid = provider === 'anthropic'
        ? parseClaudeRecoveryAccount(authorization)
        : null;
      const bearerKey = typeof authorization === 'string' && authorization.startsWith('Bearer ')
        ? authorization.slice('Bearer '.length)
        : null;
      const remoteAddr = req.socket.remoteAddress;
      const isLocal = remoteAddr === '127.0.0.1' || remoteAddr === '::1' || remoteAddr === '::ffff:127.0.0.1';
      const isRotateRequest = req.url === '/teamclaude/rotate';
      // Operator "re-measure usage now" (`teamcodex reload`, the CLI twin of TUI R).
      const isReloadRequest = req.url === '/teamclaude/reload';
      // Account-only live reload from disk (the SIGHUP twin; Windows has no SIGHUP).
      const isAccountsSyncRequest = req.url === '/teamclaude/accounts/sync';
      // A control path with a query string is not served and never proxied
      // (that would spend a pool credential upstream). Not served, because the
      // supervisor fences these paths by exact match: answering
      // `/teamclaude/rotate?x=1` here would let a remote caller past it.
      if (CONTROL_PATHS.has(req.url.split('?', 1)[0]) && req.url.includes('?')) {
        rejectEarlyRequest(req, res, 404, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'not_found_error', message: 'Control paths take no query string.' },
        });
        return;
      }

      // BYOK lane. Claude Code never carries this prefix, so no traffic on
      // /v1/... can reach the normalization below — the isolation is structural.
      // Resolved BEFORE the generic auth check because this surface carries its
      // own credential and deliberately does not honor the localhost bypass.
      const byokMatch = byokConfig.enabled
        ? matchByokSurface(req.url, byokConfig.prefix)
        : null;
      if (byokMatch) {
        // Local-only, like the other credentialed surfaces above. The public
        // port is owned by the supervisor, whose own proxy-key check (index.js)
        // rejects a remote request before it can reach this worker — so a
        // remote BYOK client could never authenticate anyway. Saying so here
        // keeps the two layers from disagreeing.
        if (!isLocal) {
          rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'permission_error', message: 'The BYOK surface is local-only.' },
          });
          return;
        }
        if (answerByokPreflight(req, res)) return;
        // An allow-list: only a plain API path under /v1/ that goes to the
        // upstream forward. So the control planes (/teamclaude/*, /teamproxy/*,
        // and any local surface added later outside /v1/), the OAuth relay and
        // the client-credential relays (handled before the header scrub, so
        // they would carry the BYOK key and Origin upstream), cursor's OpenAI
        // surface, and dot-segment paths all stay off this surface.
        const [byokPathname] = byokMatch.path.split('?');
        if (!byokPathname.startsWith('/v1/')
          || byokPathname === '/v1/oauth/token'
          || CLIENT_CREDENTIAL_PATHS.some(p => byokPathname.startsWith(p))
          || (cursorOpenAI && isCursorOpenAIPath(byokMatch.path))
          || hasUnsafeSegments(byokMatch.path)) {
          rejectEarlyRequest(req, res, 404, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'not_found_error', message: 'Not available on the BYOK surface.' },
          });
          return;
        }
        if (!keyMatches(clientKey, byokConfig.apiKey) && !keyMatches(bearerKey, byokConfig.apiKey)) {
          byokStats.rejected += 1;
          rejectEarlyRequest(req, res, 401, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'authentication_error', message: 'Invalid BYOK API key' },
          });
          return;
        }
        // BYOK shares the Claude Code account pool, which has no per-client
        // reservation, so it yields while the pool is thin and never occupies
        // more than its own concurrency slice.
        const verdict = admitByok({
          usableCount: accountManager.getStatus().usableCount,
          byokInflight: byokStats.inflight,
          config: byokConfig,
        });
        if (!verdict.ok) {
          byokStats.rejected += 1;
          rejectEarlyRequest(req, res, 429, {
            'Content-Type': 'application/json',
            'retry-after': String(verdict.retryAfter),
          }, {
            type: 'error',
            error: {
              type: 'rate_limit_error',
              message: verdict.reason === 'headroom'
                ? 'BYOK paused: the account pool is below its usable-account floor.'
                : 'BYOK concurrency limit reached.',
            },
          });
          return;
        }
        req.url = byokMatch.path;
      }
      // Operator trigger for a Codex reset credit. Same trust boundary as
      // rotation: loopback only, proxy API key when one is configured, body-free.
      const isResetCreditRequest = provider === 'codex'
        && req.url.split('?', 1)[0] === '/teamclaude/codex/reset-credit';
      if (hasRecoveryMarker && recoveryAccountUuid == null) {
        rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'permission_error', message: 'Invalid Claude recovery routing marker.' },
        });
        return;
      }
      if (hasRecoveryMarker && !isLocal) {
        rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'permission_error', message: 'Claude recovery routing is local-only.' },
        });
        return;
      }
      if (isRotateRequest && !isLocal) {
        rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'permission_error', message: 'Account rotation is local-only.' },
        });
        return;
      }
      if (isResetCreditRequest && !isLocal) {
        rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'permission_error', message: 'Reset credit redemption is local-only.' },
        });
        return;
      }
      if ((isReloadRequest || isAccountsSyncRequest) && !isLocal) {
        rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'permission_error', message: isReloadRequest ? 'Quota reload is local-only.' : 'Account sync is local-only.' },
        });
        return;
      }
      if ((isRotateRequest || isResetCreditRequest || isReloadRequest || isAccountsSyncRequest) && proxyApiKey
          && !keyMatches(clientKey, proxyApiKey) && !keyMatches(bearerKey, proxyApiKey)) {
        rejectEarlyRequest(req, res, 401, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'authentication_error', message: 'Invalid proxy API key' },
        });
        return;
      }
      if (proxyApiKey && !keyMatches(clientKey, proxyApiKey) && !keyMatches(bearerKey, proxyApiKey) && !isLocal) {
        rejectEarlyRequest(req, res, 401, { 'Content-Type': 'application/json' }, {
          type: 'error',
          error: { type: 'authentication_error', message: 'Invalid proxy API key' },
        });
        return;
      }

      // Phone status surface (src/remote.js). The supervisor already checked the
      // remote token / local action key; this worker only sees loopback.
      if (isTeamproxyPath(req.url)) {
        await handleTeamproxy(req, res);
        return;
      }

      if (cursorOpenAI) {
        const lane = stripCursorLane(req.url);
        if (lane.lane) {
          if (!isLocal) {
            rejectEarlyRequest(req, res, 403, { 'Content-Type': 'application/json' }, {
              type: 'error',
              error: { type: 'permission_error', message: 'The TeamBuild lane is local-only.' },
            });
            return;
          }
          req.url = lane.path;
          if (cursorOpenAI.answerLane(req, res)) return;
        } else if (isCursorOpenAIPath(req.url)) {
          await cursorOpenAI.handle(req, res);
          return;
        }
      }

      // A health check's bare `/` is no upstream API: answer it here instead of sending it out with a pool token.
      if (provider !== 'anthropic' && req.url === '/' && (req.method === 'GET' || req.method === 'HEAD')) {
        rejectEarlyRequest(req, res, 404, { 'Content-Type': 'application/json' }, {
          error: { message: 'Not an API path. Pool status: GET /teamclaude/status' },
        });
        return;
      }

      if (isRotateRequest) {
        if (req.method !== 'POST') {
          rejectEarlyRequest(
            req,
            res,
            405,
            { 'Content-Type': 'application/json', Allow: 'POST' },
            {
              type: 'error',
              error: { type: 'invalid_request_error', message: 'Account rotation requires POST.' },
            },
          );
          return;
        }
        const contentLength = req.headers['content-length'];
        const bodyFree = (contentLength == null || contentLength === '0')
          && req.headers['transfer-encoding'] == null;
        if (!bodyFree) {
          rejectEarlyRequest(req, res, 400, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'invalid_request_error', message: 'Account rotation does not accept a body.' },
          });
          return;
        }
        const result = accountManager.rotateActiveAccount(null, true, recoveryAccountUuid);
        if (!result.rotated) {
          res.writeHead(409, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: {
              type: 'no_alternative_account',
              message: 'No alternate account is available.',
            },
          }));
          return;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(result));
        return;
      }

      if (isResetCreditRequest) {
        if (req.method !== 'POST') {
          rejectEarlyRequest(
            req,
            res,
            405,
            { 'Content-Type': 'application/json', Allow: 'POST' },
            {
              type: 'error',
              error: { type: 'invalid_request_error', message: 'Reset credit redemption requires POST.' },
            },
          );
          return;
        }
        const contentLength = req.headers['content-length'];
        const bodyFree = (contentLength == null || contentLength === '0')
          && req.headers['transfer-encoding'] == null;
        if (!bodyFree) {
          rejectEarlyRequest(req, res, 400, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'invalid_request_error', message: 'Reset credit redemption does not accept a body; pass ?account=<name>.' },
          });
          return;
        }
        const requestedName = new URL(req.url, 'http://localhost').searchParams.get('account');
        const target = typeof requestedName === 'string' && requestedName.length > 0
          ? accountManager.accounts.find(candidate => candidate.provider === 'codex' && candidate.name === requestedName)
          : null;
        if (!target) {
          res.writeHead(404, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'not_found_error', message: 'Unknown Codex account; pass ?account=<name>.' },
          }));
          return;
        }
        // Explicit operator intent bypasses the automatic policy/eligibility
        // (cooldown, reserve, exhaustion) but keeps the single-flight guard.
        const { reset } = await redeemCodexResetCredit(target, 'operator', { enforceEligibility: false });
        const quota = target.quota || {};
        res.writeHead(reset ? 200 : 409, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          account: target.name,
          reset,
          outcome: quota.codexResetCreditLastOutcome ?? null,
          resetCredits: quota.codexResetCredits ?? null,
          unified5h: quota.unified5h ?? null,
          unified7d: quota.unified7d ?? null,
        }));
        return;
      }

      if (isReloadRequest) {
        if (req.method !== 'POST') {
          rejectEarlyRequest(
            req,
            res,
            405,
            { 'Content-Type': 'application/json', Allow: 'POST' },
            {
              type: 'error',
              error: { type: 'invalid_request_error', message: 'Quota reload requires POST.' },
            },
          );
          return;
        }
        const contentLength = req.headers['content-length'];
        const bodyFree = (contentLength == null || contentLength === '0')
          && req.headers['transfer-encoding'] == null;
        if (!bodyFree) {
          rejectEarlyRequest(req, res, 400, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'invalid_request_error', message: 'Quota reload does not accept a body.' },
          });
          return;
        }
        // Accounts with requests in flight are skipped unless a Fable-shaped
        // probe can run (see refreshQuotaAll); `total` lets the caller say so
        // instead of implying a full refresh.
        const result = await joinQuotaReload();
        if (result === -1 || result == null) {
          res.writeHead(409, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: {
              type: 'quota_reload_unavailable',
              message: 'No request has flowed through the proxy yet, so there is nothing to re-measure with.',
            },
          }));
          return;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ ...result, total: accountManager.accounts.length }));
        return;
      }

      if (isAccountsSyncRequest) {
        if (!hooks.onAccountsSync) {
          rejectEarlyRequest(req, res, 404, { 'Content-Type': 'application/json' }, {
            type: 'error',
            error: { type: 'not_found_error', message: 'Account sync is not available here.' },
          });
          return;
        }
        const bodyFree = (req.headers['content-length'] == null || req.headers['content-length'] === '0')
          && req.headers['transfer-encoding'] == null;
        if (req.method !== 'POST' || !bodyFree) {
          rejectEarlyRequest(req, res, req.method !== 'POST' ? 405 : 400, { 'Content-Type': 'application/json', Allow: 'POST' }, {
            type: 'error',
            error: { type: 'invalid_request_error', message: 'Account sync is a body-free POST.' },
          });
          return;
        }
        try {
          await hooks.onAccountsSync();
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ ok: true, total: accountManager.accounts.length }));
        } catch (err) {
          res.writeHead(500, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ type: 'error', error: { type: 'account_sync_failed', message: err.message } }));
        }
        return;
      }

      const isStatusRequest = req.method === 'GET' && req.url === '/teamclaude/status';
      const contentLength = req.headers['content-length'];
      const bodyFreeStatus = isStatusRequest
        && (contentLength == null || contentLength === '0')
        && req.headers['transfer-encoding'] == null;

      if (bodyFreeStatus) {
        // The body is built BEFORE writeHead: a snapshot that throws must reach
        // the handler's catch with headers unsent (a 502), not as a 200 left open.
        // `host` rides along so `teamcodex status` (a separate process) can show
        // the machine the PROXY runs on — CPU% is measured between status calls
        // by the tracker, RAM/loadavg are instantaneous.
        const includeIdentity = isLocal
          && Boolean(proxyApiKey)
          && keyMatches(clientKey, proxyApiKey)
          && req.headers['x-teamcodex-status-identity'] === '1';
        const statusBody = JSON.stringify({
          ...accountManager.getStatus({ includeIdentity }),
          host: hostTracker.sample(),
          // POST /teamclaude/accounts/sync is served (an older server would forward that path upstream)
          accountsSync: Boolean(hooks.onAccountsSync),
          ...(provider === 'codex'
            ? {
                resetCredits: {
                  enabled: resetCredits.enabled,
                  policy: resetCredits.policy,
                  cooldownMs: resetCredits.cooldownMs,
                  reserve: resetCredits.reserve,
                },
              }
            : {}),
          ...(includeIdentity ? { lifecycleId: config.lifecycleId || null } : {}),
          byok: byokConfig.enabled
            ? { prefix: byokConfig.prefix, ...byokStats }
            : null,
        }, null, 2);
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(statusBody);
        return;
      }

      // Everything below buffers a request body (the OAuth relay AND the proxied
      // path) → request count stays within fleet/queue capacity before buffering.
      // Each process reserves its local body copy; the supervisor separately
      // accounts for public-path copies before forwarding to a worker.
      const admissionCapacity = accountManager.totalCapacity();
      if (inFlightProxied >= admissionCapacity) {
        if (byokMatch) byokStats.rejected += 1;
        rejectEarlyRequest(
          req,
          res,
          429,
          { 'Content-Type': 'application/json', 'retry-after': '5' },
          {
            type: 'error',
            error: { type: 'rate_limit_error', message: 'Proxy at capacity; retry shortly.' },
          },
        );
        return;
      }
      inFlightProxied++;
      if (byokMatch) {
        byokStats.inflight += 1;
        byokStats.admitted += 1;
      }
      let requestBufferedBytes = 0;
      let responseBufferedBytes = 0;
      let auxiliaryResponseBytes = 0;
      let logResponseBytes = 0;
      let responseReleased = false;
      let releaseIdleLogReservation = null;
      const reserveRequestBytes = bytes => {
        if (bytes <= 0) return true;
        if (bytes > maxBufferedRequestBytes - bufferedRequestBytes) return false;
        bufferedRequestBytes += bytes;
        requestBufferedBytes += bytes;
        return true;
      };
      const releaseRequestBytes = bytes => {
        if (bytes <= 0) return;
        if (bytes > requestBufferedBytes || bytes > bufferedRequestBytes) {
          throw new Error('Request buffer reservation underflow');
        }
        bufferedRequestBytes -= bytes;
        requestBufferedBytes -= bytes;
      };
      const reserveResponseBytes = bytes => {
        if (bytes <= 0) return true;
        if (responseReleased) return false;
        if (bytes > maxBufferedResponseBytes - bufferedResponseBytes) {
          releaseIdleLogReservation?.();
        }
        if (bytes > maxBufferedResponseBytes - bufferedResponseBytes) return false;
        bufferedResponseBytes += bytes;
        responseBufferedBytes += bytes;
        return true;
      };
      const releaseResponseBytes = () => {
        if (responseReleased) return;
        releaseReservedResponseBytes(responseBufferedBytes);
        responseReleased = true;
      };
      const releaseReservedResponseBytes = bytes => {
        if (bytes <= 0) return;
        if (responseReleased) return;
        if (bytes > responseBufferedBytes || bytes > bufferedResponseBytes) {
          throw new Error('Response buffer reservation underflow');
        }
        bufferedResponseBytes -= bytes;
        responseBufferedBytes -= bytes;
      };
      const reserveAuxiliaryResponseBytes = bytes => {
        if (bytes <= 0) return true;
        if (bytes > maxBufferedResponseBytes - bufferedResponseBytes) return false;
        bufferedResponseBytes += bytes;
        auxiliaryResponseBytes += bytes;
        return true;
      };
      const releaseAuxiliaryResponseBytes = (bytes = auxiliaryResponseBytes) => {
        if (bytes <= 0) return;
        if (bytes > auxiliaryResponseBytes || bytes > bufferedResponseBytes) {
          throw new Error('Auxiliary response buffer reservation underflow');
        }
        bufferedResponseBytes -= bytes;
        auxiliaryResponseBytes -= bytes;
      };
      const reserveLogResponseBytes = bytes => {
        if (bytes <= 0) return true;
        if (bytes > maxBufferedResponseBytes - bufferedResponseBytes) return false;
        bufferedResponseBytes += bytes;
        logResponseBytes += bytes;
        return true;
      };
      const releaseLogResponseBytes = bytes => {
        if (bytes <= 0) return;
        if (bytes > logResponseBytes || bytes > bufferedResponseBytes) {
          throw new Error('Request log buffer reservation underflow');
        }
        bufferedResponseBytes -= bytes;
        logResponseBytes -= bytes;
      };
      const registerIdleLogReservation = release => {
        releaseIdleLogReservation = release;
        return () => {
          if (releaseIdleLogReservation === release) releaseIdleLogReservation = null;
        };
      };
      res.once('finish', releaseResponseBytes);
      res.once('close', releaseResponseBytes);
      bodyDeadline = startRequestBodyDeadline(req, res);
      try {
        const bodyRead = await readRequestBody(req, {
          maxBodyBytes,
          supervisedWorker,
          reserveRequestBytes,
          releaseRequestBytes,
        });
        if (bodyRead.error) {
          const headers = { 'Content-Type': 'application/json' };
          if (bodyRead.error.status === 429) headers['retry-after'] = '5';
          rejectEarlyRequest(req, res, bodyRead.error.status, headers, {
            type: 'error',
            error: {
              type: bodyRead.error.status === 429 ? 'rate_limit_error' : 'invalid_request_error',
              message: bodyRead.error.message,
            },
          });
          return;
        }
        let body = bodyRead.body;

        // Let client token refresh requests pass through to upstream untouched.
        // The proxy manages its own tokens via ensureTokenFresh(); intercepting
        // or rewriting client refreshes would cause token rotation conflicts.
        if (provider === 'anthropic'
            && req.method === 'POST' && req.url.split('?', 1)[0] === '/v1/oauth/token') {
          await relayRaw(
            req,
            res,
            upstream,
            body,
            maxResponseBytes,
            upstreamResponseTimeoutMs,
            reserveResponseBytes,
            releaseReservedResponseBytes,
          );
          return; // outer finally decrements inFlightProxied
        }

        // [local patch: client-credential paths] Requests bound to the client's
        // OWN claude.ai identity must not be rewritten to a rotated account token:
        // /api/oauth/validate (Claude Code >=2.1.259 compares the token's
        // account_uuid with ~/.claude.json before the Chrome extension connects —
        // a rotated token yields "OAuth token belongs to a different claude.ai
        // account"), Remote Control (/v1/code/*) and attachment transfers
        // (/api/oauth/files/*, /api/oauth/file_upload). Relayed raw so a 401 here
        // never triggers the account-level refresh/error path either.
        if (provider === 'anthropic'
            && CLIENT_CREDENTIAL_PATHS.some(p => (req.url || '').startsWith(p))) {
          await relayRaw(
            req,
            res,
            upstream,
            body,
            maxResponseBytes,
            upstreamResponseTimeoutMs,
            reserveResponseBytes,
            releaseReservedResponseBytes,
          );
          return; // outer finally decrements inFlightProxied
        }

        if (provider === 'codex') {
          body = normalizeCodexRequestBody(req, body);
        }

        // Normalize the BYOK request exactly once, here — not inside
        // forwardRequest, which recurses once per account and would stack the
        // injection. Every retry and model fallback reuses this buffer.
        if (byokMatch) {
          const normalized = applyByokRequest(req, body);
          body = normalized.body;
          if (normalized.injected) byokStats.injected += 1;
        }

        let agySessionKey = null;
        if (provider === 'agy') {
          // Upstream answers 403 SUBSCRIPTION_REQUIRED to a non-agy user-agent,
          // so another client (curl, the Selvi app) borrows the latest agy one.
          const userAgent = req.headers['user-agent'];
          if (/^antigravity\//.test(userAgent)) agyUserAgent = userAgent;
          else req.headers['user-agent'] = agyUserAgent || AGY_DEFAULT_USER_AGENT;
          if (sessionAffinity) agySessionKey = agyAffinityKey(req.url, body);
        }
        if (provider === 'grok') {
          // Once on the incoming request, so every failover attempt carries it.
          const version = req.headers['x-grok-client-version'];
          if (typeof version === 'string' && version) {
            if (/^grok-shell\//.test(req.headers['user-agent'] || '')) grokClientVersion = version;
          } else {
            req.headers['x-grok-client-version'] = grokClientVersion || grokFallbackVersion;
          }
          if (sessionAffinity) agySessionKey = grokAffinityKey(req.url, req.headers);
        }

        // Track request
        const reqId = ++requestCounter;
        hooks.onRequestStart?.(reqId, { method: req.method, path: req.url });

        // tried429/tried5xx/authRetried/auth401 hold account OBJECTS (not indexes),
        // and `held` is the acquired account OBJECT — both stable across a concurrent
        // removeAccount() re-index, so a release/exclude can't target the wrong account.
        // auth401 = account → dispatch time of each attempt that answered 401 after
        // its refresh chance (per-request exclusion + the 401 evidence rule's input).
        // authRetried = account → the token its forced refresh produced (null when
        // the refresh changed nothing).
        const ctx = { account: null, status: null, model: null, provider, authRetried: new Map(), auth401: new Map(), tried429: new Set(), tried5xx: new Set(), triedCapacity: new Set(), overloadRetries: 0, capacityWaits: 0, held: null, queueTimeoutMs, abortSignal: null, affinityKey: sessionAffinity ? (agySessionKey ? agyAffinityObject(agySessionKey) : req.socket) : null, preferredAccountUuid: recoveryAccountUuid, sawModelWeekly: false, byok: byokMatch != null, continuity, continuityDeadlineAt: null, failedFast: false, last429: null, modelFallbacks: config.modelFallbacks || null, fallbackQueue: undefined, streamRecovery, maxResponseBytes, reserveResponseBytes, releaseReservedResponseBytes, reserveAuxiliaryResponseBytes, releaseAuxiliaryResponseBytes, reserveLogResponseBytes, releaseLogResponseBytes, registerIdleLogReservation, upstreamResponseTimeoutMs, streamIdleTimeoutMs, streamTotalTimeoutMs, subscriptionRecheckIntervalMs, resetCredits: resetCreditController, resetCreditAttempts: 0, resetCreditRetried: new Set(), resetCreditBackstopYielded: false, agyExhausted, allowNoAccounts: config.proxy?.allowNoAccounts === true };
        if (provider === 'cursor') ctx.cursorAgentUpstream = cursorAgentUpstream;
        try {
          if (isStatusRequest) {
            res.writeHead(400, { 'Content-Type': 'application/json' });
            res.end(JSON.stringify({
              type: 'error',
              error: { type: 'invalid_request_error', message: 'Status requests must not include a body.' },
            }));
            return;
          }
          const requestModel = extractRequestModel(body);
          ctx.model = requestModel.model;
          ctx.advisorToolIndex = requestModel.advisorToolIndex;

          // Tie an abort signal to client disconnect so a request that's only
          // WAITING in the overflow queue is cancelled if the client goes away —
          // otherwise it would acquire a slot later and be dispatched upstream,
          // burning quota for a response nobody is listening for.
          const ac = new AbortController();
          const onClose = () => ac.abort();
          res.on('close', onClose);
          ctx.abortSignal = ac.signal;
          try {
            await forwardRequest(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
            // Stage + commit the warm-up template AFTER the response: only an
            // upstream-accepted shape (2xx via ctx.status) is trusted, and the
            // response also tells us whether this request's model tier reports
            // the model-scoped weekly windows (ctx.sawModelWeekly → the Fable
            // limit) — the one property worth a one-way template upgrade.
            // A BYOK request carries a synthesized shape, so it must never be
            // promoted to the fleet warm-up template — that would replay a
            // third-party client's prompt across every account's probe.
            if (ctx.advisorToolIndex == null && ctx.byok !== true
                && probeTemplateWanted(ctx.sawModelWeekly === true)) {
              const candidate = stageProbeTemplate(req, body);
              if (candidate) commitProbeTemplate(candidate, ctx.status, ctx.sawModelWeekly === true);
            }
          } finally {
            res.removeListener('close', onClose);
          }
        } catch (err) {
          if (bodyDeadline.didTimeout()) {
            ctx.status = 408;
          } else {
            ctx.status = ctx.status || 502;
            console.error('[TeamClaude] Unhandled error:', err);
          }
          endFailedResponse(res);
        } finally {
          // Release the concurrency slot held by this request (if any). A failover
          // releases the previous account before re-acquiring, so at this point only
          // the last-held slot remains. Clearing ctx.held is what prevents a double
          // release — releaseAccount only floors inflight at 0, so a second call
          // would take another request's slot.
          const servedAccount = ctx.held;
          if (ctx.held != null) {
            accountManager.releaseAccount(ctx.held);
            ctx.held = null;
          }
          // Codex fast-lane usage refresh for the account that just finished
          // serving — AFTER the slot release so it can never hold capacity,
          // and fire-and-forget so it can never delay this response.
          if (servedAccount != null) maybeRefreshCodexUsage(servedAccount);
          if (servedAccount != null && provider === 'agy' && isAgyInferencePath(req.url)
              && ctx.status >= 200 && ctx.status < 300) maybeRefreshAgyQuota(servedAccount);
          hooks.onRequestEnd?.(reqId, {
            method: req.method, path: req.url,
            account: ctx.account, status: ctx.status,
          });
        }
      } finally {
        bodyDeadline.cleanup();
        try {
          if (res.writableFinished || res.destroyed) releaseResponseBytes();
        } finally {
          try {
            releaseAuxiliaryResponseBytes();
          } finally {
            try {
              releaseRequestBytes(requestBufferedBytes);
            } finally {
              inFlightProxied--;
              if (byokMatch) byokStats.inflight -= 1;
              // Outermost layer of the proxied path: no return, swallowed error
              // or throwing cleanup above may leave the client waiting.
              if (!res.writableEnded && !res.destroyed) {
                console.error(`[TeamClaude] ${req.method} ${String(req.url).split('?', 1)[0]} finished with its response still open — closing it`);
                endFailedResponse(res);
              }
            }
          }
        }
      }
    } catch (err) {
      // A client that hangs up mid-body (Node's `Error: aborted`, ECONNRESET)
      // is routine, not a proxy fault — no error line for it.
      const clientAborted = req.aborted || err?.code === 'ECONNRESET';
      if (!bodyDeadline?.didTimeout() && !clientAborted) {
        console.error('[TeamClaude] Unhandled error:', err);
      }
      endFailedResponse(res);
    }
  });

  // Shut warm-up down the instant a close is REQUESTED, not when the `'close'`
  // event finally fires — that waits for open keep-alive connections to drain,
  // and during that window the interval could still dispatch a credentialed
  // probe. Wrap server.close() to run the (idempotent) shutdown synchronously;
  // keep the `'close'` handler as a fallback for closes that bypass the method.
  // It stops scheduling new fan-outs (warmupClosed), aborts any in-flight /
  // scheduled probe (warmupAbort), and clears the periodic timer.
  const shutdownWarmup = () => {
    if (warmupClosed) return;
    warmupClosed = true;
    warmupAbort.abort();
    if (warmupTimer) clearInterval(warmupTimer);
    if (subscriptionRecheckTimer) clearInterval(subscriptionRecheckTimer);
    if (codexUsageTimer) clearInterval(codexUsageTimer);
    if (agyQuotaTimer) clearInterval(agyQuotaTimer);
    if (cursorUsageTimer) clearInterval(cursorUsageTimer);
  };
  const closeServer = server.close.bind(server);
  server.close = (cb) => {
    shutdownWarmup();
    if (server.cursorH2) closeCursorH2();
    return closeServer(cb);
  };
  server.on('close', shutdownWarmup);
  if (anthropicUsageUrl) server.once('listening', () => { refreshAnthropicQuotaAll(); });

  // TUI R, `<pool> reload` and the phone's reload may overlap. A later call
  // joins the running pass (like warmupInFlight) instead of finding every
  // account `_warming` and reporting "0 measured".
  let quotaReloadInFlight = null;
  function joinQuotaReload() {
    quotaReloadInFlight ??= refreshQuotaAll().finally(() => { quotaReloadInFlight = null; });
    return quotaReloadInFlight;
  }

  // Exposed for the TUI Reload path (and tests): forced fleet-wide quota
  // re-measure. Kept off the HTTP surface — it spends real upstream requests,
  // so only a deliberate local action should trigger it.
  server.refreshQuotaAll = joinQuotaReload;
  // The TUI's `s` takes the same path as POST /teamproxy/accounts/<n>/use.
  server.useAccount = useAccountNow;
  server.refreshAnthropicQuotaAll = refreshAnthropicQuotaAll;
  server.remeasureStale = remeasureStale;
  // cursor: the worker's h2c listener (index.js listens on it and hands its
  // port to the supervisor, which tunnels cursor-agent's h2 connections here).
  if (provider === 'cursor') {
    server.setDraining = draining => { cursorDraining = draining === true; };
    server.cursorStreamCount = () => cursorStreams.size;
    server.cursorH2 = http2.createServer();
    server.cursorH2.on('stream', handleCursorStream);
    server.cursorH2.on('sessionError', () => { /* a broken client session only ends its own streams */ });
  }

  // Probe-template persistence (wired into the quota snapshot by index.js).
  // The template is the only known-accepted request shape — without persisting
  // it, a freshly restarted idle proxy can't probe at all: quota restores from
  // the snapshot (accounts read "measured"), no traffic flows, so forced
  // re-measure (TUI R) returns -1 until the first genuine request. Restoring
  // the last run's template closes that gap; it is marked `_restored` so the
  // first freshly accepted shape of its kind replaces it (see
  // commitProbeTemplate). One object: the window template (else the other)
  // at the top level — what a snapshot held before the second slot, and what
  // an older reader still uses — with the other one under `other`.
  server.exportProbeTemplate = () => {
    const [top, other] = windowTemplate ? [windowTemplate, plainTemplate] : [plainTemplate, null];
    if (!top) return null;
    return other ? { ...top, other: { ...other } } : { ...top };
  };
  const restoredTemplate = t => (t && typeof t === 'object' && typeof t.model === 'string' && t.model ? {
    model: t.model,
    version: typeof t.version === 'string' && t.version ? t.version : '2023-06-01',
    beta: typeof t.beta === 'string' && t.beta ? t.beta : null,
    system: t.system ?? null,
    _elicitsModelWeekly: t._elicitsModelWeekly === true,
    _restored: true,
  } : null);
  server.importProbeTemplate = (t) => {
    // Never clobber live evidence: a committed-in-this-process template wins.
    if (!activeWarmup || warmupClosed || hasProbeTemplate()) return false;
    const top = restoredTemplate(t);
    if (!top) return false;
    for (const slot of [top, restoredTemplate(t.other)]) {
      if (slot?._elicitsModelWeekly && !windowTemplate) windowTemplate = slot;
      else if (slot && !slot._elicitsModelWeekly && !plainTemplate) plainTemplate = slot;
    }
    setImmediate(() => { recheckSubscriptionDisabled(); });
    return true;
  };

  return server;
}

async function readRequestBody(
  req,
  { maxBodyBytes, supervisedWorker, reserveRequestBytes, releaseRequestBytes },
) {
  const rawLength = req.headers['content-length'];
  if (rawLength !== undefined) {
    if (Array.isArray(rawLength) || !/^\d+$/.test(rawLength)) {
      return {
        error: { status: 400, message: 'Request Content-Length must be a non-negative integer.' },
      };
    }
    const expectedLength = Number(rawLength);
    if (!Number.isSafeInteger(expectedLength)) {
      return {
        error: { status: 400, message: 'Request Content-Length is outside the supported range.' },
      };
    }
    if (expectedLength > maxBodyBytes) {
      return {
        error: { status: 413, message: `Request body exceeds ${maxBodyBytes} bytes.` },
      };
    }
    if (!reserveRequestBytes(expectedLength)) {
      return {
        error: { status: 429, message: 'Proxy request buffer budget exhausted; retry shortly.' },
      };
    }

    const body = Buffer.allocUnsafe(expectedLength);
    let offset = 0;
    for await (const chunk of req) {
      if (chunk.length > expectedLength - offset) {
        return {
          error: { status: 400, message: 'Request body does not match Content-Length.' },
        };
      }
      chunk.copy(body, offset);
      offset += chunk.length;
    }
    if (offset !== expectedLength) {
      return {
        error: { status: 400, message: 'Request body does not match Content-Length.' },
      };
    }
    return { body };
  }

  if (supervisedWorker) {
    return {
      error: { status: 400, message: 'Supervised requests require an exact Content-Length.' },
    };
  }

  const bodyChunks = [];
  let bodyLen = 0;
  for await (const chunk of req) {
    bodyLen += chunk.length;
    if (bodyLen > maxBodyBytes) {
      return {
        error: { status: 413, message: `Request body exceeds ${maxBodyBytes} bytes.` },
      };
    }
    if (!reserveRequestBytes(chunk.length * 2)) {
      return {
        error: { status: 429, message: 'Proxy request buffer budget exhausted; retry shortly.' },
      };
    }
    bodyChunks.push(chunk);
  }
  const body = Buffer.concat(bodyChunks, bodyLen);
  bodyChunks.length = 0;
  releaseRequestBytes(bodyLen);
  return { body };
}

/**
 * Relay a request to upstream with no header rewriting — pure passthrough.
 */
async function relayRaw(
  req,
  res,
  upstream,
  body,
  maxResponseBytes = DEFAULT_MAX_RESPONSE_BYTES,
  upstreamResponseTimeoutMs = DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS,
  reserveResponseBytes = () => true,
  releaseResponseBytes = () => {},
) {
  // Abort the relay if the client disconnects, so a hung upstream OAuth endpoint
  // can't pin this connection (and its admission-control inFlightProxied slot)
  // forever. Tied to res 'close'; the listener is removed once we're done.
  const ac = new AbortController();
  const onClose = () => ac.abort();
  res.on('close', onClose);
  const deadline = createUpstreamDeadline(ac.signal, upstreamResponseTimeoutMs);
  try {
    const requestHeaders = {};
    const connectionHeaders = connectionHeaderNames(req.headers.connection);
    for (const [key, value] of Object.entries(req.headers)) {
      const lowerKey = key.toLowerCase();
      if (HOP_BY_HOP_HEADERS.has(lowerKey) || connectionHeaders.has(lowerKey)) continue;
      if (lowerKey === 'x-api-key' || lowerKey === 'accept-encoding') continue;
      requestHeaders[key] = value;
    }
    if (!requestHeaders['content-type']) requestHeaders['content-type'] = 'application/json';
    if (!requestHeaders.accept) requestHeaders.accept = 'application/json';
    if (!requestHeaders['user-agent']) requestHeaders['user-agent'] = 'node';

    const upstreamRes = await fetch(`${upstream}${req.url}`, {
      method: req.method,
      headers: requestHeaders,
      body: body.length > 0 ? body : undefined,
      redirect: 'manual',
      signal: deadline.signal,
    });

    const responseBody = await readBodyBounded(
      upstreamRes.body,
      maxResponseBytes,
      reserveResponseBytes,
      releaseResponseBytes,
    );
    if (responseBody === null) {
      res.writeHead(502, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        type: 'error',
        error: { type: 'proxy_error', message: 'Upstream response exceeded the proxy limit.' },
      }));
      return;
    }
    const responseHeaders = {};
    const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
    for (const [key, value] of upstreamRes.headers.entries()) {
      if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
      if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
      if (key === 'content-encoding' || key === 'content-length') continue;
      responseHeaders[key] = value;
    }
    res.writeHead(upstreamRes.status, responseHeaders);
    res.end(responseBody);
  } catch (err) {
    if (deadline.timedOut && !res.destroyed) {
      console.error('[TeamClaude] Raw relay timed out while waiting for upstream response');
      if (!res.headersSent) {
        res.writeHead(502, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'proxy_error', message: 'Upstream response timed out.' },
        }));
      }
      return;
    }
    // Client disconnected → we aborted the relay; nothing to respond to.
    if (ac.signal.aborted || res.destroyed) {
      if (!res.writableEnded) res.destroy();
      return;
    }
    console.error('[TeamClaude] Raw relay error:', err.message);
    if (!res.headersSent) {
      res.writeHead(502, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ type: 'error', error: { type: 'proxy_error', message: 'Upstream unreachable' } }));
    }
  } finally {
    deadline.dispose();
    res.removeListener('close', onClose);
  }
}

function createUpstreamDeadline(parentSignal, timeoutMs) {
  const controller = new AbortController();
  let timedOut = false;
  let timer = null;
  const abortFromParent = () => controller.abort();

  if (parentSignal?.aborted) {
    abortFromParent();
  } else {
    parentSignal?.addEventListener('abort', abortFromParent, { once: true });
    timer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, timeoutMs);
    timer.unref?.();
  }

  const stopTimeout = () => {
    if (timer === null) return;
    clearTimeout(timer);
    timer = null;
  };

  return {
    signal: controller.signal,
    get timedOut() { return timedOut; },
    stopTimeout,
    dispose() {
      stopTimeout();
      parentSignal?.removeEventListener('abort', abortFromParent);
    },
  };
}

async function raceTimeout(promise, timeoutMs, message) {
  let timer = null;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => {
          const err = new Error(message);
          err.code = 'ETIMEDOUT';
          reject(err);
        }, timeoutMs);
        timer.unref?.();
      }),
    ]);
  } finally {
    if (timer !== null) clearTimeout(timer);
  }
}

async function readBodyBounded(webStream, maxBytes, reserveBytes = () => true, releaseBytes = () => {}) {
  if (!webStream) return Buffer.alloc(0);
  const reader = webStream.getReader();
  const chunks = [];
  let totalBytes = 0;
  let reservedChunkBytes = 0;
  let finalReservedBytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) {
        if (!reserveBytes(totalBytes)) {
          releaseBytes(reservedChunkBytes);
          reservedChunkBytes = 0;
          return null;
        }
        finalReservedBytes = totalBytes;
        let result;
        try {
          result = Buffer.concat(chunks, totalBytes);
        } catch (error) {
          releaseBytes(finalReservedBytes + reservedChunkBytes);
          finalReservedBytes = 0;
          reservedChunkBytes = 0;
          throw error;
        }
        releaseBytes(reservedChunkBytes);
        reservedChunkBytes = 0;
        finalReservedBytes = 0;
        return result;
      }
      const chunk = Buffer.from(value);
      totalBytes += chunk.length;
      if (totalBytes > maxBytes || !reserveBytes(chunk.length)) {
        await reader.cancel().catch(() => {});
        return null;
      }
      reservedChunkBytes += chunk.length;
      chunks.push(chunk);
    }
  } finally {
    if (reservedChunkBytes > 0) releaseBytes(reservedChunkBytes);
    reader.releaseLock();
  }
}

function isClaudeSubscriptionAccessDisabled(body) {
  try {
    const payload = JSON.parse(body.toString());
    return payload?.error?.type === 'permission_error'
      && payload?.error?.details?.error_code === 'oauth_not_allowed_for_organization';
  } catch {
    return false;
  }
}

// An account not entitled to a model answers exactly this (measured
// 2026-11-21: claude-mythos-5-2 on five of six accounts). The upstream never
// knows a bracket suffix ("[1m]"), so compare against the stripped model.
function isAnthropicModelNotFound(body, model) {
  if (typeof model !== 'string' || !model) return false;
  try {
    const payload = JSON.parse(body.toString());
    return payload?.error?.type === 'not_found_error'
      && payload.error.message === `model: ${model.replace(/\[[^\]]*\]$/, '')}`;
  } catch {
    return false;
  }
}

// The Fable/Mythos allowance used up with usage credits off (2026-11-23, Claude
// Code 2.1.330's own test): 429 + error.details.error_code "credits_required",
// representative claim absent or "overage". Only for a model on that window;
// the long-context variant (same code) is about the request size, not the account.
function isAnthropicCreditsRequired(body, headers, model) {
  if (modelQuotaLabel(model) == null) return false;
  const claim = headers.get('anthropic-ratelimit-unified-representative-claim');
  if (claim != null && claim !== 'overage') return false;
  try {
    const error = JSON.parse(body.toString())?.error;
    return error?.details?.error_code === 'credits_required'
      && !/long context/i.test(String(error.message ?? ''));
  } catch {
    return false;
  }
}

// Until the model window's reset when the 429 names one (at most a week), else 6 h.
function creditsMarkTtlMs(headers, model) {
  const resetMs = Number(headers.get(`anthropic-ratelimit-unified-${modelQuotaLabel(model)}-reset`)) * 1000;
  const ttl = resetMs - Date.now();
  return ttl > 0 && ttl <= 7 * 24 * 60 * 60 * 1000 ? ttl : ANTHROPIC_MODEL_NOT_FOUND_TTL_MS;
}

function logTimestamp() {
  const d = new Date();
  const pad = (n, w = 2) => String(n).padStart(w, '0');
  return `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}_${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}.${pad(d.getMilliseconds(), 3)}`;
}

async function writeRequestLog(logDir, reqId, sections) {
  if (!logDir) return;
  const ts = logTimestamp();
  const filename = `${ts}_${String(reqId).padStart(5, '0')}.log`;
  let file = null;
  try {
    file = await open(join(logDir, filename), 'wx', 0o600);
    for (let index = 0; index < sections.length; index++) {
      if (index > 0) await file.write('\n\n');
      await file.write(sections[index]);
    }
  } catch (err) {
    console.error(`[TeamClaude] Failed to write log: ${err.message}`);
  } finally {
    await file?.close().catch(() => {});
  }
}

function flushRequestLog(logDir, reqId, sections, hooks) {
  if (!logDir || sections.flushing || sections.released || sections.length === 0) return;
  sections.flushing = true;
  void (async () => {
    try {
      await hooks.beforeRequestLogFlush?.();
      await writeRequestLog(logDir, reqId, sections);
    } finally {
      sections.release?.();
    }
  })().catch(err => {
    console.error(`[TeamClaude] Failed to flush log: ${err.message}`);
  });
}

function formatLogBody(heading, body) {
  if (body.length === 0) return `${heading}\n(empty)`;
  const logged = body.subarray(0, REQUEST_LOG_BODY_BYTES).toString('utf8');
  const truncation = body.length > REQUEST_LOG_BODY_BYTES
    ? `\n[log body truncated after ${REQUEST_LOG_BODY_BYTES} of ${body.length} bytes]`
    : '';
  return `${heading} (${body.length} bytes) ===\n${logged}${truncation}`;
}

async function writeStreamRequestLog(logDir, reqId, sections, heading, streamLog, truncation, hooks) {
  if (!logDir || sections.flushing) return;
  sections.flushing = true;
  const ts = logTimestamp();
  const filename = `${ts}_${String(reqId).padStart(5, '0')}.log`;
  let file = null;
  try {
    await hooks.beforeRequestLogFlush?.();
    file = await open(join(logDir, filename), 'wx', 0o600);
    for (let index = 0; index < sections.length; index++) {
      if (index > 0) await file.write('\n\n');
      await file.write(sections[index]);
    }
    if (sections.length > 0) await file.write('\n\n');
    await file.write(`${heading}\n`);
    for (const chunk of streamLog.chunks) await file.write(chunk);
    if (truncation) await file.write(truncation);
  } catch (err) {
    console.error(`[TeamClaude] Failed to write log: ${err.message}`);
  } finally {
    await file?.close().catch(() => {});
    sections.release?.();
  }
}

const CODEX_LOG_HEADER_ALLOWLIST = new Set([
  'accept',
  'content-length',
  'content-type',
  'retry-after',
  'user-agent',
]);

function formatHeaders(headers, metadataOnly = false) {
  const entries = headers.entries ? [...headers.entries()] : Object.entries(headers);
  const sensitive = /^(?:authorization|proxy-authorization|x-api-key|x-goog-api-key|chatgpt-account-id|cookie|set-cookie|x-blob-encryption-key|(?:x-|openai-)?request-id)$/i;
  return entries
    .filter(([key]) => !sensitive.test(key)
      && (!metadataOnly || CODEX_LOG_HEADER_ALLOWLIST.has(key.toLowerCase())))
    .map(([key, value]) => `  ${key}: ${value}`)
    .join('\n');
}

function formatRequestUrlForLog(url, metadataOnly = false) {
  if (!metadataOnly) return url;
  try {
    const parsed = new URL(url);
    parsed.search = '';
    parsed.hash = '';
    return parsed.toString();
  } catch {
    return '[invalid-url]';
  }
}

// Candidate transient statuses. A separate method gate permits internal
// failover/backoff only for replay-safe requests; an ambiguous POST passes
// through because a 5xx does not prove the upstream skipped its execution.
const RETRYABLE_STATUS = new Set([500, 502, 503, 504, 507, 529]);
// Sleep that also resolves immediately if `signal` aborts — so a client that
// disconnects during an overload backoff doesn't keep its account slot reserved
// for the whole (up to multi-second) wait. Cleans up its timer/listener either way.
function sleepOrAbort(ms, signal) {
  return new Promise((resolve) => {
    if (signal?.aborted) return resolve();
    const cleanup = () => { clearTimeout(t); signal?.removeEventListener('abort', onAbort); };
    const onAbort = () => { cleanup(); resolve(); };
    const t = setTimeout(() => { cleanup(); resolve(); }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

// Await `promise`, but stop waiting the instant `signal` aborts (client gone).
// The underlying op (e.g. a coalesced token refresh shared by other requests)
// is NOT cancelled — we only stop *this* request from blocking on it, so its
// account slot can be released promptly. Rejections still propagate.
function raceAbort(promise, signal) {
  if (!signal) return promise;
  if (signal.aborted) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const cleanup = () => signal.removeEventListener('abort', onAbort);
    const onAbort = () => { cleanup(); resolve(); };
    signal.addEventListener('abort', onAbort, { once: true });
    promise.then(
      (v) => { cleanup(); resolve(v); },
      (e) => { cleanup(); reject(e); },
    );
  });
}

// parseInt with a default that HONORS an explicit 0 — unlike `parseInt(...) || def`,
// which discards a valid 0 (0 is falsy). e.g. TEAMCLAUDE_OVERLOAD_RETRIES=0 must
// actually disable proxy-held backoff retries during an incident, not fall back to
// the default. Mirrors the Number.isFinite guard used for reevalIntervalMs in index.js.
const envInt = (name, def) => {
  const v = parseInt(process.env[name], 10);
  return Number.isFinite(v) ? v : def;
};

function parseRetryAfterMs(value, nowMs = Date.now()) {
  if (value == null || value === '') return 0;
  const seconds = Number(value);
  const dateMs = Date.parse(value);
  const ms = Number.isFinite(seconds) ? seconds * 1000 : Number.isFinite(dateMs) ? dateMs - nowMs : 0;
  return Math.min(UPSTREAM_WAIT_CAP_MS, Math.max(0, ms));
}

function extractRequestModel(body) {
  try {
    const json = JSON.parse(body.toString());
    const advisorToolIndex = Array.isArray(json?.tools)
      ? json.tools.findIndex(tool =>
        tool && typeof tool === 'object'
        && typeof tool.type === 'string' && tool.type.startsWith('advisor_')
        && typeof tool.model === 'string' && tool.model.length > 0)
      : -1;
    if (advisorToolIndex >= 0) {
      return { model: json.tools[advisorToolIndex].model, advisorToolIndex };
    }
    return {
      model: typeof json?.model === 'string' ? json.model : null,
      advisorToolIndex: null,
    };
  } catch {
    return { model: null, advisorToolIndex: null };
  }
}

// Codex runtimes can retain deprecated request fields after a model upgrade.
// Remove only the known-incompatible field; implicit prompt caching remains
// available and no unsupported TTL is guessed on the client's behalf.
function normalizeCodexRequestBody(req, body) {
  let json;
  try {
    json = JSON.parse(body.toString());
  } catch {
    return body;
  }
  if (!json || typeof json !== 'object' || Array.isArray(json)
      || !Object.hasOwn(json, 'prompt_cache_retention')) return body;
  delete json.prompt_cache_retention;
  const normalizedBody = Buffer.from(JSON.stringify(json));
  req.headers['content-length'] = String(normalizedBody.length);
  return normalizedBody;
}

function isCodexChatGptModelUnsupported(body, model) {
  if (typeof model !== 'string' || !/^[A-Za-z0-9._:-]{1,128}$/.test(model)) return false;
  let payload;
  try {
    payload = JSON.parse(body.toString());
  } catch {
    return false;
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)
      || Object.keys(payload).length !== 1) return false;
  return payload.detail === `The '${model}' model is not supported when using Codex with a ChatGPT account.`;
}

// --- Model fallback (config.modelFallbacks) --------------------------------
// When the whole fleet is out of quota for the REQUESTED model, the proxy can
// rewrite the request to a configured fallback model and retry the fleet,
// instead of surfacing a 429 that kills the client's turn:
//   "modelFallbacks": { "claude-fable-5": ["claude-opus-4-8", "claude-sonnet-5"] }
// The chain is resolved ONCE per request from the original model (fallbacks of
// fallbacks are not followed) and consumed in order; when it runs dry the
// request falls through to the pre-existing 429 behavior unchanged. Lookup
// tolerates a client-side bracket suffix ("claude-fable-5[1m]") by retrying
// with the suffix stripped — the API itself knows no bracketed model IDs
// (probed 2026-07-13: "claude-opus-4-8[1m]" → not_found_error), so configured
// targets must be plain model IDs.
function resolveModelFallbacks(modelFallbacks, model) {
  if (!modelFallbacks || typeof modelFallbacks !== 'object' || !model) return null;
  let chain = modelFallbacks[model];
  if (!Array.isArray(chain)) {
    const stripped = model.replace(/\[[^\]]*\]$/, '');
    if (stripped !== model) chain = modelFallbacks[stripped];
  }
  if (!Array.isArray(chain)) return null;
  const filtered = chain.filter(m => typeof m === 'string' && m && m !== model);
  return filtered.length ? filtered : null;
}

// Advance to the next fallback model: returns { model, body } with the request
// body's `model` field rewritten, or null when no fallback remains / applies.
// Side effect: keeps req.headers' content-length honest for the rewritten body
// (content-length is NOT hop-by-hop, so the upstream re-dispatch copies it —
// a mismatch would make undici reject the request outright).
function nextModelFallback(ctx, req, body) {
  if (ctx.fallbackQueue === undefined) {
    ctx.fallbackQueue = resolveModelFallbacks(ctx.modelFallbacks, ctx.model);
  }
  while (ctx.fallbackQueue && ctx.fallbackQueue.length) {
    const next = ctx.fallbackQueue.shift();
    if (next === ctx.model) continue;
    let json;
    try {
      json = JSON.parse(body.toString());
    } catch {
      return null;
    }
    const target = ctx.advisorToolIndex == null
      ? json
      : json?.tools?.[ctx.advisorToolIndex];
    if (typeof target?.model !== 'string') return null;
    target.model = next;
    const newBody = Buffer.from(JSON.stringify(json));
    if (req.headers['content-length'] != null) {
      req.headers['content-length'] = String(newBody.length);
    }
    return { model: next, body: newBody };
  }
  return null;
}

function logModelFallback(ctx, fallback, reason) {
  const decision = ctx.provider === 'codex' ? 'codex-model-fallback' : 'Model fallback';
  console.log(`[TeamClaude] ${decision}: ${ctx.model} → ${fallback.model} (${reason})`);
}

function startContinuityDeadline(ctx) {
  if (ctx.continuity.maxWaitMs <= 0) return null;
  if (ctx.continuityDeadlineAt == null) {
    ctx.continuityDeadlineAt = Date.now() + ctx.continuity.maxWaitMs;
  }
  return ctx.continuityDeadlineAt;
}

// Proxy-made 401 in the client's own error shape: Google RPC for agy.
function authFailureBody(ctx, message) {
  if (ctx.provider === 'grok') return { error: message };
  if (ctx.provider === 'cursor') return { code: 'unauthenticated', message }; // Connect unary error
  return ctx.provider === 'agy'
    ? { error: { code: 401, message, status: 'UNAUTHENTICATED' } }
    : { type: 'error', error: { type: 'authentication_error', message } };
}

function sendSaved429(res, ctx) {
  if (!ctx.last429 || res.destroyed || res.headersSent) return false;
  ctx.status = 429;
  res.writeHead(429, ctx.last429.headers);
  res.end(ctx.last429.body.length > 0 ? ctx.last429.body : undefined);
  return true;
}

function sendUpstreamTimeout(res, ctx, headers = { 'Content-Type': 'application/json' }) {
  if (res.destroyed || res.headersSent) return false;
  ctx.status = 502;
  res.writeHead(502, headers);
  res.end(JSON.stringify({
    type: 'error',
    error: { type: 'proxy_error', message: 'Upstream response timed out.' },
  }));
  return true;
}

function codexRecoveryResponseHeaders(req, body, ctx, method, headers = {}) {
  const identity = ctx.provider === 'codex' && method === 'POST'
      && isCodexResponsesPath(req.url)
    ? codexRecoveryIdentity(req.headers, body)
    : null;
  if (identity) headers['X-TeamCodex-Recovery-Session'] = identity.sessionId;
  return headers;
}

async function forwardRequest(req, res, body, accountManager, upstream, retryCount, hooks, reqId, ctx, logDir) {
  const maxRetries = accountManager.accounts.length;
  if (maxRetries === 0 && ctx.allowNoAccounts) { // proxy.allowNoAccounts before the first login: say so instead of "0 accounts exhausted"
    res.writeHead(503, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({
      type: 'error',
      error: { type: 'api_error', message: '계정이 없습니다. 로그인하세요 (No accounts configured; log in first).' },
    }));
    return;
  }
  // A recovery identity must not lock inference to rejected/exhausted quota.
  // Missing, disabled, or auth-failed identities still fail closed.
  const recoveryAccount = typeof ctx.preferredAccountUuid === 'string'
    ? accountManager.accounts.find(a => a.accountUuid === ctx.preferredAccountUuid)
    : null;
  if (recoveryAccount && recoveryAccount.enabled !== false
      && recoveryAccount.status !== 'error' && !ctx.auth401.has(recoveryAccount)
      && (ctx.tried429.has(recoveryAccount)
        || accountManager.isExhausted(recoveryAccount)
        || accountManager.isModelExhausted(recoveryAccount, ctx.model))) {
    ctx.preferredAccountUuid = null;
  }
  // Fresh retry cycle = retryCount 0: the initial dispatch or ANY restart that
  // recursed with 0 (fleet redemption, model fallback, continuity wait,
  // overload backoff, network failover…). The one-shot backstop yield re-arms
  // here — a single place no call site can forget — and only here plus
  // restartRetryCycle() below; it stays armed inside a stale-429 cycle, which
  // recurses with retryCount + 1.
  if (retryCount === 0) ctx.resetCreditBackstopYielded = false;
  const restartRetryCycle = () => {
    retryCount = 0;
    ctx.resetCreditBackstopYielded = false;
  };
  if (ctx.provider === 'codex' && ctx.credentialType == null
      && accountManager.accounts.some(candidate => candidate.type === 'oauth'
        && accountManager._isModelUnsupported(candidate, ctx.model))) {
    ctx.credentialType = 'oauth';
  }
  const requestExclusions = (extra = null) => {
    const excluded = new Set([...(extra || []), ...ctx.triedCapacity]);
    if (ctx.provider === 'codex' && ctx.credentialType != null) {
      for (const candidate of accountManager.accounts) {
        if (candidate.type !== ctx.credentialType) excluded.add(candidate);
      }
    }
    return excluded.size > 0 ? excluded : null;
  };
  const hasUsable = extra => accountManager.anyUsable(requestExclusions(extra), ctx.model);
  const hasCapped = extra => accountManager.anyCapped(requestExclusions(extra), ctx.model);
  // An account that already answered 401 to THIS request is auth-failed FOR this
  // request even though the 401 evidence rule leaves its status intact.
  // Both fleet-wide "everyone failed auth" checks below must see that, or a
  // request nobody will authenticate falls into the continuity capacity wait
  // (and finally a 429) instead of surfacing its 401 promptly.
  const authFailedForRequest = failedAuthFor(ctx.auth401);
  const fleetModelQuarantined = () => {
    const candidates = accountManager.accounts.filter(candidate =>
      candidate.enabled !== false
      // `status !== 'error'` alone is not "usable by THIS request": the 401
      // evidence rule leaves a 401'd account un-parked, so without the
      // ctx.auth401 term an account this request can no longer select would
      // still count as a live model-capable candidate. The codex pre-dispatch
      // fallback then decides against a fallback it should have taken, and the
      // request waits out the continuity deadline instead (adversarial review
      // 2026-09-05).
      && !ctx.auth401.has(candidate)
      && candidate.status !== 'error'
      && (ctx.provider !== 'codex' || ctx.credentialType == null
        || candidate.type === ctx.credentialType));
    return candidates.length > 0
      && candidates.every(candidate => accountManager._isModelUnsupported(candidate, ctx.model));
  };
  // credits_required marks steer traffic to accounts that still serve the
  // model. Once no account does, ask upstream again (once per request) instead
  // of answering from the marks: credits may have been turned on since, and the
  // client must see the real 429 to offer its usage-credits choice.
  // ponytail: one 429 per marked account per request while the whole pool needs credits.
  if (ctx.provider === 'anthropic' && !ctx.creditsRewalked && fleetModelQuarantined()) {
    ctx.creditsRewalked = true;
    for (const candidate of accountManager.accounts) {
      if (candidate._creditMarks?.delete(ctx.model)) accountManager.clearModelUnsupported(candidate, ctx.model);
    }
  }
  const canUsePreDispatchFallback = () => ctx.provider !== 'codex'
    || fleetModelQuarantined();

  // Reserve a per-account concurrency slot. On a 401 same-account refresh-retry
  // the slot is already held (ctx.held set, exclude unchanged) → reuse it.
  // Otherwise acquire a fresh slot, waiting briefly if every available account is
  // at its cap (overflow queue) before giving up with a 429. Releasing this slot
  // before any account-switching retry is the caller's job, via releaseHeld().
  let account;
  while (!account) {
    if (ctx.continuity.enabled) {
      const waited = await ctx.continuity.waitGlobal(ctx.abortSignal, ctx);
      if (!waited) break;
    }
    if (ctx.abortSignal?.aborted || res.destroyed) return;

    // On a failover retry, skip accounts already tried for this request.
    const excludeForSelect = requestExclusions(new Set([...ctx.tried429, ...ctx.tried5xx, ...ctx.auth401.keys()]));
    if (ctx.held != null) {
      account = ctx.held;
    } else {
      // A continuity request must keep its FIFO position while the fleet is
      // merely concurrency-capped. Re-applying the short overflow timeout on
      // every loop removes the waiter and appends it at the back again, so a
      // saturated fleet can starve an older request indefinitely. The overall
      // continuity deadline already bounds this wait; client abort still
      // removes it immediately. Preserve an explicit queueTimeoutMs: 0 opt-out.
      let acquireTimeoutMs = ctx.queueTimeoutMs;
      const preferred = typeof ctx.preferredAccountUuid === 'string'
        ? accountManager.accounts.find(a => a.accountUuid === ctx.preferredAccountUuid)
        : null;
      const selectionHasUsable = ctx.preferredAccountUuid == null
        ? hasUsable(excludeForSelect)
        : preferred && accountManager._isAvailable(preferred, ctx.model)
          && accountManager._hasCapacity(preferred)
          && !(excludeForSelect && excludeForSelect.has(preferred));
      const selectionHasCapped = ctx.preferredAccountUuid == null
        ? hasCapped(excludeForSelect)
        : preferred && accountManager._isAvailable(preferred, ctx.model)
          && !accountManager._hasCapacity(preferred)
          && !(excludeForSelect && excludeForSelect.has(preferred));
      if (acquireTimeoutMs > 0 && ctx.continuity.enabled && ctx.continuity.maxWaitMs > 0
          && !selectionHasUsable && selectionHasCapped) {
        acquireTimeoutMs = Math.max(0, startContinuityDeadline(ctx) - Date.now());
      }
      account = await accountManager.acquireAccount(
        excludeForSelect,
        acquireTimeoutMs,
        ctx.abortSignal,
        ctx.affinityKey,
        ctx.model,
        ctx.preferredAccountUuid,
      );
      if (account) {
        ctx.held = account;
      }
    }

    if (account || ctx.abortSignal?.aborted || res.destroyed) break;

    const accts = ctx.provider === 'codex' && ctx.credentialType != null
      ? accountManager.accounts.filter(candidate => candidate.type === ctx.credentialType)
      : accountManager.accounts;
    const allAuthFailed = accts.length > 0 && accts.every(authFailedForRequest);
    const modelDeadEnd = !hasUsable(null) && !hasCapped(null);
    // Quota dead end with automatic reset credits on: redeem a "Full reset"
    // on the best exhausted account and re-acquire, BEFORE any model fallback
    // or the fail-fast 429 — the operator asked for the pool to keep serving
    // the requested model while credits remain. Bounded per request by the
    // pool size; each pass already walks every eligible candidate.
    // ONE fleet pass per request: if the reset account still 429s afterwards
    // (backend did not honour the reset), the request must fail fast rather
    // than walk the pool spending one credit per account. A fleet-wide model
    // quarantine is not a quota problem — let the model fallback handle it.
    if (!allAuthFailed && modelDeadEnd && ctx.resetCredits
        && ctx.resetCreditAttempts < 1 && !fleetModelQuarantined()) {
      const pass = await ctx.resetCredits.fleet(
        accts,
        'fleet-exhausted',
        ctx.model,
        () => hasUsable(null) || hasCapped(null), // request-scoped "dead end resolved?"
      );
      // Only spend-capable work uses up the pass; a walk that found no
      // eligible candidate leaves it for a later account-policy redemption.
      if (pass.chargePass) ctx.resetCreditAttempts += 1;
      if (ctx.abortSignal?.aborted || res.destroyed) return;
      if (pass.redeemed) {
        ctx.tried429.clear();
        ctx.tried5xx.clear();
        restartRetryCycle();
        continue;
      }
    }
    if (!allAuthFailed && modelDeadEnd && canUsePreDispatchFallback()) {
      const fallback = nextModelFallback(ctx, req, body);
      if (fallback) {
        logModelFallback(ctx, fallback, `no usable account for ${ctx.model}`);
        ctx.model = fallback.model;
        ctx.tried429.clear();
        ctx.tried5xx.clear();
        return forwardRequest(req, res, fallback.body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
      }
    }
    // A recovery pin waits only for its own account: the rest of the fleet is
    // not this request's, so a disabled, auth-failed or missing pin fails
    // closed at once instead of sitting out the continuity budget.
    const canRecover = a => a.enabled !== false && !authFailedForRequest(a);
    const canEventuallyRecover = typeof ctx.preferredAccountUuid === 'string'
      ? accountManager.accounts.some(a => a.accountUuid === ctx.preferredAccountUuid && canRecover(a))
      : accts.some(a => a.enabled !== false && a.status !== 'error');
    const modelQuarantined = fleetModelQuarantined();
    if (modelQuarantined) break;
    if (allAuthFailed || !ctx.continuity.enabled || !canEventuallyRecover) break;

    const capped = hasCapped(null);
    // `accts`: only the accounts this request may use (codex credential type), with their model quarantines.
    const recovery = capped
      ? null
      : fleetRecovery(accts, accountManager.switchThreshold, ctx.model);
    const retryAfter = capped ? 1 : recovery.retryAfter;
    const deadlineMode = ctx.continuity.maxWaitMs > 0;
    const maxCapacityWaits = Math.max(0, envInt('TEAMCLAUDE_OVERLOAD_RETRIES', 6));
    if (!deadlineMode && ctx.capacityWaits >= maxCapacityWaits) break;
    // Fail fast when waiting cannot help: the fleet is blocked by a KNOWN quota
    // reset (not merely at its concurrency cap, and not the 60s quota-healthy
    // fallback — an account excluded by a bare 429 may free up any second) and
    // that reset lies beyond the remaining continuity budget — e.g. every
    // account spent its WEEKLY window and the reset is days away. Polling until
    // the deadline would only hold the client for the full budget before
    // returning the very same 429 (2026-09-04). Finalize exactly as the
    // deadline would (`failedFast` → saved upstream 429 replay still wins).
    if (deadlineMode && recovery?.soonestKnown) {
      const remainingMs = startContinuityDeadline(ctx) - Date.now();
      if (recovery.soonestMs > remainingMs) {
        console.log(`[TeamClaude] No eligible capacity${ctx.model ? ` for ${ctx.model}` : ''} — soonest recovery in ${retryAfter}s exceeds the ${Math.max(0, remainingMs)}ms continuity budget; failing fast`);
        ctx.failedFast = true;
        break;
      }
    }
    console.log(`[TeamClaude] No eligible capacity${ctx.model ? ` for ${ctx.model}` : ''} — waiting ${Math.min(retryAfter * 1000, ctx.continuity.maxSleepMs)}ms`);
    ctx.capacityWaits += 1;
    const waited = await ctx.continuity.waitFor(
      retryAfter,
      ctx.abortSignal,
      deadlineMode ? startContinuityDeadline(ctx) : null,
    );
    if (!waited) break;
    ctx.tried429.clear();
    ctx.tried5xx.clear();
    restartRetryCycle();
  }
  const releaseHeld = () => {
    if (ctx.held != null) {
      accountManager.releaseAccount(ctx.held);
      ctx.held = null;
    }
  };

  // The client disconnected while this request was queued (acquireAccount was
  // cancelled by the abort signal) — nothing to respond to.
  if (!account && (ctx.abortSignal?.aborted || res.destroyed)) return;

  if (!account) {
    ctx.account = '(none available)';
    // If every account is in auth-error state, this is an authentication
    // problem (revoked/expired tokens needing re-login), not a rate limit —
    // return 401 so the client surfaces it instead of pointlessly backing off.
    const accts = ctx.provider === 'codex' && ctx.credentialType != null
      ? accountManager.accounts.filter(candidate => candidate.type === ctx.credentialType)
      : accountManager.accounts;
    if (accts.length > 0 && accts.every(authFailedForRequest)) {
      ctx.status = 401;
      // A refusal no account accepted parks nobody (the 401 evidence rule), so
      // while any of them is still in rotation, telling the operator to
      // re-login would send them after the wrong thing.
      const requestScoped = accts.some(a => a.status !== 'error');
      if (requestScoped) accountManager.noteAuthUnaccepted(ctx.auth401);
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(authFailureBody(ctx, requestScoped
        ? `All ${accts.length} accounts rejected this request's authentication; the accounts stay in rotation.`
        : `All ${accts.length} accounts failed authentication. Re-login required.`)));
      return;
    }
    // Fleet-wide dead end at selection time. If the REQUESTED model has no
    // usable account (model-tier or full exhaustion — not a mere concurrency
    // queue timeout, which must never silently change the client's model),
    // walk the configured fallback chain before surfacing a 429.
    if (!res.destroyed
        && !hasUsable(null)
        && !hasCapped(null)
        && canUsePreDispatchFallback()) {
      const fallback = nextModelFallback(ctx, req, body);
      if (fallback) {
        logModelFallback(ctx, fallback, `no usable account for ${ctx.model}`);
        ctx.model = fallback.model;
        ctx.tried429.clear();
        ctx.tried5xx.clear();
        return forwardRequest(req, res, fallback.body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
      }
    }
    // agy: replay this request's own upstream 429 when it had one (agy renders
    // it natively); otherwise answer in the same Google RPC shape.
    if (ctx.provider === 'agy') {
      if (sendSaved429(res, ctx)) return;
      ctx.status = 429;
      const waitMs = hasCapped(null) ? 1000 : accountManager.agyRecoveryMs(ctx.model) ?? 60_000;
      const retryAfter = Math.max(1, Math.ceil(waitMs / 1000));
      res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': String(retryAfter) });
      res.end(JSON.stringify(agyExhaustedBody(retryAfter)));
      return;
    }
    // grok: same — this request's own upstream 429 (grok renders it), else
    // xAI's `{"error": …}` shape with the soonest throttle as retry-after.
    // cursor: the same, in the Connect unary error shape.
    if (ctx.provider === 'grok' || ctx.provider === 'cursor') {
      if (sendSaved429(res, ctx)) return;
      const poolAuth = ctx.provider === 'cursor' ? cursorPoolProblem(accountManager.accounts) : null;
      if (poolAuth?.status === 401) {
        ctx.status = 401;
        res.writeHead(401, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(authFailureBody(ctx, poolAuth.message))); // names TeamBuild itself
        return;
      }
      ctx.status = 429;
      const now = Date.now();
      const throttles = accountManager.accounts
        .filter(a => a.enabled !== false && a.status !== 'error' && a.rateLimitedUntil > now)
        .map(a => a.rateLimitedUntil - now);
      const waitMs = hasCapped(null) ? 1000 : throttles.length ? Math.min(...throttles) : 60_000;
      const retryAfter = Math.max(1, Math.ceil(waitMs / 1000));
      res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': String(retryAfter) });
      res.end(JSON.stringify(ctx.provider === 'cursor'
        ? { code: 'resource_exhausted', message: cursorExhaustedMessage(retryAfter) }
        : grokExhaustedBody(retryAfter)));
      return;
    }
    // Anthropic: every account answered "model: <id>" 404 within the TTL — the
    // model is not available on this pool, which is a 404, not a usage limit.
    if (ctx.provider === 'anthropic' && fleetModelQuarantined()) {
      ctx.status = 404;
      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        type: 'error',
        error: { type: 'not_found_error', message: `model: ${ctx.model.replace(/\[[^\]]*\]$/, '')}` },
      }));
      return;
    }
    const deadlineExpired = ctx.continuity.maxWaitMs > 0
      && ctx.continuityDeadlineAt != null
      && Date.now() >= ctx.continuityDeadlineAt;
    if ((deadlineExpired || ctx.failedFast) && sendSaved429(res, ctx)) return;
    ctx.status = 429;
    // The live accounts this request may use: the soonest one's name attributes the plan and never leaves the process.
    const recovery = fleetRecovery(accts, accountManager.switchThreshold, ctx.model);
    // A fleet-wide model quarantine (unsupported-model 400 contract) is not a
    // usage limit: keep its own retry-after and the generic body.
    const quarantineRetryAfter = modelQuarantineRetryAfter(accts, ctx.model);
    const retryAfter = quarantineRetryAfter ?? recovery.retryAfter;
    // Codex-native exhaustion body. The Codex CLI cannot read the generic
    // rate_limit_error above ("exceeded retry limit, last status: 429"); it DOES
    // natively render a 429 whose body is {error:{type:"usage_limit_reached",
    // resets_at:<unix seconds>, plan_type}} ("You've hit your usage limit …
    // try again at <time>"). Only for a QUOTA dead end (never a concurrency
    // queue timeout) and only in deadline mode — the path the fail-fast above
    // short-circuits; legacy polling keeps its historical body.
    if (quarantineRetryAfter == null && ctx.provider === 'codex' && ctx.continuity.enabled && ctx.continuity.maxWaitMs > 0
        && !hasUsable(null)
        && !hasCapped(null)) {
      const resetsAt = Math.floor(Date.now() / 1000) + retryAfter;
      const planType = codexPoolPlanType(accountManager.accounts, recovery.soonestName);
      res.writeHead(429, {
        'Content-Type': 'application/json',
        'retry-after': String(retryAfter),
      });
      res.end(JSON.stringify({
        error: {
          type: 'usage_limit_reached',
          message: `TeamCodex pool exhausted: all ${accts.length} accounts have hit their usage limit. Resets at ${new Date(resetsAt * 1000).toISOString()} (in ${retryAfter}s).`,
          ...(planType ? { plan_type: planType } : {}),
          resets_at: resetsAt,
        },
      }));
      return;
    }
    res.writeHead(429, {
      'Content-Type': 'application/json',
      'retry-after': String(retryAfter),
    });
    res.end(JSON.stringify({
      type: 'error',
      error: {
        type: 'rate_limit_error',
        message: `All ${accts.length} accounts exhausted. Retry in ${retryAfter}s.`,
      },
    }));
    return;
  }

  // Track which account handles this request
  if (ctx.provider === 'codex' && ctx.credentialType == null) {
    ctx.credentialType = account.type;
  }
  ctx.account = account.name;
  hooks.onRequestRouted?.(reqId, { account: account.name });

  // Refresh OAuth token if needed. Stop waiting if the client disconnects (the
  // refresh is coalesced/shared, so we don't cancel it — we just don't pin this
  // request's account slot on a possibly-hung token endpoint).
  await raceAbort(accountManager.ensureTokenFresh(account), ctx.abortSignal);
  if (res.destroyed || ctx.abortSignal?.aborted) return; // client gone — outer finally frees the slot

  if (typeof ctx.preferredAccountUuid === 'string') {
    const preferredStillEligible = account.accountUuid === ctx.preferredAccountUuid
      && accountManager.accounts[account.index] === account
      && accountManager._isAvailable(account, ctx.model);
    if (!preferredStillEligible) {
      releaseHeld();
      ctx.status = 409;
      res.writeHead(409, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({
        type: 'error',
        error: {
          type: 'no_alternative_account',
          message: 'Selected Claude recovery account became unavailable before dispatch.',
        },
      }));
      return;
    }
  }

  // The account may have been REMOVED (TUI/CLI delete) during the awaited refresh
  // above (or the 401 forced-refresh that recurses back here). A detached account
  // must not be used to dispatch upstream — its slot release is a no-op and we'd
  // be sending traffic on a credential the operator just retired. Re-select a live
  // account instead. (accounts[i] === account holds only while it's still live.)
  if (accountManager.accounts[account.index] !== account) {
    releaseHeld();
    if (res.destroyed) return; // client gone — outer finally cleans up
    if (retryCount < maxRetries) {
      return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
    }
    // Out of retry budget after repeated removals — respond rather than hang.
    ctx.status = 503;
    if (!res.headersSent) {
      res.writeHead(503, { 'Content-Type': 'application/json', 'retry-after': '5' });
      res.end(JSON.stringify({
        type: 'error',
        error: { type: 'overloaded_error', message: 'Account removed mid-request; retry shortly.' },
      }));
    }
    return;
  }

  if (account.status === 'error' && retryCount < maxRetries) {
    releaseHeld(); // failing over to a different account
    return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
  }

  // Build upstream request headers
  const isOAuth = account.type === 'oauth';
  const headers = {};
  const connectionHeaders = connectionHeaderNames(req.headers.connection);
  for (const [key, value] of Object.entries(req.headers)) {
    const lk = key.toLowerCase();
    if (HOP_BY_HOP_HEADERS.has(lk) || connectionHeaders.has(lk)) continue;
    if (lk === 'x-api-key') continue;
    if (lk === 'authorization') continue;
    if (lk === 'chatgpt-account-id') continue;
    if (lk === CODEX_INVOCATION_HEADER) continue;
    if (lk === CODEX_ACTOR_AUTHORIZATION_HEADER) continue;
    if (ctx.provider === 'agy' && (lk === 'x-goog-api-key' || lk === 'x-goog-user-project')) continue;
    if ((ctx.provider === 'grok' || ctx.provider === 'cursor') && lk === 'cookie') continue;
    // Strip accept-encoding: Node fetch auto-decompresses, which would
    // mismatch the Content-Encoding header we forward to the client
    if (lk === 'accept-encoding') continue;
    headers[key] = value;
  }

  if (ctx.provider === 'codex') {
    headers['authorization'] = `Bearer ${account.credential}`;
    if (account.accountId) headers['chatgpt-account-id'] = account.accountId;
  } else if (ctx.provider === 'grok') {
    headers['authorization'] = `Bearer ${account.credential}`;
    // Per attempt, so a failover carries the new account's identity.
    rewriteGrokIdentityHeaders(headers, account);
  } else if (isOAuth) {
    headers['authorization'] = `Bearer ${account.credential}`;
  } else {
    headers['x-api-key'] = account.credential;
  }

  const hasDuplicatedCodexPrefix = ctx.provider === 'codex'
    && /\/codex\/?$/.test(new URL(upstream).pathname)
    && req.url.startsWith('/codex/');
  // cursor: an agent RPC over HTTP/1.1 (cursor-agent's useHttp1ForAgent) goes to the agent backend too.
  const base = ctx.cursorAgentUpstream && isCursorAgentPath(req.url) ? ctx.cursorAgentUpstream : upstream;
  const upstreamUrl = hasDuplicatedCodexPrefix
    ? `${upstream.replace(/\/$/, '')}${req.url.slice('/codex'.length)}`
    : `${base}${req.url}`;
  const method = req.method;
  const replaySafe = method === 'GET' || method === 'HEAD' || method === 'OPTIONS';
  const metadataOnlyLog = ctx.provider === 'codex';
  // agy: aim the body at the selected account's project. Per attempt, so a
  // failover re-targets the next account; `body` itself stays the original.
  let dispatchBody = body;
  if (ctx.provider === 'agy') {
    dispatchBody = rewriteAgyProject(body, account.projectId, isAgyInferencePath(req.url));
    if (dispatchBody !== body && headers['content-length'] != null) {
      headers['content-length'] = String(dispatchBody.length);
    }
  }

  // Build log sections
  const logSections = [];
  let logSectionBytes = 0;
  let logSectionReleased = false;
  let unregisterIdleLogReservation = () => {};
  logSections.release = () => {
    if (logSectionReleased) return;
    logSectionReleased = true;
    logSections.released = true;
    unregisterIdleLogReservation();
    ctx.releaseLogResponseBytes(logSectionBytes);
    logSectionBytes = 0;
    logSections.length = 0;
  };
  const appendLogSection = section => {
    if (!logDir || logSections.flushing || logSectionReleased) return false;
    const separatorBytes = logSections.length > 0 ? 2 : 0;
    const sectionBytes = Buffer.byteLength(section) + separatorBytes;
    if (!ctx.reserveLogResponseBytes(sectionBytes)) return false;
    logSectionBytes += sectionBytes;
    logSections.push(section);
    return true;
  };
  unregisterIdleLogReservation = ctx.registerIdleLogReservation(() => {
    if (logSections.flushing || logSectionReleased) return false;
    logSections.release();
    return true;
  });
  if (logDir) {
    appendLogSection(
      `=== REQUEST (account: pool-${account.index}, retry: ${retryCount}) ===\n${method} ${formatRequestUrlForLog(upstreamUrl, metadataOnlyLog)}\n${formatHeaders(headers, metadataOnlyLog)}`,
    );
    if (!metadataOnlyLog && body.length > 0) {
      appendLogSection(formatLogBody('=== REQUEST BODY', body));
    }
  }

  const continuityRemainingMs = ctx.continuityDeadlineAt == null
    ? null
    : Math.max(0, ctx.continuityDeadlineAt - Date.now());
  if (continuityRemainingMs != null && continuityRemainingMs <= 1) {
    try {
      if (ctx.abortSignal?.aborted || res.destroyed) return;
      if (sendSaved429(res, ctx)) return;
      sendUpstreamTimeout(res, ctx);
      return;
    } finally {
      logSections.release();
    }
  }
  const continuityBoundedTimeout = continuityRemainingMs != null
    && continuityRemainingMs <= ctx.upstreamResponseTimeoutMs;
  const upstreamDeadline = createUpstreamDeadline(
    ctx.abortSignal,
    continuityBoundedTimeout ? continuityRemainingMs : ctx.upstreamResponseTimeoutMs,
  );
  try {
    const requestOptions = {
      method,
      headers,
      body: ['GET', 'HEAD'].includes(method) ? undefined : dispatchBody,
      signal: upstreamDeadline.signal,
    };
    const dispatchedAt = Date.now();
    // The reset marker as this dispatch saw it: a later reset changes it. A
    // clock comparison cannot tell "dispatched before the reset" when both
    // fall in the same millisecond.
    const resetAtDispatch = account.quota?.codexResetCreditResetAt ?? null;
    const upstreamRequest = ctx.provider === 'codex'
      ? requestUpstreamRaw(upstreamUrl, requestOptions)
      : fetch(upstreamUrl, { ...requestOptions, redirect: 'manual' });
    // The pin ends with this dispatch (later failovers may spill), but THIS
    // answer still belongs to a recovery-pinned request.
    const pinned = typeof ctx.preferredAccountUuid === 'string';
    ctx.preferredAccountUuid = null;
    const upstreamRes = await upstreamRequest;
    const retryCapacity = async () => {
      ctx.triedCapacity.add(account);
      noteCapacityRejection(account, ctx.model);
      if (res.destroyed || ctx.abortSignal?.aborted || retryCount >= maxRetries
          || !(hasUsable(ctx.triedCapacity) || hasCapped(ctx.triedCapacity))) return false;
      console.log(`[TeamCodex] Model capacity rejected on "${account.name}" — trying another account for ${ctx.model}`);
      releaseHeld();
      await forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      return true;
    };
    const contentType = upstreamRes.headers.get('content-type');
    let isStreaming = isEventStream(contentType);
    // The Codex backend can omit Content-Type on successful Responses SSE.
    // Its explicit stream request still identifies that wire format.
    if (!contentType && ctx.provider === 'codex' && req.method === 'POST'
        && isCodexResponsesPath(req.url) && upstreamRes.status >= 200 && upstreamRes.status < 300) {
      try { isStreaming = JSON.parse(body.toString()).stream === true; }
      catch { /* Invalid request JSON does not establish a streaming response. */ }
    }
    if (isStreaming && upstreamRes.status !== 429) upstreamDeadline.stopTimeout();
    // A response to a request dispatched BEFORE this account's reset credit
    // landed describes the pre-reset meter (e.g. a 429 that was already in
    // flight on the last healthy account). Its x-codex headers must not
    // re-mark the freshly reset account as exhausted, and a 429 from it is
    // retried rather than throttled — otherwise the fleet would burn a second
    // credit on another account for a window that is already open.
    const staleAfterReset = ctx.provider === 'codex'
      && Number.isFinite(account.quota?.codexResetCreditResetAt)
      && account.quota.codexResetCreditResetAt !== resetAtDispatch;
    // Inside the post-reset grace an ACCEPTED (non-429) response may still
    // carry the pre-reset meter in its x-codex-* headers; folding it would
    // re-mark the reset account at 100% and the authoritative poll could no
    // longer lower it (it only refuses to RAISE). A 429 is folded regardless:
    // the rejection itself is the evidence that the reset did not take.
    const holdHeaderFold = staleAfterReset
      || (ctx.provider === 'codex' && upstreamRes.status !== 429
        && withinCodexResetCreditGrace(account.quota));

    // Extract rate limit headers
    const rateLimitHeaders = {};
    for (const [key, value] of upstreamRes.headers.entries()) {
      if (key.startsWith('anthropic-ratelimit-') || key.startsWith('x-codex-')
          || (ctx.provider === 'grok' && key.startsWith('x-ratelimit-'))) {
        rateLimitHeaders[key] = value;
      }
    }
    // Did this request's model tier report a model-scoped weekly window
    // (anthropic-ratelimit-unified-7d_<label>-*)? Only such requests can teach
    // probes to refresh the Fable weekly numbers — used by the template-upgrade
    // decision in the request handler. Request-scoped: any attempt's headers
    // prove the property, since the request shape is identical across failovers.
    if (Object.keys(rateLimitHeaders).some(k => k.startsWith('anthropic-ratelimit-unified-7d_'))) {
      ctx.sawModelWeekly = true;
    }
    // A held fold still records the request itself (usage counters / lastUsed
    // live in updateQuota): fold an empty header set instead of skipping.
    accountManager.updateQuota(account, holdHeaderFold ? {} : rateLimitHeaders, { status: upstreamRes.status });
    // Accepted: the 401 evidence rule judges this request's refusals (spec
    // 2026-09-05-auth-401-cascade-guard). A park it makes is rechecked with the
    // known probe on the organization-access recheck's schedule.
    if (upstreamRes.status >= 200 && upstreamRes.status < 300) {
      for (const parked of accountManager.noteAuthAccepted(account, ctx.auth401)) {
        if (ctx.subscriptionRecheckIntervalMs > 0) parked._subscriptionRecheckAt = Date.now() + ctx.subscriptionRecheckIntervalMs;
      }
    }
    // 401 = auth failure: one forced token refresh and a retry on the same
    // OAuth account, then the 401 evidence rule below (nobody parked here).
    if (upstreamRes.status === 401) {
      await upstreamRes.body?.cancel();

      // A forced refresh that produced a new token which was refused as well
      // is not tried again on this account until its credential is accepted or
      // replaced (clearAuthDoubt): a one-account pool with a dead credential
      // would otherwise pay a token rotation and two 401s on every request.
      if (ctx.authRetried.get(account) === account.credential && !account._refreshUnhelpful) {
        account._refreshUnhelpful = true;
        console.log(`[TeamClaude] "${account.name}" refused its freshly refreshed token too — no forced refresh on its 401s until it is accepted or gets new credentials`);
      }
      if (account.type === 'oauth' && account.refreshToken
          && !ctx.authRetried.has(account) && !account._refreshUnhelpful
          && retryCount < maxRetries && !res.destroyed) {
        ctx.authRetried.set(account, null);
        console.log(`[TeamClaude] 401 on "${account.name}" — forcing token refresh and retrying`);
        const before = account.credential;
        await raceAbort(accountManager.ensureTokenFresh(account, true), ctx.abortSignal);
        if (res.destroyed || ctx.abortSignal?.aborted) return; // client gone during refresh
        if (account.credential !== before) ctx.authRetried.set(account, account.credential);
        // ensureTokenFresh only marks 'error' for an expired token; a successful
        // (or non-fatal) refresh leaves status intact → retry the same account.
        if (account.status !== 'error') {
          if (logDir) {
            appendLogSection(`=== RESPONSE 401 — forced token refresh, retrying ===`);
            flushRequestLog(logDir, reqId, logSections, hooks);
          }
          // Same account, same request: a pinned request stays pinned.
          if (pinned) ctx.preferredAccountUuid = account.accountUuid;
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
      }

      // Refresh didn't help (failed / already retried) or it's an API-key
      // account. Nobody is parked at this moment: a 401 alone cannot tell a bad
      // credential from a bad request or an upstream flutter (2026-09-05 and
      // audit atp8laz incidents). Record the refusal with its dispatch time and
      // switch; the request becomes evidence only if another account accepts
      // it (noteAuthAccepted, at that 2xx). An account that arrives here
      // already parked (its forced refresh just failed: the token endpoint's
      // own verdict) is not a refuser — its 'error' status already excludes it.
      // A Codex account past its declared cancellation date needs no other
      // account's acceptance: the date is the evidence (subscription-ended).
      if (account.status !== 'error' && !accountManager.endIfCancellationPassed(account)) {
        ctx.auth401.set(account, dispatchedAt);
      }
      console.log(`[TeamClaude] 401 on "${account.name}" — switching (judged when the request is accepted elsewhere)`);
      await accountManager.waitForAccountFlag(account).catch(err => {
        console.error(`[TeamClaude] Failed to persist subscription state for "${account.name}": ${err.message}`);
      });
      if (logDir) {
        appendLogSection(`=== RESPONSE 401 — auth failure, switching account ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (res.destroyed) return;
      if (retryCount < maxRetries) {
        // Excluded for this request via ctx.auth401 (or parked), so the
        // failover cannot loop back onto it.
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }
      // Retry budget spent with every attempt rejected — surface the 401.
      ctx.status = 401;
      accountManager.noteAuthUnaccepted(ctx.auth401);
      if (!res.headersSent) {
        res.writeHead(401, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(authFailureBody(ctx, ctx.auth401.size > 0
          ? 'All attempted accounts rejected this request\'s authentication; the accounts stay in rotation.'
          : 'All accounts failed authentication.')));
      }
      return;
    }

    // Anthropic returns a completed 403 when an OAuth account's organization
    // has disabled Claude Code subscription access. This is account-scoped and
    // safe to replay: the upstream explicitly rejected the request before doing
    // work. Match the product-specific JSON message narrowly; unrelated 403s
    // remain byte-preserving pass-through responses and do not poison the pool.
    if (ctx.provider === 'anthropic' && upstreamRes.status === 403 && account.type === 'oauth') {
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'proxy_error', message: 'Upstream 403 response exceeded the proxy limit.' },
          }));
        }
        return;
      }

      const subscriptionDisabled = isClaudeSubscriptionAccessDisabled(responseBody);
      if (subscriptionDisabled) {
        // Park + persist: marks the account error (refresh sweeps and
        // _recoverSoonest cannot revive it) and mirrors the flag into config
        // via the onAccountFlag hook, so a restart keeps the lapsed label
        // instead of resetting to active until the next 403.
        accountManager.setSubscriptionDisabled(account, true);
        if (ctx.subscriptionRecheckIntervalMs > 0) {
          account._subscriptionRecheckAt = Date.now() + ctx.subscriptionRecheckIntervalMs;
        }
        const flagPersisted = await accountManager.waitForAccountFlag(account).then(
          () => true,
          err => {
            console.error(`[TeamClaude] Failed to persist subscription state for "${account.name}": ${err.message}`);
            return false;
          },
        );
        console.log(`[TeamClaude] 403 subscription access disabled on "${account.name}" — marking account error and switching`);
        if (logDir) {
          appendLogSection(`=== RESPONSE 403 — subscription access disabled, account marked error ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        if (res.destroyed) return;
        const hasAlternative = hasUsable(null) || hasCapped(null);
        if (flagPersisted && retryCount < maxRetries && hasAlternative) {
          releaseHeld();
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
      }

      ctx.status = 403;
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
        if (key === 'content-encoding' || key === 'content-length') continue;
        responseHeaders[key] = value;
      }
      if (logDir && !subscriptionDisabled) {
        appendLogSection(`=== RESPONSE 403 ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        if (!metadataOnlyLog) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (!res.headersSent) res.writeHead(403, responseHeaders);
      res.end(responseBody.length > 0 ? responseBody : undefined);
      return;
    }

    // Anthropic 404 "model: <requested>" = this account is not entitled to the
    // model. Nothing was generated, so the request replays on an account not
    // yet marked; with none left the last 404 passes through unchanged. Any
    // other 404 is passed through untouched (no mark, no replay).
    if (ctx.provider === 'anthropic' && upstreamRes.status === 404) {
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'proxy_error', message: 'Upstream 404 response exceeded the proxy limit.' },
          }));
        }
        return;
      }
      const modelNotFound = isAnthropicModelNotFound(responseBody, ctx.model);
      if (modelNotFound) {
        accountManager.markModelUnsupported(account, ctx.model, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS);
      }
      if (logDir) {
        appendLogSection(`=== RESPONSE 404${modelNotFound ? ' — model not available on this account' : ''} ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        if (!metadataOnlyLog) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (res.destroyed) return;
      // A recovery-pinned request must stay on its account: no replay.
      if (modelNotFound && !pinned && retryCount < maxRetries
          && (hasUsable(null) || hasCapped(null))) {
        console.log(`[TeamClaude] 404 model ${ctx.model} not available on "${account.name}" — marked, switching account`);
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }
      // The whole fleet lacks the model: the configured fallback applies to
      // this request too, as it does to every request after it while the
      // marks stand (the pre-dispatch dead end).
      if (modelNotFound && !pinned && !hasUsable(null) && !hasCapped(null)) {
        const fallback = nextModelFallback(ctx, req, body);
        if (fallback) {
          logModelFallback(ctx, fallback, `no account serves ${ctx.model}`);
          releaseHeld();
          ctx.model = fallback.model;
          ctx.tried429.clear();
          ctx.tried5xx.clear();
          return forwardRequest(req, res, fallback.body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
        }
      }
      if (modelNotFound) {
        console.log(`[TeamClaude] 404 model ${ctx.model} not available on "${account.name}" — no other account serves it`);
      }

      ctx.status = 404;
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
        if (key === 'content-encoding' || key === 'content-length') continue;
        responseHeaders[key] = value;
      }
      if (!res.headersSent) res.writeHead(404, responseHeaders);
      res.end(responseBody.length > 0 ? responseBody : undefined);
      return;
    }

    if (ctx.provider === 'codex' && upstreamRes.status === 400 && account.type === 'oauth') {
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'proxy_error', message: 'Upstream 400 response exceeded the proxy limit.' },
          }));
        }
        return;
      }

      let modelUnsupported = false;
      if (ctx.reserveAuxiliaryResponseBytes(CODEX_ERROR_INSPECTION_MAX_BYTES)) {
        try {
          const inspectionBody = decodeBodyForInspection(
            responseBody,
            upstreamRes.headers.get('content-encoding'),
            CODEX_ERROR_INSPECTION_MAX_BYTES,
          );
          modelUnsupported = inspectionBody != null
            && isCodexChatGptModelUnsupported(inspectionBody, ctx.model);
        } finally {
          ctx.releaseAuxiliaryResponseBytes(CODEX_ERROR_INSPECTION_MAX_BYTES);
        }
      }
      if (modelUnsupported) {
        accountManager.markModelUnsupported(account, ctx.model);
        console.log(`[TeamClaude] codex-model-unsupported for ${ctx.model} — quarantined; POST was not replayed`);
      }

      ctx.status = 400;
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
        if (ctx.provider !== 'codex'
            && (key === 'content-encoding' || key === 'content-length')) continue;
        responseHeaders[key] = value;
      }
      if (logDir) {
        appendLogSection(`=== RESPONSE 400${modelUnsupported ? ' — codex model unsupported' : ''} ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        if (!metadataOnlyLog && !modelUnsupported) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (!res.headersSent) res.writeHead(400, responseHeaders);
      res.end(responseBody.length > 0 ? responseBody : undefined);
      return;
    }

    // agy 429. On an inference call it means this account's quota GROUP is
    // spent: block (account, group), refresh its summary, fail over — the other
    // group stays routable. MODEL_CAPACITY_* (or a model-less call) is Google
    // capacity: bounded failover, no account state. With no alternative the
    // upstream body passes through unchanged so agy renders its own message.
    // grok 429. Only on an inference path does it mean this account is spent:
    // throttle it until retry-after (seconds or HTTP date, else 5 min) and fail
    // over at once. Elsewhere, or with no account left, the upstream body
    // passes through unchanged (grok renders its own message).
    // cursor: the agent stream is h2 (handleCursorStream); an HTTP/1.1 429 is
    // passed through like grok's non-inference one (no account state).
    if ((ctx.provider === 'grok' || ctx.provider === 'cursor') && upstreamRes.status === 429) {
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ error: 'Upstream 429 response exceeded the proxy limit.' }));
        }
        return;
      }
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === 'content-encoding' || key === 'content-length') continue;
        responseHeaders[key] = value;
      }
      ctx.last429 = { body: responseBody, headers: responseHeaders };
      const exhausted = ctx.provider === 'grok' && isGrokInferencePath(req.url);
      const tag = ctx.provider === 'cursor' ? 'TeamBuild' : 'TeamGrok';
      if (exhausted) {
        const waitMs = parseRetryAfterMs(upstreamRes.headers.get('retry-after')) || GROK_EXHAUSTED_FALLBACK_MS;
        accountManager.markRateLimited(account, Math.max(1, Math.ceil(waitMs / 1000)));
        ctx.tried429.add(account);
      }
      const canFailOver = exhausted && !res.destroyed && retryCount < maxRetries
        && (hasUsable(ctx.tried429) || hasCapped(ctx.tried429));
      if (canFailOver) {
        console.log(`[${tag}] 429 on "${account.name}" — throttled, switching account`);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — throttled, switching ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }
      console.log(`[${tag}] 429 on "${account.name}"${exhausted ? ' — no other account can serve this' : ''}, passing it through`);
      if (logDir) {
        appendLogSection(`=== RESPONSE 429 — passed through ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        if (!metadataOnlyLog) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (res.destroyed) return;
      sendSaved429(res, ctx);
      return;
    }

    if (ctx.provider === 'agy' && upstreamRes.status === 429) {
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            error: { code: 502, message: 'Upstream 429 response exceeded the proxy limit.', status: 'UNAVAILABLE' },
          }));
        }
        return;
      }
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === 'content-encoding' || key === 'content-length') continue;
        responseHeaders[key] = value;
      }
      ctx.last429 = { body: responseBody, headers: responseHeaders };
      const verdict = classifyAgy429(responseBody);
      const group = agyModelGroup(ctx.model);
      // Only an inference call spends the group's quota; a 429 on anything
      // else (countTokens, model lists, …) is treated like capacity.
      // A capacity 429 on an account already inside the release margin is the
      // window being spent, not spare upstream capacity: hold the group until
      // that window resets. The same 429 on an account far from its limit stays
      // a capacity miss.
      const nearLimit = group != null && accountManager.agyGroupNearLimit(account, group);
      const exhausted = group != null && isAgyInferencePath(req.url)
        && (!verdict.capacity || nearLimit);
      if (exhausted) {
        if (verdict.capacity && nearLimit) accountManager.blockAgyGroupUntilReset(account, group);
        ctx.agyExhausted?.(account, group, verdict.retryDelayMs);
      }
      ctx.tried429.add(account);
      // The capacity budget counts capacity answers only: an exhausted account before it must not spend it.
      if (!exhausted) ctx.triedCapacity.add(account);
      const canFailOver = !res.destroyed && retryCount < maxRetries
        && (exhausted || ctx.triedCapacity.size <= ctx.continuity.rateLimitFailovers)
        && (hasUsable(ctx.tried429) || hasCapped(ctx.tried429));
      if (canFailOver) {
        console.log(exhausted
          ? `[TeamAgy] 429 (${group} quota exhausted) on "${account.name}" — switching account`
          : `[TeamAgy] 429 (${verdict.reason || 'capacity'}) on "${account.name}" — trying another account, not throttled`);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — ${exhausted ? `${group} exhausted` : 'capacity'}, switching ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }
      console.log(`[TeamAgy] 429 on "${account.name}" — no other account can serve this, passing it through`);
      if (logDir) {
        appendLogSection(`=== RESPONSE 429 — passed through ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        if (!metadataOnlyLog) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (res.destroyed) return;
      sendSaved429(res, ctx);
      return;
    }

    // Handle 429s. A 429 can mean two very different things:
    //   (a) this account is out of quota (account-level exhaustion), or
    //   (b) a transient / global / IP / request-level limit that would 429 on
    //       any account.
    // Only (a) should throttle the account and switch; replaying (b) across the
    // fleet would mark every account throttled and break unrelated requests.
    // isExhausted() (checked after updateQuota folds in the 429 headers)
    // distinguishes them.
    if (upstreamRes.status === 429) {
      let retryAfter = parseInt(upstreamRes.headers.get('retry-after'), 10);
      if (Number.isNaN(retryAfter)) retryAfter = 60;
      retryAfter = Math.min(Math.max(retryAfter, 1), 300); // clamp [1s, 5m]
      const responseBody = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (responseBody === null) {
        ctx.status = 502;
        if (!res.headersSent) {
          res.writeHead(502, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'proxy_error', message: 'Upstream 429 response exceeded the proxy limit.' },
          }));
        }
        return;
      }
      const responseHeaders = {};
      const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
      for (const [key, value] of upstreamRes.headers.entries()) {
        if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
        if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
        if (ctx.provider !== 'codex'
            && (key === 'content-encoding' || key === 'content-length')) continue;
        responseHeaders[key] = value;
      }
      if (responseHeaders['retry-after'] == null) {
        responseHeaders['retry-after'] = String(retryAfter);
      }
      ctx.last429 = { body: responseBody, headers: responseHeaders };

      if (staleAfterReset && !res.destroyed && retryCount < maxRetries) {
        console.log(`[TeamCodex] 429 on "${account.name}" was dispatched before its reset credit landed — ignoring it and retrying`);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — dispatched before reset credit, retrying ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }

      // Anthropic credits_required: this account's Fable/Mythos allowance is
      // used up and usage credits are off. Nothing was generated, so mark the
      // account for the model and replay on another; with none left the
      // original 429 passes through (Claude Code shows its credits choice).
      if (ctx.provider === 'anthropic'
          && isAnthropicCreditsRequired(responseBody, upstreamRes.headers, ctx.model)) {
        accountManager.markModelUnsupported(account, ctx.model, creditsMarkTtlMs(upstreamRes.headers, ctx.model));
        (account._creditMarks ??= new Set()).add(ctx.model);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — credits_required for ${ctx.model} ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          if (!metadataOnlyLog) appendLogSection(formatLogBody('=== RESPONSE BODY', responseBody));
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        if (res.destroyed) return;
        // A recovery-pinned request must stay on its account: no replay.
        if (!pinned && retryCount < maxRetries
            && (hasUsable(ctx.tried429) || hasCapped(ctx.tried429))) {
          console.log(`[TeamClaude] 429 credits_required for ${ctx.model} on "${account.name}" — marked, switching account`);
          releaseHeld();
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
        console.log(`[TeamClaude] 429 credits_required for ${ctx.model} on "${account.name}" — no other account serves it, passing it through`);
        sendSaved429(res, ctx);
        return;
      }

      // A 429 while a window is inside the release margin counts as that window
      // being spent. A window already over the threshold explains the 429, so
      // the latch leaves the others alone. The pin is what isExhausted /
      // isModelExhausted read below; an account far from its limit is unchanged.
      accountManager.latchNearQuota(account, ctx.model);

      // A model-scoped exhaustion must only exclude this account for that model.
      // Globally throttling it would unnecessarily remove healthy Sonnet/Haiku
      // capacity for up to five minutes.
      if (accountManager.isModelExhausted(account, ctx.model)) {
        ctx.tried429.add(account);
        console.log(`[TeamClaude] 429 (model quota exhausted) on "${account.name}" — switching for ${ctx.model}`);
        if (!res.destroyed
            && (hasUsable(ctx.tried429) || hasCapped(ctx.tried429))) {
          releaseHeld();
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
        releaseHeld();
        // Every account is out of quota for THIS model tier. Before waiting on
        // a (possibly days-away) weekly reset or surfacing a 429, walk the
        // configured fallback chain — a rewrite to a still-served model keeps
        // the client's turn alive.
        {
          const fallback = nextModelFallback(ctx, req, body);
          if (fallback && !res.destroyed) {
            logModelFallback(ctx, fallback, `fleet exhausted for ${ctx.model}`);
            ctx.model = fallback.model;
            ctx.tried429.clear();
            ctx.tried5xx.clear();
            return forwardRequest(req, res, fallback.body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
          }
        }
        // Continuity polls: each pass sleeps at most continuityMaxSleepMs and
        // retries. That is right for a 5h window, which really does clear while
        // we wait. A model-tier window is WEEKLY, so with no fallback configured
        // (the default `modelFallbacks: {}`) the same pass repeats until the week
        // rolls over: the client hangs for days and every sleep burns one real
        // upstream 429. Bound the polling; once the budget is spent the client
        // gets its 429 and can back off far more cheaply than we can.
        const deadlineMode = ctx.continuity.maxWaitMs > 0;
        const legacyWaitOpen = !deadlineMode
          && (ctx.modelWaitPasses || 0) < MODEL_EXHAUST_WAIT_PASSES;
        if (ctx.continuity.enabled && !res.destroyed && (deadlineMode || legacyWaitOpen)) {
          if (!deadlineMode) ctx.modelWaitPasses = (ctx.modelWaitPasses || 0) + 1;
          const wait = computeRetryAfter(
            accountManager.getStatus().accounts,
            accountManager.switchThreshold,
            ctx.model,
          );
          const deadlineAt = deadlineMode ? startContinuityDeadline(ctx) : null;
          const waited = await ctx.continuity.waitFor(wait, ctx.abortSignal, deadlineAt);
          if (ctx.abortSignal?.aborted || res.destroyed) return;
          if (!waited) {
            sendSaved429(res, ctx);
            return;
          }
          ctx.tried429.clear();
          return forwardRequest(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
        }
        ctx.status = 429;
        if (!res.headersSent) {
          res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': String(retryAfter) });
          res.end(JSON.stringify({
            type: 'error',
            error: { type: 'rate_limit_error', message: `Model quota exhausted (retry in ${retryAfter}s).` },
          }));
        }
        return;
      }

      if (accountManager.isExhausted(account)) {
        // Account policy: redeem a reset credit on THIS account and retry it
        // here, before throttling/switching. (The fleet policy waits for the
        // acquisition dead end instead, so rotation to a healthy account wins.)
        // Once per account per request and only while the request's single
        // redemption pass is unspent (a fleet pass earlier in this request
        // already used it). The retry does NOT count toward maxRetries so a
        // second 429 still reaches the normal throttle → dead end →
        // Codex-native fail-fast body (never the legacy backstop).
        if (ctx.resetCredits?.policy === 'account' && !res.destroyed
            && ctx.resetCreditAttempts < 1
            && !ctx.resetCreditRetried.has(account)) {
          const attempt = await ctx.resetCredits.account(account, '429-exhausted', ctx.model);
          // Any outcome that may have spent a credit (reset, reset with no
          // windows, timeout/5xx) IS the request's single pass: the dead end
          // that follows must fail fast, not walk the pool spending again.
          if (attempt.kind !== 'no-spend') ctx.resetCreditAttempts = Math.max(ctx.resetCreditAttempts, 1);
          if (attempt.reset) {
            ctx.resetCreditRetried.add(account);
            if (res.destroyed) return;
            if (logDir) {
              appendLogSection(`=== RESPONSE 429 — account quota exhausted, reset credit redeemed, retrying same account ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
              flushRequestLog(logDir, reqId, logSections, hooks);
            }
            releaseHeld();
            return forwardRequest(req, res, body, accountManager, upstream, retryCount, hooks, reqId, ctx, logDir);
          }
        }
        // (a) Account-level exhaustion: throttle this account (so
        // getActiveAccount skips it until it resets) and immediately
        // re-dispatch to another available account — never sleep holding the
        // client. When every account is throttled, getActiveAccount returns
        // null and the client gets a 429 to back off on its own.
        console.log(`[TeamClaude] 429 (quota exhausted) on "${account.name}" — throttling ${retryAfter}s, switching accounts`);
        accountManager.markRateLimited(account, retryAfter);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — account quota exhausted, throttled ${retryAfter}s, switching ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        if (res.destroyed) return;

        // Safety backstop: each retry throttles a distinct account, so
        // getActiveAccount returns null before this can fire. Cap anyway —
        // EXCEPT, exactly once per request, when it still holds an unspent
        // reset-credit pass: retryCount is shared with non-throttling hops
        // (5xx/auth/stale failovers), so under a 5xx burst it can hit the cap
        // on the very 429 that empties the pool. That single extra recursion
        // reaches the acquisition dead end, where the redemption (or the
        // Codex-native fail-fast body) is decided; the one-shot flag keeps a
        // pathological stale-429 loop from bypassing the cap forever.
        const yieldToPass = ctx.resetCredits && ctx.resetCreditAttempts < 1 && !ctx.resetCreditBackstopYielded;
        if (retryCount >= maxRetries && yieldToPass) {
          ctx.resetCreditBackstopYielded = true;
          console.log(`[TeamCodex] Retry cap reached on "${account.name}" with an unspent reset-credit pass — yielding once to the acquisition dead end`);
        }
        if (retryCount >= maxRetries && !yieldToPass) {
          ctx.status = 429;
          const ra = computeRetryAfter(accountManager.getStatus().accounts, accountManager.switchThreshold, ctx.model);
          if (!res.headersSent) {
            res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': String(ra) });
            res.end(JSON.stringify({
              type: 'error',
              error: { type: 'rate_limit_error', message: `All accounts throttled. Retry in ${ra}s.` },
            }));
          }
          return;
        }
        releaseHeld(); // throttled this account; switch to another
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }

      // (b) Non-exhaustion 429: usually an account-level request-rate /
      // concurrency limit (the account still has token quota, but is being hit
      // too fast) — or a transient / global limit. Try ANOTHER account for THIS
      // request (per-request exclusion via ctx.tried429) so concurrent overflow
      // spreads to an idle account instead of failing. Crucially we do NOT
      // throttle the account: throttling on a request-global 429 would poison
      // the fleet for unrelated requests. The configured failover budget bounds
      // this replay before continuity handling or passthrough; no account
      // state is mutated either way. A complete 429 rejection is replayable
      // even for POST because upstream completed the rejection.
      ctx.tried429.add(account);
      const failoverLimit = ctx.continuity.rateLimitFailovers;
      if (!res.destroyed && retryCount < maxRetries && ctx.tried429.size <= failoverLimit
          && (hasUsable(ctx.tried429) || hasCapped(ctx.tried429))) {
        console.log(`[TeamClaude] 429 (rate/transient) on "${account.name}" — switching account for this request`);
        if (logDir) {
          appendLogSection(`=== RESPONSE 429 — rate/transient, switching account (not throttled) ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        releaseHeld(); // free this account's slot before trying another
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }

      const maxOverload = Math.max(0, envInt('TEAMCLAUDE_OVERLOAD_RETRIES', 6));
      const deadlineMode = ctx.continuity.enabled && ctx.continuity.maxWaitMs > 0;
      const deadlineAt = deadlineMode ? startContinuityDeadline(ctx) : null;
      const deadlineOpen = deadlineMode && Date.now() < deadlineAt;
      const legacyRetryOpen = !deadlineMode && ctx.overloadRetries < maxOverload;
      // A BYOK 429 must not open the process-global cooldown: that variable is
      // shared with every Claude Code session, so one third-party client's
      // headerless 429 would stall the whole fleet. BYOK falls straight through
      // to the pass-through 429 below and lets its own client back off.
      if (ctx.continuity.enabled && ctx.byok !== true
          && !res.destroyed && (deadlineOpen || legacyRetryOpen)) {
        const backoffBase = Math.max(50, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS', 1000));
        const backoffCap = Math.max(backoffBase, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS', 10000));
        const exponentialBackoff = Math.min(
          backoffBase * 2 ** Math.min(ctx.overloadRetries, 30),
          backoffCap,
        );
        const waitMs = Math.max(retryAfter * 1000, exponentialBackoff);
        ctx.overloadRetries += 1;
        const retryBudget = deadlineMode
          ? `${Math.max(0, deadlineAt - Date.now())}ms remaining`
          : `${ctx.overloadRetries}/${maxOverload}`;
        console.log(`[TeamClaude] 429 (global) on "${account.name}" — cooling down internally (${retryBudget})`);
        releaseHeld();
        ctx.continuity.deferMs(waitMs);
        const waited = await ctx.continuity.waitGlobal(ctx.abortSignal, ctx);
        if (ctx.abortSignal?.aborted || res.destroyed) return;
        if (waited) {
          ctx.tried429.clear();
          ctx.tried5xx.clear();
          return forwardRequest(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
        }
      }

      console.log(`[TeamClaude] 429 (global) on "${account.name}" — failover budget exhausted, passing through`);
      ctx.status = 429;
      if (logDir) {
        appendLogSection(`=== RESPONSE 429 — global, passed through after exhausting failover budget ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (sendSaved429(res, ctx)) return;
      if (res.destroyed) return;
      if (!res.headersSent) {
        res.writeHead(429, { 'Content-Type': 'application/json', 'retry-after': String(retryAfter) });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'rate_limit_error', message: `Upstream rate limited (retry in ${retryAfter}s).` },
        }));
      }
      return;
    }

    // Handle retryable upstream 5xx (notably 529 "Overloaded" — Anthropic is over
    // capacity). Unlike a 429, a 529 is NOT account-specific: every account hits
    // the same overloaded upstream. Surfacing it fails the client's turn, so:
    //   (1) fail this request over to another account (cheap; for 500/502/503/504 a
    //       different account/region is occasionally healthier), then
    //   (2) once every account has 5xx'd for this request, wait a bounded
    //       exponential backoff and retry the whole fleet — the client transparently
    //       gets the eventual success instead of an error.
    // Outside continuity mode the configured backoff budget bounds the wait.
    // In continuity mode the client explicitly chose continuity over fail-fast:
    // keep the request inside the proxy until upstream recovers or the client
    // disconnects. No account state is mutated — a 529 is upstream overload,
    // not a bad account.
    if (RETRYABLE_STATUS.has(upstreamRes.status)) {
      const code = upstreamRes.status;
      // A structured capacity rejection is safe to retry; generic 5xx is not.
      // Upstream may omit content-type; Codex itself classifies by parsing the body.
      if (ctx.provider === 'codex' && code === 503 && method === 'POST'
          && isCodexResponsesPath(req.url) && (!contentType || contentType.includes('application/json'))) {
        const rejectedBody = await readBodyBounded(upstreamRes.body, ctx.maxResponseBytes,
          ctx.reserveResponseBytes, ctx.releaseReservedResponseBytes);
        let rejected;
        try { rejected = JSON.parse(rejectedBody?.toString()); } catch { /* Not a capacity rejection. */ }
        if (isOverloadCode(rejected?.error?.code)) {
          if (await retryCapacity()) return;
          ctx.status = code;
          if (!res.destroyed && !res.headersSent) {
            res.writeHead(code, { 'content-type': 'application/json',
              ...(upstreamRes.headers.has('retry-after') ? { 'retry-after': upstreamRes.headers.get('retry-after') } : {}),
            });
            res.end(rejectedBody);
          }
          return;
        }
      } else {
        await upstreamRes.body?.cancel();
      }

      // A 5xx only proves the response failed, not that the upstream skipped
      // the request. Replaying a POST here can duplicate inference, tool side
      // effects, and billing. Complete 503/507 responses are still ambiguous:
      // the provider may have accepted the request before the error surfaced.
      // Only exact-session TUI continuation may recover an unsafe POST.
      if (!replaySafe) {
        console.log(`[TeamClaude] ${code} after ${method} dispatch on "${account.name}" — passing through without replay`);
        ctx.status = code;
        if (logDir) {
          appendLogSection(`=== RESPONSE ${code} — unsafe request was not replayed ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        if (!res.destroyed && !res.headersSent) {
          const responseHeaders = codexRecoveryResponseHeaders(
            req,
            body,
            ctx,
            method,
            { 'Content-Type': 'application/json' },
          );
          res.writeHead(code, responseHeaders);
          res.end(JSON.stringify({
            type: 'error',
            error: {
              type: 'overloaded_error',
              message: `Upstream overloaded (HTTP ${code}). Request was not replayed.`,
            },
          }));
        }
        return;
      }

      const maxOverload = Math.max(0, envInt('TEAMCLAUDE_OVERLOAD_RETRIES', 6));
      const backoffBase = Math.max(50, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS', 1000));
      const backoffCap = Math.max(backoffBase, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS', 10000));

      // (1) Per-request failover to an account not yet 5xx'd (or 429'd) this
      // request.
      ctx.tried5xx.add(account);
      const exclude5xx = new Set([...ctx.tried429, ...ctx.tried5xx]);
      if (!res.destroyed && retryCount < maxRetries
          && (hasUsable(exclude5xx) || hasCapped(exclude5xx))) {
        console.log(`[TeamClaude] ${code} on "${account.name}" — switching account for this request`);
        if (logDir) {
          appendLogSection(`=== RESPONSE ${code} — transient upstream 5xx, switching account ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        releaseHeld(); // free this account's slot before trying another
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }

      // (2) Every account 5xx'd for this request → upstream overload. Back off and
      // retry the whole fleet so the client transparently rides out the blip.
      const overloadRetryOpen = ctx.overloadRetries < maxOverload;
      if (!res.destroyed && overloadRetryOpen) {
        const retryAfterMs = parseRetryAfterMs(upstreamRes.headers.get('retry-after'));
        const backoffMs = Math.min(
          backoffBase * 2 ** Math.min(ctx.overloadRetries, 30),
          backoffCap,
        );
        const waitMs = Math.max(retryAfterMs, backoffMs);
        ctx.overloadRetries += 1;
        const retryBudget = `${ctx.overloadRetries}/${maxOverload}`;
        console.log(`[TeamClaude] ${code} on every account — upstream overloaded, backing off ${waitMs}ms (retry ${ctx.overloadRetries}, ${retryBudget})`);
        if (logDir) {
          appendLogSection(`=== RESPONSE ${code} — all accounts overloaded, backoff ${waitMs}ms (retry ${ctx.overloadRetries}, ${retryBudget}) ===`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        await sleepOrAbort(waitMs, ctx.abortSignal);
        if (res.destroyed || ctx.abortSignal?.aborted) return;
        ctx.tried5xx.clear();
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
      }

      // (3) Backoff budget spent — surface the 5xx rather than hold the client forever.
      console.log(`[TeamClaude] ${code} on "${account.name}" — overload persisted after ${ctx.overloadRetries} backoffs, passing through`);
      ctx.status = code;
      if (logDir) {
        appendLogSection(`=== RESPONSE ${code} — overload persisted after ${ctx.overloadRetries} backoffs, passed through ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (res.destroyed) return;
      if (!res.headersSent) {
        res.writeHead(code, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'overloaded_error', message: `Upstream overloaded (HTTP ${code}). Retried ${ctx.overloadRetries}x.` },
        }));
      }
      return;
    }

    // Log response headers
    if (logDir) {
      appendLogSection(`=== RESPONSE ${upstreamRes.status} ===\n${formatHeaders(upstreamRes.headers, metadataOnlyLog)}`);
    }

    ctx.status = upstreamRes.status;

    if (ctx.provider === 'codex' && upstreamRes.status >= 200 && upstreamRes.status < 300) {
      accountManager.clearModelUnsupported(account, ctx.model);
    }

    // A 2xx on this account is live upstream proof its subscription serves
    // again — clear the persistent lapse flag (memory + config). Guarded on
    // the flag so the common path never touches account or config state.
    if (account.subscriptionDisabled && upstreamRes.status >= 200 && upstreamRes.status < 300) {
      console.log(`[TeamClaude] 2xx on "${account.name}" — clearing subscription-disabled flag`);
      accountManager.setSubscriptionDisabled(account, false);
    }

    const responseHeaders = {};
    const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.get('connection'));
    for (const [key, value] of upstreamRes.headers.entries()) {
      if (HOP_BY_HOP_HEADERS.has(key) || responseConnectionHeaders.has(key)) continue;
      if (key === CODEX_RECOVERY_SESSION_HEADER) continue;
      if (ctx.provider !== 'codex'
          && (key === 'content-encoding' || key === 'content-length')) continue;
      responseHeaders[key] = value;
    }

    // Same predicate the supervisor relay uses (index.js). These two must agree:
    // the supervisor only frames what the worker framed, so a local copy that
    // drifts would silently break recovery on whatever the two classify differently.
    if (isStreaming && upstreamRes.body) {
      const parseStreamUsage = ctx.provider !== 'codex'
        || !String(upstreamRes.headers.get('content-encoding') || '')
          .split(',')
          .some(encoding => encoding.trim() && encoding.trim().toLowerCase() !== 'identity');
      const streamLog = logDir && !metadataOnlyLog
        ? {
            chunks: [],
            bytes: 0,
            truncated: false,
            maxBytes: ctx.maxResponseBytes,
            reserveBytes: ctx.reserveAuxiliaryResponseBytes,
            releaseBytes: ctx.releaseAuxiliaryResponseBytes,
          }
        : null;
      // With recovery on, response headers are DEFERRED until the first whole
      // SSE frame arrives: an upstream that dies before producing anything
      // leaves the client response untouched and fully replayable on another
      // account — a transparent failover beats asking the client to retry.
      const ensureHeaders = () => {
        if (!res.headersSent) res.writeHead(upstreamRes.status, responseHeaders);
      };
      const capacityAlternative = hasUsable(new Set([...ctx.triedCapacity, account]))
        || hasCapped(new Set([...ctx.triedCapacity, account]));
      const capacityProbe = ctx.provider === 'codex' && method === 'POST'
        && isCodexResponsesPath(req.url) && parseStreamUsage && retryCount < maxRetries
        && capacityAlternative;
      if (!ctx.streamRecovery && !capacityProbe) ensureHeaders(); // legacy: headers first
      const outcome = await streamResponse(
        upstreamRes.body,
        res,
        account,
        accountManager,
        streamLog,
        ctx.streamRecovery,
        ctx.streamRecovery && ctx.continuity.enabled,
        ensureHeaders,
        ctx.maxResponseBytes,
        ctx.streamIdleTimeoutMs,
        ctx.streamTotalTimeoutMs,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
        ctx.reserveAuxiliaryResponseBytes,
        ctx.releaseAuxiliaryResponseBytes,
        parseStreamUsage,
        upstreamRes.headers.get('content-encoding'),
        capacityProbe,
        capacityProbeBudget(body.length),
      );
      if (outcome.capacityLate) {
        noteCapacityRejection(account, ctx.model);
        // Say why this rejection could not be replayed, so a repeat is diagnosable
        // from the proxy log alone.
        const why = capacityProbe
          ? `probe released by ${outcome.capacityProbePassedOn || outcome.capacityProbeAbandoned || 'unknown frame'}`
          : `probe off: ${!parseStreamUsage ? 'encoded stream'
            : retryCount >= maxRetries ? 'retry budget spent'
              : !capacityAlternative ? 'no alternative account' : 'not a Responses POST'}`;
        console.log(`[TeamCodex] Model capacity rejected mid-stream on "${account.name}" (${why}) — steering ${ctx.model} away from it for ${CAPACITY_COOLDOWN_MS / 1000}s`);
      }
      if (outcome.capacityRejected) {
        if (await retryCapacity()) return;
        ensureHeaders();
        res.end(outcome.capacityBody);
        return;
      }
      if (capacityProbe && outcome.completed && !res.headersSent && !res.destroyed) {
        ensureHeaders();
        res.end();
      }
      if (outcome.limitExceeded && !res.headersSent && !res.destroyed) {
        ctx.status = 502;
        res.writeHead(502, codexRecoveryResponseHeaders(
          req,
          body,
          ctx,
          method,
          { 'Content-Type': 'application/json' },
        ));
        res.end(JSON.stringify({
          type: 'error',
          error: {
            type: 'proxy_error',
            message: outcome.limitReason === 'buffer-budget'
              ? 'Proxy response buffer is full (shared by every in-flight response); please retry.'
              : `Upstream stream exceeded the ${ctx.maxResponseBytes}-byte response limit.`,
          },
        }));
        return;
      }
      if (outcome.preStreamFailure && !res.headersSent && !res.destroyed) {
        // Nothing reached the client, but upstream may already have accepted
        // the request. Only replay-safe methods can move to another account;
        // an unsafe POST is surfaced as a retryable error for the client to
        // decide, avoiding a hidden duplicate execution inside the proxy.
        if (!replaySafe) {
          console.log(`[TeamClaude] Upstream stream ${outcome.preStreamFailure} after ${method} dispatch on "${account.name}" — not replaying`);
          if (logDir) {
            appendLogSection(`=== STREAM ${outcome.preStreamFailure} — unsafe request was not replayed ===`);
            flushRequestLog(logDir, reqId, logSections, hooks);
          }
          ctx.status = 529;
          res.writeHead(529, codexRecoveryResponseHeaders(
            req,
            body,
            ctx,
            method,
            { 'Content-Type': 'application/json', 'retry-after': '5' },
          ));
          res.end(JSON.stringify({
            type: 'error',
            error: {
              type: 'overloaded_error',
              message: 'Upstream stream failed after dispatch. Request was not replayed; please retry.',
            },
          }));
          return;
        }

        console.log(`[TeamClaude] Upstream stream ${outcome.preStreamFailure} before any data on "${account.name}" — replaying on another account`);
        if (logDir) {
          appendLogSection(`=== STREAM ${outcome.preStreamFailure} before any data — replaying ===`);
          flushRequestLog(logDir, reqId, logSections, hooks);
        }
        ctx.tried5xx.add(account);
        const excludeStream = new Set([...ctx.tried429, ...ctx.tried5xx]);
        if (retryCount < maxRetries
            && (hasUsable(excludeStream) || hasCapped(excludeStream))) {
          releaseHeld();
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
        const maxOverload = Math.max(0, envInt('TEAMCLAUDE_OVERLOAD_RETRIES', 6));
        if (ctx.continuity.enabled && ctx.overloadRetries < maxOverload) {
          const backoffBase = Math.max(50, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS', 1000));
          const backoffCap = Math.max(backoffBase, envInt('TEAMCLAUDE_OVERLOAD_BACKOFF_CAP_MS', 10000));
          const waitMs = Math.min(
            backoffBase * 2 ** Math.min(ctx.overloadRetries, 30),
            backoffCap,
          );
          ctx.overloadRetries += 1;
          console.log(`[TeamClaude] Upstream stream failed on every account — backing off ${waitMs}ms (retry ${ctx.overloadRetries}/${maxOverload})`);
          releaseHeld();
          await sleepOrAbort(waitMs, ctx.abortSignal);
          if (res.destroyed || ctx.abortSignal?.aborted) return;
          ctx.tried5xx.clear();
          return forwardRequest(req, res, body, accountManager, upstream, 0, hooks, reqId, ctx, logDir);
        }
        ctx.status = 529;
        res.writeHead(529, { 'Content-Type': 'application/json', 'retry-after': '5' });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'overloaded_error', message: 'Upstream stream failed before any data. Please retry.' },
        }));
        return;
      }
      if (outcome.injected) {
        // NOT an account failure: the response was already partially delivered,
        // so the only recovery that helps is the CLIENT retrying — which the
        // injected error event triggers. No account state is mutated.
        console.log(`[TeamClaude] Upstream stream ${outcome.reason} on "${account.name}" — appended retryable error event for client-side retry`);
      }
      if (ctx.provider === 'codex' && isCodexInferenceRequest(req)
          && upstreamRes.status >= 200 && upstreamRes.status < 300
          && outcome.responseCompleted) {
        if (markCapacityRecovered(account, ctx.model, dispatchedAt)) {
          console.log(`[TeamCodex] "${account.name}" is serving ${ctx.model} again — capacity recovered`);
        }
        accountManager.markAccountSuccess(account);
        await accountManager.waitForAccountFlag(account).catch(err => {
          console.error(`[TeamClaude] Failed to persist subscription recovery for "${account.name}": ${err.message}`);
        });
      }
      if (streamLog) {
        const truncation = streamLog.truncated
          ? `\n[stream log truncated at ${streamLog.maxBytes} bytes]`
          : '';
        const heading = `=== RESPONSE BODY (streamed${outcome.injected ? `; ${outcome.reason} → injected retryable error event` : ''}) ===`;
        await writeStreamRequestLog(logDir, reqId, logSections, heading, streamLog, truncation, hooks);
        streamLog.releaseBytes(streamLog.bytes);
        streamLog.bytes = 0;
        streamLog.chunks.length = 0;
      } else if (logDir) {
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
    } else {
      // Buffer non-SSE bodies before sending headers so replay-safe methods can
      // recover from body-read failures and oversized upstream responses can be
      // rejected cleanly without exposing partial attacker-controlled bytes.
      const buf = await readBodyBounded(
        upstreamRes.body,
        ctx.maxResponseBytes,
        ctx.reserveResponseBytes,
        ctx.releaseReservedResponseBytes,
      );
      if (buf === null) {
        ctx.status = 502;
        res.writeHead(502, codexRecoveryResponseHeaders(
          req,
          body,
          ctx,
          method,
          { 'Content-Type': 'application/json' },
        ));
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'proxy_error', message: 'Upstream response exceeded the proxy limit.' },
        }));
        return;
      }
      let responseCompleted = false;
      if (ctx.provider === 'codex' && upstreamRes.headers.get('content-encoding')) {
        if (ctx.reserveAuxiliaryResponseBytes(CODEX_ERROR_INSPECTION_MAX_BYTES)) {
          try {
            const inspectionBody = decodeBodyForInspection(
              buf,
              upstreamRes.headers.get('content-encoding'),
              CODEX_ERROR_INSPECTION_MAX_BYTES,
            );
            if (inspectionBody != null) {
              extractUsageFromBody(inspectionBody, account, accountManager);
              responseCompleted = isCompletedCodexResponse(inspectionBody);
            }
          } finally {
            ctx.releaseAuxiliaryResponseBytes(CODEX_ERROR_INSPECTION_MAX_BYTES);
          }
        }
      } else {
        extractUsageFromBody(buf, account, accountManager);
        responseCompleted = isCompletedCodexResponse(buf);
      }
      if (ctx.provider === 'codex' && isCodexInferenceRequest(req)
          && upstreamRes.status >= 200 && upstreamRes.status < 300
          && responseCompleted) {
        accountManager.markAccountSuccess(account);
        await accountManager.waitForAccountFlag(account).catch(err => {
          console.error(`[TeamClaude] Failed to persist subscription recovery for "${account.name}": ${err.message}`);
        });
      }
      if (logDir && !metadataOnlyLog) {
        appendLogSection(formatLogBody('=== RESPONSE BODY', buf));
        flushRequestLog(logDir, reqId, logSections, hooks);
      } else if (logDir) {
        flushRequestLog(logDir, reqId, logSections, hooks);
      }
      if (!res.headersSent) res.writeHead(upstreamRes.status, responseHeaders);
      res.end(buf.length ? buf : undefined);
    }
  } catch (err) {
    if (upstreamDeadline.timedOut && !res.destroyed) {
      if (continuityBoundedTimeout && replaySafe && sendSaved429(res, ctx)) return;
      console.error(`[TeamClaude] Upstream response timed out on account "${account.name}"`);
      if (logDir) {
        appendLogSection('=== ERROR ===\nUpstream response timed out.');
        flushRequestLog(logDir, reqId, logSections, hooks);
      }

      ctx.tried5xx.add(account);
      if (!continuityBoundedTimeout && replaySafe && retryCount < maxRetries
          && (accountManager.anyUsable(ctx.tried5xx, ctx.model)
            || accountManager.anyCapped(ctx.tried5xx, ctx.model))) {
        console.log(`[TeamClaude] Response timeout on "${account.name}" — switching account for this request`);
        releaseHeld();
        return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
      }

      sendUpstreamTimeout(res, ctx, codexRecoveryResponseHeaders(
        req,
        body,
        ctx,
        method,
        { 'Content-Type': 'application/json' },
      ));
      return;
    }

    // Client disconnected → we aborted the upstream fetch (ctx.abortSignal). This
    // is not the account's fault: don't mark it 'error' or fail over (the client
    // is gone). Just unwind — the outer finally releases the slot / inFlightProxied.
    if (ctx.abortSignal?.aborted || err?.name === 'AbortError' || err?.code === 'ABORT_ERR' || res.destroyed) {
      if (!res.writableEnded) res.destroy();
      return;
    }

    const transportCode = err.cause?.code || err.code || err.name || 'unknown';
    console.error(`[TeamClaude] Upstream error (account "${account.name}", request ${reqId}, ${transportCode}):`, err.message);

    if (logDir) {
      appendLogSection(metadataOnlyLog
        ? '=== ERROR ===\nUpstream request failed.'
        : `=== ERROR ===\n${err.stack || err.message}`);
      flushRequestLog(logDir, reqId, logSections, hooks);
    }

    // Undici surfaces a connection that dies WHILE READING THE BODY differently
    // from one that dies at dispatch: `TypeError: terminated` with the socket
    // error as `cause` (code UND_ERR_SOCKET/ECONNRESET), not a top-level code.
    // Buffered non-SSE bodies also reach this path; the method gate below
    // decides whether transport recovery is safe without poisoning the account.
    const TRANSIENT_CODES = new Set([
      'ECONNRESET', 'ECONNREFUSED', 'ETIMEDOUT',
      'UND_ERR_CONNECT_TIMEOUT', 'UND_ERR_SOCKET',
    ]);
    const isTransient = err instanceof Error &&
      (err.message.includes('fetch failed') ||
        err.message.includes('terminated') ||
        TRANSIENT_CODES.has(err.code) ||
        TRANSIENT_CODES.has(err.cause?.code));

    // Transient network errors are ambiguous once dispatch starts: upstream may
    // have accepted an unsafe request even when no response reached us. Keep
    // account-local failover for replay-safe methods only. A network blip does
    // not poison the account; exclusion remains per-request via tried5xx.
    if (isTransient) {
      if (replaySafe && !res.headersSent && !res.destroyed && retryCount < maxRetries) {
        ctx.tried5xx.add(account);
        if (accountManager.anyUsable(ctx.tried5xx, ctx.model)
          || accountManager.anyCapped(ctx.tried5xx, ctx.model)) {
          console.log(`[TeamClaude] Network error on "${account.name}" — switching account for this request`);
          releaseHeld();
          return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
        }
      }
      if (!replaySafe && !res.headersSent && !res.destroyed) {
        ctx.status = 502;
        const responseHeaders = codexRecoveryResponseHeaders(
          req,
          body,
          ctx,
          method,
          { 'Content-Type': 'application/json' },
        );
        res.writeHead(502, responseHeaders);
        res.end(JSON.stringify({
          type: 'error',
          error: {
            type: 'proxy_error',
            message: 'Upstream connection failed after dispatch. Request was not replayed.',
          },
        }));
      } else if (!res.writableEnded) {
        // Legacy/codex mid-stream: only destroy a genuinely unfinished
        // response; destroying after streamResponse ended it can discard tail.
        res.destroy();
      }
      return;
    }

    // fetch refuses to build a request from a URL that does not parse or that
    // carries credentials. That URL is the upstream setting plus the request
    // target, the same for every account, so it is never the account's fault:
    // parking it (and failing over to park the next) would empty the pool.
    if (!isBuildableUpstreamUrl(upstreamUrl)) {
      ctx.status = isOriginFormTarget(req.url) ? 502 : 400;
      if (!res.headersSent) {
        res.writeHead(ctx.status, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({
          type: 'error',
          error: ctx.status === 400
            ? { type: 'invalid_request_error', message: 'The request target cannot be forwarded upstream.' }
            : { type: 'proxy_error', message: 'The upstream URL setting cannot be used for this request.' },
        }));
      } else if (!res.writableEnded) {
        res.destroy();
      }
      return;
    }

    if (replaySafe && retryCount < maxRetries && !res.headersSent) {
      // Preserve a prior refresh-failure label, but label a new request-path
      // send failure so a later token rotation cannot blindly revive it.
      if (account.status !== 'error') {
        account._errorFromRefresh = false;
        account.errorReason = 'send-failed';
      }
      account.status = 'error';
      account.errorReason = 'send-failed';
      releaseHeld(); // this account errored; fail over to another
      return forwardRequest(req, res, body, accountManager, upstream, retryCount + 1, hooks, reqId, ctx, logDir);
    }
    ctx.status = 502;

    if (!res.headersSent) {
      res.writeHead(502, codexRecoveryResponseHeaders(
        req,
        body,
        ctx,
        method,
        { 'Content-Type': 'application/json' },
      ));
      res.end(JSON.stringify({
        type: 'error',
        error: { type: 'proxy_error', message: `Upstream error: ${err.message}` },
      }));
    }
  } finally {
    upstreamDeadline.dispose();
    if (!logSections.flushing) logSections.release();
  }
}

/**
 * Stream an SSE response to the client, parsing usage data along the way.
 *
 * With `recover` (anthropic mode, `config.streamRecovery !== false`) the stream
 * is parsed one WHOLE SSE event at a time (SseFramer). With `transactional`
 * (continuity mode) no event is exposed until a terminal event arrives; an
 * abnormal attempt is discarded and returned without leaking partial output.
 * The caller may replay only a replay-safe method; unsafe requests are surfaced
 * for the client to decide. Outside continuity mode, an abnormal end keeps the
 * legacy recovery contract: append a synthetic retryable `overloaded_error`
 * event and let the client retry.
 *
 * With recovery, `ensureHeaders` defers the client's response headers until the
 * first whole frame is forwarded; a failure BEFORE that point returns
 * { preStreamFailure } with the response untouched, so the caller can either
 * replay a safe method or surface an unsafe request without partial output.
 *
 * Returns { injected, reason, preStreamFailure }.
 */
async function streamResponse(
  webStream,
  res,
  account,
  accountManager,
  streamLog,
  recover = false,
  transactional = false,
  ensureHeaders = null,
  transactionMaxBytes = DEFAULT_MAX_RESPONSE_BYTES,
  streamIdleTimeoutMs = DEFAULT_STREAM_IDLE_TIMEOUT_MS,
  streamTotalTimeoutMs = null,
  reserveResponseBytes = () => true,
  releaseReservedResponseBytes = () => {},
  reserveAuxiliaryResponseBytes = () => true,
  releaseAuxiliaryResponseBytes = () => {},
  parseUsage = true,
  contentEncoding = null,
  capacityProbe = false,
  capacityProbeMaxBytes = CAPACITY_PROBE_DEFAULT_MAX_BYTES,
) {
  const reader = webStream.getReader();
  let capacityPrefix = EMPTY_BYTES;
  let capacityScanned = 0; // frame-aligned byte offset already classified
  // Incremental: only frames completed since the last chunk are parsed, so a
  // multi-MiB hold (large instructions/tools echo) stays linear.
  // Never hold or retry any response containing model output/tool events.
  // The overload check runs before anything else: a rejection is a rejection
  // even when its frame also reports usage. Unknown bookkeeping events keep the
  // hold (nothing was relayed yet); capacityProbeMaxBytes bounds how long that lasts.
  const passProbe = reason => { outcome.capacityProbePassedOn = reason; return 'pass'; };
  const classifyPrefix = bytes => {
    const text = bytes.subarray(capacityScanned).toString('utf8');
    const frames = text.split(/\r?\n\r?\n/);
    const partial = frames.pop(); // A partial last frame is not evidence of rejection.
    // Everything before the partial frame ends at an ASCII boundary, so its
    // UTF-8 byte length is exact even when the chunk split a multi-byte char.
    capacityScanned += Buffer.byteLength(text.slice(0, text.length - partial.length), 'utf8');
    for (const frame of frames) {
      const data = frame.split(/\r?\n/).filter(line => line.startsWith('data:'))
        .map(line => line.slice(5).trimStart()).join('\n');
      if (!data) continue;
      let event;
      try { event = JSON.parse(data); } catch { return passProbe('unparsable frame'); }
      if (!event || typeof event !== 'object') return passProbe('non-object frame');
      if (isOverloadEvent(event)) return 'capacity';
      const type = typeof event.type === 'string' ? event.type : '';
      if (isCapacityTerminalEvent(type)) return passProbe(type);
      const response = event.response;
      if (response?.output?.length || response?.usage?.output_tokens > 0) return passProbe(`${type || 'event'} with output`);
      if (isCapacityStructuralEvent(type, event)) continue;
      if (isCapacityOutputEvent(type)) return passProbe(type);
      continue; // unknown bookkeeping event — no output yet, keep holding
    }
    return 'wait';
  };
  // Usage-parsing side buffer, kept as RAW BYTES and split on the SSE event
  // boundary as bytes ("\n\n" is ASCII, so the split can never land inside a
  // multi-byte UTF-8 sequence). Reservations are in raw bytes too, so the
  // ledger below stays exact. Decoding text first (TextDecoder in streaming
  // mode) retained partial characters inside the decoder, made the re-encoded
  // retained length disagree with the bytes reserved, and threw
  // "Auxiliary response buffer reservation underflow" on the next flush —
  // which left the client response open forever (2026-09-08 incident).
  let sseBuffer = EMPTY_BYTES;
  let sseBufferBytes = 0;
  let usageBufferDisabled = !parseUsage;
  const framer = recover && parseUsage
    ? new SseFramer({
        reserveBytes: reserveAuxiliaryResponseBytes,
        releaseBytes: releaseAuxiliaryResponseBytes,
    })
    : null;
  // Without a relay framer (Codex, recovery off) this observer only tracks the
  // terminal event, but its pending partial frame can grow to 4 MiB (a Codex
  // `response.created` echoes instructions/tools), so it sits on the shared
  // ledger like createEncodedSseObserver's framer. Out of budget it stops
  // observing; the relay itself is unaffected.
  const terminalObserver = framer || (parseUsage
    ? new SseFramer({
        reserveBytes: reserveAuxiliaryResponseBytes,
        releaseBytes: releaseAuxiliaryResponseBytes,
    })
    : null);
  const encodedTerminalObserver = parseUsage
    ? null
    : createEncodedSseObserver(
        contentEncoding,
        reserveAuxiliaryResponseBytes,
        releaseAuxiliaryResponseBytes,
      );
  const bufferedFrames = transactional ? [] : null;
  let bufferedBytes = 0;
  // Shared-budget bytes this attempt's staged frames hold. An attempt that is
  // discarded (never flushed) hands them back at once — otherwise every
  // continuity retry would keep its dead attempt in the ledger until the
  // client response ends, and a few retries of a large stream exhaust it.
  let stagedReservedBytes = 0;
  let spillFile = null;
  let spillPath = null;
  let spillUnlinked = false;
  let endedNormally = false;
  const streamDeadlineAt = Number.isFinite(streamTotalTimeoutMs)
    ? Date.now() + streamTotalTimeoutMs
    : Infinity;
  const outcome = {
    injected: false,
    reason: null,
    preStreamFailure: null,
    limitExceeded: false,
    // 'response-limit' (this request's maxResponseBytes) or 'buffer-budget'
    // (the proxy-wide response buffer is full) when limitExceeded is set.
    limitReason: null,
    completed: false,
    responseCompleted: false,
  };

  // Append a well-formed retryable error frame and end. Only called when every
  // byte written so far ended at an event boundary (the framer guarantees it),
  // so the client's SSE parser sees a clean error event, never half a payload.
  const endWithRetryableError = (reason) => {
    outcome.injected = true;
    outcome.reason = reason;
    res.end(sseErrorEvent(
      `TeamClaude: upstream stream ${reason}; the response is incomplete — please retry.`));
  };

  // Forward bytes + fold their text into logging/usage parsing. Returns
  // res.write()'s backpressure verdict.
  const forwardChunk = (bytes) => {
    ensureHeaders?.(); // first whole frame is ready — commit the deferred headers
    const ok = res.write(bytes);
    if (streamLog && !streamLog.truncated) {
      const remaining = streamLog.maxBytes - streamLog.bytes;
      const logged = bytes.length <= remaining ? bytes : bytes.subarray(0, remaining);
      if (logged.length > 0) {
        if (streamLog.reserveBytes(logged.length)) {
          streamLog.chunks.push(Buffer.from(logged));
          streamLog.bytes += logged.length;
        } else {
          streamLog.truncated = true;
        }
      }
      if (logged.length < bytes.length) streamLog.truncated = true;
    }
    if (!usageBufferDisabled) {
      if (!reserveAuxiliaryResponseBytes(bytes.length)) {
        releaseAuxiliaryResponseBytes(sseBufferBytes);
        sseBuffer = EMPTY_BYTES;
        sseBufferBytes = 0;
        usageBufferDisabled = true;
      } else {
        sseBufferBytes += bytes.length;
        const { events, rest } = splitSseEvents(sseBuffer, bytes);
        sseBuffer = rest; // keep incomplete event (raw bytes)
        const retainedBytes = sseBuffer.length;
        releaseAuxiliaryResponseBytes(sseBufferBytes - retainedBytes);
        sseBufferBytes = retainedBytes;
        // Usage parsing is best-effort: a "partial event" that grows this large is
        // a giant content delta or a CRLF-only stream — nothing parseSSEUsage could
        // read either way. Drop it instead of buffering without bound — that
        // event only: parsing resumes after it (a Codex `response.created` echo
        // can be MiBs, and the `response.completed` usage comes after it). The
        // dropped event's tail, up to the next boundary, starts mid-line, so
        // parseSSEUsage finds no `data: ` line of its own there.
        if (sseBuffer.length > 1_048_576) {
          releaseAuxiliaryResponseBytes(sseBufferBytes);
          sseBuffer = EMPTY_BYTES;
          sseBufferBytes = 0;
        }
        for (const event of events) {
          const text = event.toString('utf8');
          parseSSEUsage(text, account, accountManager);
          if (!outcome.capacityLate && isOverloadFrame(text)) outcome.capacityLate = true;
        }
      }
    }
    return ok;
  };

  const waitForDrain = async () => {
    if (res.destroyed || res.writableEnded) return false;
    return new Promise(resolve => {
      let timer = null;
      const settle = (drained) => {
        res.removeListener('drain', onDrain);
        res.removeListener('close', onClose);
        if (timer !== null) clearTimeout(timer);
        if (!drained && !res.destroyed) res.destroy();
        resolve(drained);
      };
      const onDrain = () => settle(true);
      const onClose = () => settle(false);
      res.once('drain', onDrain);
      res.once('close', onClose);
      const remainingTotalMs = Math.max(1, streamDeadlineAt - Date.now());
      timer = setTimeout(
        () => settle(false),
        Math.min(streamIdleTimeoutMs, remainingTotalMs),
      );
      timer.unref?.();
    });
  };

  const writeSpill = async (bytes) => {
    let offset = 0;
    while (offset < bytes.length) {
      const { bytesWritten } = await spillFile.write(
        bytes,
        offset,
        bytes.length - offset,
        null,
      );
      if (bytesWritten === 0) throw new Error('Unable to buffer upstream stream');
      offset += bytesWritten;
    }
  };

  const stageChunk = async (bytes, auxiliaryReservationBytes = 0) => {
    if (bufferedBytes + bytes.length > transactionMaxBytes) {
      outcome.limitExceeded = true;
      outcome.limitReason = 'response-limit';
      return false;
    }
    const reservationBytes = auxiliaryReservationBytes || bytes.length;
    if (!reserveResponseBytes(reservationBytes)) {
      outcome.limitExceeded = true;
      outcome.limitReason = 'buffer-budget';
      return false;
    }
    stagedReservedBytes += reservationBytes;
    if (auxiliaryReservationBytes > 0) {
      framer.releaseForwarded(auxiliaryReservationBytes, false);
      releaseAuxiliaryResponseBytes(auxiliaryReservationBytes);
    }
    if (!spillFile && bufferedBytes + bytes.length > TRANSACTION_MEMORY_BYTES) {
      spillPath = join(tmpdir(), `teamclaude-stream-${process.pid}-${randomUUID()}.tmp`);
      spillFile = await open(spillPath, 'wx+', 0o600);
      try {
        await unlink(spillPath);
        spillUnlinked = true;
      } catch {}
      for (const frame of bufferedFrames) await writeSpill(frame);
      bufferedFrames.length = 0;
    }
    if (spillFile) await writeSpill(bytes);
    else bufferedFrames.push(bytes);
    bufferedBytes += bytes.length;
    return true;
  };

  const relayChunk = async (bytes) => {
    if (transactional) {
      return stageChunk(bytes, framer?.forwardedReservationBytes || 0);
    }
    if (!forwardChunk(bytes) && !await waitForDrain()) return false;
    return !res.destroyed;
  };

  const flushTransaction = async () => {
    if (spillFile) {
      const chunk = Buffer.allocUnsafe(64 * 1024);
      let position = 0;
      while (position < bufferedBytes) {
        if (res.destroyed || res.writableEnded) return false;
        const { bytesRead } = await spillFile.read(
          chunk,
          0,
          Math.min(chunk.length, bufferedBytes - position),
          position,
        );
        if (bytesRead === 0) throw new Error('Unable to replay buffered upstream stream');
        position += bytesRead;
        if (!forwardChunk(chunk.subarray(0, bytesRead)) && !await waitForDrain()) return false;
      }
    } else {
      for (const bytes of bufferedFrames) {
        if (res.destroyed || res.writableEnded) return false;
        if (!forwardChunk(bytes) && !await waitForDrain()) return false;
      }
    }
    return !res.destroyed;
  };

  try {
    while (true) {
      let step;
      try {
        const remainingTotalMs = streamDeadlineAt - Date.now();
        const totalDeadlineIsSooner = remainingTotalMs <= streamIdleTimeoutMs;
        step = await raceTimeout(
          reader.read(),
          Math.max(1, Math.min(streamIdleTimeoutMs, remainingTotalMs)),
          totalDeadlineIsSooner
            ? `Upstream SSE total timeout after ${streamTotalTimeoutMs}ms`
            : `Upstream SSE idle timeout after ${streamIdleTimeoutMs}ms`,
        );
      } catch (err) {
        // Upstream died mid-stream.
        if (framer && !res.destroyed && !res.writableEnded) {
          const detail = err?.cause?.code || err?.code || err?.name || 'network error';
          if (transactional) {
            if (!framer.sawTerminal) {
              // No semantic bytes from this attempt reached the client. Discard
              // every staged frame and let the caller apply the method-safety gate.
              outcome.preStreamFailure = `errored (${detail})`;
              return outcome;
            }
            // The terminal event is staged: the answer is complete, only the
            // transport's own end was lost. Flush it below like a clean end —
            // headers are still deferred, so the !headersSent replay branch
            // would throw a finished answer away (and re-run it).
            break;
          }
          if (!res.headersSent) {
            // Nothing was forwarded yet (headers still deferred): hand the
            // method-aware replay decision back to the caller.
            outcome.preStreamFailure = `errored (${detail})`;
            return outcome;
          }
          if (!framer.sawTerminal && !framer.passthrough) {
            // Events are already out, so another account cannot help THIS
            // response — but a clean retryable error event keeps the client's
            // automatic retry alive, where a destroyed socket fails the turn.
            endWithRetryableError(`errored mid-response (${detail})`);
            return outcome;
          }
          // Terminal already delivered — close out normally. Or framing
          // degraded to passthrough (oversized frame): an injection could land
          // mid-event and corrupt the parse, so end plainly like legacy.
          break;
        }
        if (framer) break; // client gone — nothing left to salvage
        // Legacy mode (codex / recovery off): rethrow for the caller's logging
        // and transport classification. The finally below has already ended
        // the response plainly at the cut (no injection, no destroy).
        throw err;
      }
      if (step.done) {
        endedNormally = true;
        break;
      }

      // Client disconnected — stop reading from upstream
      if (res.destroyed) break;

      if (capacityProbe) {
        const size = capacityPrefix.length + step.value.length;
        if (size <= capacityProbeMaxBytes && reserveAuxiliaryResponseBytes(size)) {
          const combined = Buffer.concat([capacityPrefix, step.value]);
          releaseAuxiliaryResponseBytes(capacityPrefix.length);
          capacityPrefix = combined;
          const classification = classifyPrefix(combined);
          if (classification === 'capacity') {
            outcome.capacityRejected = true;
            outcome.capacityBody = capacityPrefix;
            return outcome;
          }
          if (classification === 'wait') continue;
          step.value = capacityPrefix;
          capacityProbe = false;
        } else {
          outcome.capacityProbeAbandoned = size > capacityProbeMaxBytes
            ? `prefix over ${Math.ceil(capacityProbeMaxBytes / 1024)} KiB (${size} bytes)`
            : 'response buffer budget exhausted';
          // Hand the held bytes to the framer like the pass path does. Relaying
          // them around the framer left it starting mid-frame (and mid-character
          // for multi-byte text), after which the stream never reached its end.
          step.value = capacityPrefix.length ? Buffer.concat([capacityPrefix, step.value]) : step.value;
          capacityProbe = false;
        }
      }
      releaseAuxiliaryResponseBytes(capacityPrefix.length);
      capacityPrefix = EMPTY_BYTES;
      const bytes = framer ? framer.push(step.value) : step.value;
      if (framer?.limitExceeded) {
        outcome.limitExceeded = true;
        outcome.limitReason = 'buffer-budget';
        break;
      }
      if (!framer) {
        if (encodedTerminalObserver) await encodedTerminalObserver.push(step.value);
        else if (terminalObserver && !terminalObserver.limitExceeded) {
          const observed = terminalObserver.push(step.value);
          if (observed?.length) terminalObserver.releaseForwarded(observed.length);
        }
      }
      if (!bytes || bytes.length === 0) continue; // partial frame still buffering

      // Handle backpressure — also bail out if client disconnects,
      // because 'drain' will never fire on a destroyed socket. Both listeners
      // are removed once either fires, so a long stream with many backpressure
      // pauses doesn't accumulate dead 'close' listeners.
      const relayed = await relayChunk(bytes);
      if (!transactional) framer?.releaseForwarded(bytes.length);
      if (!relayed) break;
    }
    if (capacityPrefix.length && !res.destroyed) await relayChunk(capacityPrefix);

    if (outcome.limitExceeded) {
      // Events are already out (recovery mode, non-transactional): ending
      // plainly would be the silent truncation recovery exists to prevent.
      // Everything forwarded ended on a frame boundary, so the injection is
      // clean; the caller logs it like any other injected end.
      if (framer && res.headersSent && !res.writableEnded && !res.destroyed
          && !framer.sawTerminal && !framer.passthrough) {
        endWithRetryableError('exceeded the proxy response buffer');
      }
      return outcome;
    }

    // Parse any remaining (partial / never-forwarded) text for usage tracking
    if (sseBuffer.length > 0) {
      const trailing = sseBuffer.toString('utf8');
      if (trailing.trim()) parseSSEUsage(trailing, account, accountManager);
    }

    if (framer && !res.destroyed && !res.writableEnded) {
      if (framer.sawTerminal) {
        // Complete stream — flush any trailing bytes after the terminal event
        // (comments / blank lines) for byte fidelity; finally ends normally.
        if (framer.pending.length) {
          const pending = framer.takePending();
          if (transactional) {
            if (!await stageChunk(pending, pending.length)) return outcome;
          } else {
            res.write(pending);
            framer.releaseForwarded(pending.length);
          }
        }
        if (transactional) await flushTransaction();
      } else if (transactional) {
        // Frames may have been staged, but none were exposed. Treat a clean
        // socket close without a terminal event exactly like a read error.
        outcome.preStreamFailure = 'ended without a terminal event';
        return outcome;
      } else if (!res.headersSent) {
        // Ended before a single whole frame: fully replayable by the caller.
        outcome.preStreamFailure = 'ended without data';
        return outcome;
      } else if (!framer.passthrough) {
        // The upstream ended without message_stop/error: a silently truncated
        // response. The partial frame (if any) was never forwarded, so the
        // injected error lands on a clean event boundary.
        endWithRetryableError('ended mid-response without a terminal event');
        return outcome;
      }
      // else: framing degraded to passthrough — the last relayed bytes may sit
      // mid-event, where an injected frame would corrupt the parse. End plainly.
    }
    await encodedTerminalObserver?.finish();
    outcome.completed = endedNormally && (!framer || framer.sawTerminal);
    outcome.responseCompleted = endedNormally
      && (terminalObserver?.sawResponseCompleted || encodedTerminalObserver?.sawResponseCompleted || false);
  } finally {
    // Ending the response is the OUTER layer: whatever the cleanup chain
    // throws (2026-09-08: a ledger underflow), a response whose headers went
    // out still ends — it used to sit after the cleanup and the client waited
    // forever. The request's own finally reconciles every ledger anyway.
    try {
      releaseAuxiliaryResponseBytes(capacityPrefix.length);
      // Cancel upstream reader to stop consuming data nobody needs
      reader.cancel().catch(() => {});
      if (spillFile) await spillFile.close().catch(() => {});
      if (spillPath && !spillUnlinked) await unlink(spillPath).catch(() => {});
      framer?.dispose();
      if (!framer) terminalObserver?.dispose();
      encodedTerminalObserver?.dispose();
      releaseAuxiliaryResponseBytes(sseBufferBytes);
      // Headers still deferred = nothing of this attempt was exposed (a flush
      // commits them with its first chunk), so its staged frames are dropped.
      if (stagedReservedBytes > 0 && !res.headersSent) releaseReservedResponseBytes(stagedReservedBytes);
    } finally {
      // Only end a response whose headers went out — a deferred-headers response
      // being handed back for replay (preStreamFailure) must stay untouched.
      if (res.headersSent && !res.writableEnded) res.end();
    }
  }
  return outcome;
}

// Anthropic usage objects split the prompt into three input families:
// `input_tokens` EXCLUDES the prompt cache, whose tokens arrive separately as
// `cache_creation_input_tokens` / `cache_read_input_tokens`. Claude Code keeps
// nearly the whole 1M context in cache, so counting `input_tokens` alone made the
// dashboard totals accumulate ~235 tokens/request (qjc, 2026-07-20 measured) —
// the real volume lives in the cache fields. Fold all three.
export function sumInputTokens(usage) {
  if (!usage || typeof usage !== 'object') return 0;
  return (usage.input_tokens || 0)
    + (usage.cache_creation_input_tokens || 0)
    + (usage.cache_read_input_tokens || 0);
}

function parseSSEUsage(event, account, accountManager) {
  const dataLine = event.split('\n').find(l => l.startsWith('data: '));
  if (!dataLine) return;

  try {
    const data = JSON.parse(dataLine.slice(6));
    if (data.type === 'message_start' && data.message?.usage) {
      accountManager.updateUsage(account, sumInputTokens(data.message.usage), 0);
    } else if (data.type === 'message_delta' && data.usage) {
      accountManager.updateUsage(account, 0, data.usage.output_tokens);
    } else if (data.type === 'response.completed' && data.response?.usage) {
      accountManager.updateUsage(
        account,
        sumInputTokens(data.response.usage),
        data.response.usage.output_tokens,
      );
    } else if (data.response?.usageMetadata) {
      const usage = agyUsageFromResponse(data.response);
      if (usage) accountManager.updateUsage(account, usage.input, usage.output);
    }
  } catch {
    // not valid JSON, skip
  }
}

function extractUsageFromBody(buffer, account, accountManager) {
  try {
    const json = JSON.parse(buffer.toString());
    if (json.usage) {
      accountManager.updateUsage(account, sumInputTokens(json.usage), json.usage.output_tokens);
    } else {
      const usage = agyUsageFromResponse(json?.response);
      if (usage) accountManager.updateUsage(account, usage.input, usage.output);
    }
  } catch {
    // not JSON or no usage
  }
}

// Seconds a client should wait before ANY account can serve again, derived from
// *why* each account is currently unusable — so an all-exhausted fleet tells the
// client the real (often hours-long) wait instead of a flat 60s it would just
// re-flood against every minute:
// An account is usable again only once BOTH its throttle AND every quota window
// it is currently past `threshold` on have cleared — so we take the LATEST (max)
// of them per account:
//   - an explicit throttle (a live exhaustion 429 → markRateLimited) is clamped
//     to <=5m, but the binding 5h/7d window that 429 came with may reset hours
//     later; the account stays `_isNearQuota` until then, so returning the
//     throttle alone made the client re-flood every 5 min while still exhausted;
//   - the quota reset is the unified 5h/7d reset the dashboard shows, NOT
//     `resetsAt` (a standard/API-key-only field the old code looked at, so a
//     utilization-exhausted Max fleet always fell through to the 60s default).
// A window UNDER threshold is not binding, so its (always-future) reset is
// ignored — and an account with NO binding constraint at all (quota-healthy,
// merely concurrency-capped or overflow-queued) contributes a short 60s
// candidate instead: its slot frees in seconds, so one healthy account caps the
// whole fleet's wait at the short fallback even when every other account is
// hours from reset. Disabled/auth-error accounts never return on a timer, so
// they're skipped. Falls back to 60s when nothing contributes anything.
function modelQuarantineRetryAfter(accounts, model) {
  if (typeof model !== 'string' || !model) return null;
  const now = Date.now();
  let soonest = Infinity;
  let eligible = 0;
  for (const account of accounts) {
    if (account.enabled === false || account.status === 'error') continue;
    eligible += 1;
    const until = account.unsupportedModels instanceof Map
      ? account.unsupportedModels.get(model)
      : null;
    if (!Number.isFinite(until) || until <= now) return null;
    soonest = Math.min(soonest, until);
  }
  if (eligible === 0 || soonest === Infinity) return null;
  return Math.max(1, Math.ceil((soonest - now) / 1000));
}

function computeRetryAfter(accounts, threshold = 0.99, model = null) {
  return fleetRecovery(accounts, threshold, model).retryAfter;
}

// Soonest the fleet has anything to serve: `retryAfter` (whole seconds, for
// headers/messages), `soonestMs` (the raw wait), and `soonestName` — the
// account whose KNOWN reset/throttle sets that wait, or null when the minimum
// is the 60s quota-healthy fallback (or the fleet is empty), i.e. when the
// wait is a guess rather than a reset the proxy can compare a budget against.
function fleetRecovery(accounts, threshold = 0.99, model = null) {
  const now = Date.now();
  const modelLabel = modelQuotaLabel(model);
  let soonest = Infinity;
  let soonestName = null;
  // `known` marks a minimum set by an actual reset/throttle timestamp (vs the
  // 60s quota-healthy guess). Tracked separately from the name because the
  // public status snapshot redacts account names (includeIdentity=false) — the
  // fail-fast decision must not silently disappear with the name.
  let soonestKnown = false;
  const consider = (ms, name = null, known = false) => {
    if (ms > 0 && ms < soonest) { soonest = ms; soonestName = name ?? null; soonestKnown = known; }
  };
  for (const acct of accounts) {
    if (acct.enabled === false || acct.status === 'error') continue;
    // freeAt = max(throttle, every over-threshold quota reset). The account is
    // blocked until the LAST of these clears; taking the min across accounts
    // then gives the soonest the fleet has anything to serve.
    let freeAt = 0;
    if (acct.rateLimitedUntil) freeAt = Math.max(freeAt, new Date(acct.rateLimitedUntil).getTime());
    const q = acct.quota || {};
    if (q.unified5h != null && q.unified5h >= threshold && q.unified5hReset)
      freeAt = Math.max(freeAt, q.unified5hReset);
    if (q.unified7d != null && q.unified7d >= threshold && q.unified7dReset)
      freeAt = Math.max(freeAt, q.unified7dReset);
    const modelWindow = modelLabel ? q.modelWeekly?.[modelLabel] : null;
    if (modelWindow?.utilization != null && modelWindow.utilization >= threshold
        && modelWindow.reset)
      freeAt = Math.max(freeAt, modelWindow.reset);
    // Quarantined for this model (unsupported-model contract): a known end, not the 60 s guess.
    const quarantinedUntil = model && acct.unsupportedModels instanceof Map ? acct.unsupportedModels.get(model) : null;
    if (quarantinedUntil > now) freeAt = Math.max(freeAt, quarantinedUntil);
    // Standard windows reset independently — use each window's OWN reset
    // (falling back to the collapsed resetsAt for snapshots predating the
    // split fields), so when both are binding the LATER one wins instead of
    // resetsAt's preference for the sooner token reset.
    const tokensReset = q.tokensReset || q.resetsAt;
    if (q.tokensLimit != null && q.tokensRemaining != null && tokensReset
        && 1 - q.tokensRemaining / q.tokensLimit >= threshold)
      freeAt = Math.max(freeAt, new Date(tokensReset).getTime());
    const requestsReset = q.requestsReset || q.resetsAt;
    if (q.requestsLimit != null && q.requestsRemaining != null && requestsReset
        && 1 - q.requestsRemaining / q.requestsLimit >= threshold)
      freeAt = Math.max(freeAt, new Date(requestsReset).getTime());
    if (freeAt > 0) consider(freeAt - now, acct.name, true);
    else consider(60_000); // quota-healthy (merely capped/queued): a slot frees in seconds — cap the fleet wait at the short fallback
  }
  return {
    retryAfter: soonest === Infinity ? 60 : Math.max(1, Math.ceil(soonest / 1000)),
    soonestMs: soonest === Infinity ? null : soonest,
    soonestName,
    soonestKnown,
  };
}

// Plan spellings the Codex CLI deserializes into a known plan (upstream
// codex-rs/protocol/src/auth.rs `PlanType::from_str`, verified 2026-09-04). A
// value outside this set is omitted from the usage-limit body rather than
// risking an unparseable plan_type that would drop the CLI back to its opaque
// "exceeded retry limit" path.
const CODEX_KNOWN_PLAN_TYPES = new Set([
  'free', 'go', 'plus', 'pro', 'prolite', 'team',
  'self_serve_business_prolite', 'self_serve_business_usage_based',
  'business', 'ent26', 'enterprise_cbp_automation', 'enterprise_cbp_usage_based',
  'enterprise', 'hc', 'education', 'edu', 'edu_plus', 'edu_pro',
]);

// Plan to report for a fleet-wide codex exhaustion: the soonest-recovering
// account's plan (that is the account whose reset the message quotes), else
// the most common plan across the eligible pool. Null when unknown — the body
// then omits plan_type instead of guessing.
function codexPoolPlanType(accounts, soonestName = null) {
  const eligible = accounts.filter(a => a.enabled !== false && a.status !== 'error'
    && typeof a.planType === 'string' && CODEX_KNOWN_PLAN_TYPES.has(a.planType));
  const soonest = soonestName == null ? null : eligible.find(a => a.name === soonestName);
  if (soonest) return soonest.planType;
  const counts = new Map();
  for (const a of eligible) counts.set(a.planType, (counts.get(a.planType) || 0) + 1);
  let best = null;
  for (const [plan, n] of counts) {
    if (best == null || n > best.n) best = { plan, n };
  }
  return best?.plan ?? null;
}
