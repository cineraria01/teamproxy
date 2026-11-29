# 감사 atp8pjz-mz8xw2 — tp-fix-auth401-followup @ 280a6758ab00e5285c967b26eaff99515150ae05

감사자: Opus 5.5 (high), chw-wsl, 읽기 전용. 범위 `git diff origin/main...280a675` (커밋 2e744bb·280a675, 8파일 +255/−46).

## 판정: 높음 0 · 중간 0 · 낮음 3

## 원 지시문 대조
| 항목 | 결과 |
|---|---|
| 낮음 1 (가) 강제 갱신 한 번 | 구현됨 — `server.js:4596-4611` `_refreshUnhelpful`, 갱신이 토큰을 바꿨을 때만(`ctx.authRetried`가 Map: 계정→새 토큰). 지운 곳은 `clearAuthDoubt` 한 곳. 시험 「20 refusals cost one forced refresh」(토큰 주소 1회, 상류 21회, 받아들임·새 토큰으로 다시 켜짐) |
| 낮음 1 (나) 지난 취소일 | 구현됨 — `account-manager.js` `endIfCancellationPassed`(codex·scheduled·endsAt 있음·지남일 때만), `server.js:4632`. 날짜 모름은 증거 규칙 그대로. 시험 둘(선언 없음/날짜 모름 → 안 됨, 지남 → 첫 401에 ended·persisted 1) |
| 낮음 2 의심 표시 | 구현됨 — `clearAuthDoubt` 한 벌을 `noteAuthAccepted`·`markAccountSuccess`·탐침 2xx(`server.js:1948`)·`updateAccountTokens`가 부름. 시험 둘 |
| 낮음 3 cursor 문구 | 구현됨 — 모듈 함수 `failedAuthFor`를 HTTP 길(`authFailedForRequest`)과 cursor h2 막다른 길이 같이 씀. 시험 「A unauthenticated → B 끊김 → could not reach」 |
| 낮음 4 낡은 주석 | 두 줄로 줄임 |
| 명세·CLAUDE.md 6.5·cursor 절 | 해당 문장만 고침 |
| 게이트 sha | `test/test_model_recovery_gate.py`의 account-manager sha = 실제 `551b93be…` 일치, 스크립트 직접 실행 통과 |
| getStatus 자리(나란히 도는 레인) | 건드리지 않음 확인 |

## 돌린 것 (작업 트리 무변경)
- 브랜치: `node --test test/server-401-storm.test.js test/server-401.test.js test/server-cursor.test.js test/server-codex-auto-detect.test.js` → **83/83 통과** (storm 17건 = 기존 14 + 새 3).
- origin/main 사본(`git archive` → `mktemp -d` 폴더)에 새 시험 파일만 얹어 실행 → **77 통과 · 6 실패**: 새 시험 6건(storm 15·16·17, server-401 「after a declared end」·「one-account past its date」, cursor 「could not reach」)이 고치기 전 코드에서 실제로 실패함.
- 관련 묶음 `token-refresh·account-manager·server-codex·warmup·quota-freshness·server-warmup-entitlement·subscription·reauth·server-cursor*·cursor*` → **270/270 통과**.
- `npm run lint` → 오류 없음. `python3 test/test_model_recovery_gate.py` → 통과.
- 참고: 4파일 병렬 첫 실행에서 `server-codex-auto-detect` 「periodic poll cadence still escalates」가 한 번 실패(3초 안에 100ms 주기 폴로 격리되길 기다리는 시간 시험). 단독 6회씩 브랜치·main 모두 0 실패, 401 폴 길이라 바뀐 코드(성공 때만 도는 `clearAuthDoubt`)와 무관 — 부하 탓의 기존 흔들림으로 봄(지적 아님).

## 지적

### 낮음 1 — Anthropic OAuth 계정은 사용량 보고가 되면 탐침이 안 나가서, 의심 표시가 배경 측정으로 지워지지 않음 (명세 「Closed」가 과장)
- 위치: `src/server.js:1888-1891`(`warmupAccount`가 `refreshAnthropicUsage` 성공이면 바로 `return true`), 명세 `docs/specs/2026-09-05-auth-401-cascade-guard.md` Reviewed sequences 2 · Remaining limits.
- 무엇: 탐침 2xx의 `clearAuthDoubt`는 메시지 탐침에만 있다. `/api/oauth/usage`가 되는 계정(일반 Claude 로그인 — user:profile 범위가 있음)은 idle 재측정·R 모두 사용량 보고로 끝나 탐침이 나가지 않으므로, 트래픽이 적은 Anthropic 계정의 의심은 이번 수정 뒤에도 자기 다음 2xx까지 남는다. 명세는 2번을 「its next probe 2xx … Closed」로, 남은 한계에는 agy·grok·cursor만 적었다. 탐침으로 가는 것은 setup 토큰(범위 부족 403)·사용량 보고 실패·백오프 중인 계정뿐.
- 근거: 코드 읽기(위 줄). 새 시험 「a suspect cleared by its own known probe 2xx」는 `anthropicUsageUrl`이 없는 하네스라 탐침 길만 본다.
- 고치는 방향: 지시문은 「Anthropic 탐침 2xx」만 정했으므로 지시문 위반은 아님. 사용량 보고 2xx도 같은 자격 증명의 받아들임으로 보고 `refreshAnthropicUsage` 성공에서 `clearAuthDoubt`를 부르거나(Codex 사용량 폴과 같은 취급), 아니면 명세 남은 한계에 「사용량 보고가 되는 Anthropic 계정」을 더한다.

