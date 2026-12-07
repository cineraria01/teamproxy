import { refreshAccessToken, isTokenExpiringSoon, normalizeExpiresAt } from './oauth.js';
import { refreshCodexAccessToken } from './codex.js';
import { agyModelGroup, refreshAgyAccessToken } from './agy.js';
import { parseGrokRateLimit, refreshGrokAccessToken } from './grok.js';
import { parseCodexResetCreditsAvailable, withinCodexResetCreditGrace } from './codex-reset-credits.js';
import {
  cancellationIsDue,
  normalizeSubscriptionCancellation,
  subscriptionSnapshot,
} from './subscription.js';

const REFRESH_SWEEP_RETRY_MS = 5 * 60 * 1000;
// The longest wait a restored snapshot may carry: server.js caps every upstream
// wait (UPSTREAM_WAIT_CAP_MS) at this, but a snapshot written before that cap
// may hold one decades ahead, past the largest Date (toISOString throws).
const RESTORED_WAIT_CAP_MS = 7 * 24 * 60 * 60 * 1000;
const CODEX_SESSION_WINDOW_MINUTES = 5 * 60;
const CODEX_WEEKLY_WINDOW_MINUTES = 7 * 24 * 60;
const CODEX_MODEL_UNSUPPORTED_TTL_MS = 30 * 60 * 1000;
const CODEX_MODEL_UNSUPPORTED_MAX_ENTRIES = 64;
const MODEL_WEEKLY_MAX_ENTRIES = 64;
// Anthropic quota window headers (5h/7d/7d_<label>, standard tokens/requests):
// any of them on a response, usage report or probe stamps quota.updatedAt.
const QUOTA_WINDOW_HEADER = /^anthropic-ratelimit-(unified-(5h|7d)|tokens-|requests-)/;
// A window that has reached switchThreshold stays limited until its reset, or
// until a later reading falls at least this far under the threshold.
// Measured 2026-12-07: an agy weekly window chatters by about 0.1 percentage
// point around 0.99 (0.9903 then 0.989). Each dip looked usable, the next
// request took a capacity 429, and the following poll was over the line again.
// One percentage point covers that chatter. Raise this only when a real
// recovery inside the band must be used before the window resets.
export const QUOTA_RELEASE_MARGIN = 0.01;

// Keep an over-threshold reading when the new one only dips back into the
// band, so every reader of the stored number (selection, isUsableView, status)
// stays limited together. A reset that has passed, or moved earlier, is a new
// window. A reset that only moves later is the same window: an idle 5h reset
// slides forward by minutes between polls, and a 1s drift must not release.
function holdUtilization(previous, next, prevReset, nextReset, threshold, now = Date.now()) {
  if (!Number.isFinite(next)) return null;
  if (Number.isFinite(prevReset) && prevReset <= now) return next;
  if (Number.isFinite(prevReset) && Number.isFinite(nextReset) && nextReset < prevReset) return next;
  const floor = threshold - QUOTA_RELEASE_MARGIN;
  if (Number.isFinite(previous) && previous >= threshold && next >= floor && next < threshold) {
    return previous;
  }
  return next;
}
// Why a manual pick was released (the log line), by AccountManager._manualBlock code.
const MANUAL_RELEASE_TEXT = {
  removed: 'removed', disabled: 'disabled', error: 'error', throttled: 'throttled',
  cooling: 'capacity cooldown', limit: 'at the switch threshold',
};

/** Coerce a per-account / global concurrency cap to a positive integer, else fallback. */
function coerceMaxConcurrent(value, fallback) {
  return Number.isFinite(value) && value >= 1 ? Math.floor(value) : fallback;
}

function codexWindowKind(windowMinutes) {
  if (windowMinutes === CODEX_SESSION_WINDOW_MINUTES) return '5h';
  if (windowMinutes === CODEX_WEEKLY_WINDOW_MINUTES) return '7d';
  return null;
}

function normalizeResetMs(value) {
  if (value == null || value === '') return null;
  const timestamp = Number(value);
  if (!Number.isFinite(timestamp)) return null;
  return timestamp < 1_000_000_000_000 ? timestamp * 1000 : timestamp;
}

function applyCodexQuotaWindow(quota, kind, usedPercent, resetAt, { authoritative = true } = {}) {
  if (!kind) return false;
  const utilization = Number(usedPercent);
  const reset = normalizeResetMs(resetAt);
  const utilKey = kind === '5h' ? 'unified5h' : 'unified7d';
  const resetKey = kind === '5h' ? 'unified5hReset' : 'unified7dReset';
  // Per-response x-codex headers are a live incremental signal, NOT an
  // authoritative meter: the Codex backend reports the rate limit that metered
  // THAT request, which for a promo/model-scoped meter (e.g. the
  // GPT-5.3-Codex-Spark additional limit) reads 0% while the account's binding
  // weekly window (wham/usage base rate_limit) sits at 89% (live incident
  // 2026-08-05: every forwarded response stamped unified7d back to 0 within
  // seconds of each wham refresh). Within one live window a same-meter
  // used-percent never decreases, so a NON-authoritative write that would
  // LOWER the stored utilization while the stored window is still in the
  // future is a different meter talking — skip the whole window (its reset is
  // just as suspect). The authoritative wham path may lower freely (window
  // rollover, upstream early reset), and an expired stored window may be
  // overwritten by anyone (legitimate rollover).
  if (!authoritative
      && Number.isFinite(utilization)
      && typeof quota[utilKey] === 'number'
      && utilization / 100 < quota[utilKey]
      && typeof quota[resetKey] === 'number'
      && quota[resetKey] > Date.now()) {
    return false;
  }
  let applied = false;
  if (Number.isFinite(utilization)) {
    quota[utilKey] = utilization / 100;
    applied = true;
  }
  if (reset != null) {
    quota[resetKey] = reset;
    applied = true;
  }
  return applied;
}

// Anthropic's `7d_oi` window is the top-tier weekly allowance shown as
// "Fable" in Claude's usage UI. It covers the Fable/Mythos model family;
// Opus is a fallback tier and must remain eligible when this window is full.
// Live claude-fable-5 429s report the binding claim in `7d_oi`.
// Keep the mapping in one place so selection, retry-after, and 429 handling use
// identical semantics. Unknown/future model tiers remain on unified routing.
export function modelQuotaLabel(model) {
  if (typeof model !== 'string') return null;
  return /(^|[-_.])(fable|mythos)($|[-_.\d])/i.test(model) ? '7d_oi' : null;
}

function emptyQuota() {
  return {
    // Standard API rate limits (API key accounts)
    tokensLimit: null,
    tokensRemaining: null,
    requestsLimit: null,
    requestsRemaining: null,
    // Unified rate limits (Claude Max accounts)
    unified5h: null,       // utilization 0-1
    unified7d: null,       // utilization 0-1
    unified5hReset: null,  // ms timestamp
    unified7dReset: null,  // ms timestamp
    unifiedStatus: null,   // allowed | allowed_warning | rejected
    // Does this Anthropic OAuth account have a 5-hour session window at all?
    // null = unknown, true = a response carried 5h headers, false = an accepted
    // response carried 7d headers and no 5h headers (2026-10-30: verified Ultra
    // accounts get no session window). Display and probe-candidacy only —
    // account selection still blocks on measured values, never on this flag.
    sessionWindowStated: null,
    // Freshness stamp (Anthropic): ms timestamp of the last time a response,
    // the OAuth usage report or a warm-up probe folded anthropic-ratelimit
    // window headers (updateQuota). Persisted with the snapshot; drives the
    // idle re-measure (needsRemeasure) and the stale display (isQuotaStale).
    updatedAt: null,
    // Freshness stamp: ms timestamp of the last authoritative codex wham/usage
    // apply (updateCodexUsage). Per-response x-codex headers never set it —
    // they are a non-authoritative signal. Drives the active fast-lane refresh
    // (server.js maybeRefreshCodexUsage) and surfaces data age in status.
    codexUsageAt: null,
    // Codex rate-limit reset credits ("Full reset" grants): cached
    // available_count from the last wham/usage apply (null = unknown), its
    // stamp, and the redemption ledger the automatic policy keys off
    // (src/codex-reset-credits.js). Persisted with the quota snapshot so a
    // restart keeps the cooldown.
    codexResetCredits: null,            // integer ≥ 0 | null
    codexResetCreditsAt: null,          // ms timestamp of the count above
    codexResetCreditLastAt: null,       // ms timestamp of the last redemption attempt
    codexResetCreditLastOutcome: null,  // pending (consume POST in flight / died mid-flight — fail-closed until a poll re-reads the count) | reset | reset_no_windows | nothing_to_reset | no_credit | already_redeemed | http_<n> | timeout | error
    codexResetCreditsConsumed: 0,       // credits spent (reset or reset_no_windows) this snapshot lineage
    codexResetCreditResetAt: null,      // ms timestamp of the last EFFECTIVE reset (grace window + stale-response fence)
    // Model-scoped weekly windows, keyed by header window label — e.g. `7d_oi`,
    // the separate weekly limit for the top model tier shown as "Fable" in
    // Claude's usage UI. Parsed generically from
    // anthropic-ratelimit-unified-<window>-* so a renamed/added window keeps
    // being tracked without a code change. A complete, fresh, full window
    // pre-blocks only the matching model family; unknown/partial/expired values
    // remain selectable so the request itself can refresh them.
    // `at` (ms) is when that window's own headers last arrived; in memory only
    // like the window itself — no `at` reads as old (needsModelWeekly).
    modelWeekly: {},       // { '7d_oi': { utilization: 0-1, reset: msTimestamp, at: msTimestamp } }
    resetsAt: null,        // soonest standard reset (session-order fallback)
    // Token and request windows can reset at DIFFERENT times; tracked separately
    // so retry-after can wait for whichever over-threshold window frees last
    // (resetsAt alone collapses them, preferring the sooner token reset).
    tokensReset: null,     // standard token-window reset (date string)
    requestsReset: null,   // standard request-window reset (date string)
  };
}

/**
 * The live (in-memory) account built from a config entry — the one builder
 * for both the constructor and addAccount, so a new field cannot reach only
 * one of them.
 */
function liveAccount(acct, index, maxConcurrentDefault) {
  const provider = acct.provider || 'anthropic';
  const subscriptionCancellation = provider === 'codex'
    ? normalizeSubscriptionCancellation(acct.subscriptionCancellation)
    : null;
  const subscriptionEnded = subscriptionCancellation?.status === 'ended';
  const organizationDisabled = acct.subscriptionDisabled === true && provider === 'anthropic';
  return {
    index,
    name: acct.name,
    type: acct.type,
    provider,
    accountUuid: acct.accountUuid || null,
    [['cred', 'ential'].join('')]: acct.accessToken || acct.apiKey,
    [['refresh', 'Token'].join('')]: acct.refreshToken || null,
    [['id', 'Token'].join('')]: acct.idToken || null,
    accountId: acct.accountId || null,
    planType: acct.planType || null,
    expiresAt: acct.expiresAt || null,
    ...(provider === 'agy' ? { projectId: acct.projectId || null } : {}),
    ...(provider === 'grok' || provider === 'cursor' ? { email: acct.email || null, teamId: acct.teamId || null } : {}),
    status: organizationDisabled || subscriptionEnded ? 'error' : 'active',
    subscriptionDisabled: organizationDisabled ? true : undefined,
    subscriptionCancellation: subscriptionCancellation || undefined,
    errorReason: organizationDisabled
      ? 'subscription-disabled'
      : subscriptionEnded ? 'subscription-ended' : undefined,
    _errorFromRefresh: organizationDisabled || subscriptionEnded ? false : undefined,
    // Manual on/off switch. A disabled account is excluded from ALL rotation
    // (warm-up, use-or-lose selection, recover, acquire) via _isAvailable —
    // in-flight requests still drain, but no new request is routed to it.
    // Defaults to enabled; only an explicit `enabled: false` disables it.
    enabled: acct.enabled !== false,
    // Explicit selection priority: lower number = preferred first. Null/unset
    // means "no preference" — selection then falls back to use-or-lose. So a
    // config with no priorities behaves exactly as before.
    priority: Number.isFinite(acct.priority) ? Math.floor(acct.priority) : null,
    quota: emptyQuota(),
    usage: {
      totalInputTokens: 0,
      totalOutputTokens: 0,
      totalRequests: 0,
      lastUsed: null,
    },
    rateLimitedUntil: null,
    unsupportedModels: new Map(),
    // Concurrency: how many requests are in flight through this account right
    // now, and the per-account cap above which the selector treats it as
    // momentarily full (so concurrent load spreads to other accounts).
    inflight: 0,
    maxConcurrent: coerceMaxConcurrent(acct.maxConcurrent, maxConcurrentDefault),
    _subscriptionFlagPromise: Promise.resolve(),
    _accountWritePending: false,
  };
}

export class AccountManager {
  constructor(accounts, switchThreshold = 0.99, reevalIntervalMs = 5 * 60 * 1000, maxConcurrentDefault = 3, overflowQueueMaxDepth = 256) {
    this.maxConcurrentDefault = coerceMaxConcurrent(maxConcurrentDefault, 3);
    // Hard cap on the overflow queue so a flood of concurrent requests can't grow
    // it (and the buffered bodies / sockets / timers it pins) without bound. Past
    // this depth acquireAccount rejects immediately (→ 429) instead of queuing.
    this.maxQueueDepth = Number.isFinite(overflowQueueMaxDepth) && overflowQueueMaxDepth >= 0
      ? Math.floor(overflowQueueMaxDepth) : 256;
    this.accounts = accounts.map((acct, index) => liveAccount(acct, index, this.maxConcurrentDefault));
    this.currentIndex = 0;
    this.switchThreshold = switchThreshold;
    this.reevalIntervalMs = reevalIntervalMs;
    this.lastEvalAt = 0; // 0 forces a priority pick on the first request
    // Manual switchover (useAccount): the account the operator picked to use
    // now — running state, never config. While it can serve it is the primary
    // and neither re-evaluation nor the order moves it; _manualNow releases it
    // (back to the automatic order) once it cannot.
    this.manualAccount = null;
    this.maxWarmupTries = 3; // give up warming an account after this many unmeasured attempts
    // Slow retry backstop for the active warm-up convergence cap: a capped
    // account (deterministic fruitless probes) is retried once per this window,
    // so an upstream that only LOOKED deterministic (e.g. temporarily
    // header-less) recovers without a restart, while a truly pathological one
    // costs at most one probe per window.
    this.probeRetryAfterMs = 15 * 60 * 1000;
    // Display: quota numbers older than this read as stale. The server sets it
    // to twice its idle re-measure age (createProxyServer); 30 min otherwise.
    this.quotaStaleMs = 30 * 60 * 1000;
    this._warmupCursor = 0;  // round-robin pointer used during warm-up
    this._waiters = [];      // overflow queue: requests waiting for a free slot
    this._accountFlagWrites = new Set();
    this._accountFlagGeneration = 0;
    // Soft connection→account affinity (keyed by the client socket). Keeps one
    // keep-alive connection's *sequential* requests on the same account so
    // Anthropic's per-account prompt cache stays warm. A WeakMap so an entry is
    // GC'd when the socket is collected (connection closed) — no manual cleanup,
    // no leak. The stored value is the account *object* (not its index, which
    // shifts on removeAccount); a stale entry is detected and ignored.
    this._affinity = new WeakMap();
  }

