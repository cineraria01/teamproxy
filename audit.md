# 감사 audit-atq3otk-4akba7 — tp-gui-scroll-jump @ 5ca5ec88955c8ed2078085011a6da3335a0dd9c7 (1차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5) · mini-m4 · 버리는 사본 `/Users/hyeongsukim/.hctmp.noindex/7qnA2z/rc`(HEAD 5ca5ec8)에서 시험. 원 작업 트리는 읽기만 함(HEAD 그대로, 변경 없음).

## 판정 요약
높음 0 · 중간 1 · 낮음 2.
고친 내용(배너 칸·오버레이 칸 고정)은 iced 0.14 원문에 맞고 회귀가 없다. 다만 **보고된 장면(배너 없이 「EGO에서 계정 찾기」 스캔 중 맨 위로 튐)의 원인을 확인하지 못했다.** 레인이 넣은 스캔 장면 시험은 고치기 전 구조에서도 스캔·갱신·토스트 단계를 모두 통과하고 배너 단계에서만 실패한다. 그래서 이 고침이 실측 장면을 없앴는지는 증거가 없다.

## 확인한 것
- diff 4파일: `views/mod.rs`(`compose_root` 분리, `[banner_slot, main_scroll]` 2칸 고정, `stack` 4칸 고정, `MAIN_SCROLL_ID`, 시험 5개), `sidebar.rs`(`SIDEBAR_SCROLL_ID`, 렌더러 제네릭 `view_with_renderer`), `install.rs`·`modals.rs`(렌더러 제네릭, 공개 시그니처 유지).
- iced 원문 대조
  - `iced_core-0.14.0/src/widget/tree.rs:57-107`: `Tree::diff`는 tag가 다를 때 노드를 새로 만들고, `diff_children_custom`은 자식을 **순서(인덱스)로만** 맞춘다. 옛 `column![main_scroll]` ↔ `column![banner, main_scroll]`이 바뀌면 0번 자리 tag가 바뀌고 scrollable 상태가 새로 생긴다. 레인의 원인 1·2는 사실이다.
  - `iced_widget-0.14.2/src/scrollable.rs`: `offset_y`는 휠·터치·스크롤바 끌기·자동 스크롤·operation(`snap_to`/`scroll_to`)으로만 바뀐다(880·953·1042·631·667줄 등). 내용이 줄어도 상태는 그대로이고 읽을 때만 잘린다(`Offset::absolute` 1702줄). 그래서 본문 scrollable 아래 내용(대시보드·카드)의 모양·높이가 바뀌어도 위치는 버려지지 않는다.
  - `widget::Id`는 0.14 `Tree::diff`에서 쓰이지 않는다. 고정 Id는 operation·시험 찾기용일 뿐이고 상태를 지키지 않는다(아래 낮음 2).
- 레인 시험을 고치기 전 구조로 되돌려 실행(사본의 `compose_root`만 옛 조건부 `column`·`layers.push`로 바꿈 → 확인 뒤 `git restore`로 원복):
  ```
  main_scroll_has_fixed_id_and_survives_update_banner_toggle ... FAILED  (before=420, after=0)
  toast_appearance_and_expiry_preserve_modal_widget_state ... FAILED   (modal input lost focus when toast appeared)
  main_scroll_survives_gemini_card_actions_and_periodic_refresh ... FAILED
     main scroll jumped at `update banner shown while busy`: expected 450, got 0
  sidebar_scroll_has_fixed_id_and_survives_busy_action_and_refresh ... ok
  empty_overlay_slots_do_not_intercept_base_clicks ... ok
  ```
  → 스캔 시작·2초 갱신·스냅샷·스캔 끝+토스트·토스트 만료·MCP 해제/등록·중계 해제/설치·항상 중계 켜기/끄기(1~7단계)는 **옛 코드에서도 통과**한다. 실패는 8단계의 배너 토글뿐이다.
- 5ca5ec8 그대로: `cargo test -p teamproxy-gui --bin teamproxy-gui` → `203 passed; 0 failed`. `cargo clippy -p teamproxy-gui --all-targets -- -D warnings` → 통과.
- 빈 칸 `column![]`: `(Shrink, Shrink)`이라 `is_void()`가 아니어서 칸이 남는다. 크기는 0×0이고 클릭을 가로채지 않는다(시험 `empty_overlay_slots_do_not_intercept_base_clicks`, `main_scroll_has_fixed_id…`의 0px 단언). 모달의 `opaque` 동작은 그대로다.
- 하드 제약: 새 OS 분기 없음, 시험에 네트워크·고정 sleep 없음(위젯 트리 직접 구동), 새 의존성 없음.
- 자체 점검(precheck) 확인: 이웃 목록(`views::view`·`sidebar::view`·`update_banner`·`toast_banner` 호출자)은 사실이다. `scrollable(` 쓰는 곳은 두 곳뿐이다. 「수정 전 실패 재현」 두 건도 사실이다(위 출력). 빠진 것: 스캔 장면 시험이 고치기 전에도 통과한다는 사실(아래 중간).

