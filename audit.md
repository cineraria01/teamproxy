# 감사 atp8hsd-7hvka9 — tp-fix-pools @mini-m4, 75ec928d31f4983b389959034411477b452e7e36 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 2**. 감사자는 Opus 5.5 high. 범위는 `git diff origin/main...75ec928`(커밋 13개, 파일 16개, +517/−59)이고, 원 지시문 `tp-fix-pools-run.md`(본문과 추가 지시 1)와 대조했다.

## 돌려 본 것

| 무엇을 | 명령·방법 | 결과 |
|---|---|---|
| 바뀐 시험 10개 파일 (Node 26.13) | `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/{cursor-openai,grok,remote,server-401,server-agy,server-codex-auto-detect,server-codex-usage-limit,server-codex,server-cursor,server-grok}.test.js` | **169/169 통과** |
| 새 시험이 고치기 전 코드에서 떨어지는가 | `git archive origin/main`을 임시 폴더에 풀고, 시험 파일 9개만 75ec928 판으로 덮어 돌림 (작업 트리는 건드리지 않음) | **15건 실패, 138건 통과**. 지시문 항목 2·3·5·6·7·10·11·12·13·14와 GET /, 빠른 갱신 속도 시험이 모두 옛 코드에서 떨어진다 |
| Node 18 워커 죽음 (추가 지시 1) | `~/.npm/_npx/…/node@18.20.8`로 `test/server-401.test.js` | 옛 코드는 `ERR_INVALID_STATE`로 4건 실패(새 시험 「Codex 401 body cancelled by the proxy」 포함). 새 코드는 server-401·server-codex·server-cursor **58/58 통과** |
| 업스트림이 본문 중간에 끊길 때 `webBody`가 끝나는가 | `webBody`를 그대로 옮긴 재현 스크립트(헤더와 4바이트를 보낸 뒤 소켓을 끊음)를 Node 18.20.8, 20.19.0, 26.13.0에서 실행 | 세 판 모두 `errored: ECONNRESET`. 매달리지 않고, 잘린 본문을 정상 종료로 숨기지도 않는다 |
| 린트 | `npx -y eslint@9 <바뀐 src·test 파일>` | 종료 코드 0. 대조군으로 stdin에 미정의 전역을 넣으면 `no-undef` 오류를 잡았고, `ReadableStream`은 오류가 나지 않았다(globals 반영 확인) |
| 남은 프로세스 | `pgrep -fl 'teamproxy.wt/tp-fix-pools/'` | 내 셸 말고는 없음. 재현은 모두 `timeout`으로 감쌌다 |

전체 `npm test`와 `.claude/herdr-verify.sh`는 규칙대로 돌리지 않았다. 레인이 보고한 전체 결과는 1376 통과·실패 0이다.

## 지적

### [낮음] 1. 빠른 갱신 속도 시험의 핵심 단정이 느린 기계에서는 조용히 건너뛰어진다
- 위치: `test/server-codex.test.js` 「Codex fast-lane failure … retries once per codexUsageActiveMs, not per request」
  - 해당 줄: `if (Date.now() - failedAt < activeMs) assert.equal(h.wham.hits, 2, …)`
- 무엇이 틀렸나: 요청 5개와 50 ms 대기가 400 ms(`activeMs`)를 넘기면 「실패 중에는 한 번만 조회」 단정이 아예 실행되지 않는다. 그러면 시험은 아무것도 확인하지 않고 통과한다.
- 근거: 코드 읽기. 이 기계에서는 단정이 실행됐다(옛 코드에서 이 시험이 실패한 것으로 확인). 다만 부하가 큰 CI에서는 같은 결과를 보장하지 않는다.
- 고치는 방향: `codexUsageActiveMs`를 넉넉히 키우고(예: 5 s) 단정을 조건 없이 둔다. 회복 단계에서는 `account._usageRefreshAttemptAt`을 과거로 돌려 기다리지 않게 한다.

