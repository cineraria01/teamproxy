# 감사 tp-account-pick-5h-1223 — 446958929dd1f107092762f952454e7521436e16 (2차)

- 감사 모델: Opus 5.6 (`claude-opus-5-6`)
- 결론: 높음 0 · 중간 1 · 낮음 1. 1차 지적 3건은 고쳐졌다. 그런데 재평가 조건을 바꾸면서, 1차 커밋에서 되던 「측정되면 바로 다시 고르기」가 API 키 계정에서 다시 안 된다.

## 1차 지적 확인
| 1차 지적 | 결과 |
|---|---|
| 중간 1: 원격 웹 화면의 5h 칸 | 고쳐짐. Claude는 `fiveHourWindow===true`일 때만 그린다(`remote.rs:1252`, `:1260`). 새 시험은 고치기 전 코드에서 실패한다. |
| 낮음 1: 주간 창이 막 바뀐 계정 | 고쳐짐. `a_week_that_rolls_over_…`는 고치기 전 코드에서 `left "late"`, `right "other"`로 실패한다. 5시간 창이 살아 있는 경우도 동작은 맞지만, 그 시험은 효과가 없다(아래 낮음 1). |
| 낮음 2: 붙드는 시험 없음 | 시험 두 건이 더해졌다. 두 줄을 지웠을 때 실패한다는 것은 레인 기록이고, 이번에 다시 해 보지는 않았다. |

## 지적

### 중간 1 — 주간 값이 없는 계정은 측정돼도 바로 다시 고르지 않아, 재측정 한 번 뒤 요청이 API 키 계정에 머문다
- 자리: `crates/teamproxy-core/src/account_manager.rs:4237` (`reevaluate_if_weekly_reset_learned`), 호출 `:1712`
- 틀린 것: 재평가 조건이 「미측정 → 측정」에서 「주간 초기화 시각을 새로 앎」으로 바뀌었다. API 키 계정은 `anthropic-ratelimit-tokens-*`로 측정되고 주간 값이 없어 이 조건에 걸리지 않는다. 재측정으로 고른 그 계정이 `current_index`로 남는다.
- 지시문과의 관계: 문제 1의 고칠 구조 3 「미측정이던 계정이 응답 헤더나 usage 조회로 측정되면 바로 다음 요청에서 재평가한다(5분을 기다리지 않는다)」에 어긋난다. 레인 보고서도 「API 키 등은 정기 재평가를 기다린다」고 적었지만, 지시문에 그런 예외는 없다.
- 재현: 로그인 계정 `login`(주간 초기화 5일 뒤)과 미측정 API 키 계정 `key`를 둔다. 재측정 요청이 `key`로 간 뒤 `tokens-limit`·`remaining`·`reset`(1분 뒤) 응답을 반영하고 여섯 번 더 골랐다.
  ```
  origin/main    first=key after-measure=["key","key","key","key","key","key"]
  a4a00af(1차)   first=key after-measure=["login","login","login","login","login","login"]
  4469589(이번)  first=key after-measure=["key","key","key","key","key","key"]
  ```
- 영향: 로그인 계정과 API 키 계정을 섞어 쓰는 풀에서, 다음 정기 재평가(기본 5분)나 토큰 창이 끝날 때까지 요청이 API 키 계정으로 간다. 토큰 창이 끝나면 그 계정은 다시 미측정이 되므로 되풀이될 수 있다. 로그인 계정만 있는 풀은 해당 없다. `origin/main`보다 나빠진 것은 아니고, 1차 커밋에서 고쳐졌던 것이 되돌아간 것이다.
- 고치는 방향: 두 조건 가운데 하나면 재평가한다. 「미측정이었다가 측정됨」 또는 「주간 초기화 시각을 새로 앎」. API 키 계정이 측정된 바로 다음 선택을 보는 시험을 더하고, `CLAUDE.md`의 설명도 맞춘다.