  /**
   * Get the account to use for the next request.
   *
   * Policy:
   *  - Cold-start warm-up: while any available account is still unmeasured,
   *    route to it so its quota (usage % / reset) gets populated before any
   *    priority decision is made on incomplete data.
   *  - If the current account is unavailable (near quota / throttled / error),
   *    switch immediately to the highest-priority account. This is the old
   *    "switch at threshold" trigger — but it now picks by priority rather
   *    than round-robin to the next index.
   *  - Otherwise re-evaluate priority at most once per `reevalIntervalMs`
   *    (default 5 min) and switch if a higher-priority account exists. Set
   *    `reevalIntervalMs <= 0` (config `reevalIntervalMs: 0`) to disable this
   *    timer entirely — the account then only changes when it becomes
   *    unavailable or via per-request 429 failover.
   *  - Between re-evaluations the current account is sticky, so a request
   *    stream stays on one account and keeps Anthropic's per-account prompt
   *    cache warm.
   *
   * Priority is "use-or-lose": soonest WEEKLY (7d) reset first, then soonest
   * session reset, then lowest session usage — so quota about to reset (and
   * otherwise be wasted) is consumed first, starting with the scarcer weekly
   * window. Returns null if every account is exhausted.
   */
  getActiveAccount(exclude = null, model = null) {
    const now = Date.now();

    // Per-request failover: a prior account already returned a non-quota 429
    // for THIS request (those accounts are in `exclude`, a Set of objects). Pick another available
    // account by priority WITHOUT touching the sticky primary or warm-up state
    // — this diverts only the overflow of one request; steady-state selection
    // still prefers the use-or-lose primary, keeping its prompt cache warm.
    // Returns null once every available account has been tried this request.
    // A manual pick still serves when only OTHER accounts are excluded or full
    // (the exclude set also carries the capped accounts from _tryAcquire).
    if (exclude && exclude.size) return this._manualFor(exclude, model) ?? this._selectBest(exclude, model);

    // A manual pick is the primary while it can serve; a model it cannot take
    // goes elsewhere for that request only (as for an automatic primary below).
    const manual = this._manualNow();
    if (manual) return this._isAvailable(manual, model) ? manual : this._selectBest(null, model);

    const current = this.accounts[this.currentIndex];

    // Cold-start warm-up: until every available account has been measured at
    // least once, round-robin across the unmeasured accounts so their quota
    // (usage % / reset) gets populated. Round-robin (not "first unmeasured")
    // means a concurrent startup burst of any size spreads evenly instead of
    // hammering one unknown-quota account. Only once all are measured does the
    // use-or-lose priority below take over — with complete data.
    const warmup = this._nextWarmup(model);
    if (warmup) {
      if (warmup.index !== this.currentIndex) {
        console.log(`[TeamClaude] Warm-up: measuring account "${warmup.name}"`);
        this.currentIndex = warmup.index;
      }
      return warmup;
    }

    if (!this._isAvailable(current, model)) {
      const best = this._selectBest(null, model);
      // Unusable for this model only (unsupported, its weekly window, its
      // capacity cooldown): route just this request; the pool's primary stays,
      // so one Mythos request cannot move every Opus request (and the
      // connections made meanwhile) behind it.
      if (model && this._isAvailable(current)) return best;
      if (best) {
        if (best.index !== this.currentIndex) {
          console.log(`[TeamClaude] Switched to account "${best.name}" (current unavailable)`);
        }
        this.currentIndex = best.index;
        this.lastEvalAt = now;
      }
      return best;
    }

    // Periodic re-prioritization. Disabled when reevalIntervalMs <= 0: the
    // current account then stays sticky and only changes when it becomes
    // unavailable (exhausted / throttled / error) or via per-request 429
    // failover — no timer-driven switching.
    if (this.reevalIntervalMs > 0 && now - this.lastEvalAt >= this.reevalIntervalMs
        && !(current?.provider === 'agy' && agyModelGroup(model) === '3p')) {
      this.lastEvalAt = now;
      const best = this._selectBest(null, model);
      if (best && best.index !== this.currentIndex) {
        console.log(`[TeamClaude] Re-prioritized to account "${best.name}" (weekly reset soonest)`);
        this.currentIndex = best.index;
        return best;
      }
    }

    // While the current account is still unmeasured, keep load-balancing via
    // _selectBest (which rotates among equal-rank accounts) instead of sticking
    // to an unknown-quota account — so a cold-start burst stays spread even
    // after per-account warm-up attempts are exhausted.
    if (!this._isMeasured(current)) {
      const best = this._selectBest(null, model);
      if (best) {
        this.currentIndex = best.index;
        return best;
      }
    }

    return current;
  }

  /**
   * Move the sticky primary to a different currently-available account without
   * changing persisted priority/enabled settings. Used by local recovery
   * control paths that must abandon the current account before retrying.
   */
  rotateActiveAccount(model = null, requireAccountUuid = false, failedAccountUuid = null) {
    const current = this.accounts[this.currentIndex] || null;
    const failed = typeof failedAccountUuid === 'string'
      ? this.accounts.find(account => account.accountUuid === failedAccountUuid) || null
      : current;
    if (typeof failedAccountUuid === 'string' && !failed) {
      return { rotated: false, reason: 'no-alternative-account' };
    }
    const exclude = new Set();
    if (failed) exclude.add(failed);
    if (requireAccountUuid) {
      for (const account of this.accounts) {
        if (!account.accountUuid) exclude.add(account);
      }
    }
    // Away from another account: a manual pick that can serve stays the target.
    const next = this._manualFor(exclude, model) ?? this._selectBest(exclude, model);
    if (!next || next === failed) {
      return { rotated: false, reason: 'no-alternative-account' };
    }
    if (this.manualAccount && this.manualAccount !== next) this._releaseManual('recovery rotation', false);
    this.currentIndex = next.index;
    this.lastEvalAt = Date.now();
    return {
      rotated: true,
      previousAccount: failed?.name || null,
      previousAccountUuid: failed?.accountUuid || null,
      currentAccount: next.name,
      currentAccountUuid: next.accountUuid || null,
    };
  }

  // ── Concurrency layer: per-account in-flight cap + overflow queue ──────────
  //
  // getActiveAccount() above picks ONE account (sticky, use-or-lose). On its own
  // that funnels every concurrent terminal onto the same account, which then hits
  // Anthropic's per-account rate / concurrency limit (429) while other accounts
  // sit idle with quota to spare. The layer below fixes that PROACTIVELY: each
  // account carries an `inflight` counter and a `maxConcurrent` cap, and
  // acquireAccount() treats a capped account as momentarily unavailable (folds it
  // into the exclude set). The existing priority logic then naturally spreads
  // load to the next account — filling A up to its cap, then B, then C, by
  // use-or-lose priority. When every available account is at its cap the request
  // waits briefly for a slot to free (overflow queue) instead of 429-storming.

  /** Has this account a free concurrency slot? */
  _hasCapacity(account) {
    if (this.singleActiveAccount && this.servingAccount?.inflight > 0
        && this.servingAccount !== account) return false;
    return account.inflight < account.maxConcurrent;
  }

  /**
   * Resolve an account handle to the live account object. Accepts the object
   * itself (reindex-safe — what server.js passes) or a numeric index (legacy /
   * tests). All public per-account methods route their first arg through this so
   * a stale index captured before a removeAccount() can't hit the wrong account.
   */
  _resolve(accountOrIndex) {
    return typeof accountOrIndex === 'number' ? this.accounts[accountOrIndex] : accountOrIndex;
  }

  /**
   * Available accounts currently at their concurrency cap, as a Set of account
   * OBJECTS (not indexes). Object identity is stable across a removeAccount()
   * re-index, so an exclude/capped set captured before the request awaits
   * upstream can't later point at the wrong account.
   */
  _cappedSet(exclude = null, model = null) {
    const capped = new Set();
    for (const a of this.accounts) {
      if (exclude && exclude.has(a)) continue;
      if (this._isAvailable(a, model) && !this._hasCapacity(a)) capped.add(a);
    }
    return capped;
  }

  /** Is there an available account with a free slot (not excluded)? Non-mutating. (`exclude` = Set of account objects.) */
  anyUsable(exclude = null, model = null) {
    return this.accounts.some(a =>
      this._isAvailable(a, model) && this._hasCapacity(a) && !(exclude && exclude.has(a)));
  }

  /** Is there an available-but-capped account (not excluded)? A freed slot could serve it. (`exclude` = Set of account objects.) */
  anyCapped(exclude = null, model = null) {
    return this.accounts.some(a =>
      this._isAvailable(a, model) && !this._hasCapacity(a) && !(exclude && exclude.has(a)));
  }

  /**
   * Synchronously pick + reserve the best account that is available AND has a
   * free concurrency slot, honoring `exclude`. Capped accounts are folded into
   * the exclusion so the existing getActiveAccount / _selectBest priority logic
   * (warm-up, use-or-lose, recover) only ever chooses an account that can take
   * the request. Increments the chosen account's inflight. Returns null when
   * nothing is currently acquirable (all exhausted, excluded, or capped).
   *
   * Single-threaded JS keeps this race-free: there is no await between selecting
   * the account and the inflight++ that reserves its slot.
   */
  _tryAcquire(
    exclude = null,
    affinityKey = null,
    model = null,
    preferredAccountUuid = null,
  ) {
    if (this.singleActiveAccount) {
      this._manualNow(); // a pick that can serve is the current account
      // Keep the object even after removal: its outstanding streams must drain
      // before another account can start. Socket affinity cannot override this.
      const serving = this.servingAccount;
      const current = this.accounts[this.currentIndex];
      const eligible = account => account && this.accounts.includes(account)
        && this._isAvailable(account, model) && !exclude?.has(account);
      const account = serving?.inflight > 0 ? serving
        : typeof preferredAccountUuid === 'string'
          ? this.accounts.find(a => a.accountUuid === preferredAccountUuid)
          : eligible(current) ? current : this._selectBest(exclude, model);
      if (!eligible(account) || !this._hasCapacity(account)
          || (typeof preferredAccountUuid === 'string'
            && account.accountUuid !== preferredAccountUuid)) return null;
      this.servingAccount = account;
      this.currentIndex = account.index;
      account.inflight++;
      return account;
    }
    // Only an object/function is a valid WeakMap key. Ignore anything else (a
    // primitive key from an external caller would otherwise throw on get/set).
    const affOk = affinityKey != null
      && (typeof affinityKey === 'object' || typeof affinityKey === 'function');

    if (typeof preferredAccountUuid === 'string') {
      const preferred = this.accounts.find(
        account => account.accountUuid === preferredAccountUuid,
      );
      if (!preferred || !this._isAvailable(preferred, model)
          || (exclude && exclude.has(preferred)) || !this._hasCapacity(preferred)) {
        return null;
      }
      preferred.inflight++;
      if (affOk) this._affinity.set(affinityKey, preferred);
      return preferred;
    }

    // Connection affinity (cache locality): prefer the account this connection
    // already used — but only as a *soft* hint, and DEFER to cold-start warm-up.
    // While any account still needs measuring, skip affinity so it can't pin all
    // of a connection's traffic to one account and starve the others of quota
    // data (warm-up round-robins the unmeasured accounts instead). Once measured,
    // affinity is honored only when that account is still available, has a free
    // slot, and isn't excluded for this request; otherwise it falls through to
    // normal selection. So it never exceeds a cap, revives an exhausted account,
    // or disturbs use-or-lose for new connections. (`accounts[idx] === a` rejects
    // a stale entry left by a removeAccount that re-indexed the array.)
    if (affOk && !this.accounts.some(acc => this._isWarmupTarget(acc, model))) {
      const a = this._affinity.get(affinityKey);
      // Require the home to be MEASURED — not just past its warm-up tries. A
      // headerless account stays unmeasured forever; pinning a connection to it
      // would bypass getActiveAccount's unmeasured-rebalance (which keeps
      // spreading to gather quota data / let tokens refresh on use). Once an
      // account returns rate-limit headers (every real Anthropic response does),
      // affinity engages normally.
      if (a && this.accounts[a.index] === a && this._isMeasured(a) && this._isAvailable(a, model)
          && this._hasCapacity(a) && !(exclude && exclude.has(a))) {
        // A home strictly behind the pool's primary in the selection order (a
        // priority change, a front account back from its reset, a connection
        // made during a short spill) — or any home other than a manual pick —
        // moves to it, once: the home becomes the primary, and the primary
        // itself changes only on re-evaluation, a preference change or a pick.
        // A tie, a full primary, one that cannot serve this model or is
        // excluded keeps the home (cache locality). Every pool follows the
        // same rule as Claude: a live connection moves once to a strictly
        // ahead primary or manual pick.
        const primary = this.getActiveAccount(null, model);
        const ahead = primary && primary === this.manualAccount ? 'the manual account'
          : primary && this.selectionCompare(primary, a, model) < 0 ? 'ahead in the selection order' : null;
        if (ahead && primary !== a && primary === this.accounts[this.currentIndex]
            && this._isAvailable(primary, model) && this._hasCapacity(primary)
            && !(exclude && exclude.has(primary))) {
          console.log(`[TeamClaude] Connection moved from "${a.name}" to "${primary.name}" (${ahead})`);
          this._affinity.set(affinityKey, primary);
          primary.inflight++;
          return primary;
        }
        a.inflight++;
        return a;
      }
    }

    const capped = this._cappedSet(exclude, model);
    const eff = ((exclude && exclude.size) || capped.size)
      ? new Set([...(exclude || []), ...capped])
      : null;
    // eff === null → full sticky / warm-up path (cold start, nothing capped).
    // eff set → getActiveAccount routes to _selectBest(eff), which already skips
    // every excluded + capped account.
    const account = eff ? this.getActiveAccount(eff, model) : this.getActiveAccount(null, model);
    if (account && this._isAvailable(account, model) && this._hasCapacity(account)
        && !(eff && eff.has(account))) {
      account.inflight++;
      // (Re)write affinity ONLY when the connection has no still-usable home.
      // Reaching this fall-through path means we left the home account — but that
      // can be merely transient: the home may be momentarily capped (overflow
      // spill) or failover-excluded for THIS request, yet still perfectly
      // available. Overwriting it then would let one blip permanently evict the
      // connection from its cache-warm account. So keep an available home (even
      // capped/excluded right now); replace it only when it's genuinely gone
      // (removed, unavailable, or exhausted — `_isAvailable` is false).
      if (affOk) {
        const home = this._affinity.get(affinityKey);
        const homeUsable = home && this.accounts[home.index] === home && this._isAvailable(home, model);
        if (!homeUsable) this._affinity.set(affinityKey, account);
      }
      return account;
    }
    return null;
  }

  /**
   * Acquire an account for a request, reserving one of its concurrency slots.
   * If none is immediately acquirable but an available account is merely at its
   * cap (overflow), wait up to `timeoutMs` for a slot to free — a releaseAccount
   * elsewhere wakes the waiter. Returns null when every account is genuinely
   * unavailable (quota-exhausted / auth-error / excluded) or the wait times out,
   * so the caller surfaces a 429 for the client to back off on.
   *
   * The caller MUST releaseAccount(account) exactly once when the request
   * (including any streamed body) finishes — pass the returned account OBJECT,
   * not its index, so a concurrent removeAccount() can't misattribute the slot.
   * `exclude` is a Set of account OBJECTS (per-request failover).
   */
  async acquireAccount(
    exclude = null,
    timeoutMs = 0,
    signal = null,
    affinityKey = null,
    model = null,
    preferredAccountUuid = null,
  ) {
    if (signal?.aborted) return null;
    const account = this._tryAcquire(
      exclude,
      affinityKey,
      model,
      preferredAccountUuid,
    );
    if (account) return account;
    // Queue only when the blockage is cap-saturation (a slot WILL free as
    // in-flight requests finish) AND the queue isn't already full. If no
    // available account exists at all, or the queue is at its depth cap, return
    // null and let the caller 429 — never grow the backlog without bound.
    const preferred = typeof preferredAccountUuid === 'string'
      ? this.accounts.find(account => account.accountUuid === preferredAccountUuid)
      : null;
    const canQueue = preferredAccountUuid == null
      ? this.anyCapped(exclude, model)
      : preferred && this._isAvailable(preferred, model)
        && !this._hasCapacity(preferred) && !(exclude && exclude.has(preferred));
    if (timeoutMs <= 0 || !canQueue || this.isQueueFull()) return null;
    return this._enqueue(
      exclude,
      timeoutMs,
      signal,
      affinityKey,
      model,
      preferredAccountUuid,
    );
  }

  /** Is the overflow queue at its depth cap? */
  isQueueFull() {
    return this._waiters.length >= this.maxQueueDepth;
  }

  /**
   * Upper bound on concurrent in-flight requests the proxy may admit (server.js
   * caps `inFlightProxied` to this to bound buffered memory): each ENABLED
   * account contributes its full cap (capacity it can still take), each DISABLED
   * account contributes only its *current* in-flight (requests still draining —
   * it accepts no new ones), plus the queue depth.
   *
   * This is the tightest bound that's still safe: it covers the draining requests
   * on a just-disabled account (so they can't push inFlightProxied over the
   * ceiling and 429 traffic the enabled accounts could serve), without admitting
   * fresh requests against a disabled account's dead future capacity (which could
   * only be buffered and then 429'd at acquire). As those draining requests
   * finish, the disabled account's contribution falls to zero.
   */
  totalCapacity() {
    const caps = this.accounts.reduce(
      (sum, a) => sum + (a.enabled === false ? a.inflight : a.maxConcurrent), 0);
    return caps + this.maxQueueDepth;
  }

  _enqueue(
    exclude,
    timeoutMs,
    signal = null,
    affinityKey = null,
    model = null,
    preferredAccountUuid = null,
  ) {
    return new Promise(resolve => {
      const waiter = {
        exclude,
        resolve,
        done: false,
        timer: null,
        signal,
        onAbort: null,
        affinityKey,
        model,
        preferredAccountUuid,
      };
      waiter.timer = setTimeout(() => this._settleWaiter(waiter, null), timeoutMs);
      // Cancel the wait if the client disconnects — otherwise an aborted request
      // would still acquire a slot later and be dispatched upstream, burning quota.
      if (signal) {
        waiter.onAbort = () => this._settleWaiter(waiter, null);
        signal.addEventListener('abort', waiter.onAbort, { once: true });
      }
      this._waiters.push(waiter);
    });
  }

