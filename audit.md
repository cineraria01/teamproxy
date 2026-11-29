# 감사 atp9041-n09pz9 — tp-manual-switch @chw-wsl, a64cd0027d7dc34ab7b085df4c8003ef0bdb682b (1차, 읽기 전용)

판정: **높음 0 · 중간 1 · 낮음 3**

범위: `git diff origin/main...a64cd00`(19개 파일, +1059/−134, 커밋 0f555af·a64cd00). 원 지시문 `tp-manual-switch-run.md`와 자체 점검
`tp-manual-switch.precheck.md`를 먼저 읽고 diff, 바뀐 함수(`getActiveAccount`, `_tryAcquire`, `rotateActiveAccount`, `removeAccount`,
`_reprioritize`, `applyStartupPriority`, `getStatus`, `handleTeamproxy`, footer `act`/`useAuto`, TUI `_doUse`, `useCommand`, 원격 `clientCommand use`)와
그 호출자를 읽었다.

## 지적

### 1. [중간] 다른 계정 하나만 동시 한도에 차도 새 요청이 수동 계정을 건너뛰고 자동 순서로 감 — `src/account-manager.js:294`, `:578-582`
- **무엇이 틀렸나**: `_tryAcquire`(Claude·agy·grok·cursor 길)는 동시 한도에 찬 계정을 `capped`로 모아 `eff`를 만들고, `eff`가 비어 있지 않으면
  `getActiveAccount(eff, model)`을 부른다. `getActiveAccount`는 `exclude.size`가 있으면 맨 앞(294줄)에서 바로 `_selectBest(exclude)`를 돌려주고,
  수동 선택 검사(`_manualNow`, 298줄)까지 가지 않는다. 그래서 **수동 계정 자신은 빈 자리가 있는데** 다른 계정이 하나라도 한도에 차 있으면(또는
  그 요청에서 다른 계정 하나가 비소진 429로 제외되면) 새 요청은 자동 순서의 첫 계정으로 간다. 원 지시문 규칙 1(「있는 동안 그 계정이 주 계정」)과
  규칙 3(넘침은 *그 계정의* 동시 한도가 찼을 때만), 그리고 이 레인이 고친 `docs/install/HUD.md`의 「그 계정의 동시 요청 한도가 차서 넘친 요청 …
  그때만 다른 계정으로」와 어긋난다. 바쁜 기계(레인 5개 + 서브에이전트, 계정당 기본 한도 3)에서 흔히 생기는 장면이고, 사용자가 말한 「관리자가
  초기화한 계정을 그 자리에서 쓰기」가 바쁠 때 일부 요청만 지켜진다. (자동 주 계정에는 같은 모양이 잘 드러나지 않는다 — 자동 주 계정은 대개
  순서의 첫 계정이라 `_selectBest`가 같은 답을 낸다. 수동 계정은 정의상 순서의 첫 계정이 아니어서 이 갈래가 새로 드러난다.)
- **근거(재현)**: 계정 a·b·c(주간 리셋 a<b<c, 계정당 한도 1), `useAccount('c')` 뒤 `_tryAcquire` 세 번:
  ```
  order a,b,c
  use c true
  req1 -> c
  req2 (c full) -> a            ← 넘침: 맞음
  c freed; inflight c= 0 a= 1
  req3 (c has a free slot, a is capped) -> b  manual= c   ← 틀림: c가 비었는데 b로 감
  ```
  (재현 스크립트는 `mktemp -d` 폴더의 `repro.mjs`, 작업 트리 코드를 import만 함.) 이 레인 시험
  `test/manual-switch.test.js:95`「not released: the pick at its cap spills overflow…」는 넘친 요청(`spill`)을 **풀어 준 뒤에** `getActiveAccount()`를
  보기 때문에 이 장면을 덮지 않는다.
- **고치는 방향**: 판정을 한 곳에 두는 이 레인의 구조 그대로, `getActiveAccount`의 `exclude` 갈래에서도 수동 계정을 먼저 본다 — 예:
  `if (exclude?.size) { const m = this._manualNow(); return m && !exclude.has(m) && this._isAvailable(m, model) ? m : this._selectBest(exclude, model); }`.
  수동 계정이 넘침(`capped`)·요청별 제외에 들어 있으면 지금처럼 순서로 가고, 아니면 수동 계정. 시험: 위 재현(넘친 요청을 쥔 채 수동 계정 자리가 빈
  뒤 새 요청 → 수동 계정), 그리고 다른 계정 하나가 요청별 제외일 때도 수동 계정으로 가는지.

