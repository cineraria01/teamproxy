# 감사 atprrb4-sh05e3 — teamproxy-agy-usability-fix @ b8402818dcf5fd6df3d9ffc015a7956f138eb70e

감사자: Claude Opus 5.5 (읽기 전용, 사본 `/Users/cineraria/.hctmp.noindex/K8aUZ1/rc`에서 시험)

## 요약
diff 9개 파일(+2197/−91)을 원 지시문·자체 점검과 대조했다. 지시문 6개 항목은 모두 구현됐고 바뀐 범위의 시험은 통과한다. 하지만 **지시문이 근거로 삼은 「JS 원본」이 실제 마지막 JS와 다르다**. 그래서 지시문대로 고친 두 군데가 원래 JS가 일부러 고쳐 둔 동작을 되돌린다. 둘 다 사본에서 실패하는 시험으로 재현했다.

## 돌린 것 (작업 트리는 바꾸지 않음)
- `cargo test -p teamproxy-core -p teamproxy-cli` → core 단위 34·core_contracts 14·cli 단위 1·cli_integration 7, 모두 통과
- `cargo test -p teamproxy-server` → 단위 1·proxy_integration 16, 모두 통과
- GUI(`teamproxy-gui`) 시험은 무거운 빌드라 돌리지 않았다. 자체 점검의 `herdr-verify ok`를 믿고 코드만 읽었다.
- 재현용 임시 시험 `crates/teamproxy-core/tests/zz_audit_scratch.rs`를 사본에만 만들어 돌린 뒤 지웠다(`git status` 깨끗함, 남은 프로세스 없음).
- 새 시험이 옛 코드에서 실패하는지: core_contracts의 새 시험은 새 API(`threshold_consistent_pct`·`agy_group_near_limit`·`block_agy_group_until_reset`·`agy_quota_at`)를 부르므로 origin/main에서는 컴파일부터 안 된다. GUI 배열 파싱 시험은 옛 `HashMap` 역직렬화가 늘 빈 맵을 돌려주므로 `usable == false` 단언에서 실패한다(코드를 읽고 판단).

## 지적

### [높음] `hold_utilization`의 `nr != pr` 변경이 JS가 일부러 고친 「리셋이 늦춰져도 같은 창」 규칙을 되돌림
- 자리: `crates/teamproxy-core/src/account_manager.rs:58`
- 무엇이 틀렸나: 지시문 배경 3번은 「JS 원본 `prevReset !== nextReset`」이라고 했지만, 그건 `564bee7` 때 식이다. 마지막 JS는 `ae43942`(2026-12-07 「fix(quota): pin only the window that explains a near-limit 429」)에서 `nextReset < prevReset`로 **일부러** 바꿨다. 그 커밋의 주석은 이렇다: 「A reset that only moves later is the same window: an idle 5h reset slides forward by minutes between polls, and a 1s drift must not release.」 시험 `a one-second later reset is the same window, an earlier reset is a new one`도 함께 넣었다. Rust의 옛 `nr < pr`이 바로 그 JS 최종판을 옮긴 것이었다. 진짜 새 창은 이미 `prev_reset <= now` 갈래가 풀어 준다.
- 영향: 99%를 넘긴 창이 98.x%로 살짝 내려오고 리셋 시각이 1초라도 뒤로 밀리면, 유지값이 풀려 `usable: true`가 된다. 그러면 그 계정이 다시 고르고 → 429 → 다시 차단, 이렇게 깜빡인다. 이번 레인이 없애려던 「사용 가능/불가 뒤집힘」과 같은 종류의 결함이다. Anthropic 5h·7d, 모델 주간(`7d_oi`), AGY 모두에 적용된다.
- 근거(재현): 사본에서 `update_agy_quota(weekly 0.9903, r7)` 다음에 `update_agy_quota(weekly 0.989, r7 + 1000)`을 돌리면 → `unified7d=0.989 usable=true`가 나온다(기대값 0.9903 유지). 시험 `audit_hold_survives_one_second_later_reset` FAILED.
- 레인의 시험 `hold_utilization_releases_when_reset_advances`와 `agy_update_quota_releases_hold_utilization_when_reset_window_advances`는 「앞 창이 아직 살아 있는데 리셋이 5시간 뒤로 밀린」, 실제로는 같은 창인 경우를 새 창으로 단언한다.
- 고치는 방향: `nr < pr`로 되돌린다. 두 시험은 「리셋이 늦춰져도 유지, 앞당겨지면 해제, 앞 리셋이 지나면 해제」로 바꾸고, JS `ae43942` 시험을 옮겨 넣는다. **지시문 배경 3번 전제가 틀렸으니 지휘가 판단해야 한다**(일하는 원칙 4: 같은 hold 규칙을 두 번째 고치는 셈).

### [중간] 근접·실소진 429 차단이 「429를 설명하는 창」 대신 「가장 늦은 리셋」에 걸려 며칠씩 묶임
- 자리: `crates/teamproxy-core/src/account_manager.rs:1055-1074`(`block_agy_group_until_reset`), `crates/teamproxy-server/src/proxy.rs:2351-2356`
- 무엇이 틀렸나:
  - JS `blockAgyGroupUntilReset`(ae43942)은 문턱 아래 여유 구간(floor) 이상인 창들 가운데 **가장 꽉 찬 창**(사용률 내림차순, 같으면 이른 리셋)의 리셋까지만 묶었다. 또 capacity 429 + near일 때만 불렀다(`if (verdict.capacity && nearLimit)`).
  - 실소진(non-capacity) 429는 `blockAgyGroup(retryDelay)`를 건 뒤, 사후 갱신이 `>= threshold`인 창으로 확정했다.
  - Rust는 지시문 명세대로 floor 이상 창들의 **최대 리셋**을 쓴다. 게다가 non-capacity 429에도 `real_exhaustion=true`로 불러, 자동 해제가 없는 `blocked_reason=None` 차단을 건다.