  /** Resolve a queued waiter exactly once, cleaning up its timer/abort listener. */
  _settleWaiter(waiter, value) {
    if (waiter.done) return false;
    waiter.done = true;
    clearTimeout(waiter.timer);
    if (waiter.signal && waiter.onAbort) waiter.signal.removeEventListener('abort', waiter.onAbort);
    const i = this._waiters.indexOf(waiter);
    if (i >= 0) this._waiters.splice(i, 1);
    waiter.resolve(value);
    return true;
  }

  /**
   * Release a concurrency slot held by a request and hand any freed capacity to
   * the longest-waiting overflow request that can use it (FIFO, but a waiter
   * whose exclude set can't currently be satisfied is skipped rather than
   * head-of-line blocking a later waiter that can run).
   */
  releaseAccount(accountOrIndex) {
    // Resolve to the account OBJECT (what the server holds — reindex-safe across a
    // removeAccount) so a release decrements the slot of the *account that was
    // acquired*, never whatever happens to sit at that index now. A numeric index
    // is still accepted for convenience/tests.
    const account = this._resolve(accountOrIndex);
    if (account && account.inflight > 0) account.inflight--;
    this._drainWaiters();
  }

  _drainWaiters() {
    for (let i = 0; i < this._waiters.length;) {
      const waiter = this._waiters[i];
      const account = this._tryAcquire(
        waiter.exclude,
        waiter.affinityKey,
        waiter.model,
        waiter.preferredAccountUuid,
      );
      if (account) {
        // _settleWaiter splices the waiter out, so don't advance i. If it was
        // already settled (shouldn't happen — settled waiters aren't in the list),
        // give the slot back instead of leaking it.
        if (!this._settleWaiter(waiter, account)) { account.inflight--; i++; }
        continue;
      }
      // No slot right now. If no account this waiter could use is even
      // available-but-capped, nothing will ever free for it (e.g. the account it
      // was queued for just got disabled or exhausted) — settle it null so it
      // releases its finite queue slot instead of blocking later, satisfiable
      // overflow requests until its timeout. A waiter that still has a cappable
      // account to hope for is left in place.
      const preferred = typeof waiter.preferredAccountUuid === 'string'
        ? this.accounts.find(account => account.accountUuid === waiter.preferredAccountUuid)
        : null;
      const canWait = waiter.preferredAccountUuid == null
        ? this.anyCapped(waiter.exclude, waiter.model)
        : preferred && this._isAvailable(preferred, waiter.model)
          && !this._hasCapacity(preferred)
          && !(waiter.exclude && waiter.exclude.has(preferred));
      if (!canWait) { this._settleWaiter(waiter, null); continue; }
      i++;
    }
  }

  /**
   * Highest-priority available account by use-or-lose ordering: soonest WEEKLY
   * (7d) reset first — weekly quota is the scarce resource, so an account whose
   * week is about to renew (and whose unspent quota would be wasted) is drained
   * first — then soonest session reset, then lowest session utilization. Falls
   * back to the soonest-resetting account when none are currently available.
   *
   * `exclude` (a Set of account objects) is used for per-request failover: those
   * accounts are skipped, and when nothing else is eligible this returns null
   * (instead of recovering one) so the caller can pass the 429 through.
   */
  _selectBest(exclude = null, model = null, available = a => this._isAvailable(a, model)) {
    const has = a => (exclude ? exclude.has(a) : false);
    const eligible = this.accounts.filter(a => available(a) && !has(a));
    if (eligible.length === 0) return exclude ? null : this._recoverSoonest(model);

    eligible.sort((a, b) => this.selectionCompare(a, b, model));

    // Accounts tied for the best rank (notably all-unknown at cold start, or all
    // sharing one priority) are load-balanced round-robin instead of always
    // pinning to the lowest index, so a startup burst can't pile onto one account
    // before quotas are known.
    const p0 = this._priority(eligible[0]);
    const w0 = this._weeklyResetTime(eligible[0], model);
    const r0 = this._sessionResetTime(eligible[0], model);
    const u0 = this._sessionUtilization(eligible[0], model);
    const tied = eligible
      .filter(a => this._priority(a) === p0
        && this._weeklyResetTime(a, model) === w0
        && this._sessionResetTime(a, model) === r0
        && this._sessionUtilization(a, model) === u0)
      .sort((a, b) => a.index - b.index);
    if (tied.length <= 1) return eligible[0];
    return tied.find(a => a.index > this.currentIndex) || tied[0];
  }

  /**
   * Explicit selection priority: lower = preferred. Unset (null) sorts last
   * (Infinity) so an account WITH any finite priority — however large — is chosen
   * ahead of those without. When no account sets a priority, every account ties
   * here (Infinity === Infinity) and the sort falls through to use-or-lose, i.e.
   * the original behavior unchanged. The callers compare with a `pa !== pb` guard
   * before any subtraction, so Infinity never produces a NaN sort key.
   */
  _priority(account) {
    return Number.isFinite(account.priority) ? account.priority : Infinity;
  }

  /**
   * THE selection order: explicit priority (lower first), then the automatic
   * use-or-lose order. `_selectBest`, `_strictlyPrefer`, the TUI and every
   * status surface (via `order`/`rank` in getStatus) use this one comparator,
   * so the order a screen shows is the order the proxy picks in. Accounts that
   * share a priority value are ordered among themselves by autoCompare.
   */
  selectionCompare(a, b, model = null) {
    const pa = this._priority(a);
    const pb = this._priority(b);
    if (pa !== pb) return pa - pb;
    return this.autoCompare(a, b, model);
  }

  /** Every account in selection order (stable: full ties keep array order). */
  selectionOrder(model = null) {
    return [...this.accounts].sort((a, b) => this.selectionCompare(a, b, model));
  }

  /**
   * Badge number of an account's priority: 1 for the smallest value set on any
   * account, 2 for the next distinct value, … — accounts sharing a value share
   * the number. null when the account has no priority (auto order).
   */
  orderRank(account) {
    if (!Number.isFinite(account.priority)) return null;
    const values = new Set(this.accounts.map(a => a.priority).filter(Number.isFinite));
    return [...values].filter(v => v < account.priority).length + 1;
  }

  /**
   * The automatic ("auto") use-or-lose comparator, shared by selection and the
   * TUI display order: soonest WEEKLY reset (drain what renews first) → soonest
   * session reset → lowest session utilization. Returns 0 on a full tie, so a
   * stable sort keeps ties in array order (the pre-weekly behavior for API-key
   * fleets and unmeasured accounts).
   */
  autoCompare(a, b, model = null) {
    const wa = this._weeklyResetTime(a, model);
    const wb = this._weeklyResetTime(b, model);
    if (wa !== wb) return wa - wb;
    const ra = this._sessionResetTime(a, model);
    const rb = this._sessionResetTime(b, model);
    if (ra !== rb) return ra - rb;
    return this._sessionUtilization(a, model) - this._sessionUtilization(b, model);
  }

  /**
   * Quota windows that order `account` for a request on `model`. Everything
   * uses the unified meters, except an agy request for the "3p" group, which
   * orders by that group's own 5h/weekly buckets (unified mirrors "gemini"),
   * and grok/cursor, which have none.
   */
  _orderQuota(account, model = null) {
    // grok/cursor mirror their meters into unified5h for display only: a grok
    // meter has no reset, so a value seen once high would push the account back
    // for good. Their accounts order by priority, then config order.
    if (account.provider === 'grok' || account.provider === 'cursor') return {};
    if (account.provider !== 'agy' || agyModelGroup(model) !== '3p') return account.quota;
    const group = account.quota.agyGroups?.['3p'];
    return {
      unified5h: group?.fiveHour?.utilization ?? null,
      unified5hReset: group?.fiveHour?.reset ?? null,
      unified7d: group?.weekly?.utilization ?? null,
      unified7dReset: group?.weekly?.reset ?? null,
    };
  }

  /**
   * Weekly reset timestamp (ms): unified 7d (Max) → Infinity. API-key accounts
   * have no weekly window, so they tie at Infinity and the session tiebreak
   * decides — exactly the pre-weekly-ordering behavior. The window counts only
   * when BOTH utilization and reset are present: a partial/garbled header pair
   * (reset without utilization) must not outrank accounts with no 7d data,
   * matching the documented "no weekly data ranks at Infinity" semantics.
   *
   * A timestamp that has PASSED ranks at Infinity too: the moment a window
   * rolls over, the account's old "resets soonest" claim is void (its fresh
   * window is unknown until re-measured) — without this, the past timestamp
   * (smallest value) would pin the account at the top of the order until a
   * request-path sweep happened to clear it, so the order would NOT follow
   * reset rollovers. The lazy sweep in _isNearQuota still clears the fields;
   * this just makes ORDERING (selection and the TUI display, which has no
   * sweep) reflect the rollover instantly.
   */
  _weeklyResetTime(account, model = null) {
    const q = this._orderQuota(account, model);
    const r = (q.unified7d != null && q.unified7dReset) ? q.unified7dReset : Infinity;
    return r > Date.now() ? r : Infinity;
  }

  /**
   * Session reset timestamp (ms): unified 5h (Max) → standard reset → Infinity.
   * Expired timestamps rank at Infinity for the same rollover reason as
   * _weeklyResetTime above.
   */
  _sessionResetTime(account, model = null) {
    const q = this._orderQuota(account, model);
    const r = q.unified5hReset
      || (q.resetsAt ? new Date(q.resetsAt).getTime() : Infinity);
    return r > Date.now() ? r : Infinity;
  }

  /** Session utilization 0–1: unified 5h (Max) → standard token/request usage → 0. */
  _sessionUtilization(account, model = null) {
    const q = this._orderQuota(account, model);
    if (q.unified5h != null) return q.unified5h;
    if (q.tokensLimit != null && q.tokensRemaining != null) {
      return 1 - q.tokensRemaining / q.tokensLimit;
    }
    if (q.requestsLimit != null && q.requestsRemaining != null) {
      return 1 - q.requestsRemaining / q.requestsLimit;
    }
    return 0;
  }

  /**
   * Clear every account's expired quota windows NOW. The lazy sweep inside
   * _isNearQuota only runs on selection paths (i.e. when a request flows), so
   * on an idle proxy a rolled-over window would keep its stale values — and
   * stay "measured", which prevents the periodic active warm-up from
   * re-probing it. The server's warm-up timer calls this first, closing the
   * loop: rollover → sweep → unmeasured → probe → fresh data → order updates.
   * Idempotent and cheap (pure field clears).
   */
  sweepExpired() {
    for (const a of this.accounts) this._isNearQuota(a);
  }

  /** True once we have any quota data for this account (rate-limit headers seen). */
  _isMeasured(account) {
    // agy: quota comes from the summary poll, never from response headers, and
    // the account carries server-side session state — so no warm-up hopping,
    // no unmeasured rebalance; affinity applies from the first request. grok
    // keeps server-side session state too, and so does cursor (per-chat blobs).
    if (['agy', 'grok', 'cursor'].includes(account.provider)) return true;
    const q = account.quota;
    return q.unified5h != null || q.unified7d != null
      || q.tokensLimit != null || q.requestsLimit != null;
  }

  /**
   * Fully measured, for ACTIVE warm-up candidacy: an OAuth (Max) response
   * carries both the 5h and the 7d window (except a no-session-window Ultra
   * account, sessionWindowStated false, whose 7d alone is complete), so a missing half — e.g. a
   * weekly rollover swept `unified7d` while the session window survived —
   * means the account needs a re-probe or its weekly quota/ordering stays
   * unknown until real traffic reaches it. One probe repopulates both windows,
   * so candidacy converges. API-key accounts keep the any-data semantics.
   */
  _fullyMeasured(account) {
    if (account.type === 'oauth') {
      // A window counts only when COMPLETE (utilization AND reset) — the same
      // semantics the ordering helpers use. Utilization without its reset
      // timestamp gives use-or-lose nothing to sort on, so such an account
      // still needs a re-probe.
      // An account stated to have no session window (sessionWindowStated
      // false) is complete with the 7d window alone — re-probing it would only
      // ever return the same weekly-only headers.
      const q = account.quota;
      const sessionComplete = (q.unified5h != null && q.unified5hReset != null)
        || q.sessionWindowStated === false;
      return sessionComplete && q.unified7d != null && q.unified7dReset != null;
    }
    return this._isMeasured(account);
  }

  /**
   * A fully-measured OAuth account whose model-scoped weekly window (the Fable
   * `7d_oi` limit) is still absent. Such a window only appears on responses to
   * Fable-tier requests, so an account that was measured by lower-tier traffic
   * or a lower-tier probe keeps its `Fbl` bar blank — and because it IS fully
   * measured for 5h/7d, ordinary warm-up (which only targets unmeasured
   * accounts) never re-probes it. This flags it for a bounded model-weekly
   * top-up probe, run ONLY when the committed probe template can actually
   * elicit the window (see server.js). The `_mwProbes` cap stops an account
   * whose upstream genuinely never reports the window from being probed every
   * interval forever; it resets when the window populates or a quota window is
   * swept (a fresh week is a fresh reason to look).
   *
   * With `maxAgeMs` (the idle re-measure age) a window whose own stamp
   * (`modelWeekly[label].at`, none = old) is older than that counts as missing
   * too: lower-tier traffic and probes keep quota.updatedAt fresh but never
   * this window, so a pool without Fable traffic otherwise kept the first
   * value it saw (2026-11-11: seven machines, two different Fable numbers).
   * `_mwProbeAt` (set by the caller) paces attempts to one per `maxAgeMs`,
   * failed ones included.
   */
  needsModelWeekly(account, maxAgeMs = 0, now = Date.now()) {
    if (account.type !== 'oauth' || !this._fullyMeasured(account)
        || (account._mwProbes || 0) >= this.maxWarmupTries) return false;
    const windows = Object.values(account.quota.modelWeekly);
    if (!(maxAgeMs > 0)) return windows.length === 0;
    if (now - (account._mwProbeAt || 0) < maxAgeMs) return false;
    return windows.length === 0 || windows.some(w => !(now - (w.at || 0) < maxAgeMs));
  }

  /**
   * A PARTIALLY-measured OAuth account: one unified window is present but the
   * other is missing, so it is neither fully measured nor a candidate for either
   * automatic re-probe path. This is the post-restart weekly-only case: the lazy
   * sweep clears an EXPIRED session (5h) window while a still-future weekly (7d)
   * window survives — and when that weekly window is exhausted no real traffic
   * reaches the account to repopulate the rest either.
   *
   * Why `_isMeasured` (any-data) gating misses it: `_isMeasured` is already true
   * from the surviving window, so `warmupUnmeasured` won't re-probe it; yet
   * `needsModelWeekly` requires `_fullyMeasured`, so that path skips it too. Its
   * session/Fable numbers would stay a permanent blank. Flag it for a FORCED
   * re-probe (one response repopulates both windows). `_partialProbes` — already
   * managed by warmupAccount (reset to 0 on a fully-measured probe, incremented
   * on a half-measured one) — caps the retries so a genuinely half-reporting
   * upstream is not probed every interval forever.
   */
  needsPartialRemeasure(account) {
    return account.type === 'oauth'
      && this._isMeasured(account)
      && !this._fullyMeasured(account)
      && (account._partialProbes || 0) < this.maxWarmupTries;
  }

  /**
   * The accounts the proxy keeps measured whether or not it routes to them:
   * enabled and not errored. Near-quota, throttled and cooling accounts are
   * included on purpose — the proxy sends them no requests, so without a
   * re-measure a limit lifted upstream (another machine's reset, a plan
   * change) never shows here (2026-11-29: 98% `limit` for 7 h while it was
   * 2%). A probe on such an account only folds the numbers its response
   * carries (an exhausted account answers `rejected` 429 with them); it never
   * throttles or parks it. One set for the re-measure and the stale display.
   */
  _keepsMeasured(account) {
    return account.enabled !== false && account.status !== 'error';
  }

  /**
   * A fully-measured idle account whose numbers are older than `maxAgeMs`.
   * Usage spent from another machine never flows through this proxy, so a
   * measured account the proxy itself leaves idle keeps showing (and being
   * ordered by) its old numbers until something re-measures it. Every account
   * it keeps measured (`_keepsMeasured`) with nothing in flight (that response
   * refreshes it anyway); the partial/unmeasured cases stay with their own
   * capped passes. An unknown age (a snapshot from before the stamp) counts
   * as old. `_remeasureAt` (set by the caller) paces attempts to one per
   * `maxAgeMs` even when a probe fails.
   */
  needsRemeasure(account, maxAgeMs, now = Date.now()) {
    return account.inflight === 0
      && this._keepsMeasured(account)
      && this._fullyMeasured(account)
      && now - Math.max(account.quota.updatedAt || 0, account._remeasureAt || 0) >= maxAgeMs;
  }

