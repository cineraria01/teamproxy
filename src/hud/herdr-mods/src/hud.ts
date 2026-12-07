import { View, div, svg } from "gpui-kit";
import type { AsyncContext, Context, NativeElement } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, layout, run, setShared, shared, window } from "herdr";
import { alpha, palette } from "./theme.js";
import type { HexColor, ThemePalette } from "./theme.js";
import {
  POOLS,
  accountVisualState,
  agy3pWindow,
  asciiName,
  claudeFableWindow,
  collectTabWorkers,
  detectActiveTabContext,
  displayAccountName,
  displayOrder,
  fetchPoolStatus,
  fleetAverages,
  isCurrentAccount,
  isManualAccount,
  loadPoolConfig,
  postPoolAction,
  probeTerminalPoolViaHc,
  untilShort,
  unusableReason,
} from "./pools.js";

export { claudeFableWindow, displayAccountName, displayOrder, fleetAverages };
import type { AccountStatus, ActiveTabContext, PoolConfig, PoolId, ProxyStatus } from "./types.js";

const HUD_NODE_ID = "teamproxy-hud";
const WORKERS_NODE_ID = "workers-panel";
const MIN_HUD_PX = 96;
const MAX_HUD_PX = 248;
const WATCH_MS = 500;
const POLL_MS = 2000;
const RESULT_MS = 10_000;
const CONFIRM_MS = 10_000;

interface LayoutNode {
  id?: string;
  hidden?: boolean;
  size?: { px?: number; weight?: number };
  children?: LayoutNode[];
}

interface ActionNotice {
  ok: boolean;
  text: string;
  until: number;
}

interface DisableConfirm {
  name: string;
  until: number;
}

function findLayoutNode(node: unknown, id: string): LayoutNode | null {
  if (!node || typeof node !== "object") return null;
  const n = node as LayoutNode;
  if (n.id === id) return n;
  if (Array.isArray(n.children)) {
    for (const child of n.children) {
      const hit = findLayoutNode(child, id);
      if (hit) return hit;
    }
  }
  return null;
}

function pctColor(used: number | null | undefined, t: ThemePalette): HexColor {
  if (typeof used !== "number" || !Number.isFinite(used)) return t.dim;
  if (used >= 0.9) return t.ansi1 ?? t.blocked;
  if (used >= 0.7) return t.ansi3 ?? t.working;
  return t.ansi2 ?? t.done;
}

function renderBar(
  label: string,
  used: number | null | undefined,
  resetMs: number | null | undefined,
  nowMs: number,
  t: ThemePalette,
  barWidth = 46,
): NativeElement {
  const hasVal = typeof used === "number" && Number.isFinite(used);
  const clamped = hasVal ? Math.max(0, Math.min(1, used)) : 0;
  const pct = hasVal ? `${Math.round(clamped * 100)}%` : "--";
  const left = resetMs ? untilShort(resetMs, nowMs) : "";
  const fillColor = pctColor(used, t);
  const fillPx = Math.round(barWidth * clamped);

  return h_flex()
    .flex_none()
    .items_center()
    .gap(5)
    .child(div().text_size(11).text_color(t.dim).child(label))
    .child(
      div()
        .w(barWidth)
        .h(7)
        .flex_none()
        .rounded(3)
        .bg(t.border)
        .overflow_hidden()
        .when(hasVal && fillPx > 0, (el) => el.child(div().w(fillPx).h(7).rounded(3).bg(fillColor))),
    )
    .child(div().w(30).text_right().text_size(11).text_color(hasVal ? t.foreground : t.dim).child(pct))
    .when(Boolean(left), (el) => el.child(div().w(44).text_size(10.5).text_color(t.dim).truncate().child(left)));
}

function targetHeightPx(status: ProxyStatus | null): number {
  const count = status?.accounts?.length ?? 0;
  const headerPx = 28;
  const fleetPx = count > 1 ? 22 : 0;
  const rowsPx = Math.max(1, Math.min(count, 6)) * 24 + 4;
  const footerPx = 22;
  const padPx = 10;
  return Math.max(MIN_HUD_PX, Math.min(MAX_HUD_PX, headerPx + fleetPx + rowsPx + footerPx + padPx));
}

