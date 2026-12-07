# 감사 atpo931-52hff7 — tp-quota-hysteresis @ ba472277

판정: 높음 0 · 중간 1 · 낮음 2. 착지 전에 중간 1건을 고쳐야 한다.

대상 커밋 `ba472277fa978f2093f98ff2b0f9a49313e1d7f2` (`fix(quota): hold a window that crossed the switch threshold through a sub-point dip`). 사본 HEAD와 원 워크트리 읽기 모두 이 커밋이고, 사본 `git status --short`는 비어 있다. 1차 감사다. 코드는 고치지 않았다. 전체 `herdr-verify.sh`와 `npm test`는 돌리지 않았다. 이 세션은 Grok 4.7이다.

## 확인함

지시 (1)의 히스테리시스는 저장 숫자를 임계 위에 남겨, 선택·`isUsableView`·`getStatus().usable`이 같은 숫자를 읽는다. 화면은 그 판정을 그대로 쓴다. 하단 줄 `src/hud/render.js:170`, CLI 상태 `src/index.js:3902`, TUI `src/tui.js:1097`의 `isUsableView`, 원격 `src/remote.js:148`.

`test/quota-hysteresis.test.js`를 이 사본에서 다시 돌렸다. 2개 통과, 실패 0, 41ms. 서버는 안 띄웠다.

origin/main 사본(`/tmp/audit-hyst-bSvcPx/old`, `holdUtilization` 없음)에서 같은 순서:

```
{"afterHighAvailable":false,"storedAfterDip":0.989,"afterDipAvailable":true}
```

이 커밋 사본(`/tmp/audit-hyst-bSvcPx/new`):

```
{"afterHighAvailable":false,"storedAfterDip":0.9903,"afterDipAvailable":false}
```

0.9903은 한도, 같은 리셋의 0.989는 저장값 0.9903으로 한도 유지, 여유(0.01)보다 0.001 아래는 사용 가능, 리셋이 지나면 사용 가능. 시험이 이 넷을 본다. 0.30 capacity 429는 그룹을 안 묶는다(`test/server-agy.test.js:250`). `switchThreshold`의 뜻, 선택 순서, 리셋이 지난 뒤 풀림은 그대로다. 여유는 `QUOTA_RELEASE_MARGIN = 0.01` 하나이고 새 설정은 없다.

표준 tokens/requests, grok, cursor는 지시의 창 밖이라 조기 return이 맞다. Codex `applyCodexQuotaWindow`는 권위 미터를 그대로 내리고, 자체 점검이 리셋 크레딧과 겹친다고 둔 그대로다. 기본 `codexResetCredits`는 `src/config.js:607`에서 꺼져 있다.

차단기 뒤에 여유 아래(0.97)가 와도 미래 `blockedUntil`은 지워지지 않는다. 재현 `held then clear drop after breaker`: weekly 0.97, blockedIn 100, available false. 지시 (2)가 리셋까지라 이 순서는 맞다. 시험 파일은 이 순서를 안 본다.

표시는 접힌 0.989가 아니라 유지된 0.9903이다. 읽는 쪽이 한 숫자를 보게 하려는 구조다.

## 중간 — 마진 안 agy 429는 창 리셋까지 남지 않는다

`src/account-manager.js:1734`, 같이 봄 `src/server.js:5144`.

지시 (2): 한도 근처(기준−0.01 이상)의 업스트림 429는, 지금 capacity로 분류되는 RESOURCE_EXHAUSTED를 포함해, 그 창이 리셋될 때까지 그 그룹을 한도로 둔다. 한도와 먼 계정의 capacity 429는 지금처럼 안 묶는다.

요청 경로는 이렇게 간다.

