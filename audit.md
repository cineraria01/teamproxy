# 감사 atp8f2p-w691n1 — tp-fix-accounts @chw-wsl, 71b57c4930dcdcdbe7d60cd2b7eb637cf9532eca

판정: **높음 0 · 중간 0 · 낮음 3** (읽기 전용 감사, 모델 Opus 5.5 · effort high)

범위: `git diff origin/main...71b57c4` — `src/account-manager.js`(+113/−113 정리), `test/account-manager-parks.test.js`(새 시험 12개), `test/test_model_recovery_gate.py`(해시 한 줄). 커밋 5개, 항목마다 하나.

## 돌려 본 것

| 명령 | 결과 |
|---|---|
| 새 시험 + 계정·큐·401·구독·토큰 갱신 관련 13개 파일(`node --test`, 감독 환경 변수 뺌) | 262개 중 261 통과, 1 실패 = `server-supervisor.test.js`의 「teamclaude run starts a missing proxy」(아래 참고 — origin/main에서도 같게 실패) |
| 서버·관문 묶음 23개 파일(reauth·server-403·codex·rotation·status-cli·tui·warmup·config·run-recovery·server-429·midstream·cursor·grok·agy·credits·404·reset-credits·cursor-openai) | **384/384 통과** |
| `python3 test/test_model_recovery_gate.py` | 해시 시험 `test_account_manager_evidence_matches_source` 통과(`sha256sum src/account-manager.js` = `8f78d9ef…7b15` = 시험의 값). 실패 2건은 두 묶음 모두 같은 `server-supervisor.test.js` 환경 실패 때문 — 그 파일을 뺀 나머지 파일은 위 표에서 전부 통과 |
| 새 시험 파일을 origin/main 사본(`git archive`)에 넣어 실행 | **12개 중 9개 실패** — 고치기 전 실패 확인. 통과 3개는 회귀 보호용(「park되지 않은 계정은 여전히 되살아남」, 「복원된 막힘은 active 계정은 여전히 막음」, 「생성자 = addAccount」) — 의도대로 |
| `eslint`(임시 사본, eslint 10.16) 바뀐 두 파일과 저장소 전체 | 오류 0 |

## 지적

### [낮음 1] 401 연쇄 되돌리기 뒤 지친 계정의 막힘이 사라진다 (`markRateLimited` 조기 반환 × server.js 되돌리기)
- 위치: `src/account-manager.js:1751-1753`(`if (!account || account.status === 'error') return;`), `src/server.js:4374-4386`(연쇄 되돌리기), `src/server.js:4929`(로그)
- 무엇: 같은 계정 A에 요청 둘이 떠 있을 때 R1의 401이 A를 park → R2의 소진 429가 `markRateLimited`를 부르지만 이제 아무것도 안 남김(`rateLimitedUntil`도 기록 안 함) → R1이 B에서도 401을 받아 되돌리기가 A를 park 전 상태(`active`)로 돌림 → **지친 A가 막힘 없이 곧바로 로테이션에 돌아옴**. 옛 코드는 throttled가 park를 덮어 되돌리기가 건너뛰어져 결과적으로 막힘이 남았다.
- 근거(서버의 되돌리기 조건을 그대로 흉내 낸 재현):
  ```
  branch: status=active rateLimitedUntil=null available=true
  main:   status=throttled rateLimitedUntil=set available=false
  ```
- 영향: 그 계정으로 간 다음 요청이 업스트림 429를 한 번 더 받고 그때 막힌다(즉시 다른 계정으로 넘어감). 격리 해제 같은 핵심 동작은 아니다. 지시문이 고치는 안으로 적은 「`rateLimitedUntil`은 그대로 기록」도 따르지 않았지만, 기록해도 되돌리기가 `active`로 돌리면 `_isAvailable`이 throttled일 때만 시각을 보므로 이것만으로는 안 덮인다. 또 server.js 4929의 「throttling Xs」 로그가 park된 계정에는 사실과 다르다.
- 고치는 방향: `markRateLimited`가 error 계정에도 `rateLimitedUntil`만 기록하고(상태는 그대로), server.js 되돌리기가 `rateLimitedUntil > now`면 `throttled`로 돌린다(server.js 레인 몫). 나중에 고쳐도 된다.

