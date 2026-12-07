# 감사 tp-quota-hysteresis @mini-m6-1 — 6f3d9e5818adcf7ab610196f56b082166e613541

2차 감사. 앞차(지휘 Opus 검토, `coord-notes.md`) 대상은 ba472277. 이번 커밋 6f3d9e58이 그 지적을 고친 뒤다. 읽기 전용. 작업 트리 변경 없음.

## 앞차 지적 대비

| 지휘 지적 | 판정 |
|---|---|
| [높음] latchNearQuota가 여유 구간 전 창을 고정 | **고침 확인.** 이미 기준 이상 창이 있으면 false; 5h·7d는 이른 리셋 하나만; 모델 주간은 `modelQuotaLabel(model)`만. 시험 `a 429 already explained…`, `a 429 pins only the model window…`, `server-429` Fable 경로. |
| [중간] near 차단이 사용률이 크게 내려도 안 풀림 | **유한 값 기준으로는 고침.** `blockedReason: 'near'` + `(기준−여유)` 아래면 해제. 다만 **unknown(null) utilization이면 반대로 너무 일찍 풀림** → 아래 높음. |
| [중간] `Math.max(...resets)`로 가장 긴 차단 | **고침.** 가장 찬 창(동률이면 이른 리셋). 시험 `a near-limit agy block follows the fullest window…`. |
| [중간] 시험 빈 곳 | **채움.** `test/quota-hysteresis.test.js` 9개, `server-429` Fable, `server-agy` near/far capacity. |
| [낮음] 리셋 1초 밀림 = 새 창 | **고침.** `nextReset < prevReset`일 때만 새 창. |
| [낮음] Codex 래치 | **고침.** provider codex면 latch false. |

## precheck

`tp-quota-hysteresis.precheck.md`의 호출부·시험 매핑은 코드와 맞다. 빠진 것: agy 요약에서 `remainingFraction` 생략(null utilization)일 때 hold·near 차단이 풀리는 장면 — 시험·서술에 없음.

## 검증 (읽기 전용)

```text
env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE \
  node --test --import ./test/helpers/orphan-guard.js \
  test/quota-hysteresis.test.js test/server-agy.test.js test/server-429.test.js
→ tests 54, pass 54, fail 0
```
전체 `herdr-verify.sh`는 감사 규칙상 돌리지 않음(레인 precheck가 exit 0이라고 함).

## 지적

### 높음 — null utilization이 히스테리시스·near 차단을 동시에 푼다

- 파일: `src/account-manager.js:40`, `:1747–1753`, 호출 `:1717`
- 무엇이: `holdUtilization`이 `!Number.isFinite(next)`이면 무조건 `null`을 돌려 이전 한도 값을 지운다. `updateAgyQuota`는 그 결과를 항상 쓴다. 이어서 `blockedReason === 'near'` 해제 조건 `stillNear`는 **유한 utilization ≥ floor**만 본다 — null이면 “가까이 있지 않음”으로 보고 `blockedUntil`/`blockedReason`을 지운다.
- 근거(재현, 읽기 사본에서):

```text
updateAgyQuota(weekly:0.9903) → hold
updateAgyQuota(weekly:0.989)  → util 그대로 0.9903, usable false
updateAgyQuota(weekly 칸에 utilization 없음) → util null, usable true

blockAgyGroupUntilReset 후 같은 missing util poll
→ blockedUntil null, blockedReason null, usable true
```