1. capacity이고 마진 안이면 `blockAgyGroupUntilReset`(`src/account-manager.js:1782`)이 주간 리셋으로 `blockedUntil`을 올린다.
2. 그 뒤 프로덕션은 `agyExhausted`(`src/server.js:1222`)가 짧은 RetryInfo를 `blockAgyGroup`의 `Math.max`로 얹고, `agyQuotaRefresh`가 켜져 있으면 `updateAgyQuota(..., exhaustedGroup)`을 돌린다. 프로덕션 기본은 켜짐(`src/server.js:1128`).
3. `updateAgyQuota`는 미래 블록을 먼저 복사한 다음(`1723`), 소진으로 본 창의 리셋만으로 `blockedUntil`을 **다시 대입**한다(`1734`). `Math.max(기존, …)`가 아니다. 소진 필터는 `utilization == null` 이거나 `>= switchThreshold`인 창만 본다(`1731`). 0.989는 둘 다 아니다.

재현은 `/tmp/audit-hyst-bSvcPx/new/refresh.mjs` (switchThreshold 0.99, 주간 리셋 +100시간, 5시간 리셋 +3시간, RetryInfo 5초). 시각은 2026-12-07 11:13Z 기준.

| 순서 | 저장 주간 | blockedIn | 로그의 until |
|---|---|---|---|
| capacity 다음 새로고침, 5시간 사용률 0.2 | 0.989 | 100시간 | 2026-12-11T15:13:19Z |
| capacity 다음 새로고침, 5시간 분수 생략(util null) | 0.989 | 3시간 | 앞 로그는 12-11, 대입 결과는 3시간 |
| 비-capacity 꼴(짧은 블록만, 그 다음 소진 폴드) | 0.989 | 0시간(5초) | 2026-12-07T11:13:24Z |

5시간 분수가 있는 흔한 capacity 경로는 주간 블록이 남는다. 깨지는 곳은 둘이다.

- 비-capacity(RATE_LIMIT_EXCEEDED 같은 추론 429)는 `server.js:5144`가 `verdict.capacity && nearLimit`일 때만 `blockAgyGroupUntilReset`을 부른다. 소진 새로고침 필터가 0.989를 빼서, 남는 것은 RetryInfo 5초다. 5초 뒤 주간은 그대로 0.989인데 그룹은 다시 풀린다. 재현의 available false는 그 5초가 아직 안 지나서다.
- capacity는 주간 리셋까지 넣지만, 직후 새로고침에서 5시간 `remainingFraction`이 빠지면(proto3가 0을 생략하면 util null, 기존 주석대로 소진으로 침) `1734`가 긴 블록을 5시간 리셋으로 덮어쓴다. 주간 0.989는 필터에 안 들어가 97시간이 사라진다. 그 3시간 동안은 여전히 사용 불가다.

자체 점검 20행은 «짧은 RetryInfo를 `Math.max`로 얹어 긴 리셋이 남는다»고 적었다. 그 `Math.max`는 `blockAgyGroup`(`1826`)이다. 그 다음 `updateAgyQuota` 대입은 그 값을 짧게 바꿀 수 있다. 새 capacity 시험(`test/server-agy.test.js:205`)은 `agyProxy` 기본 `agyQuotaRefresh: false`(`97`)라 응답 직후만 본다. 프로덕션 순서를 안 본다. 비-capacity 마진 시험도 없다.

고치는 방향: 소진 필터가 마진 안(floor 이상, 리셋이 미래)인 창의 리셋도 넣고, `1734`는 기존 `blockedUntil`보다 짧아지지 않게 한다. 비-capacity 마진 429도 `blockAgyGroupUntilReset`을 타게 해서, 새로고침이 실패해도 5초에 풀리지 않게 한다. 그 순서를 `agyQuotaRefresh: true`로 시험한다. 5시간 분수가 있는 capacity 경로는 이미 100시간이 남으니 그 경우를 같이 고정한다.

## 낮음 — Codex도 429 래치에 걸린다

`src/account-manager.js:1793`. 주석은 Claude 창이고, 조기 return은 agy·grok·cursor뿐이다. Codex는 공통 429(`src/server.js:5257`)에서 `latchNearQuota`를 탄다.