### [낮음 2] 토큰 저장을 기다리지 않게 되어, 워커 종료가 회전된 갱신 토큰 저장보다 먼저 끝날 수 있는 창이 요청 경로까지 넓어졌다
- 위치: `src/account-manager.js:1834-1836`·`2203-2218`(`_persistTokens`), `src/index.js:2056-2068`(워커 `shutdown`: `server.close` → `process.exit(0)`, 설정 쓰기 대기열을 기다리지 않음), `src/config.js:540-549`
- 무엇: 전에는 요청이 부른 갱신은 저장이 끝나야 요청이 진행해 연결이 열려 있었고, `server.close`가 그 연결을 기다렸다(최대 5초). 이제 요청은 저장 전에 끝나므로 drain·종료가 저장(설정 잠금 대기)보다 먼저 올 수 있다. 회전된 refresh token이 디스크에 안 남으면 재시작 뒤 옛 토큰 → `invalid_grant` → `refresh-failed` park → 다시 로그인 필요.
- 근거: 코드 읽기. 백그라운드 갱신 sweep 경로는 원래부터 같은 노출이 있었고(요청이 아니라 연결이 없음), 저장은 보통 ms 단위라 창은 좁다. 실제 잠금 경합 사례는 지시문에도 「미확인」.
- 고치는 방향: 워커 종료가 `_configWriteChain`(또는 진행 중 토큰 저장)을 기다린 뒤 나가게 한다 — `src/index.js`·`src/config.js` 레인 몫. 지금 착지를 막을 정도는 아니다.

### [낮음 3] 죽은 상태값 `'exhausted'`를 읽는 넷째 곳 `src/cursor-openai.js:310`이 어느 레인 몫에도 없다
- 위치: `src/cursor-openai.js:310` (`account.status === 'exhausted' ? Infinity : …`)
- 무엇: 이 레인은 지시대로 `account-manager.js`만 지웠고 `index.js:3087`·`tui.js:1045`는 그 레인이 지운다. 원 감사 보고는 「넷 곳」이라 적고 셋만 나열했는데, 남은 하나가 이 줄이고 레인 목록(server·sse·index·config·…·tui·claude-*·cmux-*·statusline)에 `cursor-openai.js`가 없다. 동작 영향은 없다(절대 참이 안 되는 갈래).
- 고치는 방향: 지휘가 아무 레인에 한 줄 정리로 넘긴다.

## 확인함 (지적 아님)

