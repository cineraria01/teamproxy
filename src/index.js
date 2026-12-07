#!/usr/bin/env node

import { fork, spawn, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { readFileSync, readdirSync, realpathSync, statSync, unlinkSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { assertSafeProxyConfig, nodeVersionError, loadOrCreateConfig, loadConfig, atomicConfigUpdate, getConfigPath, getServerStatePath, writeServerState, readServerState, clearServerState, readQuotaCache, writeQuotaCache, writeQuotaCacheSync, removeQuotaTempFilesSync, normalizeTokenRefreshIntervalMs, applyOAuthTokens, createTokenRefreshPersister, findConfigAccount, planOAuthImport, storedCredentialMatches, syncAccountsFromDisk, teeConsoleToEventLog } from './config.js';
import { AccountManager } from './account-manager.js';
import { createProxyServer, isOriginFormTarget, keyMatches } from './server.js';
import { applyLocalByokKey, applyRemoteByokKey, matchByokSurface, normalizeByokConfig } from './byok.js';
import { importCredentials, loginOAuth, fetchProfile, refreshAccessToken, isTokenExpiringSoon } from './oauth.js';
import {
  assertSafeCodexArgs,
  buildCodexProxyArgs,
  resolveCodexRouter,
  codexCliNotFoundMessage,
  codexStatusLineArgs,
  codexStatusLineVersionOk,
  importCodexCredentials,
  loginCodexCredentials,
  parseCodexCredentialsJson,
  refreshCodexAccessToken,
  resolveCodexCliBin,
  revokeCodexRefreshToken,
} from './codex.js';
import { isCodexSessionId } from './codex-session.js';
import {
  CODEX_INVOCATION_HEADER,
  CODEX_RECOVERY_CONSUME_PATH,
  CODEX_RECOVERY_SESSION_HEADER,
  codexRecoveryIdentity,
  isCodexInvocationId,
  isCodexResponsesPath,
} from './codex-recovery.js';
import { TUI, applyTuiAccountMutation, quotaAge, notMeasuredSuffix } from './tui.js';
import { accountViews, emit, emitDone, enableMachineLogin, errorCode, machine } from './app-json.js';
import { formatBytes } from './system-metrics.js';
import { SseFramer, sseErrorEvent, isEventStream } from './sse.js';
import { runClaudeWithRecovery } from './claude-recovery.js';
import { reauthenticateAccount } from './reauth.js';
import {
  applySubscriptionCancellation,
  cancellationEndsAt,
  clearSubscriptionCancellation,
  findSubscriptionTarget,
  normalizeSubscriptionCancellation,
  subscriptionSnapshot,
} from './subscription.js';
import {
  buildClaudeRecoveryEnv,
  hasClaudeRecoveryMarker,
  parseClaudeRecoveryAccount,
} from './claude-auth.js';
import {
  PROBE_BROKEN,
  createLoopStallMeter,
  healthProbeVerdict,
  unhealthyWorkerAction,
} from './worker-health.js';
import { installClaudeWrapper, uninstallClaudeWrapper } from './claude-wrapper.js';
import {
  AGY_DEFAULT_UPSTREAM,
  adoptAgyClientFromConfig,
  agyCliNotFoundMessage,
  buildAgyRunEnv,
  loadAgyCodeAssist,
  locateAgyBinary,
  loginAgyCredentials,
  parseAgyCredentials,
  parseAgyStoredLogin,
  readAgyKeychain,
  refreshAgyAccessToken,
  resolveAgyBin,
  resolveAgyOAuthClient,
} from './agy.js';
import {
  GROK_CLIENT_ID,
  GROK_DEFAULT_CLIENT_VERSION,
  GROK_DEFAULT_UPSTREAM,
  buildGrokRunEnv,
  fetchGrokUser,
  grokAuthFilePath,
  grokCliNotFoundMessage,
  loginGrokDevice,
  readGrokAuthFile,
  refreshGrokAccessToken,
  resolveGrokBin,
} from './grok.js';
import {
  CURSOR_DEFAULT_AGENT_UPSTREAM,
  CURSOR_DEFAULT_UPSTREAM,
  buildCursorRunEnv,
  cursorCliNotFoundMessage,
  fetchCursorMe,
  fetchCursorUsage,
  h2cFrontServer,
  h2cSniffer,
  loginCursorBrowser,
  readCursorLocalLogin,
  resolveCursorBin,
} from './cursor.js';
import { isCursorLanePath } from './cursor-openai.js';
import { installStatusLine, wantsInstall, wantsStatusLine } from './hud/pool-statusline.js';
import { displayAccountName, displayOrder } from './hud/render.js';
import {
  BAD_SAVED_TOKEN, CLIENT_POOLS, approveClaudeApiKey, badSavedToken, claudeGlobalConfigPath, clientChildEnv, clientCommand, clientOf,
  normalizeClientUrl, remoteUseCommand, startRemoteRelay, validToken,
} from './remote-client.js';
import {
  agyStatusLine, hasProcessTools, monotonicDeadline, poolService, poolStatusLine, processStartToken, psStartTime, serviceLifecycle, serviceStart,
  unverifiedServerHint, updateCommand,
} from './platform.js';
import { RESTART_TIMEOUT_MS, quiesce } from './update.js';
import {
  SERVE_HEADERS, applyAccountAction, failureDelayMs, isCrossSite, isLoopbackHost, isServeRequest, isTeamproxyPath, newRemoteToken, parsePriority, presentedKeys,
  remotePort, remoteVerdict, selfFromStatus, serveArgs, serveState, tailscaleBin, tiedWith, tokenMatches,
} from './remote.js';

const SUPERVISED_WORKER_ENV = 'TEAMCLAUDE_SUPERVISED_WORKER';
const SUPERVISOR_PID_ENV = 'TEAMCLAUDE_SUPERVISOR_PID';
const LIFECYCLE_ID_ENV = 'TEAMCLAUDE_LIFECYCLE_ID';
const DEPLOYMENT_DRAIN_PATH = '/teamclaude/deployment/drain';
const LIFECYCLE_ID_HEADER = 'x-teamcodex-lifecycle-id';
const DEFAULT_MAX_BUFFERED_REQUEST_BYTES = 256 * 1024 * 1024;
const DEFAULT_STREAM_IDLE_TIMEOUT_MS = 5 * 60 * 1000;
const DEFAULT_MANAGED_CLAUDE_MODEL = 'claude-sonnet-5';
// The marker is inherited, so this also fires for a `run` typed inside a supervised session, not only for a
// TEAMCLAUDE_CLAUDE_BIN that points back at this wrapper (which would recurse).
const NESTED_LAUNCH_REFUSAL = '[TeamClaude] Refusing nested supervised Claude launch: this runs inside a supervised '
  + 'Claude session (TEAMCLAUDE_SESSION_SUPERVISED=1 is inherited). Run it from a separate terminal; if this is the session itself, '
  + 'TEAMCLAUDE_CLAUDE_BIN must point to the native Claude vendor binary, not this wrapper.';
function runtimeSourceHash(entryPath) {
  const sourceDir = dirname(realpathSync(entryPath));
  const digest = createHash('sha256');
  const files = readdirSync(sourceDir).filter(name => name.endsWith('.js')).sort();
  for (const name of files) {
    digest.update(name);
    digest.update('\0');
    digest.update(readFileSync(join(sourceDir, name)));
    digest.update('\0');
  }
  return digest.digest('hex');
}

const RUNTIME_SOURCE_HASH = runtimeSourceHash(process.argv[1]);
const RUNTIME_ENTRY_PATH = realpathSync(process.argv[1]);
const SUPERVISOR_HOP_BY_HOP_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'proxy-connection',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
  'host',
]);

// Korean labels for WHY an account is parked as 'error' (status payload
// errorReason). Unknown/legacy reasons render as plain `error` with no tag.
// MUST stay above the top-level command dispatch below: `const` in the module
// scope is in its temporal dead zone until evaluation reaches this line, and
// the dispatch `await`s command functions mid-module — a declaration placed
// after it throws ReferenceError the moment statusCommand touches it.
const ERROR_REASON_LABELS = {
  'subscription-disabled': '조직의 Claude Code 접근 차단',
  'subscription-ended': '구독 종료',
  'auth-revoked': '인증무효 — 재로그인 필요',
  'refresh-failed': 'refresh 실패',
  'auth-rejected': '인증거부',
  'send-failed': '송신실패',
};

/**
 * Did the worker's listener actively fail, or did we merely run out of patience?
 * A refused/reset connection is something the listener DID; a timeout is only
 * the absence of an answer, which a stalled supervisor produces on its own.
 */
function probeFailureKind(err) {
  const code = err?.code;
  if (code === 'ECONNREFUSED' || code === 'ECONNRESET' || code === 'EPIPE'
      || code === 'ERR_SOCKET_CLOSED' || code === 'EHOSTUNREACH') {
    return PROBE_BROKEN;
  }
  return undefined;
}

function connectionHeaderNames(value) {
  return new Set(
    String(value || '').split(',').map(name => name.trim().toLowerCase()).filter(Boolean),
  );
}

function subscriptionDisplay(subscription) {
  if (!subscription || subscription.state === 'active') return null;
  if (subscription.state === 'ended') return '구독 종료';
  if (subscription.state === 'end-date-reached') return '종료일 경과 — 연결 상태 확인 중';
  if (!subscription.endsAt) return '해지 예정 — 종료일 미확인';
  const inclusive = new Date(Date.parse(subscription.endsAt) - 1);
  const date = `${inclusive.getFullYear()}-${String(inclusive.getMonth() + 1).padStart(2, '0')}-${String(inclusive.getDate()).padStart(2, '0')}`;
  return `해지 예정 — ${date}까지 사용`;
}

function publicRequestCapacity(config, accounts = config.accounts || []) {
  const defaultConcurrent = Number.isFinite(config.maxConcurrentPerAccount)
    ? Math.max(1, config.maxConcurrentPerAccount)
    : 3;
  const accountCapacity = accounts.reduce((sum, account) => {
    if (account.enabled === false) return sum;
    return sum + (Number.isFinite(account.maxConcurrent)
      ? Math.max(1, account.maxConcurrent)
      : defaultConcurrent);
  }, 0);
  const queueCapacity = Number.isFinite(config.overflowQueueMaxDepth)
    ? Math.max(0, config.overflowQueueMaxDepth)
    : 256;
  return accountCapacity + queueCapacity;
}

const args = process.argv.slice(2);
const cliProvider = ['codex', 'agy', 'grok', 'cursor'].includes(args[0]) ? args[0] : 'anthropic';
if (cliProvider !== 'anthropic') {
  args.shift();
  process.env.TEAMCLAUDE_PROVIDER = cliProvider;
}
const command = args[0];
// Commands that take --json and print one machine-readable object (see machineCommand).
const MACHINE_COMMANDS = new Set(['accounts', 'status', 'enable', 'disable', 'priority', 'use', 'remove', 'reload']);
// agy mode = the `agy` prefix (which sets the env above) or an inherited
// TEAMCLAUDE_PROVIDER=agy (the supervised worker, a wrapper).
const AGY_MODE = process.env.TEAMCLAUDE_PROVIDER === 'agy';
// grok mode, same two legs (`grok` prefix or TEAMCLAUDE_PROVIDER=grok).
const GROK_MODE = process.env.TEAMCLAUDE_PROVIDER === 'grok';
// cursor mode, same two legs (`cursor` prefix or TEAMCLAUDE_PROVIDER=cursor).
const CURSOR_MODE = process.env.TEAMCLAUDE_PROVIDER === 'cursor';
// Pools that own their config file outright (see poolConfigMismatch).
const DEDICATED_MODE = AGY_MODE ? 'agy' : GROK_MODE ? 'grok' : CURSOR_MODE ? 'cursor' : null;
const POOL_LABELS = {
  agy: { tag: 'TeamAgy', name: 'Antigravity (agy)', a: 'an', file: 'teamagy.json', cli: 'teamagy' },
  grok: { tag: 'TeamGrok', name: 'Grok', a: 'a', file: 'teamgrok.json', cli: 'teamgrok' },
  cursor: { tag: 'TeamBuild', name: 'Cursor', a: 'a', file: 'teambuild.json', cli: 'teambuild' },
};
// Claude/Codex-only commands are not offered for the Antigravity, Grok or Cursor pool.
const AGY_UNSUPPORTED_COMMANDS = new Set([
  'reauth', 'subscription', 'api', 'install-claude-wrapper', 'uninstall-claude-wrapper',
]);
if (DEDICATED_MODE && AGY_UNSUPPORTED_COMMANDS.has(command)) {
  console.error(`${command} is not available for the ${POOL_LABELS[DEDICATED_MODE].name} pool.\n`);
  showHelp();
  process.exit(1);
}
// An agy pool and a Claude/Codex pool never share a config file: refuse the
// mismatch before any command writes it, reloads a server, or starts one. In
// agy mode an existing file must say `provider: "agy"` — a Claude config
// usually has no provider key at all — and only a missing file is created
// (as an agy config). Outside agy mode only an agy config is refused, so
// Claude ⇄ Codex keeps its old behavior.
let onDisk = null;
if (command !== 'help' && command !== '--help' && command !== '-h') {
  let configExists = false;
  let configLoadError = null;
  try {
    onDisk = await loadConfig();
    configExists = onDisk != null;
  } catch (err) {
    configLoadError = err;
    configExists = true; // present but unreadable: never an agy config we can vouch for
  }
  if (configLoadError && DEDICATED_MODE) {
    const own = POOL_LABELS[DEDICATED_MODE];
    console.error(`[${own.tag}] Could not read ${getConfigPath()} (${configLoadError.message}) — refusing to use it.`);
    process.exit(1);
  }
  if (poolConfigMismatch(onDisk?.provider, DEDICATED_MODE, configExists)) {
    const own = POOL_LABELS[DEDICATED_MODE];
    const theirs = POOL_LABELS[onDisk?.provider];
    console.error(own
      ? `[${own.tag}] ${getConfigPath()} is not ${own.a} ${own.name} config (provider: ${onDisk?.provider ? `"${onDisk.provider}"` : 'unset'}) — refusing to use it.\n`
        + `Point TEAMCLAUDE_CONFIG at the ${DEDICATED_MODE} config (e.g. ~/.config/${own.file}), or use the ${own.cli} wrapper.`
      : `[TeamClaude] ${getConfigPath()} is ${theirs.a} ${theirs.name} config — refusing to use it outside ${onDisk.provider} mode.\n`
        + `Run it with the ${onDisk.provider} prefix: ${theirs.cli} …, or node src/index.js ${onDisk.provider} ….`);
    process.exit(1);
  }
}

// Remote pool client mode (`<pool> remote use <URL>`, src/remote-client.js): Claude, Codex, agy and grok pools
// (not Cursor: h2c), no local server is looked for or started. Every command but help, `remote`, and `update`
// goes to the remote pool or is refused. `update` stays here: the same `updateCommand` as a local pool (this
// machine's install, or the Windows clone), and with no local server it ends at 「다시 띄울 풀: 없음」.
const CURRENT_POOL = currentPoolKey(onDisk);
// The config must be this pool's (`remote use` saves the provider): `teamclaude codex …` reads the Claude config,
// whose client is a Claude pool.
const REMOTE_CLIENT = CLIENT_POOLS[CURRENT_POOL]?.provider === (onDisk?.provider ?? 'anthropic') ? clientOf(onDisk) : null;
if (REMOTE_CLIENT && command !== 'remote' && command !== 'update' && !['help', '--help', '-h'].includes(command)) {
  // run exits with the CLI's code (or re-raises its signal); never fall through to the local commands below.
  if (command === 'run') await clientRunCommand(REMOTE_CLIENT, CURRENT_POOL);
  process.exit(command === 'run' ? 1 : await clientCommand(command, args, REMOTE_CLIENT, { pool: CURRENT_POOL }));
}

if (args.includes('--json') && MACHINE_COMMANDS.has(command)) {
  await machineCommand();
  process.exit(0);
}
// These print for people only: a caller asking for JSON gets a usage error, not prose to parse (exit 2, as update).
if (args.includes('--json') && ['server', 'stop', 'restart', 'env'].includes(command)) {
  console.error(`${command} has no --json output (JSON: ${[...MACHINE_COMMANDS].join(', ')}, update).`);
  process.exit(2);
}

switch (command) {
  case 'server':
    await serverCommand();
    break;
  case 'stop':
    await stopCommand();
    process.exit(0);
    break;
  case 'restart':
    await restartCommand();
    break;
  case 'run':
    await runCommand();
    break;
  case 'resume':
    if (cliProvider !== 'codex') {
      console.error('Unknown command: resume\n');
      showHelp();
      process.exit(1);
    }
    await codexResumeCommand();
    break;
  case 'import':
    await importCommand();
    process.exit(0);
    break;
  case 'login':
    await loginCommand();
    process.exit(0);
    break;
  case 'reauth':
    await reauthenticateCommand();
    process.exit(0);
    break;
  case 'env':
    await envCommand();
    process.exit(0);
    break;
  case 'status':
    await statusCommand();
    process.exit(0);
    break;
  case 'reload':
    await reloadCommand();
    process.exit(0);
    break;
  case 'accounts':
    await accountsCommand();
    process.exit(0);
    break;
  case 'remove':
    await removeCommand();
    process.exit(0);
    break;
  case 'disable':
    await setEnabledCommand(false);
    process.exit(0);
    break;
  case 'enable':
    await setEnabledCommand(true);
    process.exit(0);
    break;
  case 'priority':
    await setPriorityCommand();
    process.exit(0);
    break;
  case 'use':
    await useCommand(false);
    process.exit(0);
    break;
  case 'subscription':
    await subscriptionCommand();
    process.exit(0);
    break;
  case 'api':
    await apiCommand();
    process.exit(0);
    break;
  case 'install-claude-wrapper':
    await installClaudeWrapperCommand();
    process.exit(0);
    break;
  case 'uninstall-claude-wrapper':
    await uninstallClaudeWrapperCommand();
    process.exit(0);
    break;
  case 'remote':
    process.exit(await remoteCommand());
    break;
  case 'update':
    process.exit(await updateCommand({ pool: cliName(), configPath: getConfigPath(), argv: args.slice(1) }));
    break;
  case 'help':
  case '--help':
  case '-h':
    showHelp();
    break;
  case '--version':
  case '-v': {
    const { version } = JSON.parse(readFileSync(join(dirname(dirname(RUNTIME_ENTRY_PATH)), 'package.json'), 'utf8'));
    const commit = installedCommit();
    console.log(`${cliName(onDisk)} ${version}${commit ? ` (${commit})` : ''}`);
    break;
  }
  default:
    // No command → start server; so do the server's own options (--log-to). Anything else is refused: a typo
    // (`--verison`) used to start a foreground server.
    if (command && command !== '--log-to') {
      console.error(`${command.startsWith('-') ? 'Unknown option' : 'Unknown command'}: ${command}\n`);
      showHelp();
      process.exit(1);
    }
    await serverCommand();
    break;
}

// ── server ──────────────────────────────────────────────────

function assertSupportedServerNode(config = onDisk) {
  const err = nodeVersionError();
  if (!err) return;
  console.error(`[${cliName(config)}] ${err}`);
  process.exit(1);
}

async function serverCommand() {
  assertSupportedServerNode();
  if (process.env[SUPERVISED_WORKER_ENV] === '1') {
    await proxyWorkerCommand();
    return;
  }
  await superviseServerCommand();
}

