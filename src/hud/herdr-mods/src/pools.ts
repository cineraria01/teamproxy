import { focused, hc, home, panes, readTextFile, spaces, terminalRows, terminals } from "herdr";
import type { PaneInfo } from "herdr";
import type {
  AccountStatus,
  ActiveTabContext,
  OrderedAccount,
  PoolConfig,
  PoolId,
  PoolMeta,
  ProxyStatus,
  WorkerEntry,
} from "./types.js";

export const POOLS: Record<PoolId, PoolMeta> = {
  claude: {
    id: "claude",
    title: "TeamClaude",
    command: "teamclaude",
    configFile: "teamclaude.json",
    defaultPort: 3456,
    icon: "icons/claude.svg",
  },
  codex: {
    id: "codex",
    title: "TeamCodex",
    command: "teamcodex",
    configFile: "teamcodex.json",
    defaultPort: 3457,
    icon: "icons/codex.svg",
  },
  agy: {
    id: "agy",
    title: "TeamAgy",
    command: "teamagy",
    configFile: "teamagy.json",
    defaultPort: 3458,
    icon: "icons/antigravity.svg",
    hasThirdGroup: true,
  },
  grok: {
    id: "grok",
    title: "TeamGrok",
    command: "teamgrok",
    configFile: "teamgrok.json",
    defaultPort: 3459,
    icon: "icons/grok.svg",
  },
  cursor: {
    id: "cursor",
    title: "TeamBuild",
    command: "teambuild",
    configFile: "teambuild.json",
    fallbackConfigFile: "teamcursor.json",
    defaultPort: 3460,
    icon: "icons/cursor.svg",
  },
};

export const POOL_ORDER: PoolId[] = ["claude", "codex", "agy", "grok", "cursor"];

type RawTerminal = Record<string, unknown> & {
  address?: string;
  name?: string | null;
  template?: string | null;
  parent?: string | null;
  command?: string | null;
  argv?: string[] | null;
  labels?: Record<string, string> | null;
  cwd?: string | null;
  state?: string | null;
  status?: string | null;
  report?: string | null;
  program?: {
    key?: string;
    name?: string;
    icon?: string | null;
    tint?: boolean;
    shell?: boolean;
    agent?: boolean;
  } | null;
};

export function asciiName(raw: string | null | undefined): string {
  if (!raw) return "";
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code >= 0x20 && code <= 0x7e) out += raw[i];
    else if (code >= 0xac00 && code <= 0xd7a3) out += raw[i];
    else if (code >= 0x3131 && code <= 0x318e) out += raw[i];
    else out += "?";
  }
  return out;
}

export function displayAccountName(raw: string | null | undefined): string {
  const clean = asciiName(raw).trim();
  if (!clean) return "";
  const match = /\[([^\[\]]+)\]/.exec(clean);
  if (match) {
    const inner = match[1].trim();
    if (inner) return `[${inner}]`;
  }
  return clean;
}

export function isLegacyFooterTerminal(term: RawTerminal | undefined | null): boolean {
  if (!term) return false;
  const cmd = typeof term.command === "string" ? term.command : "";
  const argv = Array.isArray(term.argv) ? term.argv.join(" ") : "";
  const joined = `${cmd} ${argv}`;
  return joined.includes("hud/footer.js") || joined.includes("teamproxy-footer-");
}

function matchPoolText(text: string): PoolId | null {
  const s = text.toLowerCase();
  if (!s) return null;
  if (/(^|[\s/\\])(teamclaude|claude-code|claude)(\b|$)/.test(s)) return "claude";
  if (/(^|[\s/\\])(teamcodex|codex)(\b|$)/.test(s)) return "codex";
  if (/(^|[\s/\\])(teamagy|antigravity|agy)(\b|$)/.test(s)) return "agy";
  if (/(^|[\s/\\])(teamgrok|grok)(\b|$)/.test(s)) return "grok";
  if (/(^|[\s/\\])(teambuild|teamcursor|cursor-agent|cursor)(\b|$)/.test(s)) return "cursor";
  return null;
}