- **`_recoverSoonest` 구조 수정**: 사유 둘을 거르던 줄을 `status === 'error'` 한 판정으로 바꿨다. `git grep "status = 'error'"`로 park를 만드는 곳(구독 둘·`markAuthenticationError`·server.js `send-failed`)을 보니 시간으로 낫기로 의도된 error는 없다. `send-failed`도 이제 재시작·재가져오기로만 낫는데, CLAUDE.md 「Token keep-alive sweep」의 「request-path errors … heal only via updateAccountTokens or a restart」와 맞는다. `send-failed`는 일시 네트워크 오류(`fetch failed`·`terminated`·ECONNRESET 등)를 뺀 오류에만 붙어 드물다.
- **상태 쓰는 곳 전수**(지휘 결정 항목): `status = 'throttled'` 두 곳(`markRateLimited`, `importQuotaState`) 모두 error면 쓰지 않음. `status = 'active'` 일곱 곳은 각각 자기 증거(throttle 만료 → throttled일 때만, `_recoverSoonest` → error 제외됨, refresh 회복 → `_errorFromRefresh`, 구독 해제 두 곳, `markAccountSuccess` 쪽, `updateAccountTokens`)로만 연다. `codex-reset-credits.js:75`는 throttled만 소진으로 보므로 park된 계정에서 크레딧을 쓰지 않는다 — 그대로 맞다.
- **`importQuotaState` 조건 `a.status !== 'error'`**: 생성자가 error로 만드는 것은 구독 두 사유뿐이라 옛 `!a.subscriptionDisabled`의 상위 집합이다.
- **대기열 깨우기 셋**: `ensureTokenFresh` 회복·`updateAccountTokens` 회복·`removeAccount` 끝. `removeAccount` 뒤 `_drainWaiters`는 고정 대상이 사라진 대기자를 `canWait=false`로 바로 정리한다(시험 9). reauth(`src/reauth.js:225`)에서 회복 직후 저장 실패 시 되돌리기 전 창에 대기자가 그 계정을 받을 수 있는데, 그 창은 전에도 새 요청에 열려 있었고 토큰은 프로필 확인을 거친 것이라 새 위험이 아니다.
- **`_persistTokens`**: 콜백(`index.js:1760`)은 스스로 `.catch`한다. `_persistTokens`는 동기 throw·reject를 로그로만 남겨 처리 안 된 reject가 없다(옛 `updateAccountTokens`는 반환 약속을 버려 reject가 새어 나갈 수 있었다 — 개선). 순서: `enqueueConfigWrite`가 프로세스 안에서 FIFO로 이어 붙여, 같은 계정의 연속 갱신(두 번째 갱신이 첫 저장 전에 시작될 수 있음)도 부른 순서대로 쓰이고 `previousTokens` CAS가 맞는다. 콜백 호출 꼴(인자 셋)은 그대로.
- **`liveAccount`**: 두 판의 필드가 같은지 시험 12가 일곱 가지 꼴(oauth·apikey·agy·grok·cursor·codex 종료·조직 비활성)로 JSON 비교한다.
- **해시 갱신**: 마지막 커밋 71b57c4에서 한 번. 중간 커밋(bfe6783~5285fa0)은 해시 관문과 뒷 항목 시험(시험 파일이 첫 커밋에 다 들어감)이 실패한다 — 커밋 메시지에 밝혔고 지시문 설계대로라 지적하지 않는다.
- **CLAUDE.md**: 바뀐 동작과 어긋나는 문장 없음(「Idle re-measure」의 「not throttled/exhausted/errored」의 exhausted는 소진 일반을 뜻해 그대로 읽힌다).
- **범위**: `src/account-manager.js`와 그 시험 파일, 지시된 관문 파일만. 범위 밖 수정 없음.

## 운영 상태 점검(①~④)

- ① 깔리는 순간 쌓인 상태: 확인함 — 요청 경로 park(`auth-revoked`·`send-failed`)와 throttled는 스냅숏에 남지 않고(`exportQuotaState`는 error를 안 남김) 워커 재시작이 지우므로, 「throttled로 덮여 있던 옛 park」가 새 판으로 넘어오지 않는다. 남은 스냅숏의 미래 `rateLimitedUntil`은 생성자 park(구독 둘)에만 막히고 나머지는 전처럼 복원된다(시험 5·6).
- ② 같은 길이 두 번째 돌 때: 확인함 — 연속 토큰 갱신의 저장 순서는 FIFO 대기열로 지켜진다(위). 대기열 깨우기는 멱등.
- ③ 순서가 반대일 때: **지적(낮음 1)** — 429가 401 park 뒤에 오고 그 뒤 연쇄 되돌리기가 오는 순서. 401 park → 429 → 회복(re-import) 순서는 회복이 status를 열므로 막힘 없이 열리는데, 이는 park 중 429 정보를 버린 결과로 같은 낮음 1에 속한다.
- ④ 외부 서비스 가정: 확인함 — 새 가정 없음. 토큰 저장 경합(설정 잠금 최대 120초)은 원 감사도 「미확인」으로 적었고, 영향은 낮음 2에 적었다.

## 참고 (이 기계의 환경 — 이번 diff와 무관)

- `test/server-supervisor.test.js:795`의 「teamclaude run starts a missing proxy before launching Claude Code」가 chw-wsl에서 `Refusing to signal pid …: lifecycle identity could not be verified.`로 실패한다. origin/main 사본에서도 같은 메시지로 실패(`# fail 1`). 그 시험과 `run-recovery`의 port-move 시험이 끄지 못한 임시 설정 서버(`teamclaude-run-autostart-*`, `teamclaude-run-recovery-port-move-*`)를 남겼고 — 이 감사 동안 44개 프로세스(부모·워커 22쌍) — 감사가 끝나기 전에 그 pid를 하나하나 확인해 모두 껐다(남은 수 0). 레인의 `npm test`도 이 기계에서는 같은 실패·같은 고아 서버를 남길 수 있으니, 지휘가 이 환경 문제를 따로 다루는 것이 좋다.