async function superviseServerCommand() {
  const config = await loadOrCreateConfig();
  // Activity log `<config>.events.log`: this supervisor's lines — a refused start (unsafe config, port
  // already served: what a restart loop prints every time) included — the signal that stops it, its exit.
  const supervisorEvent = teeConsoleToEventLog('supervisor');
  process.on('exit', code => supervisorEvent(`[TeamClaude] Supervisor exit ${code}`));
  try {
    assertSafeProxyConfig(config);
  } catch (err) {
    console.error(`[${cliName(config)}] ${err.message} Set "proxy": {"apiKey": "<openssl rand -base64 24>"} in `
      + `${getConfigPath().replace(homedir(), '~')} and start it again.`);
    process.exit(1);
  }
  const byokConfig = normalizeByokConfig(config.byok);
  const byokOffMessage = `BYOK is off on this machine. Add "byok": {"enabled": true, "apiKey": "<openssl rand -base64 24>"} `
    + `to ${getConfigPath().replace(homedir(), '~')}, then run: ${cliName(config)} restart`;
  const port = config?.proxy?.port;
  const proxyApiKey = config?.proxy?.apiKey;
  const existing = await findRunningServer(config);
  if (existing && existing.port === port) {
    const cli = cliName(config);
    console.error(`[${cli}] A server is already running on port ${port}${existing.pid ? ` (pid ${existing.pid})` : ''}.`);
    console.error(`  See it:      ${cli} status`);
    console.error(`  Stop it:     ${cli} stop`);
    console.error(`  Restart it:  ${cli} restart`);
    process.exitCode = 1;
    return;
  }
  supervisorEvent(`[TeamClaude] Supervisor started (port ${port})`);

  let maxPublicRequests = publicRequestCapacity(config);
  const maxRequestBytes = Number.isFinite(config.maxRequestBytes) && config.maxRequestBytes > 0
    ? config.maxRequestBytes
    : 32 * 1024 * 1024;
  const maxBufferedRequestBytes = Number.isFinite(config.maxBufferedRequestBytes)
      && config.maxBufferedRequestBytes > 0
    ? config.maxBufferedRequestBytes
    : DEFAULT_MAX_BUFFERED_REQUEST_BYTES;
  const requestBodyTimeoutMs = Number.isFinite(config.requestBodyTimeoutMs)
      && config.requestBodyTimeoutMs > 0
    ? Math.max(1, Math.floor(config.requestBodyTimeoutMs))
    : 30_000;
  // Mirror of the worker's streamRecovery gate (see server.js): SSE relays are
  // framed to whole events so a worker crash mid-response can be converted into
  // a clean, client-retryable `overloaded_error` SSE event instead of a
  // destroyed client socket ("Connection closed mid-response" in Claude Code,
  // which does NOT auto-retry a raw connection loss).
  const streamRecovery = !isCodexMode(config) && !isAgyMode(config) && !isGrokMode(config)
    && !isCursorMode(config) && config.streamRecovery !== false;
  const streamIdleTimeoutMs = Number.isFinite(config.streamIdleTimeoutMs)
      && config.streamIdleTimeoutMs > 0
    ? Math.floor(config.streamIdleTimeoutMs)
    : DEFAULT_STREAM_IDLE_TIMEOUT_MS;
  const workerHealthIntervalMs = Number.isFinite(config.workerHealthIntervalMs)
    ? Math.max(50, config.workerHealthIntervalMs)
    : 5_000;
  // Measured on the live daemon (2026-08-07, host load1 25-35): the probe path
  // runs p50 8ms but p99 1.44s / max 1.64s. A 2s budget left no headroom, so
  // ordinary host contention convicted a healthy worker every few minutes.
  const workerHealthTimeoutMs = Number.isFinite(config.workerHealthTimeoutMs)
    ? Math.max(1, config.workerHealthTimeoutMs)
    : 5_000;
  const workerReadyTimeoutMs = Number.isFinite(config.workerReadyTimeoutMs)
      && config.workerReadyTimeoutMs > 0
    ? Math.max(1, Math.floor(config.workerReadyTimeoutMs))
    : 30_000;
  const workerHealthFailureThreshold = Number.isFinite(config.workerHealthFailureThreshold)
    ? Math.max(1, Math.floor(config.workerHealthFailureThreshold))
    : 3;
  // A worker whose event loop still answers IPC can drain its in-flight work on
  // SIGTERM; only a worker that ignores that grace gets SIGKILLed.
  const workerRecycleGraceMs = Number.isFinite(config.workerRecycleGraceMs)
    ? Math.max(0, Math.floor(config.workerRecycleGraceMs))
    : 5_000;
  const deploymentDrainLeaseMs = Number.isFinite(config.deploymentDrainLeaseMs)
    ? Math.max(100, Math.floor(config.deploymentDrainLeaseMs))
    : 15_000;
  // Deliberately NOT the HTTP budget: an IPC round trip on a live loop is
  // sub-millisecond, so a floor keeps a deliberately tiny health timeout from
  // making every worker look wedged.
  const workerPingTimeoutMs = Math.max(500, workerHealthTimeoutMs);
  const workerWaiters = new Set();
  const clientAgents = new WeakMap();
  const statePath = getServerStatePath();
  const lifecycleId = randomUUID();
  let worker = null;
  let workerReady = false;
  let workerPort = null;
  let hasBeenReady = false;
  let stopping = false;
  let deploymentDraining = false;
  let deploymentDrainTimer = null;
  let activePublicRequests = 0;
  // cursor: h2 agent streams the worker relays (tunnelled, so invisible here) — reported over IPC.
  let workerH2Streams = 0;
  const activeRequests = () => activePublicRequests + workerH2Streams;
  // Resolves once the worker has applied the drain state (its ack carries its live h2 stream
  // count), so a drain reply never counts before the worker stopped taking new h2 streams.
  // Overlapping drain calls each wait for an ack of their own state (or their own 1 s timeout).
  const drainWaiters = new Set();
  const releaseDrainWaiters = draining => {
    for (const waiter of drainWaiters) if (draining === undefined || waiter.draining === draining) waiter.done();
  };
  const tellWorkerDraining = () => new Promise(resolve => {
    const waiter = { draining: deploymentDraining };
    waiter.done = () => { clearTimeout(waiter.timer); drainWaiters.delete(waiter); resolve(); };
    waiter.timer = setTimeout(waiter.done, 1000); // no answer (no worker, old worker): count what we know
    waiter.timer.unref?.();
    drainWaiters.add(waiter);
    try {
      if (worker?.connected) worker.send({ type: 'teamcodex:draining', draining: deploymentDraining });
      else waiter.done();
    } catch { waiter.done(); }
  });
  let activeBufferedRequestBytes = 0;
  let restartCount = 0;
  let restartTimer = null;
  let stableTimer = null;
  let healthTimer = null;
  let healthInFlight = false;
  let healthFailures = 0;
  let recycleInFlight = false;
  let contentionNoticeAt = 0;
  let pingSeq = 0;
  const pongWaiters = new Map();
  // Watches OUR own event loop, the one that relays every SSE byte and holds
  // the probe's timeout timer. A probe that raced a stall of ours proves
  // nothing about the worker (see worker-health.js).
  const loopStall = createLoopStallMeter();
  let forceTimer = null;
  const codexRecoveryReceipts = new Map();
  let finish;

  function storeCodexRecoveryReceipt(identity) {
    if (!identity) return;
    const now = Date.now();
    for (const [id, receipt] of codexRecoveryReceipts) {
      if (receipt.expiresAt <= now) codexRecoveryReceipts.delete(id);
    }
    if (codexRecoveryReceipts.size >= 1024) {
      codexRecoveryReceipts.delete(codexRecoveryReceipts.keys().next().value);
    }
    codexRecoveryReceipts.set(identity.invocationId, {
      sessionId: identity.sessionId,
      expiresAt: now + 30_000,
    });
  }

  function consumeCodexRecoveryReceipt(req, res, isLocal) {
    if (req.url !== CODEX_RECOVERY_CONSUME_PATH) return false;
    if (!isLocal || req.method !== 'POST') {
      rejectPublicRequest(req, res, isLocal ? 405 : 403, {
        'content-type': 'application/json',
      }, {
        error: { type: 'permission_error', message: 'Codex recovery receipts are local-only POST resources.' },
      });
      return true;
    }
    const invocationId = req.headers[CODEX_INVOCATION_HEADER];
    const receipt = isCodexInvocationId(invocationId)
      ? codexRecoveryReceipts.get(invocationId)
      : null;
    if (!receipt || receipt.expiresAt <= Date.now()) {
      if (receipt) codexRecoveryReceipts.delete(invocationId);
      rejectPublicRequest(req, res, 404, { 'content-type': 'application/json' }, {
        error: { type: 'not_found', message: 'No recoverable Codex failure was recorded for this invocation.' },
      });
      return true;
    }
    codexRecoveryReceipts.delete(invocationId);
    rejectPublicRequest(req, res, 200, { 'content-type': 'application/json' }, {
      sessionId: receipt.sessionId,
    });
    return true;
  }

  function rejectPublicRequest(req, res, statusCode, headers, payload) {
    req.pause();
    res.shouldKeepAlive = false;
    res.once('finish', () => req.destroy());
    res.writeHead(statusCode, { ...headers, connection: 'close' });
    res.end(JSON.stringify(payload));
  }

  function consumeDeploymentDrain(req, res, isLocal) {
    if (req.url !== DEPLOYMENT_DRAIN_PATH) return false;
    if (!isLocal
        || !proxyApiKey
        || !keyMatches(req.headers['x-api-key'], proxyApiKey)
        || req.headers[LIFECYCLE_ID_HEADER] !== lifecycleId) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        error: { type: 'permission_error', message: 'Deployment control requires the live local lifecycle identity.' },
      });
      return true;
    }
    if ((req.method !== 'POST' && req.method !== 'DELETE')
        || (req.headers['content-length'] != null && req.headers['content-length'] !== '0')
        || req.headers['transfer-encoding'] != null) {
      rejectPublicRequest(req, res, 405, { 'content-type': 'application/json' }, {
        error: { type: 'invalid_request_error', message: 'Deployment control accepts empty POST or DELETE requests.' },
      });
      return true;
    }
    clearTimeout(deploymentDrainTimer);
    deploymentDrainTimer = null;
    deploymentDraining = req.method === 'POST';
    if (deploymentDraining) {
      deploymentDrainTimer = setTimeout(() => {
        deploymentDraining = false;
        deploymentDrainTimer = null;
        tellWorkerDraining();
      }, deploymentDrainLeaseMs);
      deploymentDrainTimer.unref?.();
    }
    tellWorkerDraining().then(() => rejectPublicRequest(req, res, 200, { 'content-type': 'application/json' }, {
      draining: deploymentDraining,
      activeRequests: activeRequests(),
    }));
    return true;
  }

  // Remote access settings are re-read when the config file changes, so
  // `remote on|off|token --rotate` applies without a restart.
  const configPath = getConfigPath();
  let remoteCache = { mtimeMs: null, remote: config.remote };
  const currentRemote = () => {
    try {
      const { mtimeMs } = statSync(configPath);
      if (mtimeMs !== remoteCache.mtimeMs) {
        remoteCache = { mtimeMs, remote: JSON.parse(readFileSync(configPath, 'utf8').replace(/^\uFEFF/, '')).remote };
      }
    } catch { /* unreadable mid-write: keep the last good settings */ }
    return remoteCache.remote;
  };
  let remoteFailures = 0;

  // A request through `tailscale serve`: remote token + allowed login, then the
  // token and the Tailscale headers are dropped so neither reaches the worker
  // (and from there an upstream API). The token never appears in a log line.
  function admitServeRequest(req, res) {
    const remote = currentRemote();
    const shellOnly = req.method === 'GET' && req.url.split('?', 1)[0] === '/teamproxy/hud';
    const verdict = remoteVerdict(req.headers, remote, { shellOnly });
    if (!verdict.ok) {
      const reject = () => rejectPublicRequest(req, res, verdict.status, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: verdict.type, message: verdict.message },
      });
      if (!verdict.counts) reject();
      else {
        remoteFailures += 1;
        req.pause();
        setTimeout(reject, failureDelayMs(remoteFailures)).unref?.();
      }
      return false;
    }
    if (!shellOnly) remoteFailures = 0;
    for (const name of SERVE_HEADERS) delete req.headers[name];
    if (tokenMatches(req.headers['x-api-key'], remote.token)) delete req.headers['x-api-key'];
    if (tokenMatches(presentedKeys(req.headers)[1], remote.token)) delete req.headers.authorization;
    return true;
  }

  // Locally the surface needs a key whenever one is configured, like the
  // identity-bearing /teamclaude/status (and a web page the user merely visits
  // could otherwise POST to the loopback port). Only the static HUD shell is open.
  function admitLocalTeamproxy(req, res) {
    if (!isTeamproxyPath(req.url)) return true;
    if (!isLoopbackHost(req.headers.host) || (req.method !== 'GET' && isCrossSite(req.headers))) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Cross-site or non-loopback-host request to the teamproxy surface.' },
      });
      return false;
    }
    if (req.method === 'GET' && req.url.split('?', 1)[0] === '/teamproxy/hud') return true;
    const proxyKey = config.proxy?.apiKey;
    const remoteToken = currentRemote()?.token;
    if (!proxyKey && !remoteToken) return true;
    if (presentedKeys(req.headers).some(key => keyMatches(key, proxyKey) || tokenMatches(key, remoteToken))) return true;
    rejectPublicRequest(req, res, 401, { 'content-type': 'application/json' }, {
      type: 'error',
      error: { type: 'authentication_error', message: 'The teamproxy surface needs the proxy API key or the remote token.' },
    });
    return false;
  }

  const listener = http.createServer((req, res) => {
    // `OPTIONS *`, `GET *x/`, absolute-form: never forwarded (the worker refuses them too, see isOriginFormTarget).
    if (!isOriginFormTarget(req.url)) {
      rejectPublicRequest(req, res, 400, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'invalid_request_error', message: 'Request target must be a path beginning with a single /.' },
      });
      return;
    }
    const clientKey = req.headers['x-api-key'];
    const authorization = req.headers.authorization;
    const hasRecoveryMarker = hasClaudeRecoveryMarker(authorization);
    const recoveryAccountUuid = parseClaudeRecoveryAccount(authorization);
    const bearerKey = typeof authorization === 'string' && authorization.startsWith('Bearer ')
      ? authorization.slice('Bearer '.length)
      : null;
    const remoteAddr = req.socket.remoteAddress;
    // `tailscale serve` dials from loopback but marks the request with Tailscale
    // headers: such a request is remote, so every local-only fence below applies.
    const fromLoopback = remoteAddr === '127.0.0.1'
      || remoteAddr === '::1'
      || remoteAddr === '::ffff:127.0.0.1';
    const viaServe = isServeRequest(req.headers);
    const isLocal = !viaServe && fromLoopback;
    // serve always dials 127.0.0.1 (serveArgs), so serve headers on a direct
    // LAN/tailnet connection are forged: they must not skip allowLogins,
    // the serve-only fence or proxy.apiKey.
    if (viaServe && !fromLoopback) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Tailscale serve headers on a direct connection.' },
      });
      return;
    }
    const remoteAuthorized = viaServe && admitServeRequest(req, res);
    if (viaServe && !remoteAuthorized) return;
    if (isTeamproxyPath(req.url) && !isLocal && !remoteAuthorized) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Teamproxy remote surface is served through tailscale serve only.' },
      });
      return;
    }
    if (isLocal && !admitLocalTeamproxy(req, res)) return;
    if (!viaServe) applyLocalByokKey(req, byokConfig);
    else if (byokConfig.enabled) applyRemoteByokKey(req, byokConfig);
    else if (matchByokSurface(req.url, '/byok')) {
      // Never let a remote /byok call fall through to the upstream (a 404 there
      // reads as a broken key). 409 byok_off is a contract with the Selvi client.
      rejectPublicRequest(req, res, 409, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'byok_off', message: byokOffMessage },
      });
      return;
    }
    if (!isLocal) delete req.headers['x-teamcodex-status-identity'];
    if (consumeDeploymentDrain(req, res, isLocal)) return;
    if (consumeCodexRecoveryReceipt(req, res, isLocal)) return;
    if (hasRecoveryMarker && recoveryAccountUuid == null) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Invalid Claude recovery routing marker.' },
      });
      return;
    }
    if (hasRecoveryMarker && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Claude recovery routing is local-only.' },
      });
      return;
    }
    if (req.url === '/teamclaude/rotate' && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Account rotation is local-only.' },
      });
      return;
    }
    if (req.url === '/teamclaude/reload' && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Quota reload is local-only.' },
      });
      return;
    }
    if (req.url === '/teamclaude/accounts/sync' && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Account sync is local-only.' },
      });
      return;
    }
    // Same for the Cursor OpenAI lane (its cursor-agent children dial localhost);
    // meaningless in other modes, so it is fenced whatever the provider.
    if (isCursorLanePath(req.url) && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'The TeamBuild lane is local-only.' },
      });
      return;
    }
    // The worker only ever sees loopback (this supervisor forwards to it), so
    // the operator-only reset-credit route must be fenced HERE, like rotate.
    if (req.url.split('?', 1)[0] === '/teamclaude/codex/reset-credit' && !isLocal) {
      rejectPublicRequest(req, res, 403, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'permission_error', message: 'Reset credit redemption is local-only.' },
      });
      return;
    }
    if (config.proxy?.apiKey && !keyMatches(clientKey, config.proxy.apiKey)
      && !keyMatches(bearerKey, config.proxy.apiKey) && !isLocal && !remoteAuthorized) {
      rejectPublicRequest(req, res, 401, { 'content-type': 'application/json' }, {
        type: 'error',
        error: { type: 'authentication_error', message: 'Invalid proxy API key' },
      });
      return;
    }
    if (req.method === 'GET' && req.url === '/teamclaude/status') {
      res.setHeader('x-teamcodex-active-requests', String(activeRequests()));
      res.setHeader('x-teamcodex-source-hash', RUNTIME_SOURCE_HASH);
      res.setHeader('x-teamcodex-deployment-draining', deploymentDraining ? '1' : '0');
      // `remote on` refuses to open tailscale serve in front of a server without the remote gate.
      res.setHeader('x-teamproxy-remote', '1');
    }
    const contentLength = req.headers['content-length'];
    const bypassAdmission = req.method === 'GET'
      && req.url === '/teamclaude/status'
      && (contentLength == null || contentLength === '0')
      && req.headers['transfer-encoding'] == null;
    // A Cursor lane call belongs to a completion already admitted (and still counted as active): refusing it
    // would fail that completion instead of letting it finish before the swap.
    if (deploymentDraining && !bypassAdmission && !(isLocal && isCursorLanePath(req.url))) {
      rejectPublicRequest(
        req,
        res,
        503,
        { 'content-type': 'application/json', 'retry-after': '1' },
        { error: { type: 'overloaded_error', message: 'Proxy is draining for a verified deployment' } },
      );
      return;
    }
    if (!bypassAdmission && activePublicRequests >= maxPublicRequests) {
      rejectPublicRequest(
        req,
        res,
        429,
        { 'content-type': 'application/json', 'retry-after': '1' },
        { error: { type: 'overloaded_error', message: 'Proxy supervisor queue is full' } },
      );
      return;
    }
    if (!bypassAdmission) activePublicRequests += 1;
    let requestBufferedBytes = 0;
    let released = bypassAdmission;
    const reserveRequestBytes = bytes => {
      const bufferedBytes = bytes * 2;
      if (bufferedBytes > maxBufferedRequestBytes - activeBufferedRequestBytes) return false;
      activeBufferedRequestBytes += bufferedBytes;
      requestBufferedBytes += bufferedBytes;
      return true;
    };
    const release = () => {
      if (released) return;
      released = true;
      activePublicRequests -= 1;
      activeBufferedRequestBytes -= requestBufferedBytes;
      requestBufferedBytes = 0;
    };
    res.once('finish', release);
    res.once('close', release);
    handlePublicRequest(req, res, reserveRequestBytes).catch(err => {
      if (!res.headersSent && !res.destroyed) {
        res.writeHead(502, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { type: 'proxy_error', message: err.message } }));
      } else if (!res.destroyed) {
        res.destroy(err);
      }
    });
  });
  // Only the process that actually claimed the state file may remove it. A start
  // that loses the port race (EADDRINUSE against an already-running server) exits
  // through this handler too, and deleting the LIVE server's state file there
  // would strip findRunningServer of its recorded-port leg — the very thing that
  // keeps a server discoverable after its config port was edited.
  let ownsStateFile = false;
  process.once('exit', () => {
    if (ownsStateFile) {
      try { unlinkSync(statePath); } catch {}
    }
    // `worker?.exitCode == null` is true when worker is null (undefined == null),
    // so the optional chain alone would send us into kill() on a null worker.
    if (worker && worker.exitCode == null) {
      try { worker.kill('SIGKILL'); } catch {}
    }
  });

  function bufferRequest(req, reserveRequestBytes) {
    return new Promise((resolve, reject) => {
      const chunks = [];
      let size = 0;
      let settled = false;
      let timer = null;
      const cleanup = () => {
        if (timer) clearTimeout(timer);
        req.off('data', onData);
        req.off('end', onEnd);
        req.off('error', onError);
        req.off('aborted', onAborted);
      };
      const settle = (fn, value) => {
        if (settled) return;
        settled = true;
        cleanup();
        fn(value);
      };
      const onData = chunk => {
        size += chunk.length;
        if (size > maxRequestBytes) {
          chunks.length = 0;
          req.pause();
          const err = new Error('Request body too large');
          err.statusCode = 413;
          err.closeConnection = true;
          settle(reject, err);
          return;
        }
        if (!reserveRequestBytes(chunk.length)) {
          chunks.length = 0;
          req.pause();
          const err = new Error('Proxy supervisor queue is full');
          err.statusCode = 429;
          err.errorType = 'overloaded_error';
          err.closeConnection = true;
          settle(reject, err);
          return;
        }
        chunks.push(chunk);
      };
      const onEnd = () => settle(resolve, Buffer.concat(chunks));
      const onError = err => settle(reject, err);
      const onAborted = () => settle(reject, new Error('Client disconnected'));
      const onTimeout = () => {
        chunks.length = 0;
        req.pause();
        const err = new Error('Request body timed out');
        err.statusCode = 408;
        err.closeConnection = true;
        settle(reject, err);
      };
      req.on('data', onData);
      req.once('end', onEnd);
      req.once('error', onError);
      req.once('aborted', onAborted);
      timer = setTimeout(onTimeout, requestBodyTimeoutMs);
      timer.unref();
    });
  }

  function waitForWorker(res) {
    if (workerReady && workerPort && worker) {
      return Promise.resolve({ worker, port: workerPort });
    }
    return new Promise(resolve => {
      let timer = null;
      const settle = target => {
        if (!workerWaiters.delete(waiter)) return;
        if (timer !== null) clearTimeout(timer);
        res.removeListener('close', onClose);
        resolve(target);
      };
      const onClose = () => settle(null);
      const waiter = { resolve: settle, res };
      workerWaiters.add(waiter);
      res.once('close', onClose);
      timer = setTimeout(() => settle(null), workerReadyTimeoutMs);
      timer.unref?.();
    });
  }

  function clientAgent(req) {
    let agent = clientAgents.get(req.socket);
    if (agent) return agent;
    agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
    clientAgents.set(req.socket, agent);
    req.socket.once('close', () => agent.destroy());
    return agent;
  }

  function resetClientAgent(req) {
    const agent = clientAgents.get(req.socket);
    if (agent) agent.destroy();
    clientAgents.delete(req.socket);
  }

  function wakeWorkerWaiters() {
    const target = workerReady && workerPort && worker
      ? { worker, port: workerPort }
      : null;
    for (const waiter of workerWaiters) {
      waiter.resolve(target);
    }
  }

  // cursor mode: the public port also takes cursor-agent's h2c agent stream,
  // tunnelled to the worker's h2c listener (h2cSniffer); HTTP/1.1 still lands on
  // `listener`. Elsewhere the public server IS `listener`.
  let workerH2Port = null;
  const cursorSniffer = isCursorMode(config)
    ? h2cSniffer(listener, () => (workerReady && worker ? workerH2Port : null))
    : null;
  const publicServer = cursorSniffer ? h2cFrontServer(listener, cursorSniffer) : listener;
  let publicServerV6 = null;

  function closePublicListener(force = false) {
    try { publicServer.close(); } catch {}
    if (publicServer !== listener) try { listener.close(); } catch {} // stops its connection-tracking interval
    try { publicServerV6?.close(); } catch {}
    workerReady = false;
    workerPort = null;
    wakeWorkerWaiters();
    if (force) {
      listener.closeAllConnections?.();
      cursorSniffer?.destroyTunnels();
    }
  }

  async function handlePublicRequest(req, res, reserveRequestBytes) {
    let body;
    try {
      body = await bufferRequest(req, reserveRequestBytes);
    } catch (err) {
      if (!res.headersSent && !res.destroyed) {
        const headers = { 'content-type': 'application/json' };
        if (err.statusCode === 429) headers['retry-after'] = '1';
        if (err.closeConnection) {
          headers.connection = 'close';
          res.shouldKeepAlive = false;
          res.once('finish', () => req.destroy());
        }
        res.writeHead(err.statusCode || 400, headers);
        res.end(JSON.stringify({
          error: { type: err.errorType || 'invalid_request_error', message: err.message },
        }));
      }
      return;
    }
    await forwardToWorker(req, res, body, 0);
  }

  async function forwardToWorker(req, res, body, attempt) {
    const target = await waitForWorker(res);
    if (!target) {
      // Woken with no worker (shutdown cleared readiness, or the client left).
      // Never leave a live client hanging with no response — it would sit
      // through the whole shutdown grace period.
      if (!res.destroyed && !res.headersSent) {
        res.writeHead(503, { 'content-type': 'application/json', 'retry-after': '1' });
        res.end(JSON.stringify({
          type: 'error',
          error: { type: 'overloaded_error', message: 'Proxy is restarting; retry shortly.' },
        }));
      } else if (!res.destroyed) {
        res.destroy();
      }
      return;
    }
    if (res.destroyed) return;

    await new Promise(resolve => {
      let responseStarted = false;
      let settled = false;
      let clientGone = false; // the CLIENT aborted — any upstream error is self-inflicted
      let sseFramer = null; // set when relaying an SSE response with streamRecovery on
      let recoverySseTracker = null; // tracks Codex terminal events without changing raw relay bytes
      let streamIdleTimer = null;
      let drainCleanup = null;
      const replaySafe = req.method === 'GET' || req.method === 'HEAD' || req.method === 'OPTIONS';
      const recoveryIdentity = req.method === 'POST' && isCodexResponsesPath(req.url)
        ? codexRecoveryIdentity(req.headers, body)
        : null;
      let workerConnectionEstablished = false;
      const connectionHeaders = connectionHeaderNames(req.headers.connection);
      const headers = {};
      for (const [key, value] of Object.entries(req.headers)) {
        const lowerKey = key.toLowerCase();
        if (SUPERVISOR_HOP_BY_HOP_HEADERS.has(lowerKey) || connectionHeaders.has(lowerKey)) continue;
        headers[key] = value;
      }
      headers.host = `127.0.0.1:${target.port}`;
      headers.connection = 'keep-alive';
      headers['content-length'] = String(body.length);
      const upstreamReq = http.request({
        host: '127.0.0.1',
        port: target.port,
        path: req.url,
        method: req.method,
        headers,
        agent: clientAgent(req),
      });

      const clearRelayTimers = () => {
        if (streamIdleTimer !== null) {
          clearTimeout(streamIdleTimer);
          streamIdleTimer = null;
        }
        drainCleanup?.();
      };

      const armStreamIdle = upstreamRes => {
        if (streamIdleTimer !== null) clearTimeout(streamIdleTimer);
        streamIdleTimer = setTimeout(() => {
          streamIdleTimer = null;
          const err = new Error(`Proxy worker SSE idle timeout after ${streamIdleTimeoutMs}ms`);
          err.code = 'ETIMEDOUT';
          upstreamRes.destroy(err);
        }, streamIdleTimeoutMs);
        streamIdleTimer.unref?.();
      };

      const waitForPublicDrain = upstreamRes => {
        if (drainCleanup) return;
        if (streamIdleTimer !== null) {
          clearTimeout(streamIdleTimer);
          streamIdleTimer = null;
        }
        let timer = null;
        const cleanup = () => {
          res.removeListener('drain', onDrain);
          res.removeListener('close', onClose);
          if (timer !== null) clearTimeout(timer);
          if (drainCleanup === cleanup) drainCleanup = null;
        };
        const onDrain = () => {
          cleanup();
          armStreamIdle(upstreamRes);
          upstreamRes.resume();
        };
        const onClose = () => cleanup();
        drainCleanup = cleanup;
        res.once('drain', onDrain);
        res.once('close', onClose);
        timer = setTimeout(() => {
          cleanup();
          const err = new Error(`Public SSE drain timeout after ${streamIdleTimeoutMs}ms`);
          err.code = 'ETIMEDOUT';
          upstreamRes.destroy(err);
          if (!res.destroyed) res.destroy(err);
        }, streamIdleTimeoutMs);
        timer.unref?.();
      };

      const retryOrFail = err => {
        if (settled) return;
        clearRelayTimers();
        settled = true;
        if (!clientGone && responseStarted && recoveryIdentity
            && !recoverySseTracker?.sawTerminal) {
          storeCodexRecoveryReceipt(recoveryIdentity);
        }
        // The client went away: OUR close handler destroyed the upstream leg,
        // so this error is self-inflicted. The worker is healthy — recycling
        // it here would let one aborted terminal (a single Esc during the
        // seconds-long first-byte wait) SIGKILL the shared worker and cut
        // every other terminal's in-flight stream.
        if (clientGone || res.destroyed) {
          resolve();
          return;
        }
        if (responseStarted) {
          // The worker died mid-response. A framed SSE relay only ever forwarded
          // whole events, so the client's response can still be ENDED with a
          // well-formed retryable `overloaded_error` event — Claude Code retries
          // that by itself, where a destroyed socket fails the whole turn.
          // Non-SSE (or terminal already delivered / opt-out) keeps the honest
          // legacy destroy.
          if (sseFramer && !sseFramer.passthrough && !res.destroyed && !res.writableEnded) {
            console.error('[TeamClaude] Proxy worker died mid-stream; ending client response with a retryable error event.');
            res.end(sseFramer.sawTerminal
              ? undefined
              : sseErrorEvent('TeamClaude: proxy worker restarted mid-response; the response is incomplete — please retry.'));
          } else if (!res.destroyed) {
            // Non-SSE, opt-out, or framing degraded to passthrough (an
            // injection could land mid-event): the honest legacy destroy.
            res.destroy(err);
          }
          resolve();
          return;
        }
        if (target.worker === worker) {
          resetClientAgent(req);
          // One relay socket failed; that is evidence about this connection,
          // not the shared worker process. Its exit event or the independent
          // HTTP+IPC health path owns global replacement decisions.
          if (target.worker.exitCode != null || !target.worker.connected) {
            workerReady = false;
            workerPort = null;
          }
        }
        if (!stopping && !res.destroyed
            && (replaySafe || !workerConnectionEstablished)
            && attempt < 3) {
          // A rejection here (bad forwarded header, synchronous http.request
          // option error) must still settle the outer promise. Without the
          // rejection arm the awaiting frame never returns, the client hangs,
          // and the unhandled rejection takes down the supervisor that owns
          // the public port and every in-flight stream.
          forwardToWorker(req, res, body, attempt + 1).then(resolve, retryErr => {
            if (!res.headersSent && !res.destroyed) {
              res.writeHead(502, { 'content-type': 'application/json' });
              res.end(JSON.stringify({
                error: { type: 'proxy_error', message: retryErr?.message || 'Proxy worker unavailable' },
              }));
            } else if (!res.destroyed) {
              res.destroy(retryErr);
            }
            resolve();
          });
          return;
        }
        if (!res.headersSent && !res.destroyed) {
          if (workerConnectionEstablished) storeCodexRecoveryReceipt(recoveryIdentity);
          res.writeHead(502, { 'content-type': 'application/json' });
          res.end(JSON.stringify({
            error: {
              type: 'proxy_error',
              message: attempt > 0
                ? `Proxy worker died on ${attempt + 1} consecutive attempts; the request was replayed and still failed`
                : (!replaySafe && workerConnectionEstablished
                  ? 'Proxy worker failed after dispatch; request was not replayed'
                  : 'Proxy worker unavailable'),
            },
          }));
        }
        resolve();
      };

      upstreamReq.once('socket', socket => {
        if (!socket.connecting) {
          workerConnectionEstablished = true;
          return;
        }
        socket.once('connect', () => { workerConnectionEstablished = true; });
      });
      upstreamReq.once('response', upstreamRes => {
        responseStarted = true;
        if (res.destroyed) {
          upstreamRes.destroy();
          resolve();
          return;
        }
        const responseConnectionHeaders = connectionHeaderNames(upstreamRes.headers.connection);
        const responseHeaders = {};
        for (const [key, value] of Object.entries(upstreamRes.headers)) {
          const lowerKey = key.toLowerCase();
          if (lowerKey === CODEX_RECOVERY_SESSION_HEADER) {
            const invocationId = req.headers[CODEX_INVOCATION_HEADER];
            if (req.method === 'POST' && isCodexResponsesPath(req.url)
                && isCodexInvocationId(invocationId) && isCodexSessionId(value)) {
              storeCodexRecoveryReceipt({ invocationId, sessionId: value });
            }
            continue;
          }
          if (SUPERVISOR_HOP_BY_HOP_HEADERS.has(lowerKey)
              || responseConnectionHeaders.has(lowerKey)) continue;
          responseHeaders[key] = value;
        }
        res.writeHead(upstreamRes.statusCode || 502, responseHeaders);
        if (isEventStream(upstreamRes.headers['content-type'])) {
          const encoded = String(upstreamRes.headers['content-encoding'] || '')
            .split(',')
            .some(encoding => encoding.trim() && encoding.trim().toLowerCase() !== 'identity');
          const framer = streamRecovery && !encoded ? new SseFramer() : null;
          sseFramer = framer;
          // A tracker of its own holds a partial frame (a Codex response.created echoes instructions and tools,
          // MiBs): its bytes count against the supervisor's buffered-bytes budget and go back when the response
          // closes. Frame scanning (not the raw scan) also knows a data-only {"type":"response.completed"}.
          recoverySseTracker?.dispose();
          recoverySseTracker = recoveryIdentity && !encoded
            ? (framer || new SseFramer({
                reserveBytes: bytes => {
                  if (bytes > maxBufferedRequestBytes - activeBufferedRequestBytes) return false;
                  activeBufferedRequestBytes += bytes;
                  return true;
                },
                releaseBytes: bytes => { activeBufferedRequestBytes -= bytes; },
              }))
            : null;
          if (recoverySseTracker && recoverySseTracker !== framer) {
            const tracker = recoverySseTracker;
            res.once('close', () => tracker.dispose());
          }
          armStreamIdle(upstreamRes);
          upstreamRes.on('data', chunk => {
            armStreamIdle(upstreamRes);
            if (recoverySseTracker && recoverySseTracker !== framer && !res.destroyed) {
              const tracked = recoverySseTracker.push(chunk);
              if (tracked) recoverySseTracker.releaseForwarded(tracked.length);
            }
            const bytes = framer ? framer.push(chunk) : chunk;
            // writableEnded guard: retryOrFail may have already ENDED this
            // response (graceful injection); a straggler chunk must not
            // write-after-end (uncaught ERR_STREAM_WRITE_AFTER_END).
            if (!bytes || bytes.length === 0 || res.destroyed || res.writableEnded) return;
            if (!res.write(bytes)) {
              upstreamRes.pause();
              waitForPublicDrain(upstreamRes);
            }
          });
          upstreamRes.once('end', () => {
            if (settled) return;
            clearRelayTimers();
            settled = true;
            if (recoveryIdentity && recoverySseTracker && !recoverySseTracker.sawTerminal) {
              storeCodexRecoveryReceipt(recoveryIdentity);
            }
            if (!res.destroyed && !res.writableEnded) {
              // Clean worker end. The worker's own recovery already injects on
              // truncation, so relay as-is; flush any un-framed tail (possible
              // only when the worker ran with recovery off) for byte fidelity.
              res.end(framer?.pending.length ? framer.pending : undefined);
            }
            resolve();
          });
        } else {
          upstreamRes.pipe(res);
          upstreamRes.once('end', () => {
            if (settled) return;
            settled = true;
            resolve();
          });
        }
        upstreamRes.once('error', retryOrFail);
        upstreamRes.once('aborted', () => retryOrFail(new Error('Proxy worker response aborted')));
      });
      upstreamReq.once('error', retryOrFail);
      res.once('close', () => {
        clearRelayTimers();
        if (!res.writableEnded) {
          clientGone = true; // must be set BEFORE the destroy surfaces as an 'error'
          upstreamReq.destroy();
        }
      });
      upstreamReq.end(body);
    });
  }

  function launchWorker() {
    if (stopping) return;
    workerReady = false;
    workerPort = null;
    const childEnv = {
      ...process.env,
      [SUPERVISED_WORKER_ENV]: '1',
      [SUPERVISOR_PID_ENV]: String(process.pid),
      [LIFECYCLE_ID_ENV]: lifecycleId,
    };
    // The `agy`/`grok` prefix keeps the worker in that mode even under an entry
    // point that clears TEAMCLAUDE_PROVIDER (src/teamclaude.js).
    const child = fork(process.argv[1], isAgyMode(config) ? ['agy', 'server']
      : isGrokMode(config) ? ['grok', 'server'] : isCursorMode(config) ? ['cursor', 'server'] : ['server'], {
      env: childEnv,
      stdio: ['inherit', 'inherit', 'inherit', 'ipc'],
    });
    worker = child;
    let becameReady = false;

    child.on('message', message => {
      if (message?.type === 'teamcodex:pong') {
        // Resolved even for a worker we have since replaced: pingWorker's own
        // waiter map is the authority, and a stale id simply has no waiter.
        pongWaiters.get(message.id)?.();
        return;
      }
      if (child !== worker) return;
      if (message?.type === 'teamcodex:shutdown') {
        requestShutdown({ workerWillExit: true });
        return;
      }
      if ((message?.type === 'teamcodex:h2-streams' || message?.type === 'teamcodex:draining-ack')
          && Number.isFinite(message.count)) {
        workerH2Streams = Math.max(0, Math.floor(message.count));
        if (message.type === 'teamcodex:draining-ack') releaseDrainWaiters(message.draining);
        return;
      }
      if (message?.type === 'teamcodex:capacity'
          && Number.isFinite(message.maxPublicRequests)) {
        maxPublicRequests = Math.max(0, Math.floor(message.maxPublicRequests));
        return;
      }
      if (message?.type !== 'teamcodex:ready' || !message.internalPort) return;
      if (Number.isFinite(message.maxPublicRequests)) {
        maxPublicRequests = Math.max(0, Math.floor(message.maxPublicRequests));
      }
      becameReady = true;
      workerReady = true;
      workerPort = message.internalPort;
      workerH2Port = message.internalH2Port ?? null;
      workerH2Streams = 0; // a new worker starts with none
      if (deploymentDraining) tellWorkerDraining();
      hasBeenReady = true;
      healthFailures = 0;
      writeServerState({
        pid: process.pid,
        workerPid: child.pid,
        port,
        startedAt: new Date().toISOString(),
        config: getConfigPath(),
        lifecycle: {
          version: 1,
          id: lifecycleId,
          supervisor: readProcessIdentity(process.pid),
          worker: readProcessIdentity(child.pid),
        },
      }).then(() => { ownsStateFile = true; }, () => {});
      clearTimeout(stableTimer);
      stableTimer = setTimeout(() => { restartCount = 0; }, 5_000);
      stableTimer.unref?.();
      wakeWorkerWaiters();
    });

    child.once('error', err => {
      console.error(`[TeamClaude] Failed to start proxy worker: ${err.message}`);
    });

    child.once('exit', (code, signal) => {
      if (child === worker) {
        worker = null;
        workerReady = false;
        workerPort = null;
        workerH2Streams = 0; // its h2 streams died with it
      }
      clearTimeout(stableTimer);
      if (stopping) {
        // Give in-flight SSE relays a beat to finish their graceful
        // mid-stream error injection (retryOrFail ends those responses off the
        // worker socket's error event), then force-close any lingering idle
        // keep-alive client connections — otherwise a gracefully ENDED (not
        // destroyed) response leaves its socket idling and holds the
        // supervisor's event loop open well past the shutdown grace period.
        // unref'd: if nothing lingers, the process exits without waiting.
        const lingerSweep = setTimeout(() => closePublicListener(true), 150);
        lingerSweep.unref?.();
        finish(0);
        return;
      }
      if (!hasBeenReady && !becameReady) {
        closePublicListener(true);
        finish(code ?? 1);
        return;
      }

      restartCount += 1;
      const backoffMs = Math.min(100 * (2 ** (restartCount - 1)), 2_000);
      console.error(
        `[TeamClaude] Proxy worker stopped (${signal || `exit ${code}`}); restarting in ${backoffMs}ms.`,
      );
      restartTimer = setTimeout(launchWorker, backoffMs);
    });
  }

  /**
   * IPC round trip to the worker. A pong proves the worker's event loop is
   * RUNNING, which an HTTP probe cannot distinguish from "the loop is fine but
   * the host is starved" — and it never touches the busy listener.
   */
  function pingWorker(child, timeoutMs) {
    return new Promise(resolve => {
      if (!child || child.exitCode != null || !child.connected) {
        resolve(false);
        return;
      }
      const id = ++pingSeq;
      let done = false;
      const settle = alive => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        pongWaiters.delete(id);
        resolve(alive);
      };
      const timer = setTimeout(() => settle(false), timeoutMs);
      timer.unref?.();
      pongWaiters.set(id, () => settle(true));
      try {
        child.send({ type: 'teamcodex:ping', id }, err => {
          if (err) settle(false);
        });
      } catch {
        settle(false);
      }
    });
  }

  async function recycleUnhealthyWorker(checkedWorker, broken) {
    if (recycleInFlight || stopping || checkedWorker !== worker) return;
    recycleInFlight = true;
    try {
      const stallAtPing = loopStall.read();
      const ipcAlive = await pingWorker(checkedWorker, workerPingTimeoutMs);
      if (stopping || checkedWorker !== worker) return;
      const action = unhealthyWorkerAction({
        broken,
        ipcAlive,
        selfStallMs: loopStall.read() - stallAtPing,
        timeoutMs: workerPingTimeoutMs,
        tickMs: loopStall.tickMs,
      });
      if (action === 'keep') {
        // Killing here would destroy every in-flight turn to fix nothing: the
        // loop answers, and the replacement inherits the same starved host.
        if (Date.now() - contentionNoticeAt >= 60_000) {
          contentionNoticeAt = Date.now();
          console.error('[TeamClaude] Proxy worker death is uncorroborated under host contention; keeping it.');
        }
        return;
      }
      workerReady = false;
      workerPort = null;
      if (action === 'drain') {
        console.error(`[TeamClaude] Proxy worker listener is broken while its event loop runs; draining it (${workerRecycleGraceMs}ms grace).`);
        checkedWorker.kill('SIGTERM');
        const escalate = setTimeout(() => {
          if (checkedWorker.exitCode == null) checkedWorker.kill('SIGKILL');
        }, workerRecycleGraceMs);
        escalate.unref?.();
        return;
      }
      console.error(`[TeamClaude] Proxy worker failed ${workerHealthFailureThreshold} health checks and does not answer IPC; restarting it.`);
      if (checkedWorker.exitCode == null) checkedWorker.kill('SIGKILL');
    } finally {
      recycleInFlight = false;
    }
  }

  function checkWorkerHealth() {
    if (stopping || healthInFlight || recycleInFlight
        || !workerReady || !workerPort || !worker) return;
    const checkedWorker = worker;
    const checkedPort = workerPort;
    const stallAtStart = loopStall.read();
    healthInFlight = true;
    let settled = false;
    const finishCheck = (healthy, failure) => {
      if (settled) return;
      settled = true;
      healthInFlight = false;
      if (checkedWorker !== worker || stopping) return;
      const verdict = healthProbeVerdict({
        ok: healthy,
        failure,
        selfStallMs: loopStall.read() - stallAtStart,
        timeoutMs: workerHealthTimeoutMs,
        tickMs: loopStall.tickMs,
      });
      if (verdict === 'healthy') {
        healthFailures = 0;
        return;
      }
      // 'inconclusive': we were frozen ourselves. Neither a strike nor a reset —
      // the probe simply carries no information about the worker.
      if (verdict === 'inconclusive') return;
      if (verdict === 'broken') {
        healthFailures = 0;
        void recycleUnhealthyWorker(checkedWorker, true);
        return;
      }
      healthFailures += 1;
      if (healthFailures < workerHealthFailureThreshold) return;
      healthFailures = 0;
      void recycleUnhealthyWorker(checkedWorker, false);
    };
    const healthReq = http.get({
      host: '127.0.0.1',
      port: checkedPort,
      path: '/teamclaude/status',
      agent: false,
    }, healthRes => {
      healthRes.resume();
      // A non-200 answer is the listener actively saying something wrong; a
      // stalled supervisor cannot fabricate that, so it is never discounted.
      healthRes.once('end', () => finishCheck(
        healthRes.statusCode === 200,
        healthRes.statusCode === 200 ? undefined : PROBE_BROKEN,
      ));
      healthRes.once('error', () => finishCheck(false));
      healthRes.once('aborted', () => finishCheck(false));
    });
    healthReq.setTimeout(workerHealthTimeoutMs, () => {
      const err = new Error('Proxy worker health check timed out');
      err.code = 'ETIMEDOUT';
      healthReq.destroy(err);
    });
    healthReq.once('error', err => finishCheck(false, probeFailureKind(err)));
  }

  function requestShutdown({ workerWillExit = false } = {}) {
    if (stopping) return;
    stopping = true;
    workerReady = false;
    workerPort = null;
    clearTimeout(restartTimer);
    clearTimeout(stableTimer);
    clearInterval(healthTimer);
    clearTimeout(deploymentDrainTimer);
    closePublicListener();
    if (!worker) {
      finish(0);
      return;
    }
    if (!workerWillExit) worker.kill('SIGTERM');
    forceTimer = setTimeout(() => {
      if (worker) worker.kill('SIGKILL');
    }, 6_000);
    forceTimer.unref?.();
  }

  const exitCode = await new Promise(resolve => {
    finish = code => {
      clearTimeout(restartTimer);
      clearTimeout(stableTimer);
      clearInterval(healthTimer);
      clearTimeout(forceTimer);
      clearTimeout(deploymentDrainTimer);
      loopStall.stop();
      resolve(code);
    };
    // Drop the bind-time diagnosis once we own the port. Left attached, any
    // later server error (EMFILE, ENOBUFS under load) would be reported as
    // "port already in use" and exit the supervisor mid-stream.
    const onListenError = err => {
      handleServerListenError(err, port);
    };
    publicServer.once('error', onListenError);
    // proxy.host pins the bind address (app installs use 127.0.0.1); unset keeps all interfaces.
    const host = typeof config?.proxy?.host === 'string' ? config.proxy.host.trim() : '';
    // cursor: `localhost` binds both loopbacks explicitly (cursor-agent tries ::1 first).
    const bindHost = cursorSniffer && host === 'localhost' ? '127.0.0.1' : host;
    if (cursorSniffer && (host === '0.0.0.0' || host === '::')) {
      console.error(`[TeamBuild] proxy.host ${host} exposes the pool beyond this machine; cursor-agent only needs localhost.`
        + (host === '0.0.0.0' ? ' 0.0.0.0 does not listen on ::1, so cursor-agent\'s h2 (localhost) connection cannot reach it.' : ''));
    }
    publicServer.listen(...(bindHost ? [port, bindHost] : [port]), () => {
      publicServer.removeListener('error', onListenError);
      publicServer.on('error', err => {
        console.error(
          `[TeamClaude] Public listener runtime error${err.code ? ` (${err.code})` : ''}: ${err.message}`,
        );
      });
      // cursor-agent reaches `localhost` over ::1 first and its h2 agent stream
      // never falls back to IPv4, so a loopback-pinned cursor pool listens there too.
      if (cursorSniffer && (host === '127.0.0.1' || host === 'localhost')) {
        publicServerV6 = net.createServer(cursorSniffer);
        publicServerV6.on('error', err => {
          console.error(`[TeamBuild] Could not also listen on [::1]:${port} (${err.code || err.message}); `
            + 'cursor-agent may not reach the proxy over localhost.');
        });
        publicServerV6.listen(port, '::1');
      }
      launchWorker();
      healthTimer = setInterval(checkWorkerHealth, workerHealthIntervalMs);
      healthTimer.unref?.();
    });
    for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
      // `hc kill` (the launchd restart) hangs up first; without SIGHUP the supervisor died on the spot, leaving the
      // state file and cutting its clients. (`reload` signals the worker, never the supervisor.)
      process.once(signal, () => {
        supervisorEvent(`[TeamClaude] Supervisor received ${signal}; stopping`);
        requestShutdown();
      });
    }
  });

  await clearServerState();
  process.exitCode = exitCode;
}

