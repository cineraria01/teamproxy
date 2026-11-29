# 감사 atp90p4-eni7ic — tp-manual-switch @chw-wsl, 51592915bc53d2eedc30f97013646559406b7902 (2차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 0** — 착지해도 된다. 모델 claude-opus-5-5 · effort high.

범위: `git diff origin/main...5159291`(커밋 5개, 22파일 +1126/−145). 앞 차수 커밋 a64cd00은 rebase로 조상이 아니어서, 2차 고침은
커밋 618f9c5·14fe28d·5159291을 `git show`로 읽었다. 원 지시문 `tp-manual-switch-run.md`, 앞 보고서 `audit-atp9041-n09pz9.md`,
자체 점검 `tp-manual-switch.precheck.md`(2차 절 포함), 이어 받은 감사 `audit-atp8zzp-k029jf.md`를 먼저 읽었다.

## 앞 지적이 고쳐졌는가

| 앞 지적 | 고침 | 확인 |
|---|---|---|
| 중간 1: 다른 계정이 한도에 차거나 한 요청에서 빠지면 수동 계정을 건너뜀 | `src/account-manager.js:296` exclude 갈래가 `_manualFor(exclude, model) ?? _selectBest(...)`. `_manualFor`(2524)는 `_manualNow()`(판정 한 곳) 뒤 제외에 없고 `_isAvailable(account, model)`일 때만 수동 계정 | 고쳐짐. 시험 「another account at its cap or excluded for one request…」가 앞 감사 재현 그대로(한도 1, a2 고름, a2·a0 쥠, a2 풀어 줌 → 새 요청 a2) + 요청별 제외. 수동 계정 자신이 넘침(capped)·제외에 있으면 `eff`에 들어 있어 `_selectBest`로 감 — 규칙 3 그대로 |
| 낮음 3: 다른 계정에 묶인 회복 회전이 수동을 풂 | `rotateActiveAccount`(387)가 같은 `_manualFor` 먼저. 수동 계정 자신이 `failed`면 제외에 들어가 `_selectBest` → 391에서 풂 | 고쳐짐. 시험 「a recovery rotation away from another account keeps the pick…」(uuid-0 → a2 유지, uuid-2 → 「released: recovery rotation」 로그와 null) |
| 낮음 4: TUI에 푸는 키 없음 | `src/tui.js:800` `_doUse`: `manualView() === account`면 `releaseManual()` + 로그. 키 안내 1203이 그 줄에서 `s auto` | 고쳐짐. `manualView`는 `_manualBlock(view=true)` → `isUsableView`라 매 프레임 그려도 쓸기·로그 없음 |
| 낮음 2: 오늘 하단 줄이 저장한 priority | 코드 없음(지휘 결정) | 레인 완료 사건 줄(`~/.local/state/hc-lane/events.tsv` 05:31:29Z)에 「배포 안내: 각 기계 <풀> accounts --json의 priority 중 오늘 하단 줄이 넣은 값은 <풀> priority <n> auto로 지울 것」이 실려 있음 |

## 고침이 새로 연 길 (지적 없음)

