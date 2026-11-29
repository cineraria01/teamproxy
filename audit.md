# 감사 atp8nzm-ufv6if — tp-fix-auth401-evidence @ b9c2a50c4995a826ef687cdbfb8425545b4fdb6b (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 4** — 착지 가능.
모델 Opus 5.5 · effort high.

## 대조한 것
- 원 지시문 `runs/tp-fix-auth401-evidence-run.md`와 지휘 「추가 결정 1」(`~/.local/share/hc-lane/briefs/tp-fix-auth401-evidence-add1.md`, 레인의 막힘 보고 00:27Z에 대한 답).
  - 규칙 1 「거절한 계정이 하나뿐」을 뺀 것(모든 거절 계정에 증거)과 Anthropic `auth-revoked` 재확인(규칙 4)은 지휘 추가 결정 가·다를 따른 것이다. 지시문 위반이 아니다.
  - 「마지막 계정은 격리하지 않음」(라)은 `hasOtherAvailableAccount`를 쓴다. 비-Anthropic 풀에는 자동 회복을 넣지 않았다(마). 명세 「Remaining limits」에 적혀 있다.
  - 걷어 낼 것으로 정한 `_authParkSeq`·`ctx.authParked`·`ctx.authCascade`·`AUTH_401_CASCADE_THRESHOLD`는 src·statusline 어디에도 남지 않았다(grep 0건).
  - 판정 코드는 `AccountManager.noteAuthAccepted`/`noteAuthUnaccepted` 한 곳에 있다. HTTP 길(`forwardRequest` 2xx·401)과 cursor h2 길(`decide`)이 둘 다 이것을 부른다.
  - `ctx.auth401`을 Set에서 Map으로 바꾸면서 쓰던 곳(`.has`, `.keys()` 펼침, `.size`)도 모두 맞췄다. `.add`나 Map을 그대로 펼치는 곳은 남지 않았다.
- 레인 기준(merge-base) 뒤로 main에 들어온 7커밋(tp-fix-remote-win)은 server.js·account-manager.js를 건드리지 않는다. 의미가 겹칠 곳도 없다.
- `test/test_model_recovery_gate.py`의 `ACCOUNT_MANAGER_SHA256 = 4f2b8aec…`는 `shasum -a 256 src/account-manager.js`와 같다.
- 지시문 「파일:」 목록 밖인 `test/token-refresh.test.js`도 고쳤다. 걷어 낸 분기(갱신 실패 계정이 유효 토큰으로 401을 받으면 auth-revoked로 다시 붙임)를 고정하던 시험이라 고칠 까닭이 맞다. 레인 보고의 「가정/결정」에도 적혀 있다.

## 돌려 본 것
- `node --test test/server-401.test.js test/server-401-storm.test.js test/server-cursor.test.js test/token-refresh.test.js test/server-codex-auto-detect.test.js test/server-supervisor.test.js` → **117 통과 · 0 실패**.
- 격리·재확인 관련 다른 시험 13파일(account-manager-parks, agy-account-manager, account-manager, codex-reset-credits, cursor-openai, hud-footer, quota-freshness, reauth, server-403, server-codex, status-cli, tui, subscription) → **280 통과 · 0 실패**.
- `npm run lint` 통과.
- **새 시험이 옛 코드에서 실패하는지**: `git archive origin/main`을 임시 폴더에 풀고 새 `test/server-401-storm.test.js`만 넣어 돌렸다 → **14개 중 10개 실패**.
  - 실패: 동시 8·16 폭풍, 계정 1개 풀, 진짜 폐기, 나쁜 계정 둘, 흔들림 꼬리 둘, 마지막 계정 보류, 재확인, 50% 흔들림.
  - 통과(옛 코드에서도 맞던 동작): 동시 2·4, 8동시 두 파도, 요청 탓.
  - 지휘가 말한 「main은 8개에서 실패」가 재현됐다.
- 띄운 프로세스: 시험 러너뿐이고 모두 `timeout`으로 감싸 끝났다. 남은 pid 없음.

## 지적