### 2. [낮음] 오늘 아침 하단 줄이 써 둔 `priority`가 깔린 뒤에도 남고, 폰 화면의 지우는 단추가 없어짐 — 운영 ①
- 오늘 07:38 착지한 하단 줄(af3c1db·5185919)은 Enter·숫자로 `priority top`을 **설정 파일에 저장**했다. 사용자가 그 화면을 보고 말했으니(「… 이라고
  나오는데」) 이미 눌러 본 기계가 있을 수 있다. 이 레인은 그 값을 건드리지 않고(맞는 판단 — 사람이 손으로 정한 순번과 구별할 수 없다), 대신 폰 화면의
  「자동 순서」(`priority auto`) 단추와 하단 줄의 `0`(= priority auto)을 없앴다. 깔린 뒤 그 기계에는 `#1` 배지와 바뀐 줄 순서가 그대로 남고, 지우는
  길은 CLI `<풀> priority <n> auto`·TUI `o` → `c`/`a`뿐이다. 자체 점검의 운영 장면에 이 ①이 없다.
- 고치는 방향(코드 아님): 완료 보고·배포 안내에 「배포 뒤 각 기계에서 `<풀> accounts --json`의 `priority`를 보고, 오늘 하단 줄이 넣은 값이면
  `<풀> priority <n> auto`로 지운다」 한 줄. 지휘가 배포 때 확인.

### 3. [낮음] 다른 계정에 묶인 회복 회전이 수동 선택을 풀어 버림 — `src/account-manager.js:388`
- `rotateActiveAccount(model, req, failedAccountUuid)`는 `failed`를 뺀 `_selectBest`로 다음 계정을 고르고, 그 계정이 수동 계정이 아니면 수동을 푼다.
  `failed`가 수동 계정이면 맞다(CLAUDE.md 「a recovery rotateActiveAccount away from it」). 그러나 회복 표식으로 **다른 계정 X에 묶인** 세션이 회전을
  부르면(`failed = X ≠ 수동`), 수동 계정은 멀쩡한데 순서의 첫 계정으로 옮기며 수동을 푼다. 수동을 고른 뒤에는 세션이 수동 계정으로 가므로 드문
  장면(고르기 전부터 X에 묶여 있던 회복 세션)이다.
- 고치는 방향: 수동 계정이 `exclude`에 없고 쓸 수 있으면 `next`로 수동 계정을 쓰고 풀지 않는다(1번 고침과 같은 모양). 시험 한 개.

### 4. [낮음] 서버 TUI에는 수동 선택을 푸는 키가 없음 — `src/tui.js:460`
- TUI `s`는 수동 선택을 걸지만 푸는 키(하단 줄 `0`, CLI `use auto`, 폰 「자동으로」에 해당)가 없다. 지시문은 `s`의 뜻만 맞추라고 했으니 위반은 아니고,
  TUI만 쓰는 사람은 `teamclaude use auto`를 따로 쳐야 한다. 나중에 `s`를 수동 계정 위에서 한 번 더 누르면 풀기 등으로 맞추면 된다.

## 확인한 것 (지적 없음)

- **자체 점검의 사실 여부**: 이웃 표의 호출자(`_tryAcquire`, `setEnabled`/`setPriority`→`_reprioritize`, index.js 스냅숏 복원 뒤 `applyStartupPriority`,
  config.js 714·tui.js의 `removeAccount`, server.js의 `rotateActiveAccount`·`getStatus` 호출 다섯 곳)를 `grep`으로 다시 찾았고 표와 같다. 다만 표의
  「친화 이동 조건 … 한 갈래만 더함」은 맞으나 `exclude` 갈래(지적 1)는 표에도 운영 장면에도 없다.
- **TUI 그리기**: TUI는 `getStatus`를 부르지 않고 `manualView()`(→ `_manualBlock(view=true)` → `isUsableView`)만 읽어 그리기 중 쓸기·로그가 없다.
  `getStatus`의 `_manualNow`는 요청 경로·HTTP에서만 불린다.