async function proxyWorkerCommand() {
  const config = await loadOrCreateConfig();
  // Activity log `<config>.events.log` (teed again once the TUI takes the console).
  const workerEvent = teeConsoleToEventLog('worker');
  process.on('exit', code => workerEvent(`[TeamClaude] Worker exit ${code}`));
  config.lifecycleId = process.env[LIFECYCLE_ID_ENV] || null;
  // Normalize by the FULL codex-mode signal (subcommand OR inherited env, see
  // isCodexMode): createProxyServer keys on config.provider, and a supervised
  // worker only carries the env var.
  if (!config.provider && isCodexMode(config)) config.provider = 'codex';
  if (!config.provider && isAgyMode(config)) config.provider = 'agy';
  if (!config.provider && isGrokMode(config)) config.provider = 'grok';
  if (!config.provider && isCursorMode(config)) config.provider = 'cursor';
  const codexMode = isCodexMode(config);
  const agyMode = config.provider === 'agy';
  const grokMode = config.provider === 'grok';
  const cursorMode = config.provider === 'cursor';
  const dedicatedMode = agyMode ? 'agy' : grokMode ? 'grok' : cursorMode ? 'cursor' : null;

  // --log-to <dir>
  const logTo = argValue('--log-to');
  if (logTo) config.logDir = logTo;

  // proxy.allowNoAccounts (app installs): stay up with no accounts until the first login's SIGHUP adds one.
  const allowNoAccounts = config.proxy?.allowNoAccounts === true;
  if (config.accounts.length === 0 && !allowNoAccounts) {
    console.error('No accounts configured.\n');
    console.error('Add an account first:');
    if (codexMode) {
      console.error('  teamcodex codex login      Isolated Codex OAuth login');
      console.error('  teamcodex codex import     Import the current Codex login');
    } else if (agyMode) {
      console.error('  teamagy import             Import the local agy login (macOS keychain)');
      console.error('  teamagy login              Google sign-in for another account');
    } else if (grokMode) {
      console.error('  teamgrok login             xAI sign-in (device code) for an account');
      console.error('  teamgrok import            Import the local grok login (~/.grok/auth.json)');
    } else if (cursorMode) {
      console.error('  teambuild login           Cursor sign-in (browser) for an account');
      console.error('  teambuild import          Import the local cursor-agent login');
    } else {
      console.error(`  ${cliName(config)} import          Import from Claude Code`);
      console.error(`  ${cliName(config)} login           OAuth login via browser`);
      console.error(`  ${cliName(config)} login --api     Add an API key`);
    }
    process.exit(1);
  }

  const accounts = await resolveAccounts(config);
  if (accounts.length === 0 && !(allowNoAccounts && config.accounts.length === 0)) {
    console.error('No valid accounts after initialization');
    process.exit(1);
  }

  const threshold = config.switchThreshold || 0.99;
  // An explicit numeric `reevalIntervalMs: 0` (or any number <= 0) disables the
  // 5-minute periodic account re-switching. Require a finite number so a
  // malformed value (false, "", "abc", null, ...) falls back to the default
  // rather than silently disabling switching.
  // grok and cursor keep server-side state per account, so their default never
  // re-prioritizes on a timer. agy follows Claude's 5-minute use-or-lose
  // re-evaluation (measured 2026-12-04: mid-conversation account switch passes
  // thoughtSignature/trajectory cleanly).
  const reevalIntervalMs = Number.isFinite(config.reevalIntervalMs)
    ? config.reevalIntervalMs
    : grokMode || cursorMode ? 0 : 5 * 60 * 1000;
  // Default per-account concurrency cap (max simultaneous in-flight requests an
  // account handles before load spreads to the next account). A per-account
  // `maxConcurrent` overrides this. Must be a positive number, else default 3.
  const maxConcurrentDefault = Number.isFinite(config.maxConcurrentPerAccount) && config.maxConcurrentPerAccount >= 1
    ? config.maxConcurrentPerAccount
    : 3;
  // Hard cap on the overflow wait-queue (requests waiting for a free slot when
  // every account is at its cap). Bounds memory/FDs under a request flood.
  const overflowQueueMaxDepth = Number.isFinite(config.overflowQueueMaxDepth) && config.overflowQueueMaxDepth >= 0
    ? config.overflowQueueMaxDepth
    : 256;
  const accountManager = new AccountManager(accounts, threshold, reevalIntervalMs, maxConcurrentDefault, overflowQueueMaxDepth);
  if (agyMode) {
    accountManager.agyOAuth = await agyOAuthForServer(config);
    // invalid_client on a refresh: drop the cached client and resolve it again
    // (a hand-edited secret on disk wins over a fresh binary probe).
    accountManager.agyOAuthRecover = async rejectedSecret => {
      const disk = await loadConfig().catch(() => null);
      if (disk?.provider === 'agy') {
        config.agyOAuthClientId = disk.agyOAuthClientId;
        config.agyOAuthClientSecret = disk.agyOAuthClientSecret;
      }
      const { clientId, clientSecret } = await ensureAgyOAuthClient(config, null, { rejectedSecret });
      return { clientId, clientSecret, tokenUrl: config.agyTokenUrl || undefined };
    };
  }
  if (grokMode) {
    accountManager.grokOAuth = {
      clientId: config.grokOAuthClientId || GROK_CLIENT_ID,
      tokenUrl: config.grokTokenUrl || undefined,
    };
  }
  // Token endpoints a test points at a fake upstream (like grokTokenUrl/agyTokenUrl).
  accountManager.anthropicTokenUrl = config.anthropicTokenUrl || undefined;
  accountManager.codexTokenUrl = config.codexTokenUrl || undefined;

  // Restore the last run's quota snapshot so a restart doesn't blank the
  // dashboard (quota otherwise lives only in memory and is re-learned from
  // traffic). Stale-safe: the proxy takes no traffic while down, expired
  // windows are lazily swept, and a still-future throttle is re-applied.
  const quotaCache = await readQuotaCache();
  if (quotaCache?.accounts) {
    accountManager.importQuotaState(quotaCache.accounts);
    // Restore the active-account marker too (identity by name) so the sticky
    // primary — and its warm prompt cache — carries across the restart.
    const cur = quotaCache.currentAccount
      && accountManager.accounts.find(a => a.name === quotaCache.currentAccount);
    if (cur) accountManager.currentIndex = cur.index;
    // The manual pick survives a restart while that account can still serve.
    accountManager.restoreManual(quotaCache.manualAccount);
    console.log(`[TeamClaude] Restored quota snapshot for ${quotaCache.accounts.length} account(s)`);
  }
  // Pools without the re-evaluation timer (grok, cursor) never re-pick on
  // their own: start on the configured priority account.
  accountManager.applyStartupPriority();
  const quotaSnapshot = () => ({
    savedAt: new Date().toISOString(),
    currentAccount: accountManager.accounts[accountManager.currentIndex]?.name || null,
    manualAccount: accountManager.exportManual(),
    accounts: accountManager.exportQuotaState(),
    // The committed warm-up probe template — persisting it lets forced
    // re-measure (TUI R) and warm-up probes work immediately after a restart,
    // before any traffic re-seeds a known-accepted request shape. (`server` is
    // initialized before this ever runs: the snapshot writers are registered
    // inside the listen callback.)
    probeTemplate: server.exportProbeTemplate?.() ?? null,
  });
  // The minute timer writes async (a Windows rename retry must not stall requests); the ledger and exit
  // writes stay sync and supersede any async write still in flight (config.js keeps the order).
  const saveQuotaSnapshot = () => writeQuotaCacheSync(quotaSnapshot());
  const saveQuotaSnapshotAsync = () => { writeQuotaCache(quotaSnapshot()); };

  // Persist refreshed tokens back to config (re-read from disk to avoid clobbering
  // accounts added externally, e.g. by `teamcodex import` while server is running)
  accountManager.onTokenRefresh(createTokenRefreshPersister(accountManager, config));

  // Persist the subscription-lapse flag the moment the request path flips it
  // (a subscription 403 sets it; a later 2xx on the account clears it), so a
  // restart restores the lapsed state instead of showing the account active
  // until the next failure. Same discipline as onTokenRefresh: re-read disk
  // (atomicConfigUpdate), match by identity (findConfigAccount), then mirror
  // the result into the long-lived in-memory config copy so a later TUI save
  // cannot resurrect the pre-change value.
  accountManager.onAccountFlag((account, disabled) => atomicConfigUpdate(diskConfig => {
    const cfgIdx = findConfigAccount(diskConfig, account);
    if (cfgIdx < 0) return;
    if (disabled) diskConfig.accounts[cfgIdx].subscriptionDisabled = true;
    else delete diskConfig.accounts[cfgIdx].subscriptionDisabled;
  }).then(() => {
    const memIdx = findConfigAccount(config, account);
    if (memIdx < 0) return;
    if (disabled) config.accounts[memIdx].subscriptionDisabled = true;
    else delete config.accounts[memIdx].subscriptionDisabled;
  }).catch(err => {
    console.error(`[TeamClaude] Failed to persist subscription flag for "${account.name}": ${err.message}`);
    throw err;
  }));
  accountManager.onAccountMetadata((account, metadata) => atomicConfigUpdate(diskConfig => {
    const cfgIdx = findConfigAccount(diskConfig, account);
    if (cfgIdx < 0) return;
    if (metadata) diskConfig.accounts[cfgIdx].subscriptionCancellation = metadata;
    else delete diskConfig.accounts[cfgIdx].subscriptionCancellation;
  }).then(() => {
    const memIdx = findConfigAccount(config, account);
    if (memIdx < 0) return;
    if (metadata) config.accounts[memIdx].subscriptionCancellation = metadata;
    else delete config.accounts[memIdx].subscriptionCancellation;
  }).catch(err => {
    console.error(`[TeamClaude] Failed to persist subscription metadata for "${account.name}": ${err.message}`);
    throw err;
  }));
  const port = config.proxy.port;
  const useTUI = process.stdout.isTTY && process.stdin.isTTY;

  let tui = null;
  let hooks = {};
  // The one account reload both TUI R and the live sync (SIGHUP, CLI changes) run.
  const syncPoolFromDisk = async diskConfig => {
    const changed = await syncAccountsFromDisk(diskConfig, config, accountManager);
    if (agyMode) adoptAgyClientFromConfig(accountManager, diskConfig); // first login after a client-less start
    return changed;
  };

  if (useTUI) {
    tui = new TUI({
      accountManager, config,
      eventLog: line => workerEvent(`[TUI] ${line}`), // key actions and R results the TUI says itself
      saveConfig: (snapshot, mutation) => atomicConfigUpdate(diskConfig => {
        applyTuiAccountMutation(diskConfig, snapshot, accountManager, mutation);
      }),
      syncAccounts: async () => {
        const diskConfig = await accountManager.readAfterAccountFlagWrites(() => loadConfig());
        if (!diskConfig) return 0;
        if (poolConfigMismatch(diskConfig.provider, dedicatedMode, true)) {
          throw new Error(`${getConfigPath()} now holds a "${diskConfig.provider ?? 'unset'}" provider config; not reloading it`);
        }
        return syncPoolFromDisk(diskConfig);
      },
      // R also forces a fleet-wide quota re-measure. `server` is assigned below
      // (before listen), and the TUI only starts inside the listen callback, so
      // this closure never runs before the binding is initialized.
      refreshQuota: () => server.refreshQuotaAll(),
      // s = use this account now (manual switchover), the same path as the footer's Enter.
      useAccount: account => server.useAccount(account),
      reauthenticate: async account => {
        if (account.provider === 'codex' || config.provider === 'codex') {
          const credentials = await loginCodexCredentials();
          return {
            credentials,
            profile: {
              accountUuid: credentials.accountUuid || credentials.accountId,
              email: credentials.email,
            },
          };
        }
        const credentials = await loginOAuth();
        const profile = await fetchProfile(credentials.accessToken);
        return { credentials, profile };
      },
      onQuit: () => {
        const closeWorker = () => server.close(() => process.exit(0));
        if (!process.connected) {
          closeWorker();
          return;
        }
        try {
          process.send({ type: 'teamcodex:shutdown' }, closeWorker);
        } catch {
          closeWorker();
        }
      },
    });
    hooks = {
      onRequestStart: (id, info) => tui.onRequestStart(id, info),
      onRequestRouted: (id, info) => tui.onRequestRouted(id, info),
      onRequestEnd: (id, info) => tui.onRequestEnd(id, info),
    };
  }

  // Claude surfaces rate limits after account failover instead of opening a
  // shared cooldown for every session. Preserve explicit operator settings.
  config.continuityMode ??= isCodexMode(config);
  // Live cursor h2 stream count → the supervisor (counted in x-teamcodex-active-requests for the drain).
  hooks.onCursorStreams = count => {
    try { if (process.connected) process.send({ type: 'teamcodex:h2-streams', count }); } catch { /* supervisor gone */ }
  };
  // Reset-credit ledger writes (pending intent before the consume POST and
  // the outcome right after) are persisted immediately: the periodic snapshot
  // is 60 s apart and the exit handler never runs on SIGKILL, so without this
  // a crash right after the backend consumed a credit would forget the
  // cooldown and let a restart redeem the same account again.
  hooks.onResetCreditLedger = () => {
    try {
      saveQuotaSnapshot();
    } catch (err) {
      console.error(`[TeamCodex] Reset credit ledger snapshot failed: ${err.message}`);
    }
  };
  // POST /teamclaude/accounts/sync runs the same account-only reload as SIGHUP (Windows has no SIGHUP).
  hooks.onAccountsSync = () => liveSync();
  // POST /teamproxy/accounts/<n>/… : the same config edit as the CLI, then the same live reload.
  hooks.onAccountAction = async (name, action, priority) => {
    let found = false;
    await atomicConfigUpdate(cfg => {
      const acct = cfg.accounts.find(a => a.name === name);
      if (acct) { found = true; applyAccountAction(acct, action, priority, cfg.accounts); }
    });
    if (found) await liveSync();
    return found;
  };
  hooks.teamproxyVersion = installedCommit();
  const server = createProxyServer(accountManager, config, hooks);
  let liveSyncChain = Promise.resolve();
  let queuedSync = null; // a sync that has not started yet already covers any later request
  // Account-only reload: keep the worker, sockets, affinity map, prompt caches,
  // and every in-flight response alive. Serializing requests avoids overlapping
  // remove/add passes when several CLI changes land together.
  const liveSync = () => {
    if (queuedSync) return queuedSync;
    const run = liveSyncChain.then(async () => {
      queuedSync = null; // from here on the disk is read: a later change needs a new run
      const diskConfig = await accountManager.readAfterAccountFlagWrites(() => loadConfig());
      if (!diskConfig) return;
      if (poolConfigMismatch(diskConfig.provider, dedicatedMode, true)) {
        throw new Error(`${getConfigPath()} now holds a "${diskConfig.provider ?? 'unset'}" provider config; not reloading it`);
      }
      await syncPoolFromDisk(diskConfig);
      // Not awaited: the accounts are applied now, and a slow quota probe must not hold the sync reply
      // (the CLI's wait would run out and report restart_required for a change that did land).
      if (codexMode || agyMode) server.refreshQuotaAll().catch(err => console.error(`[TeamClaude] Quota refresh after account sync failed: ${err.message}`));
      if (process.connected) {
        process.send({
          type: 'teamcodex:capacity',
          maxPublicRequests: publicRequestCapacity(config, accountManager.accounts),
        });
      }
      console.log('[TeamClaude] Applied account config without restarting the worker');
    });
    queuedSync = run;
    liveSyncChain = run.catch(() => {});
    return run;
  };
  process.on('SIGHUP', () => {
    liveSync().catch(err => {
      console.error(`[TeamClaude] Account config reload failed: ${err.message}`);
    });
  });
  // Restore the last run's committed probe template alongside the quota
  // snapshot, so forced re-measure (TUI R) and warm-up probes work on a
  // freshly restarted idle proxy — without this the template is memory-only
  // and R reports "no request has flowed" until real traffic re-seeds it.
  if (quotaCache?.probeTemplate && server.importProbeTemplate?.(quotaCache.probeTemplate)) {
    console.log('[TeamClaude] Restored warm-up probe template');
  }
  // Catch bind-time errors (e.g. EADDRINUSE) only. Once the socket is bound we
  // remove this handler so a later runtime 'error' isn't misreported as a
  // listen failure and exit the whole proxy.
  const onListenError = err => handleServerListenError(err, port);
  server.once('error', onListenError);
  // cursor-agent's agent stream is h2c: the supervisor tunnels those
  // connections to this loopback listener (see h2cSniffer).
  const internalH2Port = server.cursorH2
    ? await new Promise((resolve, reject) => {
      server.cursorH2.once('error', reject);
      server.cursorH2.listen(0, '127.0.0.1', () => resolve(server.cursorH2.address().port));
    })
    : null;

  server.listen(0, '127.0.0.1', () => {
    server.removeListener('error', onListenError);
    const address = server.address();
    if (process.connected && typeof address === 'object') {
      process.send({
        type: 'teamcodex:ready',
        port,
        internalPort: address.port,
        ...(internalH2Port ? { internalH2Port } : {}),
        maxPublicRequests: publicRequestCapacity(config, accountManager.accounts),
      });
    }
    // Persist the quota snapshot on every exit path (TUI quit, SIGINT/SIGTERM
    // → server.close → process.exit) and every minute as a crash backstop
    // (a SIGKILL loses at most the last interval). The 'exit' write is sync.
    process.on('exit', () => {
      if (tui?.running) tui.stop(); // an uncaught exception still gives the terminal back
      saveQuotaSnapshot();
      removeQuotaTempFilesSync();
    });
    setInterval(saveQuotaSnapshotAsync, 60_000).unref();
    // Keep idle OAuth refresh chains rotating and retry refresh-caused errors.
    // A numeric 0 disables the sweep; malformed values use the 5-minute default.
    const tokenRefreshIntervalMs = normalizeTokenRefreshIntervalMs(config.tokenRefreshIntervalMs);
    if (tokenRefreshIntervalMs > 0) {
      setImmediate(() => accountManager.refreshLapsedTokens());
      setInterval(() => accountManager.refreshLapsedTokens(), tokenRefreshIntervalMs).unref();
    }
    if (tui) {
      tui.start();
      teeConsoleToEventLog('worker'); // the activity pane's console goes to the events log too
      console.log(`Listening on port ${port} with ${accounts.length} account(s)`);
      console.log(`[TeamClaude] Continuity mode: ${config.continuityMode ? 'on' : 'OFF — fleet-wide exhaustion surfaces 429s to clients'}`);
    } else {
      const sep = '='.repeat(60);
      console.log('');
      console.log(sep);
      console.log(codexMode ? '  TeamCodex Proxy' : agyMode ? '  TeamAgy Proxy' : grokMode ? '  TeamGrok Proxy'
        : cursorMode ? '  TeamBuild Proxy' : '  TeamClaude Proxy');
      console.log(sep);
      console.log(`  Port:       ${port}`);
      console.log(`  Accounts:   ${accounts.length}`);
      console.log(`  Threshold:  ${(threshold * 100).toFixed(0)}%`);
      console.log(`  Continuity: ${config.continuityMode ? 'on' : 'OFF — fleet-wide exhaustion surfaces 429s to clients'}`);
      console.log(`  Upstream:   ${agyMode
        ? config.agyUpstream || config.upstream || AGY_DEFAULT_UPSTREAM
        : grokMode ? grokUpstreamOf(config)
        : cursorMode ? `${cursorUpstreamOf(config)} (agent ${config.cursorAgentUpstream || CURSOR_DEFAULT_AGENT_UPSTREAM})`
        : config.upstream || (codexMode ? 'https://chatgpt.com/backend-api/codex' : 'https://api.anthropic.com')}`);
      console.log('');
      accounts.forEach((a, i) => {
        console.log(`  [${i + 1}] ${a.name} (${a.type})`);
      });
      console.log('');
      console.log(codexMode
        ? '  Run Codex through proxy:   teamcodex codex run'
        : agyMode
          ? '  Run agy through proxy:     teamagy run   (or: node src/index.js agy run)'
          : grokMode
            ? '  Run grok through proxy:    teamgrok run  (or: node src/index.js grok run)'
            : cursorMode
              ? '  Run cursor-agent through:  teambuild run  (or: node src/index.js cursor run)'
              : `  Run Claude through proxy:  ${cliName(config)} run`);
      console.log(codexMode
        ? '  Show env vars:             teamcodex codex env'
        : agyMode
          ? '  Show env vars:             teamagy env   (or: node src/index.js agy env)'
          : grokMode
            ? '  Show env vars:             teamgrok env  (or: node src/index.js grok env)'
            : cursorMode
              ? '  Show env vars:             teambuild env  (or: node src/index.js cursor env)'
              : `  Show env vars:             ${cliName(config)} env`);
      console.log(sep);
      console.log('');
    }
  });

  // TUI mode too (every hc-terminal server is one): without a handler SIGTERM (stop, restart, update, the
  // supervisor's shutdown) killed the worker outright — no 'exit' quota snapshot, alternate screen left on.
  {
    let shuttingDown = false;
    const shutdown = () => {
      if (shuttingDown) return;
      shuttingDown = true;
      tui?.stop();
      console.log('\n[TeamClaude] Shutting down...');
      const forceExit = setTimeout(() => {
        console.error('[TeamClaude] Graceful shutdown timed out; forcing exit.');
        server.closeAllConnections?.();
        process.exit(0);
      }, 5_000);
      server.close(() => {
        clearTimeout(forceExit);
        process.exit(0);
      });
      server.closeIdleConnections?.();
    };
    process.on('SIGINT', shutdown);
    process.on('SIGTERM', shutdown);
  }
  // Liveness corroboration for the supervisor. Answering proves this worker's
  // event loop is running, which its HTTP probe cannot tell apart from a
  // starved host — and it costs no listener, no request path, no allocation.
  process.on('message', message => {
    if (message?.type === 'teamcodex:draining') {
      server.setDraining?.(message.draining === true);
      try {
        if (process.connected) {
          process.send({ type: 'teamcodex:draining-ack', draining: message.draining === true, count: server.cursorStreamCount?.() ?? 0 });
        }
      } catch { /* supervisor gone */ }
      return;
    }
    if (message?.type !== 'teamcodex:ping' || !process.connected) return;
    try {
      process.send({ type: 'teamcodex:pong', id: message.id });
    } catch { /* the channel closed mid-answer; the supervisor times out */ }
  });
  process.once('disconnect', () => process.kill(process.pid, 'SIGTERM'));
}

// ── server lifecycle: discover / stop / restart ─────────────

// Function declaration (not a const arrow) so it is hoisted — these helpers run
// from the top-level command switch, which executes before later `const` lines
// in this module are initialized (temporal dead zone).
function delay(ms) {
  return new Promise(resolve => setTimeout(resolve, ms));
}

/** Is a pid alive? EPERM = alive but not ours; ESRCH = gone. */
function isPidAlive(pid) {
  if (!pid) return false;
  try { process.kill(pid, 0); return true; }
  catch (e) { return e.code === 'EPERM'; }
}

/**
 * { pid, ppid, startedAt, command } of a live process, or null. `startedAt` is the platform's start token
 * (src/platform.js processStartToken), a value that never changes while the process lives. `ppid` is read for
 * the worker check (its parent must be the supervisor) only; it is not part of the identity (it changes when the
 * parent exits).
 */
function readProcessIdentity(pid) {
  return readProcessIdentityDetail(pid).identity;
}

