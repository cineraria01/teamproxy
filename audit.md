# 감사 atp8laz-5ov0ok — tp-fix-server-forward @ 04a65a1a73ddbd58775b3555fff37badc1969bf6 (1차, 읽기 전용)

감사: Opus 5.5 high, chw-wsl. 범위 `git diff origin/main...04a65a1` (커밋 11개, src/server.js +88, 시험 8개 파일, CLAUDE.md 2문장).

판정: **높음 1 · 중간 1 · 낮음 3**

---

## 지적

### [높음] 401 연쇄 가드: 「이미 error인 계정에서 401을 받으면 도장을 지움」이 동시 요청에서 가드를 무력화한다 — 2026-09-05 사고(풀 전체 주차)가 다시 열림
- 위치: `src/server.js:4531-4533`(forwardRequest, 커밋 6a01b79), `src/server.js:1479-1481`(cursor h2 `handleCursorStream`, 커밋 8d732d4 「작업 중 발견해 함께 고침」, 같은 꼴)
- 무엇이 틀렸나: R2의 401을 「독립된 두 번째 거절」로 보고 R1이 남긴 `_authParkSeq`를 지운다. 그런데 R2의 401도 R1과 똑같이 **요청 쪽 원인**일 수 있다. `docs/specs/2026-09-05-auth-401-cascade-guard.md`의 사고는 업스트림이 잠깐 모든 계정에 401을 준 경우였고, 실제 운영에서는 여러 터미널의 요청이 동시에 떠 있다. 이때 다음 순서가 된다.
  1. R1이 a를 격리한다.
  2. 같이 떠 있던 R2..Rk가 a에서 401을 받고 도장을 지운다.
  3. R1이 b에서 연쇄를 판정해도 a를 되돌리지 못한다.
  4. R2..Rk도 각자 b, c…에서 「첫 401」을 받아 격리하고, 서로 도장을 지운다.

  결과는 풀 전체 주차다. 요청 길의 auth-revoked 격리는 재가져오기나 재시작 전에는 풀리지 않는다.
- 근거(재현, 확인함): 업스트림이 모든 계정에 20ms 뒤 401을 주고 계정은 6개다(a~f, refresh는 없는 것으로 바꿔 끼움). 동시 요청 N개를 보낸 뒤 주차된 계정을 셌다. 스크립트는 `/home/ciner/.hctmp.noindex/OikOPf/tmp.SvRDwenr4n/s/storm.mjs`.
  ```
  [old]    N=2 parked=-              N=4 parked=-          N=8 parked=-
  [new]    N=2 parked=a,b            N=4 parked=a,b,c,e    N=8 parked=a,b,c,d,e,f
  [merged] N=1 parked=-  N=2 parked=a  N=8 parked=a,b,c,d,e,f   (origin/main 9338778 + 이 가지)
  ```
  - 구 코드는 동시 요청 8개에서도 0개를 주차한다. 새 코드는 6개를 모두 주차하는데, 이것이 바로 명세 「Incident」의 모양이다.
  - 명세의 합격 기준 1(「한 요청에 모든 계정이 401 → 0개 주차」)은 요청 하나일 때만 지켜지고, 동시 요청에서는 깨진다.
  - 새 시험(`server-401` 「a cascade does not revive an account another request also saw reject」)은 R2가 b에서 **200**을 받는 경우만 본다. 모든 계정이 401인 동시 경우는 덮지 않는다.
- 원 지적의 무게: 원래 감사 지적은 [낮음]이었다(「스스로 회복하지만 헛된 왕복이 생긴다」). 그 낮음을 고치면서 관측된 사고를 다시 열었다.
- 고치는 방향(둘 가운데 하나):
  - (가) 두 커밋(6a01b79·8d732d4)의 도장 삭제를 되돌리고 원 지적은 「고치지 않음」으로 둔다. 비용은 헛된 401 한 번이다.
  - (나) R2의 401을 확인으로 치는 것은 **R2가 다른 계정에서 받아들여졌을 때**(2xx로 끝남)만으로 한다. 예: R2의 ctx에 「확인한 계정」을 모아 두고, R2가 연쇄 없이 성공해 끝날 때 그 계정들의 도장을 지운다. 요청 원인이면 R2도 연쇄로 끝나니 확인이 무효가 된다.
  - 어느 쪽이든 「모든 계정 401 + 동시 요청 2개 이상 → 0개 주차」 시험을 server-401과 server-cursor에 더한다.
  - 같은 가드를 두 번째로 고치는 일이 되므로(일하는 원칙 4) 지휘가 구조를 정하는 것이 맞다.