- **설정 무변경**: `use`·`use/auto`는 `applyAccountAction`·`hooks.onAccountAction`을 타지 않고 워커 상태만 바꾼다(server.js 2152·2188).
- **울타리**: `/teamproxy/use/auto`와 `/accounts/<n>/use`는 `isTeamproxyPath` 앞머리에 걸려 감독자의 로컬 키·원격 토큰 검사를 그대로 탄다.
  POST 아닌 요청은 404/405. `409 account_changed` 규칙이 `use`에도 먼저 적용된다.
- **한도 계정 탐침**: `useAccountNow`는 사유가 `limit`일 때만 `remeasureAccount` 1회(Claude `warmupAccount(force)`, codex/agy/cursor 사용량 조회,
  grok 없음) 뒤 다시 판정. 탐침 사이에 계정이 지워지면 `_resolveRef`가 null → `removed` 409. 꺼짐·오류·막힘·용량 대기는 재지 않는다.
- **스냅숏**: `restoreManual`은 `importQuotaState` 뒤에 불려 복원된 쿼터로 판정하고, 옛 스냅숏(`manualAccount` 없음)은 조용히 무시. 그 뒤
  `applyStartupPriority`는 수동이 있으면 아무것도 안 함.
- **codex 한 계정씩**: `_tryAcquire` singleActive 길은 `_manualNow()`로 `currentIndex`를 맞춘 뒤 앞 계정이 비워질 때까지 기다린다(시험 있음).
- **시험·린트**(작업 트리 무변경):
  - `node --test test/manual-switch.test.js test/server-manual-switch.test.js test/hud-footer.test.js test/remote-client.test.js test/remote.test.js test/tui.test.js test/priority-order-truth.test.js test/hud-render.test.js` → tests 160, pass 159, fail 0, skipped 1(`teamclaude.cmd on Windows … # cmd.exe only`, 원래 있던 건너뜀)
  - `node --test test/account-manager.test.js test/account-manager-parks.test.js test/agy-account-manager.test.js test/concurrency.test.js test/quota-freshness.test.js test/server-codex-auto-detect.test.js` → tests 211, pass 211
  - `npx --yes eslint@10.15.0 .` → 종료 0
  - 새 시험이 옛 코드에서 실패하는지: `git archive origin/main`을 임시 폴더에 풀고 `manual-switch.test.js`·`server-manual-switch.test.js`만 넣어 돌림 → tests 19, fail 19.
- **작업 중 발견해 함께 고침**: 0f555af(`test/hud/test_lifecycle.py`, 끝난 pid kill 경쟁)는 별도 커밋·제목에 「작업 중 발견」 표시가 있다. 시험 대역만 고친 것이라
  실패 시험은 해당 없음.
- 저장소 전체 검증(`.claude/herdr-verify.sh`)·`npm run test:hud` 전체는 지시대로 돌리지 않았다(레인이 착지 때 돌림).

## 운영 상태 (① ~ ④)

- ① 깔리는 순간 쌓인 상태: **지적 2**(오늘 하단 줄이 써 둔 `priority`). 옛 쿼터 스냅숏(`manualAccount` 없음) → `restoreManual(undefined)`이 false — 확인함(코드 index.js 1802, 시험 manual-switch 「restart…」).
- ② 같은 길 두 번째: 같은 계정 `use` 두 번 → 로그 없이 성공(account-manager `previous !== account`), `use auto` 두 번 → 「이미 자동」(server-manual-switch, hud-footer 기준 4), 다시 띄우기 두 번(hud-footer 「restart: …」 실제 서버 두 번 기동) — 확인함.
- ③ 순서 반대: 새 CLI·하단 줄이 옛 서버에 `use` → 404 → 「update 뒤 restart」 안내(index.js `use_unsupported`) — 확인함(코드). 갱신 순간 **이미 떠 있던 옛 하단 줄 프로세스**는 메모리의 옛 코드로 `priority top`을 계속 보낼 수 있다(그 하단 줄을 다시 띄울 때까지) — 낮음 수준이라 지적 2의 배포 안내에 함께 적으면 됨.
- ④ 외부 서비스 가정: 새 외부 호출 없음. 폰 화면은 기존 `tailscale serve` 경로·토큰 울타리를 그대로 쓴다 — 확인함(지적 없음).

## 재현 프로세스

상주 프로세스를 띄우지 않았다(재현은 `timeout 20 node repro.mjs` 한 번, 시험은 `timeout`으로 감쌈). 끝난 뒤 남은 자기 pid 없음.

모델·effort: claude-opus-5-5 / high