export default class TeamProxyHud extends View {
  private pool: PoolId | null = null;
  private config: PoolConfig | null = null;
  private status: ProxyStatus | null = null;
  private failure: "config" | "down" | null = null;
  private busy = false;
  private notice: ActionNotice | null = null;
  private confirmDisable: DisableConfirm | null = null;
  private refreshing = false;
  private lastVisible: boolean | null = null;
  private lastPx: number | null = null;
  private lastPoolChecked: PoolId | null = null;
  private lastTabChecked: string | null = null;
  private lastWorkersVisible: boolean | null = null;
  private lastFetchAt = 0;
  private pausedForHiddenWindow = false;
  private closedLegacyPanes = new Set<string>();
  private probedPools = new Map<string, PoolId | null>();
  private probingTerminals = new Set<string>();

  init(_props: unknown, cx: AsyncContext): void {
    if (checking()) return;
    this.tickContext(cx, true);
    // Lightweight context watcher runs even while hidden so switching back to a TeamProxy tab
    // immediately restores the HUD and opens/closes the workers panel.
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

  private syncWorkersPanel(ctx: ActiveTabContext | null): void {
    if (checking()) return;
    const node = findLayoutNode(layout(), WORKERS_NODE_ID);
    if (!node) return;
    const pinned = shared("teamproxy.workersPinned") === true;
    const dismissedTab = shared("teamproxy.workersDismissedTab");
    const workers = collectTabWorkers(ctx);
    const shouldShow =
      pinned || (Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId);
    const currentlyHidden = Boolean(node.hidden);
    if (shouldShow && (currentlyHidden || this.lastWorkersVisible !== true)) {
      this.lastWorkersVisible = true;
      run("layout.show", { id: WORKERS_NODE_ID });
    } else if (!shouldShow && (!currentlyHidden || this.lastWorkersVisible !== false)) {
      this.lastWorkersVisible = false;
      run("layout.hide", { id: WORKERS_NODE_ID });
    }
  }

  private tickContext(cx: AsyncContext | Context, forceFetch: boolean): void {
    const ctx = detectActiveTabContext(this.probedPools);
    const tabChanged = (ctx?.tabId ?? null) !== this.lastTabChecked;
    this.lastTabChecked = ctx?.tabId ?? null;
    this.syncWorkersPanel(ctx);

    // Inside Herdr Desktop with this embedded HUD active, automatically close any duplicate
    // legacy terminal footer.js split pane so only one HUD ever appears.
    if (ctx?.isCoordinator && ctx.legacyFooterPane && !this.closedLegacyPanes.has(ctx.legacyFooterPane)) {
      this.closedLegacyPanes.add(ctx.legacyFooterPane);
      run("pane.close", { pane: ctx.legacyFooterPane });
    }

    // If the active local lead terminal isn't recognized yet (e.g. launcher.py showing `Python`
    // before the CLI emits its OSC app name), probe its live foreground argv once via hc.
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
          spawnCx.timer.after(2000, () => {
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

  private scheduleRefresh(cx: AsyncContext | Context, pool: PoolId): void {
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

  private syncLayoutVisibility(shouldShow: boolean, desiredPx: number): void {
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
      if (this.lastPx !== clampedPx || (typeof currentPx === "number" && (currentPx > MAX_HUD_PX || Math.abs(currentPx - clampedPx) >= 6))) {
        this.lastPx = clampedPx;
        run("layout.resize", { id: HUD_NODE_ID, px: clampedPx });
      }
    } else if (!currentlyHidden || this.lastVisible !== false) {
      this.lastVisible = false;
      run("layout.hide", { id: HUD_NODE_ID });
    }
  }

  private say(ok: boolean, text: string): void {
    this.notice = { ok, text: `${ok ? "✓" : "✗"} ${text}`, until: Date.now() + RESULT_MS };
  }

  private runAccountAction(action: "use" | "enable" | "disable", account: AccountStatus, cx: Context): void {
    if (this.busy || !this.pool || !this.config || !this.status) return;
    const nowMs = Date.now();
    const shown = displayAccountName(account.name);

    if (action === "disable") {
      if (!this.confirmDisable || this.confirmDisable.name !== account.name || nowMs >= this.confirmDisable.until) {
        this.confirmDisable = { name: account.name, until: nowMs + CONFIRM_MS };
        this.say(false, `한 번 더 클릭하면 ${shown} 끔`);
        cx.notify();
        return;
      }
      this.confirmDisable = null;
    } else {
      this.confirmDisable = null;
    }

    const st = accountVisualState(account, nowMs);
    if (action === "use" && (st === "off" || st === "error" || st === "wait" || st === "cool")) {
      this.say(false, `${shown}: 지금 못 씀 — ${unusableReason(account, this.status, nowMs)}`);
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
          this.say(false, "프록시에 닿지 못함");
          spawnCx.notify();
          return;
        }
        this.status = fresh;
        const idx = fresh.accounts.findIndex((a) => a.name === targetName);
        if (idx < 0) {
          this.say(false, "계정 목록이 바뀌었습니다 — 다시 고르세요");
          spawnCx.notify();
          return;
        }
        const was = fresh.accounts.find((a) => isCurrentAccount(a, fresh))?.name;
        const res = await postPoolAction(cfg, `/teamproxy/accounts/${idx + 1}/${action}`, { name: targetName });
        if (res.status >= 200 && res.status < 300) {
          if (action === "use") {
            const tail = was && was !== targetName ? ` (처리 중인 요청은 ${displayAccountName(was)}에서 끝남)` : "";
            this.say(true, `이 계정 쓰기: ${shown} — 다음 요청부터 ${shown}${tail}`);
          } else {
            this.say(true, `${action === "enable" ? "켬" : "끔"}: ${shown}`);
          }
        } else if (res.status === 409) {
          const err = res.data?.error;
          const errType = typeof err === "string" ? err : (err as { type?: string } | undefined)?.type;
          if (errType === "account_unusable") {
            const after = await fetchPoolStatus(cfg);
            if (after) this.status = after;
            const measured = after?.accounts.find((a) => a.name === targetName);
            const reason = String(res.data?.reason ?? "");
            const why =
              (measured && after && unusableReason(measured, after, Date.now())) ||
              (reason === "limit" ? "한도" : asciiName(reason) || "지금 못 씀");
            this.say(false, `${shown}: 지금 못 씀 — ${why}${reason === "limit" ? " (방금 다시 쟀음)" : ""}`);
          } else if (errType === "account_changed") {
            this.say(false, "계정 목록이 바뀌었습니다 — 다시 고르세요");
          } else {
            this.say(false, `실패 (HTTP ${res.status})`);
          }
        } else if (res.status === 401) {
          this.say(false, "프록시 키가 맞지 않음");
        } else {
          this.say(false, `실패 (HTTP ${res.status})`);
        }
        const updated = await fetchPoolStatus(cfg);
        if (updated) {
          this.status = updated;
          this.syncLayoutVisibility(true, targetHeightPx(updated));
        }
      } catch {
        this.say(false, "프록시에 닿지 못함");
      } finally {
        this.busy = false;
        spawnCx.notify();
      }
    });
  }

  private runPoolCommand(kind: "auto" | "reload", cx: Context): void {
    if (this.busy || !this.config) return;
    const cfg = this.config;
    this.confirmDisable = null;
    this.busy = true;
    if (kind === "reload") this.say(true, "다시 재는 중…");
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
              this.say(true, `이미 자동 순서입니다${current ? ` (지금 ${displayAccountName(current)})` : ""}`);
            } else {
              this.say(true, `자동으로: ${displayAccountName(released)} 수동 풀림${current ? ` — 지금 ${displayAccountName(current)}` : ""}`);
            }
          } else {
            const m = typeof d.measured === "number" ? d.measured : null;
            const tot = typeof d.targets === "number" ? d.targets : null;
            this.say(true, `다시 쟀음${m !== null && tot !== null ? ` (${m}/${tot}개 계정)` : ""}`);
          }
        } else if (res.status === 409) {
          this.say(false, "아직 프록시를 지난 요청이 없어 다시 잴 수 없음");
        } else if (res.status === 401) {
          this.say(false, "프록시 키가 맞지 않음");
        } else {
          this.say(false, `실패 (HTTP ${res.status})`);
        }
        const updated = await fetchPoolStatus(cfg);
        if (updated) {
          this.status = updated;
          this.syncLayoutVisibility(true, targetHeightPx(updated));
        }
      } catch {
        this.say(false, "프록시에 닿지 못함");
      } finally {
        this.busy = false;
        spawnCx.notify();
      }
    });
  }

  private pillButton(
    id: string,
    label: string,
    t: ThemePalette,
    onClick: (cx: Context) => void,
    active = false,
  ): NativeElement {
    return h_flex()
      .id(id)
      .h(20)
      .px(7)
      .flex_none()
      .items_center()
      .rounded(5)
      .bg(active ? alpha(t.accent, "28") : t.hover)
      .text_size(11)
      .text_color(active ? t.accent : t.foreground)
      .hover((s) => s.bg(t.selected))
      .cursor_pointer()
      .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
      .on_click((_e, cx) => onClick(cx))
      .child(label);
  }

  private renderAccountRow(
    account: AccountStatus,
    configIndex: number,
    status: ProxyStatus,
    pool: PoolId,
    nowMs: number,
    t: ThemePalette,
  ): NativeElement {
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

    const stateColor =
      st === "busy"
        ? t.ansi2 ?? t.done
        : st === "ready" || st === "back"
          ? cur
            ? t.ansi2 ?? t.done
            : t.muted
          : st === "off"
            ? t.dim
            : st === "wait" || st === "cool"
              ? t.ansi3 ?? t.working
              : t.ansi1 ?? t.blocked;

    const stateText =
      st === "off"
        ? "off"
        : st === "error"
          ? "err"
          : st === "wait"
            ? `wait ${untilShort(account.rateLimitedUntil, nowMs)}`.trim()
            : st === "cool"
              ? "cool"
              : st === "limit"
                ? "limit"
                : st === "busy"
                  ? "busy"
                  : st === "back"
                    ? "back"
                    : "ready";

    const isConfirming =
      this.confirmDisable?.name === account.name && nowMs < this.confirmDisable.until;

    return h_flex()
      .id(`tp-acc-${pool}-${configIndex}`)
      .h(23)
      .w_full()
      .px(8)
      .gap(8)
      .items_center()
      .rounded(5)
      .when(cur, (el) => el.bg(t.selected))
      .hover((s) => s.bg(cur ? t.selected : t.hover))
      .cursor_pointer()
      .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
      .on_click((_e, cx) => this.runAccountAction("use", account, cx))
      .child(
        div()
          .w(12)
          .flex_none()
          .text_size(11.5)
          .font_bold()
          .text_color(st === "busy" ? t.ansi2 ?? t.done : cur ? t.accent : t.dim)
          .child(st === "busy" ? "*" : cur ? ">" : " "),
      )
      .child(
        div()
          .w(150)
          .flex_none()
          .truncate()
          .text_size(11.5)
          .font_medium()
          .text_color(st === "off" ? t.dim : t.foreground)
          .child(`${configIndex}.${name}`),
      )
      .child(div().w(44).flex_none().text_size(11).text_color(stateColor).truncate().child(stateText))
      .when(show5h, (el) => el.child(renderBar(pool === "grok" ? "RL" : pool === "cursor" ? "Use" : "5h", q.unified5h, q.unified5hReset, nowMs, t, barW)))
      .when(show7d, (el) => el.child(renderBar("7d", q.unified7d, q.unified7dReset, nowMs, t, barW)))
      .when(showFable, (el) => el.child(renderBar("Fbl", fableWin.used, fableWin.reset, nowMs, t, barW)))
      .when(show3p, (el) => el.child(renderBar("3p", p3, p3Reset, nowMs, t, 36)))
      .when(manual, (el) =>
        el.child(
          div()
            .px(5)
            .py(1)
            .flex_none()
            .rounded(4)
            .bg(alpha(t.accent, "28"))
            .text_size(10)
            .font_semibold()
            .text_color(t.accent)
            .child("manual"),
        ),
      )
      .when(typeof account.priority === "number", (el) =>
        el.child(
          div()
            .px(4)
            .py(1)
            .flex_none()
            .rounded(4)
            .bg(t.hover)
            .text_size(10)
            .text_color(t.muted)
            .child(`#${(account.priority as number) + 1}`),
        ),
      )
      .child(div().flex_1())
      .child(
        h_flex()
          .id(`tp-toggle-${pool}-${configIndex}`)
          .h(18)
          .px(6)
          .flex_none()
          .items_center()
          .rounded(4)
          .bg(isConfirming ? alpha(t.ansi1 ?? t.blocked, "30") : t.hover)
          .text_size(10)
          .text_color(isConfirming ? t.ansi1 ?? t.blocked : st === "off" ? t.ansi2 ?? t.done : t.dim)
          .hover((s) => s.bg(t.selected).text_color(t.foreground))
          .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
          .on_click((_e, cx) => {
            cx.stop_propagation();
            this.runAccountAction(account.enabled === false ? "enable" : "disable", account, cx);
          })
          .child(isConfirming ? "끄기 확인" : account.enabled === false ? "켜기" : "끄기"),
      );
  }

  render(cx: Context): NativeElement {
    const t = palette();
    const ctx: ActiveTabContext | null = detectActiveTabContext(this.probedPools);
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

    return v_flex()
      .id("tp-hud")
      .size_full()
      .min_h(0)
      .bg(t.chrome)
      .border_t(1)
      .border_color(t.border)
      .text_color(t.foreground)
      .overflow_hidden()
      // Top header strip
      .child(
        h_flex()
          .h(28)
          .w_full()
          .px(10)
          .gap(8)
          .flex_none()
          .items_center()
          .border_b(1)
          .border_color(t.border)
          .child(svg(meta.icon).size(13).flex_none().text_color(t.accent))
          .child(div().text_size(12).font_semibold().text_color(t.foreground).child(meta.title))
          .child(
            div()
              .text_size(11)
              .text_color(t.dim)
              .child(
                status
                  ? `${status.accounts.length} accounts · switch ${thresholdPct}`
                  : this.failure === "down"
                    ? "proxy offline"
                    : "loading…",
              ),
          )
          .child(div().flex_1())
          .child(
            this.pillButton(
              "tp-workers-btn",
              `워커 ${workers.length}`,
              t,
              () => {
                const next = !workersOpen;
                setShared("teamproxy.workersPinned", next);
                setShared("teamproxy.workersDismissedTab", next ? null : (ctx?.tabId ?? null));
                this.lastWorkersVisible = next;
                run(next ? "layout.show" : "layout.hide", { id: WORKERS_NODE_ID });
              },
              workersOpen || workersPinned,
            ),
          )
          .child(this.pillButton("tp-auto-btn", "자동", t, (c) => this.runPoolCommand("auto", c)))
          .child(this.pillButton("tp-reload-btn", "다시 재기", t, (c) => this.runPoolCommand("reload", c))),
      )
      // Fleet summary line when >= 2 accounts
      .when(Boolean(fleet), (el) =>
        el.child(
          h_flex()
            .h(22)
            .w_full()
            .px(10)
            .gap(8)
            .flex_none()
            .items_center()
            .bg(t.background)
            .border_b(1)
            .border_color(t.border)
            .child(div().w(12).flex_none())
            .child(div().w(150).flex_none().text_size(11).font_semibold().text_color(t.muted).child(`FLEET  x${status?.accounts.length ?? 0}`))
            .child(div().w(44).flex_none().text_size(11).text_color(t.dim).child("avg"))
            .when(fleet?.avg5h !== null, (row) => row.child(renderBar("5h", fleet?.avg5h, fleet?.soon5h, nowMs, t, fleetBarW)))
            .when(fleet?.avg7d !== null && pool !== "grok" && pool !== "cursor", (row) =>
              row.child(renderBar("7d", fleet?.avg7d, fleet?.soon7d, nowMs, t, fleetBarW)),
            )
            .when(pool === "claude", (row) => row.child(renderBar("Fbl", fleet?.avgFable, fleet?.soonFable, nowMs, t, fleetBarW)))
            .when(pool === "agy", (row) => row.child(renderBar("3p", fleet?.avg3p, null, nowMs, t, 36))),
        ),
      )
      // Account rows (scrollable, never expands past MAX_HUD_PX)
      .child(
        v_flex()
          .id("tp-acc-scroll")
          .flex_1()
          .min_h(0)
          .px(4)
          .py(3)
          .gap(1)
          .bg(t.background)
          .overflow_y_scrollbar()
          .when(ordered.length > 0 && Boolean(status), (el) =>
            el.children(ordered.map(({ account, configIndex }) => this.renderAccountRow(account, configIndex, status as ProxyStatus, pool, nowMs, t))),
          )
          .when(ordered.length === 0, (el) =>
            el.child(
              div()
                .px(8)
                .py(4)
                .text_size(11.5)
                .text_color(t.dim)
                .child(
                  this.failure === "down"
                    ? `${meta.title}: 프록시 응답 없음 (${meta.command} server 확인)`
                    : `${meta.title}: 계정 상태 불러오는 중…`,
                ),
            ),
          ),
      )
      // Status / hint footer bar
      .child(
        h_flex()
          .h(22)
          .w_full()
          .px(10)
          .flex_none()
          .items_center()
          .border_t(1)
          .border_color(t.border)
          .bg(t.chrome)
          .child(
            div()
              .flex_1()
              .truncate()
              .text_size(10.5)
              .text_color(
                this.notice ? (this.notice.ok ? t.ansi2 ?? t.done : t.ansi1 ?? t.blocked) : t.dim,
              )
              .child(
                this.notice
                  ? this.notice.text
                  : "행 클릭: 다음 요청부터 해당 계정 사용 · 자동: 기본 순서 복귀 · 끄기/켜기 · 다시 재기",
              ),
          ),
      );
  }
}
