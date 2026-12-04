import { View, div, image, svg } from "gpui-kit";
import type { AsyncContext, Context, NativeElement } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { checking, layout, run, setShared, shared, window } from "herdr";
import { alpha, palette } from "./theme.js";
import type { ThemePalette } from "./theme.js";
import { collectTabWorkers, detectActiveTabContext } from "./pools.js";
import type { ActiveTabContext, WorkerEntry } from "./types.js";

const PANEL_NODE_ID = "workers-panel";
const POLL_MS = 2000;

interface LayoutNode {
  id?: string;
  hidden?: boolean;
  children?: LayoutNode[];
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

function statusBadge(w: WorkerEntry, t: ThemePalette): NativeElement {
  if (w.status === "blocked") {
    return h_flex()
      .h(18)
      .px(6)
      .flex_none()
      .items_center()
      .rounded(5)
      .bg(alpha(t.blocked ?? t.ansi3, "28"))
      .text_size(10)
      .font_semibold()
      .text_color(t.blocked ?? t.ansi3)
      .child("Needs you");
  }
  if (w.status === "working") {
    return h_flex()
      .gap(4)
      .flex_none()
      .items_center()
      .child(svg("mods/workspace-chrome/spinner.svg").size(11).text_color(t.working ?? t.accent).spin(900))
      .child(div().text_size(10).text_color(t.working ?? t.accent).child("working"));
  }
  if (w.status === "done") {
    return h_flex()
      .gap(4)
      .flex_none()
      .items_center()
      .child(div().size(7).rounded_full().bg(t.done ?? t.ansi2))
      .child(div().text_size(10).text_color(t.done ?? t.ansi2).child("done"));
  }
  if (w.status === "error") {
    return h_flex()
      .gap(4)
      .flex_none()
      .items_center()
      .child(div().size(7).rounded_full().bg(t.ansi1 ?? t.blocked))
      .child(div().text_size(10).text_color(t.ansi1 ?? t.blocked).child("error"));
  }
  return h_flex()
    .gap(4)
    .flex_none()
    .items_center()
    .child(div().size(7).rounded_full().border(1.5).border_color(t.idle ?? t.dim))
    .child(div().text_size(10).text_color(t.dim).child(w.status));
}

export default class TeamProxyWorkers extends View {
  private lastVisible: boolean | null = null;
  private parkedByUser = new Set<string>();
  private autoSplitAttempted = new Set<string>();

  init(_props: unknown, cx: AsyncContext): void {
    if (checking()) return;
    cx.timer.every(1000, (timerCx) => {
      if (window()?.visible === false) return;
      const ctx = detectActiveTabContext();
      const workers = collectTabWorkers(ctx);
      const pinned = shared("teamproxy.workersPinned") === true;
      const dismissedTab = shared("teamproxy.workersDismissedTab");
      const shouldShow =
        pinned || (Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId);
      this.syncPanelVisibility(shouldShow);
      this.maybeAutoSplit(workers, ctx, timerCx);
      if (shouldShow) timerCx.notify();
    });
  }