  /**
   * Display staleness: this account's numbers were last refreshed more than
   * quotaStaleMs ago. The same accounts the idle re-measure keeps fresh
   * (`_keepsMeasured`) can be stale — a `limit` row included, so a re-measure
   * that keeps failing shows its age instead of a confident old 98%; a
   * disabled or errored row keeps its usual look. Accounts without an age
   * (other pools, an old snapshot) or without numbers to show are never stale.
   *
   * Reads the stored values only, never _isUsableNow/_isNearQuota: the TUI
   * paints this every frame and redraws on every log line, and their
   * expired-window sweep logs before it clears — a render that swept re-entered
   * itself until the stack overflowed.
   */
  isQuotaStale(account) {
    const q = account.quota;
    return Number.isFinite(q.updatedAt) && Date.now() - q.updatedAt > this.quotaStaleMs
      && this._isMeasured(account) && this._keepsMeasured(account);
  }

  /**
   * An account still needing warm-up: available, not yet MEASURED, under the
   * per-account attempt cap.
   *
   * Keying on `!_isMeasured` (not on "has it made a request") is deliberate: a
   * request can return *no* rate-limit headers — a `HEAD /` health check, a
   * 404, an auth failure — which would leave the account unmeasured. Gating
   * warm-up on `totalRequests === 0` used to permanently disqualify such an
   * account after that single header-less request, trapping it as "unmeasured"
   * forever: it then sorts to the bottom of use-or-lose priority (no reset
   * data) and the unmeasured-rebalance bounces any switch away from it, so it
   * never gets used again — and its token never gets refreshed, so it expires.
   *
   * maxWarmupTries provides the loop-safety instead: a genuinely dead account
   * (always header-less / 401) is abandoned after a few attempts rather than
   * looping forever. (An expired-token account is resolved on its first warm-up
   * routing anyway — ensureTokenFresh either refreshes it into a measurable
   * state or marks it `error`, which makes it unavailable here.)
   */
  _isWarmupTarget(account, model = null) {
    return this._isAvailable(account, model)
      && !this._isMeasured(account)
      && (account._warmupTries || 0) < this.maxWarmupTries;
  }

  /**
   * Next account to warm up, round-robin across the warm-up targets so a burst
   * spreads evenly. Advances the cursor and bumps the chosen account's attempt
   * counter synchronously, so concurrent calls pick different accounts even
   * before any response arrives. Returns null when no target remains.
   */
  _nextWarmup(model = null) {
    const n = this.accounts.length;
    for (let i = 0; i < n; i++) {
      const idx = (this._warmupCursor + i) % n;
      const a = this.accounts[idx];
      if (this._isWarmupTarget(a, model)) {
        this._warmupCursor = idx + 1;
        a._warmupTries = (a._warmupTries || 0) + 1;
        return a;
      }
    }
    return null;
  }

  /**
   * Accounts eligible for an *active* warm-up probe: available (enabled, not
   * throttled / error / near quota), with no quota data yet, AND not already
   * handling a request. The server sends each one a minimal upstream request to
   * populate its quota so the dashboard reflects the whole fleet shortly after a
   * (re)start, instead of waiting for client traffic to organically reach every
   * account.
   *
   * `inflight === 0` matters: a request already in flight will itself populate
   * the account's quota (updateQuota runs on its response headers), so probing it
   * would just race that request and waste an upstream call. Cold start's very
   * first request holds its (still-unmeasured) account here, so the startup
   * fan-out probes only the genuinely idle rest of the fleet — never the account
   * that request is already measuring. (An unmeasured account can't be near-quota,
   * so no extra status carve-outs are needed beyond _isAvailable.)
   */
  warmupCandidates() {
    return this.accounts.filter(a =>
      this._isAvailable(a) && !this._fullyMeasured(a) && a.inflight === 0
      // Convergence cap: against the real upstream one probe fully measures an
      // account (responses always carry both window families), but a
      // pathological upstream — a 2xx missing a family, header-less responses,
      // or a deterministic 4xx — must not be probed every interval forever. A
      // probe that completes with such a deterministic fruitless outcome
      // increments _partialProbes (transient 5xx/429/network failures don't
      // count — see warmupAccount); after maxWarmupTries fruitless probes the
      // account stops being a candidate. The counter resets when a window is
      // swept (a fresh rollover is a fresh reason to probe) or when the
      // account becomes fully measured — and, because a fully UNMEASURED
      // account has no reset timestamp for the sweep to fire on, a capped
      // account is retried once per probeRetryAfterMs as a slow backstop, so a
      // "deterministic-looking" outage (e.g. headers temporarily missing) still
      // recovers instead of suppressing active warm-up until a restart.
      && ((a._partialProbes || 0) < this.maxWarmupTries
        || Date.now() - (a._lastFruitlessProbeAt || 0) >= this.probeRetryAfterMs));
  }

  _isAvailable(account, model = null) {
    if (!account) return false;

    // Manually disabled accounts are out of rotation entirely. This single gate
    // covers every selection path (warm-up target, _selectBest, _cappedSet,
    // anyUsable/anyCapped, the sticky-current check) so a disabled account is
    // never chosen for a new request. _recoverSoonest iterates accounts directly
    // (not via this), so it skips disabled accounts itself.
    if (account.enabled === false) return false;

    // Check rate limit expiry
    if (account.status === 'throttled' && account.rateLimitedUntil) {
      if (Date.now() < account.rateLimitedUntil) return false;
      account.status = 'active';
      account.rateLimitedUntil = null;
      console.log(`[TeamClaude] Account "${account.name}" rate limit expired, marking active`);
    }

    if (account.status === 'error') return false;
    if (this._isCapacityCooling(account, model)) return false;
    if (this._isModelUnsupported(account, model)) return false;
    if (this._isNearQuota(account, model)) return false;

    return true;
  }

  _isCapacityCooling(account, model = null) {
    if (!(account?.capacityCooldown instanceof Map)) return false;
    const windows = model ? [account.capacityCooldown.get(model)] : account.capacityCooldown.values();
    // An expired mark admits one real request; concurrent probes wait for it.
    return [...windows].some(until => Number.isFinite(until)
      && (until > Date.now() || account.inflight > 0));
  }

  _isModelUnsupported(account, model) {
    if (!account || typeof model !== 'string' || !model
        || !(account.unsupportedModels instanceof Map)) return false;
    const until = account.unsupportedModels.get(model);
    if (!Number.isFinite(until)) return false;
    if (Date.now() >= until) {
      account.unsupportedModels.delete(model);
      return false;
    }
    return true;
  }

  markModelUnsupported(accountIndex, model, ttlMs = CODEX_MODEL_UNSUPPORTED_TTL_MS) {
    const account = this._resolve(accountIndex);
    if (!account || typeof model !== 'string' || !model
        || !Number.isFinite(ttlMs) || ttlMs <= 0) return false;
    const now = Date.now();
    for (const [candidate, until] of account.unsupportedModels) {
      if (!Number.isFinite(until) || until <= now) account.unsupportedModels.delete(candidate);
    }
    account.unsupportedModels.delete(model);
    while (account.unsupportedModels.size >= CODEX_MODEL_UNSUPPORTED_MAX_ENTRIES) {
      const oldest = account.unsupportedModels.keys().next().value;
      account.unsupportedModels.delete(oldest);
    }
    account.unsupportedModels.set(model, now + Math.floor(ttlMs));
    return true;
  }

  clearModelUnsupported(accountIndex, model) {
    const account = this._resolve(accountIndex);
    if (!account || typeof model !== 'string' || !model) return false;
    return account.unsupportedModels.delete(model);
  }

  _isNearQuota(account, model = null) {
    const q = account.quota;
    const now = Date.now();

    // Clear expired unified quotas. The reset timestamp is cleared even when the
    // matching utilization was never set (a partial/garbled header pair) — a
    // stale past timestamp would otherwise survive forever and, since selection
    // sorts by reset time, permanently bias the ordering toward that account.
    if (q.unified5hReset && now >= q.unified5hReset) {
      if (q.unified5h != null) console.log(`[TeamClaude] Account "${account.name}" session quota reset`);
      q.unified5h = null;
      q.unified5hReset = null;
      // Fresh rollover → BOTH warm-up budgets renew: active probes
      // (_partialProbes) and the passive request-routing warm-up
      // (_warmupTries) get a fresh reason to re-measure this window.
      account._partialProbes = 0;
      account._warmupTries = 0;
    }
    // No session window (sessionWindowStated false — set only by a served,
    // non-rejected response that metered 7d but no 5h): any 5h value still
    // present is a leftover from before the account lost its session window,
    // not a live measurement. Clear it, future reset included, so the proxy
    // never blocks on a limit every surface reports as absent. A fresh 5h header
    // flips the flag back to true and repopulates the window.
    if (q.sessionWindowStated === false
        && (q.unified5h != null || q.unified5hReset != null)) {
      q.unified5h = null;
      q.unified5hReset = null;
    }
    if (q.unified7dReset && now >= q.unified7dReset) {
      if (q.unified7d != null) console.log(`[TeamClaude] Account "${account.name}" weekly quota reset`);
      q.unified7d = null;
      q.unified7dReset = null;
      q.unifiedStatus = null;
      account._partialProbes = 0; // fresh rollover → re-probes allowed again
      account._warmupTries = 0;
    }
    // Clear expired model-scoped weekly windows. Stale values would mislead
    // selection, the dashboard, and 429 retry-time calculation. A cleared window
    // is a fresh reason to top it up again, so renew the model-weekly probe budget.
    for (const [label, win] of Object.entries(q.modelWeekly)) {
      if (win.reset && now >= win.reset) {
        console.log(`[TeamClaude] Account "${account.name}" ${label} quota reset`);
        delete q.modelWeekly[label];
        account._mwProbes = 0;
      }
    }
    for (const group of Object.values(q.agyGroups || {})) {
      for (const window of [group?.fiveHour, group?.weekly]) {
        if (window?.reset && now >= window.reset) {
          window.utilization = null;
          window.reset = null;
        }
      }
    }

    if (account.provider === 'agy') return this._isAgyGroupNear(account, agyModelGroup(model), now);
    // grok: the x-ratelimit meter has no reset time, so a gate on it could never
    // lift; only an inference 429 (markRateLimited) takes the account out.
    if (account.provider === 'grok') return false;
    // cursor: the usage meter is display-only (Cursor keeps serving past the
    // included usage); only an exhaustion answer takes the account out.
    if (account.provider === 'cursor') return false;

    if (this._isModelNearQuota(account, model, now)) return true;

    // Clear expired standard quotas — each window INDEPENDENTLY. The token and
    // request windows reset at different times; sweeping both on the collapsed
    // resetsAt (token-first) made a still-blocked request window vanish the
    // moment the sooner token window reset, freeing the account ~an hour early.
    // A window without its own reset falls back to resetsAt (old snapshots /
    // upstreams that only send one reset header) — same sweep as before.
    const tokensResetAt = q.tokensReset || q.resetsAt;
    if (tokensResetAt && now >= new Date(tokensResetAt).getTime()) {
      q.tokensRemaining = null;
      q.tokensLimit = null;
      q.tokensReset = null;
    }
    const requestsResetAt = q.requestsReset || q.resetsAt;
    if (requestsResetAt && now >= new Date(requestsResetAt).getTime()) {
      q.requestsRemaining = null;
      q.requestsLimit = null;
      q.requestsReset = null;
    }
    // Advance the collapsed resetsAt (session-ordering fallback) to the soonest
    // still-future window reset, or clear it once no window remains.
    if (q.resetsAt && now >= new Date(q.resetsAt).getTime()) {
      const future = [q.tokensReset, q.requestsReset]
        .map(r => (r ? new Date(r).getTime() : null))
        .filter(t => t && t > now);
      q.resetsAt = future.length ? new Date(Math.min(...future)).toISOString() : null;
    }

    // Unified quotas (Claude Max) — utilization is already 0-1
    if (q.unified5h != null && q.unified5h >= this.switchThreshold) return true;
    if (q.unified7d != null && q.unified7d >= this.switchThreshold) return true;

    // Standard quotas (API key accounts)
    if (q.tokensLimit != null && q.tokensRemaining != null) {
      const used = 1 - (q.tokensRemaining / q.tokensLimit);
      if (used >= this.switchThreshold) return true;
    }

    if (q.requestsLimit != null && q.requestsRemaining != null) {
      const used = 1 - (q.requestsRemaining / q.requestsLimit);
      if (used >= this.switchThreshold) return true;
    }

    return false;
  }

  /**
   * agy: is this account unable to serve `group` now? A request without a
   * model (loadCodeAssist, fetchAvailableModels, …) has no group and is never
   * quota-gated, so agy can always read the pool's tier and quota.
   */
  _isAgyGroupNear(account, group, now = Date.now()) {
    if (!group) return false;
    const entry = account.quota.agyGroups?.[group];
    if (!entry) return false;
    if (Number.isFinite(entry.blockedUntil) && entry.blockedUntil > now) return true;
    return [entry.fiveHour, entry.weekly].some(window => window
      && Number.isFinite(window.utilization) && window.utilization >= this.switchThreshold
      && !(Number.isFinite(window.reset) && window.reset <= now));
  }

  _isModelNearQuota(account, model, now = Date.now()) {
    const label = modelQuotaLabel(model);
    return Boolean(label) && this._isWindowNear(account, label, now);
  }

  _isWindowNear(account, label, now = Date.now()) {
    const win = account.quota.modelWeekly[label];
    return Number.isFinite(win?.utilization)
      && Number.isFinite(win?.reset)
      && win.reset > now
      && win.utilization >= this.switchThreshold;
  }

  /** When all accounts are unavailable, return the soonest to reset (if it has already reset). */
  _recoverSoonest(model = null) {
    let soonestAccount = null;
    let soonestTime = Infinity;

    for (const account of this.accounts) {
      // Never recover a manually-disabled account into rotation.
      if (account.enabled === false) continue;
      // An error park (auth-revoked, refresh-failed, a lapsed or ended
      // subscription) is not a quota window — a reset rollover must not revive
      // it. Only time-bound states recover here; a park heals only through its
      // own evidence (re-imported credentials, a refresh or 2xx where its cause
      // allows, `subscription <name> ok`, a restart).
      if (account.status === 'error') continue;
      if (this._isCapacityCooling(account, model)) continue;
      if (this._isModelUnsupported(account, model)) continue;
      if (this._isModelNearQuota(account, model)) continue;
      const resetTime = account.rateLimitedUntil
        || account.quota.unified5hReset
        || account.quota.unified7dReset
        || (account.quota.resetsAt ? new Date(account.quota.resetsAt).getTime() : null);

      if (resetTime && resetTime < soonestTime) {
        soonestTime = resetTime;
        soonestAccount = account;
      }
    }

    if (soonestAccount && soonestTime <= Date.now()) {
      soonestAccount.status = 'active';
      soonestAccount.rateLimitedUntil = null;
      delete soonestAccount.errorReason;
      this.currentIndex = soonestAccount.index;
      console.log(`[TeamClaude] Account "${soonestAccount.name}" reset, switching to it`);
      return soonestAccount;
    }

    return null;
  }