export function parsePoolFromLauncherArgv(argv: string[]): PoolId | null {
  const joined = argv.join(" ");
  if (joined.includes("hud/footer.js") || joined.includes("teamproxy-footer-")) return null;
  if (joined.includes("hud/launcher.py")) {
    if (argv.includes("--claude")) return "claude";
    if (argv.includes("--agy")) return "agy";
    if (argv.includes("--grok")) return "grok";
    if (argv.includes("--cursor")) return "cursor";
    return "codex";
  }
  if (joined.includes("teamclaude-global")) return "claude";
  if (joined.includes("teamagy-global")) return "agy";
  if (joined.includes("teamgrok-global")) return "grok";
  if (joined.includes("teamcursor-global") || joined.includes("teambuild")) return "cursor";
  if (joined.includes("teamcodex-global")) return "codex";
  return null;
}

export async function probeTerminalPoolViaHc(address: string): Promise<PoolId | null> {
  try {
    const res = await hc(["get", "--json", address]);
    if (res.code !== 0 || !res.stdout) return null;
    const info = JSON.parse(res.stdout) as {
      labels?: Record<string, string>;
      foreground?: { name?: string; argv?: string[] };
    };
    const labeled = info.labels?.["teamproxy.pool"];
    if (labeled && labeled in POOLS) return labeled as PoolId;
    const fg = info.foreground;
    if (fg?.name && /^(zsh|bash|sh|fish|dash|ksh|pwsh|cmd\.exe)$/i.test(fg.name)) return null;
    if (Array.isArray(fg?.argv) && fg.argv.length > 0) {
      return parsePoolFromLauncherArgv(fg.argv);
    }
    return null;
  } catch {
    return null;
  }
}

export function inferPoolFromPaneAndTerminal(
  pane: PaneInfo | undefined,
  term: RawTerminal | undefined,
  probedPool?: PoolId | null,
): PoolId | null {
  if (isLegacyFooterTerminal(term)) return null;
  // 1) Explicit launcher.py label is authoritative for all 5 TeamProxy pools (even during early trust prompts).
  const labeled = term?.labels?.["teamproxy.pool"];
  if (labeled && labeled in POOLS) return labeled as PoolId;
  // 2) When Herdr classifies the live foreground program as an interactive shell (e.g. a tab whose
  // initial command launched `claude` or `agy` and then exited back to zsh, leaving a sticky OSC
  // `app` field behind), treat it as a plain shell rather than an active TeamProxy coordinator.
  if (pane?.program?.shell && !pane.program.agent) return null;
  if (term?.program?.shell && !term.program.agent) return null;
  const fg = term?.foreground as { name?: string; argv?: string[] } | undefined;
  if (fg?.name && /^(zsh|bash|sh|fish|dash|ksh|pwsh|cmd\.exe)$/i.test(fg.name) && !pane?.status && !term?.status) {
    return null;
  }
  if (Array.isArray(fg?.argv) && fg.argv.length > 0) {
    const fromFg = parsePoolFromLauncherArgv(fg.argv);
    if (fromFg) return fromFg;
  }
  if (probedPool) return probedPool;
  const candidates: string[] = [];
  if (pane?.app) candidates.push(pane.app);
  if (pane?.program?.key) candidates.push(pane.program.key);
  if (pane?.program?.name) candidates.push(pane.program.name);
  if (term?.program?.key) candidates.push(term.program.key);
  if (term?.program?.name) candidates.push(term.program.name);
  for (const c of candidates) {
    const matched = matchPoolText(c);
    if (matched) return matched;
  }
  if (typeof term?.command === "string") {
    const m = matchPoolText(term.command);
    if (m) return m;
  }
  if (Array.isArray(term?.argv)) {
    const m = matchPoolText(term.argv.join(" "));
    if (m) return m;
  }
  return null;
}