재현: unified7d 0.989, 래치 전 `isExhausted` false, 래치 후 true, 저장값 0.99. 이어서 권위 `updateCodexUsage` 98.9%가 0.989로 덮고 `isExhausted`는 다시 false. 그 전에 `isExhausted`가 참이면 `markRateLimited`(`5323`)가 돌고, retry-after는 `5186`에서 1초–5분으로 잘린다. `rateLimitedUntil`은 사용량 폴이 지우지 않는다. 계정은 최대 5분 스로틀된다. 리셋까지는 아니다. 기본 리셋 크레딧은 꺼져 있어 바로 크레딧을 쓰지는 않는다. 계정 정책을 켠 풀에서는 이 래치가 소진으로 보여 크레딧 길을 탈 수 있다.

지시의 창 목록에 Codex 미터는 없다. 래치의 return에 Codex를 넣으면 된다.

## 낮음 — 5시간·모델 주간·429 래치는 오르내림 시험이 없다

`test/quota-hysteresis.test.js:67`이 파일의 마지막 시험이고, Claude는 unified 7d만 본다. 5시간·모델 주간·`latchNearQuota`는 같은 `holdUtilization`(`38`)이라 동작은 그 함수로 이어진다. 시험은 그 셋을 안 돌린다. 여유와 정확히 같은 값(floor)은 유지되고, 시험은 floor보다 0.001 아래만 풀어 본다.

모델 주간은 스냅샷이 비운다(`exportQuotaState` `2727`). 재시작 직후 한 번은 보류가 없고, 다음 429의 래치가 다시 핀한다. 모델 주간을 저장하지 않는 기존 정책이다.

## 운영 장면

① 확인함. 배포 순간 스냅샷이 이미 0.989만 가지고 있으면 보류는 아직 없다. 다음 capacity 429가 `blockAgyGroupUntilReset`으로 그룹 리셋까지 막는다. 5시간 분수가 있는 새로고침은 그 100시간을 유지한다(위 표 첫 줄, `server-agy.test.js:205`는 응답 직후). 한 번 0.9903을 넘긴 값은 `export`/`import` 뒤에도 0.9903이고, 같은 리셋의 0.989 폴드도 0.9903, 블록도 남는다. 재현 `restart`: `{restored: 0.9903, blocked: true, afterDip: 0.9903, available: false}`.

② 확인함. 같은 재시작 재현이 두 번째 기동이다. 레인 시험 파일에는 스냅샷 왕복이 없고, 이 재현이 덮는다.

③ 확인함. 429 다음 폴드는 `1723`이 미래 `blockedUntil`을 복사한다. 폴드가 먼저고 0.989만 있으면 보류는 없고, capacity 차단기가 그 다음을 맡는다. 그 순서에서 비-capacity와 5시간 분수 생략은 중간 지적이다.

④ 확인함. `classifyAgy429`는 시험과 같은 `MODEL_CAPACITY_EXHAUSTED` + RetryInfo 5s 바디에서 `{capacity: true, retryDelayMs: 5000}`이다. 라이브 Google은 호출하지 않았다. `docs/specs/2026-10-10-agy-mode.md`의 할당 resetTime은 절대 ISO라, 같은 리셋 문자열이면 보류가 유지된다. 리셋이 1초만 달라지면 보류가 풀린다. 재현 `reset moved 1s`: 저장 0.989, blockedUntil null, available true. 스펙 캡처가 고정 앵커(`:33:37`)라 이 1초 차이를 운영 결함으로 단정하지 않는다.

## 자체 점검

`tp-quota-hysteresis.precheck.md`의 호출 관계, 시험 이름, `classifyAgy429` 설명은 코드와 맞다. 어긋난 곳은 20행의 RetryInfo `Math.max` 설명이고, 그게 중간 지적이다. 자체 점검의 전체 시험 1727통과는 여기서 다시 돌리지 않았다.

```hc-findings
중간	src/account-manager.js:1734	마진 안 agy 429는 창 리셋까지 남지 않는다
낮음	src/account-manager.js:1793	Codex도 429 래치에 걸려 최대 5분만 스로틀된다
낮음	test/quota-hysteresis.test.js:67	5시간·모델 주간·429 래치는 오르내림 시험이 없다
```
