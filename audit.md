# 감사 tp-quota-hysteresis @mini-m6-1 — ab830455a34943f382b17d2745060b8c9ed8d1da

4차 감사. 읽기 전용. 사본 HEAD와 원 트리 HEAD가 같은 커밋. 작업 트리·브랜치는 바꾸지 않음.

## 앞차(42a1f8a0) 지적

| 앞 지적 | 판정 |
|---|---|
| [높음] 429 뒤 비율 생략이 near 차단을 풀어 소진 계정이 다시 나감 (`src/account-manager.js:1744`) | **고침.** `exhausted.blockedReason = null`이 조건 없이 실행된다(`src/account-manager.js:1743`). 해제 루프는 `blockedReason === 'near'`만 본다(`:1748`). |

## 지휘 지시 (11:34 정정)

1. exhaustedGroup 분기를 `exhausted.blockedReason = null`로 되돌림. **지킴.** 이번 diff는 그 한 줄과 주석뿐이다.
2. 시험 기대를 「빠진 재조회 뒤 진짜 소진이 리셋까지 남음」으로 뒤집음. **지킴.** `an omitted agy fraction turns a near-limit block into an exhaustion block until reset`.
3. (선택) 단위 시험 이름. 본문에 맞게 `an in-band reading stays measured and leaves Sonnet usable`로 바꿈. 서버 429 시험 이름은 그대로.
4. 전체 `herdr-verify.sh`는 감사 규칙상 다시 돌리지 않음. 레인이 이 커밋에서 exit 0이라고 적은 것과, 아래 범위 시험이 맞다.

11:19 「추측은 agy만」의 `latchNearQuota` 삭제는 이 커밋이 되돌리지 않음. `*.js` `*.mjs` `*.md`에 0건.

## precheck

이번 절(HEAD `ab830455`)의 줄 번호·시험 이름·「해제 루프는 near만 푼다」는 코드와 맞다. 앞차가 넘긴 11:34 되돌림을 이번 precheck가 구현으로 적었다. 빠짐 없음.

## 재현

probe4와 같은 순서(주간 0.985 → `blockAgyGroupUntilReset` → `blockAgyGroup(5s)` → 주간 `utilization: null` + `exhaustedGroup: 'gemini'`). 읽기 사본에서 `AccountManager`만 호출.

HEAD:

```text
after near                    reason near, until 주간 리셋, usable false, status false
after short block             reason near, until 주간 리셋, usable false
after omitted exhaustedGroup  reason null, until 주간 리셋(차이 0), weekly null, usable false
then finite 0.40              reason null, until 주간 리셋, usable false, view false, status false
omitted weekly + 5h 0.985     reason null, until 주간 리셋, usable false
then both 0.40                reason null, until 주간 리셋, usable false
restart after that            reason null, until 주간 리셋, usable false
```

`usable`·`isUsableView`·`getStatus().usable`이 같다. 스냅숏은 `agyGroups`를 통째로 복원하므로 이유 null인 차단도 재시작 뒤 남는다.

42a1f8a0의 `account-manager.js`만 임시 폴더에 꺼내 같은 순서(새 기대): `blockedUntil` null, `usable true`, `newExpectationHolds false`. 앞차 재현의 끝 상태와 같다. origin/main에는 `blockAgyGroupUntilReset`·`QUOTA_RELEASE_MARGIN`이 없다.

## 운영 장면

- ① 깔리는 순간: 이미 걸린 near 차단에 생략 재조회(`exhaustedGroup`)가 오면 이유 null·주간 리셋까지로 바뀌고, 그 상태가 스냅숏 복원 뒤에도 남는다. **확인함** (위 HEAD 재현, `restart after that`).
- ② 두 번째: 그 뒤의 유한한 0.40(exhaustedGroup 없음)은 풀지 못한다. 이유가 null이라 해제 루프가 건너뛴다. **확인함** (`then finite 0.40`). 이유 없는 소진 + 0.40은 기존 시험 `a real agy exhaustion block stays when the summary drops`와 같은 자리.
- 일상 폴(exhaustedGroup 없음)의 null이 hold와 near를 지우는 것은 42a1f8a0과 같고, 이번에도 그대로다(`routine omitted, no exhaustedGroup` → usable true). 지휘 11:34가 고치라고 한 길은 exhaustedGroup이 붙은 재조회이고, holdUtilization은 11:19에서 그대로 두라고 했다. 착지를 막는 결함으로 다시 넣지 않는다.
- ③ 순서: 서버는 near 차단 → `blockAgyGroup` → `refreshAgyInBackground(account, group)` (`src/server.js:5144–5145`, `agyExhausted` `:1222–1226`). 시험·재현이 그 순서다. 진행 중 갱신 뒤로 미루는 큐는 이번 diff 밖이고, `an exhaustion refresh waits behind an in-flight routine refresh`가 있다.
- ④ 바깥 가정: 429 직후 빠진 `remainingFraction`은 proto3의 0이고, 버킷의 `resetTime`은 남는다. 근거는 `src/agy.js:427–428`, `docs/specs/2026-10-10-agy-mode.md`의 같은 문장, `test/agy.test.js:249`의 버킷 꼴(resetTime 있고 remainingFraction 없음). 이번 줄이 그 가정과 같다.

## 범위

- 히스테리시스·Claude 추측 제거·agy 차단기(유한한 0.40이면 near만 풀림, 진짜 소진은 남음)는 이 커밋이 함수를 바꾸지 않았다. 해당 시험은 통과.
- `blockedUntil = Math.max(...resets)` 배정은 6f3d9e58과 같은 줄이다. 이번 변경은 이유 가드를 뺀 것뿐이다.

## 검증 (읽기 전용)

```text
env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE \
  node --test --import ./test/helpers/orphan-guard.js \
  test/quota-hysteresis.test.js test/agy-account-manager.test.js test/server-429.test.js
→ tests 48, pass 48, fail 0, duration_ms 1033
```

전체 `herdr-verify.sh`는 돌리지 않음. 시험 프로세스는 종료와 함께 끝났다. 구현 레인과 CodeGraph는 건드리지 않음.

```hc-findings
```
