# 감사 atp8m61-6i7qp3 — tp-fix-server-forward @ 884b0f96ec72e3a3a81784ff8626786065e67c13 (2차, 읽기 전용)

감사: Opus 5.5 high, chw-wsl. 범위 `git diff origin/main...884b0f9` (커밋 14개, src/server.js +86, 시험 9개 파일, CLAUDE.md 2문장). origin/main(9338778)이 이 가지의 조상이다(rebase 끝남).

판정: **높음 0 · 중간 0 · 낮음 2** (둘 다 이 diff가 만든 것이 아닌 기존 문제 — 착지를 막지 않음)

---

## 앞 차수(atp8laz) 지적의 처리

| 앞 지적 | 처리 | 확인 |
|---|---|---|
| [높음] 401 연쇄 가드 도장 삭제가 동시 요청에서 풀 전체를 주차 | a05101d가 6a01b79·8d732d4의 도장 삭제를 둘 다 되돌림(지휘 결정 (가)) | `git diff origin/main...884b0f9 -- src/server.js`에서 forwardRequest 401 가드 쪽은 주석만 남고 코드는 origin/main과 같다. cursor h2(`handleCursorStream`)는 origin/main과 차이 없음. 원 지적(헛된 401 한 번)은 「고치지 않음」으로 남김 |
| (위의 시험) | 「모든 계정 401 + 동시 요청 2·4개 → 주차 0」 시험을 server-401·server-cursor에 4개 더함 | b4d0eda의 server.js(도장 삭제가 있던 판)로 돌리면 4개 모두 실패(`✖ every account answering 401 to 2/4 concurrent requests…`, `✖ every account refusing 2/4 concurrent streams…`, fail 4). 지금 코드로 10회 반복 → 10회 모두 fail 0 |
| [중간] 9338778과 합치면 동시 R 시험 실패·CLAUDE.md 충돌 | b519853이 기대값을 `{ targets: 3, measured: 3, unmeasured: [] }`로 고침. cc3bb32에서 CLAUDE.md 충돌을 양쪽 살려 풂 | range-diff로 보니 모델 404 문장에 이 가지의 「modelFallbacks chain applies to that request too」와 9338778의 「A warm-up probe gets the same verdict and mark」·`test/server-warmup-entitlement.test.js`가 함께 들어 있다. warmup.test.js 통과 |
| [낮음] 401 같은 계정 재시도에서 고정이 풀림 | 884b0f9: 재시도 직전 `if (pinned) ctx.preferredAccountUuid = account.accountUuid` | 고정 획득은 `_tryAcquire`가 그 uuid 계정만 돌려주고, 발송 전 `preferredStillEligible`가 다시 확인하므로 `account.accountUuid`는 원래 고정값과 같다. 새 시험 「a recovery-pinned request stays pinned through its 401 same-account retry」는 a05101d의 server.js로 돌리면 실패(`actual: 200, expected: 404`), 지금은 통과 |
| [낮음] `warmupIntervalMs: 0`이면 만료 임박 계정이 R 전까지 안 잼 | 고치지 않음(앞 보고도 「지금은 고치지 않아도 된다」) | 그대로 — 판정에 다시 세지 않음 |
| [낮음] reset-credits-guards 흔들림(기존) | 손대지 않음 | 아래 낮음 2 |

884b0f9가 새로 연 길: 재시도에서 고정이 되살아나므로 그 재시도도 발송 전 `preferredStillEligible`(`_isAvailable`) 확인을 다시 받는다. 사이에 계정이 못 쓰게 되면(예: 다른 요청이 주차) 예전에는 잡아 둔 자리로 그냥 보냈고 이제는 409 `no_alternative_account`로 닫힌다. 고정 요청의 첫 발송과 같은 fail-closed 규칙이라 의도에 맞다 → 지적 아님. 맨 앞 `recoveryAccount` 검사(429·고갈이면 고정 해제)도 첫 발송과 같게 다시 돈다.

## 지적