  /**
   * Update an account's quota tracking from upstream response headers.
   * `status` is the numeric HTTP status of the response the headers came from;
   * without it the session-window flag is never set to false (only an accepted
   * response proves the 5h window is absent).
   */
  updateQuota(accountIndex, headers, { status } = {}) {
    const account = this._resolve(accountIndex);
    if (!account) return;
    this._noteSessionWindow(account, headers, status);

    // grok: x-ratelimit-{limit,remaining}-{requests,tokens}. The headline meter
    // (status, TUI, footer, app) is the fuller of the two; no reset is known.
    if (account.provider === 'grok') {
      const meter = parseGrokRateLimit(headers);
      if (meter) {
        account.quota.grokRateLimit = { ...account.quota.grokRateLimit, ...meter, at: Date.now() };
        if (meter.utilization != null) account.quota.unified5h = meter.utilization;
      }
      account.usage.totalRequests++;
      account.usage.lastUsed = new Date().toISOString();
      return;
    }
    // cursor: no quota headers at all — the meter comes from the usage poll.
    if (account.provider === 'cursor') {
      account.usage.totalRequests++;
      account.usage.lastUsed = new Date().toISOString();
      return;
    }

    // Unified rate limits (Claude Max). A dip that stays inside the release
    // margin keeps the over-threshold reading (holdUtilization).
    const prev5h = account.quota.unified5h;
    const prev7d = account.quota.unified7d;
    const prev5hReset = account.quota.unified5hReset;
    const prev7dReset = account.quota.unified7dReset;
    const u5h = parseFloat(headers['anthropic-ratelimit-unified-5h-utilization']);
    const u7d = parseFloat(headers['anthropic-ratelimit-unified-7d-utilization']);
    const r5h = headers['anthropic-ratelimit-unified-5h-reset'];
    const r7d = headers['anthropic-ratelimit-unified-7d-reset'];
    const next5hReset = r5h ? parseInt(r5h, 10) * 1000 : prev5hReset;
    const next7dReset = r7d ? parseInt(r7d, 10) * 1000 : prev7dReset;
    if (!isNaN(u5h)) {
      account.quota.unified5h = holdUtilization(prev5h, u5h, prev5hReset, next5hReset, this.switchThreshold);
    }
    if (!isNaN(u7d)) {
      account.quota.unified7d = holdUtilization(prev7d, u7d, prev7dReset, next7dReset, this.switchThreshold);
    }
    if (r5h) account.quota.unified5hReset = next5hReset;
    if (r7d) account.quota.unified7dReset = next7dReset;

    // Codex labels windows as primary/secondary, but those positions are not
    // stable: a weekly-only plan can report its 10080-minute window as primary.
    // Classify by the advertised duration. Older responses without a duration
    // retain the legacy primary=5h / secondary=7d fallback.
    for (const [prefix, fallbackKind] of [['primary', '5h'], ['secondary', '7d']]) {
      const minutes = Number(headers[`x-codex-${prefix}-window-minutes`]);
      const kind = Number.isFinite(minutes) && minutes > 0
        ? codexWindowKind(minutes)
        : fallbackKind;
      applyCodexQuotaWindow(
        account.quota,
        kind,
        headers[`x-codex-${prefix}-used-percent`],
        headers[`x-codex-${prefix}-reset-at`],
        // Response headers describe whichever meter governed THIS request; only
        // the wham/usage refresh (updateCodexUsage) is authoritative for the
        // account's binding windows. See applyCodexQuotaWindow.
        { authoritative: false },
      );
    }

    const uStatus = headers['anthropic-ratelimit-unified-status'];
    const codexReached = headers['x-codex-rate-limit-reached-type'];
    account.quota.unifiedStatus = uStatus || (codexReached ? 'rejected' : null);

    // Model-scoped weekly windows (7d_<label>), e.g. `7d_oi` — the weekly limit
    // for the top model tier ("Fable" in Claude's usage UI). These headers only
    // appear on responses to requests for that model tier, so the value sticks
    // around from the last such request. Matched generically so a renamed or
    // newly added window is picked up as-is.
    const prevModelWeekly = new Map(Object.entries(account.quota.modelWeekly).map(([label, win]) => [
      label, { utilization: win?.utilization, reset: win?.reset },
    ]));
    for (const [key, value] of Object.entries(headers)) {
      const m = /^anthropic-ratelimit-unified-(7d_[a-z0-9_]{1,61})-(utilization|reset)$/.exec(key);
      if (!m) continue;
      let parsedValue;
      if (m[2] === 'utilization') {
        parsedValue = parseFloat(value);
      } else {
        const reset = parseInt(value, 10);
        parsedValue = Number.isNaN(reset) ? NaN : reset * 1000;
      }
      if (!Number.isFinite(parsedValue)) continue;
      const label = m[1];
      let win = account.quota.modelWeekly[label];
      if (!win) {
        const now = Date.now();
        for (const [candidate, candidateWindow] of Object.entries(account.quota.modelWeekly)) {
          if (Number.isFinite(candidateWindow?.reset) && candidateWindow.reset <= now) {
            delete account.quota.modelWeekly[candidate];
          }
        }
        while (Object.keys(account.quota.modelWeekly).length >= MODEL_WEEKLY_MAX_ENTRIES) {
          delete account.quota.modelWeekly[Object.keys(account.quota.modelWeekly)[0]];
        }
        win = { utilization: null, reset: null };
        account.quota.modelWeekly[label] = win;
      }
      if (m[2] === 'utilization') win.utilization = parsedValue;
      else win.reset = parsedValue;
      // Per-window freshness: these headers arrive only on that tier's
      // responses, so quota.updatedAt (any window) says nothing about them.
      win.at = Date.now();
    }
    for (const [label, win] of Object.entries(account.quota.modelWeekly)) {
      const prev = prevModelWeekly.get(label);
      if (!prev || !Number.isFinite(win?.utilization)) continue;
      win.utilization = holdUtilization(
        prev.utilization, win.utilization, prev.reset, win.reset, this.switchThreshold,
      );
    }

    // Standard rate limits (API key accounts)
    const tokensLimit = parseInt(headers['anthropic-ratelimit-tokens-limit'], 10);
    const tokensRemaining = parseInt(headers['anthropic-ratelimit-tokens-remaining'], 10);
    const tokensReset = headers['anthropic-ratelimit-tokens-reset'];
    const requestsLimit = parseInt(headers['anthropic-ratelimit-requests-limit'], 10);
    const requestsRemaining = parseInt(headers['anthropic-ratelimit-requests-remaining'], 10);
    const requestsReset = headers['anthropic-ratelimit-requests-reset'];

    if (!isNaN(tokensLimit)) account.quota.tokensLimit = tokensLimit;
    if (!isNaN(tokensRemaining)) account.quota.tokensRemaining = tokensRemaining;
    if (!isNaN(requestsLimit)) account.quota.requestsLimit = requestsLimit;
    if (!isNaN(requestsRemaining)) account.quota.requestsRemaining = requestsRemaining;

    if (tokensReset) account.quota.tokensReset = tokensReset;
    if (requestsReset) account.quota.requestsReset = requestsReset;
    if (tokensReset) account.quota.resetsAt = tokensReset;
    else if (requestsReset) account.quota.resetsAt = requestsReset;

    if (Object.keys(headers).some(k => QUOTA_WINDOW_HEADER.test(k))) account.quota.updatedAt = Date.now();

    account.usage.totalRequests++;
    account.usage.lastUsed = new Date().toISOString();

    // Log when approaching quota
    if (this._isNearQuota(account)) {
      const pct = account.quota.unified7d != null
        ? (account.quota.unified7d * 100).toFixed(1)
        : account.quota.unified5h != null
          ? (account.quota.unified5h * 100).toFixed(1)
          : account.quota.tokensLimit
            ? ((1 - account.quota.tokensRemaining / account.quota.tokensLimit) * 100).toFixed(1)
            : '?';
      console.log(`[TeamClaude] Account "${account.name}" at ${pct}% usage — will switch on next request`);
    }
  }

  /**
   * Record whether an Anthropic OAuth account has a 5-hour session window
   * (quota.sessionWindowStated). Any 5h header → true. An accepted (< 400),
   * non-rejected response carrying the 7d utilization but no 5h header →
   * false. A weekly-exhaustion 429 (or any error / header-less response) is
   * not evidence either way and leaves the flag unchanged. Only Anthropic
   * OAuth accounts — codex/grok reuse unified5h for their own meters.
   */
  _noteSessionWindow(account, headers, status) {
    if (account.type !== 'oauth' || account.provider !== 'anthropic') return;
    const has5h = headers['anthropic-ratelimit-unified-5h-utilization'] != null
      || headers['anthropic-ratelimit-unified-5h-reset'] != null;
    if (has5h) {
      account.quota.sessionWindowStated = true;
      return;
    }
    const u7d = parseFloat(headers['anthropic-ratelimit-unified-7d-utilization']);
    if (Number.isFinite(u7d) && Number.isInteger(status) && status < 400
        && headers['anthropic-ratelimit-unified-status'] !== 'rejected') {
      account.quota.sessionWindowStated = false;
      // A served response that meters no 5h window proves no session limit is
      // gating this account, so a reading left over from before the switch
      // (Max → Ultra, or a restored snapshot) must not keep it blocked while
      // every surface says "no 5h limit".
      account.quota.unified5h = null;
      account.quota.unified5hReset = null;
    }
  }

  /**
   * Fold the official Codex /wham/usage response into the shared quota model.
   * The base rate limit wins; additional Codex limits only fill a duration that
   * the base response did not include. Unrecognized windows are ignored.
   */
  updateCodexUsage(accountIndex, payload) {
    const account = this._resolve(accountIndex);
    if (!account || !payload || typeof payload !== 'object') return false;
    // A parsed usage response IS fresh contact with the source, even when it
    // carries no recognizable 5h/7d window (an upstream contract change must
    // not turn the active fast lane into an unbounded per-request poll).
    account.quota.codexUsageAt = Date.now();
    // Reset-credit count rides on the same payload. Absent/invalid → null so
    // the automatic redemption stays off until the backend reports a count.
    account.quota.codexResetCredits = parseCodexResetCreditsAvailable(payload);
    account.quota.codexResetCreditsAt = account.quota.codexUsageAt;

    const limits = [];
    if (payload.rate_limit && typeof payload.rate_limit === 'object') {
      limits.push(payload.rate_limit);
    }
    if (Array.isArray(payload.additional_rate_limits)) {
      for (const item of payload.additional_rate_limits) {
        if (item?.limit_name !== 'codex') continue;
        if (item?.rate_limit && typeof item.rate_limit === 'object') limits.push(item.rate_limit);
      }
    }

    const windows = new Map();
    for (const limit of limits) {
      for (const window of [limit.primary_window, limit.secondary_window]) {
        if (!window || typeof window !== 'object') continue;
        const minutes = window.window_minutes != null && Number.isFinite(Number(window.window_minutes))
          ? Number(window.window_minutes)
          : Number(window.limit_window_seconds) / 60;
        const kind = codexWindowKind(minutes);
        if (!kind || windows.has(kind)) continue;
        windows.set(kind, window);
      }
    }

    let applied = false;
    let heldByGrace = false;
    const inResetGrace = withinCodexResetCreditGrace(account.quota);
    for (const [kind, window] of windows) {
      const resetAt = window.reset_at ?? (window.reset_after_seconds != null
        && Number.isFinite(Number(window.reset_after_seconds))
        ? Date.now() / 1000 + Number(window.reset_after_seconds)
        : null);
      // Right after a reset credit the backend meter can lag for a few
      // seconds and still report the pre-reset 100%. Inside the grace window
      // an authoritative payload may lower or keep the meter but not RAISE
      // it: a reset that genuinely failed still surfaces as a post-reset 429
      // on the request path, which throttles the account as usual. A window
      // held back here was still RECOGNIZED — the poll succeeded, so callers
      // must not classify it as a failed refresh.
      if (inResetGrace) {
        const utilKey = kind === '5h' ? 'unified5h' : 'unified7d';
        const stored = account.quota[utilKey];
        const incoming = Number(window.used_percent);
        if (Number.isFinite(incoming) && typeof stored === 'number' && incoming / 100 > stored) {
          heldByGrace = true;
          continue;
        }
      }
      applied = applyCodexQuotaWindow(
        account.quota,
        kind,
        window.used_percent,
        resetAt,
      ) || applied;
    }
    return applied || heldByGrace;
  }

  /**
   * Fold a parsed agy `retrieveUserQuotaSummary` (agy.js parseAgyQuotaSummary)
   * into the account. Both groups are kept; the "gemini" group is mirrored into
   * the unified 5h/7d meters (status / TUI headline / ordering). With
   * `exhaustedGroup` (a just-seen exhaustion 429) the group is blocked until
   * its exhausted bucket resets — a bucket missing `remainingFraction` counts
   * as exhausted there (proto3 omits zero).
   */
  updateAgyQuota(accountIndex, groups, exhaustedGroup = null) {
    const account = this._resolve(accountIndex);
    if (!account || !groups || typeof groups !== 'object') return false;
    const now = Date.now();
    const previous = account.quota.agyGroups || {};
    const next = {};
    for (const name of ['gemini', '3p']) {
      const window = (w, prev) => {
        const reset = Number.isFinite(w?.reset) ? w.reset : null;
        const incoming = Number.isFinite(w?.utilization) ? w.utilization : null;
        return {
          utilization: holdUtilization(prev?.utilization, incoming, prev?.reset, reset, this.switchThreshold, now),
          reset,
        };
      };
      const keptBlock = Number.isFinite(previous[name]?.blockedUntil) && previous[name].blockedUntil > now
        ? previous[name].blockedUntil
        : null;
      next[name] = {
        fiveHour: window(groups[name]?.fiveHour, previous[name]?.fiveHour),
        weekly: window(groups[name]?.weekly, previous[name]?.weekly),
        blockedUntil: keptBlock,
        // Only a near-limit block may lift when the group drops clear of the
        // margin. A real exhaustion block has no reason and stays.
        blockedReason: keptBlock != null && previous[name]?.blockedReason === 'near' ? 'near' : null,
      };
    }
    const exhausted = next[exhaustedGroup];
    if (exhausted) {
      const resets = [exhausted.fiveHour, exhausted.weekly]
        .filter(w => Number.isFinite(w.reset) && w.reset > now
          && (w.utilization == null || w.utilization >= this.switchThreshold))
        .map(w => w.reset);
      if (resets.length) {
        exhausted.blockedUntil = Math.max(...resets);
        exhausted.blockedReason = null;
      }
    }
    const floor = this.switchThreshold - QUOTA_RELEASE_MARGIN;
    for (const entry of Object.values(next)) {
      if (entry.blockedReason !== 'near') continue;
      const stillNear = [entry.fiveHour, entry.weekly].some(w =>
        Number.isFinite(w?.utilization) && w.utilization >= floor
        && !(Number.isFinite(w.reset) && w.reset <= now));
      if (!stillNear) {
        entry.blockedUntil = null;
        entry.blockedReason = null;
      }
    }
    account.quota.agyGroups = next;
    account.quota.agyQuotaAt = now;
    account.quota.unified5h = next.gemini.fiveHour.utilization;
    account.quota.unified5hReset = next.gemini.fiveHour.reset;
    account.quota.unified7d = next.gemini.weekly.utilization;
    account.quota.unified7dReset = next.gemini.weekly.reset;
    return true;
  }

  /** cursor usage poll (`parseCursorUsage`) → `quota.cursorUsage`; the meter mirrors into `unified5h` for display. */
  updateCursorUsage(accountIndex, usage) {
    const account = this._resolve(accountIndex);
    if (!account || !usage) return false;
    account.quota.cursorUsage = { ...usage, at: Date.now() };
    account.quota.unified5h = usage.utilization;
    account.quota.unified5hReset = usage.cycleEnd;
    if (usage.planName) account.planType = usage.planName;
    return true;
  }

  /** True when a live window of `group` is inside the release margin under switchThreshold. */
  agyGroupNearLimit(account, group) {
    const entry = account?.quota?.agyGroups?.[group];
    if (!entry || (group !== 'gemini' && group !== '3p')) return false;
    const now = Date.now();
    const floor = this.switchThreshold - QUOTA_RELEASE_MARGIN;
    return [entry.fiveHour, entry.weekly].some(window =>
      Number.isFinite(window?.utilization) && window.utilization >= floor
      && !(Number.isFinite(window.reset) && window.reset <= now));
  }

  /**
   * A near-limit 429 counts as the fullest window of `group` being spent.
   * Hold that group until that window's reset. Mark the block `near` so a
   * later reading below the margin can lift it; a real exhaustion block is
   * left alone. `_isAgyGroupNear` already treats `blockedUntil` as limited.
   */
  blockAgyGroupUntilReset(accountIndex, group) {
    const account = this._resolve(accountIndex);
    const entry = account?.quota?.agyGroups?.[group];
    if (!account || !entry || (group !== 'gemini' && group !== '3p')) return false;
    const now = Date.now();
    const floor = this.switchThreshold - QUOTA_RELEASE_MARGIN;
    const windows = [entry.fiveHour, entry.weekly].filter(window =>
      Number.isFinite(window?.utilization) && window.utilization >= floor
      && Number.isFinite(window.reset) && window.reset > now);
    if (!windows.length) return false;
    // Fullest window first; a tie takes the earlier reset.
    windows.sort((a, b) => b.utilization - a.utilization || a.reset - b.reset);
    if (entry.blockedReason !== 'near' && Number.isFinite(entry.blockedUntil) && entry.blockedUntil > now) {
      return false;
    }
    entry.blockedUntil = windows[0].reset;
    entry.blockedReason = 'near';
    console.log(`[TeamAgy] Account "${account.name}" ${group} near its limit and rejected — out of rotation until ${new Date(entry.blockedUntil).toISOString()}`);
    return true;
  }