export function detectActiveTabContext(probedPools?: ReadonlyMap<string, PoolId | null>): ActiveTabContext | null {
  const f = focused();
  const activeSpace = spaces().find((s) => s.active) ?? (f ? spaces().find((s) => s.id === f.space) : undefined);
  if (!activeSpace) return null;
  const activeTab = activeSpace.tabs.find((t) => t.active) ?? (f ? activeSpace.tabs.find((t) => t.id === f.tab) : undefined);
  if (!activeTab) return null;

  const allPanes = panes().filter((p) => p.tab === activeTab.id && p.terminal);
  const termList = terminals() as RawTerminal[];
  const byAddr = new Map<string, RawTerminal>();
  for (const t of termList) {
    if (typeof t.address === "string") byAddr.set(t.address, t);
  }

  let legacyFooterPane: string | null = null;
  const nonFooterPanes: PaneInfo[] = [];
  for (const p of allPanes) {
    const term = p.terminal ? byAddr.get(p.terminal) : undefined;
    if (isLegacyFooterTerminal(term)) {
      legacyFooterPane = p.pane;
    } else {
      nonFooterPanes.push(p);
    }
  }

  // Prefer a coordinator pane (parent == null) running one of the 5 TeamProxy CLIs;
  // if multiple exist, prefer the focused one, then the first agent pane in tab order.
  let lead: PaneInfo | undefined;
  let leadPool: PoolId | null = null;

  const scored = nonFooterPanes.map((p, idx) => {
    const term = p.terminal ? byAddr.get(p.terminal) : undefined;
    const probed = p.terminal ? probedPools?.get(p.terminal) ?? null : null;
    const pool = inferPoolFromPaneAndTerminal(p, term, probed);
    const isCoord = !term?.parent;
    let score = 0;
    if (pool) score += 100;
    if (isCoord) score += 40;
    if (p.program?.agent) score += 20;
    if (p.focused) score += 10;
    return { p, pool, isCoord, score, idx };
  });

  scored.sort((a, b) => b.score - a.score || a.idx - b.idx);
  if (scored.length > 0) {
    lead = scored[0].p;
    leadPool = scored[0].pool;
  }

  const leadTerm = lead?.terminal ? byAddr.get(lead.terminal) : undefined;
  const isCoordinator = Boolean(lead && leadPool && !leadTerm?.parent && activeSpace.machine === null);

  return {
    spaceId: activeSpace.id,
    tabId: activeTab.id,
    machine: activeSpace.machine,
    pool: activeSpace.machine === null ? leadPool : null,
    leadTerminal: lead?.terminal ?? null,
    leadPane: lead?.pane ?? null,
    isCoordinator,
    legacyFooterPane,
  };
}

function normalizeWorkerStatus(raw: string | null | undefined, state: string | null | undefined): WorkerEntry["status"] {
  if (raw === "blocked") return "blocked";
  if (raw === "working") return "working";
  if (raw === "done") return "done";
  if (raw === "idle") return "idle";
  if (raw === "error") return "error";
  if (state === "live") return "running";
  return "idle";
}

function shortPath(cwd: string | null | undefined): string {
  if (!cwd) return "";
  const cleaned = cwd.replace(/[\\/]+$/, "");
  const parts = cleaned.split(/[\\/]/);
  return parts.length >= 2 ? `${parts[parts.length - 2]}/${parts[parts.length - 1]}` : cleaned;
}

function extractPreview(address: string): string[] {
  try {
    const snap = terminalRows(address, 0, 128);
    if (!snap || !snap.rows.length) return [];
    // Read from bottom of available snapshot if total > 128
    const rows =
      snap.total > 128
        ? terminalRows(address, Math.max(0, snap.total - 24), 24)?.rows ?? snap.rows
        : snap.rows;
    const lines: string[] = [];
    for (let i = rows.length - 1; i >= 0 && lines.length < 3; i--) {
      const text = rows[i].cells
        .map((c) => c.text)
        .join("")
        .replace(/\s+/g, " ")
        .trim();
      if (!text) continue;
      if (/^([?❯>%$]|esc to cancel|auto ·)/.test(text)) continue;
      lines.unshift(text.length > 72 ? `${text.slice(0, 71)}…` : text);
    }
    return lines;
  } catch {
    return [];
  }
}