### [낮음] 2. `computeRetryAfter`를 부르는 나머지 두 곳은 아직 `getStatus()` 스냅샷을 넘겨, 모델 격리를 60초 추정으로 본다
- 위치: `src/server.js:4964`(모델 소진 뒤 continuity 대기), `src/server.js:5047`(재시도 상한 뒤의 429 `retry-after`)
- 무엇이 틀렸나:
  - 스냅샷의 `unsupportedModels`는 배열이다. 그래서 새로 넣은 `acct.unsupportedModels instanceof Map` 갈래가 이 두 곳에서는 작동하지 않는다.
  - credentialType으로 거르지도 않는다.
  - 항목 7이 짚은 두 호출(fail-fast 대기 고리와 Codex 꼴 429 본문)은 고쳐졌다. 결과로 같은 요청이라도 경로에 따라 `retry-after`가 실제 회복 시각과 60초로 갈린다. 기존 동작보다 나빠지지는 않았다.
- 근거: 코드 읽기(`grep -n "computeRetryAfter(" src/server.js`).
- 고치는 방향: 공통 `forwardRequest` 몫이므로 뒤 레인(tp-fix-server-forward)에서 같은 `accts`를 넘기게 맞춘다. 착지를 막을 일은 아니다.

## 항목별 확인함

- **[높음] 2. Codex 격리 속도 (두 번째 수정, 구조 수정)**
  - 지휘가 정한 구조대로 고쳤다. 조회 속도는 `maybeRefreshCodexUsage`가 `max(codexUsageAt, _usageRefreshAttemptAt)`로 정한다. 격리 판단 속도는 `watchCodexAuthOutcome` 한 곳에서 `startedAt`과 `_usageAuthStepAt`을 견줘 `warmupIntervalMs·0.9`에 한 걸음으로 제한한다. 예외를 덧대지 않았다.
  - 확인 재조회(`confirmCodexAuthFailure`)는 `fetchCodexUsageOnce`를 직접 불러 이 제한을 거치지 않는다. 그래서 탐지 자체는 막히지 않는다. 양성 시험 「the periodic poll cadence still escalates…」(warmupIntervalMs 100)이 이를 고정한다.
  - reload가 주기 타이머와 겹쳐도 `codexRefreshPromise` 공유와 0.9 여유 덕분에 걸음 간격은 실제로 약 1×interval이다(타이머 순서를 따져 확인).
  - `updateAccountTokens`는 streak만 지우고 `_usageAuthStepAt`은 남긴다. 다시 가져온 직후의 첫 실패가 한 주기 늦게 세어질 뿐이라 해가 없다.
- **[중간] 3. 대기 상한 7일**
  - `parseRetryAfterMs` 반환값과 `agyExhausted`(→`blockAgyGroup`)에서 자른다. grok·cursor·codex 호출부가 같은 함수를 쓴다.
  - 음수·0·지난 날짜는 여전히 0이라 5분 대체값으로 간다.
  - `toISOString` 방어는 지휘 결정대로 뒤 레인 몫이다.
- **[중간] 5. Cursor h2 401**: 격리와 `authParks` 기록은 `status !== 'error'` 안에 남기고, `failOver()`만 밖으로 뺐다. `!authCascade` 조건이 붙어 연쇄 때는 넘기지 않는다. `tried`가 반복을 계정 수로 묶는다.
- **[중간] 6. Cursor h2 PING (두 번째 수정)**
  - 지시대로 `upstreamResponseTimeoutMs`를 다시 썼다(기본 5분이라 탐지까지 5~10분). PING 간격과 ACK 기한이 같다.
  - 타이머는 `unref`했고 세션 `close`에서 지운다.
  - `!sent`이거나 콜백에 오류가 와도 상태를 되돌린다.
- **[중간] 7. 섞인 격리 fail-fast**
  - `fleetRecovery`에 `unsupportedModels.get(model)`를 넣었고, 두 호출에 credentialType으로 거른 `accts`를 넘긴다.
  - 스냅샷 대신 실제 계정 객체를 넘기면 `getStatus()`가 하던 만료 창 쓸기가 빠진다. 그래도 같은 고리에서 앞서 부르는 `hasUsable(null)`/`hasCapped(null)`가 쓸 수 있는 계정이 하나도 없을 때 모든 계정에 `_isAvailable`(→`_isNearQuota`)을 돌려 이미 쓴다. 지난 리셋값이 남아도 `consider(ms > 0)`이라 known 판정을 만들지 않는다.
- **[낮음] 10. agy 용량 재시도 몫**
  - `ctx.triedCapacity`가 새로 생긴 것이 아니라 기존 Set이다. 이 Set은 `requestExclusions`에 들어간다.
  - 다만 같은 계정이 이미 `tried429`로 선택에서 빠지므로, 계정 선택은 바뀌지 않는다.
  - 이 Set을 쓰는 4348·5321은 codex 전용이라 agy에 영향이 없다.