  /**
   * A 429 while a Claude window sits inside the release margin counts as that
   * window being spent. Pin it to the threshold so the existing
   * `>= switchThreshold` check holds until the reset or a clear drop.
   * A window already at the threshold explains the 429, so nothing is pinned.
   * At most one unified window (the one that resets sooner) and, when `model`
   * has one, only that model-weekly label. agy uses `blockedUntil`. grok,
   * cursor and codex do not gate on this meter.
   */
  latchNearQuota(account, model) {
    if (!account || account.provider === 'agy' || account.provider === 'grok'
        || account.provider === 'cursor' || account.provider === 'codex') {
      return false;
    }
    const now = Date.now();
    const floor = this.switchThreshold - QUOTA_RELEASE_MARGIN;
    const q = account.quota;
    const live = reset => !(Number.isFinite(reset) && reset <= now);
    const over = (value, reset) => Number.isFinite(value) && value >= this.switchThreshold && live(reset);
    const inBand = (value, reset) => Number.isFinite(value) && value >= floor && value < this.switchThreshold && live(reset);
    const explained = (q.sessionWindowStated !== false && over(q.unified5h, q.unified5hReset))
      || over(q.unified7d, q.unified7dReset)
      || Object.values(q.modelWeekly || {}).some(win => win && over(win.utilization, win.reset));
    if (explained) return false;

    let latched = false;
    const five = q.sessionWindowStated !== false && inBand(q.unified5h, q.unified5hReset);
    const week = inBand(q.unified7d, q.unified7dReset);
    if (five && week) {
      const fiveReset = Number.isFinite(q.unified5hReset) ? q.unified5hReset : Infinity;
      const weekReset = Number.isFinite(q.unified7dReset) ? q.unified7dReset : Infinity;
      if (fiveReset <= weekReset) q.unified5h = this.switchThreshold;
      else q.unified7d = this.switchThreshold;
      latched = true;
    } else if (five) {
      q.unified5h = this.switchThreshold;
      latched = true;
    } else if (week) {
      q.unified7d = this.switchThreshold;
      latched = true;
    }
    const label = modelQuotaLabel(model);
    const win = label ? q.modelWeekly?.[label] : null;
    if (win && inBand(win.utilization, win.reset)) {
      win.utilization = this.switchThreshold;
      latched = true;
    }
    return latched;
  }

  /** agy exhaustion 429: keep (account, group) out of selection for `ms`. Other groups stay routable. */
  blockAgyGroup(accountIndex, group, ms) {
    const account = this._resolve(accountIndex);
    if (!account || (group !== 'gemini' && group !== '3p')) return;
    const groups = account.quota.agyGroups || (account.quota.agyGroups = {});
    const entry = groups[group] || (groups[group] = {
      fiveHour: { utilization: null, reset: null },
      weekly: { utilization: null, reset: null },
      blockedUntil: null,
    });
    entry.blockedUntil = Math.max(entry.blockedUntil || 0, Date.now() + ms);
    console.log(`[TeamAgy] Account "${account.name}" ${group} quota exhausted — out of rotation for that group until ${new Date(entry.blockedUntil).toISOString()}`);
  }

  /** agy: ms until some enabled, un-parked account can serve `model`'s group again (null when unknown). */
  agyRecoveryMs(model) {
    const group = agyModelGroup(model);
    if (!group) return null;
    const now = Date.now();
    let soonest = Infinity;
    for (const account of this.accounts) {
      if (account.enabled === false || account.status === 'error') continue;
      const entry = account.quota.agyGroups?.[group];
      let freeAt = Number.isFinite(entry?.blockedUntil) ? entry.blockedUntil : 0;
      for (const window of [entry?.fiveHour, entry?.weekly]) {
        if (Number.isFinite(window?.utilization) && window.utilization >= this.switchThreshold
            && Number.isFinite(window.reset)) freeAt = Math.max(freeAt, window.reset);
      }
      if (freeAt > now) soonest = Math.min(soonest, freeAt - now);
    }
    return soonest === Infinity ? null : soonest;
  }

  /**
   * Update cumulative token usage from response body data.
   */
  updateUsage(accountIndex, inputTokens, outputTokens) {
    const account = this._resolve(accountIndex);
    if (!account) return;
    if (inputTokens) account.usage.totalInputTokens += inputTokens;
    if (outputTokens) account.usage.totalOutputTokens += outputTokens;
  }

  /**
   * Does a 429 from this account indicate genuine *account-level quota
   * exhaustion* (vs a transient / global / IP / request-level 429)?
   *
   * Only exhaustion 429s should throttle the account and trigger a switch to
   * another account. A non-exhaustion 429 must NOT be replayed across the
   * fleet — otherwise a single request whose 429 is request-global (e.g. a
   * malformed request, an org/IP limit, or a momentary upstream blip) would
   * poison every account and make unrelated requests fail too.
   *
   * Call this *after* updateQuota() has folded the 429's rate-limit headers
   * into the account's quota state.
   *
   * Model-scoped windows (quota.modelWeekly, e.g. the Fable 7d_oi limit) are
   * deliberately NOT consulted here. `isModelExhausted()` classifies them after
   * a live response so server.js can fail over or fall back without globally
   * throttling an account that still serves Opus/Sonnet/Haiku.
   */
  isExhausted(accountIndex) {
    const account = this._resolve(accountIndex);
    if (!account) return false;
    // Claude Max: upstream explicitly rejects when over the unified limit.
    if (account.quota.unifiedStatus === 'rejected') return true;
    // Otherwise rely on measured utilization (unified or standard headers).
    return this._isNearQuota(account);
  }

  /** Is this account exhausted only for the requested model tier? */
  isModelExhausted(accountIndex, model) {
    const account = this._resolve(accountIndex);
    const label = modelQuotaLabel(model);
    if (!account || !label) return false;
    // Sweep expired windows before reading the model-specific value.
    this._isNearQuota(account);
    return this._isModelNearQuota(account, model);
  }

  /**
   * Mark an account as rate-limited for a given duration. An error park is
   * left exactly as it is: 'throttled' heals to 'active' by itself when the
   * window passes, so writing it over a park (a 429 landing after a 401 on the
   * same account) would return the parked account to rotation.
   */
  markRateLimited(accountIndex, retryAfterSeconds) {
    const account = this._resolve(accountIndex);
    if (!account || account.status === 'error') return;
    account.status = 'throttled';
    account.rateLimitedUntil = Date.now() + (retryAfterSeconds * 1000);
    console.log(`[TeamClaude] Account "${account.name}" rate limited for ${retryAfterSeconds}s`);
  }

  /**
   * Ensure an OAuth account's token is fresh, refreshing if needed.
   * Pass force=true to refresh regardless of expiry (e.g. after a 401).
   * Concurrent calls for the same account coalesce into a single refresh.
   */
  async ensureTokenFresh(accountIndex, force = false) {
    const account = this._resolve(accountIndex);
    if (!account || account.type !== 'oauth' || !account.refreshToken) return;

    // cursor: a session JWT (60 days) that nothing can refresh — cursor-agent
    // itself signs in again. Past `exp` the account waits for a re-login.
    if (account.provider === 'cursor') {
      if (account.status !== 'error' && account.expiresAt && Date.now() >= normalizeExpiresAt(account.expiresAt)) {
        this.markAuthenticationError(account, 'refresh-failed');
      }
      return;
    }

    if (!force && !isTokenExpiringSoon(account.expiresAt)) return;

    // Coalesce concurrent refreshes
    if (account._refreshPromise) return account._refreshPromise;

    account._refreshPromise = (async () => {
      const previousTokens = {
        accessToken: account.credential,
        refreshToken: account.refreshToken,
        expiresAt: account.expiresAt,
      };
      console.log(`[TeamClaude] Refreshing token for account "${account.name}"...`);
      try {
        const newTokens = account.provider === 'codex'
          ? await refreshCodexAccessToken(account.refreshToken, this.codexTokenUrl || undefined)
          : account.provider === 'agy'
            ? await this._refreshAgy(account.refreshToken)
            : account.provider === 'grok'
              ? await refreshGrokAccessToken(account.refreshToken, this.grokOAuth || {})
              : await refreshAccessToken(account.refreshToken, this.anthropicTokenUrl || undefined);
        // Another live sync may have installed a newer rotated token while this
        // network request was in flight. Never let the late result from the old
        // refresh token replace that newer credential.
        if (account.credential !== previousTokens.accessToken
          || account.refreshToken !== previousTokens.refreshToken) {
          console.log(`[TeamClaude] Discarded stale token refresh for account "${account.name}"`);
          return;
        }
        account.credential = newTokens.accessToken;
        account.refreshToken = newTokens.refreshToken;
        account.expiresAt = newTokens.expiresAt;
        if (newTokens.idToken) account.idToken = newTokens.idToken;
        if (newTokens.planType) account.planType = newTokens.planType;
        if (newTokens.accountId) {
          account.accountId = newTokens.accountId;
          account.accountUuid = newTokens.accountId;
        }
        // A token endpoint success only proves a prior refresh failure healed.
        // Request-path errors (fresh-token 401 or non-transient send failure)
        // stay parked until new external credentials arrive or the proxy restarts.
        if (account.status === 'error' && account._errorFromRefresh) {
          account.status = 'active';
          delete account._errorFromRefresh;
          delete account.errorReason;
          delete account._errorFromUsagePoll;
          this._drainWaiters();
        }
        delete account._refreshRetryAt;
        console.log(`[TeamClaude] Token refreshed for account "${account.name}"`);
        // Only persist if the account is still live at its claimed index. If it was
        // removed during the (awaited) network refresh, its `.index` is stale and
        // would misattribute the write to the survivor that shifted into that slot
        // — and a deleted account's tokens don't need persisting anyway.
        // Not awaited: the live token is already in memory, and the config
        // write (a cross-process lock) must not hold every request waiting on
        // this coalesced refresh. Writes stay ordered (atomicConfigUpdate
        // serializes them), and a failed write is not a failed refresh.
        if (this.accounts[account.index] === account) {
          this._persistTokens(account, newTokens, previousTokens);
        }
      } catch (err) {
        console.error(`[TeamClaude] Token refresh failed for "${account.name}": ${err.message}`);
        account._refreshRetryAt = Date.now() + REFRESH_SWEEP_RETRY_MS;
        // Only mark as error if the access token is actually expired;
        // a failed proactive refresh shouldn't kill a still-valid token.
        // Tag the cause only on the transition: a failed sweep must not relabel
        // an account already parked by the request path as refresh-caused.
        const accessTokenExpired = !account.expiresAt
          || Date.now() >= normalizeExpiresAt(account.expiresAt);
        // agy: only invalid_grant is the account's fault. A refused OAuth
        // client (invalid_client even after re-resolving it) parks the account
        // only once its token has lapsed, and as `refresh-failed` — the
        // refresh-caused error a later successful refresh heals.
        const terminalAuthentication = ['codex', 'agy', 'grok'].includes(account.provider)
          ? err?.terminalAuthentication === true
            || (account.provider === 'agy' && err?.clientRejected === true && accessTokenExpired)
          : accessTokenExpired;
        if (terminalAuthentication) {
          const cancellation = normalizeSubscriptionCancellation(account.subscriptionCancellation);
          const cancellationNowDue = account.provider === 'codex'
            && cancellation?.status === 'scheduled' && cancellationIsDue(account);
          if (account.status !== 'error' || cancellationNowDue) {
            this.markAuthenticationError(account, 'refresh-failed');
            await this.waitForAccountFlag(account).catch(persistErr => {
              console.error(`[TeamClaude] Failed to persist subscription metadata for "${account.name}": ${persistErr.message}`);
            });
          }
        }
      } finally {
        account._refreshPromise = null;
      }
    })();

    return account._refreshPromise;
  }

  /**
   * agy refresh with client recovery. `agyOAuth` is the cached client; when
   * the token endpoint answers `invalid_client` the CLIENT is wrong (a bad
   * binary-scan pick, a rotated secret), not the account: drop it, re-resolve
   * once via `agyOAuthRecover(rejectedSecret)` (coalesced across accounts,
   * 5-minute pause after a failed attempt), and retry. No client at all (a
   * client-less start) takes the same path. A still-refused client fails just
   * this refresh, tagged `clientRejected`.
   */
  async _refreshAgy(refreshToken) {
    const cached = this.agyOAuth;
    const client = cached || {};
    try {
      return await refreshAgyAccessToken(refreshToken, client);
    } catch (err) {
      if (err?.invalidClient !== true) throw err;
      if (this.agyOAuth === cached) {
        if (typeof this.agyOAuthRecover !== 'function' || Date.now() < (this._agyRecoverPausedUntil || 0)) {
          err.clientRejected = true;
          throw err;
        }
        if (!this._agyRecoverPromise) {
          console.error(client.clientId && client.clientSecret
            ? '[TeamAgy] The token endpoint refused the cached OAuth client (invalid_client) — re-resolving it'
            : '[TeamAgy] No OAuth client is configured — resolving it');
          this._agyRecoverPromise = Promise.resolve()
            .then(() => this.agyOAuthRecover(client.clientSecret ?? null))
            .then(next => {
              if (!next?.clientId || !next?.clientSecret) throw new Error('no OAuth client was resolved');
              this.agyOAuth = next;
              console.log('[TeamAgy] OAuth client re-resolved');
            })
            .catch(recoverErr => {
              this._agyRecoverPausedUntil = Date.now() + REFRESH_SWEEP_RETRY_MS;
              console.error(`[TeamAgy] Could not re-resolve the OAuth client: ${recoverErr.message}`);
            })
            .finally(() => { this._agyRecoverPromise = null; });
        }
        await this._agyRecoverPromise;
        if (this.agyOAuth === cached) {
          err.clientRejected = true;
          throw err;
        }
      }
      try {
        return await refreshAgyAccessToken(refreshToken, this.agyOAuth || {});
      } catch (retryErr) {
        if (retryErr?.invalidClient === true) {
          retryErr.clientRejected = true;
          console.error('[TeamAgy] The re-resolved OAuth client was refused as well (invalid_client); set agyOAuthClientSecret in the TeamAgy config');
        }
        throw retryErr;
      }
    }
  }

  /**
   * Keep idle OAuth refresh chains alive and retry refresh-caused failures.
   * Disabled accounts are included because disable only removes them from
   * routing; refreshes are sequential and overlapping sweeps are skipped so a
   * fleet-wide lapse cannot burst the token endpoint.
   */
  async refreshLapsedTokens() {
    if (this._sweepInFlight) return 0;
    this._sweepInFlight = true;
    try {
      const now = Date.now();
      const targets = this.accounts.filter(a =>
        a.type === 'oauth' && a.refreshToken
        && (!a._refreshRetryAt || now >= a._refreshRetryAt)
        && (a.status === 'error' || isTokenExpiringSoon(a.expiresAt)));
      for (const account of targets) {
        // A still-valid error account is a no-op unless expiry is unknown.
        // This avoids rotating a request-rejected account every sweep.
        await this.ensureTokenFresh(account, account.status === 'error' && !account.expiresAt)
          .catch(() => { /* keep the account parked until a later sweep succeeds */ });
      }
      return targets.length;
    } finally {
      this._sweepInFlight = false;
    }
  }

  /**
   * Set a callback to persist refreshed tokens to config.
   */
  onTokenRefresh(callback) {
    this._onTokenRefresh = callback;
  }

  onAccountFlag(callback) {
    this._onAccountFlag = callback;
  }

  onAccountMetadata(callback) {
    this._onAccountMetadata = callback;
  }

  waitForAccountFlag(ref) {
    const account = this._resolveRef(ref);
    return account?._subscriptionFlagPromise ?? Promise.resolve();
  }

  waitForAccountFlagWrites() {
    return Promise.all([...this._accountFlagWrites]);
  }

  async readAfterAccountFlagWrites(read) {
    while (true) {
      const generation = this._accountFlagGeneration;
      await this.waitForAccountFlagWrites();
      const value = await read();
      await this.waitForAccountFlagWrites();
      if (generation === this._accountFlagGeneration) return value;
    }
  }

  _queueAccountWrite(account, callback) {
    this._accountFlagGeneration++;
    let write;
    if (account._accountWritePending) {
      const previousWrite = account._subscriptionFlagPromise ?? Promise.resolve();
      write = previousWrite.catch(() => {}).then(() => callback?.());
    } else {
      account._accountWritePending = true;
      try {
        write = Promise.resolve(callback?.());
      } catch (err) {
        write = Promise.reject(err);
      }
    }
    write = write.then(() => undefined);
    write.catch(() => {});
    this._accountFlagWrites.add(write);
    write.then(
      () => {
        this._accountFlagWrites.delete(write);
        if (account._subscriptionFlagPromise === write) account._accountWritePending = false;
      },
      () => {
        this._accountFlagWrites.delete(write);
        if (account._subscriptionFlagPromise === write) account._accountWritePending = false;
      },
    );
    account._subscriptionFlagPromise = write;
  }