### [중간] origin/main(9338778 tp-fix-probe-entitlement)과 합치면 새 시험 하나가 실패하고 CLAUDE.md가 충돌한다
- 위치: `test/warmup.test.js:710`(「two overlapping refreshQuotaAll calls report the same pass and probe once」), `CLAUDE.md`
- 무엇이 틀렸나: 이 가지가 완료를 보고한 뒤 origin/main에 9338778이 들어왔다(커밋 시각 08:33이고 원격에 보인 것은 09:00 fetch부터라, 레인의 지시문 위반은 아니다). 9338778은 R 결과에 `unmeasured`를 더했다. 그래서 새 시험의 `assert.deepEqual(r1, { targets: 3, measured: 3 })`가 합친 트리에서 실패한다. CLAUDE.md는 내용 충돌이다(src/server.js와 다른 시험 파일은 저절로 합쳐진다).
- 근거:
  ```
  git merge-tree --write-tree origin/main 04a65a1 → CONFLICT (content): Merge conflict in CLAUDE.md
  합친 트리(3295a4e): warmup ✖ two overlapping refreshQuotaAll calls … (actual에 unmeasured 있음) · 나머지 warmup-oauth-usage 16/16, server-rotation 18/18, server-401 16/16, server-anthropic-model-404 4/4, remote 17/17
  ```
- 고치는 방향: rebase할 때 CLAUDE.md의 두 문장을 양쪽 다 살린다. 시험 기대값은 `{ targets: 3, measured: 3, unmeasured: [] }`로 하거나, `targets`·`measured`만 비교하고 `r2`와 `r1`은 깊은 비교를 유지한다. 착지 검증이 잡을 것이지만 미리 적어 둔다.

### [낮음] 고정(pinned) 판정이 401 같은 계정 재시도에서는 풀린다
- 위치: `src/server.js:4422`(`const pinned = typeof ctx.preferredAccountUuid === 'string'`, 발송할 때마다 계산), `src/server.js:4423`(`ctx.preferredAccountUuid = null`)
- 무엇이 틀렸나: 고정 요청이 a에서 401을 받으면 refresh 뒤 같은 계정으로 다시 보낸다. 이때는 `preferredAccountUuid`가 이미 null이라 `pinned`가 false다. 그 재시도가 모델 404나 credits_required를 받으면 다른 계정으로 다시 보내진다.
- 근거: 코드 읽기만 했다(재현 안 함). 드문 순서다(401 → refresh 성공 → 404).
- 고치는 방향: `ctx.pinnedRequest`(요청 단위)로 한 번만 잡거나, 같은 계정 재시도 길에서 `pinned`를 넘긴다.

### [낮음] 배경 사용량 조회가 만료가 가까운 계정을 건너뛰게 되어, `warmupIntervalMs: 0`(시작 때만)이면 그 계정이 R 전까지 측정되지 않는다
- 위치: `src/server.js:1771`
- 무엇이 틀렸나: 의도(배경에서는 갱신하지 않음)와 맞고, 기본 설정에서는 문제가 없다.
  - 기본 설정에서는 시작 직후 keep-alive sweep이 한 계정씩 갱신하고, 다음 warm-up 틱(기본 5분)에서 측정된다.
  - 다만 `warmupIntervalMs: 0`이면 `listening` 때 한 번뿐인 조회가 만료가 가까운 계정을 건너뛴다. 그 계정은 스냅샷 값 그대로 남는다(message probe도 같은 까닭으로 건너뛴다).
- 근거: 코드 읽기만 했다. 운영 기계에 0을 쓰는 곳이 있는지는 확인하지 않았다.
- 고치는 방향: 나중에 sweep이 갱신에 성공하면 그 계정 하나의 사용량 조회를 부르는 정도로 고치면 된다. 지금은 고치지 않아도 된다.

### [낮음] `server-codex-reset-credits-guards`의 다른 시험 둘이 부하 아래에서 흔들린다(기존 문제, 이 diff와 무관)
- `fleet policy: an indeterminate consume (timeout) …`과 `a lagging authoritative meter …`가 이 가지에서 5번 중 1번 실패했다. origin/main 사본에서도 8번 중 2번 실패했다. 이 기계에서 다른 세션의 전체 `npm test`가 함께 돌고 있었다.
- 이 레인이 고친 「frozen clock」 경우는 고친 뒤 통과하고, 고치기 전 코드에서는 실패한다.
- 고치는 방향: 시간 예산에 기대는 시험을 따로 보는 레인에서 다룬다.

---

## 확인함(지적 없음)
- **배경 사용량 조회 갱신 제거(0784fc1)**
  - `ensureTokenFresh`를 지우고, 만료가 가까운 토큰이면 `_anthropicUsageCheckedAt` 도장 전에 `return false`한다.
  - R(`refreshQuotaAll`)·`topUpPartialQuota`·`recheckSubscriptionDisabled`는 먼저 스스로 갱신한다(2143·2238·2287줄).
  - `warm-up-oauth-usage`의 기존 시험은 그대로 통과한다(15→16).
- **모델 404 첫 요청 대체(ce99f82)**
  - 안트로픽 404 길만 탄다(`ctx.provider === 'anthropic'`). `releaseHeld()`를 부르고, tried 집합을 비우고, `retryCount` 0으로 재귀하는 것은 고르기 전 대체와 같다.
  - 고정 요청은 대체하지 않는다. 대체 사슬이 없으면 예전처럼 404다.
  - 새 시험은 옛 코드에서 실패한다(`every account answering model 404 falls back on the first request …`).