/** readProcessIdentity plus, when it reads nothing, which step failed (for the refusal line only). */
function readProcessIdentityDetail(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return { identity: null, unreadable: 'not a pid' };
  if (!hasProcessTools) return { identity: null, unreadable: 'no process tools on this platform' };
  try {
    const result = spawnSync('ps', ['-o', 'ppid=', '-o', 'command=', '-p', String(pid)], { encoding: 'utf8' });
    if (result.error) return { identity: null, unreadable: `ps could not run (${result.error.code ?? result.error.message})` };
    if (result.status !== 0 || !result.stdout?.trim()) {
      return { identity: null, unreadable: `ps found no process (exit ${result.status ?? result.signal})` };
    }
    const match = result.stdout.trim().match(/^(\d+)\s+([\s\S]+)$/);
    if (!match) return { identity: null, unreadable: 'ps printed no ppid and command' };
    const startedAt = processStartToken(pid);
    if (!startedAt) return { identity: null, unreadable: 'no start token' };
    return { identity: { pid, ppid: Number(match[1]), startedAt, command: match[2].trim() }, unreadable: null };
  } catch (err) {
    return { identity: null, unreadable: `ps failed (${err.code ?? err.message})` };
  }
}

/**
 * Which part of sameProcessIdentity(recorded, current) fails, or null when it holds. Only explains a refusal: the
 * verdict is still sameProcessIdentity's (the order here — pid, command, start token — names the first that differs).
 */
function identityMismatch(recorded, current, unreadable = null) {
  if (sameProcessIdentity(recorded, current)) return null;
  if (!recorded || typeof recorded.startedAt !== 'string' || !recorded.startedAt) return { check: 'no-recorded-identity' };
  if (!current) return { check: 'process-unreadable', pid: recorded.pid, why: unreadable ?? 'unknown' };
  if (recorded.pid !== current.pid) return { check: 'pid-differs', recorded: recorded.pid, current: current.pid };
  if (recorded.command !== current.command) {
    return { check: 'command-differs', pid: current.pid, recorded: recorded.command, current: current.command };
  }
  return { check: 'start-token-differs', pid: current.pid, recorded: recorded.startedAt, current: current.startedAt };
}

/**
 * The one check behind an `unverified-lifecycle` refusal, in words: what was recorded and what is there now (pids,
 * start tokens, commands, ports, the config path — never a key or the lifecycle id). Before 2026-11-29 every case
 * said only "lifecycle identity could not be verified", and two lanes could not tell which check had failed.
 */
function describeLifecycleRefusal(detail) {
  if (!detail?.check) return 'reason not recorded';
  const before = detail.beforeSignal ? 'just before the signal: ' : '';
  const text = {
    'no-state-file': () => 'there is no server state file',
    'no-lifecycle-record': () => 'the server state file has no valid lifecycle record',
    'state-pid-not-port-owner': () => `the state file's pid ${detail.recorded} is not the port owner (pid ${detail.current})`,
    'state-port-differs': () => `the state file's port ${detail.recorded} is not the port found (${detail.current})`,
    'state-config-differs': () => `the state file's config ${detail.recorded} is not this config (${detail.current})`,
    'no-recorded-identity': () => 'the lifecycle record holds no process identity',
    'process-unreadable': () => `pid ${detail.pid} could not be read: ${detail.why}`,
    'pid-differs': () => `recorded pid ${detail.recorded}, now pid ${detail.current}`,
    'command-differs': () => `pid ${detail.pid}'s command was ${JSON.stringify(detail.recorded)}, now ${JSON.stringify(detail.current)}`,
    'start-token-differs': () => `pid ${detail.pid}'s start token was ${detail.recorded}, now ${detail.current}`,
    'not-a-server-command': () => `pid ${detail.pid} is not a server command (${JSON.stringify(detail.command)}, ppid ${detail.ppid})`,
    'lifecycle-id-timeout': () => `asked the server on port ${detail.port} for its lifecycle id (GET /teamclaude/status) and got no answer in ${detail.waitedMs} ms`,
    'lifecycle-id-not-answered': () => `the server on port ${detail.port} did not answer with the recorded lifecycle id (${
      detail.why === 'lifecycle-id' ? 'it answered with another one' : detail.why ?? 'unknown'})`,
    'port-owner-not-from-lsof': () => `lsof did not name the owner of port ${detail.port} (pid ${detail.pid} comes from the state file)`,
  }[detail.check];
  return before + (text ? text() : detail.check);
}

/** Same process: pid, start token and command (never ppid). */
function sameProcessIdentity(recorded, current) {
  if (!(recorded && current && recorded.pid === current.pid && recorded.command === current.command
      && typeof recorded.startedAt === 'string' && recorded.startedAt)) return false;
  if (recorded.startedAt === current.startedAt) return true;
  // A state file written by a server from before the start token (still running after an update) holds
  // `ps lstart` ("Sun Nov 29 09:02:08 2026") and is compared the old way, so the first stop/restart after the
  // update is not refused; that server's replacement records a token. (A regex literal, not a module const:
  // this runs from the top-level command switch, before later consts are initialized.)
  const lstartForm = /^[A-Z][a-z]{2} [A-Z][a-z]{2} /;
  return lstartForm.test(recorded.startedAt) && !lstartForm.test(current.startedAt)
    && psStartTime(current.pid) === recorded.startedAt;
}

function commandReferencesRuntime(command) {
  if (typeof command !== 'string') return false;
  return command.split(/\s+/).some(commandPart => {
    const candidate = commandPart.replace(/^'|'$|^"|"$/g, '');
    try { return realpathSync(candidate) === RUNTIME_ENTRY_PATH; }
    catch { return candidate === process.argv[1] || candidate === RUNTIME_ENTRY_PATH; }
  });
}

function isExpectedServerIdentity(identity, { worker = false, supervisorPid = null } = {}) {
  if (!identity || typeof identity.command !== 'string') return false;
  if (!commandReferencesRuntime(identity.command) || !identity.command.includes('server')) return false;
  if (worker) {
    return identity.ppid === supervisorPid
      && commandReferencesRuntime(identity.command);
  }
  return identity.ppid > 0;
}

function verifyLifecycleState(state, ownerPid, port) {
  const refuse = detail => ({ ok: false, reason: 'unverified-lifecycle', detail });
  if (!state) return refuse({ check: 'no-state-file' });
  if (!state.lifecycle || state.lifecycle.version !== 1
      || typeof state.lifecycle.id !== 'string' || state.lifecycle.id.length < 16) {
    return refuse({ check: 'no-lifecycle-record' });
  }
  if (state.pid !== ownerPid) return refuse({ check: 'state-pid-not-port-owner', recorded: state.pid, current: ownerPid });
  if (state.port !== port) return refuse({ check: 'state-port-differs', recorded: state.port, current: port });
  if (state.config !== getConfigPath()) {
    return refuse({ check: 'state-config-differs', recorded: state.config, current: getConfigPath() });
  }
  const { identity: supervisor, unreadable } = readProcessIdentityDetail(state.pid);
  const mismatch = identityMismatch(state.lifecycle.supervisor, supervisor, unreadable);
  if (mismatch) return refuse(mismatch);
  if (!isExpectedServerIdentity(supervisor)) {
    return refuse({ check: 'not-a-server-command', pid: supervisor.pid, command: supervisor.command, ppid: supervisor.ppid });
  }
  return { ok: true, supervisor };
}

function verifyWorkerIdentity(state, supervisor) {
  const worker = readProcessIdentity(state?.workerPid);
  return sameProcessIdentity(state?.lifecycle?.worker, worker)
    && isExpectedServerIdentity(worker, { worker: true, supervisorPid: supervisor.pid });
}

async function waitForExit(identity, timeoutMs) {
  const deadline = monotonicDeadline(timeoutMs);
  while (!deadline.expired()) {
    if (!sameProcessIdentity(identity, readProcessIdentity(identity.pid))) return true;
    await delay(150);
  }
  return !sameProcessIdentity(identity, readProcessIdentity(identity.pid));
}

/**
 * Does a *TeamClaude* proxy answer on this port? Verifies the status endpoint
 * returns our JSON shape, not just any 200 — so a foreign process occupying the
 * port is NOT mistaken for our server (it falls through to the EADDRINUSE path).
 */
async function probeServer(
  port,
  timeoutMs = 1500,
  expectedLifecycleId = null,
  proxyApiKey = null,
) {
  return (await probeServerDetail(port, timeoutMs, expectedLifecycleId, proxyApiKey)).ok;
}

/** probeServer plus why a probe failed: 'timeout' (no answer within timeoutMs), 'status <n>', 'shape', 'lifecycle-id', 'error'. */
async function probeServerDetail(port, timeoutMs, expectedLifecycleId = null, proxyApiKey = null) {
  if (!port) return { ok: false, why: 'no port' };
  const ctrl = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; ctrl.abort(); }, timeoutMs);
  try {
    const headers = expectedLifecycleId != null && proxyApiKey
      ? {
          'x-api-key': proxyApiKey,
          'x-teamcodex-status-identity': '1',
        }
      : undefined;
    const res = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      headers,
      signal: ctrl.signal,
    });
    if (!res.ok) return { ok: false, why: `status ${res.status}` };
    const data = await res.json();
    const validShape = Array.isArray(data?.accounts) && typeof data?.switchThreshold === 'number';
    if (!validShape) return { ok: false, why: 'shape' };
    if (expectedLifecycleId != null && data.lifecycleId !== expectedLifecycleId) return { ok: false, why: 'lifecycle-id' };
    return { ok: true, why: null };
  } catch (err) {
    return { ok: false, why: timedOut ? 'timeout' : `error (${err?.cause?.code ?? err?.code ?? err?.name ?? 'unknown'})` };
  } finally { clearTimeout(timer); }
}

function configuredStatusProbeTimeoutMs(fallbackMs = 1500) {
  const configured = Number(process.env.TEAMCLAUDE_STATUS_PROBE_TIMEOUT_MS);
  if (!Number.isFinite(configured) || configured <= 0) return fallbackMs;
  return Math.min(30_000, Math.max(250, Math.floor(configured)));
}

/** Best-effort: the pid listening on a TCP port (macOS/Linux via lsof). */
function lsofPid(port, candidatePid = null) {
  if (!hasProcessTools) return null;
  try {
    const args = ['-b', '-nP', `-iTCP:${port}`, '-sTCP:LISTEN', '-t'];
    if (Number.isSafeInteger(candidatePid) && candidatePid > 0) {
      args.push('-a', '-p', String(candidatePid));
    }
    const r = spawnSync('lsof', args, {
      encoding: 'utf8', timeout: 1000, killSignal: 'SIGKILL',
    });
    if (r.status !== 0 || r.error || r.signal) return null;
    const output = (r.stdout || '').trim();
    if (!/^[1-9]\d*$/.test(output)) return null;
    const pid = Number(output);
    return Number.isSafeInteger(pid) ? pid : null;
  } catch { return null; }
}

/**
 * Locate a running TeamClaude server for this config's port, returning the pid
 * that ACTUALLY owns the listening socket — never a pid taken on faith from the
 * state file. That matters because a state file can be stale (the recorded pid
 * died and the OS recycled it for an unrelated process) or hand-written; trusting
 * it would let `stop` signal the wrong pid. So: confirm a TeamClaude-shaped server
 * answers on the port, then resolve the owner via `lsof`. The state file is only a
 * fallback for read-only status when lsof can't determine it (and only if it's
 * alive and for this same port); signals still require verified ownership.
 * Returns { pid, port } (pid may be null if undeterminable),
 * or null when nothing is listening.
 */
async function findRunningServer(
  config,
  maxProbeWaitMs = configuredStatusProbeTimeoutMs(),
) {
  const configPort = config?.proxy?.port;
  const state = await readServerState();
  // Upper bound of one lookup (T = configuredStatusProbeTimeoutMs, 1.5 s by default): finding the server ≤ T across
  // the candidate ports + lsof ≤ 2 × 1 s + ps + the lifecycle-id probe ≤ T of its own = 2T + 2 s ≈ 5 s plus what ps
  // takes (ps has no time limit on purpose: a killed slow ps would refuse a verifiable server again). Before
  // 2026-11-29 the id probe got only what discovery, lsof and ps left of one T, and a loaded machine (or a wall-clock
  // step) left nothing: a verifiable server was refused without being asked. The id probe still must answer.
  const discovery = monotonicDeadline(Number.isFinite(maxProbeWaitMs)
    ? Math.max(0, Math.floor(maxProbeWaitMs))
    : 1500);

  // Try the port the server ACTUALLY bound (recorded in the state file) first —
  // it may differ from the current config port after the config was edited, and
  // probing only the config port would miss (and then orphan) the live server.
  const candidates = [];
  if (state?.port) candidates.push(state.port);
  if (configPort && configPort !== state?.port) candidates.push(configPort);

  for (const port of candidates) {
    const remainingMs = discovery.remainingMs();
    if (remainingMs <= 0) break;
    if (!(await probeServer(
      port,
      Math.min(configuredStatusProbeTimeoutMs(), remainingMs),
    ))) continue;
    const lsofOwnerPid = (state?.port === port && state.pid ? lsofPid(port, state.pid) : null)
      || lsofPid(port);
    const ownerPid = lsofOwnerPid || (
      state?.port === port && state.pid && isPidAlive(state.pid) ? state.pid : null
    );
    if (!ownerPid) return { pid: null, port, lifecycleVerified: false, reason: 'no-pid' };
    const verified = verifyLifecycleState(state, ownerPid, port);
    // The identity probe has its own budget: slow discovery, lsof or ps never skip it (see the bound above).
    const idBudgetMs = configuredStatusProbeTimeoutMs();
    const idProbe = verified.ok
      ? await probeServerDetail(port, idBudgetMs, state.lifecycle.id, config?.proxy?.apiKey)
      : null;
    const stateIdentityVerified = idProbe?.ok === true;
    // State identity supports status; signals additionally require socket ownership.
    const lifecycleVerified = lsofOwnerPid > 0 && stateIdentityVerified;
    // Why not (the first check that failed, in this order), for the refusal line only.
    const detail = lifecycleVerified ? null
      : !verified.ok ? verified.detail
        : idProbe.why === 'timeout' ? { check: 'lifecycle-id-timeout', port, waitedMs: idBudgetMs }
          : !stateIdentityVerified ? { check: 'lifecycle-id-not-answered', port, why: idProbe.why }
            : { check: 'port-owner-not-from-lsof', port, pid: ownerPid };
    return {
      pid: ownerPid,
      port,
      stateIdentityVerified,
      lifecycleVerified,
      identity: lifecycleVerified ? verified.supervisor : null,
      reason: lifecycleVerified ? null : 'unverified-lifecycle',
      detail,
    };
  }

  // Nothing TeamClaude-shaped answers on any candidate port. Only drop the state
  // file if its recorded pid is also gone — don't delete the discovery record for
  // a server that's merely unreachable for a moment.
  if (state && !(state.pid && isPidAlive(state.pid))) await clearServerState();
  return null;
}

// maxWaitMs null = 15 s, or RESTART_TIMEOUT_MS when a supervisor starts it; a number is a hard cap (recovery).
async function ensureProxyRunning(config, maxWaitMs = null, serverArgs = ['server']) {
  const running = await findRunningServer(config);
  if (running) return running;

  let launchError = null;
  let daemon = null;
  // A pool the platform runs as a service or under a supervisor (src/platform.js: the Windows scheduled task, a
  // systemd user unit, a launchd job) is started through it and only waited for: a server spawned here would sit
  // outside the supervisor and make its next start fail (2026-11-28: 3,778 launchd restarts in 11 hours).
  const viaService = serviceStart(cliName(config), getConfigPath());
  console.error(viaService
    ? '[TeamClaude] Proxy is not running; waiting for its supervisor to start it.'
    : '[TeamClaude] Proxy is not running; starting it automatically.');
  if (viaService) {
    maxWaitMs ??= RESTART_TIMEOUT_MS; // launchd waits out its 10 s throttle, then a cold start
  } else {
    maxWaitMs ??= 15_000;
    const daemonEnv = { ...process.env };
    delete daemonEnv[SUPERVISED_WORKER_ENV];
    delete daemonEnv[SUPERVISOR_PID_ENV];
    daemon = spawn(process.execPath, [process.argv[1], ...serverArgs], {
      detached: true,
      env: daemonEnv,
      stdio: 'ignore',
    });
    daemon.once('error', err => { launchError = err; });
    daemon.unref();
  }

  const boundedWaitMs = Number.isFinite(maxWaitMs)
    ? Math.max(0, Math.floor(maxWaitMs))
    : 15_000;
  const deadline = monotonicDeadline(boundedWaitMs);
  while (!deadline.expired()) {
    if (launchError) break;
    const started = await findRunningServer(config);
    if (started) return started;
    if (daemon && daemon.exitCode != null) break;
    await delay(100);
  }

  if (daemon && daemon.exitCode === null && daemon.signalCode === null) daemon.kill('SIGTERM');
  const detail = launchError ? `: ${launchError.message}` : '';
  throw new Error(viaService
    ? `Proxy did not come up through its supervisor within ${Math.round(boundedWaitMs / 1000)} s. Check it with "${cliName(config)} status".`
    : `Proxy failed to start${detail}. Run "${cliName(config)} server" to inspect the startup error.`);
}

async function waitForClaudeProxyRecovery(config) {
  const pollMs = Number.isFinite(config.claudeAutoResumeBackoffMs)
    ? Math.max(250, Math.floor(config.claudeAutoResumeBackoffMs))
    : 1000;
  const maxWaitMs = Number.isFinite(config.continuityMaxWaitMs)
    ? Math.max(0, Math.floor(config.continuityMaxWaitMs))
    : 15 * 60 * 1000;
  // Waits from now (continuityMaxWaitMs only lends the length), so both clocks here are monotonic.
  const deadline = monotonicDeadline(maxWaitMs);
  let recoveryConfig = config;
  let nextLocalStart = monotonicDeadline(0);

  while (true) {
    if (deadline.expired()) {
      throw new Error(`Connection recovery timed out after ${maxWaitMs}ms.`);
    }
    const diskConfig = await loadConfig().catch(() => null);
    if (diskConfig?.proxy?.port) {
      recoveryConfig = {
        ...recoveryConfig,
        ...diskConfig,
        proxy: { ...recoveryConfig.proxy, ...diskConfig.proxy },
      };
    }

    const running = await findRunningServer(recoveryConfig);
    if (running) return running;

    const canStartLocalProxy = Array.isArray(recoveryConfig.accounts)
      && recoveryConfig.accounts.length > 0;
    if (canStartLocalProxy && nextLocalStart.expired()) {
      nextLocalStart = monotonicDeadline(15_000);
      try {
        return await ensureProxyRunning(recoveryConfig, deadline.remainingMs());
      } catch {
        // Keep the CLI parent alive while the exact session is parked.
      }
    }
    await delay(Math.min(pollMs, Math.max(1, deadline.remainingMs())));
  }
}

/**
 * Stop the running server: SIGTERM, wait for graceful exit, escalate to SIGKILL.
 * Returns { stopped, reason?, pid?, port? }.
 */
async function stopRunningServer() {
  const config = await loadConfig();
  if (!config) return { stopped: false, reason: 'not-running' };

  const found = await findRunningServer(config);
  if (!found) { await clearServerState(); return { stopped: false, reason: 'not-running' }; }

  const { pid, port } = found;
  if (!pid) return { stopped: false, reason: 'no-pid', port };
  if (!found.lifecycleVerified || !found.identity) {
    return { stopped: false, reason: 'unverified-lifecycle', pid, port, detail: found.detail };
  }

  const beforeSignal = readProcessIdentityDetail(pid);
  if (!sameProcessIdentity(found.identity, beforeSignal.identity)) {
    const detail = identityMismatch(found.identity, beforeSignal.identity, beforeSignal.unreadable);
    return { stopped: false, reason: 'unverified-lifecycle', pid, port, detail: detail && { ...detail, beforeSignal: true } };
  }
  const quiet = await quiesceRunningServer();
  if (!quiet.ok) console.error(`[${cliName(config)}] ${quiet.active} request(s) still in flight after 15 s; stopping anyway.`);

  try {
    process.kill(pid, 'SIGTERM');
  } catch (e) {
    if (e.code === 'ESRCH') { await clearServerState(); return { stopped: true, pid, port }; }
    if (e.code === 'EPERM') return { stopped: false, reason: 'eperm', pid, port };
    throw e;
  }

  if (!(await waitForExit(found.identity, 6000))) {
    if (!sameProcessIdentity(found.identity, readProcessIdentity(pid))) {
      return { stopped: true, pid, port };
    }
    try { process.kill(pid, 'SIGKILL'); } catch { /* may have just exited */ }
    await waitForExit(found.identity, 2000);
  }
  if (sameProcessIdentity(found.identity, readProcessIdentity(pid))) {
    return { stopped: false, reason: 'failed', pid, port };
  }

  await clearServerState();
  return { stopped: true, pid, port };
}

function refuseSelfDisruptiveLifecycleCommand(command) {
  if (process.env.TEAMCLAUDE_SESSION_SUPERVISED !== '1') return false;
  console.error(
    `[TeamClaude] Refusing to ${command} the proxy from a supervised Claude or Codex session. Use a separate terminal.`,
  );
  process.exit(1);
}

// A platform that cannot verify the server (src/platform.js: Windows) says what to do instead; exits 1 then.
function exitWithUnverifiedServerHint(r, verb) {
  const lines = unverifiedServerHint(r, verb, cliName());
  if (!lines) return;
  for (const line of lines) console.error(line);
  process.exit(1);
}

// Idle + drain the running server first, as `update` does (bounded: 15 s), so a stop or restart does not cut
// streams mid-response.
async function quiesceRunningServer() {
  const config = (await loadConfig()) ?? {};
  const state = await readServerState();
  const pool = { config, port: state?.port ?? config.proxy?.port, lifecycleId: state?.lifecycle?.id ?? null };
  return quiesce([pool], 15_000, 1000);
}

// A pool the platform runs as a service or under a supervisor (src/platform.js: the Windows scheduled task, a
// systemd user unit, launchd + the hc terminal) stops and restarts through it, and the command ends there — never
// serving from the calling terminal. Returns only when there is no such service.
async function exitThroughService(verb) {
  const isUp = async () => probeServer((await loadConfig())?.proxy?.port, 1000);
  const livePid = async () => {
    const config = await loadConfig();
    return config ? (await findRunningServer(config))?.pid ?? null : null;
  };
  // A server outside the supervisor: the same verified, drained signal path as an unsupervised stop.
  const stopOutside = async () => {
    const r = await stopRunningServer();
    if (r.stopped || r.reason === 'not-running') return '';
    const why = r.reason === 'unverified-lifecycle' ? `${r.reason}: ${describeLifecycleRefusal(r.detail)}` : r.reason;
    return `the server outside the supervisor (pid ${r.pid ?? '?'}) could not be stopped (${why}).`;
  };
  const failure = await serviceLifecycle(verb, {
    cli: cliName(), configPath: getConfigPath(), port: (await loadConfig())?.proxy?.port, isUp, livePid, stopOutside,
    quiesce: quiesceRunningServer,
  });
  if (failure === null) return;
  if (failure) console.error(`[${cliName()}] ${failure}`);
  process.exit(failure ? 1 : 0);
}

async function stopCommand() {
  if (refuseSelfDisruptiveLifecycleCommand('stop')) return;
  await exitThroughService('stop');
  const r = await stopRunningServer();
  if (r.stopped) {
    console.log(`Stopped TeamClaude server (pid ${r.pid}, port ${r.port}).`);
    return;
  }
  exitWithUnverifiedServerHint(r, 'stop');
  switch (r.reason) {
    case 'not-running':
      console.log('No TeamClaude server is running.');
      return;
    case 'no-pid':
      console.error(`A server is responding on port ${r.port} but its PID is unknown (lsof unavailable).`);
      console.error(`Stop it once with:  kill $(lsof -nP -iTCP:${r.port} -sTCP:LISTEN -t)`);
      process.exit(1);
      break;
    case 'eperm':
      console.error(`No permission to signal pid ${r.pid}.`);
      process.exit(1);
      break;
    case 'unverified-lifecycle':
      console.error(`Refusing to signal pid ${r.pid}: lifecycle identity could not be verified (${describeLifecycleRefusal(r.detail)}).`);
      process.exit(1);
      break;
    default:
      console.error(`Failed to stop pid ${r.pid} on port ${r.port}.`);
      process.exit(1);
  }
}

async function restartCommand() {
  if (refuseSelfDisruptiveLifecycleCommand('restart')) return;
  await exitThroughService('restart');
  assertSupportedServerNode();
  const r = await stopRunningServer();
  if (r.stopped) {
    console.log(`Stopped previous server (pid ${r.pid}).`);
  } else if (r.reason !== 'not-running') {
    exitWithUnverifiedServerHint(r, 'restart');
    const reason = r.reason === 'unverified-lifecycle'
      ? `lifecycle identity unverified: ${describeLifecycleRefusal(r.detail)}`
      : r.reason;
    console.error(`Could not stop the existing server (${reason}); aborting restart.`);
    if (r.reason === 'no-pid') {
      console.error(`Stop it manually first:  kill $(lsof -nP -iTCP:${r.port} -sTCP:LISTEN -t)`);
    }
    process.exit(1);
  }
  // Wait for the port to be released before re-binding.
  const port = (await loadConfig())?.proxy?.port;
  for (let i = 0; i < 20 && await probeServer(port, 500); i++) await delay(150);
  await serverCommand();
}

// ── import ──────────────────────────────────────────────────

async function importCommand() {
  const config = await loadOrCreateConfig();
  if (isAgyMode(config)) {
    await agyImportCommand(config);
    return;
  }
  if (isCursorMode(config)) {
    await cursorImportCommand(config);
    return;
  }
  if (isGrokMode(config)) {
    await grokImportCommand(config);
    return;
  }
  if (!config.provider && cliProvider === 'codex') config.provider = 'codex';
  const codexMode = isCodexMode(config);

  let name = argValue('--name');
  const jsonStr = argValue('--json');

  let creds;
  if (jsonStr) {
    // Accept raw JSON: --json '{"claudeAiOauth":{"accessToken":"...","refreshToken":"...","expiresAt":...}}'
    // or flat: --json '{"accessToken":"...","refreshToken":"...","expiresAt":...}'
    try {
      const raw = JSON.parse(jsonStr);
      if (codexMode) {
        creds = parseCodexCredentialsJson(raw);
      } else {
        const data = raw.claudeAiOauth || raw;
        if (!data.accessToken) {
          console.error('JSON must contain "accessToken" (directly or under "claudeAiOauth")');
          process.exit(1);
        }
        creds = {
          accessToken: data.accessToken,
          refreshToken: data.refreshToken,
          expiresAt: data.expiresAt,
        };
      }
    } catch (err) {
      console.error(`Failed to parse --json: ${err.message}`);
      process.exit(1);
    }
  } else {
    const fromPath = argValue('--from')
      || (codexMode ? '~/.codex/auth.json' : '~/.claude/.credentials.json');
    try {
      creds = codexMode
        ? await importCodexCredentials(fromPath)
        : await importCredentials(fromPath);
    } catch (err) {
      console.error(`Failed to import from ${fromPath}: ${err.message}`);
      process.exit(1);
    }
  }

  if (codexMode) {
    await upsertCodexAccount(name, creds, 'import');
  } else {
    await upsertOAuthAccount(name, creds, 'import');
  }
}

// ── login ───────────────────────────────────────────────────

async function loginCommand() {
  const config = await loadOrCreateConfig();
  if (args.includes('--json')) {
    await loginMachineCommand(config);
    return;
  }
  if (isAgyMode(config)) {
    if (args.includes('--api')) {
      console.error('The Antigravity pool supports Google OAuth accounts only.');
      process.exit(1);
    }
    await agyLoginCommand(config);
    return;
  }
  if (isGrokMode(config)) {
    if (args.includes('--api')) {
      console.error('The Grok pool supports xAI (SuperGrok) OAuth accounts only.');
      process.exit(1);
    }
    await grokLoginCommand(config);
    return;
  }
  if (isCursorMode(config)) {
    if (args.includes('--api')) {
      console.error('The Cursor pool supports Cursor sign-in accounts only (API keys are out of scope).');
      process.exit(1);
    }
    await cursorLoginCommand(config);
    return;
  }
  if (!config.provider && cliProvider === 'codex') config.provider = 'codex';
  if (isCodexMode(config)) {
    if (args.includes('--api')) {
      console.error('Codex subscription pooling supports ChatGPT OAuth accounts only.');
      process.exit(1);
    }
    await loginCodexCommand();
    return;
  }

  if (args.includes('--api')) {
    await loginApiCommand();
    return;
  }
  if (args.includes('--oauth')) {
    await loginOAuthCommand();
    return;
  }

  // Default to OAuth if not a TTY
  if (!process.stdout.isTTY) {
    await loginOAuthCommand();
    return;
  }

  // Interactive menu
  const rl = createInterface({ input: process.stdin, output: process.stderr });
  console.log('Select login method:\n');
  console.log('  1. Claude subscription  (Pro, Max, Team, Enterprise)');
  console.log('  2. Anthropic API key    (Console API billing)');
  console.log('');
  const choice = await new Promise(resolve => rl.question('Choice [1]: ', resolve));
  rl.close();

  switch (choice.trim() || '1') {
    case '1': await loginOAuthCommand(); break;
    case '2': await loginApiCommand(); break;
    default:
      console.error(`Invalid choice: ${choice.trim()}`);
      process.exit(1);
  }
}

async function loginCodexCommand() {
  try {
    console.log('Starting isolated Codex OAuth login...');
    const creds = await loginCodexCredentials({
      deviceAuth: args.includes('--device-auth'),
    });
    await upsertCodexAccount(argValue('--name'), creds, 'login');
  } catch (err) {
    console.error(err.message);
    process.exit(err.exitCode ?? 1);
  }
}

async function loginApiCommand() {
  await loadOrCreateConfig();
  let name = argValue('--name');

  const rl = createInterface({ input: process.stdin, output: process.stderr });
  const apiKey = await new Promise(resolve => rl.question('Anthropic API key: ', resolve));
  rl.close();

  if (!apiKey.trim()) {
    console.error('No API key provided');
    process.exit(1);
  }

  const savedConfig = await atomicConfigUpdate(cfg => {
    if (!name) {
      // Generate against the fresh locked config: another login may have added
      // the apparent next slot while this prompt was open.
      let n = 1;
      do { name = `api-${n++}`; } while (cfg.accounts.some(a => a.name === name));
    }
    if (cfg.accounts.some(a => a.name === name)) {
      throw new Error(`Account "${name}" already exists`);
    }
    cfg.accounts.push({ name, type: 'apikey', apiKey: apiKey.trim() });
  });
  console.log(`Added API key account "${name}"`);
  console.log(`Saved to ${getConfigPath()}`);
  await noteRunningServerReload(savedConfig);
}

async function loginOAuthCommand() {
  let name = argValue('--name');

  console.log('Starting OAuth login...');
  let creds;
  try {
    creds = await loginOAuth();
  } catch (err) {
    console.error(`OAuth login failed: ${err.message}`);
    console.error('');
    console.error('Alternatives:');
    console.error('  teamcodex import        Import from existing Claude Code credentials');
    console.error('  teamcodex login --api   Add an API key instead');
    process.exit(1);
  }

  await upsertOAuthAccount(name, creds, 'login');
}

