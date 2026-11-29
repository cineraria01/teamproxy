# 감사 atp8ous-d3o4ia — tp-footer-model-route @ 610513e7ca56731bf92824d322ac318a3c402bb5 (1차, 읽기 전용)

감사자 모델: Opus 5.5 (claude-opus-5-5). 범위: `git diff origin/main...610513e` (11개 파일, +217/−11).

## 판정: 높음 0 · 중간 0 · 낮음 2

## 돌려 본 것
- 바뀐 범위 시험 (610513e 작업 트리): `node --test test/model-route-status.test.js test/hud-render.test.js test/remote.test.js test/priority-order-truth.test.js test/hud-statusline.test.js test/hud-footer.test.js test/app-json.test.js` → **99개 중 99 통과**, 실패 0.
- 새 시험이 옛 코드에서 실패하는지: `git archive origin/main`을 mktemp 폴더에 풀고 새 시험 두 파일만 덮어 실행 → 골든 1개 통과, **새 시험 8개 모두 실패**(고치기 전 빨간색 확인).
- 린트: `npx eslint@10.15.0`로 바뀐 src·test 파일 → 오류 0.
- 게이트 해시: `shasum -a 256 src/account-manager.js` = `f972a2bc…8908`, `test/test_model_recovery_gate.py`의 고정값과 같음.
- 탐침 스크립트(임시 폴더, AccountManager만 씀, 서버 없음): `modelRoutes()`가 말하는 갈 곳과 실제 `getActiveAccount(null, model)` 결과를 7가지 경우로 비교(아래 지적의 근거).

## 지적

### 낮음 1 — 주간 창(7d_oi) 경로가 후보 계정의 모델별 미지원 표시를 보지 않는다
- 위치: `src/account-manager.js` `modelRoutes()` 안 weekly 경로의 `serves: a => this.isUsableView(a) && !this._isWindowNear(a, label, now)` (≈2537줄)
- 무엇이 틀렸나: 창 경로는 모델 없이 계산하므로, 후보가 그 창의 모델(fable/mythos)에 대해 `unsupportedModels` 표시를 가졌어도 「Fbl here」로 고른다. 실제 요청(`_isAvailable(a, 'claude-fable-5-1')`)은 그 후보를 거른다.
- 근거(탐침): 주 계정 lt-3의 7d_oi 소진 + lt-1에 `claude-fable-5-1` 미지원 표시 →
  `2 weekly, lt-1 unsupported fable | route: ["lt-1"] | real: lt-6`
- 운영에서 걸리는 모양: Mythos 5.2를 받는 계정이 하나뿐인데(지금 6개 중 1개) 그 계정이 주 계정이면서 Fable 창을 다 썼을 때, 화면은 「Fbl here」를 Mythos를 못 받는 계정에 그리고 Mythos 요청은 실제로 갈 곳이 없다(404/429). 주 계정이 Mythos 미지원 표시를 가진 지금의 사용자 신고 상황은 별도 `unsupported` 경로가 정확히 그린다(탐침 6: 두 경로 모두 lt-1).
- 고치는 방향: 창 경로의 `serves`에 「다른 계정들에 미지원 표시가 있는 그 창 라벨의 모델」을 모아 각각 `isUsableView(a, model)`로 경로를 내거나, 창 경로를 표시된 모델마다 쪼갠다. 지금 지적 범위에서는 셈법 주석(shortcut)에 이 한계를 적는 것만으로도 충분하다.

### 낮음 2 — 시간이 지난 쓰로틀(아직 'throttled' 상태)인 계정을 경로가 빼지만 실제 선택은 그 계정을 되살려 쓴다
- 위치: `isUsableView`의 `account.status === 'active'` 조건 (≈2510줄), `modelRoutes()`의 shortcut 주석에 이미 적혀 있음.
- 근거(탐침): Mythos 미지원 주 계정 + lt-1 `throttled`, `rateLimitedUntil` 1초 전 →
  `3 mythos, lt-1 lapsed throttle | route: ["lt-6"] | real: lt-1` (실제 쪽은 `rate limit expired, marking active` 로그 뒤 lt-1).
- 영향: 다음 `_isAvailable` 호출(요청 한 번)이 상태를 고치면 다음 2초 폴링부터 맞게 보인다. 잠깐의 어긋남이라 낮음. 주석에 한계가 적혀 있어 시행 규칙(shortcut 표기)은 지켰다.
- 고치는 방향: `isUsableView`가 「throttled이지만 until이 지남」을 active로 읽게(부작용 없이) 하면 된다. 다만 `priority-order-truth` 시험이 `_isUsableNow`와의 일치를 고정하므로 두 함수를 함께 본다.