  setSubscriptionDisabled(ref, disabled, persist = true) {
    const account = this._resolveRef(ref);
    if (!account || account.provider !== 'anthropic') return null;
    const next = disabled === true;
    const previous = account.subscriptionDisabled === true;
    if (next) {
      account.subscriptionDisabled = true;
      account.status = 'error';
      account.errorReason = 'subscription-disabled';
      account._errorFromRefresh = false;
    } else {
      delete account.subscriptionDisabled;
      if (account.status === 'error' && account.errorReason === 'subscription-disabled') {
        account.status = 'active';
        delete account.errorReason;
        delete account._errorFromRefresh;
        this._drainWaiters();
      }
    }
    if (persist && previous !== next && this.accounts[account.index] === account) {
      this._queueAccountWrite(account, () => this._onAccountFlag?.(account, next));
    }
    return account;
  }

  setSubscriptionCancellation(ref, value, persist = true) {
    const account = this._resolveRef(ref);
    if (!account || account.provider !== 'codex') return null;
    const next = normalizeSubscriptionCancellation(value);
    const previous = normalizeSubscriptionCancellation(account.subscriptionCancellation);
    const changed = JSON.stringify(previous) !== JSON.stringify(next);
    if (next) account.subscriptionCancellation = next;
    else delete account.subscriptionCancellation;

    if (next?.status === 'ended') {
      account.status = 'error';
      account.errorReason = 'subscription-ended';
      account._errorFromRefresh = false;
    } else if (account.errorReason === 'subscription-ended') {
      account.status = 'active';
      delete account.errorReason;
      delete account._errorFromRefresh;
      delete account._errorFromUsagePoll;
      this._drainWaiters();
    }
    if (persist && changed && this.accounts[account.index] === account) {
      const snapshot = next ? { ...next } : null;
      this._queueAccountWrite(account, () => this._onAccountMetadata?.(account, snapshot));
    }
    return account;
  }

  /**
   * True when at least one OTHER account can serve rotation right now (the
   * same `_isAvailable` notion every selection path funnels through: enabled,
   * un-parked, un-throttled, under threshold). Used by the usage-poll
   * watchdog's circuit breaker: poll-only evidence must never park the LAST
   * available account, or a usage-endpoint-only outage (WAF rule, endpoint
   * contract change) would empty an idle pool. Read-only w.r.t. selection.
   */
  hasOtherAvailableAccount(ref) {
    const account = this._resolveRef(ref);
    if (!account) return false;
    return this.accounts.some(a => a !== account && this._isAvailable(a));
  }

  markAuthenticationError(ref, reason = 'auth-revoked', now = Date.now(), persist = true) {
    const account = this._resolveRef(ref);
    if (!account) return null;
    const cancellation = normalizeSubscriptionCancellation(account.subscriptionCancellation);
    if (account.provider === 'codex' && cancellation?.status === 'ended') {
      account.status = 'error';
      account.errorReason = 'subscription-ended';
      account._errorFromRefresh = false;
      return account;
    }
    const canInferEnded = account.provider === 'codex' && cancellation?.status === 'scheduled'
      && cancellationIsDue(account, now);
    if (canInferEnded) {
      this.setSubscriptionCancellation(account, {
        ...account.subscriptionCancellation,
        status: 'ended',
        endedAt: new Date(now).toISOString(),
        evidence: 'auth-failure-after-cancellation',
      }, persist);
      return account;
    }
    account.status = 'error';
    account.errorReason = reason;
    account._errorFromRefresh = reason === 'refresh-failed';
    // A park entered here is request/refresh-path evidence. Drop any stale
    // poll-quarantine tag so a later usage-poll success cannot heal it — the
    // usage-poll watchdog re-tags its own parks right after calling this.
    delete account._errorFromUsagePoll;
    return account;
  }

  markAccountSuccess(ref, now = Date.now(), persist = true) {
    const account = this._resolveRef(ref);
    if (!account) return null;
    const cancellation = normalizeSubscriptionCancellation(account.subscriptionCancellation);
    if (account.provider === 'codex' && cancellation?.status === 'ended') {
      this.setSubscriptionCancellation(account, {
        status: 'scheduled',
        recordedAt: cancellation.recordedAt,
        endsAt: cancellation.endsAt,
      }, persist);
    }
    // Auto-recovery for the usage-poll quarantine: a verified success on the
    // account (valid usage poll / completed inference) is stronger evidence
    // than the poll-side auth failures that parked it. Scoped by the cause
    // tag — a request-path park (no tag) keeps its existing healing rules
    // (re-import, restart, or a cause-scoped refresh success) untouched.
    if (account.status === 'error' && account._errorFromUsagePoll === true) {
      account.status = 'active';
      delete account.errorReason;
      delete account._errorFromRefresh;
      this._drainWaiters();
    }
    delete account._errorFromUsagePoll;
    // Positive auth evidence also resets the usage-poll terminal-failure
    // streak: a completed inference proves the credential against the SAME
    // backend, so an actively-serving account can never be escalated into
    // quarantine by usage-endpoint-only 401/403s (WAF rule, endpoint contract
    // change, plan/scope policy divergence on /wham/usage).
    delete account._usageAuthStreak;
    this.clearAuthDoubt(account, 'was accepted by the backend (usage poll / completed inference)');
    account.lastSuccessfulAt = new Date(now).toISOString();
    return account;
  }

  /**
   * The one place that drops what a 401 left on an account's credential:
   * the evidence rule's suspicion and the "a forced refresh did not help"
   * mark (server.js skips the forced refresh while it stands). Called on any
   * acceptance of the credential by its backend — a proxied 2xx
   * (noteAuthAccepted), a Codex usage poll success or completed inference
   * (markAccountSuccess), a known probe's 2xx — and when the credential is
   * replaced (updateAccountTokens).
   */
  clearAuthDoubt(ref, why) {
    const account = this._resolveRef(ref);
    if (!account) return;
    delete account._refreshUnhelpful;
    if (account._authSuspectAt == null) return;
    delete account._authSuspectAt;
    console.log(`[TeamClaude] "${account.name}" ${why} — 401 suspicion cleared`);
  }

  /**
   * Codex: a 401 that survived the forced refresh after an operator-declared
   * cancellation date that has passed is evidence on its own (no other account
   * has to accept the request): infer subscription-ended through
   * markAuthenticationError. An unknown date follows the evidence rule.
   */
  endIfCancellationPassed(ref, now = Date.now()) {
    const account = this._resolveRef(ref);
    const cancellation = normalizeSubscriptionCancellation(account?.subscriptionCancellation);
    if (account?.provider !== 'codex' || cancellation?.status !== 'scheduled'
      || cancellation.endsAt == null || !cancellationIsDue(account, now)) return false;
    this.markAuthenticationError(account, 'auth-revoked', now);
    return true;
  }

  /**
   * The 401 evidence rule (docs/specs/2026-09-05-auth-401-cascade-guard.md),
   * one copy for the HTTP/1.1 and cursor h2 paths. Called when `accepted`
   * accepted a request (2xx / a readable first Connect frame); `refused` maps
   * each account that answered the SAME request 401 after its refresh chance
   * to the time that attempt was dispatched. A request another account accepted
   * is the only evidence a 401 is about the credential, so each refuser gets
   * one piece: the first marks it suspect (still in rotation), a second one
   * from an attempt dispatched AFTER the suspicion (an independent request,
   * not the same flutter twice) parks it as 'auth-revoked' — unless that would
   * leave no available account. Its own 2xx clears the suspicion
   * (clearAuthDoubt). Returns the accounts parked now.
   */
  noteAuthAccepted(accepted, refused, now = Date.now()) {
    this.clearAuthDoubt(accepted, 'accepted a request');
    this._authUnjudgedLogged = false;
    const parked = [];
    for (const [account, dispatchedAt] of refused ?? []) {
      if (account === accepted || account.status === 'error' || this.accounts[account.index] !== account) continue;
      if (account._authSuspectAt == null) {
        account._authSuspectAt = now;
        console.log(`[TeamClaude] "${account.name}" refused (401) a request another account accepted — suspect at ${new Date(now).toISOString()}`);
      } else if (dispatchedAt > account._authSuspectAt) {
        if (!this.hasOtherAvailableAccount(account)) {
          console.error(`[TeamClaude] "${account.name}" refused (401) a second accepted request, but it is the last available account — not parked (the next one re-judges)`);
          continue;
        }
        delete account._authSuspectAt;
        this.markAuthenticationError(account, 'auth-revoked', now);
        parked.push(account);
        console.log(`[TeamClaude] "${account.name}" refused (401) a second, independent accepted request — marking account error`);
      }
    }
    return parked;
  }

  /** A request ended refused (401) with no account accepting it: never evidence; one line per streak. */
  noteAuthUnaccepted(refused) {
    if (this._authUnjudgedLogged || !refused?.size) return;
    this._authUnjudgedLogged = true;
    console.log(`[TeamClaude] 401 from ${refused.size} account(s) on one request and no account accepted it — not parking (logged once until a request is accepted)`);
  }

  /** A known probe's 2xx on an 'auth-revoked' park (the recheck): back to rotation. */
  clearAuthPark(ref) {
    const account = this._resolveRef(ref);
    if (!account || account.status !== 'error' || account.errorReason !== 'auth-revoked') return false;
    account.status = 'active';
    delete account.errorReason;
    delete account._errorFromRefresh;
    this._drainWaiters();
    return true;
  }
  /**
   * Update a specific account's credentials from outside (re-import, login, a
   * config sync): OAuth tokens, or an API-key account's new key (`accessToken`;
   * nothing else applies and nothing is persisted — the config is its source).
   * Either one heals an error park and hands the account to queued requests.
   */
  updateAccountTokens(accountIndex, {
    accessToken,
    refreshToken,
    expiresAt,
    idToken,
    accountId,
    planType,
  }, persist = true) {
    const account = this._resolve(accountIndex);
    if (!account || (account.type !== 'oauth' && account.type !== 'apikey')) return;
    const oauth = account.type === 'oauth';

    const previousTokens = {
      accessToken: account.credential,
      refreshToken: account.refreshToken,
      expiresAt: account.expiresAt,
    };
    account.credential = accessToken;
    if (refreshToken) account.refreshToken = refreshToken;
    if (oauth) account.expiresAt = expiresAt;
    if (idToken) account.idToken = idToken;
    if (accountId) {
      account.accountId = accountId;
      account.accountUuid = accountId;
    }
    if (planType) account.planType = planType;
    const subscriptionEnded = account.errorReason === 'subscription-ended'
      && normalizeSubscriptionCancellation(account.subscriptionCancellation)?.status === 'ended';
    if (account.subscriptionDisabled === true) {
      this.setSubscriptionDisabled(account, false, persist);
    }
    if (account.status === 'error' && !subscriptionEnded) {
      account.status = 'active';
      delete account.errorReason;
      delete account._errorFromRefresh;
      delete account._errorFromUsagePoll;
      this._drainWaiters();
    }
    delete account._refreshRetryAt;
    // Fresh external credentials are a fresh evidence baseline: a stale
    // usage-poll terminal streak must not let the very first poll failure on
    // the NEW credential re-escalate straight to quarantine.
    delete account._usageAuthStreak;
    this.clearAuthDoubt(account, 'has new credentials'); // the doubt was about the old credential
    console.log(`[TeamClaude] Updated ${oauth ? 'tokens' : 'API key'} for account "${account.name}"`);
    // Same liveness guard as ensureTokenFresh: never emit a stale index for a
    // removed account (here the path is synchronous, but keep the invariant uniform).
    if (oauth && persist && this.accounts[account.index] === account) this._persistTokens(account, {
      accessToken,
      refreshToken: account.refreshToken,
      expiresAt: account.expiresAt,
      idToken: account.idToken,
      accountId: account.accountId,
      planType: account.planType,
    }, previousTokens);
  }

  /**
   * Start the onTokenRefresh write without waiting for it. Its outcome only
   * reaches the log: a throw or rejection must never surface as an unhandled
   * rejection or be read as the refresh itself failing.
   */
  _persistTokens(account, tokens, previousTokens) {
    let write;
    try {
      write = this._onTokenRefresh?.(account.index, tokens, previousTokens);
    } catch (err) {
      write = Promise.reject(err);
    }
    Promise.resolve(write).catch(err => {
      console.error(`[TeamClaude] Failed to save refreshed token for "${account.name}": ${err?.message ?? err}`);
    });
  }

  /**
   * Add a new account at runtime.
   */
  addAccount(acctData) {
    const index = this.accounts.length;
    this.accounts.push(liveAccount(acctData, index, this.maxConcurrentDefault));
    // The new account has free capacity — hand it to any request waiting in the
    // overflow queue instead of letting it time out to a 429 while a usable
    // account sits idle.
    this._drainWaiters();
    return index;
  }

  /**
   * Remove an account by index.
   */
  removeAccount(index) {
    if (index < 0 || index >= this.accounts.length) return;
    this.accounts.splice(index, 1);
    this.accounts.forEach((a, i) => a.index = i);
    if (this.currentIndex >= this.accounts.length) {
      this.currentIndex = Math.max(0, this.accounts.length - 1);
    } else if (this.currentIndex > index) {
      this.currentIndex--;
    }
    this._manualNow(); // the removed account may have been the pick
    // A waiter that only this account could serve (pinned to it, or every
    // other account excluded) has nothing left to wait for — settle it now
    // instead of at its queue timeout.
    this._drainWaiters();
  }

  /**
   * Resolve a caller-facing account reference — an account object or a name
   * string — to the live account object (or null). Used by the public
   * setEnabled/setPriority.
   *
   * A bare numeric index is intentionally NOT accepted here (unlike the internal
   * `_resolve`): a setter is a mutation, and an index captured before a
   * removeAccount() re-index would silently disable/reprioritize whatever account
   * shifted into that slot. Callers pass the account object (TUI / sync) or its
   * name (CLI) — both survive a re-index.
   */
  _resolveRef(ref) {
    if (typeof ref === 'string') return this.accounts.find(a => a.name === ref) || null;
    if (ref && typeof ref === 'object') return this.accounts.includes(ref) ? ref : null;
    return null;
  }

  /**
   * Enable or disable an account at runtime. A disabled account is excluded from
   * rotation (via _isAvailable) but keeps any in-flight requests until they
   * finish. Re-enabling hands its now-free capacity to any queued waiters.
   * Returns the affected account, or null if `ref` matched nothing.
   */
  setEnabled(ref, enabled) {
    const account = this._resolveRef(ref);
    if (!account) return null;
    account.enabled = enabled !== false;
    // Re-evaluate the overflow queue either way: re-enabling hands the account's
    // free slots to waiters; disabling may leave a waiter that could *only* be
    // served by this account with no hope — _drainWaiters settles those now (so
    // they release their finite queue slot) instead of stranding them to timeout.
    this._drainWaiters();
    this._reprioritize();
    return account;
  }

  /**
   * Set (or clear) an account's explicit selection priority. Lower number =
   * preferred first; pass null/undefined/NaN to clear it (back to use-or-lose).
   * Returns the affected account, or null if `ref` matched nothing.
   */
  setPriority(ref, priority) {
    const account = this._resolveRef(ref);
    if (!account) return null;
    account.priority = Number.isFinite(priority) ? Math.floor(priority) : null;
    this._reprioritize();
    return account;
  }

  /**
   * A preference change (enable/disable/priority) should take effect promptly,
   * not wait out the sticky `reevalIntervalMs` window (and not at all when the
   * timer is off). Re-pick the active account *directly* here — in either mode —
   * but ONLY when it actually matters: the current account is no longer usable
   * (e.g. just disabled), or a strictly higher-priority account is available.
   *
   * A no-op change (or one that doesn't dethrone the current account) leaves the
   * sticky primary untouched, so it can't churn cache locality. We deliberately
   * do NOT reset `lastEvalAt` to 0 — that would wake the periodic timer re-eval,
   * whose tie round-robin would switch the primary even when nothing changed.
   */
  _reprioritize() {
    if (this._manualNow()) return; // a pick that can serve stays the primary
    const current = this.accounts[this.currentIndex];
    const best = this._selectBest();
    if (!best || best.index === this.currentIndex) return;
    // Switch only when `best` is *strictly* preferred over the current account by
    // the full selection order (priority → soonest reset → least used), or the
    // current account is unusable. Comparing the full order — not priority alone —
    // means clearing a priority correctly restores use-or-lose routing, while a
    // true tie (best ranks equal to current) still leaves the sticky primary put
    // so there's no cache-churn.
    if (this._isAvailable(current) && !this._strictlyPrefer(best, current)) return;
    this.currentIndex = best.index;
    this.lastEvalAt = Date.now(); // just evaluated — don't also trigger a timer re-eval
  }

  /**
   * Start-up (after the quota snapshot restore): the configured priority picks
   * the first account. A pool without the re-evaluation timer
   * (`reevalIntervalMs <= 0`: grok, cursor) would otherwise stay on
   * account 0, or the snapshot's account, until it became unusable. Moves only
   * when an available account has a strictly smaller priority VALUE than the
   * current one — never on the usage tiebreakers — so a restored primary and
   * its server-side session state stay put unless the config says otherwise.
   */
  applyStartupPriority() {
    if (this._manualNow()) return false;
    const current = this.accounts[this.currentIndex];
    const best = this._selectBest();
    if (!best || best === current || !this._isAvailable(best)) return false;
    if (current && this._priority(best) >= this._priority(current)) return false;
    this.currentIndex = best.index;
    return true;
  }