- 운영 연결: `parseAgyQuotaSummary`는 proto3가 `remainingFraction: 0`을 빼면 utilization=null로 읽고, 주석도 “routine = unknown / post-429 = exhausted”라고 한다. **완전히 소진된 버킷**이 일상 폴링에서 null로 오면, 방금 건 near 차단·히스테리시스가 풀리고 요청이 다시 나간다 → capacity 429 → 다시 묶임. 원 지시문의 TeamAgy 「풀렸다 리밋」 장면이 이 길로 되살아난다. 기존 시험은 유한 숫자만 넣어 이 길을 안 덮는다.
- 고치는 방향:
  1. `holdUtilization`: next가 non-finite이면, 리셋이 지나지 않은 previous≥threshold면 previous 유지(또는 agy 쪽에서 incoming null이면 prev utilization 유지).
  2. near 해제: “floor 아래로 **내려간** 유한 값이 있을 때만” 푼다. 창이 전부 unknown이면 차단 유지. (지휘 문구 「아래로 내려가면」과 같음.)
  3. 시험: held 0.9903 + utilization 없는 summary → 여전히 한도; near block 뒤 같은 summary → blockedUntil 유지; 유한 0.40이면 해제.

### 중간 — latchNearQuota의 “explained”가 요청 모델과 무관한 모델 주간까지 센다

- 파일: `src/account-manager.js:1833–1836`
- 무엇이: `explained`가 `Object.values(q.modelWeekly)` 중 **아무** 창이든 기준 이상이면 latch를 안 한다. 고정 쪽은 `modelQuotaLabel(model)`만 쓰는데, 설명 쪽은 전 라벨이다.
- 근거:

```text
7d_oi=1.0, unified7d=0.985 → latchNearQuota(sonnet) === false
→ unified7d는 0.985 그대로, isExhausted false
```

- Sonnet 근한도 429는 Fable 소진으로 “설명”되지 않는다(모델 주간은 그 티어만). Fable을 쓴 계정에서 Sonnet 쪽 히스테리시스/차단기가 꺼진다.
- 고치는 방향: `explained`의 모델 주간은 `modelQuotaLabel(model)` 창만. 통일 5h/7d over는 지금처럼 계정 공통 설명으로 둔다. 시험: 7d_oi=1.0 + unified7d=0.985 + Sonnet latch → unified7d=0.99, Sonnet `_isAvailable` false / Fable 창은 그대로 1.0.

## 운영 장면

- ① 깔리는 순간 쌓인 상태: 옛 스냅숏에 `blockedReason` 없음 → 이어받은 `blockedUntil`은 near가 아니라 소진으로 남고, 사용률이 내려도 안 푼다(기존 소진 계약). **확인함** (`a real agy exhaustion block stays…`). held util은 옛 스냅숏에 없음 → 첫 측정부터 hold.
- ② 두 번째(재시작): near + held util 스냅숏 복원 후 0.40에 풀림 **확인함**. 다만 복원 직후 null summary면 위 높음과 같은 길로 풀림(시험 없음).
- ③ 순서 반대: 해당 없음(설정 손잡이·병합 순서 의존 없음).
- ④ 바깥 가정: capacity 429의 `MODEL_CAPACITY_*` / RetryInfo·Claude `anthropic-ratelimit-unified-*` 키는 precheck·코드와 맞음. proto3 zero-omit → null utilization은 코드 주석 근거가 있으나 hold/near 해제와 **모순** → 높음 지적.

## 범위·완료 조건 대조

- 히스테리시스(유한 dip)·차단기(near capacity)·Claude 7d 장면·새 설정 없음·기존 `_isNearQuota`/`blockedUntil` 재사용: 충족.
- 다만 agy null utilization 경로가 완료 조건(한도로 유지)을 깨므로 착지 전 수정 필요.

## 확인만 한 것 (지적 아님)

- Codex latch 제외, grok/cursor 게이트 없음, `applyCodexQuotaWindow` 미변경.
- 래치된 99%가 status에 실측처럼 보이는 것 — 지휘가 이번 범위 밖으로 둠.
- `db393f0`는 origin/main에만 있고 이번 three-dot diff 범위(히스테리시스 5파일) 밖.

```hc-findings
높음	src/account-manager.js:40	agy null utilization이 hold·near 차단을 풀어 한도 오르내림이 되살아남
중간	src/account-manager.js:1835	latchNearQuota explained가 요청과 무관한 모델 주간 소진까지 센다
```