- 영향: 5h 99.5%(실제로 다 씀)·주간 98.2%인 계정이 RESOURCE_EXHAUSTED 429를 받으면, 5h가 리셋된 뒤에도 **주간 리셋까지(최대 7일)** 차단된 채 풀리지 않는다. `.quota.json`에도 저장된다. capacity + near인 경우도 주간 98.2%는 floor 위에 머무니 near 자동 해제가 일어나지 않아 같은 결과가 된다.
- 근거(재현): 사본에서 `update_agy_quota(5h 0.995 r5, weekly 0.982 r7=+6일)` 다음에 `block_agy_group_until_reset(id, "gemini", true)`를 돌리면 → `blockedUntil == r7`, 즉 5h 리셋보다 143시간 뒤다. 시험 `audit_real_exhaustion_pins_weekly_not_explaining_window` FAILED.
- 고치는 방향: JS처럼 가장 꽉 찬 창의 리셋을 고르고, 실소진 429는 retry 차단 + 사후 갱신(`exhausted_group`)이 `>= threshold` 창으로 확정하게 한다. 지시문 명세와 다르니 지휘가 판단해야 한다.

### [낮음] 단일 비행 갱신의 대기열(`agy_pending_exhausted`) 경로에 시험이 없음
- 자리: `crates/teamproxy-server/src/warmup.rs:243-327`
- 무엇: 지시문은 「이미 실행 중이면 큐잉해 완료 직후 연속 실행 — 절대 드롭 금지」를 요구했다. 코드는 맞게 보인다(guard drop 정리, pop 후 연속 실행). 그러나 갱신이 도는 중에 두 번째 429가 와서 큐에 들어가는 경우(운영 장면 ②)를 덮는 시험이 자체 점검에도 diff에도 없다.
- 고치는 방향: 느린 loopback quota 서버로 갱신 중에 두 번째 exhausted 그룹을 넣고, `retrieveUserQuotaSummary`가 두 번 불리는지 확인하는 시험을 더한다.

## 확인함 (지적 아님)
- `threshold_consistent_pct`와 그 적용(remote `gauge` 4곳, statusline `render_bar`·`fit_pool`): 0.9882→98, 0.9903→99. 시험 통과.
- `is_usable_now_by_id`·`is_usable_view`의 만료 Throttled 복구와 만료 capacity_cooldown 처리: `Throttled`는 `mark_rate_limited`·스냅샷 복원 두 곳에서만 만들어지고 늘 `rate_limited_until`이 함께 들어가므로, `None` 복구 갈래가 정상 차단을 풀 일은 없다. 라우팅 쪽(`is_available_by_id`)은 inflight 직렬화를 그대로 둔다.
- `update_agy_quota`·`block_agy_group` 뒤 `reprioritize_if_current_unusable`: `reprioritize`가 수동 계정(`manual_now`)이 있으면 바로 돌아가므로 수동 전환을 덮지 않는다. 기존 시험 2건이 바뀐 동작(현재 계정을 즉시 옮김)을 반영해 고쳐졌다.
- 이름 없는 AGY 추론 non-capacity 429: 예전에는 늘 제외 후 계속했고, 이제 `tried_non_exhaustion_429` 예산을 쓴다. JS `exhausted = group != null && …`와 같다. 다만 `agy_model_group`은 모델이 있으면 늘 Some이라 실제 영향은 모델이 없는 요청뿐이다.
- GUI `.quota.json` 배열 파싱: 자체 점검이 실제 `~/.config/team*.quota.json`의 최상위 `accounts`가 배열이고 원소 키가 `name/quota/rateLimitedUntil`임을 읽어 확인했다. 코드도 배열과 객체를 둘 다 받는다.
- 운영 장면
  - ① 깔리는 순간 쌓인 상태: 옛 스냅샷의 `blockedUntil`(reason None)은 실소진으로 남고, 복원된 `current_index`가 소진 계정이면 다음 `update_agy_quota`에서 바로 재우선순위한다. `apply_startup_priority` 시험이 덮는다.
  - ② 두 번째 실행: 위 [낮음] 참고.
  - ③ 순서 반대(사전 갱신이 429보다 늦게 끝남): `kept_block`이 살아 있는 차단과 near 표시를 보존한다.
  - ④ 외부 가정(구글 리셋 시각이 늦춰짐): **[높음]의 근거가 바로 이것이다.** JS 운영에서 확인된 사실(ae43942 주석)을 이번 변경이 무시했다.
- 자체 점검의 사실성: 적힌 호출자, 시험 이름, 실제 quota 파일 형식이 diff와 맞다. 「107개 통과」는 내가 돌린 core·server·cli 73개에 GUI를 더하면 맞을 만한 수치다(GUI는 직접 돌리지 않음).

```hc-findings
높음	crates/teamproxy-core/src/account_manager.rs:58	hold_utilization nr != pr 변경이 JS ae43942의 '리셋이 늦춰져도 같은 창' 규칙을 되돌려 근접 한도 유지가 풀림
중간	crates/teamproxy-core/src/account_manager.rs:1055	block_agy_group_until_reset이 가장 늦은 리셋(주간)까지 실소진 차단해 5h 소진 계정이 최대 7일 묶임
낮음	crates/teamproxy-server/src/warmup.rs:243	AGY 단일 비행 갱신 대기열(agy_pending_exhausted) 연속 실행 경로 시험 없음
```

판정: 감사 완료 atprrb4-sh05e3 높음 1·중간 1·낮음 1