export function collectTabWorkers(ctx: ActiveTabContext | null): WorkerEntry[] {
  if (!ctx) return [];
  const termList = terminals() as RawTerminal[];
  const allPanes = panes();
  const paneByTerminal = new Map<string, PaneInfo>();
  const tabTerminalSet = new Set<string>();
  for (const p of allPanes) {
    if (p.terminal) paneByTerminal.set(p.terminal, p);
    if (p.tab === ctx.tabId && p.terminal && p.pane !== ctx.legacyFooterPane) {
      tabTerminalSet.add(p.terminal);
    }
  }

  const liveByAddr = new Map<string, RawTerminal>();
  const childrenByParent = new Map<string, RawTerminal[]>();
  for (const t of termList) {
    if (typeof t.address !== "string" || t.state !== "live") continue;
    if (isLegacyFooterTerminal(t)) continue;
    liveByAddr.set(t.address, t);
    if (typeof t.parent === "string" && t.parent) {
      const list = childrenByParent.get(t.parent) ?? [];
      list.push(t);
      childrenByParent.set(t.parent, list);
    }
  }

  const seen = new Set<string>();
  const result: WorkerEntry[] = [];

  const pushWorker = (term: RawTerminal, depth: number) => {
    const addr = term.address;
    if (!addr || seen.has(addr) || addr === ctx.leadTerminal) return;
    seen.add(addr);
    const pane = paneByTerminal.get(addr);
    const slash = addr.indexOf("/");
    const remoteMachine = slash > 0 ? addr.slice(0, slash) : null;
    const label =
      (typeof term.name === "string" && term.name) ||
      pane?.name ||
      (typeof term.template === "string" && term.template) ||
      term.program?.name ||
      pane?.program?.name ||
      addr;
    result.push({
      address: addr,
      name: asciiName(label) || addr,
      parent: typeof term.parent === "string" ? term.parent : null,
      depth,
      status: normalizeWorkerStatus(
        (pane?.status ?? (typeof term.status === "string" ? term.status : null)) as string | null,
        term.state,
      ),
      programName: pane?.program?.name || term.program?.name || "shell",
      programIcon: pane?.program?.icon ?? term.program?.icon ?? null,
      programTint: Boolean(pane?.program?.tint ?? term.program?.tint ?? false),
      isAgent: Boolean(pane?.program?.agent ?? term.program?.agent ?? false),
      cwdShort: shortPath(pane?.cwd || (typeof term.cwd === "string" ? term.cwd : "")),
      paneId: pane?.pane ?? null,
      inActiveTab: pane?.tab === ctx.tabId,
      remoteMachine,
      previewLines: pane ? extractPreview(addr) : [],
      report: typeof term.report === "string" && term.report.trim() ? term.report.trim() : null,
    });
  };

  // 1) DFS all hc descendants of the coordinator (and of any terminal currently kept in the active tab)
  const roots: string[] = [];
  if (ctx.leadTerminal) roots.push(ctx.leadTerminal);
  for (const addr of tabTerminalSet) {
    if (!roots.includes(addr)) roots.push(addr);
  }

  const walk = (parentAddr: string, depth: number) => {
    const kids = childrenByParent.get(parentAddr) ?? [];
    for (const kid of kids) {
      pushWorker(kid, depth);
      if (kid.address) walk(kid.address, depth + 1);
    }
  };

  for (const root of roots) walk(root, 0);

  // 2) Also include sibling panes already kept in the active tab (other than lead & legacy footer)
  for (const addr of tabTerminalSet) {
    if (addr === ctx.leadTerminal || seen.has(addr)) continue;
    const term = liveByAddr.get(addr);
    if (term) pushWorker(term, 0);
  }

  return result;
}

export async function loadPoolConfig(pool: PoolId): Promise<PoolConfig | null> {
  const meta = POOLS[pool];
  const base = `${home()}/.config`;
  const candidates = [meta.configFile, ...(meta.fallbackConfigFile ? [meta.fallbackConfigFile] : [])];
  for (const file of candidates) {
    const path = `${base}/${file}`;
    const raw = await readTextFile(path);
    if (raw == null) continue;
    try {
      const parsed = JSON.parse(raw.replace(/^\uFEFF/, "")) as {
        proxy?: { port?: number; apiKey?: string };
        client?: { url?: string; token?: string };
      };
      const port = typeof parsed.proxy?.port === "number" && parsed.proxy.port > 0 ? parsed.proxy.port : meta.defaultPort;
      const apiKey = typeof parsed.proxy?.apiKey === "string" && parsed.proxy.apiKey.length > 0 ? parsed.proxy.apiKey : null;
      const remoteClient = Boolean(parsed.client?.url && parsed.client?.token);
      return { port, apiKey, remoteClient, configPath: path };
    } catch {
      return null;
    }
  }
  return null;
}

export async function fetchPoolStatus(cfg: PoolConfig): Promise<ProxyStatus | null> {
  const headers: Record<string, string> = { "x-teamcodex-status-identity": "1" };
  if (cfg.apiKey) headers["x-api-key"] = cfg.apiKey;
  try {
    const res = await fetch(`http://127.0.0.1:${cfg.port}/teamclaude/status`, {
      method: "GET",
      headers,
    });
    if (!res.ok) return null;
    const data = (await res.json()) as ProxyStatus;
    if (!data || !Array.isArray(data.accounts)) return null;
    return data;
  } catch {
    return null;
  }
}