### 낮음 1 — 계정 하나뿐인 풀: 요청마다 강제 갱신이 들고, Codex `subscription-ended` 추론이 요청 길에서 사라짐
- 위치: `src/server.js:4580` 부근(401 → `ensureTokenFresh(account, true)`), `src/account-manager.js:2185`(추론은 `markAuthenticationError` 안에서만 일어남).
- 무엇: 계정이 하나뿐인 풀(지휘 말로 이 함대의 codex·agy·grok 풀 대부분)에서는 받아들일 다른 계정이 없다. 그래서 격리도, 격리에 기대던 Codex 「취소 예정일 지남 + 401 → subscription-ended」 추론도 요청 길에서는 일어나지 않는다.
  - main: 첫 401에서 격리(또는 ended 기록) → 다음 요청부터 업스트림 호출 없이 401.
  - 이 커밋: 요청마다 토큰 갱신 1회(회전·설정 쓰기 포함)와 업스트림 401 2회를 치른다.
  - 운영자가 선언한 취소일이 지나도 상태는 `active`로 남는다.
- 근거: 새 시험 「a one-account Codex pool never infers subscription-ended from request 401s」가 이 동작을 고정한다. 명세 「Kept from before」와 「Reviewed sequences 8」이 이것을 「Accepted」로 적었고, 레인 완료 보고도 「요청마다 강제 갱신 한 번」을 밝혔다.
  - 지휘의 첫 지시는 「subscription-ended 추론 … 깨지지 않게 한다」였다. 계정 1개 풀에서는 추론이 늦어지는 것이 아니라 아예 없어진다.
  - 다만 지휘의 증거 정의(다른 계정이 받아들여야 증거)에서 논리상 바로 따라 나오는 결과이고, 레인은 이를 숨기지 않았다. 그래서 낮음으로 둔다.
- 고치는 방향: 지휘가 정할 일이다. 받아들인다면 이대로 둔다. 갱신 왕복이 문제라면 덧대지 않는 방향은 둘이다.
  - (가) 강제 갱신 재시도 자체를 「직전 강제 갱신이 같은 계정에서 성공했는데도 401이었다」면 건너뛰게 한다(있는 `_refreshRetryAt`과 같은 꼴).
  - (나) 선언된 취소일이 지났다는 사실을 독립 증거 한 건으로 친다.

### 낮음 2 — 의심 표시(`_authSuspectAt`)에 만료가 없고, 그 계정의 다른 성공 증거로는 지워지지 않음
- 위치: `src/account-manager.js:2166`(`noteAuthAccepted`). 의심은 그 계정이 **프록시 요청**에 2xx를 낼 때와 `updateAccountTokens`에서만 지워진다.
- 무엇: Codex 사용량 폴 성공·완료된 추론(`markAccountSuccess`), Anthropic 탐침 2xx는 의심을 지우지 않는다. 트래픽이 거의 안 가는 계정(Codex는 주 계정 하나에 머문다)은 흔들림 한 번으로 의심을 받은 뒤 그 표시를 며칠씩 지닐 수 있다. 그 사이 서로 무관한 두 번째 흔들림이 한 번만 와도 격리된다.
  - 비-Anthropic 풀에서는 그 격리가 재시작·재가져오기 전까지 풀리지 않는다(명세 「Remaining limits」의 부분 흔들림과 같은 길이지만, 시간 간격이 아무리 커도 성립한다는 점이 명세에 없다).
- 근거: 코드 읽기. `markAccountSuccess`(account-manager.js 2128~)에는 `_authSuspectAt` 처리가 없다.
- 고치는 방향: `markAccountSuccess`에서도 `_authSuspectAt`을 지운다(한 줄 — 같은 백엔드가 그 자격 증명을 받아들인 증거다). 아니면 명세 「Remaining limits」에 한 줄을 적는다.

