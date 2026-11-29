# 감사 atp8uqf-7e06kw — tp-footer-client-no-session @ f8a928e209b493dd447c7ab48e220d70afdc351f

판정: **높음 0 · 중간 0 · 낮음 2** (읽기 전용, 코드 수정 없음)

범위: `git diff origin/main...f8a928e` — src/remote.js(+2), src/hud/render.js(+2), test/remote.test.js, test/hud-render.test.js, docs/install/HUD.md, CLAUDE.md. 원 지시문 `tp-footer-client-no-session-run.md`, 자체 점검 `tp-footer-client-no-session.precheck.md`를 읽고 대조함.

## 확인한 것 (근거)

- **결정 1 (같은 이름·같은 뜻)**: `buildTeamproxyStatus`의 새 칸 `fiveHourWindow: typeof q.sessionWindowStated === 'boolean' ? q.sessionWindowStated : null` — `src/app-json.js:57`의 app JSON 식과 글자 그대로 같다. 두 벌 이름 없음.
- **결정 2**: `fromRemote`는 boolean일 때만 `q.sessionWindowStated`로 옮기고, `claudeRows`/`noSessionWindow`(render.js 396·452·497)는 손대지 않음. `false`만 칸을 빼고 `true`/`null`/없음은 칸을 남긴다 — 로컬 규칙과 같다.
- **결정 3 (옛 판과 섞임)**:
  - 옛 풀 + 새 클라이언트: 칸이 없으면 `sessionWindowStated`를 만들지 않음 — 시험 `client mode: fiveHourWindow false …`가 고정(`'sessionWindowStated' in … === false`, 모든 줄 `Ses [`).
  - 새 풀 + 옛 클라이언트: `git show origin/main:src/hud/render.js`의 `fromRemote`가 읽는 칸은 `a.n/name/enabled/priority/order/rank/state/usable/end/active/modelRoutes`와 session/weekly/fable 게이지뿐 — 새 칸 무시. 옛 코드라 저장소 시험으로는 못 고정하지만 코드로 확인됨. 그 밖의 소비자: `remote-client.js:233` 글 출력(`a.session`만 읽음), 폰 화면 `HUD_HTML`(이름으로만 읽음), 키 순서를 엄격히 보는 소비자는 시험(`test/remote.test.js:322`) 하나뿐이고 같이 고침.
- **끝까지 이어지는가**: 클라이언트 모드 상태 줄은 `loadClaudeStatus` → `teamclaude status --json` → `fromRemote`(render.js 887). `remote-client.js:290`이 `accounts: data.accounts`를 그대로 넘기므로 새 칸이 상태 줄까지 실제로 닿는다.
- **결정 4 (End·요금제)**: 같은 구멍 없음.
  - End: 원격 `end = iso(a.subscription?.endsAt)`(remote.js 156)를 `fromRemote`가 `subscription.endsAt`으로 옮기고, `renewalCell`이 그것을 읽음. 없음=null=빈칸/칸 빠짐으로 로컬 규칙과 같음. (로컬의 `~` 추정일은 OAuth profile에서 오는데 원격 응답에 실리지 않음 — 버리는 것이 아니라 오지 않는 값.)
  - 요금제: 원격 `tag = a.planType`인데 Claude 계정의 `planType`은 채워지지 않음(채우는 곳은 codex·grok·cursor 경로: index.js 4917·5068, account-manager.js 2288). 로컬 요금제 칸은 `planLabel`이 `profile`만 읽음. 그래서 `fromRemote`가 `tag`를 버려도 Claude 표에서 잃는 값이 없음.
- **결정 5**: 폰 화면 코드 변화 없음, 새 칸을 읽지 않고 지금처럼 그림(remote.js 280–282).
- **결정 6**: HUD.md·CLAUDE.md에 한 줄씩. 바뀐 동작과 맞음.
- **새 시험이 옛 코드에서 실패하는지**: `git show origin/main:`으로 꺼낸 render.js·remote.js 사본(임시 폴더 `/var/folders/z_/cz9948ss3sbdv5blx9p24nlw0000gn/T/tmp.c8Z75yR4Zr`)으로 돌림:
  - `test/hud-render.test.js` → `not ok 5 - client mode: fiveHourWindow false …` (pass 4, fail 1)
  - `test/remote.test.js` (`status JSON` 두 개) → 둘 다 `not ok` (fail 2)