- **복구 고정 막이(ce99f82)**: 발송 전에 `pinned`를 잡는다. 시험 2개는 옛 코드에서 실패하고 새 코드에서 통과한다.
- **고정 요청 continuity 대기(8389020)**: 고정된 계정만 보고, `authFailedForRequest`로 `error`와 `auth401`을 함께 본다. 시험 3개는 옛 코드에서 약 3005ms 기다리다 실패하고 새 코드에서 통과한다.
- **리셋 표식 비교(50311f9)**
  - 발송 직전에 `resetAtDispatch`를 잡고 `!==`로 비교한다. 옛 리셋 표식이 그대로면 낡음이 아니고(전과 같음), 표식이 지워지면 `Number.isFinite`에서 걸러진다.
  - `markCapacityRecovered`는 바꾸지 않았다. 그 판단이 맞다는 것을 확인했다. 비교 대상이 `Date.now() + CAPACITY_COOLDOWN_MS`(343줄, 쿨다운 끝)라서 같은 밀리초 문제가 아니다.
  - frozen clock 시험은 옛 코드에서 실패한다.
- **쿼리 붙은 제어 경로(8c6f354)**
  - `CONTROL_PATHS` 넷만 막는다. `/teamclaude/codex/reset-credit?account=`는 그대로 둔다.
  - 저장소 안에 쿼리를 붙여 그 넷을 부르는 곳은 없다(`git grep`). `/v1/oauth/token?…`은 relay한다.
  - 새 시험은 옛 코드에서 실패한다.
- **원격 계정 동작 이름 대조(71ce56c)**: 지휘가 정한 계약 그대로다(name이 다르면 409 `{error,n,name}`, 없으면 번호로). 하단 줄(`src/hud/footer.js`)은 이미 name을 보낸다(CLAUDE.md 133줄). 새 시험은 옛 코드에서 실패한다.
- **R 겹침 합류(f58c709)**: `finally`에서 null로 되돌리니 다음 R은 새 판으로 돈다. 호출하는 세 곳(TUI의 `server.refreshQuotaAll`, `/teamclaude/reload`, `/teamproxy/reload`)이 모두 합류한다.
- **lint**: `npx eslint@10.15.0` 바뀐 파일 대상 → 출력 없음(통과).
- **바뀐 시험 8개 파일(이 가지)**: 첫 실행은 remote.test.js에서 임의 포트 충돌(`Port 46687 is already in use`, 다른 세션 시험과 겹침)로 실패했다. 다시 돌리니 reset-credits 흔들림 1건 말고 모두 통과했다.
- **작업 중 발견해 함께 고침**: 8d732d4에 그 표시와 실패 시험이 있다. 다만 내용이 위 [높음]과 같은 결함이다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태:
  - 401 도장·고정·합류 약속은 메모리에만 있어 재시작하면 비워진다.
  - `codexResetCreditResetAt`이 스냅샷에서 되살아나도, 발송 때 그 값을 잡으므로 낡음 판정이 틀리지 않는다.
  - name 없는 옛 클라이언트는 번호로 동작한다(확인함, 코드 2083줄).
- ② 두 번째 실행: `quotaReloadInFlight`가 `finally`에서 비워지니 두 번째 R은 새 판으로 돈다(확인함, 시험). 401 폭풍이 두 번째로 오면 [높음]대로 다시 주차된다.
- ③ 순서가 반대일 때:
  - 클라이언트(tp-fix-remote-win)가 먼저 깔려 name을 보내도, 옛 서버는 무시하고 번호로 동작한다. 서버가 먼저 깔리면 name 없는 클라이언트도 그대로 동작한다(확인함).
  - origin/main이 앞서 나가 있어 합칠 때 시험 하나가 실패한다([중간]).
- ④ 외부 서비스 가정:
  - 「동시 요청의 401은 서로 독립된 증거」라는 가정은 명세의 실제 사고 로그(일시적인 업스트림 401, 모든 계정)와 어긋난다([높음]).
  - 사용량 끝점이 만료된 토큰을 받지 않는다는 가정은 건너뛰기로 피했다.
  - 404 본문 꼴은 기존 판정(`isAnthropicModelNotFound`)을 그대로 쓴다.

## 쓴 임시 폴더(지우지 않음)
- `/home/ciner/.hctmp.noindex/OikOPf/tmp.SvRDwenr4n`: old·new 사본과 storm.mjs
- `/home/ciner/.hctmp.noindex/OikOPf/tmp.8rily0dJNq`: origin/main 사본(새 시험을 넣음)
- `/home/ciner/.hctmp.noindex/OikOPf/tmp.dOSyNIy4mG`: 합친 트리

띄운 프로세스는 모두 `timeout`으로 감쌌고 끝났다. 남은 node 프로세스(876039·895051 등)는 다른 세션의 `npm test`라 건드리지 않았다.