## 참고 (판정에 넣지 않음)
- 용량 쿨다운(`capacityCooldown`)은 `src/server.js` `noteCapacityRejection`에서 Codex 경로만 설정한다 → Claude 풀에는 생기지 않아, 지시문의 「용량 쿨다운」 경로를 싣지 않은 것은 결함이 아니다. 다만 `getActiveAccount` 주석(「its capacity cooldown: route just this request」)과 달리 모델 없는 `_isAvailable(current)`는 어느 모델이든 쿨다운이 있으면 false라 주 계정이 통째로 옮겨진다(탐침 5) — 옛 동작, 이 diff 밖, Codex 쪽 일.
- origin/main이 레인 기준(e8e1dcb) 뒤로 7738e8a(tp-fix-auth401-evidence)만큼 나갔다. `git merge-tree` 결과 `CLAUDE.md`·`src/account-manager.js`는 자동 병합, **`test/test_model_recovery_gate.py`의 해시 한 줄만 충돌**. 착지 rebase 때 병합된 account-manager.js의 해시로 다시 맞춰야 한다(지시문 4항이 정한 절차).
- `src/index.js`(다른 레인 파일) 수정은 `machineCommand`의 `status --json`에 `modelRoutes` 한 줄 — 지시문 1항이 `status --json`에 같은 값을 요구하므로 필요한 최소 수정. 글 출력 `teamclaude status`는 손대지 않음(지시문대로).

## 확인한 것
- 부작용 없음: `_selectBest`에 넣은 `available` 판정자·정렬 도우미(`_weeklyResetTime` 등)·동점 고르기(`tied.find(a => a.index > currentIndex)`)는 모두 읽기만 한다. 시험이 100회 호출 뒤 로그·`currentIndex`·창 값 불변을 고정. `isUsableView(account)` 모델 없는 호출은 옛 식과 같음(`_isCapacityCooling(account, null)`).
- 신원: `modelRoutes`는 `includeIdentity`일 때만(`getStatus()`만 부르면 `undefined` — 시험 있음). `/teamproxy/status`는 이미 이름을 싣는 길이라 노출 범위가 늘지 않는다.
- 다른 풀: `primary.provider !== 'anthropic'`이면 `[]`(시험 있음).
- 화면: 꼬리표는 행 맨 끝, 하단 줄은 `fitLine`으로 폭에 맞춰 자르고 autowrap을 끈다(`src/hud/footer.js` 137·173줄) → 좁은 칸에서 꼬리표부터 잘림. 칸 없는 응답·빈 목록은 골든과 같음(시험 있음, 골든 92벌 통과).
- 클라이언트 모드: `fromRemote`가 `modelRoutes`를 넘김(시험 있음). 상태 줄은 `loadClaudeStatus` → `fetchStatus`(신원 헤더 `x-teamcodex-status-identity: 1` 보냄, render.js 725줄) → 값이 실제로 닿는다.

## 운영 상태 ①–④
- ① 깔리는 순간 쌓인 상태: 옛 프록시(칸 없음)에 새 render.js → 지금처럼 그림(시험). 새 프록시에 옛 `~/.claude/teamclaude-render.mjs` → 모르는 칸 무시. 복원된 quota 스냅숏의 `unsupportedModels`는 저장되지 않으므로(메모리 표시) 재시작 직후엔 경로 없음 → 첫 404 뒤 생김. 확인함(근거: 시험 + `modelRoutes`가 메모리 값만 읽음).
- ② 두 번째 이후: 2초마다 불려도 상태를 바꾸지 않음(100회 시험). 표시가 풀리면 경로가 사라짐(시험). 확인함.
- ③ 순서 반대: 옛 서버 `status --json`이 칸을 안 주면 `data?.modelRoutes ?? []`, `buildTeamproxyStatus`도 `?? []`. 원격 쪽이 옛 판이면 `fromRemote`가 칸을 만들지 않음. 확인함(근거: 코드 + app-json·remote 시험).
- ④ 외부 서비스 가정: 없음(Anthropic 응답 모양은 기존 404/credits 표시 경로가 정하고 이 diff는 그 표시를 읽기만 함). 해당 없음.