async function reauthenticateCommand() {
  const name = args[1];
  const uuidFlagIndex = args.indexOf('--account-uuid');
  const uuidEqualsArg = args.find(value => value.startsWith('--account-uuid='));
  const expectedAccountUuid = uuidEqualsArg
    ? uuidEqualsArg.slice('--account-uuid='.length) || null
    : argValue('--account-uuid');
  if (!name || name.startsWith('--')) {
    console.error('Usage: teamclaude reauth <account-name> [--account-uuid UUID]');
    process.exit(1);
  }
  if ((uuidFlagIndex >= 0
      && (!args[uuidFlagIndex + 1] || args[uuidFlagIndex + 1].startsWith('--')))
      || (uuidEqualsArg && !expectedAccountUuid)) {
    console.error('--account-uuid requires a value');
    process.exit(1);
  }

  console.log(`Starting OAuth re-authentication for "${name}"...`);
  let result;
  let replaced = null; // [local patch: revoke-on-replace]
  try {
    const beforeConfig = await loadConfig();
    const provider = isCodexMode(beforeConfig) ? 'codex' : null;
    if (provider === 'codex') {
      const before = beforeConfig.accounts.find(account => (expectedAccountUuid
        ? account.accountUuid === expectedAccountUuid
        : account.name === name));
      if (before) replaced = { ...before, provider: 'codex' };
    }
    result = await reauthenticateAccount({
      name,
      expectedAccountUuid,
      provider,
      loadConfig,
      login: provider === 'codex'
        ? () => loginCodexCredentials({ deviceAuth: args.includes('--device-auth') })
        : loginOAuth,
      fetchProfile,
      atomicUpdate: atomicConfigUpdate,
    });
  } catch (err) {
    console.error(`OAuth re-authentication rejected: ${err.message}`);
    process.exit(1);
  }
  console.log(`Re-authenticated account "${result.updated.name}"`);
  console.log(`Saved to ${getConfigPath()}`);
  await noteRunningServerReload(result.savedConfig);
  await revokeReplacedCodexToken(replaced, result.updated, name, result.savedConfig);
}

async function codexSubscriptionCommand() {
  const action = args[1];
  const selector = args[2];
  const uuidFlagIndex = args.indexOf('--account-uuid');
  const endsFlagIndex = args.indexOf('--ends-on');
  const uuidEqualsArg = args.find(value => value.startsWith('--account-uuid='));
  const endsEqualsArg = args.find(value => value.startsWith('--ends-on='));
  const expectedAccountUuid = uuidEqualsArg
    ? uuidEqualsArg.slice('--account-uuid='.length) || null
    : argValue('--account-uuid');
  const endsOn = endsEqualsArg
    ? endsEqualsArg.slice('--ends-on='.length) || null
    : argValue('--ends-on');
  const missingUuid = uuidFlagIndex >= 0
    && (!args[uuidFlagIndex + 1] || args[uuidFlagIndex + 1].startsWith('--'))
    || Boolean(uuidEqualsArg && !expectedAccountUuid);
  const missingEndsOn = endsFlagIndex >= 0
    && (!args[endsFlagIndex + 1] || args[endsFlagIndex + 1].startsWith('--'))
    || Boolean(endsEqualsArg && !endsOn);
  if (!['cancel', 'clear'].includes(action) || !selector || missingUuid || missingEndsOn
      || (action === 'clear' && (endsFlagIndex >= 0 || endsEqualsArg))) {
    console.error('Usage: teamcodex codex subscription cancel <account> [--ends-on YYYY-MM-DD] [--account-uuid UUID]');
    console.error('       teamcodex codex subscription clear <account> [--account-uuid UUID]');
    process.exit(1);
  }

  let selectedName;
  try {
    const config = await atomicConfigUpdate(cfg => {
      const { account } = findSubscriptionTarget(cfg, { selector, expectedAccountUuid });
      selectedName = account.name;
      if (action === 'cancel') {
        applySubscriptionCancellation(account, {
          endsAt: endsOn ? cancellationEndsAt(endsOn, 9 * 60) : null,
        });
      } else {
        clearSubscriptionCancellation(account);
      }
    });
    console.log(action === 'cancel'
      ? `Tracking cancelled subscription for "${selectedName}"${endsOn ? ` (usable through ${endsOn})` : ''}`
      : `Cleared subscription cancellation for "${selectedName}"`);
    await noteRunningServerReload(config);
  } catch (err) {
    console.error(`Subscription tracking rejected: ${err.message}`);
    process.exit(1);
  }
}
// ── machine-readable commands (docs/install/APP-INSTALL.md) ──

function machineFail(error, message) {
  emit({ ok: false, error, message });
  process.exit(1);
}

/** The running server's credential-free status (with account names), or null. */
async function machineLiveStatus(config) {
  const running = await findRunningServer(config).catch(() => null);
  if (!running) return { running: null, data: null };
  try {
    const res = await fetch(`http://127.0.0.1:${running.port}/teamclaude/status`, {
      headers: { 'x-api-key': config.proxy.apiKey, 'x-teamcodex-status-identity': '1' },
      signal: AbortSignal.timeout(5000),
    });
    return { running, data: await res.json() };
  } catch {
    return { running, data: null };
  }
}

/** applied: live (SIGHUP or accounts/sync applied) | config_only (no server) | restart_required (server cannot live-reload). */
async function machineApplied(config) {
  await noteRunningServerReload(config, { quiet: true });
  return machine.applied;
}

async function machineCommand() {
  console.log = (...parts) => console.error(...parts); // stdout carries exactly one JSON object
  const positional = args.slice(1).filter(a => a !== '--json');
  const [name, rawPriority] = positional;
  if (command === 'use') return useCommand(true);
  const config = await loadOrCreateConfig();

  if (command === 'accounts' || command === 'status') {
    const { running, data } = await machineLiveStatus(config);
    const accounts = accountViews(config.accounts, data);
    if (command === 'accounts') return emit({ ok: true, running: Boolean(running), accounts });
    return emit({
      ok: true,
      running: Boolean(running),
      port: running?.port ?? config.proxy.port,
      pid: running?.pid ?? null,
      currentAccount: data?.currentAccount ?? null,
      usableCount: data?.usableCount ?? 0,
      totalCount: data?.totalCount ?? config.accounts.length,
      switchThreshold: data?.switchThreshold ?? config.switchThreshold ?? null,
      // Where a model the current account cannot take goes (AccountManager.modelRoutes).
      modelRoutes: data?.modelRoutes ?? [],
      // The manual pick ({name, n}; `<pool> use`), or null = the automatic order.
      manualAccount: data?.manualAccount ?? null,
      accounts,
    });
  }

  if (command === 'reload') {
    const running = await findRunningServer(config).catch(() => null);
    if (!running) machineFail('not_running', 'The server is not running.');
    try {
      const res = await fetch(`http://127.0.0.1:${running.port}/teamclaude/reload`, {
        method: 'POST',
        headers: config.proxy.apiKey ? { 'x-api-key': config.proxy.apiKey } : undefined,
        signal: AbortSignal.timeout(60_000),
      });
      const data = await res.json().catch(() => null);
      if (res.status === 404) machineFail('reload_unsupported', 'The running server does not support reload.');
      if (!res.ok || data?.targets == null) machineFail('reload_failed', data?.error?.message || `HTTP ${res.status}`);
      return emit({
        ok: true, measured: data.measured, targets: data.targets, total: data.total,
        ...(Array.isArray(data.unmeasured) ? { unmeasured: data.unmeasured } : {}),
      });
    } catch (err) {
      return machineFail('reload_failed', err.message);
    }
  }

  if (!name) machineFail('usage', `Usage: ${cliName()} ${command} <account-name>${command === 'priority' ? ' <number|top|auto>' : ''} --json`);
  let found = false;
  let result = {};
  let removed = null;
  let update;
  if (command === 'enable' || command === 'disable') {
    const enabled = command === 'enable';
    update = acct => { applyAccountAction(acct, command); result = { enabled }; };
  } else if (command === 'priority') {
    const priority = rawPriority === undefined ? null : parsePriority(rawPriority);
    if (!priority) machineFail('usage', 'priority needs a number, "top" or "auto"');
    update = (acct, all) => {
      applyAccountAction(acct, 'priority', priority, all);
      result = { priority: acct.priority ?? null, tiedWith: tiedWith(all, acct) };
    };
  }
  const saved = await atomicConfigUpdate(cfg => {
    const idx = cfg.accounts.findIndex(a => a.name === name);
    if (idx < 0) return;
    found = true;
    if (command === 'remove') {
      removed = { ...cfg.accounts[idx], provider: cfg.accounts[idx].provider || cfg.provider };
      cfg.accounts.splice(idx, 1);
    } else {
      update(cfg.accounts[idx], cfg.accounts);
    }
  });
  if (!found) machineFail('account_not_found', `Account "${name}" not found`);
  const applied = await machineApplied(saved);
  if (removed) await revokeReplacedCodexToken(removed, null, name, saved);
  return emit({ ok: true, account: name, ...result, applied });
}

/** `login --name X --json`: line-JSON events (auth_url, waiting, need_code) and a final {done} line. */
async function loginMachineCommand(config) {
  enableMachineLogin();
  try {
    const wanted = argValue('--name');
    if (wanted && config.accounts.some(a => a.name === wanted)) {
      // login --name on an existing name replaces that account (and revokes a Codex grant): the app never means that.
      const taken = new Error(`Account "${wanted}" already exists`);
      taken.code = 'name_taken';
      throw taken;
    }
    let account;
    if (isAgyMode(config)) {
      const { clientId, clientSecret } = await ensureAgyOAuthClient(config);
      const creds = await loginAgyCredentials({
        clientId, clientSecret, authUrl: config.agyAuthUrl || undefined, tokenUrl: config.agyTokenUrl || undefined,
      });
      account = await upsertAgyAccount(config, argValue('--name'), creds, 'login');
    } else if (isGrokMode(config)) {
      account = await upsertGrokAccount(config, argValue('--name'), await grokDeviceLogin(config), 'login');
    } else if (isCursorMode(config)) {
      account = await upsertCursorAccount(config, argValue('--name'), await cursorBrowserLogin(config), 'login');
    } else if (isCodexMode(config) || (!config.provider && cliProvider === 'codex')) {
      const creds = await loginCodexCredentials({ deviceAuth: args.includes('--device-auth') });
      account = await upsertCodexAccount(argValue('--name'), creds, 'login');
    } else {
      const creds = await loginOAuth();
      account = await upsertOAuthAccount(argValue('--name'), creds, 'login');
    }
    machine.saved = account;
    emitDone({ ok: true, account });
  } catch (err) {
    emitDone({ ok: false, error: errorCode(err), message: err.message });
    process.exit(1);
  }
}

// ── env ─────────────────────────────────────────────────────

async function envCommand() {
  const config = await loadOrCreateConfig();
  if (isAgyMode(config)) {
    const running = await findRunningServer(config);
    console.log(`export CLOUD_CODE_URL=http://127.0.0.1:${running?.port || config.proxy.port}`);
    return;
  }
  if (isGrokMode(config)) {
    const running = await findRunningServer(config);
    console.log(`export GROK_CLI_CHAT_PROXY_BASE_URL=http://127.0.0.1:${running?.port || config.proxy.port}/v1`);
    return;
  }
  if (isCursorMode(config)) {
    // `localhost`, not an IP: cursor-agent sends inference to the endpoint only when its name says localhost.
    const running = await findRunningServer(config);
    console.log(`export CURSOR_API_ENDPOINT=http://localhost:${running?.port || config.proxy.port}`);
    return;
  }
  if (isCodexMode(config)) {
    console.log('teamcodex codex run');
    return;
  }
  const running = await findRunningServer(config);
  const port = running?.port || config.proxy.port;
  console.log(`export ANTHROPIC_BASE_URL=http://localhost:${port}`);
  console.log(`export ANTHROPIC_API_KEY=${config.proxy.apiKey}`);
}

// ── run ─────────────────────────────────────────────────────

function stripContextSuffix(model) {
  return typeof model === 'string' ? model.replace(/\[[^\]]*\]$/, '') : model;
}

function modelArgValue(claudeArgs) {
  for (let i = claudeArgs.length - 1; i >= 0; i--) {
    if (claudeArgs[i] === '--model') return claudeArgs[i + 1] || null;
    if (claudeArgs[i].startsWith('--model=')) return claudeArgs[i].slice('--model='.length) || null;
  }
  return null;
}

function setModelArg(claudeArgs, model) {
  for (let i = claudeArgs.length - 1; i >= 0; i--) {
    if (claudeArgs[i] === '--model') {
      if (i + 1 < claudeArgs.length) claudeArgs[i + 1] = model;
      else claudeArgs.push(model);
      return;
    }
    if (claudeArgs[i].startsWith('--model=')) {
      claudeArgs[i] = `--model=${model}`;
      return;
    }
  }
  claudeArgs.push('--model', model);
}

function fallbackChainFor(modelFallbacks, model) {
  if (!modelFallbacks || typeof modelFallbacks !== 'object' || !model) return null;
  const plain = stripContextSuffix(model);
  let chain = modelFallbacks[plain];
  if (!Array.isArray(chain) && /(^|[-_.])fable($|[-_.\d])/i.test(plain)) {
    const key = Object.keys(modelFallbacks).find(k => /(^|[-_.])fable($|[-_.\d])/i.test(k));
    if (key) chain = modelFallbacks[key];
  }
  if (!Array.isArray(chain) && /(^|[-_.])mythos($|[-_.\d])/i.test(plain)) {
    const key = Object.keys(modelFallbacks).find(k => /(^|[-_.])mythos($|[-_.\d])/i.test(k));
    if (key) chain = modelFallbacks[key];
  }
  return Array.isArray(chain) && chain.length ? chain : null;
}

function isGeneralQuotaBlocked(account, threshold) {
  const q = account.quota || {};
  const isBlocked = (utilization, reset) => {
    if (utilization == null || utilization < threshold) return false;
    const resetAt = reset == null ? null : new Date(reset).getTime();
    return resetAt == null || resetAt > Date.now();
  };
  if (isBlocked(q.unified5h, q.unified5hReset)) return true;
  if (isBlocked(q.unified7d, q.unified7dReset)) return true;
  if (q.tokensLimit && q.tokensRemaining != null
      && isBlocked(1 - q.tokensRemaining / q.tokensLimit, q.tokensReset || q.resetsAt)) return true;
  if (q.requestsLimit && q.requestsRemaining != null
      && isBlocked(1 - q.requestsRemaining / q.requestsLimit, q.requestsReset || q.resetsAt)) return true;
  return false;
}

function topTierUnavailable(status, threshold, requestedModel) {
  const accounts = Array.isArray(status?.accounts) ? status.accounts : [];
  const candidates = accounts.filter(a =>
    a.enabled !== false && !['disabled', 'error', 'throttled'].includes(a.status));
  const available = candidates.filter(a => !isGeneralQuotaBlocked(a, threshold));
  if (!available.length) return true;
  const plainModel = stripContextSuffix(requestedModel);
  if (!/(^|[-_.])(fable|mythos)($|[-_.\d])/i.test(plainModel)) return false;

  const now = Date.now();
  return available.every(account => {
    const win = account.quota?.modelWeekly?.['7d_oi'];
    const reset = win?.reset == null ? null : new Date(win.reset).getTime();
    return Number.isFinite(win?.utilization)
      && Number.isFinite(reset)
      && reset > now
      && win.utilization >= threshold;
  });
}

function displayModel(model) {
  const plain = stripContextSuffix(model);
  return plain === 'claude-opus-4-8' ? `${plain}[1m]` : model;
}

function isClaudeSubcommand(claudeArgs) {
  // Claude Code subcommands (`claude --help` Commands) reject `--model` ("unknown option '--model'"),
  // so `teamclaude -- mcp list` must reach Claude unchanged. Kept local: run executes before module-level consts below it.
  // ponytail: checks the first argument only and the list follows Claude Code by hand; `claude --debug mcp list` still gets --model.
  return [
    'agents', 'attach', 'auth', 'auto-mode', 'doctor', 'gateway', 'import', 'install', 'kill', 'logs',
    'mcp', 'plugin', 'plugins', 'purge', 'respawn', 'rm', 'setup-token', 'stop', 'ultrareview', 'update', 'upgrade',
  ].includes(claudeArgs[0]);
}

// The account table in the CLI's own status line when no Herdr footer shows it: this install's script (`update`
// swaps src/ by rename, so the path stays). A function: the command dispatch above runs before module constants.
function poolStatusLineScript() {
  return fileURLToPath(new URL('./hud/pool-statusline.js', import.meta.url));
}

/**
 * Codex: `-c` overrides that make pool-statusline.js its status line provider — the chat screen only, no footer,
 * no provider of the user's own, and a Codex that has the provider (`codex --version` ≥ 0.172.0, measured).
 */
function codexStatusLine(clientArgs, codexBin, env) {
  if (!poolStatusLine) return [];
  let userConfig = '';
  try { userConfig = readFileSync(join(env.CODEX_HOME || join(env.HOME || homedir(), '.codex'), 'config.toml'), 'utf8'); } catch { /* none */ }
  if (!wantsStatusLine('codex', clientArgs, { env, userConfig })) return [];
  const version = spawnSync(codexBin, ['--version'], { encoding: 'utf8', timeout: 5000, env, stdio: ['ignore', 'pipe', 'ignore'] });
  if (!codexStatusLineVersionOk(version.stdout)) return [];
  const columns = process.stdout.columns;
  return codexStatusLineArgs({
    node: process.execPath, script: poolStatusLineScript(), configPath: resolve(getConfigPath()),
    // Codex tells its provider no width: the terminal's at launch, less a margin.
    width: Number.isInteger(columns) && columns > 20 ? columns - 2 : null,
  });
}

/** grok / cursor-agent: put the status line into the user's own settings once (no launch-time option exists). */
function installPoolStatusLine(pool, clientArgs) {
  if (!poolStatusLine || !wantsInstall(pool, clientArgs)) return;
  try {
    installStatusLine(pool, { env: process.env, script: poolStatusLineScript(), configPath: resolve(getConfigPath()) });
  } catch (err) {
    console.error(`[${pool === 'grok' ? 'TeamGrok' : 'TeamBuild'}] Status line not set up: ${err.message}`);
  }
}

// Every pool runs its agent CLI without approval prompts by default (2026-10-31 user request "teamproxy 모드는 기본
// yolo"): the first name is the CLI's own flag that `--yolo` maps to (src/hud/launcher.py MODES). Arguments that
// already give it or choose another approval, permission or sandbox mode get nothing. Returns what to put first.
function defaultYolo(mode, clientArgs) {
  const names = {
    claude: ['--dangerously-skip-permissions', '--allow-dangerously-skip-permissions', '--permission-mode'],
    codex: ['--dangerously-bypass-approvals-and-sandbox', '--yolo', '-s', '--sandbox', '-a', '--ask-for-approval',
      '--approve-for-me'],
    agy: ['--dangerously-skip-permissions', '--mode', '--sandbox'],
    grok: ['--always-approve', '--permission-mode', '--sandbox'],
    cursor: ['--yolo', '-f', '--force', '--mode', '--plan', '--sandbox'],
  }[mode];
  const end = clientArgs.indexOf('--');
  const options = end < 0 ? clientArgs : clientArgs.slice(0, end);
  return options.some((arg, index) => {
    // A short option may carry its value (`-sread-only`).
    if (names.some(name => (name.length === 2 ? arg.startsWith(name) : arg.split('=', 1)[0] === name))) return true;
    // Codex also takes the mode as config, and the bypass flag would override it:
    // `-c sandbox_mode=…`, `-capproval_policy=…`, `--config approval_policy=…`, `--config=sandbox_mode=…`.
    const config = arg === '-c' || arg === '--config' ? options[index + 1] ?? '' : arg.replace(/^(-c|--config=)/, '');
    return mode === 'codex' && config !== arg && /^\s*(approval_policy|sandbox_mode)\s*=/.test(config);
  }) ? [] : [names[0]];
}

async function syncLaunchModel(config, claudeArgs, childEnv) {
  if (isClaudeSubcommand(claudeArgs)) return;
  const explicitModel = modelArgValue(claudeArgs) || childEnv.ANTHROPIC_MODEL || null;
  const configuredModel = typeof config.launchModel === 'string'
      && config.launchModel.length > 0
    ? config.launchModel
    : DEFAULT_MANAGED_CLAUDE_MODEL;
  const requestedModel = explicitModel || configuredModel;
  const chain = fallbackChainFor(config.modelFallbacks, requestedModel);
  if (!chain) {
    if (!explicitModel) setModelArg(claudeArgs, configuredModel);
    return;
  }

  const port = Number(config.proxy?.port);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return;

  let status;
  try {
    const response = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, {
      headers: {
        'x-api-key': config.proxy.apiKey,
        'x-teamcodex-status-identity': '1',
      },
      signal: AbortSignal.timeout(1500),
    });
    if (response.ok) status = await response.json();
  } catch {}

  if (status && topTierUnavailable(status, config.switchThreshold ?? 0.99, requestedModel)) {
    const fallback = displayModel(chain[0]);
    setModelArg(claudeArgs, fallback);
    console.error(`[TeamClaude] ${requestedModel} quota unavailable; launching Claude Code as ${fallback}.`);
  } else if (!modelArgValue(claudeArgs) && !childEnv.ANTHROPIC_MODEL) {
    setModelArg(claudeArgs, configuredModel);
  }
}

async function seedClaudeRecoveryAccount() {
  // Never expose TeamClaude's internal routing marker as a Claude Code
  // credential at launch: Claude Code then disables the claude.ai connectors
  // and enables its Fable usage-credit gate. Request-level proxy failover
  // handles rotation; the marker is only set by an explicit login recovery.
}

async function recoverExpiredClaudeLogin(config, childEnv) {
  const recoveryToken = childEnv?.ANTHROPIC_AUTH_TOKEN ?? childEnv?.CLAUDE_CODE_OAUTH_TOKEN;
  const failedAccountUuid = parseClaudeRecoveryAccount(
    typeof recoveryToken === 'string' ? `Bearer ${recoveryToken}` : null,
  );
  const headers = {};
  if (config.proxy.apiKey) headers['x-api-key'] = config.proxy.apiKey;
  if (failedAccountUuid) headers.authorization = `Bearer ${recoveryToken}`;
  const response = await fetch(
    `http://127.0.0.1:${config.proxy.port}/teamclaude/rotate`,
    {
      method: 'POST',
      headers: Object.keys(headers).length ? headers : undefined,
      signal: AbortSignal.timeout(1500),
    },
  );
  const result = await response.json().catch(() => null);
  if (response.status === 409
      && result?.error?.type === 'no_alternative_account') {
    return { rotated: false, reason: 'no-alternative-account' };
  }
  if (!response.ok) return { rotated: false, reason: 'rotation-unavailable' };
  if (result?.rotated !== true
      || typeof result.previousAccount !== 'string'
      || typeof result.previousAccountUuid !== 'string'
      || typeof result.currentAccount !== 'string'
      || typeof result.currentAccountUuid !== 'string'
      || result.previousAccount === result.currentAccount
      || result.previousAccountUuid === result.currentAccountUuid
      || (failedAccountUuid && result.previousAccountUuid !== failedAccountUuid)) {
    return { rotated: false, reason: 'rotation-unavailable' };
  }
  return {
    rotated: true,
    previousAccount: result.previousAccount,
    previousAccountUuid: result.previousAccountUuid,
    currentAccount: result.currentAccount,
    currentAccountUuid: result.currentAccountUuid,
    childEnv: buildClaudeRecoveryEnv(childEnv, result.currentAccountUuid),
  };
}

function propagateChildExit(result) {
  if (result.signal) {
    process.kill(process.pid, result.signal);
    return;
  }
  process.exit(result.status ?? 1);
}

function codexChildFailedUnexpectedly(result) {
  return !result.error && !result.signal && result.status != null
    && result.status !== 0 && result.status !== 130;
}

// Only a launch that named its exact session is resumed, and only when the proxy's receipt is that session.
function currentCodexRecoverySession(initialArgs, receiptSessionId) {
  return isCodexSessionId(receiptSessionId)
    && initialArgs[0] === 'resume' && initialArgs[1] === receiptSessionId
    ? receiptSessionId
    : null;
}

function codexRecoveryArgs(initialArgs, sessionId) {
  if (initialArgs[0] !== 'resume' || initialArgs[1] !== sessionId) {
    return ['resume', sessionId];
  }
  const optionsWithValues = new Set([
    '-a', '--add-dir', '--ask-for-approval', '-C', '--cd', '-c', '--config',
    '--disable', '--enable', '-i', '--image', '-m', '--model', '-p', '--profile',
    '--remote', '--remote-auth-token-env', '-s', '--sandbox',
  ]);
  const recovery = ['resume', sessionId];
  for (let index = 2; index < initialArgs.length; index++) {
    const arg = initialArgs[index];
    if (arg === '--' || !arg.startsWith('-')) break;
    recovery.push(arg);
    const option = arg.split('=', 1)[0];
    if (optionsWithValues.has(option) && !arg.includes('=')) {
      if (index + 1 >= initialArgs.length) break;
      recovery.push(initialArgs[++index]);
    }
  }
  return recovery;
}

async function consumeCodexRecoveryReceipt(port, invocationId, timeoutMs = 5000) {
  const deadline = monotonicDeadline(timeoutMs);
  while (!deadline.expired()) {
    const remainingMs = deadline.remainingMs();
    try {
      const response = await fetch(
        `http://127.0.0.1:${port}${CODEX_RECOVERY_CONSUME_PATH}`,
        {
          method: 'POST',
          headers: { [CODEX_INVOCATION_HEADER]: invocationId },
          signal: AbortSignal.timeout(Math.min(1000, remainingMs)),
        },
      );
      if (response.status === 404) return null;
      if (response.ok) {
        const value = await response.json().catch(() => null);
        return isCodexSessionId(value?.sessionId) ? value.sessionId : null;
      }
    } catch {}
    const delayMs = Math.min(200, deadline.remainingMs());
    if (delayMs > 0) await delay(delayMs);
  }
  return null;
}

async function codexResumeCommand() {
  const candidate = args[1];
  // Never a recent-session picker: the exact ID is the only way to name the session.
  if (!candidate || candidate === '--' || candidate.startsWith('-')) {
    console.error('[TeamCodex] 세션 ID가 필요합니다 — teamcodex resume <ID>');
    process.exit(1);
  }
  if (!isCodexSessionId(candidate)) {
    console.error('[TeamCodex] Invalid Codex SESSION_ID.');
    process.exit(1);
  }
  const sessionId = candidate;
  const resumeArgs = args.slice(2);
  if (resumeArgs[0] === '--') resumeArgs.shift();
  try {
    assertSafeCodexArgs(resumeArgs);
  } catch (err) {
    console.error(`[TeamCodex] ${err.message}`);
    process.exit(1);
  }
  await runCommand(['resume', sessionId, ...resumeArgs]);
}

// Client mode `run`: Claude Code in API-key mode against the remote pool. No local proxy, no model fallback or
// crash recovery (both read the local server); the same default yolo and nested-launch guard as the local pool.
// Codex, agy and grok go through a loopback relay that adds the token (startRemoteRelay).
async function clientRunCommand(client, pool = 'claude') {
  if (pool !== 'claude') return relayedClientRun(client, pool);
  if (process.env.TEAMCLAUDE_SESSION_SUPERVISED === '1') {
    console.error(NESTED_LAUNCH_REFUSAL);
    process.exit(75);
  }
  // spawn would throw an error quoting the env value (the token) for a control character in it.
  if (!validToken(client.token)) {
    console.error(BAD_SAVED_TOKEN);
    process.exit(1);
  }
  const clientArgs = args.slice(1);
  if (clientArgs[0] === '--') clientArgs.shift();
  const approval = await approveClaudeApiKey(client.token, claudeGlobalConfigPath());
  if (approval.error) {
    console.error(`[TeamClaude] ${claudeGlobalConfigPath()}에 키 승인을 못 넣었습니다(${approval.error}); Claude Code가 이 API 키를 쓸지 물으면 Yes를 고르세요.`);
  }
  if (!isClaudeSubcommand(clientArgs)) clientArgs.unshift(...defaultYolo('claude', clientArgs));
  const claudeBin = process.env.TEAMCLAUDE_CLAUDE_BIN || 'claude';
  const result = spawnSync(claudeBin, clientArgs, { stdio: 'inherit', env: clientChildEnv(process.env, client) });
  if (result.error) {
    console.error(result.error.code === 'ENOENT'
      ? 'Claude Code not found in PATH. Install it first.'
      : `Failed to start claude: ${result.error.message}`);
    process.exit(1);
  }
  return propagateChildExit(result);
}

// Client mode `run` for codex/agy/grok: the CLI points at a session-only loopback relay that adds the remote
// token, so the token is never in its environment or argv. No local server, no status line (it reads a local
// proxy), no crash resume (its receipt lives on the pool machine).
async function relayedClientRun(client, pool) {
  const tag = { codex: 'TeamCodex', agy: 'TeamAgy', grok: 'TeamGrok' }[pool];
  if (!validToken(client.token)) {
    console.error(badSavedToken(pool));
    process.exit(1);
  }
  try {
    normalizeClientUrl(client.url, pool);
  } catch (err) {
    console.error(`[${tag}] ${err.message}`);
    process.exit(1);
  }
  const clientArgs = args.slice(1);
  if (clientArgs[0] === '--') clientArgs.shift();
  if (pool === 'codex') {
    try {
      assertSafeCodexArgs(clientArgs);
    } catch (err) {
      console.error(`[TeamCodex] ${err.message}`);
      process.exit(1);
    }
  }
  const relay = await startRemoteRelay(client, pool);
  let bin, argv, env, notFound;
  if (pool === 'codex') {
    env = { ...process.env };
    for (const name of ['OPENAI_API_KEY', 'CODEX_API_KEY', 'CODEX_ACCESS_TOKEN', 'TEAMCLAUDE_CODEX_PROXY_TOKEN']) delete env[name];
    env.TEAMCLAUDE_SESSION_SUPERVISED = '1';
    env.TEAMCODEX_INVOCATION_ID = randomUUID();
    bin = resolveCodexCliBin();
    argv = [...defaultYolo('codex', clientArgs), ...buildCodexProxyArgs(relay.port, clientArgs, { routerBaseUrl: null, statusLine: [] })];
    notFound = codexCliNotFoundMessage;
  } else if (pool === 'agy') {
    env = buildAgyRunEnv(process.env, relay.port);
    bin = resolveAgyBin();
    argv = [...defaultYolo('agy', clientArgs), ...clientArgs];
    notFound = agyCliNotFoundMessage;
  } else {
    env = buildGrokRunEnv(process.env, relay.port);
    bin = resolveGrokBin();
    argv = [...defaultYolo('grok', clientArgs), ...clientArgs];
    notFound = grokCliNotFoundMessage;
  }
  let result;
  try {
    // Never spawnSync: it would block this process's event loop, and with it the relay the CLI talks to.
    result = await spawnForwardingSignals(bin, argv, env);
  } finally {
    await relay.close();
  }
  if (result.error) {
    console.error(result.error.code === 'ENOENT' ? notFound(bin) : `Failed to start ${pool}: ${result.error.message}`);
    process.exit(1);
  }
  return propagateChildExit(result);
}