  // ── Manual switchover: use one account now, the order untouched ──────────
  //
  // The one place that picks, releases and answers "is there a pick now".
  // getActiveAccount, _tryAcquire (codex), _reprioritize, applyStartupPriority,
  // removeAccount, the status and the snapshot all ask _manualNow.

  /**
   * Why `account` cannot be the manual pick now, or null when it can serve:
   * 'removed' | 'disabled' | 'error' | 'throttled' | 'cooling' | 'limit'.
   * `view` reads only (isUsableView: no lapsed-throttle heal, no sweep, no log).
   */
  _manualBlock(account, view = false) {
    if (!account || !this.accounts.includes(account)) return 'removed';
    if (account.enabled === false) return 'disabled';
    if (account.status === 'error') return 'error';
    // _isAvailable first: it heals a lapsed throttle, which _isUsableNow reads as unusable.
    if (view ? this.isUsableView(account) : this._isAvailable(account) && this._isUsableNow(account)) return null;
    if (account.rateLimitedUntil != null && Date.now() < account.rateLimitedUntil) return 'throttled';
    if (this._isCapacityCooling(account)) return 'cooling';
    return 'limit';
  }

  /** The pick while it can serve (and then the current account), else null — released with one log line. */
  _manualNow() {
    const account = this.manualAccount;
    if (!account) return null;
    const why = this._manualBlock(account);
    if (why) {
      this._releaseManual(MANUAL_RELEASE_TEXT[why]);
      return null;
    }
    this.currentIndex = account.index;
    return account;
  }

  /** The pick for a request that excludes `exclude` (failover, capped accounts) and asks for `model`, else null. */
  _manualFor(exclude, model = null) {
    const account = this._manualNow();
    return account && !exclude?.has(account) && this._isAvailable(account, model) ? account : null;
  }

  /** Drop the pick; `repick` lets the automatic order choose the primary at once. */
  _releaseManual(why, repick = true) {
    const account = this.manualAccount;
    if (!account) return null;
    this.manualAccount = null;
    console.log(`[TeamClaude] Manual account "${account.name}" released: ${why} — back to the automatic order`);
    if (repick) {
      const best = this._selectBest();
      if (best) this.currentIndex = best.index;
      this.lastEvalAt = Date.now();
    }
    return account;
  }

  /**
   * Use `ref` (account object or name) now, without touching priorities or the
   * order: it is the primary until it cannot serve, auto is chosen or another
   * account is picked. `{ ok: true, account }`, or `{ ok: false, reason }`
   * (a `_manualBlock` code) when it cannot serve now — nothing changes then.
   */
  useAccount(ref) {
    const account = this._resolveRef(ref);
    const reason = this._manualBlock(account);
    if (reason) return { ok: false, reason, account };
    const previous = this.manualAccount;
    this.manualAccount = account;
    this.currentIndex = account.index;
    this.lastEvalAt = Date.now();
    if (previous !== account) {
      console.log(`[TeamClaude] Manual account "${account.name}" selected${previous ? ` (was "${previous.name}")` : ''} — used until it cannot serve or auto is chosen`);
    }
    return { ok: true, account };
  }

  /** Back to the automatic order at once. The released account, or null when there was no pick. */
  releaseManual() {
    return this._releaseManual('auto requested');
  }

  /** The pick as a screen paints it (read only: no release, no sweep, no log). */
  manualView() {
    const account = this.manualAccount;
    return account && !this._manualBlock(account, true) ? account : null;
  }

  /** The pick for the quota snapshot ({ name, accountUuid }), or null. */
  exportManual() {
    const account = this._manualNow();
    return account ? { name: account.name, accountUuid: account.accountUuid || null } : null;
  }

  /**
   * Restore the snapshot's pick — matched like importQuotaState (uuid when the
   * entry has one, else the name) — only while it can serve; otherwise it is
   * dropped quietly and the automatic order applies.
   */
  restoreManual(saved) {
    if (!saved || typeof saved !== 'object' || typeof saved.name !== 'string') return false;
    const account = saved.accountUuid
      ? this.accounts.find(a => a.accountUuid === saved.accountUuid)
      : this.accounts.find(a => a.name === saved.name);
    if (!account || this._manualBlock(account)) return false;
    this.manualAccount = account;
    this.currentIndex = account.index;
    console.log(`[TeamClaude] Manual account "${account.name}" restored from the last run`);
    return true;
  }

  /**
   * Is account `a` strictly preferred over `b` by the same lexicographic order
   * `_selectBest` sorts on: explicit priority (lower first), then soonest weekly
   * reset, then soonest session reset, then lowest utilization. Returns false
   * when they rank equal (a tie).
   */
  _strictlyPrefer(a, b) {
    return this.selectionCompare(a, b) < 0;
  }

  /**
   * Snapshot of general per-account quota state for persistence across restarts
   * (credential-free). Quota lives only in memory otherwise, so a restart used
   * to blank the whole dashboard (and blind use-or-lose ordering) until traffic
   * organically re-measured every account.
   */
  exportQuotaState() {
    return this.accounts.map(a => ({
      accountUuid: a.accountUuid || null,
      name: a.name,
      quota: {
        ...a.quota,
        modelWeekly: {},
      },
      rateLimitedUntil: a.rateLimitedUntil,
      usage: { ...a.usage },
    }));
  }

  /**
   * Restore a quota snapshot from a previous run. A snapshot entry WITH an
   * accountUuid is matched by uuid ONLY — a same-name account with a different
   * uuid is a *replaced* account (a different underlying identity), and
   * restoring the old quota/throttle onto it would falsely mark a fresh
   * account near-quota or throttled. Name matching is the fallback solely for
   * entries without a uuid (API-key accounts, whose identity key is the name).
   * Unknown entries are skipped (→ unmeasured, exactly the pre-restore state).
   * Values may be slightly stale, but the proxy takes no traffic while it's
   * down, and expired windows are lazily swept by _isNearQuota on first use —
   * so a restore is strictly better than starting blind. A still-future
   * rateLimitedUntil re-throttles the account (never one the constructor
   * parked); an error status is deliberately NOT restored (a bad token may
   * have been fixed since).
   */
  importQuotaState(saved) {
    for (const s of Array.isArray(saved) ? saved : []) {
      if (!s || typeof s !== 'object') continue;
      const a = s.accountUuid
        ? this.accounts.find(x => x.accountUuid === s.accountUuid)
        : this.accounts.find(x => x.name === s.name);
      if (!a) continue;
      if (s.quota && typeof s.quota === 'object') {
        // Merge over emptyQuota so a cache written by an older version (missing
        // newer fields like modelWeekly) still yields a complete quota object.
        a.quota = {
          ...emptyQuota(),
          ...s.quota,
          // unifiedStatus is a PER-RESPONSE signal — isExhausted() treats a
          // 'rejected' here as "this 429 is account exhaustion". Restoring a
          // stale one would misclassify a later transient/headerless 429 as
          // exhaustion and wrongly throttle the account. Only a live response
          // (updateQuota) may set it.
          unifiedStatus: null,
          // A model-scoped value is only observable on responses for that tier.
          // Restoring it can pre-empt the very request needed to refresh it, so
          // always re-measure model windows after a restart.
          modelWeekly: {},
          // Only a boolean from an Anthropic OAuth account is meaningful; any
          // other shape (or provider) restores as unknown.
          sessionWindowStated: a.provider === 'anthropic' && a.type === 'oauth'
            && typeof s.quota.sessionWindowStated === 'boolean'
            ? s.quota.sessionWindowStated : null,
          // Absent in snapshots written before the stamp existed → unknown.
          updatedAt: Number.isFinite(s.quota.updatedAt) ? Math.min(s.quota.updatedAt, Date.now()) : null,
        };
        // Same invariant as _isNearQuota: a no-session-window account carries
        // no 5h reading, so a restored status never reports a blocking value.
        if (a.quota.sessionWindowStated === false) {
          a.quota.unified5h = null;
          a.quota.unified5hReset = null;
        }
        for (const group of Object.values(a.quota.agyGroups || {})) {
          if (Number.isFinite(group?.blockedUntil)) {
            group.blockedUntil = Math.min(group.blockedUntil, Date.now() + RESTORED_WAIT_CAP_MS);
          }
        }
      }
      if (s.usage && typeof s.usage === 'object') a.usage = { ...a.usage, ...s.usage };
      // A restored throttle must not overwrite an error park (the constructor
      // parks a lapsed or ended subscription): a 'throttled' status would
      // lazily heal to 'active' when the window passes, silently returning the
      // parked account to rotation. Same rule as markRateLimited.
      if (Number.isFinite(s.rateLimitedUntil) && s.rateLimitedUntil > Date.now()
          && a.status !== 'error') {
        a.rateLimitedUntil = Math.min(s.rateLimitedUntil, Date.now() + RESTORED_WAIT_CAP_MS);
        a.status = 'throttled';
      }
    }
  }

  /**
   * Dashboard-facing "can this account serve a request right now": enabled,
   * status 'active', not inside a throttle window, and under the
   * switchThreshold quota. Deliberately narrower than _isAvailable — it never
   * runs the lazy throttle heal, so polling the status surface cannot flip
   * account state. (_isNearQuota's expired-window sweep is the same clean-up
   * sweepExpired already performs on the warm-up timer.)
   */
  _isUsableNow(account) {
    const throttled = account.rateLimitedUntil != null && Date.now() < account.rateLimitedUntil;
    return account.enabled !== false
      && account.status === 'active'
      && !throttled
      && !this._isCapacityCooling(account)
      && !this._isNearQuota(account, account.provider === 'agy' ? 'gemini' : null);
  }

  /**
   * `_isUsableNow` without the expired-window sweep: reads only, logs nothing.
   * The TUI paints it every frame and redraws on every log line, and the sweep
   * logs before it clears (see isQuotaStale). A window past its reset counts as
   * already swept. test/priority-order-truth.test.js keeps the two equal.
   * With `model`, also what `_isAvailable(account, model)` adds for it: that
   * model's unsupported mark, its weekly window and its capacity cooldown.
   */
  isUsableView(account, model = null) {
    const now = Date.now();
    const q = account.quota;
    const over = used => used != null && used >= this.switchThreshold;
    const live = reset => !(reset && now >= new Date(reset).getTime());
    const used = (left, of) => (left != null && of != null ? 1 - left / of : null);
    const near = account.provider === 'agy' ? this._isAgyGroupNear(account, agyModelGroup('gemini'), now)
      : account.provider === 'grok' || account.provider === 'cursor' ? false
        : (over(q.unified5h) && live(q.unified5hReset) && q.sessionWindowStated !== false)
          || (over(q.unified7d) && live(q.unified7dReset))
          || (over(used(q.tokensRemaining, q.tokensLimit)) && live(q.tokensReset || q.resetsAt))
          || (over(used(q.requestsRemaining, q.requestsLimit)) && live(q.requestsReset || q.resetsAt));
    return account.enabled !== false
      && account.status === 'active'
      && !(account.rateLimitedUntil != null && now < account.rateLimitedUntil)
      && !this._isCapacityCooling(account, model)
      && !near
      && !(model && (account.unsupportedModels?.get(model) > now || this._isModelNearQuota(account, model, now)));
  }

  /**
   * Where requests go for a model the pool's primary cannot take while it
   * keeps every other request (getActiveAccount routes just those): one entry
   * per model the primary is marked unsupported for, and one per model weekly
   * window (`7d_oi`) the primary has spent. `account` null = no account can
   * take it. Claude pool only (agy/grok/cursor keep server-side state per
   * account). Read only — the status is polled every two seconds: the same
   * `_selectBest` over `isUsableView`, no sweep, log or currentIndex write.
   * shortcut: warm-up, concurrency caps, connection affinity and a lapsed
   * throttle not yet healed are not modeled; model them if a screen shows one.
   */
  modelRoutes() {
    const primary = this.accounts[this.currentIndex];
    if (primary?.provider !== 'anthropic' || !this.isUsableView(primary)) return [];
    const now = Date.now();
    const asks = [...primary.unsupportedModels].filter(([, until]) => until > now)
      .map(([model]) => ({ head: { model, reason: 'unsupported' }, serves: a => this.isUsableView(a, model) }));
    for (const label of Object.keys(primary.quota.modelWeekly)) {
      if (!this._isWindowNear(primary, label, now)) continue;
      asks.push({ head: { model: null, window: label, reason: 'weekly' },
        serves: a => this.isUsableView(a) && !this._isWindowNear(a, label, now) });
    }
    return asks.map(({ head, serves }) => {
      const to = this._selectBest(new Set(), null, serves);
      return { ...head, account: to?.name ?? null, n: to ? to.index + 1 : null };
    });
  }

  /**
   * Return a status summary of all accounts (safe to expose, no credentials).
   */
  getStatus({ includeIdentity = false } = {}) {
    const manual = this._manualNow();
    const order = new Map(this.selectionOrder().map((a, i) => [a, i + 1]));
    const accounts = this.accounts.map(a => ({
      ...(includeIdentity ? { name: a.name } : {}),
      ...(includeIdentity ? { accountUuid: a.accountUuid || null } : {}),
      type: a.type,
      provider: a.provider,
      status: a.status,
      // Why status is 'error' (null otherwise / when unknown): one of
      // 'subscription-disabled' | 'auth-revoked' | 'refresh-failed' |
      // 'auth-rejected'. In-memory only (same as status) — except
      // 'subscription-disabled', which mirrors the persistent config flag
      // `subscriptionDisabled` and therefore survives restarts.
      errorReason: a.status === 'error' ? (a.errorReason ?? null) : null,
      planType: a.planType || null,
      subscription: subscriptionSnapshot(a),
      // Computed BEFORE the quota snapshot below so _isNearQuota's lazy
      // sweep of expired windows is reflected in the copied quota.
      usable: this._isUsableNow(a),
      // The numbers below are older than quotaStaleMs (quota.updatedAt = when).
      quotaStale: this.isQuotaStale(a),
      enabled: a.enabled !== false,
      priority: a.priority ?? null,
      // Where selection puts this account (1 = picked first, selectionCompare)
      // and its priority badge number (tied values share it; null = auto).
      order: order.get(a),
      rank: this.orderRank(a),
      // Deep-copy the nested modelWeekly map — the shallow quota spread would
      // otherwise hand callers a live reference into account state.
      quota: {
        ...a.quota,
        modelWeekly: Object.fromEntries(
          Object.entries(a.quota.modelWeekly).map(([k, w]) => [k, { ...w }])),
        ...(a.quota.agyGroups ? { agyGroups: structuredClone(a.quota.agyGroups) } : {}),
        ...(a.quota.grokRateLimit ? { grokRateLimit: { ...a.quota.grokRateLimit } } : {}),
        ...(a.quota.cursorUsage ? { cursorUsage: { ...a.quota.cursorUsage } } : {}),
      },
      usage: { ...a.usage },
      inflight: a.inflight,
      maxConcurrent: a.maxConcurrent,
      rateLimitedUntil: a.rateLimitedUntil
        ? new Date(a.rateLimitedUntil).toISOString()
        : null,
      // One piece of 401 evidence (noteAuthAccepted): when, or null.
      authSuspect: a._authSuspectAt != null ? new Date(a._authSuspectAt).toISOString() : null,
      unsupportedModels: [...a.unsupportedModels.keys()].filter(model =>
        this._isModelUnsupported(a, model)),
      // Model-capacity marks set by the proxy (ms timestamps keyed by model).
      capacityCooling: a.capacityCooldown instanceof Map
        ? Object.fromEntries([...a.capacityCooldown].filter(([, until]) => until > Date.now()))
        : {},
      capacityRecovered: a.capacityRecovered instanceof Map
        ? Object.fromEntries(a.capacityRecovered)
        : {},
    }));
    return {
      ...(includeIdentity
        ? { currentAccount: accounts[this.currentIndex]?.usable ? this.accounts[this.currentIndex]?.name : null }
        : {}),
      ...(includeIdentity
        ? { currentAccountUuid: accounts[this.currentIndex]?.usable ? this.accounts[this.currentIndex]?.accountUuid || null : null }
        : {}),
      // Names, so the identity caller only.
      ...(includeIdentity ? { modelRoutes: this.modelRoutes() } : {}),
      // The manual pick (useAccount) while it can serve, or null.
      ...(includeIdentity ? { manualAccount: manual ? { name: manual.name, n: manual.index + 1 } : null } : {}),
      switchThreshold: this.switchThreshold,
      usableCount: accounts.filter(a => a.usable).length,
      totalCount: accounts.length,
      accounts,
    };
  }
}