- **[낮음] 11. grok interval**: 1초 하한을 두고, 기한까지만 잔다. `Infinity`도 `Math.min`으로 처리된다.
- **[낮음] 12. 잘린 첫 봉투**: 조건을 `!committed && responseHeaders && streaming && agent` 하나로 합쳤다(예외 덧대기가 아님).
- **[낮음] 13·14, [개선] 17. Cursor OpenAI**
  - 64 parse 상한과 숫자 키를 넣었다. 16 MiB에서 `start*(len+1)+end`는 약 2.8e14로 2^53 안이다.
  - `offeredTools`를 프롬프트와 응답 해석 양쪽이 함께 쓴다.
  - 명세의 정규식 `\w`와 64를 맞췄다. SIGHUP·SIGINT 시험도 더했다.
- **[개선] GET /**
  - Anthropic이 아닌 풀에서는 정확히 `GET`/`HEAD /`만 막는다.
  - 원격 인증·`/teamproxy`·cursor OpenAI 분기 **뒤**에 있어, 인증 전에 정보가 새지 않는다.
- **추가 지시 1 (Node 18 워커 죽음)**
  - (가)안으로 손으로 만든 `ReadableStream`을 쓴다. `package.json`은 건드리지 않았고, `eslint.config.js` globals에 한 줄을 더했다.
  - `node:stream` import를 지운 뒤 다른 사용처가 없는지는 린트 0으로 확인했다.
- **범위**
  - 고친 파일은 지시문의 「파일:」 목록, 그 시험 파일들, CLAUDE.md(바뀐 문장만), eslint.config.js(추가 지시 1이 허락)다.
  - `test/remote.test.js`와 `test/cursor-openai.test.js`의 mtime 변경은 지휘의 「추가 지시 2」(Node 20.19 시험 2건) 몫이다. 이 지시문은 이 기계의 run 파일에 없어 원문을 대조하지 못했다. 시험만 바꾼 것이라 동작 위험은 없다.
  - `account-manager.js`·`index.js`는 손대지 않았다(지휘 결정과 맞음).

## 운영 상태 (깔리는 순간)

- **① 이미 쌓인 상태 — 확인함.**
  - 새 필드(`_usageAuthStepAt`, `_usageRefreshAttemptAt`)는 메모리에만 있어 재시작하면 비어서 시작한다.
  - 7일 상한은 새로 해석하는 값에만 걸린다. 그래서 이 기계의 스냅샷 `~/.config/team{claude,codex,grok}.quota.json`을 읽기만 해서 `*Until`/`blocked*` 값을 셌다. 7일을 넘는 값은 **0건**이다.
  - 다른 기계의 스냅샷은 보지 않았다. 남아 있다면 뒤 레인의 `toISOString` 방어가 막아야 한다.
- **② 두 번째 실행 — 확인함.**
  - 같은 계정에서 빠른 갱신과 reload가 거듭돼도 속도 제한 필드가 계정 객체에 남아 그대로 작동한다(시험 「fast-lane and reload polls never escalate」가 9회+3회를 돌린다).
  - PING 타이머는 세션마다 하나이고, 세션 `close`에서 지운다.
- **③ 순서가 반대일 때 — 해당 적음.**
  - 병합기·1분 바퀴 순서를 다루는 코드는 이 diff에 없다.
  - 뒤 레인(tp-fix-server-forward)도 `forwardRequest`의 같은 `fleetRecovery` 호출 줄을 고치면 rebase 충돌이 날 수 있다. 착지 때 양쪽을 살려 풀면 된다.
- **④ 외부 서비스 가정 — 확인함(실측).**
  - PING 수정은 Cursor 업스트림이 h2 PING에 ACK한다는 가정에 기댄다. RFC 9113 §6.7은 ACK를 의무로 정한다.
  - 실제 업스트림에도 토큰 없이 TLS h2 연결과 PING만 보내 쟀다. `agentn.global.api5.cursor.sh`는 ACK 71~73 ms, `api2.cursor.sh`는 ACK 191~193 ms였다(각 3회).
  - `GET /`는 정체를 모르는 보내는 쪽이 받는 상태가 전과 같은 404라 동작이 바뀌지 않는다(본문만 다름).
  - agy 7일 상한은 agy에서 가장 긴 정당한 대기(주간 창)와 같다.