- **지금 코드**: `node --test test/hud-render.test.js test/remote.test.js test/remote-client.test.js test/hud-statusline.test.js` → tests 62, pass 61, fail 0, skipped 1(기존 skip). `eslint@10.15.0`(바뀐 네 파일) → 오류 없음. 저장소 전체 검증은 규칙대로 돌리지 않음(레인 자체 점검의 전체 `npm test` 1556/1552/0/4는 이 기계에서 다시 돌리지 않음).
- **범위**: 고친 파일이 모두 지시문 「파일:」 안. 범위 밖 수정 없음. `test.skip`/`.only`/TODO 없음.
- 띄운 프로세스 없음(`pgrep -fl 'tp-footer-client-no-session/'` 비어 있음).

## 운영 상태 넷

- ① 깔리는 순간 쌓인 상태: 풀 서버가 이전 판이면 칸이 없음 → 클라이언트는 `-`(지금과 같음). 시험이 덮음. 확인함.
- ② 두 번째 실행: 순수 함수의 상태 없는 변환. 상태 줄 캐시(`loadClaudeStatus`)는 `fromRemote`를 거친 결과를 그대로 저장하므로 두 번째 읽어도 같다. 해당 없음/확인함.
- ③ 순서 반대(클라이언트가 먼저 갱신 / 풀이 먼저 갱신): 결정 3의 두 경우 그대로. 위에서 확인함(새 풀+옛 클라이언트는 코드로 확인).
- ④ 외부 서비스 가정: 없음. 실제 `/teamproxy/status` 칸 이름은 진짜 `index.js server`를 띄우는 시험 `remote on: token + allowed login…`이 키 목록으로 확인함(통과).

## 지적

### 낮음 1 — 자체 점검에 지시문 결정 4(End·요금제) 결과가 없음
- 위치: `~/.local/share/hc-fill/reports/tp-footer-client-no-session.precheck.md`
- 무엇: 지시문 결정 4는 「없으면 「없음」이라고 보고에 적는다」를 요구했는데, 자체 점검에는 End·요금제 이야기가 없다(완료 보고 원문은 이 기계에서 못 봄).
- 근거: 위 「결정 4」 확인대로 실제로 구멍은 없음 → 코드 결함은 아니고 보고 누락.
- 고치는 방향: 완료 보고 또는 자체 점검에 「End·요금제: 같은 구멍 없음(까닭 한 줄)」을 덧붙인다.

### 낮음 2 (기존 결함·범위 밖 — 참고) — 클라이언트 모드 `status --json`이 `modelRoutes`를 버림
- 위치: `src/remote-client.js:290` (`{ ok, running, remote, pool, accounts }`만 내보냄)
- 무엇: `/teamproxy/status`는 `modelRoutes`를 싣고(remote.js 166), `fromRemote`도 그것을 넘기도록 되어 있고 시험(`model routes ride client mode`)도 있지만, 실제 경로인 `teamclaude status --json`(클라이언트 모드)이 그 칸을 빼서 상태 줄까지 오지 않는다. 클라이언트 모드 상태 줄에는 `no mythos-5.2`/`mythos-5.2 here` 꼬리가 나오지 않는다.
- 근거: `grep -n modelRoutes src/remote-client.js test/remote-client.test.js` → 0건. 이 diff가 만든 결함은 아니고, 이 레인의 `fiveHourWindow`는 `accounts`에 들어 있어 영향 없음.
- 고치는 방향: remote*.js 레인에서 290줄에 `...(Array.isArray(data.modelRoutes) ? { modelRoutes: data.modelRoutes } : {})`를 더하고 `remote-client.test.js`에 시험 하나.

모델·effort: claude-opus-5-5 (지시대로 감사 실행).
