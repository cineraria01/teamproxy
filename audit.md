# 감사 tp-quota-hysteresis @mini-m6-1 — 42a1f8a0dcea073dae4e40bd1f4508f825ebad2d

3차 감사. 읽기 전용. 작업 트리·브랜치는 바꾸지 않음. 사본 HEAD와 원 트리가 같은 커밋.

## 앞차(6f3d9e58) 지적

| 앞 지적 | 판정 |
|---|---|
| [높음] null utilization이 hold·near 차단을 푼다 | **429 뒤 재조회(exhaustedGroup) 쪽은 안 고쳐짐.** 지휘 11:34가 그 길을 진짜 소진으로 남기라고 했는데, 이번 커밋은 철회된 11:19 ④를 넣었다. 아래 높음. |
| [중간] latchNearQuota의 explained가 다른 모델 주간까지 센다 | **고침.** `latchNearQuota`는 `*.js` `*.mjs` `*.md`에 0건. Claude 429는 측정값만 남긴다. |

## 지휘 지시

- 11:19 「추측은 agy만」: Claude `latchNearQuota` 삭제, 히스테리시스·agy 차단기 유지. **지킴.**
- 11:34 정정: `updateAgyQuota`의 exhaustedGroup 분기를 `exhausted.blockedReason = null`로 되돌리고, 생략 분수 시험의 기대를 「진짜 소진이 리셋까지 남음」으로 뒤집기. **안 지킴.**

6f3d9e58 `account-manager.js:1741`은 `exhausted.blockedReason = null`이었다. 42a1f8a0은 그 줄을 `blockedReason !== 'near'`일 때만 덮도록 바꿨다(`src/account-manager.js:1744`).

## precheck

호출부·시험 이름 매핑은 코드와 맞다. `latchNearQuota` 0건도 맞다. 빠진 판단: precheck가 11:19 ④를 이번 구현으로 적고, 11:34 되돌림과 앞차 높음(429 뒤 생략 분수가 near를 푸는 것)을 「지시가 시키지 않아 그대로」로 넘겼다. 정정 지시가 그 길을 고치라고 했다.

## 지적

### 높음 — 429 뒤 비율 생략이 near 차단을 풀어 소진 계정이 다시 나간다

- 파일: `src/account-manager.js:1744` (해제 루프 `:1748–1756`), 시험 `test/quota-hysteresis.test.js:208`
- 무엇이: 한도 근처 capacity 429는 `blockAgyGroupUntilReset`으로 `blockedReason: 'near'`를 건 뒤, `agyExhausted`가 같은 그룹으로 쿼터를 다시 읽는다(`src/server.js:5144–5145` → `refreshAgyInBackground(account, group)`). proto3가 `remainingFraction: 0`을 빼면 그 칸은 `utilization: null`이고, 주석(`src/agy.js:427–428`, `account-manager.js:1703–1704`)은 이 429 뒤 생략을 소진으로 읽는다. 그런데 `:1744`가 이유가 이미 `'near'`면 진짜 소진으로 바꾸지 않는다. 이어서 해제 루프는 유한한 사용률이 바닥 위에 없으면 near 차단을 지운다. null은 「가까이 있지 않음」이 된다.
- `blockAgyGroup`(짧은 RetryInfo)은 `blockedReason`을 건드리지 않아, 재조회가 도착할 때도 이유는 `'near'`다.
- 근거(읽기 사본, `parseAgyQuotaSummary`로 생략 칸이 `utilization: null`인 것까지 확인):

```text
parsed omitted weekly → weekly.utilization null
after near block              reason near, until 100h, usable false
after agyExhausted short block reason near, until 100h, usable false
after omitted exhaustedGroup  reason null, until null, weekly null, usable true
```

다른 창이 아직 여유 구간이면 당장은 안 풀리고 이유만 `'near'`로 남는다. 그다음 0.40이면 풀린다.

```text
omitted weekly, fiveHour still in band  reason near, until 100h, usable false
then both at 0.40                       reason null, until null, usable true
```

