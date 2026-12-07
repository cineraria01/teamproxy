# 감사 보고서 — tp-herdr-hud-fable (`6056b97c54bcc05ed0186743aeb2e19c2bafac05`)

- 차수: 1차 (`atpo313-f3rjlq`)
- 대상 범위: `origin/main...6056b97c54bcc05ed0186743aeb2e19c2bafac05` (5개 파일: `src/hud/herdr-mods/src/{types.ts,pools.ts,hud.ts}`, `src/hud/herdr-mods/dist/teamproxy-hud/main.js`, `test/herdr-hud.test.js`)
- 판정: **높음 0 · 중간 0 · 낮음 0** (지적 없음)

## 1. 자체 점검(`tp-herdr-hud-fable.precheck.md`) 검증
- 존재 및 HEAD 일치 확인(`6056b97c54bcc05ed0186743aeb2e19c2bafac05`).
- `git grep`으로 `src/hud/herdr-mods/src/` 전체의 `asciiName`·`displayAccountName`·`fleetAverages`·`renderBar`·`account.name`·`modelWeekly` 참조를 교차 확인한 결과, precheck의 「같이 고침 / 안 고쳐도 됨」 분류가 사실이며 누락된 표시 자리 없음.
- 사본 작업 트리에서 검증 항목을 직접 재실행해 precheck 내용 일치 확인:
  - `node --test --import ./test/helpers/orphan-guard.js test/herdr-hud.test.js`: 5/5 통과 (29.5ms)
  - `npm run lint`: 오류 0 · 경고 0
  - `cd src/hud/herdr-mods && npm run build`: `dist/teamproxy-hud/main.js`(42.2kb)·`dist/teamproxy-workers/main.js`(20.0kb) 재생성 후 커밋된 `dist/`와 바이트 단위 일치(`git diff` 비어 있음)
  - `tsc --noEmit` (strict, 임시 스텁 `herdr.d.ts`·`gpui-kit.d.ts`): 0 errors (`TSC_OK`)
  - `~/.config/herdr-app` 미설치 확인(지시문 준수)

## 2. 원 지시문 대비 구현·시험 확인
- **Claude `Fbl` 막대 및 선택 규칙** (`src/hud/herdr-mods/src/pools.ts:498-511`, `hud.ts:477-482, 550-553`):
  - `claudeFableWindow`가 `src/hud/render.js`의 `normalize`/`barsCell` 규칙대로 `unified7dFable` → `modelWeekly["7d_oi"]` → `unified7dSonnet` → `null` 순으로 선택(`0` 포함 `Number.isFinite` 검사, `toMs` 정규화).
  - Claude 풀에서만 `Fbl` 막대를 그리고 `barW = 36`으로 조정해 3막대(`5h`·`7d`·`Fbl`) 합계 폭을 기존 `agy` 3막대(`46+46+36`)보다 20px 좁게 확보. 다른 풀(`codex`·`agy`·`grok`·`cursor`) 및 `targetHeightPx` 변경 없음.
- **FLEET 줄 Fable 평균** (`pools.ts:594-645`, `hud.ts:636-637, 708-713`):
  - `fleetAverages`에 `avgFable`·`soonFable` 추가, 꺼진 계정(`enabled === false`) 제외 규칙 유지, Claude 풀 FLEET 줄에 `Fbl` 막대(`fleetBarW = 36`) 표시.
- **계정 이름 `[…]` 표시 및 원본 이름 보존** (`pools.ts:96-105`, `hud.ts:303, 348, 407, 409, 472`):
  - `displayAccountName`이 괄호 있음(`lt-1 [cine]` → `[cine]`), 없음(`lt-1` → `lt-1`), 앞뒤 공백·안쪽 공백·빈 괄호를 안전 처리.
  - 사람에게 보이는 모든 자리(계정 줄, 끄기 확인·전환·오류·자동 복귀 알림)에 동일 함수 적용.
  - `postPoolAction` body `{ name: targetName }`, `confirmDisable.name`, `isCurrentAccount`, `isManualAccount`, `fresh.accounts.findIndex`는 원본 `account.name` 그대로 유지.
- **고치기 전 코드(`origin/main`) 실패 재현 확인**:
  - 임시 폴더에 `git show origin/main:src/hud/herdr-mods/dist/teamproxy-hud/main.js`를 꺼내 새 `test/herdr-hud.test.js` 실행 → 5/5 실패(`EXIT=1`: 헬퍼 부재, 렌더 `1.lt-1 [cine]` 및 `Fbl` 누락, 알림에 `lt-1` 노출).

## 3. 깔리는 순간의 운영 상태 점검
- ① 이미 쌓여 있는 상태: **확인함(근거)** — `scripts/install-herdr-hud.mjs:80-85`가 `dist/teamproxy-hud`를 `force: true`로 덮어쓰며, 기존 설정 파일 계정 이름은 변경하지 않고 표시 단계에서만 변환함. 구버전 프록시 응답이나 `modelWeekly: {}` 미측정 상태에서도 `claudeFableWindow`가 `{ used: null, reset: null }`을 반환해 `Fbl --` 빈 막대로 안전 렌더링됨(`test/herdr-hud.test.js:208-211, 328-335`).
- ② 같은 길이 두 번째 돌 때: **확인함(근거)** — `claudeFableWindow`·`displayAccountName`·`fleetAverages` 모두 입력 객체를 변이시키지 않는 순수 함수라 2초 주기 재폴링·재렌더에서 누적 부작용 없음. 끄기 확인 2회 클릭도 `confirmDisable.name`을 원본 `account.name`으로 비교하므로 표시 축약과 무관하게 정확히 매칭됨(`hud.ts:306-307, 515`, `test/herdr-hud.test.js:406-408`).
- ③ 순서가 반대일 때: **확인함(근거)** — `runAccountAction`이 `POST` 직전 `fetchPoolStatus`로 최신 계정 목록을 재조회해 원본 `targetName`으로 인덱스를 찾고 body에 `{ name: targetName }`을 실어 보내므로 목록 변경 직후 클릭해도 프록시의 `409 account_changed` 보호가 그대로 작동함(`hud.ts:331-345`, `test/herdr-hud.test.js:410-417`).
- ④ 외부 서비스·런타임 가정: **확인함(근거)** — 로컬 실행 중인 실제 프록시 `GET http://127.0.0.1:3456/teamclaude/status` 읽기 조회로 `accounts[0].quota.modelWeekly["7d_oi"] = {"utilization": 0.02, "reset": 1797076800000, "at": ...}`, `unified7d: 0.21`, `sessionWindowStated: false` 실제 필드를 확인함. 번들은 기존과 같은 ESM(`--format=esm --target=es2022`)에 `default` export(`TeamProxyHud`)를 유지함(이 머신에는 `herdr-app`이 없어 실제 GUI 확인·설치는 지시문대로 착지 후 지휘 맥에서 수행).

```hc-findings
```