export async function postPoolAction(
  cfg: PoolConfig,
  path: string,
  body: Record<string, unknown> | null,
): Promise<{ status: number; data: Record<string, unknown> | null }> {
  const headers: Record<string, string> = {};
  if (cfg.apiKey) headers["x-api-key"] = cfg.apiKey;
  if (body !== null) headers["content-type"] = "application/json";
  const res = await fetch(`http://127.0.0.1:${cfg.port}${path}`, {
    method: "POST",
    headers,
    body: body === null ? undefined : JSON.stringify(body),
  });
  let data: Record<string, unknown> | null = null;
  try {
    data = (await res.json()) as Record<string, unknown>;
  } catch {
    data = null;
  }
  return { status: res.status, data };
}

export type AccountVisualState = "off" | "error" | "wait" | "cool" | "limit" | "busy" | "back" | "ready";

function toMs(v: unknown): number | null {
  if (typeof v === "number" && Number.isFinite(v)) return v > 1e11 ? v : v * 1000;
  if (typeof v === "string" && v) {
    const n = Number(v);
    if (Number.isFinite(n)) return n > 1e11 ? n : n * 1000;
    const parsed = Date.parse(v);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

export function agy3pWindow(quota: AccountStatus["quota"]): { used: number | null; reset: number | null } {
  const group = quota?.agyGroups?.["3p"];
  if (!group) return { used: null, reset: null };
  let best: { used: number; reset: number | null } | null = null;
  for (const bucket of [group.fiveHour, group.weekly]) {
    if (bucket && typeof bucket.utilization === "number" && Number.isFinite(bucket.utilization)) {
      if (!best || bucket.utilization > best.used) {
        best = { used: bucket.utilization, reset: toMs(bucket.reset) };
      }
    }
  }
  return best ?? { used: null, reset: null };
}

export function claudeFableWindow(quota: AccountStatus["quota"]): { used: number | null; reset: number | null } {
  if (!quota) return { used: null, reset: null };
  if (typeof quota.unified7dFable === "number" && Number.isFinite(quota.unified7dFable)) {
    return { used: quota.unified7dFable, reset: toMs(quota.unified7dFableReset) };
  }
  const weekly = quota.modelWeekly?.["7d_oi"];
  if (weekly && typeof weekly.utilization === "number" && Number.isFinite(weekly.utilization)) {
    return { used: weekly.utilization, reset: toMs(weekly.reset) };
  }
  if (typeof quota.unified7dSonnet === "number" && Number.isFinite(quota.unified7dSonnet)) {
    return { used: quota.unified7dSonnet, reset: toMs(quota.unified7dSonnetReset) };
  }
  return { used: null, reset: null };
}

export function accountVisualState(account: AccountStatus, nowMs: number): AccountVisualState {
  if (account.enabled === false) return "off";
  if (account.status === "error") return "error";
  const rl = toMs(account.rateLimitedUntil);
  if (rl !== null && rl > nowMs) return "wait";
  if (account.capacityCooling && typeof account.capacityCooling === "object") {
    if (Object.values(account.capacityCooling).some((until) => (toMs(until) ?? 0) > nowMs)) return "cool";
  }
  if (typeof account.inflight === "number" && account.inflight > 0) return "busy";
  if (account.usable === false) return "limit";
  if (account.capacityRecovered && typeof account.capacityRecovered === "object") {
    if (
      Object.values(account.capacityRecovered).some((at) => {
        const ts = toMs(at);
        return ts !== null && nowMs - 600_000 <= ts && ts <= nowMs;
      })
    ) {
      return "back";
    }
  }
  return "ready";
}

export function isCurrentAccount(account: AccountStatus, status: ProxyStatus): boolean {
  if (status.currentAccountUuid && account.accountUuid) {
    return account.accountUuid === status.currentAccountUuid;
  }
  return Boolean(status.currentAccount && account.name === status.currentAccount);
}

export function isManualAccount(account: AccountStatus, status: ProxyStatus): boolean {
  return Boolean(status.manualAccount?.name && account.name === status.manualAccount.name);
}

function displayBucket(account: AccountStatus): number {
  if (account.enabled === false) return 2;
  if (account.usable === false || account.status === "error") return 1;
  return 0;
}

export function displayOrder(accounts: AccountStatus[]): OrderedAccount[] {
  const indexed = accounts.map((account, i) => ({ account, configIndex: i + 1 }));
  const hasOrder = accounts.some((a) => typeof a.order === "number");
  return [...indexed].sort((a, b) => {
    const ba = displayBucket(a.account);
    const bb = displayBucket(b.account);
    if (ba !== bb) return ba - bb;
    if (!hasOrder) return a.configIndex - b.configIndex;
    const oa = typeof a.account.order === "number" ? a.account.order : 9999;
    const ob = typeof b.account.order === "number" ? b.account.order : 9999;
    return oa - ob || a.configIndex - b.configIndex;
  });
}

export function untilShort(epochMs: number | null | undefined, nowMs: number): string {
  if (typeof epochMs !== "number" || !Number.isFinite(epochMs)) return "";
  const diff = Math.max(0, epochMs - nowMs);
  if (diff < 60_000) return "<1m";
  const mins = Math.floor(diff / 60_000);
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  const remMins = mins % 60;
  if (hrs < 24) return remMins > 0 ? `${hrs}h${remMins}m` : `${hrs}h`;
  const days = Math.floor(hrs / 24);
  const remHrs = hrs % 24;
  return remHrs > 0 ? `${days}d${remHrs}h` : `${days}d`;
}

export function unusableReason(account: AccountStatus, status: ProxyStatus, nowMs: number): string {
  const st = accountVisualState(account, nowMs);
  if (st === "off") return "꺼진 계정 — 먼저 켜세요";
  if (st === "error") return `오류 상태(${asciiName(account.errorReason || account.status || "error")})`;
  if (st === "wait") {
    const left = untilShort(account.rateLimitedUntil, nowMs);
    return `잠시 막힘${left ? ` — ${left} 뒤 풀림` : ""}`;
  }
  if (st === "cool") return "모델 용량 대기 중";
  if (account.usable !== false) return "";
  const q = account.quota ?? {};
  const threshold = typeof status.switchThreshold === "number" ? status.switchThreshold : 0.99;
  const windows: [number, number | null | undefined][] = [];
  if (typeof q.unified5h === "number" && q.unified5h >= threshold) windows.push([q.unified5h, q.unified5hReset]);
  if (typeof q.unified7d === "number" && q.unified7d >= threshold) windows.push([q.unified7d, q.unified7dReset]);
  windows.sort((a, b) => b[0] - a[0]);
  if (!windows.length) return "지금 고를 수 없음";
  const [used, reset] = windows[0];
  const left = untilShort(reset, nowMs);
  return `한도(${Math.round(used * 100)}%)${left ? ` — 리셋 ${left} 뒤` : ""}`;
}

export function fleetAverages(accounts: AccountStatus[]): {
  avg5h: number | null;
  avg7d: number | null;
  avg3p: number | null;
  avgFable: number | null;
  soon5h: number | null;
  soon7d: number | null;
  soonFable: number | null;
} {
  const enabled = accounts.filter((a) => a.enabled !== false);
  const list = enabled.length ? enabled : accounts;
  const vals5h: number[] = [];
  const vals7d: number[] = [];
  const vals3p: number[] = [];
  const valsFable: number[] = [];
  let soon5h: number | null = null;
  let soon7d: number | null = null;
  let soonFable: number | null = null;

  for (const a of list) {
    const q = a.quota;
    if (!q) continue;
    if (typeof q.unified5h === "number") vals5h.push(q.unified5h);
    if (typeof q.unified7d === "number") vals7d.push(q.unified7d);
    const p3 = agy3pWindow(q).used;
    if (typeof p3 === "number") vals3p.push(p3);
    const fable = claudeFableWindow(q);
    if (typeof fable.used === "number") {
      valsFable.push(fable.used);
      if (typeof fable.reset === "number" && (soonFable === null || fable.reset < soonFable)) {
        soonFable = fable.reset;
      }
    }
    if (typeof q.unified5hReset === "number" && (soon5h === null || q.unified5hReset < soon5h)) {
      soon5h = q.unified5hReset;
    }
    if (typeof q.unified7dReset === "number" && (soon7d === null || q.unified7dReset < soon7d)) {
      soon7d = q.unified7dReset;
    }
  }

  const avg = (arr: number[]) => (arr.length ? arr.reduce((s, v) => s + v, 0) / arr.length : null);
  return {
    avg5h: avg(vals5h),
    avg7d: avg(vals7d),
    avg3p: avg(vals3p),
    avgFable: avg(valsFable),
    soon5h,
    soon7d,
    soonFable,
  };
}
