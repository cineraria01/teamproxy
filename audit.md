# 감사 tp-account-pick-5h-1223 — a4a00af178fae75f82b804c0eceb6a418706e6ae (1차)

- 감사 모델: Opus 5.6 (`claude-opus-5-6`)
- 결론: 높음 0 · 중간 1 · 낮음 2. 계정 고르기는 지시문대로 고쳐졌다. 5시간 칸은 CLI와 앱에서 사라졌지만, 저장소 안의 화면 하나(원격 웹 화면)에 그대로 남아 있다.

## 지적

### 중간 1 — 원격 웹 화면이 5시간 창이 없는 Claude 계정에도 `5h` 칸을 그린다
- 자리: `crates/teamproxy-server/src/remote.rs:1259` (내장 HTML `render`)
- 틀린 것: `c.appendChild(gauge(d.pool==='grok'?'RL':d.pool==='cursor'?'사용':'5h',a.session))`가 `fiveHourWindow`를 보지 않고 늘 돈다. 창이 없으면 `session`이 `null`이라 빈 막대와 `-`가 나온다.
- 지시문과의 관계: 문제 2의 고칠 구조 2 「저장소 안 화면은 그 답만 따른다」에 어긋난다. `remote.rs`는 지시문의 파일 목록에도 있다. 사용자가 말한 「5시간 제한 사라진 계정도 여전히 나올 때가 있어」가 이 화면에서는 그대로다.
- 자체 점검의 빠짐: `remote.rs:508`(상태 JSON)만 「안 고쳐도 됨」으로 적었고, 같은 파일의 화면은 적지 않았다.
- 재현: 내장 스크립트를 가짜 DOM으로 돌리고 `{pool:'claude', session:null, fiveHourWindow:false, weekly:{pct:40}}`인 계정을 주었다.
  ```
  5h |  | -
  7d |  | 40%
  Fable |  | -
  ```
- 고치는 방향: Claude 풀이면 `a.fiveHourWindow!==false&&a.session`일 때만 5h 칸을 붙인다. 이 페이지는 같은 서버가 내주므로 옛 서버는 따로 볼 필요가 없다. 다른 풀은 그대로 둔다. 이 조건을 붙드는 시험도 더한다.

### 낮음 1 — 주간 창이 막 바뀐 계정은 「측정된 다음 요청」에 다시 고르지 않는 경우가 있다
- 자리: `crates/teamproxy-core/src/account_manager.rs:1498`, `:4232`
- 틀린 것: `was_measured`는 끝난 창을 치우기 전의 값을 본다. 그래서 두 경우에 계정이 줄곧 「측정됨」으로 남아 `last_eval_at`이 풀리지 않는다.
  1. 창이 끝나기 전에 보낸 요청의 응답이 끝난 뒤에 도착하고, 그 사이 다른 선택이 없을 때
  2. 5시간 값은 살아 있고 주간 창만 끝났을 때
- 재현(사본에 넣은 탐침 시험, b가 먼저 초기화되는 상태):
  ```
  PROBE inflight-rollover next pick = a (b resets first)
  PROBE live-5h rollover picks = a, then after measure a (b resets first)
  ```
- 영향: 다음 정기 재평가까지 최대 5분 동안 초기화가 늦은 계정을 쓴다. 스스로 풀리고 이번 변경으로 나빠진 것도 아니다. 보고서의 「남은 것」은 2의 순서 문제만 적었다.
- 고치는 방향: 측정 여부 대신 「주간 초기화 시각을 새로 알게 됐거나 다음 창으로 넘어갔는가」로 판단한다.

### 낮음 2 — 새 동작 두 줄은 지워도 시험이 모두 통과한다
- 자리: `crates/teamproxy-core/src/account_manager.rs:1791`(Codex 사용량 조회 뒤 재평가), `:5394`(대기열의 `measures_quota`)
- 근거: 사본에서 1791을 없애고 5394를 늘 `true`로 바꿨다. core 533+15건, server lib 157건, `proxy_integration` 62건이 모두 통과했다.
- 영향: 코드는 읽어 본 바로 맞다. 지시문이 정한 시험 목록에도 없어 낮음으로 두었다.
- 고치는 방향: (a) 미측정 Codex 계정이 `update_codex_usage`로 측정된 바로 다음 요청의 선택, (b) 자리가 꽉 차 줄을 선 `count_tokens`가 시도 수를 쓰지 않는 것을 시험한다.