/**
 * spawn with the terminal. SIGINT is only swallowed here (a terminal Ctrl-C reaches the child itself; passing it on
 * would deliver it twice), SIGTERM/SIGHUP sent to this process go to the child. Resolves { status, signal } or { error }.
 */
function spawnForwardingSignals(bin, argv, env) {
  return new Promise(resolve => {
    let child;
    try {
      child = spawn(bin, argv, { stdio: 'inherit', env });
    } catch (error) {
      resolve({ error });
      return;
    }
    const handlers = [['SIGINT', () => {}], ...['SIGTERM', 'SIGHUP'].map(signal => [signal, () => child.kill(signal)])];
    for (const [signal, handler] of handlers) process.on(signal, handler);
    const done = result => {
      for (const [signal, handler] of handlers) process.off(signal, handler);
      resolve(result);
    };
    child.once('error', error => done({ error }));
    child.once('exit', (status, signal) => done({ status, signal }));
  });
}

async function runCommand(clientArgsOverride = null) {
  if (isAgyMode(null)) return agyRunCommand();
  if (isGrokMode(null)) return grokRunCommand();
  if (isCursorMode(null)) return cursorRunCommand();
  if (cliProvider !== 'codex' && process.env.TEAMCLAUDE_SESSION_SUPERVISED === '1') {
    console.error(NESTED_LAUNCH_REFUSAL);
    process.exit(75);
  }
  const config = await loadOrCreateConfig();
  if (isAgyMode(config)) return agyRunCommand(config);
  let runtimeConfig = isCodexMode(config)
    ? config
    : { ...config, proxy: { ...config.proxy } };
  if (!isCodexMode(config)) {
    try {
      const canStartLocalProxy = Array.isArray(config.accounts)
        && config.accounts.length > 0;
      if (!canStartLocalProxy) {
        console.error('[TeamClaude] No local accounts; waiting for the configured proxy or SSH tunnel.');
      }
      const running = canStartLocalProxy
        ? await ensureProxyRunning(config)
        : await waitForClaudeProxyRecovery(config);
      if (running.port !== config.proxy.port) runtimeConfig.proxy.port = running.port;
    } catch (err) {
      console.error(`[TeamClaude] ${err.message}`);
      process.exit(1);
    }
  }

  // Everything after 'run' (skip -- separator if present)
  const clientArgs = clientArgsOverride == null
    ? args.slice(1)
    : [...clientArgsOverride];
  if (clientArgs[0] === '--') clientArgs.shift();

  const childEnv = { ...process.env };
  const claudeBin = typeof childEnv.TEAMCLAUDE_CLAUDE_BIN === 'string'
    && childEnv.TEAMCLAUDE_CLAUDE_BIN.length > 0
    ? childEnv.TEAMCLAUDE_CLAUDE_BIN
    : 'claude';
  childEnv.TEAMCLAUDE_SESSION_SUPERVISED = '1';
  if (isCodexMode(config)) {
    delete childEnv.OPENAI_API_KEY;
    delete childEnv.CODEX_API_KEY;
    delete childEnv.CODEX_ACCESS_TOKEN;
    delete childEnv.TEAMCLAUDE_CODEX_PROXY_TOKEN;
    try {
      assertSafeCodexArgs(clientArgs);
    } catch (err) {
      console.error(`[TeamCodex] ${err.message}`);
      process.exit(1);
    }
    const codexBin = resolveCodexCliBin();
    const invocationId = randomUUID();
    childEnv.TEAMCODEX_INVOCATION_ID = invocationId;
    let codexRouter;
    try {
      codexRouter = resolveCodexRouter(config, childEnv);
    } catch (err) {
      console.error(`[TeamCodex] ${err.message}`);
      process.exit(1);
    }
    // Decided once from the caller's arguments, so a crash resume keeps the same approval mode.
    const yolo = defaultYolo('codex', clientArgs);
    // Also decided once: the crash resume keeps the account table in the status line.
    const statusLine = codexStatusLine(clientArgs, codexBin, childEnv);
    const launchCodex = launchArgs => spawnSync(
      codexBin,
      [...yolo, ...buildCodexProxyArgs(config.proxy.port, launchArgs, { routerBaseUrl: codexRouter?.baseUrl ?? null, statusLine })],
      { stdio: 'inherit', env: childEnv },
    );
    let result = launchCodex(clientArgs);
    if (result.error) {
      if (result.error.code === 'ENOENT') {
        console.error(codexCliNotFoundMessage(codexBin));
      } else {
        console.error(`Failed to start codex: ${result.error.message}`);
      }
      process.exit(1);
    }
    if (codexChildFailedUnexpectedly(result)) {
      const recoveryDeadline = monotonicDeadline(5000);
      const receiptSessionId = await consumeCodexRecoveryReceipt(
        config.proxy.port,
        invocationId,
        Math.max(1, recoveryDeadline.remainingMs()),
      );
      const sessionId = !recoveryDeadline.expired()
        ? currentCodexRecoverySession(clientArgs, receiptSessionId)
        : null;
      if (sessionId) {
        console.error('[TeamCodex] Codex exited unexpectedly; resuming its trusted exact session once.');
        result = launchCodex(codexRecoveryArgs(clientArgs, sessionId));
        if (result.error) {
          if (result.error.code === 'ENOENT') {
            console.error(codexCliNotFoundMessage(codexBin));
          } else {
            console.error(`Failed to restart codex: ${result.error.message}`);
          }
          process.exit(1);
        }
      }
    }
    return propagateChildExit(result);
  }

  const proxyAuthEnv = ['ANTHROPIC', 'API', 'KEY'].join('_');
  const oauthEnv = ['ANTHROPIC', 'AUTH', 'TOKEN'].join('_');
  // Proxy auth is never handed to Claude Code: an ANTHROPIC_API_KEY in its
  // environment switches it to API-key mode (no claude.ai login features),
  // and the loopback proxy does not require it for inference requests.
  const preserveProxyAuth = false;
  delete childEnv[proxyAuthEnv];
  delete childEnv[oauthEnv];
  childEnv.ANTHROPIC_BASE_URL = `http://localhost:${runtimeConfig.proxy.port}`;
  // Claude disables lazy tool loading on custom hosts unless explicitly enabled.
  // This transparent proxy supports tool_reference blocks; retain user overrides.
  childEnv.ENABLE_TOOL_SEARCH ??= 'true';
  if (preserveProxyAuth) childEnv[proxyAuthEnv] = config.proxy.apiKey;
  delete childEnv.DISABLE_GROWTHBOOK;
  await syncLaunchModel(runtimeConfig, clientArgs, childEnv);
  // First launch only: a recovery resume rebuilds its arguments and never gains a permission flag.
  if (!isClaudeSubcommand(clientArgs)) clientArgs.unshift(...defaultYolo('claude', clientArgs));
  await seedClaudeRecoveryAccount(runtimeConfig, childEnv);

  // The proxy authenticates upstream accounts; the client holds only its local routing marker.
  if (config.autoResumeClaude === true || config.codexFallbackOnExhaustion === true) {
    const result = await runClaudeWithRecovery({
      claudeArgs: clientArgs,
      childEnv,
      config: runtimeConfig,
      fetchStatus: async () => {
        const response = await fetch(`http://127.0.0.1:${runtimeConfig.proxy.port}/teamclaude/status`, {
          headers: {
            'x-api-key': config.proxy.apiKey,
            'x-teamcodex-status-identity': '1',
          },
          signal: AbortSignal.timeout(1500),
        });
        if (!response.ok) throw new Error(`TeamClaude status failed (${response.status})`);
        return response.json();
      },
      recoverLoginExpired: ({ childEnv: recoveryEnv }) =>
        recoverExpiredClaudeLogin(runtimeConfig, recoveryEnv),
      recoverLimit: ({ childEnv: recoveryEnv }) =>
        recoverExpiredClaudeLogin(runtimeConfig, recoveryEnv),
      waitForConnectionRecovery: async ({ childEnv: recoveryEnv }) => {
        const recovered = await waitForClaudeProxyRecovery(runtimeConfig);
        runtimeConfig.proxy.port = recovered.port;
        return {
          childEnv: {
            ...recoveryEnv,
            ANTHROPIC_BASE_URL: `http://localhost:${recovered.port}`,
          },
        };
      },
      spawnClaude: (recoveryArgs, recoveryEnv) => spawn(claudeBin, recoveryArgs, {
        stdio: 'inherit',
        env: recoveryEnv,
      }),
      launchCodex: handoff => {
        const codexEnv = { ...childEnv, TEAMCLAUDE_PROVIDER: 'codex' };
        delete codexEnv.TEAMCLAUDE_CONFIG;
        return spawnSync(
          process.execPath,
          [process.argv[1], 'codex', 'run', '--', handoff.prompt],
          { stdio: 'inherit', env: codexEnv },
        );
      },
    });
    if (result?.error) {
      if (result.error.code === 'ENOENT') {
        console.error('Claude Code or Codex CLI not found in PATH.');
      } else {
        console.error(`Failed to recover CLI session: ${result.error.message}`);
      }
      process.exit(1);
    }
    return propagateChildExit(result);
  }

  const result = spawnSync(claudeBin, clientArgs, {
    stdio: 'inherit',
    env: childEnv,
  });

  if (result.error) {
    if (result.error.code === 'ENOENT') {
      console.error('Claude Code not found in PATH. Install it first.');
    } else {
      console.error(`Failed to start claude: ${result.error.message}`);
    }
    process.exit(1);
  }

  return propagateChildExit(result);
}

// ── status ──────────────────────────────────────────────────
// (ERROR_REASON_LABELS lives above the command dispatch — see the note there.)

async function statusCommand() {
  const config = await loadOrCreateConfig();
  // Locate the actual running server (its bound port may differ from the current
  // config port after an edit). findRunningServer handles stale-state cleanup; do
  // NOT clear state here, or a momentary blip would orphan a live server.
  const running = await findRunningServer(config);
  if (!running) {
    console.log(`Server:         not running (no proxy on port ${config.proxy.port})`);
    console.log('Start it with:  teamcodex server');
    process.exit(1);
  }
  const url = `http://127.0.0.1:${running.port}/teamclaude/status`;

  try {
    const res = await fetch(url, {
      headers: {
        'x-api-key': config.proxy.apiKey,
        'x-teamcodex-status-identity': '1',
      },
    });
    const data = await res.json();

    const identity = running.stateIdentityVerified
      ? `${running.pid ? `pid ${running.pid}, ` : ''}port ${running.port}`
      : `lifecycle identity unverified, port ${running.port}`;
    console.log(`Server:         running (${identity})`);
    // Host CPU/RAM of the machine the proxy runs on (absent from older servers).
    // CPU% is measured between two status calls, so the very first call shows "-".
    if (data.host?.cpu && data.host?.memory) {
      const h = data.host;
      const cpu = h.cpu.usedPct != null ? `${h.cpu.usedPct}%` : '-';
      const load = Array.isArray(h.cpu.loadavg) ? h.cpu.loadavg[0] : '-';
      const m = h.memory;
      console.log(`Host:           CPU ${cpu} (load ${load} / ${h.cpu.cores} cores)   RAM ${formatBytes(m.usedBytes)}/${formatBytes(m.totalBytes)} (${m.usedPct}%)`);
    }
    console.log(`Active account: ${displayAccountName(data.currentAccount) || data.currentAccount}`);
    // Absent from older running servers — only print when the payload has it.
    if (data.usableCount != null && data.totalCount != null) {
      console.log(`Usable now:     ${data.usableCount}/${data.totalCount} accounts`);
    }
    console.log(`Switch at:      ${(data.switchThreshold * 100).toFixed(0)}% usage\n`);

    // Display order: usable first, then enabled-but-unavailable, then disabled; selection `order` within each bucket.
    // `n` is the config number (`use N`), from displayOrder — not this row's place after the sort.
    for (const { n, account: acct } of displayOrder(data.accounts)) {
      const q = acct.quota;
      const current = acct.name === data.currentAccount ? ' *' : '';

      const disabledTag = acct.enabled === false ? ' [disabled]' : '';
      console.log(`  ${n}. ${displayAccountName(acct.name) || acct.name} (${acct.type})${current}${disabledTag}`);
      const reasonTag = acct.status === 'error' && ERROR_REASON_LABELS[acct.errorReason]
        ? ` [${ERROR_REASON_LABELS[acct.errorReason]}]` : '';
      // `active` but not usable now (at the switch threshold, throttled, cooling): say so.
      const state = acct.status === 'active' && acct.enabled !== false && acct.usable === false
        ? 'limit (not usable now)' : acct.status;
      console.log(`    Status:   ${state}${reasonTag}${acct.enabled === false ? ' (disabled — out of rotation)' : ''}`);
      const subscriptionTag = subscriptionDisplay(acct.subscription);
      if (subscriptionTag) console.log(`    Subscription: ${subscriptionTag}`);
      if (acct.priority != null) {
        const rank = acct.rank != null ? `#${acct.rank}, ` : '';
        const tied = data.accounts.filter(o => o !== acct && o.priority === acct.priority).length;
        console.log(`    Priority: ${acct.priority} (${rank}lower = preferred${tied ? `; shared with ${tied} other${tied > 1 ? 's' : ''}, weekly reset soonest first` : ''})`);
      }
      if (acct.maxConcurrent != null) {
        console.log(`    In flight: ${acct.inflight ?? 0}/${acct.maxConcurrent} concurrent`);
      }
      // Numbers not refreshed for a while (another machine may have used the
      // account since): their age appended, dimmed on a color terminal.
      const quotaLine = s => {
        if (!acct.quotaStale) return console.log(s);
        const t = `${s}    (${quotaAge(q.updatedAt)})`;
        console.log(process.stdout.isTTY && !process.env.NO_COLOR ? `\x1b[2m${t}\x1b[0m` : t);
      };

      if (q.unified5h != null || q.unified7d != null || Object.keys(q.modelWeekly ?? {}).length > 0) {
        const ses = q.unified5h != null ? (q.unified5h * 100).toFixed(1) + '%' : '-';
        const wk = q.unified7d != null ? (q.unified7d * 100).toFixed(1) + '%' : '-';
        // grok: one meter (the fuller of x-ratelimit requests/tokens), no windows.
        let line = acct.provider === 'grok'
          ? `    Rate limit used: ${ses}`
          : acct.provider === 'cursor'
            ? `    Usage:    ${ses} of included usage${q.unified5hReset ? `    cycle ends ${new Date(q.unified5hReset).toISOString()}` : ''}`
          // sessionWindowStated false = the account has no 5-hour window at
          // all (verified Ultra, 2026-10-30) — distinct from "not measured yet" (-).
          : `    Session:  ${q.sessionWindowStated === false ? 'no 5h limit' : `${ses} used`}    Weekly: ${wk} used`;
        // Model-scoped weekly windows (7d_oi = the Fable weekly limit). Guarded
        // with ?. so a status from an older running server (no modelWeekly
        // field) still prints. Unknown labels print as-is.
        for (const [label, w] of Object.entries(q.modelWeekly ?? {})) {
          if (w?.utilization == null) continue;
          const name = label === '7d_oi' ? 'Fable wk' : label;
          line += `    ${name}: ${(w.utilization * 100).toFixed(1)}% used`;
        }
        quotaLine(line);
        // agy: the line above is the Gemini group; the Claude/GPT group has
        // its own 5h/weekly limits. A group blocked by an exhaustion 429 says so.
        if (acct.provider === 'agy' && q.agyGroups) {
          const pct = w => (w?.utilization != null ? `${(w.utilization * 100).toFixed(1)}%` : '-');
          const g3 = q.agyGroups['3p'];
          console.log(`    Claude/GPT: session ${pct(g3?.fiveHour)} used    weekly ${pct(g3?.weekly)} used`);
          for (const [group, label] of [['gemini', 'Gemini'], ['3p', 'Claude/GPT']]) {
            const until = q.agyGroups[group]?.blockedUntil;
            if (until > Date.now()) console.log(`    ${label} blocked until ${new Date(until).toISOString()}`);
          }
        }
        // grok: the line above is the x-ratelimit meter (no window, no reset).
        const rl = acct.provider === 'grok' ? q.grokRateLimit : null;
        if (rl) {
          console.log(`    Rate limit: requests ${rl.requestsRemaining ?? '-'}/${rl.requestsLimit ?? '-'} left    `
            + `tokens ${rl.tokensRemaining ?? '-'}/${rl.tokensLimit ?? '-'} left`);
        }
        // Codex reset credits ("Full reset" grants). Guarded with != null so a
        // status from an older server (no field) prints nothing extra.
        if (q.codexResetCredits != null) {
          const consumed = q.codexResetCreditsConsumed ? `, ${q.codexResetCreditsConsumed} redeemed` : '';
          const last = q.codexResetCreditLastOutcome ? ` (last: ${q.codexResetCreditLastOutcome})` : '';
          console.log(`    Reset credits: ${q.codexResetCredits} available${consumed}${last}`);
        } else if (data.resetCredits?.enabled) {
          console.log('    Reset credits: unknown (no wham/usage poll has reported a count yet)');
        }
      } else {
        const tok = q.tokensLimit ? ((1 - q.tokensRemaining / q.tokensLimit) * 100).toFixed(1) + '%' : '-';
        const req = q.requestsLimit ? ((1 - q.requestsRemaining / q.requestsLimit) * 100).toFixed(1) + '%' : '-';
        quotaLine(`    Tokens:   ${tok} used    Requests: ${req} used`);
      }

      console.log(`    Total:    ${acct.usage.totalInputTokens + acct.usage.totalOutputTokens} tokens, ${acct.usage.totalRequests} requests`);
      if (acct.rateLimitedUntil) console.log(`    Throttled until: ${acct.rateLimitedUntil}`);
      console.log('');
    }
  } catch {
    // findRunningServer just confirmed a server answered; a failure here is a
    // transient blip, not a reason to delete the discovery record.
    console.log(`Server:         unreachable (port ${running.port}) — try again`);
    process.exit(1);
  }
}

// ── reload ──────────────────────────────────────────────────

/** Re-measure the fleet's usage now (the CLI twin of TUI R), then show status. */
async function reloadCommand() {
  const config = await loadOrCreateConfig();
  const running = await findRunningServer(config);
  if (!running) {
    console.log(`Server:         not running (no proxy on port ${config.proxy.port})`);
    console.log('Start it with:  teamcodex server');
    process.exit(1);
  }
  let res;
  let data;
  try {
    res = await fetch(`http://127.0.0.1:${running.port}/teamclaude/reload`, {
      method: 'POST',
      headers: config.proxy.apiKey ? { 'x-api-key': config.proxy.apiKey } : undefined,
      signal: AbortSignal.timeout(60_000),
    });
    data = await res.json().catch(() => null);
  } catch (err) {
    console.error(`Quota reload failed: ${err.message}`);
    process.exit(1);
  }
  if (res.status === 404) {
    console.error(`The running server does not support reload yet. Apply it with: ${cliName(config)} restart`);
    process.exit(1);
  }
  if (!res.ok || data?.targets == null) {
    console.error(`Quota reload failed: ${data?.error?.message || `HTTP ${res.status}`}`);
    process.exit(1);
  }
  const skipped = data.total - data.targets;
  console.log(`Re-measured ${data.measured}/${data.targets} account(s)${notMeasuredSuffix(data)}`
    + (skipped > 0 ? `; ${skipped} busy or errored account(s) skipped (busy ones update from live traffic)` : '')
    + '\n');
  await statusCommand();
}

// ── accounts ────────────────────────────────────────────────

async function accountsCommand() {
  let config = await loadOrCreateConfig();
  const verbose = args.includes('-v') || args.includes('--verbose');

  if (config.accounts.length === 0) {
    console.log('No accounts configured.');
    const cli = cliName(config);
    console.log(`Add one with: ${cli} import, ${cli} login, or ${cli} login --api`);
    return;
  }

  const running = await findRunningServer(config).catch(() => null);
  if (!running) {
    // With no live proxy there is a single refresh owner: hold the cross-process
    // config lock for the read→refresh→write cycle so two CLI commands cannot
    // rotate the same refresh token concurrently.
    config = await atomicConfigUpdate(async cfg => {
      await Promise.all(cfg.accounts.map(async account => {
        if (account.type !== 'oauth' || !account.refreshToken || account.provider === 'agy'
          || account.provider === 'cursor' || !isTokenExpiringSoon(account.expiresAt)) return;
        try {
          const newTokens = account.provider === 'codex'
            ? await refreshCodexAccessToken(account.refreshToken, cfg.codexTokenUrl || undefined)
            : account.provider === 'grok'
              ? await refreshGrokAccessToken(account.refreshToken, {
                clientId: cfg.grokOAuthClientId || GROK_CLIENT_ID,
                tokenUrl: cfg.grokTokenUrl || undefined,
              })
              : await refreshAccessToken(account.refreshToken, cfg.anthropicTokenUrl || undefined);
          applyOAuthTokens(account, newTokens);
        } catch {}
      }));
    });
  }

  // Fetch profiles in parallel for all OAuth accounts
  const profiles = await Promise.all(
    config.accounts.map(a => {
      if (a.type !== 'oauth' || !a.accessToken) return null;
      if (a.provider === 'codex') {
        return {
          accountUuid: a.accountId || a.accountUuid,
          email: a.email || null,
          planType: a.planType || null,
          provider: 'codex',
        };
      }
      if (['agy', 'grok', 'cursor'].includes(a.provider)) {
        return { accountUuid: a.accountUuid || null, email: a.email || null, provider: a.provider };
      }
      // The running worker owns token rotation. Sending an already-expired token
      // directly here is both useless and misleading; status remains visible via
      // `teamcodex status` while the worker refreshes on real traffic.
      if (running && isTokenExpiringSoon(a.expiresAt)) {
        return { error: 'token refresh managed by running proxy' };
      }
      return fetchProfile(a.accessToken);
    })
  );
  const profileUpdates = config.accounts.flatMap((account, i) => {
    const profile = profiles[i];
    if (!profile || profile.error || !profile.accountUuid) return [];
    return [{
      previousUuid: account.accountUuid || null,
      previousName: account.name,
      accessToken: account.accessToken,
      refreshToken: account.refreshToken,
      accountUuid: profile.accountUuid,
      name: !['codex', 'agy', 'grok', 'cursor'].includes(account.provider) && profile.email
        ? profile.email
        : account.name,
    }];
  });

  // Deduplicate by accountUuid — keep the last (most recently added) entry
  const seen = new Map();
  let removed = 0;
  for (let i = config.accounts.length - 1; i >= 0; i--) {
    const a = config.accounts[i];
    const uuid = profiles[i]?.accountUuid || a.accountUuid;
    if (uuid) {
      if (seen.has(uuid)) {
        config.accounts.splice(i, 1);
        profiles.splice(i, 1);
        removed++;
      } else {
        seen.set(uuid, i);
        // Update stored UUID and name from profile
        if (profiles[i] && !profiles[i].error) {
          a.accountUuid = profiles[i].accountUuid;
          if (!['codex', 'agy', 'grok', 'cursor'].includes(a.provider) && profiles[i].email) a.name = profiles[i].email;
        }
      }
    }
  }
  if (profileUpdates.length > 0 || removed > 0) {
    const updatedConfig = await atomicConfigUpdate(cfg => {
      for (const update of profileUpdates) {
        const account = (update.previousUuid
          && cfg.accounts.find(a => a.accountUuid === update.previousUuid))
          || cfg.accounts.find(a => a.name === update.previousName);
        // The profile request ran without holding the config lock. A concurrent
        // import may have installed a different credential under the same name;
        // never attach the old token's UUID/email to that replacement account.
        if (!account || !storedCredentialMatches(account, update)) continue;
        account.accountUuid = update.accountUuid;
        account.name = update.name;
      }
      const deduped = [];
      const uuids = new Set();
      for (let i = cfg.accounts.length - 1; i >= 0; i--) {
        const account = cfg.accounts[i];
        if (account.accountUuid && uuids.has(account.accountUuid)) continue;
        if (account.accountUuid) uuids.add(account.accountUuid);
        deduped.push(account);
      }
      cfg.accounts = deduped.reverse();
    });
    if (running) await noteRunningServerReload(updatedConfig);
  }
  if (removed > 0) {
    console.log(`Removed ${removed} duplicate account(s)\n`);
  }

  for (const [i, a] of config.accounts.entries()) {
    const p = profiles[i];

    if (a.type === 'apikey') {
      console.log(`  [${i + 1}] ${a.name} (apikey)  ${a.apiKey?.slice(0, Math.min(15, Math.floor(a.apiKey.length / 3)))}...`); // a short key never whole
      continue;
    }

    // OAuth account
    const hasProfile = p && !p.error;
    if (a.provider === 'grok') {
      const src = a.source ? `, ${a.source}` : '';
      console.log(`  [${i + 1}] ${a.name} (Grok ${a.planType || 'tier unknown'}${src})`);
      if (a.email && a.email !== a.name) console.log(`       Email: ${a.email}`);
      if (verbose && a.expiresAt) printTokenExpiry(a.expiresAt);
      continue;
    }
    if (a.provider === 'cursor') {
      const src = a.source ? `, ${a.source}` : '';
      console.log(`  [${i + 1}] ${a.name} (Cursor ${a.planType || 'plan unknown'}${src})`);
      if (a.email && a.email !== a.name) console.log(`       Email: ${a.email}`);
      // No refresh exists: the expiry is when this account needs `teambuild login` again.
      if (a.expiresAt) printTokenExpiry(a.expiresAt);
      continue;
    }
    if (a.provider === 'agy') {
      const src = a.source ? `, ${a.source}` : '';
      console.log(`  [${i + 1}] ${a.name} (Antigravity ${a.tierId || 'tier unknown'}${src})`);
      if (a.email && a.email !== a.name) console.log(`       Email: ${a.email}`);
      if (verbose && a.expiresAt) printTokenExpiry(a.expiresAt);
      continue;
    }
    if (a.provider === 'codex') {
      const plan = p?.planType || a.planType || 'subscription';
      const src = a.source ? `, ${a.source}` : '';
      console.log(`  [${i + 1}] ${a.name} (Codex ${plan}${src})`);
      if (p?.email && p.email !== a.name) console.log(`       Email: ${p.email}`);
      const subscriptionTag = subscriptionDisplay(subscriptionSnapshot({
        subscriptionCancellation: normalizeSubscriptionCancellation(a.subscriptionCancellation),
      }));
      if (subscriptionTag) console.log(`       Subscription: ${subscriptionTag}`);
      if (verbose && a.expiresAt) printTokenExpiry(a.expiresAt);
      continue;
    }
    const tier = hasProfile ? (p.hasClaudeMax ? 'Max' : p.hasClaudePro ? 'Pro' : 'subscription') : null;
    const status = hasProfile ? `Claude ${tier}` : `unknown (${p?.error || 'no token'})`;
    const src = a.source ? `, ${a.source}` : '';
    console.log(`  [${i + 1}] ${a.name} (${status}${src})`);
    if (hasProfile && p.email && p.email !== a.name) console.log(`       Email: ${p.email}`);
    if (hasProfile && p.orgName) console.log(`       Org:   ${p.orgName}`);
    if (verbose && a.expiresAt) printTokenExpiry(a.expiresAt);
  }
}

function printTokenExpiry(expiresAt) {
  const remaining = expiresAt - Date.now();
  if (remaining <= 0) {
    console.log('       Token: expired');
    return;
  }
  const mins = Math.floor(remaining / 60000);
  const hrs = Math.floor(mins / 60);
  const expiry = hrs > 0 ? `${hrs}h ${mins % 60}m` : `${mins}m`;
  console.log(`       Token: expires in ${expiry}`);
}

// ── api ─────────────────────────────────────────────────────

async function apiCommand() {
  let config = await loadOrCreateConfig();
  const path = args[1];

  if (!path) {
    console.error(`Usage: ${cliName(config)} api <path> [--account NAME] [--method POST] [--data JSON]`);
    console.error(`Example: ${cliName(config)} api /api/oauth/claude_cli/roles`);
    process.exit(1);
  }
  if (!isOriginFormTarget(path)) {
    console.error('The api command requires a relative API path beginning with a single /.');
    process.exit(1);
  }

  // Find account to use
  const accountName = argValue('--account');
  const method = (argValue('--method') || 'GET').toUpperCase();
  const data = argValue('--data');
  const running = await findRunningServer(config).catch(() => null);
  const useRunningProxy = !accountName && running;

  let url;
  let headers;
  if (useRunningProxy) {
    url = `http://127.0.0.1:${running.port}${path}`;
    headers = { 'x-api-key': config.proxy.apiKey };
    if (path === '/teamclaude/status') {
      headers['x-teamcodex-status-identity'] = '1';
    }
  } else {
    const accounts = await resolveAccounts(config);
    let account;
    if (accountName) {
      account = accounts.find(a => a.name === accountName);
      if (!account) { console.error(`Account "${accountName}" not found`); process.exit(1); }
    } else {
      account = accounts.find(a => a.type === 'oauth') || accounts[0];
      if (!account) { console.error('No accounts configured'); process.exit(1); }
    }
    if (account.provider === 'agy') {
      console.error(`The api command does not support Antigravity (agy) accounts ("${account.name}").`);
      process.exit(1);
    }

    if (account.type === 'oauth' && isTokenExpiringSoon(account.expiresAt)) {
      if (running) {
        console.error('The running proxy owns OAuth token refresh for this config.');
        console.error('Use a relative path without --account, or stop the proxy before a direct account call.');
        process.exit(1);
      }

      let refreshed = null;
      config = await atomicConfigUpdate(async cfg => {
        const stored = (account.accountUuid
          && cfg.accounts.find(a => a.accountUuid === account.accountUuid))
          || cfg.accounts.find(a => a.name === account.name);
        if (!stored) throw new Error(`Account "${account.name}" was removed during refresh`);
        const refreshToken = stored.refreshToken || account.refreshToken;
        if (!refreshToken) throw new Error(`Account "${account.name}" has no refresh token`);
        const newTokens = (stored.provider || account.provider) === 'codex'
          ? await refreshCodexAccessToken(refreshToken, cfg.codexTokenUrl || undefined)
          : await refreshAccessToken(refreshToken, cfg.anthropicTokenUrl || undefined);
        applyOAuthTokens(stored, newTokens);
        refreshed = { ...account, ...stored };
      });
      account = refreshed;
    }

    const credential = account.accessToken || account.apiKey;
    const isOAuth = account.type === 'oauth';
    const codexMode = isCodexMode(config);
    const upstream = config.upstream || (codexMode
      ? 'https://chatgpt.com/backend-api/codex'
      : 'https://api.anthropic.com');
    url = `${upstream}${path}`;
    headers = isOAuth
      ? { 'Authorization': `Bearer ${credential}` }
      : { 'x-api-key': credential };
    if (codexMode && account.accountId) {
      headers['ChatGPT-Account-ID'] = account.accountId;
    }
  }

  const fetchOpts = { method, headers, redirect: 'manual' };
  if (data) {
    headers['Content-Type'] = 'application/json';
    fetchOpts.body = data;
  }

  const res = await fetch(url, fetchOpts);

  // Print response headers to stderr
  console.error(`${res.status} ${res.statusText}`);
  for (const [k, v] of res.headers.entries()) {
    console.error(`  ${k}: ${v}`);
  }
  console.error('');

  // Print body to stdout
  const body = await res.text();
  try {
    console.log(JSON.stringify(JSON.parse(body), null, 2));
  } catch {
    console.log(body);
  }
}

