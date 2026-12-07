// src/hud.ts
import { View, div, svg } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, layout, run, setShared, shared, window } from "herdr";

// src/theme.ts
import { theme } from "herdr";
function palette() {
  return theme();
}
function alpha(hex, aa) {
  return `${hex}${aa}`;
}

// src/pools.ts
import { focused, hc, home, panes, readTextFile, spaces, terminalRows, terminals } from "herdr";
var POOLS = {
  claude: {
    id: "claude",
    title: "TeamClaude",
    command: "teamclaude",
    configFile: "teamclaude.json",
    defaultPort: 3456,
    icon: "icons/claude.svg"
  },
  codex: {
    id: "codex",
    title: "TeamCodex",
    command: "teamcodex",
    configFile: "teamcodex.json",
    defaultPort: 3457,
    icon: "icons/codex.svg"
  },
  agy: {
    id: "agy",
    title: "TeamAgy",
    command: "teamagy",
    configFile: "teamagy.json",
    defaultPort: 3458,
    icon: "icons/antigravity.svg",
    hasThirdGroup: true
  },
  grok: {
    id: "grok",
    title: "TeamGrok",
    command: "teamgrok",
    configFile: "teamgrok.json",
    defaultPort: 3459,
    icon: "icons/grok.svg"
  },
  cursor: {
    id: "cursor",
    title: "TeamBuild",
    command: "teambuild",
    configFile: "teambuild.json",
    fallbackConfigFile: "teamcursor.json",
    defaultPort: 3460,
    icon: "icons/cursor.svg"
  }
};
function asciiName(raw) {
  if (!raw) return "";
  let out = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code >= 32 && code <= 126) out += raw[i];
    else if (code >= 44032 && code <= 55203) out += raw[i];
    else if (code >= 12593 && code <= 12686) out += raw[i];
    else out += "?";
  }
  return out;
}
function displayAccountName(raw) {
  const clean = asciiName(raw).trim();
  if (!clean) return "";
  const match = /\[([^\[\]]+)\]/.exec(clean);
  if (match) {
    const inner = match[1].trim();
    if (inner) return `[${inner}]`;
  }
  return clean;
}
function isLegacyFooterTerminal(term) {
  if (!term) return false;
  const cmd = typeof term.command === "string" ? term.command : "";
  const argv = Array.isArray(term.argv) ? term.argv.join(" ") : "";
  const joined = `${cmd} ${argv}`;
  return joined.includes("hud/footer.js") || joined.includes("teamproxy-footer-");
}
function matchPoolText(text) {
  const s = text.toLowerCase();
  if (!s) return null;
  if (/(^|[\s/\\])(teamclaude|claude-code|claude)(\b|$)/.test(s)) return "claude";
  if (/(^|[\s/\\])(teamcodex|codex)(\b|$)/.test(s)) return "codex";
  if (/(^|[\s/\\])(teamagy|antigravity|agy)(\b|$)/.test(s)) return "agy";
  if (/(^|[\s/\\])(teamgrok|grok)(\b|$)/.test(s)) return "grok";
  if (/(^|[\s/\\])(teambuild|teamcursor|cursor-agent|cursor)(\b|$)/.test(s)) return "cursor";
  return null;
}
function parsePoolFromLauncherArgv(argv) {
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
async function probeTerminalPoolViaHc(address) {
  try {
    const res = await hc(["get", "--json", address]);
    if (res.code !== 0 || !res.stdout) return null;
    const info = JSON.parse(res.stdout);
    const labeled = info.labels?.["teamproxy.pool"];
    if (labeled && labeled in POOLS) return labeled;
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
function inferPoolFromPaneAndTerminal(pane, term, probedPool) {
  if (isLegacyFooterTerminal(term)) return null;
  const labeled = term?.labels?.["teamproxy.pool"];
  if (labeled && labeled in POOLS) return labeled;
  if (pane?.program?.shell && !pane.program.agent) return null;
  if (term?.program?.shell && !term.program.agent) return null;
  const fg = term?.foreground;
  if (fg?.name && /^(zsh|bash|sh|fish|dash|ksh|pwsh|cmd\.exe)$/i.test(fg.name) && !pane?.status && !term?.status) {
    return null;
  }
  if (Array.isArray(fg?.argv) && fg.argv.length > 0) {
    const fromFg = parsePoolFromLauncherArgv(fg.argv);
    if (fromFg) return fromFg;
  }
  if (probedPool) return probedPool;
  const candidates = [];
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
function detectActiveTabContext(probedPools) {
  const f = focused();
  const activeSpace = spaces().find((s) => s.active) ?? (f ? spaces().find((s) => s.id === f.space) : void 0);
  if (!activeSpace) return null;
  const activeTab = activeSpace.tabs.find((t) => t.active) ?? (f ? activeSpace.tabs.find((t) => t.id === f.tab) : void 0);
  if (!activeTab) return null;
  const allPanes = panes().filter((p) => p.tab === activeTab.id && p.terminal);
  const termList = terminals();
  const byAddr = /* @__PURE__ */ new Map();
  for (const t of termList) {
    if (typeof t.address === "string") byAddr.set(t.address, t);
  }
  let legacyFooterPane = null;
  const nonFooterPanes = [];
  for (const p of allPanes) {
    const term = p.terminal ? byAddr.get(p.terminal) : void 0;
    if (isLegacyFooterTerminal(term)) {
      legacyFooterPane = p.pane;
    } else {
      nonFooterPanes.push(p);
    }
  }
  let lead;
  let leadPool = null;
  const scored = nonFooterPanes.map((p, idx) => {
    const term = p.terminal ? byAddr.get(p.terminal) : void 0;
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
  const leadTerm = lead?.terminal ? byAddr.get(lead.terminal) : void 0;
  const isCoordinator = Boolean(lead && leadPool && !leadTerm?.parent && activeSpace.machine === null);
  return {
    spaceId: activeSpace.id,
    tabId: activeTab.id,
    machine: activeSpace.machine,
    pool: activeSpace.machine === null ? leadPool : null,
    leadTerminal: lead?.terminal ?? null,
    leadPane: lead?.pane ?? null,
    isCoordinator,
    legacyFooterPane
  };
}
function normalizeWorkerStatus(raw, state) {
  if (raw === "blocked") return "blocked";
  if (raw === "working") return "working";
  if (raw === "done") return "done";
  if (raw === "idle") return "idle";
  if (raw === "error") return "error";
  if (state === "live") return "running";
  return "idle";
}
function shortPath(cwd) {
  if (!cwd) return "";
  const cleaned = cwd.replace(/[\\/]+$/, "");
  const parts = cleaned.split(/[\\/]/);
  return parts.length >= 2 ? `${parts[parts.length - 2]}/${parts[parts.length - 1]}` : cleaned;
}
function extractPreview(address) {
  try {
    const snap = terminalRows(address, 0, 128);
    if (!snap || !snap.rows.length) return [];
    const rows = snap.total > 128 ? terminalRows(address, Math.max(0, snap.total - 24), 24)?.rows ?? snap.rows : snap.rows;
    const lines = [];
    for (let i = rows.length - 1; i >= 0 && lines.length < 3; i--) {
      const text = rows[i].cells.map((c) => c.text).join("").replace(/\s+/g, " ").trim();
      if (!text) continue;
      if (/^([?❯>%$]|esc to cancel|auto ·)/.test(text)) continue;
      lines.unshift(text.length > 72 ? `${text.slice(0, 71)}\u2026` : text);
    }
    return lines;
  } catch {
    return [];
  }
}
function collectTabWorkers(ctx) {
  if (!ctx) return [];
  const termList = terminals();
  const allPanes = panes();
  const paneByTerminal = /* @__PURE__ */ new Map();
  const tabTerminalSet = /* @__PURE__ */ new Set();
  for (const p of allPanes) {
    if (p.terminal) paneByTerminal.set(p.terminal, p);
    if (p.tab === ctx.tabId && p.terminal && p.pane !== ctx.legacyFooterPane) {
      tabTerminalSet.add(p.terminal);
    }
  }
  const liveByAddr = /* @__PURE__ */ new Map();
  const childrenByParent = /* @__PURE__ */ new Map();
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
  const seen = /* @__PURE__ */ new Set();
  const result = [];
  const pushWorker = (term, depth) => {
    const addr = term.address;
    if (!addr || seen.has(addr) || addr === ctx.leadTerminal) return;
    seen.add(addr);
    const pane = paneByTerminal.get(addr);
    const slash = addr.indexOf("/");
    const remoteMachine = slash > 0 ? addr.slice(0, slash) : null;
    const label = typeof term.name === "string" && term.name || pane?.name || typeof term.template === "string" && term.template || term.program?.name || pane?.program?.name || addr;
    result.push({
      address: addr,
      name: asciiName(label) || addr,
      parent: typeof term.parent === "string" ? term.parent : null,
      depth,
      status: normalizeWorkerStatus(
        pane?.status ?? (typeof term.status === "string" ? term.status : null),
        term.state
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
      report: typeof term.report === "string" && term.report.trim() ? term.report.trim() : null
    });
  };
  const roots = [];
  if (ctx.leadTerminal) roots.push(ctx.leadTerminal);
  for (const addr of tabTerminalSet) {
    if (!roots.includes(addr)) roots.push(addr);
  }
  const walk = (parentAddr, depth) => {
    const kids = childrenByParent.get(parentAddr) ?? [];
    for (const kid of kids) {
      pushWorker(kid, depth);
      if (kid.address) walk(kid.address, depth + 1);
    }
  };
  for (const root of roots) walk(root, 0);
  for (const addr of tabTerminalSet) {
    if (addr === ctx.leadTerminal || seen.has(addr)) continue;
    const term = liveByAddr.get(addr);
    if (term) pushWorker(term, 0);
  }
  return result;
}
async function loadPoolConfig(pool) {
  const meta = POOLS[pool];
  const base = `${home()}/.config`;
  const candidates = [meta.configFile, ...meta.fallbackConfigFile ? [meta.fallbackConfigFile] : []];
  for (const file of candidates) {
    const path = `${base}/${file}`;
    const raw = await readTextFile(path);
    if (raw == null) continue;
    try {
      const parsed = JSON.parse(raw.replace(/^\uFEFF/, ""));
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
async function fetchPoolStatus(cfg) {
  const headers = { "x-teamcodex-status-identity": "1" };
  if (cfg.apiKey) headers["x-api-key"] = cfg.apiKey;
  try {
    const res = await fetch(`http://127.0.0.1:${cfg.port}/teamclaude/status`, {
      method: "GET",
      headers
    });
    if (!res.ok) return null;
    const data = await res.json();
    if (!data || !Array.isArray(data.accounts)) return null;
    return data;
  } catch {
    return null;
  }
}
async function postPoolAction(cfg, path, body) {
  const headers = {};
  if (cfg.apiKey) headers["x-api-key"] = cfg.apiKey;
  if (body !== null) headers["content-type"] = "application/json";
  const res = await fetch(`http://127.0.0.1:${cfg.port}${path}`, {
    method: "POST",
    headers,
    body: body === null ? void 0 : JSON.stringify(body)
  });
  let data = null;
  try {
    data = await res.json();
  } catch {
    data = null;
  }
  return { status: res.status, data };
}
function toMs(v) {
  if (typeof v === "number" && Number.isFinite(v)) return v > 1e11 ? v : v * 1e3;
  if (typeof v === "string" && v) {
    const n = Number(v);
    if (Number.isFinite(n)) return n > 1e11 ? n : n * 1e3;
    const parsed = Date.parse(v);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}
function agy3pWindow(quota) {
  const group = quota?.agyGroups?.["3p"];
  if (!group) return { used: null, reset: null };
  let best = null;
  for (const bucket of [group.fiveHour, group.weekly]) {
    if (bucket && typeof bucket.utilization === "number" && Number.isFinite(bucket.utilization)) {
      if (!best || bucket.utilization > best.used) {
        best = { used: bucket.utilization, reset: toMs(bucket.reset) };
      }
    }
  }
  return best ?? { used: null, reset: null };
}
function claudeFableWindow(quota) {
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
function accountVisualState(account, nowMs) {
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
    if (Object.values(account.capacityRecovered).some((at) => {
      const ts = toMs(at);
      return ts !== null && nowMs - 6e5 <= ts && ts <= nowMs;
    })) {
      return "back";
    }
  }
  return "ready";
}
function isCurrentAccount(account, status) {
  if (status.currentAccountUuid && account.accountUuid) {
    return account.accountUuid === status.currentAccountUuid;
  }
  return Boolean(status.currentAccount && account.name === status.currentAccount);
}
function isManualAccount(account, status) {
  return Boolean(status.manualAccount?.name && account.name === status.manualAccount.name);
}
function displayBucket(account) {
  if (account.enabled === false) return 2;
  if (account.usable === false || account.status === "error") return 1;
  return 0;
}
function displayOrder(accounts) {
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
function untilShort(epochMs, nowMs) {
  if (typeof epochMs !== "number" || !Number.isFinite(epochMs)) return "";
  const diff = Math.max(0, epochMs - nowMs);
  if (diff < 6e4) return "<1m";
  const mins = Math.floor(diff / 6e4);
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  const remMins = mins % 60;
  if (hrs < 24) return remMins > 0 ? `${hrs}h${remMins}m` : `${hrs}h`;
  const days = Math.floor(hrs / 24);
  const remHrs = hrs % 24;
  return remHrs > 0 ? `${days}d${remHrs}h` : `${days}d`;
}
function unusableReason(account, status, nowMs) {
  const st = accountVisualState(account, nowMs);
  if (st === "off") return "\uAEBC\uC9C4 \uACC4\uC815 \u2014 \uBA3C\uC800 \uCF1C\uC138\uC694";
  if (st === "error") return `\uC624\uB958 \uC0C1\uD0DC(${asciiName(account.errorReason || account.status || "error")})`;
  if (st === "wait") {
    const left2 = untilShort(account.rateLimitedUntil, nowMs);
    return `\uC7A0\uC2DC \uB9C9\uD798${left2 ? ` \u2014 ${left2} \uB4A4 \uD480\uB9BC` : ""}`;
  }
  if (st === "cool") return "\uBAA8\uB378 \uC6A9\uB7C9 \uB300\uAE30 \uC911";
  if (account.usable !== false) return "";
  const q = account.quota ?? {};
  const threshold = typeof status.switchThreshold === "number" ? status.switchThreshold : 0.99;
  const windows = [];
  if (typeof q.unified5h === "number" && q.unified5h >= threshold) windows.push([q.unified5h, q.unified5hReset]);
  if (typeof q.unified7d === "number" && q.unified7d >= threshold) windows.push([q.unified7d, q.unified7dReset]);
  windows.sort((a, b) => b[0] - a[0]);
  if (!windows.length) return "\uC9C0\uAE08 \uACE0\uB97C \uC218 \uC5C6\uC74C";
  const [used, reset] = windows[0];
  const left = untilShort(reset, nowMs);
  return `\uD55C\uB3C4(${Math.round(used * 100)}%)${left ? ` \u2014 \uB9AC\uC14B ${left} \uB4A4` : ""}`;
}
function fleetAverages(accounts) {
  const enabled = accounts.filter((a) => a.enabled !== false);
  const list = enabled.length ? enabled : accounts;
  const vals5h = [];
  const vals7d = [];
  const vals3p = [];
  const valsFable = [];
  let soon5h = null;
  let soon7d = null;
  let soonFable = null;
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
  const avg = (arr) => arr.length ? arr.reduce((s, v) => s + v, 0) / arr.length : null;
  return {
    avg5h: avg(vals5h),
    avg7d: avg(vals7d),
    avg3p: avg(vals3p),
    avgFable: avg(valsFable),
    soon5h,
    soon7d,
    soonFable
  };
}

// src/hud.ts
var HUD_NODE_ID = "teamproxy-hud";
var WORKERS_NODE_ID = "workers-panel";
var MIN_HUD_PX = 96;
var MAX_HUD_PX = 248;
var WATCH_MS = 500;
var POLL_MS = 2e3;
var RESULT_MS = 1e4;
var CONFIRM_MS = 1e4;
function findLayoutNode(node, id) {
  if (!node || typeof node !== "object") return null;
  const n = node;
  if (n.id === id) return n;
  if (Array.isArray(n.children)) {
    for (const child of n.children) {
      const hit = findLayoutNode(child, id);
      if (hit) return hit;
    }
  }
  return null;
}
function pctColor(used, t) {
  if (typeof used !== "number" || !Number.isFinite(used)) return t.dim;
  if (used >= 0.9) return t.ansi1 ?? t.blocked;
  if (used >= 0.7) return t.ansi3 ?? t.working;
  return t.ansi2 ?? t.done;
}
function renderBar(label, used, resetMs, nowMs, t, barWidth = 46) {
  const hasVal = typeof used === "number" && Number.isFinite(used);
  const clamped = hasVal ? Math.max(0, Math.min(1, used)) : 0;
  const pct = hasVal ? `${Math.round(clamped * 100)}%` : "--";
  const left = resetMs ? untilShort(resetMs, nowMs) : "";
  const fillColor = pctColor(used, t);
  const fillPx = Math.round(barWidth * clamped);
  return h_flex().flex_none().items_center().gap(5).child(div().text_size(11).text_color(t.dim).child(label)).child(
    div().w(barWidth).h(7).flex_none().rounded(3).bg(t.border).overflow_hidden().when(hasVal && fillPx > 0, (el) => el.child(div().w(fillPx).h(7).rounded(3).bg(fillColor)))
  ).child(div().w(30).text_right().text_size(11).text_color(hasVal ? t.foreground : t.dim).child(pct)).when(Boolean(left), (el) => el.child(div().w(44).text_size(10.5).text_color(t.dim).truncate().child(left)));
}
function targetHeightPx(status) {
  const count = status?.accounts?.length ?? 0;
  const headerPx = 28;
  const fleetPx = count > 1 ? 22 : 0;
  const rowsPx = Math.max(1, Math.min(count, 6)) * 24 + 4;
  const footerPx = 22;
  const padPx = 10;
  return Math.max(MIN_HUD_PX, Math.min(MAX_HUD_PX, headerPx + fleetPx + rowsPx + footerPx + padPx));
}
var TeamProxyHud = class extends View {
  pool = null;
  config = null;
  status = null;
  failure = null;
  busy = false;
  notice = null;
  confirmDisable = null;
  refreshing = false;
  lastVisible = null;
  lastPx = null;
  lastPoolChecked = null;
  lastTabChecked = null;
  lastWorkersVisible = null;
  lastFetchAt = 0;
  pausedForHiddenWindow = false;
  closedLegacyPanes = /* @__PURE__ */ new Set();
  probedPools = /* @__PURE__ */ new Map();
  probingTerminals = /* @__PURE__ */ new Set();
  init(_props, cx) {
    if (checking()) return;
    this.tickContext(cx, true);
    cx.timer.every(WATCH_MS, (timerCx) => {
      if (window()?.visible === false) {
        this.pausedForHiddenWindow = true;
        return;
      }
      this.pausedForHiddenWindow = false;
      const due = Date.now() - this.lastFetchAt >= POLL_MS;
      this.tickContext(timerCx, due);
    });
  }
  syncWorkersPanel(ctx) {
    if (checking()) return;
    const node = findLayoutNode(layout(), WORKERS_NODE_ID);
    if (!node) return;
    const pinned = shared("teamproxy.workersPinned") === true;
    const dismissedTab = shared("teamproxy.workersDismissedTab");
    const workers = collectTabWorkers(ctx);
    const shouldShow = pinned || Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId;
    const currentlyHidden = Boolean(node.hidden);
    if (shouldShow && (currentlyHidden || this.lastWorkersVisible !== true)) {
      this.lastWorkersVisible = true;
      run("layout.show", { id: WORKERS_NODE_ID });
    } else if (!shouldShow && (!currentlyHidden || this.lastWorkersVisible !== false)) {
      this.lastWorkersVisible = false;
      run("layout.hide", { id: WORKERS_NODE_ID });
    }
  }
  tickContext(cx, forceFetch) {
    const ctx = detectActiveTabContext(this.probedPools);
    const tabChanged = (ctx?.tabId ?? null) !== this.lastTabChecked;
    this.lastTabChecked = ctx?.tabId ?? null;
    this.syncWorkersPanel(ctx);
    if (ctx?.isCoordinator && ctx.legacyFooterPane && !this.closedLegacyPanes.has(ctx.legacyFooterPane)) {
      this.closedLegacyPanes.add(ctx.legacyFooterPane);
      run("pane.close", { pane: ctx.legacyFooterPane });
    }
    if (ctx && ctx.machine === null && !ctx.pool && ctx.leadTerminal && !this.probingTerminals.has(ctx.leadTerminal)) {
      const addr = ctx.leadTerminal;
      this.probingTerminals.add(addr);
      cx.spawn(async (spawnCx) => {
        try {
          const found = await probeTerminalPoolViaHc(addr);
          const prev = this.probedPools.get(addr) ?? null;
          this.probedPools.set(addr, found);
          if (found && found !== prev) {
            this.scheduleRefresh(spawnCx, found);
          }
        } finally {
          spawnCx.timer.after(2e3, () => {
            this.probingTerminals.delete(addr);
          });
        }
      });
    }
    const pool = ctx?.isCoordinator ? ctx.pool : null;
    if (!pool) {
      this.pool = null;
      this.config = null;
      this.status = null;
      this.failure = null;
      this.lastPoolChecked = null;
      this.syncLayoutVisibility(false, MIN_HUD_PX);
      return;
    }
    if (forceFetch || tabChanged || pool !== this.lastPoolChecked) {
      this.scheduleRefresh(cx, pool);
    }
  }
  scheduleRefresh(cx, pool) {
    if (this.refreshing) return;
    this.refreshing = true;
    this.lastFetchAt = Date.now();
    cx.spawn(async (spawnCx) => {
      try {
        const changed = this.pool !== pool;
        this.pool = pool;
        this.lastPoolChecked = pool;
        if (changed) {
          this.confirmDisable = null;
          this.notice = null;
        }
        const cfg = await loadPoolConfig(pool);
        this.config = cfg;
        if (!cfg) {
          this.status = null;
          this.failure = "config";
          this.syncLayoutVisibility(false, MIN_HUD_PX);
          spawnCx.notify();
          return;
        }
        if (cfg.remoteClient) {
          this.status = null;
          this.failure = null;
          this.syncLayoutVisibility(false, MIN_HUD_PX);
          spawnCx.notify();
          return;
        }
        const data = await fetchPoolStatus(cfg);
        if (!data) {
          this.status = null;
          this.failure = "down";
          this.syncLayoutVisibility(true, MIN_HUD_PX);
        } else {
          this.status = data;
          this.failure = null;
          this.syncLayoutVisibility(true, targetHeightPx(data));
        }
        spawnCx.notify();
      } finally {
        this.refreshing = false;
      }
    });
  }
  syncLayoutVisibility(shouldShow, desiredPx) {
    if (checking()) return;
    const node = findLayoutNode(layout(), HUD_NODE_ID);
    if (!node) return;
    const clampedPx = Math.max(MIN_HUD_PX, Math.min(MAX_HUD_PX, Math.round(desiredPx)));
    const currentlyHidden = Boolean(node.hidden);
    if (shouldShow) {
      if (currentlyHidden || this.lastVisible !== true) {
        this.lastVisible = true;
        run("layout.show", { id: HUD_NODE_ID });
      }
      const currentPx = node.size?.px;
      if (this.lastPx !== clampedPx || typeof currentPx === "number" && (currentPx > MAX_HUD_PX || Math.abs(currentPx - clampedPx) >= 6)) {
        this.lastPx = clampedPx;
        run("layout.resize", { id: HUD_NODE_ID, px: clampedPx });
      }
    } else if (!currentlyHidden || this.lastVisible !== false) {
      this.lastVisible = false;
      run("layout.hide", { id: HUD_NODE_ID });
    }
  }
  say(ok, text) {
    this.notice = { ok, text: `${ok ? "\u2713" : "\u2717"} ${text}`, until: Date.now() + RESULT_MS };
  }
  runAccountAction(action, account, cx) {
    if (this.busy || !this.pool || !this.config || !this.status) return;
    const nowMs = Date.now();
    const shown = displayAccountName(account.name);
    if (action === "disable") {
      if (!this.confirmDisable || this.confirmDisable.name !== account.name || nowMs >= this.confirmDisable.until) {
        this.confirmDisable = { name: account.name, until: nowMs + CONFIRM_MS };
        this.say(false, `\uD55C \uBC88 \uB354 \uD074\uB9AD\uD558\uBA74 ${shown} \uB054`);
        cx.notify();
        return;
      }
      this.confirmDisable = null;
    } else {
      this.confirmDisable = null;
    }
    const st = accountVisualState(account, nowMs);
    if (action === "use" && (st === "off" || st === "error" || st === "wait" || st === "cool")) {
      this.say(false, `${shown}: \uC9C0\uAE08 \uBABB \uC500 \u2014 ${unusableReason(account, this.status, nowMs)}`);
      cx.notify();
      return;
    }
    const cfg = this.config;
    const targetName = account.name;
    this.busy = true;
    cx.notify();
    cx.spawn(async (spawnCx) => {
      try {
        const fresh = await fetchPoolStatus(cfg);
        if (!fresh) {
          this.say(false, "\uD504\uB85D\uC2DC\uC5D0 \uB2FF\uC9C0 \uBABB\uD568");
          spawnCx.notify();
          return;
        }
        this.status = fresh;
        const idx = fresh.accounts.findIndex((a) => a.name === targetName);
        if (idx < 0) {
          this.say(false, "\uACC4\uC815 \uBAA9\uB85D\uC774 \uBC14\uB00C\uC5C8\uC2B5\uB2C8\uB2E4 \u2014 \uB2E4\uC2DC \uACE0\uB974\uC138\uC694");
          spawnCx.notify();
          return;
        }
        const was = fresh.accounts.find((a) => isCurrentAccount(a, fresh))?.name;
        const res = await postPoolAction(cfg, `/teamproxy/accounts/${idx + 1}/${action}`, { name: targetName });
        if (res.status >= 200 && res.status < 300) {
          if (action === "use") {
            const tail = was && was !== targetName ? ` (\uCC98\uB9AC \uC911\uC778 \uC694\uCCAD\uC740 ${displayAccountName(was)}\uC5D0\uC11C \uB05D\uB0A8)` : "";
            this.say(true, `\uC774 \uACC4\uC815 \uC4F0\uAE30: ${shown} \u2014 \uB2E4\uC74C \uC694\uCCAD\uBD80\uD130 ${shown}${tail}`);
          } else {
            this.say(true, `${action === "enable" ? "\uCF2C" : "\uB054"}: ${shown}`);
          }
        } else if (res.status === 409) {
          const err = res.data?.error;
          const errType = typeof err === "string" ? err : err?.type;
          if (errType === "account_unusable") {
            const after = await fetchPoolStatus(cfg);
            if (after) this.status = after;
            const measured = after?.accounts.find((a) => a.name === targetName);
            const reason = String(res.data?.reason ?? "");
            const why = measured && after && unusableReason(measured, after, Date.now()) || (reason === "limit" ? "\uD55C\uB3C4" : asciiName(reason) || "\uC9C0\uAE08 \uBABB \uC500");
            this.say(false, `${shown}: \uC9C0\uAE08 \uBABB \uC500 \u2014 ${why}${reason === "limit" ? " (\uBC29\uAE08 \uB2E4\uC2DC \uC7C0\uC74C)" : ""}`);
          } else if (errType === "account_changed") {
            this.say(false, "\uACC4\uC815 \uBAA9\uB85D\uC774 \uBC14\uB00C\uC5C8\uC2B5\uB2C8\uB2E4 \u2014 \uB2E4\uC2DC \uACE0\uB974\uC138\uC694");
          } else {
            this.say(false, `\uC2E4\uD328 (HTTP ${res.status})`);
          }
        } else if (res.status === 401) {
          this.say(false, "\uD504\uB85D\uC2DC \uD0A4\uAC00 \uB9DE\uC9C0 \uC54A\uC74C");
        } else {
          this.say(false, `\uC2E4\uD328 (HTTP ${res.status})`);
        }
        const updated = await fetchPoolStatus(cfg);
        if (updated) {
          this.status = updated;
          this.syncLayoutVisibility(true, targetHeightPx(updated));
        }
      } catch {
        this.say(false, "\uD504\uB85D\uC2DC\uC5D0 \uB2FF\uC9C0 \uBABB\uD568");
      } finally {
        this.busy = false;
        spawnCx.notify();
      }
    });
  }
  runPoolCommand(kind, cx) {
    if (this.busy || !this.config) return;
    const cfg = this.config;
    this.confirmDisable = null;
    this.busy = true;
    if (kind === "reload") this.say(true, "\uB2E4\uC2DC \uC7AC\uB294 \uC911\u2026");
    cx.notify();
    cx.spawn(async (spawnCx) => {
      try {
        const endpoint = kind === "auto" ? "/teamproxy/use/auto" : "/teamproxy/reload";
        const res = await postPoolAction(cfg, endpoint, null);
        if (res.status >= 200 && res.status < 300) {
          const d = res.data ?? {};
          if (kind === "auto") {
            const released = typeof d.released === "string" ? d.released : null;
            const current = typeof d.current === "string" ? d.current : null;
            if (!released) {
              this.say(true, `\uC774\uBBF8 \uC790\uB3D9 \uC21C\uC11C\uC785\uB2C8\uB2E4${current ? ` (\uC9C0\uAE08 ${displayAccountName(current)})` : ""}`);
            } else {
              this.say(true, `\uC790\uB3D9\uC73C\uB85C: ${displayAccountName(released)} \uC218\uB3D9 \uD480\uB9BC${current ? ` \u2014 \uC9C0\uAE08 ${displayAccountName(current)}` : ""}`);
            }
          } else {
            const m = typeof d.measured === "number" ? d.measured : null;
            const tot = typeof d.targets === "number" ? d.targets : null;
            this.say(true, `\uB2E4\uC2DC \uC7C0\uC74C${m !== null && tot !== null ? ` (${m}/${tot}\uAC1C \uACC4\uC815)` : ""}`);
          }
        } else if (res.status === 409) {
          this.say(false, "\uC544\uC9C1 \uD504\uB85D\uC2DC\uB97C \uC9C0\uB09C \uC694\uCCAD\uC774 \uC5C6\uC5B4 \uB2E4\uC2DC \uC7B4 \uC218 \uC5C6\uC74C");
        } else if (res.status === 401) {
          this.say(false, "\uD504\uB85D\uC2DC \uD0A4\uAC00 \uB9DE\uC9C0 \uC54A\uC74C");
        } else {
          this.say(false, `\uC2E4\uD328 (HTTP ${res.status})`);
        }
        const updated = await fetchPoolStatus(cfg);
        if (updated) {
          this.status = updated;
          this.syncLayoutVisibility(true, targetHeightPx(updated));
        }
      } catch {
        this.say(false, "\uD504\uB85D\uC2DC\uC5D0 \uB2FF\uC9C0 \uBABB\uD568");
      } finally {
        this.busy = false;
        spawnCx.notify();
      }
    });
  }
  pillButton(id, label, t, onClick, active = false) {
    return h_flex().id(id).h(20).px(7).flex_none().items_center().rounded(5).bg(active ? alpha(t.accent, "28") : t.hover).text_size(11).text_color(active ? t.accent : t.foreground).hover((s) => s.bg(t.selected)).cursor_pointer().on_mouse_down("left", (_e, cx) => cx.stop_propagation()).on_click((_e, cx) => onClick(cx)).child(label);
  }
  renderAccountRow(account, configIndex, status, pool, nowMs, t) {
    const cur = isCurrentAccount(account, status);
    const manual = isManualAccount(account, status);
    const st = accountVisualState(account, nowMs);
    const name = displayAccountName(account.name);
    const q = account.quota ?? {};
    const p3Win = agy3pWindow(q);
    const p3 = p3Win.used;
    const p3Reset = p3Win.reset;
    const fableWin = pool === "claude" ? claudeFableWindow(q) : { used: null, reset: null };
    const show5h = pool !== "claude" || q.sessionWindowStated !== false || typeof q.unified5h === "number";
    const show7d = pool !== "grok" && pool !== "cursor";
    const showFable = pool === "claude";
    const show3p = pool === "agy";
    const barW = showFable ? 36 : 46;
    const stateColor = st === "busy" ? t.ansi2 ?? t.done : st === "ready" || st === "back" ? cur ? t.ansi2 ?? t.done : t.muted : st === "off" ? t.dim : st === "wait" || st === "cool" ? t.ansi3 ?? t.working : t.ansi1 ?? t.blocked;
    const stateText = st === "off" ? "off" : st === "error" ? "err" : st === "wait" ? `wait ${untilShort(account.rateLimitedUntil, nowMs)}`.trim() : st === "cool" ? "cool" : st === "limit" ? "limit" : st === "busy" ? "busy" : st === "back" ? "back" : "ready";
    const isConfirming = this.confirmDisable?.name === account.name && nowMs < this.confirmDisable.until;
    return h_flex().id(`tp-acc-${pool}-${configIndex}`).h(23).w_full().px(8).gap(8).items_center().rounded(5).when(cur, (el) => el.bg(t.selected)).hover((s) => s.bg(cur ? t.selected : t.hover)).cursor_pointer().on_mouse_down("left", (_e, cx) => cx.stop_propagation()).on_click((_e, cx) => this.runAccountAction("use", account, cx)).child(
      div().w(12).flex_none().text_size(11.5).font_bold().text_color(st === "busy" ? t.ansi2 ?? t.done : cur ? t.accent : t.dim).child(st === "busy" ? "*" : cur ? ">" : " ")
    ).child(
      div().w(150).flex_none().truncate().text_size(11.5).font_medium().text_color(st === "off" ? t.dim : t.foreground).child(`${configIndex}.${name}`)
    ).child(div().w(44).flex_none().text_size(11).text_color(stateColor).truncate().child(stateText)).when(show5h, (el) => el.child(renderBar(pool === "grok" ? "RL" : pool === "cursor" ? "Use" : "5h", q.unified5h, q.unified5hReset, nowMs, t, barW))).when(show7d, (el) => el.child(renderBar("7d", q.unified7d, q.unified7dReset, nowMs, t, barW))).when(showFable, (el) => el.child(renderBar("Fbl", fableWin.used, fableWin.reset, nowMs, t, barW))).when(show3p, (el) => el.child(renderBar("3p", p3, p3Reset, nowMs, t, 36))).when(
      manual,
      (el) => el.child(
        div().px(5).py(1).flex_none().rounded(4).bg(alpha(t.accent, "28")).text_size(10).font_semibold().text_color(t.accent).child("manual")
      )
    ).when(
      typeof account.priority === "number",
      (el) => el.child(
        div().px(4).py(1).flex_none().rounded(4).bg(t.hover).text_size(10).text_color(t.muted).child(`#${account.priority + 1}`)
      )
    ).child(div().flex_1()).child(
      h_flex().id(`tp-toggle-${pool}-${configIndex}`).h(18).px(6).flex_none().items_center().rounded(4).bg(isConfirming ? alpha(t.ansi1 ?? t.blocked, "30") : t.hover).text_size(10).text_color(isConfirming ? t.ansi1 ?? t.blocked : st === "off" ? t.ansi2 ?? t.done : t.dim).hover((s) => s.bg(t.selected).text_color(t.foreground)).on_mouse_down("left", (_e, cx) => cx.stop_propagation()).on_click((_e, cx) => {
        cx.stop_propagation();
        this.runAccountAction(account.enabled === false ? "enable" : "disable", account, cx);
      }).child(isConfirming ? "\uB044\uAE30 \uD655\uC778" : account.enabled === false ? "\uCF1C\uAE30" : "\uB044\uAE30")
    );
  }
  render(cx) {
    const t = palette();
    const ctx = detectActiveTabContext(this.probedPools);
    const activePool = ctx?.isCoordinator ? ctx.pool : null;
    if (!checking()) {
      if (this.pausedForHiddenWindow && window()?.visible !== false) {
        this.pausedForHiddenWindow = false;
        this.tickContext(cx, true);
      } else if (activePool !== this.lastPoolChecked || (ctx?.tabId ?? null) !== this.lastTabChecked) {
        this.tickContext(cx, activePool !== this.lastPoolChecked);
      } else if (!activePool) {
        this.syncLayoutVisibility(false, MIN_HUD_PX);
      }
    }
    const pool = activePool ?? this.pool;
    if (!pool) {
      return div().id("tp-hud-empty").size_full().bg(t.background);
    }
    const meta = POOLS[pool];
    const nowMs = Date.now();
    if (this.notice && nowMs >= this.notice.until) this.notice = null;
    if (this.confirmDisable && nowMs >= this.confirmDisable.until) this.confirmDisable = null;
    const status = this.status;
    const workers = collectTabWorkers(ctx);
    const workersPinned = shared("teamproxy.workersPinned") === true;
    const workersNode = findLayoutNode(layout(), "workers-panel");
    const workersOpen = Boolean(workersNode && !workersNode.hidden);
    const thresholdPct = typeof status?.switchThreshold === "number" ? `${Math.round(status.switchThreshold * 100)}%` : "99%";
    const ordered = status ? displayOrder(status.accounts) : [];
    const fleet = status && status.accounts.length > 1 ? fleetAverages(status.accounts) : null;
    const fleetBarW = pool === "claude" ? 36 : 46;
    return v_flex().id("tp-hud").size_full().min_h(0).bg(t.chrome).border_t(1).border_color(t.border).text_color(t.foreground).overflow_hidden().child(
      h_flex().h(28).w_full().px(10).gap(8).flex_none().items_center().border_b(1).border_color(t.border).child(svg(meta.icon).size(13).flex_none().text_color(t.accent)).child(div().text_size(12).font_semibold().text_color(t.foreground).child(meta.title)).child(
        div().text_size(11).text_color(t.dim).child(
          status ? `${status.accounts.length} accounts \xB7 switch ${thresholdPct}` : this.failure === "down" ? "proxy offline" : "loading\u2026"
        )
      ).child(div().flex_1()).child(
        this.pillButton(
          "tp-workers-btn",
          `\uC6CC\uCEE4 ${workers.length}`,
          t,
          () => {
            const next = !workersOpen;
            setShared("teamproxy.workersPinned", next);
            setShared("teamproxy.workersDismissedTab", next ? null : ctx?.tabId ?? null);
            this.lastWorkersVisible = next;
            run(next ? "layout.show" : "layout.hide", { id: WORKERS_NODE_ID });
          },
          workersOpen || workersPinned
        )
      ).child(this.pillButton("tp-auto-btn", "\uC790\uB3D9", t, (c) => this.runPoolCommand("auto", c))).child(this.pillButton("tp-reload-btn", "\uB2E4\uC2DC \uC7AC\uAE30", t, (c) => this.runPoolCommand("reload", c)))
    ).when(
      Boolean(fleet),
      (el) => el.child(
        h_flex().h(22).w_full().px(10).gap(8).flex_none().items_center().bg(t.background).border_b(1).border_color(t.border).child(div().w(12).flex_none()).child(div().w(150).flex_none().text_size(11).font_semibold().text_color(t.muted).child(`FLEET  x${status?.accounts.length ?? 0}`)).child(div().w(44).flex_none().text_size(11).text_color(t.dim).child("avg")).when(fleet?.avg5h !== null, (row) => row.child(renderBar("5h", fleet?.avg5h, fleet?.soon5h, nowMs, t, fleetBarW))).when(
          fleet?.avg7d !== null && pool !== "grok" && pool !== "cursor",
          (row) => row.child(renderBar("7d", fleet?.avg7d, fleet?.soon7d, nowMs, t, fleetBarW))
        ).when(pool === "claude", (row) => row.child(renderBar("Fbl", fleet?.avgFable, fleet?.soonFable, nowMs, t, fleetBarW))).when(pool === "agy", (row) => row.child(renderBar("3p", fleet?.avg3p, null, nowMs, t, 36)))
      )
    ).child(
      v_flex().id("tp-acc-scroll").flex_1().min_h(0).px(4).py(3).gap(1).bg(t.background).overflow_y_scrollbar().when(
        ordered.length > 0 && Boolean(status),
        (el) => el.children(ordered.map(({ account, configIndex }) => this.renderAccountRow(account, configIndex, status, pool, nowMs, t)))
      ).when(
        ordered.length === 0,
        (el) => el.child(
          div().px(8).py(4).text_size(11.5).text_color(t.dim).child(
            this.failure === "down" ? `${meta.title}: \uD504\uB85D\uC2DC \uC751\uB2F5 \uC5C6\uC74C (${meta.command} server \uD655\uC778)` : `${meta.title}: \uACC4\uC815 \uC0C1\uD0DC \uBD88\uB7EC\uC624\uB294 \uC911\u2026`
          )
        )
      )
    ).child(
      h_flex().h(22).w_full().px(10).flex_none().items_center().border_t(1).border_color(t.border).bg(t.chrome).child(
        div().flex_1().truncate().text_size(10.5).text_color(
          this.notice ? this.notice.ok ? t.ansi2 ?? t.done : t.ansi1 ?? t.blocked : t.dim
        ).child(
          this.notice ? this.notice.text : "\uD589 \uD074\uB9AD: \uB2E4\uC74C \uC694\uCCAD\uBD80\uD130 \uD574\uB2F9 \uACC4\uC815 \uC0AC\uC6A9 \xB7 \uC790\uB3D9: \uAE30\uBCF8 \uC21C\uC11C \uBCF5\uADC0 \xB7 \uB044\uAE30/\uCF1C\uAE30 \xB7 \uB2E4\uC2DC \uC7AC\uAE30"
        )
      )
    );
  }
};
export {
  claudeFableWindow,
  TeamProxyHud as default,
  displayAccountName,
  displayOrder,
  fleetAverages
};