## 운영 장면
- ① 쌓인 상태: 새 판은 프로세스를 새로 띄우므로 이전 위젯 상태를 이어받지 않는다. 해당 없음을 확인했다.
- ② 두 번째: 배너가 나타났다가 숨는 두 번째 전환(`DeferUpdate`)과 토스트 등장·만료를 시험이 덮는다. 확인함.
- ③ 순서 반대: 모달이 열린 뒤 토스트가 뜨는 순서를 시험이 덮는다. 토스트가 먼저 있고 모달이 열리는 순서는 4칸 고정이라 구조상 인덱스가 움직이지 않는다. 확인함(구조, 시험 없음).
- ④ 외부 동작 가정: iced 0.14의 순서 기반 diff는 레지스트리 원문으로 확인했다(위). 반면 「실측 03:40 스캔 중 튐 = 배너 토글」이라는 가정은 근거가 없다(아래 중간).

## 지적

### 중간 — crates/teamproxy-gui/src/views/mod.rs:419 — 보고된 장면(스캔 중 튐)의 원인 미확인, 스캔 장면 시험이 고치기 전에도 통과
- 무엇이 틀렸나: 원 지시문 할 일 1은 「추정을 확인하고 실제 원인을 보고에 적는다」, 할 일 2는 「실패하는 시험부터」(스캔 시작→끝, 중계 설치, 등록, 항상 중계 토글, 2초 갱신)이다. 레인 보고가 원인으로 든 것은 (1) 업데이트 배너 토글, (2) 토스트와 모달 칸 이동, (3) 고정 Id 없음이다. 실측 장면에는 배너도 모달도 없다(카드 버튼만 누름).
- 근거: 위 「고치기 전 구조로 되돌려 실행」 결과 `main_scroll_survives_gemini_card_actions_and_periodic_refresh`의 1~7단계는 옛 코드에서도 위치 450을 지킨다. iced 원문상 본문 scrollable 위쪽 트리를 바꾸는 것은 배너 유무뿐이다(토스트는 `stack` 0번 뒤에 붙어 base를 옮기지 않는다). 그러면 실측 장면이 생기려면 스캔 사이에 업데이트 배너가 나타나거나 사라졌어야 한다. 예: 자동 업데이트가 새 판을 내려받는 동안 숨고(`banner_version`은 `is_installing()` 동안 None, `state.rs:313`) 준비되면 다시 뜸. 레인은 이것을 확인하지 않았고, 다른 경로도 찾지 못했다. precheck 「운영 장면」은 이 시험을 카드 작업 장면의 증거로 적었지만, 이 시험은 그 장면에서 고치기 전·후를 가르지 못한다.
- 고치는 방향: (a) 보고에 「배너가 없는 스캔·갱신·토스트 경로는 고치기 전 코드에서도 위치가 유지됨 — 튐은 배너 토글(업데이트 내려받기·준비·나중에) 때만 재현됨」을 분명히 적는다. 실측 당시 업데이트 상태(03:40 전후 v2.0.35 배포·자동 업데이트)와 맞아떨어지는지 지휘에 알린다. (b) 가능하면 origin/main 빌드 GUI를 임시 설정 경로로 띄워 agent-desktop으로 「내림 → 카드 버튼」을 재현해 본다. 실제 `~/.gemini`·`~/.config/teamproxy`는 건드리지 않는다. 배너 없이도 튀면 원인이 따로 있으니 그 원인을 찾아 실패 시험을 더한다. (c) 재현되지 않으면 「실측 장면 미재현」을 지휘에 넘긴다. 고침 자체(칸 고정)는 유지해도 된다.

### 낮음 — crates/teamproxy-gui/src/views/mod.rs:333 — 스캔 장면 시험이 실제 대시보드 대신 합성 화면을 씀
- `agy_root`는 `space().height(900)` + 카드 + `space`로 본문을 흉내 낸다. 실제 `dashboard::view`(Agy 페이지의 `cli_onboarding_banner`·계정 목록 등)는 렌더러가 `iced::Renderer`로 고정돼 `()` 렌더러 시험에 넣을 수 없다. 그래서 실제 페이지의 높이·모양 변화는 덮지 못한다. iced 원문상 본문 아래 변화로는 위치가 버려지지 않으므로 지금 위험은 낮다. 위 중간을 조사하다 실제 페이지 쪽 원인이 나오면 그때 `dashboard::view`도 렌더러 제네릭으로 바꿔 시험에 넣는다.

### 낮음 — crates/teamproxy-gui/src/views/mod.rs:18 — 「고정 Id 부재」를 원인으로 적은 것은 부정확
- iced 0.14 `Tree::diff`는 `widget::Id`를 보지 않는다(tree.rs 57-107). `MAIN_SCROLL_ID`·`SIDEBAR_SCROLL_ID`(sidebar.rs:12, 240)는 시험의 `ScrollProbe` 찾기와 이후 operation용으로는 쓸모가 있지만, 위치 보존의 원인도 해결도 아니다. 레인 보고의 원인 3을 「시험·operation용 표식」으로 고쳐 적으면 된다. 코드는 그대로 둬도 된다.

```hc-findings
중간	crates/teamproxy-gui/src/views/mod.rs:419	보고된 스캔 중 튐 장면의 원인 미확인 — 스캔 장면 시험 1~7단계가 고치기 전 코드에서도 통과
낮음	crates/teamproxy-gui/src/views/mod.rs:333	스캔 장면 시험이 실제 dashboard::view 대신 합성 화면을 씀
낮음	crates/teamproxy-gui/src/views/mod.rs:18	고정 widget::Id를 원인으로 적었으나 iced 0.14 Tree::diff는 Id를 보지 않음
```