// ── remove ──────────────────────────────────────────────────

async function removeCommand() {
  const name = args[1];

  if (!name) {
    console.error(`Usage: ${cliName()} remove <account-name>`);
    process.exit(1);
  }

  let found = false;
  let removed = null; // [local patch: revoke-on-replace]
  const config = await atomicConfigUpdate(cfg => {
    const idx = cfg.accounts.findIndex(a => a.name === name);
    if (idx < 0) return;
    removed = { ...cfg.accounts[idx], provider: cfg.accounts[idx].provider || cfg.provider };
    cfg.accounts.splice(idx, 1);
    found = true;
  });
  if (!found) { console.error(`Account "${name}" not found`); process.exit(1); }
  console.log(`Removed account "${name}"`);
  await noteRunningServerReload(config);
  await revokeReplacedCodexToken(removed, null, name, config);
}

// ── enable / disable / priority ─────────────────────────────

/** POST /teamclaude/accounts/sync; true when the server applied the on-disk accounts. */
async function requestAccountsSync(port, config) {
  try {
    // An older server has no such route and would forward the POST upstream: ask only one that says so.
    const status = await fetch(`http://127.0.0.1:${port}/teamclaude/status`, { signal: AbortSignal.timeout(5_000) })
      .then(r => r.json()).catch(() => null);
    if (status?.accountsSync !== true) return false;
    const res = await fetch(`http://127.0.0.1:${port}/teamclaude/accounts/sync`, {
      method: 'POST',
      headers: config.proxy?.apiKey ? { 'x-api-key': config.proxy.apiKey } : undefined,
      signal: AbortSignal.timeout(30_000),
    });
    return res.ok && (await res.json().catch(() => null))?.ok === true;
  } catch {
    return false;
  }
}

/**
 * Ask the supervised worker to live-sync account changes without a restart. The outcome is also
 * left in machine.applied (live | config_only | restart_required) for the --json commands.
 */
async function noteRunningServerReload(config, { quiet = false } = {}) {
  const say = quiet ? () => {} : console.log;
  const warn = quiet ? () => {} : console.error;
  const outcome = applied => { machine.applied = applied; return applied === 'live'; };
  try {
    const running = await findRunningServer(config);
    if (!running) return outcome('config_only');
    const state = await readServerState();
    const workerPid = running.lifecycleVerified && running.identity
      && verifyWorkerIdentity(state, running.identity)
      ? state.workerPid
      : null;
    if (workerPid) {
      process.kill(workerPid, 'SIGHUP');
    } else if (!await requestAccountsSync(running.port, config)) {
      // No verified worker pid to signal (always so on Windows: no lsof/ps identity, no SIGHUP),
      // and the server does not take the authenticated loopback sync either (older server).
      warn('The running server does not support account-only live reload.');
      warn(`Apply the change with: ${cliName(config)} restart`);
      return outcome('restart_required');
    }
    say('Applied to the running server without restarting active connections.');
    return outcome('live');
  } catch (err) {
    warn(`Could not reload the running server automatically: ${err.message}`);
    warn(`Apply the change with: ${cliName(config)} restart`);
    return outcome('restart_required');
  }
}

async function setEnabledCommand(enabled) {
  const name = args[1];
  if (!name) {
    console.error(`Usage: ${cliName()} ${enabled ? 'enable' : 'disable'} <account-name>`);
    process.exit(1);
  }
  // atomicConfigUpdate re-reads disk before writing, so a concurrent token
  // refresh from the running server (or another CLI edit) isn't clobbered by a
  // stale snapshot. Match by name (what the user typed) within the fresh copy.
  let found = false;
  const config = await atomicConfigUpdate(cfg => {
    const acct = cfg.accounts.find(a => a.name === name);
    if (acct) { applyAccountAction(acct, enabled ? 'enable' : 'disable'); found = true; }
  });
  if (!found) { console.error(`Account "${name}" not found`); process.exit(1); }
  console.log(`${enabled ? 'Enabled' : 'Disabled'} account "${name}"`);
  if (!enabled) console.log('  (excluded from active rotation; in-flight requests still finish)');
  await noteRunningServerReload(config);
}

async function setPriorityCommand() {
  const name = args[1];
  const raw = args[2];
  if (!name || raw === undefined) {
    console.error(`Usage: ${cliName()} priority <account-name> <number|top|auto>`);
    console.error('  Lower number = preferred first. "top" puts the account ahead of every other');
    console.error('  (one below the smallest priority set). Accounts sharing a number are used');
    console.error('  weekly reset soonest first. Use "auto" (or "clear") to return the account to');
    console.error('  automatic ordering: weekly reset soonest is drained first.');
    process.exit(1);
  }
  const priority = parsePriority(raw);
  if (!priority) { console.error(`Invalid priority "${raw}" — expected a number, "top" or "auto"`); process.exit(1); }
  let found = false;
  let value = null;
  let ties = [];
  const config = await atomicConfigUpdate(cfg => {
    const acct = cfg.accounts.find(a => a.name === name);
    if (!acct) return;
    found = true;
    applyAccountAction(acct, 'priority', priority, cfg.accounts);
    value = acct.priority ?? null;
    ties = tiedWith(cfg.accounts, acct);
  });
  if (!found) { console.error(`Account "${name}" not found`); process.exit(1); }
  console.log(priority.clear
    ? `Set "${name}" to auto (use-or-lose ordering: weekly reset soonest first)`
    : `Set priority of "${name}" to ${value} (lower = preferred first${priority.top ? '; ahead of every other account' : ''})`);
  if (ties.length) console.log(`  ${ties.map(t => `"${t}"`).join(', ')}과 같은 순번 — 그 안에서는 주간 리셋 빠른 순`);
  await noteRunningServerReload(config);
}

/**
 * `<pool> use <number|name>` · `<pool> use auto`: manual switchover on the running server — use this account now,
 * the order (priority, then weekly reset soonest) unchanged, until it cannot serve or `auto`. Running state only:
 * the config is never written. The same POST /teamproxy/accounts/<n>/use · /teamproxy/use/auto as the footer.
 */
async function useCommand(json) {
  // Here, not at module level: the command switch above runs before later top-level consts exist.
  const UNUSABLE_TEXT = {
    disabled: 'it is disabled (enable it first)', error: 'it is in an error state', throttled: 'it is rate limited for now',
    cooling: 'it is waiting out a model capacity cooldown', limit: 'it is at its limit (measured again just now)',
    removed: 'it is no longer in the pool',
  };
  const ref = args.slice(1).find(a => a !== '--json');
  const cli = cliName();
  const fail = (code, message) => {
    if (json) machineFail(code, message);
    console.error(message);
    process.exit(1);
  };
  if (!ref) fail('usage', `Usage: ${cli} use <number|name>   (${cli} use auto = back to the automatic order)`);
  const config = await loadOrCreateConfig();
  const running = await findRunningServer(config).catch(() => null);
  if (!running) fail('not_running', `The server is not running: ${cli} use picks an account of the running server (nothing is saved).`);
  const key = config.proxy?.apiKey || config.remote?.token;
  const call = async (method, path, body) => {
    try {
      const res = await fetch(`http://127.0.0.1:${running.port}${path}`, {
        method,
        headers: { ...(key ? { 'x-api-key': key } : {}), ...(body ? { 'content-type': 'application/json' } : {}) },
        body: body ? JSON.stringify(body) : undefined,
        signal: AbortSignal.timeout(60_000),
      });
      return { status: res.status, data: await res.json().catch(() => null) };
    } catch (err) {
      return fail('use_failed', `Could not reach the server: ${err.message}`);
    }
  };
  if (ref === 'auto') {
    const { status, data } = await call('POST', '/teamproxy/use/auto');
    if (status === 404) fail('use_unsupported', `The running server does not know ${cli} use (update it, then ${cli} restart).`);
    if (status !== 200) fail('use_failed', data?.error?.message || `HTTP ${status}`);
    if (json) return emit({ ok: true, released: data.released ?? null, account: data.current ?? null, manual: false, applied: 'live' });
    console.log(data.released
      ? `Back to the automatic order (released "${data.released}"; now "${data.current}")`
      : `Already on the automatic order (now "${data.current}")`);
    return;
  }
  const listed = await call('GET', '/teamproxy/status');
  if (listed.status !== 200 || !Array.isArray(listed.data?.accounts)) fail('use_failed', listed.data?.error?.message || `HTTP ${listed.status}`);
  const accounts = listed.data.accounts;
  const account = /^\d+$/.test(ref) ? accounts.find(a => a.n === Number(ref)) : accounts.find(a => a.name === ref);
  if (!account) fail('account_not_found', `Account "${ref}" not found (${accounts.map(a => `${a.n}.${a.name}`).join(', ') || 'no accounts'})`);
  const { status, data } = await call('POST', `/teamproxy/accounts/${account.n}/use`, { name: account.name });
  if (status === 409 && data?.error === 'account_changed') {
    fail('account_changed', `The account list changed (number ${data.n} is now "${data.name}"); nothing was changed — look again and retry.`);
  }
  if (status === 409 && data?.error === 'account_unusable') {
    fail('account_unusable', `"${account.name}" cannot be used now: ${UNUSABLE_TEXT[data.reason] || data.reason}. Nothing was changed.`);
  }
  if (status === 404) fail('use_unsupported', `The running server does not know ${cli} use (update it, then ${cli} restart).`);
  if (status !== 200) fail('use_failed', data?.error?.message || `HTTP ${status}`);
  if (json) return emit({ ok: true, account: account.name, n: account.n, manual: true, applied: 'live' });
  console.log(`Using "${account.name}" now (manual; the order is unchanged)`);
  console.log(`  until it cannot serve (limit, disabled, error) — then the automatic order. Back now: ${cli} use auto`);
}

async function anthropicSubscriptionCommand() {
  const name = args[1];
  const state = args[2];
  if (!name || (state !== 'disabled' && state !== 'ok')) {
    console.error(`Usage: ${cliName()} subscription <account-name> <disabled|ok>`);
    console.error('  "disabled" records a confirmed organization access denial and keeps the');
    console.error('  account out of rotation while TeamClaude rechecks it. "ok" clears it now.');
    process.exit(1);
  }
  // The flag models a Claude Code organization-access denial (Anthropic OAuth 403);
  // the Codex pool has no equivalent signal, so refuse rather than write a
  // flag nothing would ever read or clear.
  if (isCodexMode(await loadConfig())) {
    console.error('subscription <disabled|ok> applies to Claude (Anthropic) accounts only, not the Codex pool.');
    process.exit(1);
  }
  const disabled = state === 'disabled';
  let found = false;
  const config = await atomicConfigUpdate(cfg => {
    const acct = cfg.accounts.find(a => a.name === name);
    if (!acct) return;
    found = true;
    if (disabled) acct.subscriptionDisabled = true;
    else delete acct.subscriptionDisabled;
  });
  if (!found) { console.error(`Account "${name}" not found`); process.exit(1); }
  console.log(disabled
    ? `Marked "${name}" subscription-disabled (organization access denied; auto-rechecked)`
    : `Cleared the subscription flag for "${name}" (back into rotation)`);
  await noteRunningServerReload(config);
}

async function subscriptionCommand() {
  return cliProvider === 'codex'
    ? codexSubscriptionCommand()
    : anthropicSubscriptionCommand();
}

async function installClaudeWrapperCommand() {
  const installed = await installClaudeWrapper({
    homeDir: homedir(),
    teamcodexBin: resolve(process.argv[1]),
  });
  console.log(installed.wrapperPath);
  console.log(installed.vendorShimPath);
}

async function uninstallClaudeWrapperCommand() {
  const uninstalled = await uninstallClaudeWrapper({ homeDir: homedir() });
  console.log(uninstalled.wrapperPath);
  console.log(uninstalled.vendorShimPath);
}

// ── help ────────────────────────────────────────────────────

// The client-mode lines of a pool that has it (CLIENT_POOLS).
function remoteUseHelp(pool) {
  const { label, port } = CLIENT_POOLS[pool];
  return `  remote use <URL> [--token-file PATH] [--no-check]
                      Use another machine's ${label} pool instead of a local one
                      (https://<machine>.<tailnet>.ts.net:${port}; token on stdin;
                      --no-check skips the status call that checks it first)
  remote use --off    Back to the local pool`;
}

function showHelp() {
  if (AGY_MODE) {
    console.log(`TeamAgy - Multi-account Antigravity (agy) proxy

Usage: teamagy [command] [options]
       node src/index.js agy [command] [options]

Commands:
  server              Start the Antigravity proxy server (default port 3458)
  stop                Stop the running proxy
  restart             Restart the proxy
  import              Import the local agy login (macOS keychain)
  import --file PATH  Import the same login JSON from a file
  login               Add another account with a Google sign-in in the browser
  run [-- args...]    Run agy through the proxy (starts the proxy if needed)
  env                 Print the CLOUD_CODE_URL to use with agy
  status              Show proxy & account status
  reload              Re-read every account's quota summary now, then show status
  accounts            List configured accounts
  remove <name>       Remove an account (its Google grant is not revoked)
  disable <name>      Disable an account
  enable <name>       Re-enable an account
  priority <name> <n> Set selection priority ("top" = ahead of all, "auto" clears it)
  use <n|name|auto>   Use this account now, order unchanged, until it cannot serve ("auto" = back to the order)
  update [--all]      Update this pool's install to the fork's latest main (--dry-run, --ref, --no-restart, --wait SEC)
  remote on|off|status|token [--rotate]  Phone/remote access through tailscale serve (tailnet only)
${remoteUseHelp('agy')}
  --version, -v       Print the version
  help                Show this help

agy itself must be signed in once (run \`agy\` and log in); the proxy replaces
its credentials with the pool account's on every call.

Options:
  --name NAME         Set account name (import/login)
  --file PATH         Login JSON to import instead of the keychain (import)
  --log-to DIR        Log full requests/responses to DIR

Config: ${getConfigPath()}
`);
    return;
  }
  if (GROK_MODE) {
    console.log(`TeamGrok - Multi-account Grok (xAI SuperGrok) proxy

Usage: teamgrok [command] [options]
       node src/index.js grok [command] [options]

Commands:
  server              Start the Grok proxy server (default port 3459)
  stop                Stop the running proxy
  restart             Restart the proxy
  login               Add an account: xAI sign-in with a device code in the browser
  import              Import grok's own login (~/.grok/auth.json; shares its refresh token)
  import --file PATH  Import the same JSON from another file
  run [-- args...]    Run grok through the proxy (starts the proxy if needed)
  env                 Print the GROK_CLI_CHAT_PROXY_BASE_URL to use with grok
  status              Show proxy & account status
  reload              Re-read every account's subscription tier now, then show status
  accounts            List configured accounts
  remove <name>       Remove an account (its xAI grant is not revoked)
  disable <name>      Disable an account
  enable <name>       Re-enable an account
  priority <name> <n> Set selection priority ("top" = ahead of all, "auto" clears it)
  use <n|name|auto>   Use this account now, order unchanged, until it cannot serve ("auto" = back to the order)
  update [--all]      Update this pool's install to the fork's latest main (--dry-run, --ref, --no-restart, --wait SEC)
  remote on|off|status|token [--rotate]  Phone/remote access through tailscale serve (tailnet only)
${remoteUseHelp('grok')}
  --version, -v       Print the version
  help                Show this help

grok itself must be signed in once (run \`grok\` and log in, any account); the
proxy replaces its credentials with the pool account's on every call.

Options:
  --name NAME         Set account name (login/import; default grok-1, grok-2, …)
  --file PATH         grok auth.json to import (import)
  --log-to DIR        Log full requests/responses to DIR

Config: ${getConfigPath()}
`);
    return;
  }
  if (CURSOR_MODE) {
    console.log(`TeamBuild - Multi-account Cursor (cursor-agent) proxy

Usage: teambuild [command] [options]
       node src/index.js cursor [command] [options]

Commands:
  server              Start the Cursor proxy server (default port 3460)
  stop                Stop the running proxy
  restart             Restart the proxy
  login               Add an account: Cursor sign-in in the browser
  import              Import cursor-agent's own login (macOS keychain; shares its token)
  import --file PATH  Import a {accessToken, refreshToken} JSON file instead
  run [-- args...]    Run cursor-agent through the proxy (starts the proxy if needed)
  env                 Print the CURSOR_API_ENDPOINT to use with cursor-agent
  status              Show proxy & account status
  reload              Re-read every account's usage and plan now, then show status
  accounts            List configured accounts (with token expiry)
  remove <name>       Remove an account (its Cursor session is not revoked)
  disable <name>      Disable an account
  enable <name>       Re-enable an account
  priority <name> <n> Set selection priority ("top" = ahead of all, "auto" clears it)
  use <n|name|auto>   Use this account now, order unchanged, until it cannot serve ("auto" = back to the order)
  update [--all]      Update this pool's install to the fork's latest main (--dry-run, --ref, --no-restart, --wait SEC)
  remote on|off|status|token [--rotate]  Phone/remote access through tailscale serve (tailnet only)
  --version, -v       Print the version
  help                Show this help

cursor-agent itself must be signed in once (cursor-agent login, any account); the
proxy replaces its credentials with the pool account's on every call. Cursor
tokens last 60 days and are not refreshed: sign in again when one expires.

Options:
  --name NAME         Set account name (login/import; default cursor-1, cursor-2, …)
  --file PATH         auth.json to import (import)
  --log-to DIR        Log full HTTP/1.1 requests/responses to DIR

Config: ${getConfigPath()}
`);
    return;
  }
  if (cliProvider === 'codex') {
    console.log(`TeamCodex - Multi-account Codex subscription proxy

Usage: teamcodex [command] [options]
       node src/index.js codex [command] [options]

Commands:
  server              Start the Codex proxy server
  stop                Stop the running Codex proxy
  restart             Restart the Codex proxy
  login               Add an account with an isolated official Codex OAuth login
  import              Import the current ~/.codex/auth.json
  run [-- args...]    Run Codex through the multi-account proxy
  resume <ID>         Resume the exact Codex session ID
  env                 Print an equivalent Codex launch command
  status              Show proxy & account status
  reload              Re-measure every idle account's usage now, then show status
  accounts            List configured Codex accounts
  reauth <name>       Re-authenticate one existing OAuth account
  subscription cancel Track a cancelled subscription without disabling it
  subscription clear  Clear cancellation tracking for one account
  remove <name>       Remove an account
  disable <name>      Disable an account
  enable <name>       Re-enable an account
  priority <name> <n> Set selection priority ("top" = ahead of all, "auto" clears it)
  use <n|name|auto>   Use this account now, order unchanged, until it cannot serve ("auto" = back to the order)
  api <path>          Call a ChatGPT backend endpoint with one account
  install-claude-wrapper   Install the transparent Claude launcher
  uninstall-claude-wrapper Remove it and restore the prior launchers
  update [--all]      Update this pool's install to the fork's latest main (--dry-run, --ref, --no-restart, --wait SEC)
  remote on|off|status|token [--rotate]  Phone/remote access through tailscale serve (tailnet only)
${remoteUseHelp('codex')}
  --version, -v       Print the version
  help                Show this help

Options:
  --name NAME         Set account name (import/login)
  --from PATH         Codex auth path (default: ~/.codex/auth.json)
  --device-auth       Use the Codex device login flow
  --ends-on DATE      Last usable local date for subscription cancel (YYYY-MM-DD)
  --account-uuid UUID Pin a subscription command to the selected account identity
  --log-to DIR        Log full requests/responses to DIR

Config: ${getConfigPath()}
`);
    return;
  }
  console.log(`TeamClaude - Multi-account Claude Code proxy

Usage: ${cliName()} [command] [options]

Commands:
  server              Start the proxy server (default)
  stop                Stop the running proxy server
  restart             Stop the running server (if any) and start a fresh one
  import              Import credentials from Claude Code
  login               OAuth login via browser
  login --api         Add an API key account
  env                 Print env vars to use with Claude
  run [-- args...]    Run Claude Code through the proxy
  status              Show proxy & account status (live)
  reload              Re-measure every idle account's usage now (the dashboard's R),
                      then show status
  accounts [-v]       List configured accounts (-v: with token expiry)
  reauth <name>       Re-authenticate one existing OAuth account
  remove <name>       Remove an account
  disable <name>      Disable an account (excluded from rotation)
  enable <name>       Re-enable a disabled account
  priority <name> <n> Set selection priority (lower = preferred; accounts sharing
                      a number go weekly reset soonest first; "top" = ahead of
                      every other; "auto" to return to automatic ordering —
                      weekly reset soonest drained first)
  use <n|name|auto>   Use this account now without changing the order, until it
                      cannot serve (limit, disabled, error); "auto" = back to
                      the automatic order. Running server only, nothing saved
  subscription <name> <disabled|ok>
                      Mark an account's Claude subscription lapsed (kept out of
                      rotation, survives restarts) or clear the mark
  api <path>          Call an API endpoint with account credentials
                      (--account NAME, --method GET|POST|..., --data JSON)
  install-claude-wrapper   Install the transparent Claude launcher
  uninstall-claude-wrapper Remove it and restore the prior launchers
  update [--all]      Update this pool's install to the fork's latest main (--dry-run, --ref, --no-restart, --wait SEC)
  remote on|off|status|token [--rotate]  Phone/remote access through tailscale serve (tailnet only)
${remoteUseHelp('claude')}
  --version, -v       Print the version
  help                Show this help

Options:
  --name NAME         Set account name (import/login)
  --from PATH         Credentials path (import, default: ~/.claude/.credentials.json)
  --json JSON         Import from inline JSON (import), e.g.:
                      --json '{"accessToken":"...","refreshToken":"...","expiresAt":1234}'
  --log-to DIR        Log full requests/responses to DIR (server, one file per request)

Config: ${getConfigPath()}
`);
}

// ── shared account upsert ────────────────────────────────────

/** login --json with an explicit --name: a name that appeared since the pre-check (a concurrent login) must not be overwritten. */
function assertNameFree(cfg, requested) {
  if (machine.json && requested && cfg.accounts.some(a => a.name === requested)) {
    const error = new Error(`Account "${requested}" already exists`);
    error.code = 'name_taken';
    throw error;
  }
}

async function upsertOAuthAccount(name, creds, source = 'unknown') {
  const requested = name;
  // Fetch profile to auto-name and deduplicate by account UUID
  const profile = await fetchProfile(creds.accessToken);
  const profileOk = profile && !profile.error;

  if (!profileOk) {
    console.error(`Warning: could not fetch account profile — ${profile?.error || 'no token'}`);
  }
  if (!name && profile?.email) {
    name = profile.email;
    const tier = profile.hasClaudeMax ? 'Max' : profile.hasClaudePro ? 'Pro' : null;
    if (tier) console.log(`Detected Claude ${tier} account: ${profile.email}`);
  }
  let action = 'Added';
  const savedConfig = await atomicConfigUpdate(cfg => {
    assertNameFree(cfg, requested);
    // Decided against the fresh locked config, not the pre-login snapshot.
    const plan = planOAuthImport(cfg.accounts, { name, profile, creds, source });
    name = plan.account.name;
    if (plan.index >= 0) {
      action = 'Updated';
      cfg.accounts[plan.index] = plan.account;
    } else {
      cfg.accounts.push(plan.account);
    }
  });
  console.log(`${action} account "${name}"`);
  console.log(`Saved to ${getConfigPath()}`);
  machine.saved = name; // on disk now: a cancel during the live apply below still ends ok
  await noteRunningServerReload(savedConfig);
  return name;
}

/**
 * [local patch: revoke-on-replace] After a Codex account's grant has been
 * replaced (login/import/reauth) or dropped (remove), revoke the PREVIOUS refresh
 * token upstream so the old session disappears from chatgpt.com instead of
 * accumulating. Runs after the running server has synced the new grant, so no
 * in-flight request still depends on the token being revoked. Best-effort: a
 * failure is reported, never fatal (mirrors `codex logout`).
 */
async function revokeReplacedCodexToken(previous, next, label, config) {
  const token = previous?.refreshToken;
  if (!token || previous.provider !== 'codex') return;
  if (next?.refreshToken && next.refreshToken === token) return;
  try {
    const result = await revokeCodexRefreshToken(token, config?.codexRevokeUrl || undefined);
    if (result.ok) {
      console.log(`Revoked the previous Codex session for "${label}"`);
    } else if (!result.skipped) {
      console.error(`Could not revoke the previous Codex session for "${label}" `
        + `(HTTP ${result.status}${result.message ? `: ${result.message}` : ''}) — `
        + 'it stays listed on chatgpt.com until it expires');
    }
  } catch (err) {
    console.error(`Could not revoke the previous Codex session for "${label}": ${err.message}`);
  }
}

// ── Antigravity (agy) ───────────────────────────────────────

// agy writers run only in agy mode, where a missing file is created with
// `provider: "agy"`; anything else (a Claude config has no provider) is not ours.
function assertAgyConfig(cfg) {
  if (cfg.provider !== 'agy') {
    throw new Error(`${getConfigPath()} is not an Antigravity (agy) config (provider: ${cfg.provider ? `"${cfg.provider}"` : 'unset'}) — not writing to it.`);
  }
}

function agyUpstreamOf(config) {
  return config?.agyUpstream || config?.upstream || AGY_DEFAULT_UPSTREAM;
}

/**
 * The agy OAuth client (refresh / login): config override, else the binary's
 * candidates verified against the token endpoint, cached in the 0600 config —
 * never in the repository. `rejectedSecret` (just refused with invalid_client)
 * is never reused.
 */
async function ensureAgyOAuthClient(config, clientIdHint = null, { rejectedSecret = null } = {}) {
  const client = await resolveAgyOAuthClient({
    config,
    clientIdHint,
    binaryPath: locateAgyBinary(),
    tokenUrl: config.agyTokenUrl || undefined,
    rejectedSecret,
  });
  if (client.source !== 'config') {
    await atomicConfigUpdate(cfg => {
      assertAgyConfig(cfg);
      cfg.agyOAuthClientId = client.clientId;
      cfg.agyOAuthClientSecret = client.clientSecret;
    });
    config.agyOAuthClientId = client.clientId;
    config.agyOAuthClientSecret = client.clientSecret;
  }
  return client;
}

async function agyOAuthForServer(config) {
  const tokenUrl = config.agyTokenUrl || undefined;
  try {
    const { clientId, clientSecret } = await ensureAgyOAuthClient(config);
    return { clientId, clientSecret, tokenUrl };
  } catch (err) {
    console.error(`[TeamAgy] ${err.message} Token refresh is unavailable until it is configured.`);
    return { tokenUrl };
  }
}

async function agyImportCommand(config) {
  const file = argValue('--file');
  let creds;
  try {
    let raw;
    if (file) {
      raw = readFileSync(file.replace(/^~(?=\/|$)/, homedir()), 'utf8');
    } else {
      const securityBin = process.env.TEAMAGY_SECURITY_BIN || undefined;
      if (process.platform !== 'darwin' && !securityBin) {
        throw new Error('keychain import is macOS-only; export the login JSON and use --file <path>');
      }
      raw = readAgyKeychain({ securityBin });
    }
    creds = parseAgyCredentials(parseAgyStoredLogin(raw));
  } catch (err) {
    console.error(`[TeamAgy] Import failed: ${err.message}`);
    process.exit(1);
  }
  try {
    await upsertAgyAccount(config, argValue('--name'), creds, file ? 'file' : 'keychain');
  } catch (err) {
    console.error(`[TeamAgy] Import failed: ${err.message}`);
    process.exit(1);
  }
}

async function agyLoginCommand(config) {
  try {
    const { clientId, clientSecret } = await ensureAgyOAuthClient(config);
    const creds = await loginAgyCredentials({
      clientId,
      clientSecret,
      authUrl: config.agyAuthUrl || undefined,
      tokenUrl: config.agyTokenUrl || undefined,
    });
    await upsertAgyAccount(config, argValue('--name'), creds, 'login');
  } catch (err) {
    console.error(`[TeamAgy] ${err.message}`);
    process.exit(1);
  }
}

async function agyRunCommand(config = null) {
  config ??= await loadOrCreateConfig();
  if (!Array.isArray(config.accounts) || config.accounts.length === 0) {
    console.error('[TeamAgy] No accounts configured. Add one first: teamagy import (the local agy login) or teamagy login (generic: node src/index.js agy import).');
    process.exit(1);
  }
  let running;
  try {
    // The `agy` prefix survives an entry point that clears TEAMCLAUDE_PROVIDER
    // (src/teamclaude.js), so the auto-started server is the agy pool.
    running = await ensureProxyRunning(config, null, ['agy', 'server']);
  } catch (err) {
    console.error(`[TeamAgy] ${err.message}`);
    process.exit(1);
  }
  const clientArgs = args.slice(1);
  if (clientArgs[0] === '--') clientArgs.shift();
  const agyBin = resolveAgyBin();
  // The account table in agy's status line, for this session only (agy never saves --settings).
  const statusLine = wantsStatusLine('agy', clientArgs, { env: process.env })
    ? agyStatusLine({ script: poolStatusLineScript(), configPath: resolve(getConfigPath()), env: process.env })
    : { args: [], env: {} };
  const result = spawnSync(agyBin, [...statusLine.args, ...defaultYolo('agy', clientArgs), ...clientArgs], {
    stdio: 'inherit',
    env: { ...buildAgyRunEnv(process.env, running.port), ...statusLine.env },
  });
  if (result.error) {
    console.error(result.error.code === 'ENOENT'
      ? agyCliNotFoundMessage(agyBin)
      : `Failed to start agy: ${result.error.message}`);
    process.exit(1);
  }
  return propagateChildExit(result);
}

/**
 * Add or update an agy account. Identity is the id_token `sub`: a re-import of
 * the same Google account updates it in place (routing settings kept). Refresh
 * tokens are never revoked here — the local agy login may be the same account.
 */