## 확인한 것
- **측정 요청 구분**: `proxy.rs`가 POST와 경로로 한 번 정해 `acquire_account_for`에 넘긴다. BYOK 경로는 접두사를 뗀 `effective_target`으로 판정한다. `cursor_h2.rs`와 Agy 재시도는 `true`로 넘겨 전과 같다.
- **5분에 한 번 재시도**: 시도한 시각에서 5분이 지나야 한 번 더 간다. 창이 끝나면 시도 수가 0으로 돌아가는 옛 동작도 남아 있다.
- **한도 판정**: `is_near_quota_by_id`·`is_usable_view`·`account_free_at`은 diff에 없고, 헤더에서 온 옛 표시를 그대로 읽는다.
- **`is_measured`의 새 조건**: Claude의 「0%·초기화 시각 없음」에만 걸린다. 다른 풀은 그대로다.
- **바뀐 옛 단언**: 앱 시험에서 주간 게이지를 순번 대신 이름으로 읽는 두 줄뿐이고, 확인하는 값은 같다. `TODO`·`#[ignore]`·`#[allow]`·새 sleep은 없다.
- **자체 점검 파일**: 있다. 위 중간 1의 빠짐 말고는 확인한 범위에서 사실과 맞다.

### 시험
- 바뀐 범위를 이름으로 골라 core·server·cli·gui에서 돌렸다. 모두 통과했다. 저장소 전체 검증과 clippy는 돌리지 않았다.
- 새 통합 시험을 `origin/main` 코드에 얹어 돌렸다.

| 시험 | 옛 코드에서 |
|---|---|
| `unmetered_requests_leave_measuring_…` | 실패 (추론 12건이 모두 `late`) |
| `status_surfaces_report_…` | 실패 (모두 `Null`) |
| `header_less_429s_…` | 통과 (레인이 「회귀 지킴이」로 밝힘) |

### 깔리는 순간의 운영 상태
1. 이미 쌓인 상태 — 확인함: 옛 `.quota.json`에 `sessionWindowStated: true`가 남아 있어도 상태 JSON은 살아 있는 값으로 다시 판단한다(`offline_claude_cards_…`, `session_window_live`). 주간 값이 빈 계정은 미측정으로 시작해 시도 3번을 새로 받는다.
2. 두 번째 돌 때 — 확인함: 시도를 다 쓴 뒤 5분마다 한 번씩만 간다(`spent_measuring_attempts_…`).
3. 순서가 반대일 때 — 지적(낮음 1): 주간 창이 끝난 뒤에 도착한 응답. 새 화면이 옛 서버를 읽는 경우와 옛 HUD가 새 서버의 `false`를 읽는 경우는 확인함(시험, `teamclaude-render.mjs:509`).
4. 외부 서비스 가정 — 확인함(코드): `count_tokens` 응답에 한도 헤더가 없다는 것은 지시문의 재현을 따랐고 실제 API로 보지는 않았다. 헤더가 오더라도 값은 그대로 반영되므로 틀려도 안전하다.

- 범위 밖 수정: `warmup.rs`·`anthropic.rs`의 쉬는 창 기록은 새 판단에 필요한 변경이고 보고서에 까닭이 있다. 단언도 더해져 있다.

```hc-findings
중간	crates/teamproxy-server/src/remote.rs:1259	원격 웹 화면이 5시간 창이 없는 Claude 계정에도 5h 칸을 늘 그린다
낮음	crates/teamproxy-core/src/account_manager.rs:1498	주간 창이 막 바뀐 계정은 측정돼도 바로 다시 고르지 않아 최대 5분 늦은 계정을 쓴다
낮음	crates/teamproxy-core/src/account_manager.rs:1791	Codex 사용량 조회 뒤 재평가와 대기열 measures_quota를 붙드는 시험이 없다
```