### 낮음 2 — Codex 사용량 폴 성공이 `_refreshUnhelpful`도 지워, 추론만 거절되는 1계정 Codex 풀은 1분마다 강제 갱신이 다시 남
- 위치: `src/account-manager.js:2163`(`markAccountSuccess` → `clearAuthDoubt`가 `_refreshUnhelpful`까지 삭제), `src/server.js:844`(폴 성공 → `markAccountSuccess`), `src/server.js:3191`·`973-978`(401로 끝난 요청 뒤에도 빠른 사용량 폴, `codexUsageActiveMs` 기본 60초에 한 번).
- 무엇: 지시문 (가)는 「요청을 받아들이거나 자격이 바뀌면 다시 한다」였다. 구현은 의심 지우기와 갱신 건너뛰기 표시를 한 함수로 묶어, `/wham/usage`가 200인데 추론이 401인 계정(요청 쪽 거절·추론 범위만 막힘 등)에서는 빠른 폴이 1분마다 표시를 지우고 → 다음 401에 강제 갱신(토큰 회전 + 설정 쓰기)이 다시 난다. 요청마다보다는 낫지만 「한 줄기에 한 번」은 아니다. 진짜 죽은 자격 증명이면 폴도 401이라 해당 없음 — 그래서 낮음.
- 근거: 코드 읽기(위 줄들). (가) 시험은 Anthropic 계정만 써서 이 길을 덮지 않는다.
- 고치는 방향: `markAccountSuccess`·탐침 2xx에서는 의심만 지우고 `_refreshUnhelpful`은 프록시 요청 2xx(`noteAuthAccepted`)와 `updateAccountTokens`에서만 지우거나, 묶음을 유지한다면 명세 「Forced refresh, once per dead credential」에 이 경우를 한 줄 적는다.

### 낮음 3 — 「갱신이 아무것도 바꾸지 않으면 표시하지 않음」은 명세에 적혔지만 시험이 없음
- 위치: 명세 「A refresh that changed nothing (failed without parking) does not set it.」, `src/server.js:4596`·`4609`(`authRetried`에 `null`).
- 무엇: 토큰 주소가 네트워크 오류 등으로 실패해(격리 없이) 자격이 그대로면 `_refreshUnhelpful`이 서지 않아 다음 요청에 다시 강제 갱신을 하는 것이 의도인데, 이를 고정하는 시험이 없다. 지금 코드는 맞게 동작한다(`get(account)`이 `null`, credential은 문자열).
- 고치는 방향: storm 시험에 토큰 주소가 500을 주는 경우 「두 요청 → 갱신 시도 2회, 표시 없음」 한 건.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함 — `_refreshUnhelpful`·`_authSuspectAt`은 메모리 전용이라 새 판 시작 때 비어 있다. 설정에 이미 「취소 예정·날짜 지남」인 Codex 계정이 있으면 첫 401(갱신 뒤)에 곧바로 `subscription-ended`로 바뀐다 — 지시문 (나)가 정한 동작이고, 완료된 응답·유효한 폴이 되돌리는 기존 규칙(`markAccountSuccess`)은 그대로.
- ② 두 번째 돌 때: 확인함 — 표시는 받아들임·새 자격으로 다시 켜지고(시험이 두 경로 모두 덮음), 자연 만료 갱신은 표시를 지우지 않지만 그 새 토큰이 받아들여지면 지워진다. `syncAccountsFromDisk`·갱신 저장기의 디스크 자격 채택은 `updateAccountTokens`를 거쳐 지운다(`config.js:824·930`).
- ③ 순서 반대(동시 요청): 확인함 — 1계정 풀에 동시 요청이 몰리면 표시가 서기 전의 첫 물결은 각자 강제 갱신을 할 수 있다(물결 크기로 한정, 기존과 같음). 표시가 선 뒤 옛 토큰으로 나간 요청의 401은 갱신 없이 넘어가는데, 현재 토큰도 거절된 상태라 손해 없음.
- ④ 외부 서비스 가정: 「새로 받은 토큰도 401이면 자격(또는 요청)이 문제」·「같은 백엔드의 폴/탐침 2xx = 그 자격의 받아들임」. 근거는 같은 bearer로 같은 호스트에 간 응답이라는 점뿐이고, 새 토큰의 전파 지연으로 잠깐 401이 나는 서비스가 있더라도 다음 받아들임에 표시가 지워져 해가 남지 않는다. 사용량 엔드포인트와 추론의 범위 차이는 낮음 1·2에 적었다.

## 범위 밖 수정
- 없음. `test/test_model_recovery_gate.py`의 sha 한 줄은 account-manager.js를 고친 데 따른 게이트 갱신(값 일치 확인).