async function upsertAgyAccount(config, explicitName, creds, source) {
  let client = null;
  try {
    client = await ensureAgyOAuthClient(config, creds.clientId);
  } catch (err) {
    console.error(`Warning: ${err.message} Token refresh will fail until it is set.`);
  }
  // A keychain copy may hold an expired access token; loadCodeAssist needs a live one.
  if (client && isTokenExpiringSoon(creds.expiresAt)) {
    const refresh = c => refreshAgyAccessToken(creds.refreshToken, {
      clientId: c.clientId,
      clientSecret: c.clientSecret,
      tokenUrl: config.agyTokenUrl || undefined,
    });
    try {
      let fresh;
      try {
        fresh = await refresh(client);
      } catch (err) {
        if (err?.invalidClient !== true) throw err;
        // A cached client the token endpoint refuses: resolve it again once.
        client = await ensureAgyOAuthClient(config, creds.clientId, { rejectedSecret: client.clientSecret });
        fresh = await refresh(client);
      }
      creds = { ...creds, accessToken: fresh.accessToken, refreshToken: fresh.refreshToken, expiresAt: fresh.expiresAt };
    } catch (err) {
      console.error(`Warning: token refresh failed: ${err.message}`);
    }
  }
  let assist = null;
  try {
    assist = await loadAgyCodeAssist(creds.accessToken, { upstream: agyUpstreamOf(config) });
  } catch (err) {
    console.error(`Warning: ${err.message} — tier and project unknown`);
  }
  if (assist && !assist.paid) {
    console.error('Warning: this account has no paid tier (Google AI Pro/Ultra); its quota will be small.');
  }
  let name = explicitName || null;
  let action = 'Added';
  const savedConfig = await atomicConfigUpdate(cfg => {
    assertAgyConfig(cfg);
    assertNameFree(cfg, explicitName);
    let idx = cfg.accounts.findIndex(a => a.accountUuid === creds.accountUuid);
    if (idx < 0 && name) idx = cfg.accounts.findIndex(a => a.name === name);
    const previous = idx >= 0 ? cfg.accounts[idx] : null;
    if (!name) name = previous?.accountUuid === creds.accountUuid ? previous.name : creds.email;
    if (!name) {
      let n = 1;
      do { name = `agy-account-${n++}`; } while (cfg.accounts.some(a => a.name === name));
    }
    const account = {
      name,
      provider: 'agy',
      type: 'oauth',
      source,
      accountUuid: creds.accountUuid,
      accessToken: creds.accessToken,
      refreshToken: creds.refreshToken,
      idToken: creds.idToken,
      expiresAt: creds.expiresAt,
      email: creds.email,
    };
    // A name match may be a different Google account: inherit its tier and
    // project only when it is the same identity.
    const sameIdentity = previous?.accountUuid === creds.accountUuid;
    const tierId = assist?.tierId || (sameIdentity ? previous.tierId : null);
    const projectId = assist?.projectId || (sameIdentity ? previous.projectId : null);
    if (tierId) account.tierId = tierId;
    if (projectId) account.projectId = projectId;
    if (previous) {
      action = 'Updated';
      if (previous.enabled !== undefined) account.enabled = previous.enabled;
      if (previous.priority !== undefined) account.priority = previous.priority;
      if (previous.maxConcurrent !== undefined) account.maxConcurrent = previous.maxConcurrent;
      cfg.accounts[idx] = account;
    } else {
      cfg.accounts.push(account);
    }
    cfg.provider = 'agy';
  });
  console.log(`${action} Antigravity account "${name}"${assist?.tierId ? ` (${assist.tierId})` : ''}`);
  console.log(`Saved to ${getConfigPath()}`);
  machine.saved = name; // on disk now: a cancel during the live apply below still ends ok
  await noteRunningServerReload(savedConfig);
  return name;
}

// ── Grok (xAI) ──────────────────────────────────────────────

function assertGrokConfig(cfg) {
  if (cfg.provider !== 'grok') {
    throw new Error(`${getConfigPath()} is not a Grok config (provider: ${cfg.provider ? `"${cfg.provider}"` : 'unset'}) — not writing to it.`);
  }
}

function grokUpstreamOf(config) {
  return config?.grokUpstream || config?.upstream || GROK_DEFAULT_UPSTREAM;
}

function grokClientOf(config) {
  return {
    clientId: config.grokOAuthClientId || GROK_CLIENT_ID,
    tokenUrl: config.grokTokenUrl || undefined,
    deviceUrl: config.grokDeviceUrl || undefined,
  };
}

function grokDeviceLogin(config) {
  const { clientId, tokenUrl, deviceUrl } = grokClientOf(config);
  return loginGrokDevice({ clientId, tokenUrl, deviceUrl });
}

async function grokLoginCommand(config) {
  try {
    await upsertGrokAccount(config, argValue('--name'), await grokDeviceLogin(config), 'login');
  } catch (err) {
    console.error(`[TeamGrok] ${err.message}`);
    process.exit(1);
  }
}

async function grokImportCommand(config) {
  const file = argValue('--file') || grokAuthFilePath();
  let creds;
  try {
    creds = readGrokAuthFile(file, grokClientOf(config).clientId);
  } catch (err) {
    console.error(`[TeamGrok] Import failed: ${err.message}`);
    process.exit(1);
  }
  console.error('Warning: the pool and the local grok login now share one refresh token. If xAI rotates '
    + 'refresh tokens, one side gets signed out. Prefer `teamgrok login` (its own sign-in).');
  try {
    await upsertGrokAccount(config, argValue('--name'), creds, 'import');
  } catch (err) {
    console.error(`[TeamGrok] Import failed: ${err.message}`);
    process.exit(1);
  }
}

async function grokRunCommand(config = null) {
  config ??= await loadOrCreateConfig();
  if (!Array.isArray(config.accounts) || config.accounts.length === 0) {
    console.error('[TeamGrok] No accounts configured. Add one first: teamgrok login (generic: node src/index.js grok login).');
    process.exit(1);
  }
  let running;
  try {
    // The `grok` prefix survives an entry point that clears TEAMCLAUDE_PROVIDER.
    running = await ensureProxyRunning(config, null, ['grok', 'server']);
  } catch (err) {
    console.error(`[TeamGrok] ${err.message}`);
    process.exit(1);
  }
  const clientArgs = args.slice(1);
  if (clientArgs[0] === '--') clientArgs.shift();
  const grokBin = resolveGrokBin();
  installPoolStatusLine('grok', clientArgs);
  const result = spawnSync(grokBin, [...defaultYolo('grok', clientArgs), ...clientArgs], {
    stdio: 'inherit',
    env: buildGrokRunEnv(process.env, running.port),
  });
  if (result.error) {
    console.error(result.error.code === 'ENOENT'
      ? grokCliNotFoundMessage(grokBin)
      : `Failed to start grok: ${result.error.message}`);
    process.exit(1);
  }
  return propagateChildExit(result);
}

/**
 * Add or update a grok account. Identity is the xAI `userId` (`/v1/user`, else the login's own): a re-login of
 * the same user updates it in place (routing settings kept). Refresh tokens are never revoked.
 */
async function upsertGrokAccount(config, explicitName, creds, source) {
  const { clientId, tokenUrl } = grokClientOf(config);
  // A copied grok login may hold an expired access token; /v1/user needs a live one.
  if (isTokenExpiringSoon(creds.expiresAt)) {
    try {
      const fresh = await refreshGrokAccessToken(creds.refreshToken, { clientId, tokenUrl });
      creds = { ...creds, ...fresh };
    } catch (err) {
      console.error(`Warning: token refresh failed: ${err.message}`);
    }
  }
  let user = null;
  try {
    user = await fetchGrokUser(creds.accessToken, {
      upstream: grokUpstreamOf(config),
      clientVersion: config.grokClientVersion || GROK_DEFAULT_CLIENT_VERSION,
    });
  } catch (err) {
    console.error(`Warning: ${err.message} — tier unknown`);
  }
  if (user?.hasGrokCodeAccess === false) {
    console.error('Warning: this xAI account has no Grok Build (grok CLI) access; requests may be refused.');
  }
  const userId = user?.userId || creds.accountUuid;
  if (!userId) throw new Error('Could not tell which xAI user this login belongs to (no userId).');
  let name = explicitName || null;
  let action = 'Added';
  const savedConfig = await atomicConfigUpdate(cfg => {
    assertGrokConfig(cfg);
    assertNameFree(cfg, explicitName);
    let idx = cfg.accounts.findIndex(a => a.accountUuid === userId);
    if (idx < 0 && name) idx = cfg.accounts.findIndex(a => a.name === name);
    const previous = idx >= 0 ? cfg.accounts[idx] : null;
    const sameIdentity = previous?.accountUuid === userId;
    if (!name) name = sameIdentity ? previous.name : null;
    if (!name) {
      let n = 1;
      do { name = `grok-${n++}`; } while (cfg.accounts.some(a => a.name === name));
    }
    const account = {
      name,
      provider: 'grok',
      type: 'oauth',
      source,
      accountUuid: userId,
      accessToken: creds.accessToken,
      refreshToken: creds.refreshToken,
      expiresAt: creds.expiresAt,
      email: user?.email || creds.email || null,
      teamId: user?.teamId || creds.teamId || null,
    };
    // A name match may be another xAI user: inherit its tier only for the same identity.
    const planType = user?.tier || (sameIdentity ? previous.planType : null);
    if (planType) account.planType = planType;
    if (previous) {
      action = 'Updated';
      if (previous.enabled !== undefined) account.enabled = previous.enabled;
      if (previous.priority !== undefined) account.priority = previous.priority;
      if (previous.maxConcurrent !== undefined) account.maxConcurrent = previous.maxConcurrent;
      cfg.accounts[idx] = account;
    } else {
      cfg.accounts.push(account);
    }
    cfg.provider = 'grok';
  });
  console.log(`${action} Grok account "${name}"${user?.tier ? ` (${user.tier})` : ''}`);
  console.log(`Saved to ${getConfigPath()}`);
  machine.saved = name; // on disk now: a cancel during the live apply below still ends ok
  await noteRunningServerReload(savedConfig);
  return name;
}

// ── Cursor (cursor-agent) ───────────────────────────────────

function assertCursorConfig(cfg) {
  if (cfg.provider !== 'cursor') {
    throw new Error(`${getConfigPath()} is not a Cursor config (provider: ${cfg.provider ? `"${cfg.provider}"` : 'unset'}) — not writing to it.`);
  }
}

function cursorUpstreamOf(config) {
  return config?.cursorUpstream || config?.upstream || CURSOR_DEFAULT_UPSTREAM;
}

function cursorBrowserLogin(config) {
  return loginCursorBrowser({
    apiUrl: cursorUpstreamOf(config),
    websiteUrl: config.cursorWebsiteUrl || undefined,
  });
}

async function cursorLoginCommand(config) {
  try {
    await upsertCursorAccount(config, argValue('--name'), await cursorBrowserLogin(config), 'login');
  } catch (err) {
    console.error(`[TeamBuild] ${err.message}`);
    process.exit(1);
  }
}

async function cursorImportCommand(config) {
  let creds;
  try {
    creds = readCursorLocalLogin({ file: argValue('--file') });
  } catch (err) {
    console.error(`[TeamBuild] Import failed: ${err.message}`);
    process.exit(1);
  }
  const expires = creds.expiresAt ? new Date(creds.expiresAt).toISOString() : 'an unknown date';
  console.error(`Warning: the pool now uses the local cursor-agent login's token. Cursor tokens are not refreshed; this one `
    + `stops working on ${expires}. Prefer \`teambuild login\` (its own sign-in).`);
  try {
    await upsertCursorAccount(config, argValue('--name'), creds, 'import');
  } catch (err) {
    console.error(`[TeamBuild] Import failed: ${err.message}`);
    process.exit(1);
  }
}

async function cursorRunCommand(config = null) {
  config ??= await loadOrCreateConfig();
  if (!Array.isArray(config.accounts) || config.accounts.length === 0) {
    console.error('[TeamBuild] No accounts configured. Add one first: teambuild login (generic: node src/index.js cursor login).');
    process.exit(1);
  }
  let running;
  try {
    // The `cursor` prefix survives an entry point that clears TEAMCLAUDE_PROVIDER.
    running = await ensureProxyRunning(config, null, ['cursor', 'server']);
  } catch (err) {
    console.error(`[TeamBuild] ${err.message}`);
    process.exit(1);
  }
  const clientArgs = args.slice(1);
  if (clientArgs[0] === '--') clientArgs.shift();
  const cursorBin = resolveCursorBin();
  installPoolStatusLine('cursor', clientArgs);
  const result = spawnSync(cursorBin, [...defaultYolo('cursor', clientArgs), ...clientArgs], {
    stdio: 'inherit',
    env: buildCursorRunEnv(process.env, running.port),
  });
  if (result.error) {
    console.error(result.error.code === 'ENOENT'
      ? cursorCliNotFoundMessage(cursorBin)
      : `Failed to start cursor-agent: ${result.error.message}`);
    process.exit(1);
  }
  return propagateChildExit(result);
}

/**
 * Add or update a Cursor account. Identity is GetMe `userId` (else the JWT `sub`): a re-login of the same
 * user updates it in place (routing settings kept). Tokens are never revoked.
 */
async function upsertCursorAccount(config, explicitName, creds, source) {
  if (creds.expiresAt && Date.now() >= creds.expiresAt) {
    throw new Error('this Cursor login has expired; sign in again (teambuild login)');
  }
  const upstream = cursorUpstreamOf(config);
  let me = null;
  try {
    me = await fetchCursorMe(creds.accessToken, { upstream });
  } catch (err) {
    console.error(`Warning: ${err.message} — identity from the token only`);
  }
  let usage = null;
  try {
    usage = await fetchCursorUsage(creds.accessToken, { upstream });
  } catch (err) {
    console.error(`Warning: ${err.message} — plan unknown`);
  }
  const userId = me?.userId || creds.accountUuid;
  if (!userId) throw new Error('Could not tell which Cursor user this login belongs to (no userId).');
  let name = explicitName || null;
  let action = 'Added';
  const savedConfig = await atomicConfigUpdate(cfg => {
    assertCursorConfig(cfg);
    assertNameFree(cfg, explicitName);
    // Same user = same GetMe userId, or the same JWT sub (GetMe may have failed on one of the logins).
    const sub = creds.accountUuid || null;
    const same = a => a.provider === 'cursor' && (a.accountUuid === userId || (sub && (a.cursorSub === sub || a.accountUuid === sub)));
    let idx = cfg.accounts.findIndex(same);
    if (idx < 0 && name) idx = cfg.accounts.findIndex(a => a.name === name);
    const previous = idx >= 0 ? cfg.accounts[idx] : null;
    const sameIdentity = previous ? same(previous) : false;
    if (!name) name = sameIdentity ? previous.name : null;
    if (!name) {
      let n = 1;
      do { name = `cursor-${n++}`; } while (cfg.accounts.some(a => a.name === name));
    }
    const account = {
      name,
      provider: 'cursor',
      type: 'oauth',
      source,
      // Keep a known GetMe userId when this login only had the token's sub.
      accountUuid: me?.userId || (sameIdentity && previous.accountUuid) || userId,
      ...(sub ? { cursorSub: sub } : {}),
      accessToken: creds.accessToken,
      refreshToken: creds.refreshToken,
      expiresAt: creds.expiresAt,
      email: me?.email || (sameIdentity ? previous.email : null) || null,
    };
    // A name match may be another Cursor user: inherit its plan only for the same identity.
    const planType = usage?.planName || (sameIdentity ? previous.planType : null);
    if (planType) account.planType = planType;
    if (previous) {
      action = 'Updated';
      if (previous.enabled !== undefined) account.enabled = previous.enabled;
      if (previous.priority !== undefined) account.priority = previous.priority;
      if (previous.maxConcurrent !== undefined) account.maxConcurrent = previous.maxConcurrent;
      cfg.accounts[idx] = account;
    } else {
      cfg.accounts.push(account);
    }
    cfg.provider = 'cursor';
  });
  console.log(`${action} Cursor account "${name}"${usage?.planName ? ` (${usage.planName})` : ''}`);
  console.log(`Saved to ${getConfigPath()}`);
  machine.saved = name; // on disk now: a cancel during the live apply below still ends ok
  await noteRunningServerReload(savedConfig);
  return name;
}

async function upsertCodexAccount(name, creds, source = 'unknown') {
  const requested = name;
  if (!name) name = creds.email;
  let action = 'Added';
  let replaced = null; // [local patch: revoke-on-replace]
  const savedConfig = await atomicConfigUpdate(cfg => {
    assertNameFree(cfg, requested);
    if (!name) {
      let n = 1;
      do { name = `codex-account-${n++}`; } while (cfg.accounts.some(a => a.name === name));
    }
    const account = {
      name,
      provider: 'codex',
      type: 'oauth',
      source,
      accountUuid: creds.accountId,
      accountId: creds.accountId,
      accessToken: creds.accessToken,
      refreshToken: creds.refreshToken,
      idToken: creds.idToken,
      expiresAt: creds.expiresAt,
      email: creds.email,
      planType: creds.planType,
    };
    let idx = cfg.accounts.findIndex(a =>
      a.accountUuid === creds.accountId || a.accountId === creds.accountId);
    if (idx < 0) idx = cfg.accounts.findIndex(a => a.name === name);
    if (idx >= 0) {
      replaced = { ...cfg.accounts[idx], provider: cfg.accounts[idx].provider || cfg.provider || 'codex' };
    }
    if (idx >= 0) {
      action = 'Updated';
      const previous = cfg.accounts[idx];
      if (previous.enabled !== undefined) account.enabled = previous.enabled;
      if (previous.priority !== undefined) account.priority = previous.priority;
      if (previous.maxConcurrent !== undefined) account.maxConcurrent = previous.maxConcurrent;
      if (previous.subscriptionCancellation !== undefined) {
        account.subscriptionCancellation = previous.subscriptionCancellation;
      }
      cfg.accounts[idx] = account;
    } else {
      cfg.accounts.push(account);
    }
    cfg.provider = 'codex';
  });
  console.log(`${action} Codex account "${name}"`);
  console.log(`Saved to ${getConfigPath()}`);
  machine.saved = name; // on disk now: a cancel during the live apply below still ends ok
  await noteRunningServerReload(savedConfig);
  await revokeReplacedCodexToken(replaced, creds, name, savedConfig);
  return name;
}

// ── config sync helpers ─────────────────────────────────────

// ── helpers ─────────────────────────────────────────────────

function isCodexMode(config) {
  // The env leg matters for the SUPERVISED WORKER: it is forked with plain
  // ['server'] args (cliProvider = 'anthropic') and only inherits
  // TEAMCLAUDE_PROVIDER. getConfigPath() already picked teamcodex.json off the
  // same env var, so a provider-less config file must not flip the worker into
  // anthropic semantics (stream recovery, auth headers, default upstream).
  return config?.provider === 'codex' || cliProvider === 'codex'
    || process.env.TEAMCLAUDE_PROVIDER === 'codex';
}

/**
 * Config/mode disagreement (combinations involving agy or grok only): agy/grok
 * mode accepts an existing file only when it names that same provider; any
 * other mode refuses an agy or grok config.
 */
function poolConfigMismatch(configuredProvider, dedicatedMode, configExists) {
  return dedicatedMode
    ? configExists && configuredProvider !== dedicatedMode
    : ['agy', 'grok', 'cursor'].includes(configuredProvider);
}

function isAgyMode(config) {
  // Same three legs as isCodexMode: subcommand prefix, config, inherited env
  // (the supervised worker only carries TEAMCLAUDE_PROVIDER).
  return config?.provider === 'agy' || cliProvider === 'agy'
    || process.env.TEAMCLAUDE_PROVIDER === 'agy';
}

function isGrokMode(config) {
  return config?.provider === 'grok' || cliProvider === 'grok'
    || process.env.TEAMCLAUDE_PROVIDER === 'grok';
}

function isCursorMode(config) {
  return config?.provider === 'cursor' || cliProvider === 'cursor'
    || process.env.TEAMCLAUDE_PROVIDER === 'cursor';
}

/** This pool's key (REMOTE_PORTS, CLIENT_POOLS): agy, grok, cursor, codex or claude. */
function currentPoolKey(config) {
  if (isAgyMode(config)) return 'agy';
  if (isGrokMode(config)) return 'grok';
  if (isCursorMode(config)) return 'cursor';
  return isCodexMode(config) ? 'codex' : 'claude';
}

/** The wrapper command of this pool, for "run this next" hints. */
// Commit of this install (`<pool> update` records it), else of the checkout.
function installedCommit() {
  const root = dirname(dirname(RUNTIME_ENTRY_PATH));
  try {
    const commit = readFileSync(join(root, '.teamproxy-commit'), 'utf8').trim();
    if (commit) return commit.slice(0, 8);
  } catch { /* not an updated install */ }
  const git = spawnSync('git', ['-C', root, 'rev-parse', '--short=8', 'HEAD'], { encoding: 'utf8', timeout: 2000 });
  return git.status === 0 ? git.stdout.trim() || null : null;
}

// ── remote (tailscale serve) ────────────────────────────────

function runTailscale(tsArgs) {
  const result = spawnSync(tailscaleBin(), tsArgs, { encoding: 'utf8', timeout: 20_000 });
  if (result.error) return { ok: false, out: '', err: result.error.code === 'ENOENT' ? 'tailscale command not found' : result.error.message };
  return { ok: result.status === 0, out: result.stdout || '', err: (result.stderr || '').trim() };
}

function tailscaleJson(tsArgs) {
  const result = runTailscale(tsArgs);
  if (!result.ok) return { error: result.err || `tailscale ${tsArgs.join(' ')} failed` };
  try { return { value: JSON.parse(result.out) }; } catch { return { error: `tailscale ${tsArgs.join(' ')}: unreadable JSON` }; }
}

async function remoteCommand() {
  const sub = args[1];
  const cli = cliName();
  // Not from the command name: teambuild would give 'build', which has no remote port.
  const pool = currentPoolKey(onDisk);
  if (sub === 'use') {
    if (!CLIENT_POOLS[pool]) {
      console.error(`${cli} remote use: 이 풀은 HTTP/2(h2c)라 tailscale serve로 원격 공유가 안 됩니다. 클라이언트 모드는 teamclaude·teamcodex·teamagy·teamgrok만 됩니다.`);
      return 1;
    }
    const config = await loadConfig();
    return remoteUseCommand(args.slice(2), {
      config, configPath: getConfigPath(), update: atomicConfigUpdate, pool,
      // A supervisor (launchd/systemd/Windows task) or a running server of this pool: client mode would strand it.
      localServer: async () => {
        const service = poolService(cli, resolve(getConfigPath()));
        if (service) return service;
        // Only a server of this config (its state file): another config's server may share the default port.
        const running = config && await readServerState() ? await findRunningServer(config) : null;
        return running ? { label: `서버(pid ${running.pid ?? '?'}, 포트 ${running.port})`, off: `${cli} stop` } : null;
      },
    });
  }
  if (REMOTE_CLIENT) {
    console.log(`이 기계는 원격 풀 클라이언트입니다: ${REMOTE_CLIENT.url} (토큰 있음 — 보이지 않음)`);
    if (sub === 'status' || sub == null) return 0;
    console.error(`${cli} remote ${sub}: 원격 접속 켜고 끄기·토큰은 풀 기계에서 합니다. 클라이언트 모드 끄기: ${cli} remote use --off`);
    return 1;
  }
  const config = await loadOrCreateConfig();
  const port = remotePort(pool, config.remote);
  const localPort = config.proxy.port;
  const urlFor = dnsName => (dnsName ? `https://${dnsName}:${port}` : `https://<this machine>.ts.net:${port}`);
  // Remote access is meant to arrive through serve only; a wider bind is the old default.
  const host = typeof config.proxy?.host === 'string' ? config.proxy.host.trim() : '';
  const bindNote = ['127.0.0.1', 'localhost', '::1'].includes(host) ? null
    : `Note: proxy.host is ${host ? `"${host}"` : 'unset'}, so the proxy also listens beyond loopback (guarded by proxy.apiKey only). `
      + `Set "proxy.host": "127.0.0.1" and restart (${cli} restart) so tailscale serve is the only way in.`;

  if (sub === 'token') {
    if (args.includes('--rotate')) {
      let token;
      await atomicConfigUpdate(cfg => { cfg.remote = { ...cfg.remote, token: newRemoteToken() }; token = cfg.remote.token; });
      console.log(token);
      console.error('New remote token saved; the old one stops working now. Update the phone/app key.');
      return 0;
    }
    if (!config.remote?.token) {
      console.error(`No remote token yet. Run: ${cli} remote on   (or ${cli} remote token --rotate)`);
      return 1;
    }
    console.log(config.remote.token);
    return 0;
  }

  if (sub === 'on') {
    const status = tailscaleJson(['status', '--json']);
    if (status.error) { console.error(`Tailscale is not usable here: ${status.error}`); return 1; }
    const self = selfFromStatus(status.value);
    if (!self.login) { console.error('Tailscale is not logged in on this machine. Log in, then retry.'); return 1; }
    const running = await findRunningServer(config);
    if (running) {
      const res = await fetch(`http://127.0.0.1:${running.port}/teamclaude/status`, { signal: AbortSignal.timeout(5000) }).catch(() => null);
      if (res?.headers.get('x-teamproxy-remote') !== '1') {
        console.error(`The running ${cli} server predates remote access; it would treat tailnet requests as local.`);
        console.error(`Update and restart it first (${cli} update), then run ${cli} remote on again.`);
        return 1;
      }
    }
    const updated = await atomicConfigUpdate(cfg => {
      const remote = { ...cfg.remote, enabled: true };
      if (!remote.token) remote.token = newRemoteToken();
      if (!Array.isArray(remote.allowLogins) || !remote.allowLogins.length) remote.allowLogins = [self.login];
      cfg.remote = remote;
    });
    const served = runTailscale(serveArgs(true, port, localPort));
    if (!served.ok) {
      console.error(`tailscale serve failed: ${served.err || 'unknown error'}`);
      console.error('Remote access is enabled in the config, but nothing is served yet.');
      return 1;
    }
    console.log(`Remote on: ${urlFor(self.dnsName)} → http://127.0.0.1:${localPort} (tailnet only, no Funnel)`);
    console.log(`  Allowed Tailscale logins: ${updated.remote.allowLogins.join(', ')}`);
    console.log(`  Phone page: ${urlFor(self.dnsName)}/teamproxy/hud`);
    console.log(`  Token:      ${cli} remote token`);
    if (!running) console.log(`  The proxy is not running; start it with: ${cli} server`);
    if (bindNote) console.log(bindNote);
    return 0;
  }

  if (sub === 'off') {
    await atomicConfigUpdate(cfg => { cfg.remote = { ...cfg.remote, enabled: false }; });
    const served = runTailscale(serveArgs(false, port, localPort));
    console.log(`Remote off: requests through tailscale serve are refused${served.ok ? '; serve on :' + port + ' removed' : ''}.`);
    if (!served.ok) console.log(`  tailscale serve --https=${port} off: ${served.err || 'failed'} (nothing to remove, or remove it by hand)`);
    return 0;
  }

  if (sub === 'status' || sub == null) {
    const remote = config.remote || {};
    const self = selfFromStatus(tailscaleJson(['status', '--json']).value);
    const serve = tailscaleJson(['serve', 'status', '--json']);
    const state = serve.value ? serveState(serve.value, port, localPort) : null;
    console.log(`Remote:   ${remote.enabled === true ? 'on' : 'off'}`);
    console.log(`Address:  ${urlFor(self.dnsName)} → http://127.0.0.1:${localPort}`);
    console.log(`Serve:    ${state ? (state.served ? `on → ${state.target}${state.matches ? '' : ' (NOT this proxy)'}` : 'off') : `unknown (${serve.error})`}`);
    if (state?.funnel) console.log(`WARNING:  Funnel is on for :${port} — the pool is public. Run: tailscale funnel --https=${port} off`);
    console.log(`Token:    ${remote.token ? `set (show: ${cli} remote token)` : 'none'}`);
    console.log(`Logins:   ${(remote.allowLogins || []).join(', ') || '(none)'}`);
    if (remote.enabled === true && state && !state.served) console.log(`  Enabled but not served. Run: ${cli} remote on`);
    if (remote.enabled !== true && state?.served) console.log(`  Served but disabled: requests are refused. Remove it: ${cli} remote off`);
    if (bindNote) console.log(bindNote);
    return 0;
  }

  console.error(`Usage: ${cli} remote on|off|status|token [--rotate] | use <URL> [--token-file PATH] [--no-check] | use --off`);
  return 1;
}

function cliName(config) {
  if (isAgyMode(config)) return 'teamagy';
  if (isGrokMode(config)) return 'teamgrok';
  if (isCursorMode(config)) return 'teambuild';
  return isCodexMode(config) ? 'teamcodex' : 'teamclaude';
}

async function resolveAccounts(config) {
  const accounts = [];
  for (const acct of config.accounts) {
    if (acct.type === 'oauth') {
      if (acct.importFrom) {
        try {
          const creds = acct.provider === 'codex'
            ? await importCodexCredentials(acct.importFrom)
            : await importCredentials(acct.importFrom);
          // Carry accountUuid through so the live account can be matched UUID-first
          // on sync (otherwise it stays null and a name change misroutes the update).
          accounts.push({
            name: acct.name,
            provider: acct.provider || config.provider || 'anthropic',
            type: 'oauth',
            accountUuid: acct.accountUuid,
            maxConcurrent: acct.maxConcurrent,
            enabled: acct.enabled,
            priority: acct.priority,
            subscriptionDisabled: acct.subscriptionDisabled,
            subscriptionCancellation: acct.subscriptionCancellation,
            ...creds,
          });
          console.log(`Imported "${acct.name}" from ${acct.importFrom}`);
        } catch (err) {
          console.error(`Failed to import "${acct.name}": ${err.message}`);
        }
      } else if (acct.accessToken) {
        accounts.push(acct);
      } else {
        console.error(`No token for "${acct.name}", skipping`);
      }
    } else if (acct.type === 'apikey' && acct.apiKey) {
      accounts.push(acct);
    }
  }
  return accounts;
}

function argValue(flag) {
  const i = args.indexOf(flag);
  return (i >= 0 && args[i + 1]) ? args[i + 1] : null;
}

function handleServerListenError(err, port) {
  if (err.code === 'EADDRINUSE') {
    const cli = cliName();
    console.error(`[${cli}] Port ${port} is already in use.`);
    console.error(`Another ${cli} proxy may already be running.`);
    console.error(`  See it:     ${cli} status`);
    console.error(`  Stop it:    ${cli} stop`);
    console.error(`  Restart it: ${cli} restart`);
  } else if (err.code === 'EACCES') {
    console.error(`[TeamClaude] Permission denied while listening on port ${port}.`);
    console.error('Choose a non-privileged port in the TeamClaude config.');
  } else {
    console.error(`[TeamClaude] Failed to listen on port ${port}: ${err.message}`);
  }
  process.exit(1);
}