  private syncPanelVisibility(shouldShow: boolean): void {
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

  private keepInTabRight(worker: WorkerEntry, ctx: ActiveTabContext, cx: AsyncContext | Context): void {
    if (!ctx.leadPane) return;
    this.parkedByUser.delete(worker.address);
    const leadPane = ctx.leadPane;
    run("pane.focus", { pane: leadPane });
    run("terminal.keep", { terminal: worker.address, place: "right" });
    cx.timer.after(180, () => {
      run("pane.focus", { pane: leadPane });
    });
  }

  private maybeAutoSplit(workers: WorkerEntry[], ctx: ActiveTabContext | null, cx: AsyncContext | Context): void {
    if (checking() || !ctx?.isCoordinator || !ctx.leadPane) return;
    if (shared("teamproxy.autoSplit") !== true) return;
    for (const w of workers) {
      if (w.paneId || !w.isAgent || w.remoteMachine) continue;
      if (this.parkedByUser.has(w.address) || this.autoSplitAttempted.has(w.address)) continue;
      this.autoSplitAttempted.add(w.address);
      this.keepInTabRight(w, ctx, cx);
      break; // one split per cycle to keep Herdr layout transitions clean
    }
  }

  private actionChip(
    id: string,
    label: string,
    t: ThemePalette,
    onClick: (cx: Context) => void,
    accent = false,
  ): NativeElement {
    return h_flex()
      .id(id)
      .h(20)
      .px(7)
      .flex_none()
      .items_center()
      .rounded(4)
      .bg(accent ? alpha(t.accent, "26") : t.hover)
      .text_size(10.5)
      .text_color(accent ? t.accent : t.foreground)
      .hover((s) => s.bg(t.selected))
      .cursor_pointer()
      .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
      .on_click((_e, cx) => {
        cx.stop_propagation();
        onClick(cx);
      })
      .child(label);
  }

  private renderCard(w: WorkerEntry, ctx: ActiveTabContext, t: ThemePalette): NativeElement {
    const iconEl = w.programIcon
      ? w.programTint
        ? svg(w.programIcon).size(13).flex_none().text_color(t.foreground)
        : image(w.programIcon).size(13).flex_none()
      : null;

    const preview = w.report ? [w.report] : w.previewLines;

    return v_flex()
      .id(`tp-worker-${w.address}`)
      .w_full()
      .p(8)
      .gap(6)
      .rounded(7)
      .bg(t.chrome)
      .border(1)
      .border_color(w.inActiveTab ? alpha(t.accent, "55") : t.border)
      .hover((s) => s.border_color(t.accent))
      .cursor_pointer()
      .on_mouse_down("left", (_e, cx) => cx.stop_propagation())
      .on_click(() => {
        if (w.paneId) run("pane.focus", { pane: w.paneId });
        else run("terminal.peek", { terminal: w.address });
      })
      // Row 1: icon + name + status
      .child(
        h_flex()
          .w_full()
          .gap(6)
          .items_center()
          .when(Boolean(iconEl), (el) => el.child(iconEl as NativeElement))
          .child(div().flex_1().min_w(0).truncate().text_size(12).font_semibold().text_color(t.foreground).child(w.name))
          .child(statusBadge(w, t)),
      )
      // Row 2: metadata (program, cwd, placement badge)
      .child(
        h_flex()
          .w_full()
          .gap(6)
          .items_center()
          .child(div().text_size(10.5).text_color(t.dim).truncate().child(w.cwdShort || w.programName))
          .when(Boolean(w.remoteMachine), (el) =>
            el.child(
              div()
                .px(4)
                .py(1)
                .rounded(3)
                .bg(t.hover)
                .text_size(9.5)
                .text_color(t.muted)
                .child(w.remoteMachine as string),
            ),
          )
          .child(div().flex_1())
          .child(
            div()
              .px(5)
              .py(1)
              .flex_none()
              .rounded(4)
              .bg(w.inActiveTab ? alpha(t.ansi2 ?? t.done, "22") : t.hover)
              .text_size(9.5)
              .text_color(w.inActiveTab ? t.ansi2 ?? t.done : t.dim)
              .child(w.inActiveTab ? "탭 분할 포함" : w.paneId ? "다른 탭" : "백그라운드"),
          ),
      )
      // Row 3: preview snippet
      .when(preview.length > 0, (el) =>
        el.child(
          v_flex()
            .w_full()
            .px(6)
            .py(4)
            .gap(2)
            .rounded(5)
            .bg(t.background)
            .children(
              preview.map((line) =>
                div().w_full().truncate().text_size(10.5).text_color(t.muted).child(line),
              ),
            ),
        ),
      )
      // Row 4: action buttons
      .child(
        h_flex()
          .w_full()
          .gap(6)
          .items_center()
          .when(!w.inActiveTab && Boolean(ctx.leadPane) && !w.remoteMachine, (el) =>
            el.child(this.actionChip(`tp-w-keep-${w.address}`, "우측 분할 포함", t, (cx) => this.keepInTabRight(w, ctx, cx), true)),
          )
          .when(w.inActiveTab && Boolean(w.paneId), (el) =>
            el.child(
              this.actionChip(`tp-w-focus-${w.address}`, "포커스", t, () => {
                if (w.paneId) run("pane.focus", { pane: w.paneId });
              }, true),
            ),
          )
          .when(!w.paneId, (el) =>
            el.child(
              this.actionChip(`tp-w-peek-${w.address}`, "미리보기", t, () => {
                run("terminal.peek", { terminal: w.address });
              }),
            ),
          )
          .when(w.inActiveTab, (el) =>
            el.child(
              this.actionChip(`tp-w-park-${w.address}`, "분할 해제", t, () => {
                this.parkedByUser.add(w.address);
                run("terminal.park", { terminal: w.address });
              }),
            ),
          ),
      );
  }

  render(cx: Context): NativeElement {
    const t = palette();
    const ctx = detectActiveTabContext();
    const workers = collectTabWorkers(ctx);
    const pinned = shared("teamproxy.workersPinned") === true;
    const dismissedTab = shared("teamproxy.workersDismissedTab");
    const autoSplit = shared("teamproxy.autoSplit") === true;
    const shouldShow =
      pinned || (Boolean(ctx?.isCoordinator) && workers.length > 0 && dismissedTab !== ctx?.tabId);

    this.syncPanelVisibility(shouldShow);
    this.maybeAutoSplit(workers, ctx, cx);

    return v_flex()
      .id("tp-workers")
      .size_full()
      .min_h(0)
      .bg(t.background)
      .text_color(t.foreground)
      .overflow_hidden()
      // Panel header
      .child(
        h_flex()
          .h(32)
          .w_full()
          .px(10)
          .gap(6)
          .flex_none()
          .items_center()
          .border_b(1)
          .border_color(t.border)
          .bg(t.chrome)
          .child(div().text_size(12).font_semibold().text_color(t.foreground).child("서브 · 워커"))
          .child(
            div()
              .px(5)
              .py(1)
              .rounded(4)
              .bg(t.hover)
              .text_size(10.5)
              .text_color(t.muted)
              .child(String(workers.length)),
          )
          .child(div().flex_1())
          .child(
            this.actionChip(
              "tp-w-autosplit",
              autoSplit ? "자동분할 ON" : "자동분할 OFF",
              t,
              () => {
                setShared("teamproxy.autoSplit", !autoSplit);
              },
              autoSplit,
            ),
          )
          .child(
            this.actionChip("tp-w-close", "×", t, () => {
              setShared("teamproxy.workersPinned", false);
              setShared("teamproxy.workersDismissedTab", ctx?.tabId ?? null);
              this.lastVisible = false;
              run("layout.hide", { id: PANEL_NODE_ID });
            }),
          ),
      )
      // Worker list
      .child(
        v_flex()
          .id("tp-workers-scroll")
          .flex_1()
          .min_h(0)
          .p(8)
          .gap(8)
          .overflow_y_scrollbar()
          .when(workers.length > 0 && Boolean(ctx), (el) =>
            el.children(workers.map((w) => this.renderCard(w, ctx as ActiveTabContext, t))),
          )
          .when(workers.length === 0, (el) =>
            el.child(
              v_flex()
                .w_full()
                .p(12)
                .gap(4)
                .rounded(7)
                .bg(t.chrome)
                .border(1)
                .border_color(t.border)
                .child(div().text_size(12).font_medium().text_color(t.muted).child("실행 중인 워커 없음"))
                .child(
                  div()
                    .text_size(11)
                    .text_color(t.dim)
                    .child("지휘 세션에서 hc run으로 워커를 띄우면 이곳에 자동으로 포함되어 표시됩니다."),
                ),
            ),
          ),
      );
  }
}