지휘 probe4가 맞다고 한 6f3d9e58은 첫 재조회에서 이유를 null로 바꿔 해제 루프를 건너뛰므로 100시간 차단이 남는다. 이번 판은 그 재조회에서 바로 풀린다. 운영 기본은 쿼터 갱신이 켜져 있다(`agyQuotaRefresh !== false`). 한도 근처 서버 시험은 `agyProxy`가 갱신을 끄므로(`test/server-agy.test.js:97`) 이 재조회를 안 탄다. 단위 시험 `an omitted agy fraction does not turn a near-limit block into an exhaustion block`은 풀리는 쪽을 통과 조건으로 잠가, 정정이 시킨 기대의 반대다.

- 고치는 방향: `:1744`의 조건 없이 `exhausted.blockedReason = null`. 시험은 생략 재조회 직후 `blockedUntil`이 그 버킷 리셋이고 이유가 `'near'`가 아니며, 이어 0.40이 와도 리셋까지 못 쓰는 쪽으로 뒤집는다. 유한한 0.40만 온 near 차단이 풀리는 기존 시험은 그대로.

## 운영 장면

- ① 깔리는 순간: 스냅숏의 `blockedReason` 없는 차단은 소진으로 남고 0.40에도 안 풀린다. **확인함** (`a real agy exhaustion block stays when the summary drops`). reason 없는 소진 + 생략 분수는 버킷 리셋까지 남는다. **확인함** (`an exhaustion 429 blocks only that group…`).
- ② 두 번째: near + held util은 재시작 뒤 남고, 유한한 0.40에 풀린다. **확인함** (`a near-limit block survives a restart`). 429 뒤 생략 재조회는 위 높음으로 첫 폴에서 풀린다.
- ③ 순서 반대: 해당 없음(병합·보고 순서에 안 묶임).
- ④ 바깥 가정: 생략된 `remainingFraction` = proto3의 0 = 429 뒤 경로에서 소진. 근거는 `src/agy.js:427–428`, `test/agy.test.js:249`, `test/server-agy.test.js:42–44`의 요약 대역, 지휘 probe4. 시험 한 번이 아니라 그 주석·대역이 같은 꼴이다. 이번 코드의 near 가드가 그 가정과 어긋난다.

## 범위·완료 조건

- 히스테리시스(유한한 dip, 리셋이 뒤로 밀리면 같은 창, 모델 주간만 그 모델): 시험 통과. Claude 추측 고정 제거: `a Fable 429 inside the release margin does not pin either window`에서 unified7d·7d_oi가 0.985로 남고 Sonnet은 쓸 수 있다.
- agy 차단기(가장 찬 창, 3p로 안 퍼짐, 먼 계정은 안 묶음, 진짜 소진은 0.40에도 유지): 그 시험은 통과. 다만 429 직후 생략 재조회가 near 차단을 지워, 사용자 장면(풀렸다 다시 리밋)이 그 길로 남는다.
- 일상 폴(exhaustedGroup 없음)의 null이 hold를 지우는 것은 6f3d9e58과 같고, 지휘가 holdUtilization을 그대로 두라고 한 범위다. 이번 착지를 막는 결함으로 다시 넣지 않는다. 지휘가 맞다고 한 재현은 exhaustedGroup이 붙은 재조회다.
- 시험 이름 `a Fable 429 inside the margin leaves the measured windows and Sonnet usable`은 지휘가 선택(이름만 맞추거나 그대로)으로 둔 항목이라 지적하지 않는다.

## 검증 (읽기 전용)

```text
env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE \
  node --test --import ./test/helpers/orphan-guard.js \
  test/quota-hysteresis.test.js test/agy-account-manager.test.js test/server-429.test.js
→ tests 48, pass 48, fail 0, duration_ms 1046
```

전체 `herdr-verify.sh`는 감사 규칙상 돌리지 않음. 띄운 프로세스는 시험 종료와 함께 끝남.

```hc-findings
높음	src/account-manager.js:1744	429 뒤 비율 생략이 near 차단을 풀어 소진 계정이 다시 나감
```
