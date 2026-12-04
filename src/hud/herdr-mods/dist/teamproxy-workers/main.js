// src/workers.ts
import { View, div, image, svg } from "gpui-kit";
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

// src/workers.ts
var PANEL_NODE_ID = "workers-panel";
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
function statusBadge(w, t) {
  if (w.status === "blocked") {
    return h_flex().h(18).px(6).flex_none().items_center().rounded(5).bg(alpha(t.blocked ?? t.ansi3, "28")).text_size(10).font_semibold().text_color(t.blocked ?? t.ansi3).child("Needs you");
  }
  if (w.status === "working") {
    return h_flex().gap(4).flex_none().items_center().child(svg("mods/workspace-chrome/spinner.svg").size(11).text_color(t.working ?? t.accent).spin(900)).child(div().text_size(10).text_color(t.working ?? t.accent).child("working"));
  }
  if (w.status === "done") {
    return h_flex().gap(4).flex_none().items_center().child(div().size(7).rounded_full().bg(t.done ?? t.ansi2)).child(div().text_size(10).text_color(t.done ?? t.ansi2).child("done"));
  }
  if (w.status === "error") {
    return h_flex().gap(4).flex_none().items_center().child(div().size(7).rounded_full().bg(t.ansi1 ?? t.blocked)).child(div().text_size(10).text_color(t.ansi1 ?? t.blocked).child("error"));
  }
  return h_flex().gap(4).flex_none().items_center().child(div().size(7).rounded_full().border(1.5).border_color(t.idle ?? t.dim)).child(div().text_size(10).text_color(t.dim).child(w.status));
}
var TeamProxyWorkers = class extends View {
  lastVisible = null;
  parkedByUser = /* @__PURE__ */ new Set();
  autoSplitAttempted = /* @__PURE__ */ new Set();
  init(_props, cx) {
    if (checking()) return;
    cx.timer.every(1e3, (timerCx) => {
      if (window()?.visible === false) return;
      const ctx = detectActiveTabContext();
      const workers = collectTabWorkers(ctx);
      const pinned = shared("teamproxy.workersPinned") === true;
      const dismissedTab = shared("teamproxy.workersDismissedTab");
      const shouldShow = pinned || Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId;
      this.syncPanelVisibility(shouldShow);
      this.maybeAutoSplit(workers, ctx, timerCx);
      if (shouldShow) timerCx.notify();
    });
  }
  syncPanelVisibility(shouldShow) {
    if (checking()) return;
    const node = findLayoutNode(layout(), PANEL_NODE_ID);
    if (!node) return;
    const currentlyHidden = Boolean(node.hidden);
    if (shouldShow && (currentlyHidden || this.lastVisible !== true)) {
      this.lastVisible = true;
      run("layout.show", { id: PANEL_NODE_ID });
    } else if (!shouldShow && (!currentlyHidden || this.lastVisible !== false)) {
      this.lastVisible = false;
      run("layout.hide", { id: PANEL_NODE_ID });
    }
  }
  keepInTabRight(worker, ctx, cx) {
    if (!ctx.leadPane) return;
    this.parkedByUser.delete(worker.address);
    const leadPane = ctx.leadPane;
    run("pane.focus", { pane: leadPane });
    run("terminal.keep", { terminal: worker.address, place: "right" });
    cx.timer.after(180, () => {
      run("pane.focus", { pane: leadPane });
    });
  }
  maybeAutoSplit(workers, ctx, cx) {
    if (checking() || !ctx?.isCoordinator || !ctx.leadPane) return;
    if (shared("teamproxy.autoSplit") !== true) return;
    for (const w of workers) {
      if (w.paneId || !w.isAgent || w.remoteMachine) continue;
      if (this.parkedByUser.has(w.address) || this.autoSplitAttempted.has(w.address)) continue;
      this.autoSplitAttempted.add(w.address);
      this.keepInTabRight(w, ctx, cx);
      break;
    }
  }
  actionChip(id, label, t, onClick, accent = false) {
    return h_flex().id(id).h(20).px(7).flex_none().items_center().rounded(4).bg(accent ? alpha(t.accent, "26") : t.hover).text_size(10.5).text_color(accent ? t.accent : t.foreground).hover((s) => s.bg(t.selected)).cursor_pointer().on_mouse_down("left", (_e, cx) => cx.stop_propagation()).on_click((_e, cx) => {
      cx.stop_propagation();
      onClick(cx);
    }).child(label);
  }
  renderCard(w, ctx, t) {
    const iconEl = w.programIcon ? w.programTint ? svg(w.programIcon).size(13).flex_none().text_color(t.foreground) : image(w.programIcon).size(13).flex_none() : null;
    const preview = w.report ? [w.report] : w.previewLines;
    return v_flex().id(`tp-worker-${w.address}`).w_full().p(8).gap(6).rounded(7).bg(t.chrome).border(1).border_color(w.inActiveTab ? alpha(t.accent, "55") : t.border).hover((s) => s.border_color(t.accent)).cursor_pointer().on_mouse_down("left", (_e, cx) => cx.stop_propagation()).on_click(() => {
      if (w.paneId) run("pane.focus", { pane: w.paneId });
      else run("terminal.peek", { terminal: w.address });
    }).child(
      h_flex().w_full().gap(6).items_center().when(Boolean(iconEl), (el) => el.child(iconEl)).child(div().flex_1().min_w(0).truncate().text_size(12).font_semibold().text_color(t.foreground).child(w.name)).child(statusBadge(w, t))
    ).child(
      h_flex().w_full().gap(6).items_center().child(div().text_size(10.5).text_color(t.dim).truncate().child(w.cwdShort || w.programName)).when(
        Boolean(w.remoteMachine),
        (el) => el.child(
          div().px(4).py(1).rounded(3).bg(t.hover).text_size(9.5).text_color(t.muted).child(w.remoteMachine)
        )
      ).child(div().flex_1()).child(
        div().px(5).py(1).flex_none().rounded(4).bg(w.inActiveTab ? alpha(t.ansi2 ?? t.done, "22") : t.hover).text_size(9.5).text_color(w.inActiveTab ? t.ansi2 ?? t.done : t.dim).child(w.inActiveTab ? "\uD0ED \uBD84\uD560 \uD3EC\uD568" : w.paneId ? "\uB2E4\uB978 \uD0ED" : "\uBC31\uADF8\uB77C\uC6B4\uB4DC")
      )
    ).when(
      preview.length > 0,
      (el) => el.child(
        v_flex().w_full().px(6).py(4).gap(2).rounded(5).bg(t.background).children(
          preview.map(
            (line) => div().w_full().truncate().text_size(10.5).text_color(t.muted).child(line)
          )
        )
      )
    ).child(
      h_flex().w_full().gap(6).items_center().when(
        !w.inActiveTab && Boolean(ctx.leadPane) && !w.remoteMachine,
        (el) => el.child(this.actionChip(`tp-w-keep-${w.address}`, "\uC6B0\uCE21 \uBD84\uD560 \uD3EC\uD568", t, (cx) => this.keepInTabRight(w, ctx, cx), true))
      ).when(
        w.inActiveTab && Boolean(w.paneId),
        (el) => el.child(
          this.actionChip(`tp-w-focus-${w.address}`, "\uD3EC\uCEE4\uC2A4", t, () => {
            if (w.paneId) run("pane.focus", { pane: w.paneId });
          }, true)
        )
      ).when(
        !w.paneId,
        (el) => el.child(
          this.actionChip(`tp-w-peek-${w.address}`, "\uBBF8\uB9AC\uBCF4\uAE30", t, () => {
            run("terminal.peek", { terminal: w.address });
          })
        )
      ).when(
        w.inActiveTab,
        (el) => el.child(
          this.actionChip(`tp-w-park-${w.address}`, "\uBD84\uD560 \uD574\uC81C", t, () => {
            this.parkedByUser.add(w.address);
            run("terminal.park", { terminal: w.address });
          })
        )
      )
    );
  }
  render(cx) {
    const t = palette();
    const ctx = detectActiveTabContext();
    const workers = collectTabWorkers(ctx);
    const pinned = shared("teamproxy.workersPinned") === true;
    const dismissedTab = shared("teamproxy.workersDismissedTab");
    const autoSplit = shared("teamproxy.autoSplit") === true;
    const shouldShow = pinned || Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId;
    this.syncPanelVisibility(shouldShow);
    this.maybeAutoSplit(workers, ctx, cx);
    return v_flex().id("tp-workers").size_full().min_h(0).bg(t.background).text_color(t.foreground).overflow_hidden().child(
      h_flex().h(32).w_full().px(10).gap(6).flex_none().items_center().border_b(1).border_color(t.border).bg(t.chrome).child(div().text_size(12).font_semibold().text_color(t.foreground).child("\uC11C\uBE0C \xB7 \uC6CC\uCEE4")).child(
        div().px(5).py(1).rounded(4).bg(t.hover).text_size(10.5).text_color(t.muted).child(String(workers.length))
      ).child(div().flex_1()).child(
        this.actionChip(
          "tp-w-autosplit",
          autoSplit ? "\uC790\uB3D9\uBD84\uD560 ON" : "\uC790\uB3D9\uBD84\uD560 OFF",
          t,
          () => {
            setShared("teamproxy.autoSplit", !autoSplit);
          },
          autoSplit
        )
      ).child(
        this.actionChip("tp-w-close", "\xD7", t, () => {
          setShared("teamproxy.workersPinned", false);
          setShared("teamproxy.workersDismissedTab", ctx?.tabId ?? null);
          this.lastVisible = false;
          run("layout.hide", { id: PANEL_NODE_ID });
        })
      )
    ).child(
      v_flex().id("tp-workers-scroll").flex_1().min_h(0).p(8).gap(8).overflow_y_scrollbar().when(
        workers.length > 0 && Boolean(ctx),
        (el) => el.children(workers.map((w) => this.renderCard(w, ctx, t)))
      ).when(
        workers.length === 0,
        (el) => el.child(
          v_flex().w_full().p(12).gap(4).rounded(7).bg(t.chrome).border(1).border_color(t.border).child(div().text_size(12).font_medium().text_color(t.muted).child("\uC2E4\uD589 \uC911\uC778 \uC6CC\uCEE4 \uC5C6\uC74C")).child(
            div().text_size(11).text_color(t.dim).child("\uC9C0\uD718 \uC138\uC158\uC5D0\uC11C hc run\uC73C\uB85C \uC6CC\uCEE4\uB97C \uB744\uC6B0\uBA74 \uC774\uACF3\uC5D0 \uC790\uB3D9\uC73C\uB85C \uD3EC\uD568\uB418\uC5B4 \uD45C\uC2DC\uB429\uB2C8\uB2E4.")
          )
        )
      )
    );
  }
};
export {
  TeamProxyWorkers as default
};