### [낮음 1] 요청 수가 계정 수보다 많은 401 폭풍에서는 요청 단위 연쇄 가드가 타이밍에 따라 풀 전체를 주차한다 — 기존 문제(origin/main 그대로), 구조 결정 필요
- 위치: `src/server.js` forwardRequest 401 가드(`ctx.auth401`·`ctx.authParked`, 4630~4660 부근), cursor h2 `handleCursorStream`의 같은 가드
- 무엇: 가드가 요청 하나 안의 증거만 본다. 요청마다 다른 요청이 이미 주차한 계정은 세지 않으므로, 요청이 많으면 어떤 요청은 연쇄를 판정하기 전에 쓸 계정이 바닥나 자기 주차를 되돌리지 못한다.
- 근거: 레인 커밋 a05101d 본문(「8 대 6이면 origin/main도 storm.mjs 10회 중 5회 풀 전체 주차」)과 새 시험 주석에 적혀 있다. 이 감사에서 다시 재현하지는 않았다(부하 재현 금지). 이 diff가 만든 결함이 아니고 되돌린 뒤 상태는 origin/main과 같다.
- 고치는 방향: 같은 가드를 세 번째로 고치는 일이 되므로 덧대지 말고 지휘가 구조를 정한다(예: 짧은 창 안의 풀 전체 401을 프로세스 단위로 보는 판정). 레인은 커밋 본문에 「지휘에 올림」이라고 적었다 — 지휘가 받았는지 확인할 것.

### [낮음 2] `server-codex-reset-credits-guards`의 「a lagging authoritative meter … cannot trigger a second credit」가 부하 아래에서 한 번 실패 — 기존 흔들림
- 근거: 8개 파일을 한 번에 돌린 첫 실행에서 이 하나만 실패(1191ms). 그 파일만 3회 다시 돌리면 3회 모두 22/22 통과. 앞 감사도 origin/main 사본에서 8회 중 2회 실패를 쟀다. 이 diff의 리셋 표식 비교(a039549)가 고친 「frozen clock」 경우와는 다른 시험이다.
- 고치는 방향: 시간 예산에 기대는 시험을 따로 보는 레인에서.

## 확인함(지적 없음)
- **바뀐 시험 실행**(작업 트리 그대로): `node --test` server-401·server-cursor·server-rotation·server-anthropic-model-404·warmup·warmup-oauth-usage·remote → tests 133 · pass 133 · fail 0. reset-credits-guards 단독 3회 → 22/22씩.
- **lint**: `npx eslint@10.15.0 src/server.js test/server-401.test.js test/server-cursor.test.js test/server-rotation.test.js test/warmup.test.js` → 출력 없음(LINT-OK).
- **나머지 커밋**(1~10): range-diff에서 앞 차수와 같은 내용(`=`)이고 앞 감사가 확인했다 — 배경 사용량 조회 갱신 제거, 모델 404 첫 요청 대체, 복구 고정 막이, 고정 요청 continuity 대기, 리셋 표식 비교, 쿼리 붙은 제어 경로, 원격 동작 이름 대조(409), R 겹침 합류.
- **작업 중 발견해 함께 고침**(b4d0eda): 표시와 실패 시험이 있었고, 내용은 a05101d가 되돌렸다. 남은 것은 시험뿐이며 그 시험도 a05101d에서 폭풍 시험으로 바뀌었다.
- **범위**: 지시문 「파일: src/server.js」와 그 시험 파일, CLAUDE.md 해당 문장만. 다른 레인 파일(account-manager.js 등)은 이 가지 diff에 없다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 이번 차수의 바뀐 것(고정 되살림, 도장 삭제 되돌림)은 요청 하나의 메모리 상태(`ctx`)만 다룬다. 재시작 뒤 남는 것이 없다(확인함, 코드).
- ② 두 번째 실행: 401 재시도는 `ctx.authRetried`로 계정마다 한 번뿐이라 되살린 고정이 두 번 다시 살아나지 않는다(확인함, 코드 4603).
- ③ 순서가 반대: 9338778이 먼저 들어간 것은 rebase로 풀었고(조상 확인, 합친 시험 통과). tp-fix-remote-win이 name을 보내는 쪽보다 먼저 깔려도 name 없는 요청은 번호로 동작한다(앞 차수 확인, 바뀐 것 없음).
- ④ 외부 서비스 가정: 「업스트림이 잠깐 모든 계정에 401을 줄 수 있다」는 명세 `docs/specs/2026-09-05-auth-401-cascade-guard.md`의 실제 사고 기록을 근거로 한 시험이다. 요청이 계정보다 많은 경우는 낮음 1.

## 쓴 임시 폴더(지우지 않음)
- `/home/ciner/.hctmp.noindex/7csjaH/tmp.txQV3A7GQM`: 884b0f9 사본 + a05101d의 server.js(고정 시험 실패 확인)
- `/home/ciner/.hctmp.noindex/7csjaH/tmp.6I5Gy5a20q`: 884b0f9 사본 + b4d0eda의 server.js(폭풍 시험 실패 확인)

띄운 node 프로세스는 모두 `timeout`으로 감쌌고 끝났다(`pgrep -fl` 결과는 자기 셸뿐).