### 낮음 3 — cursor h2 막다른 길이 인증 실패가 아닌 경우에도 「every account failed authentication. Sign in again」을 냄
- 위치: `src/server.js:1366` — `authRefused.size && !anyUsable(tried) && !anyCapped(tried)`.
- 무엇: `tried`에는 네트워크 실패·빈 끝으로 넘긴 계정도 들어간다.
  - 순서: A가 401 → B가 네트워크 끊김(계정 상태 없이 `tried`에 들어감) → 남은 계정 없음. 이때 "every account failed authentication. Sign in again (teamcursor login)"이 나간다.
  - main은 `authParks.length && !anyUsable()`이었다. B가 쓸 수 있는 상태라 이 갈래로 오지 않고 "could not reach"로 갔다.
- 근거: 코드 읽기(1356~1385). 클라이언트 행동은 둘 다 `unauthenticated`/`unavailable` 막다른 길이라, 틀리는 것은 문구와 재시도 힌트뿐이다.
- 고치는 방향: 조건을 「`tried` 안의 모든 계정이 `authRefused`에 있거나 error」로 좁힌다(HTTP 길의 `authFailedForRequest`와 같은 꼴).

### 낮음 4 — 낡은 주석
- 위치: `src/server.js:4577~4582`. 「… mark the account 'error' so it's excluded from BOTH selection and warm-up … Without this, warm-up would keep routing client traffic to a revoked account」.
- 무엇: 이제 401 순간에는 아무도 격리하지 않으니 주석이 코드와 반대다. 바로 아래 새 주석은 맞다.
- 고치는 방향: 위 문단을 새 규칙 한 줄로 줄인다.

## 운영 상태 네 가지
1. **깔리는 순간 이미 쌓인 상태 — 확인함.** `error`/`auth-revoked`는 저장되지 않는다(quota snapshot은 error·exhausted를 일부러 빼고, `markAuthenticationError`의 auth-revoked는 설정 쓰기를 부르지 않는다). `_authSuspectAt`도 메모리에만 있다. 그래서 update·restart 직후에는 격리 0·의심 0으로 시작한다.
   - `/teamclaude/status`에 새로 붙는 `authSuspect` 칸은 배열 순서를 바꾸지 않는다. 옛 업데이터의 순서 대조, 하단 줄·상태 줄이 깨지지 않는다(hud-footer·status-cli·tui 시험 통과).
2. **같은 길이 두 번째 돌 때 — 지적(낮음 2).** 앞 흔들림이 남긴 의심이 지워지지 않고 남아, 다음 흔들림 한 번이 격리로 이어질 수 있다.
   - 재확인이 격리를 푼 뒤 그 전에 떠 있던 요청이 다시 의심을 붙이는 순서는 있지만, 격리까지 가려면 독립 증거가 하나 더 필요하다. 해는 없다.
   - 같은 요청이 2xx를 두 번 받는 경우(SSE 사전 실패 뒤 다른 계정으로 다시 보냄)는 출발 시각 울타리 때문에 증거를 두 번 세지 않는다(코드 확인).
3. **순서가 반대일 때 — 확인함.** 느린 401과 먼저 온 받아들임이 섞이는 경우를 봤다. 판정은 「401 시도의 출발 시각 > 의심 시각」뿐이라, 받아들임이 어떤 순서로 도착해도 결과가 같다.
   - R1·R2의 판정 순서를 뒤집어 손으로 따라가 봤다.
   - 시험 「flutter tail: two requests refused by a during ONE flutter」와 「8 concurrent … two waves」가 이 순서를 덮는다.
4. **외부 서비스 가정 — 확인함(근거 있음 / 한계 명시).**
   - 「폐기된 자격 증명은 탐침에 2xx를 낼 수 없다」: 탐침은 그 계정 자신의 토큰으로 보내는 실제 `/v1/messages`(max_tokens 1)다. 2xx는 추론이 받아들여졌다는 뜻이다.
   - 「요청 탓 401은 모든 계정이 같이 거절한다」: 2026-09-05 사고 기록(명세 Background — 같은 요청을 모든 계정이 401, 뒤에 탐침은 모두 200)을 근거로 한다.
   - 「일부 계정만 거절하는 요청 꼴」(베타·모델 권한)은 명세 순서 7에서 두 번 헛걸음 뒤 격리, 재확인이 되돌림으로 받아들였다. 비-Anthropic 풀에는 되돌림이 없고, 이것은 명세 「Remaining limits」에 적혀 있다.