- **호출자**: `git grep "getActiveAccount(\|rotateActiveAccount("` → exclude 갈래는 `_tryAcquire`의 `eff` 한 곳(567)뿐, 친화 이동(544)은 `null`로 불러 이 갈래를 안 탄다. `rotateActiveAccount`는 server.js:2774(`/teamclaude/rotate`, 회복 표식의 uuid) 한 곳. codex 한 계정씩 길은 `getActiveAccount`를 부르지 않음 → 영향 없음. 자체 점검의 호출자 표와 같다.
- **exclude 갈래의 부수 효과**: `_manualFor` → `_manualNow`가 `currentIndex`를 수동 계정에 맞추고, 수동 계정이 못 쓰게 됐으면 그 자리에서 풀고 다시 고른다. 옛 주석 「WITHOUT touching the sticky primary」와 글자상 어긋나지만, 수동이 있으면 `currentIndex`는 이미 수동 계정이고, 푸는 것은 규칙 2(못 쓰게 되면 풀림)를 한 박자 먼저 할 뿐이다. 수동이 없으면 `_manualNow`가 null을 바로 돌려 옛 동작과 바이트 같다(account-manager·concurrency 시험 통과).
- **모델**: exclude 갈래도 비제외 갈래(300)와 같은 `_isAvailable(manual, model)` 판정 → 한 모델만 못 받으면 그 요청만 순서로(규칙 3).
- **회복 회전 + `requireAccountUuid`**: uuid 없는 수동 계정은 제외에 들어가 풀림 — 회복 표식으로 묶일 수 없는 계정이라 맞다.
- **TUI `s` 두 번**: 첫 번째 = 풀기, 두 번째 = 다시 고르기(서버 `useAccount` 길) — 토글이며 CLAUDE.md·키 안내에 적힘. TUI의 풀기는 `this.am.releaseManual()`을 직접 부르는데, 서버 `/teamproxy/use/auto`(server.js:2153)도 같은 함수 하나만 부르므로 뜻이 같다.
- **5159291(범위 밖 파일 `src/platform.js`·`src/worker-health.js`·`test/monotonic-waits.test.js`)**: 주석·머리말 문구만 바뀌고 동작 없음. 내용은 감사 atp8zzp 낮음 1·2의 고치는 방향과 맞고(「a lock file's time」 삭제, 설정 잠금 120초는 결정으로 벽시계, 잠자기 주장 → 「재지 못함」), 그 파일의 레인 tp-monotonic-waits는 이미 origin/main에 착지(5e4ea86)해 겹치는 레인이 없다. `git grep "lock file's time\|laptop wak"` → server-cursor 시험의 네트워크 이야기 한 줄만 남음(맞음). 커밋 제목에 「이어 받음」 표시.

## 시험·검증 (작업 트리 무변경)

- `node --test test/manual-switch.test.js test/server-manual-switch.test.js test/hud-footer.test.js test/remote-client.test.js test/remote.test.js test/tui.test.js test/priority-order-truth.test.js test/hud-render.test.js test/monotonic-waits.test.js` → tests 169, pass 168, fail 0, skipped 1(원래 있던 Windows cmd.exe 전용)
- `node --test test/account-manager.test.js test/account-manager-parks.test.js test/agy-account-manager.test.js test/concurrency.test.js test/quota-freshness.test.js test/server-codex-auto-detect.test.js test/run-recovery.test.js test/claude-recovery.test.js` → tests 335, pass 335
- `npx --yes eslint@10.15.0 .` → 종료 0
- **새 시험이 고치기 전 코드에서 실패하는가**: `git archive a64cd00`을 `mktemp -d`(…/tmp.PMMDWSvFcQ)에 풀고 지금 `test/manual-switch.test.js`·`test/tui.test.js`만 넣어 돌림 → tests 72, fail 3 = 새 시험 셋(#1·#3·#4) 정확히. (1차 감사에서 origin/main 대비 manual-switch 계열 19/19 실패는 이미 확인함.)
- 저장소 전체 검증(`.claude/herdr-verify.sh`)·`npm run test:hud` 전체는 규칙대로 돌리지 않음. 자체 점검의 「npm test 1601/0, lint 0, test:hud 0」은 레인 사건 줄과 같다.

## 운영 상태 (① ~ ④, 2차 고침의 새 동작마다)

- ① 깔리는 순간 쌓인 상태: exclude·회복 회전 고침은 수동 선택이 있을 때만 움직이는데, 깔리는 순간 수동 선택은 없거나(새 기능) 스냅숏 `restoreManual`로만 생긴다(쓸 수 있을 때만) — 확인함(코드 2589). 하단 줄이 써 둔 priority는 배포 안내로 넘김 — 확인함(사건 줄).
- ② 두 번째: 넘친 요청을 쥔 채 새 요청 여러 번 → 매번 수동 계정(시험 #1), 회복 회전 두 번(다른 계정 → 유지, 수동 계정 → 풂, 시험 #3), TUI `s` 두 번(토글, 시험 #4 + 코드) — 확인함.
- ③ 순서 반대: 회복 회전이 수동 선택보다 먼저 묶인 세션에서 오는 경우가 바로 시험 #3의 uuid-0 장면 — 확인함. 새 HTTP 길·외부 순서는 2차에서 바뀌지 않음.
- ④ 외부 서비스 가정: 2차 고침에 새 외부 호출 없음 — 확인함.

## 재현 프로세스

상주 프로세스를 띄우지 않았다(시험은 모두 `timeout`으로 감싼 `node --test`). 끝난 뒤 `pgrep -fl "node --test"` → 없음. 임시 폴더는 지우지 않았다.