### 낮음 1 — 「5시간 창이 살아 있는데 주간 창만 끝남」 시험이 그 장면을 만들지 못해, 규칙을 되돌려도 통과한다
- 자리: `crates/teamproxy-core/src/account_manager.rs`의 `a_lapsed_week_is_measured_again_while_a_five_hour_window_is_still_there` (줄은 맨 끝 목록)
- 틀린 것: `measure_weekly`는 5h 헤더 없는 200 응답이라 `session_window_stated = Some(false)`를 남긴다. 시험이 그 뒤 `unified5h`를 직접 넣어도, 고를 때 `is_near_quota_by_id`가 이 표시를 보고 값을 지운다. 그래서 「5시간 값 없음」 장면만 시험한다.
- 근거
  - 이 시험은 1차 커밋의 제품 코드에서도 통과한다.
  - 새 코드에서 `is_measured`만 1차 조건으로 되돌리고 core lib 시험을 모두 돌렸다. 탐침 두 건을 포함한 538건이 모두 통과했다. `is_measured`의 새 조건을 붙드는 시험이 없다는 뜻이다.
  - `session_window_stated = Some(true)`로 두고 장면을 바로 세우면 두 코드가 갈린다.
    ```
    이번 코드             reset=true  5h_kept=Some(0.1) first=other then=late
    1차 조건으로 되돌림   reset=true  5h_kept=Some(0.1) first=late  then=late
    ```
- 영향: 제품 코드는 맞게 돈다. 자체 점검은 이 시험을 옛 코드에서 돌리지 않았다고 밝혔지만, 고침의 근거로는 올려 두었다.
- 고치는 방향: 시험에서 `session_window_stated = Some(true)`를 함께 넣거나, 5h 헤더가 있는 응답으로 측정한다. 고친 뒤 옛 조건에서 실패하는지 본다.

## 확인한 것
- **바뀐 자리**: 1차 뒤 바뀐 파일은 `account_manager.rs`·`remote.rs`·`CLAUDE.md` 셋이다. 제품 코드는 `is_measured`, 재평가 함수와 그 호출 두 곳, 웹 화면의 5h 조건이다.
- **다른 풀**: `is_measured`의 새 조건은 Claude 로그인 계정에만 걸린다. Codex 단일 활성은 재평가 시각만 당겨지고 「확실히 더 나을 때만 옮김」은 그대로다.
- **끝난 주간 창의 늦은 응답**: 초기화 시각이 이미 지난 값은 「모름」으로 쳐 재평가를 부르지 않는다.
- **한도 판정**: `is_near_quota_by_id`·`is_usable_view`·`account_free_at`은 diff에 없다.
- **금지 사항**: diff에 `TODO`·`#[ignore]`·`#[allow]`·새 `sleep`이 없다.
- **자체 점검 파일**: 있다. 위 낮음 1의 시험 말고는 확인한 범위에서 사실과 맞다.

### 시험
- core 전체: lib 537건(탐침 1건 포함)과 `tests/` 15건 통과.
- server: lib 158건, `proxy_integration` 62건 통과.
- cli·gui 시험은 이번에 돌리지 않았다. 1차 뒤 그 코드는 바뀌지 않았다. 저장소 전체 검증과 clippy도 돌리지 않았다.
- 웹 화면은 코드와 시험으로만 보았고, 브라우저나 가짜 DOM으로 돌리지 않았다.

### 깔리는 순간의 운영 상태
1. 이미 쌓인 상태 — 확인함(코드): 옛 `.quota.json`에서 5시간 값만 남고 주간 창이 끝난 Claude 로그인 계정은 미측정으로 시작해 바로 재측정 대상이 된다.
2. 두 번째 돌 때 — 지적(중간 1): API 키 계정의 토큰 창이 끝나 다시 미측정이 되면, 재측정 뒤 그 계정에 머무는 일이 되풀이될 수 있다.
3. 순서가 반대일 때 — 확인함(시험): 주간 창이 끝난 뒤 도착한 응답도 바로 다음 요청에서 순서에 반영된다.
4. 외부 서비스 가정 — 확인함(코드): 주간 헤더를 끝내 주지 않는 Claude 로그인 계정이 있다면 3번, 그 뒤 5분에 한 번 재측정 요청을 받는다. 그런 계정이 실제로 있는지는 레인도 이 감사도 확인하지 못했다. 있어도 5분에 한 번이라 영향은 작다.

- 범위 밖 수정: 없다.

```hc-findings
중간	crates/teamproxy-core/src/account_manager.rs:4237	주간 값이 없는 API 키 계정은 측정돼도 바로 재평가하지 않아 요청이 그 계정에 머문다
낮음	crates/teamproxy-core/src/account_manager.rs:5884	5시간 창이 살아 있는 장면의 시험이 그 장면을 만들지 못해 is_measured 규칙을 되돌려도 통과한다
```
