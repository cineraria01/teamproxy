# 감사 atprru7-gz8ysq — teamproxy-agy-usability-fix @ 7956c6bc36b9187a935bc0f7d5905d01f333e62a (2차)

감사자: Claude Opus 5.5(읽기 전용). 시험은 사본 `/Users/cineraria/.hctmp.noindex/sbhbau/rc`(HEAD 7956c6b)에서 돌렸다. 원래 작업 트리는 읽기만 했다(HEAD 7956c6b, 깨끗함, origin/main f7b2249 위).

## 요약
앞 차수(atprrb4-sh05e3)의 높음 1·중간 1·낮음 1은 모두 고쳐졌다. 지휘 지시(coord-notes 2026-12-09T08:29:57Z)의 세 항목도 지켜졌다. 고친 코드는 JS `ae43942`와 줄 단위로 같은 규칙이다.
남은 것은 하나다. 지휘가 함께 고치라고 한 `update_agy_quota`의 근접 폴백(「가장 꽉 찬 창」 선택)을 지키는 시험이 없다. 자체 점검은 이 자리가 시험으로 덮였다고 적었는데 사실이 아니다. 동작 자체는 임시 시험으로 맞음을 확인했다.

## 돌린 것 (작업 트리는 바꾸지 않음)
- `cargo test -p teamproxy-core -p teamproxy-server -p teamproxy-cli`: core 단위 34, core_contracts 14, server 단위 1, proxy_integration 17, cli 단위 1, cli_integration 7. 모두 통과.
- `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings`: 통과.
- 새 시험이 고치기 전 동작에서 실패하는지 확인했다. 사본의 파일 한 줄을 잠깐 바꿔 돌리고 `git checkout`으로 되돌렸다.
  - `hold_utilization`을 `nr != pr`(b840281 식)로 바꾸면 `hold_utilization_keeps_later_reset_and_releases_on_earlier_or_expired_reset`이 FAILED.
  - `block_agy_group_until_reset`의 정렬을 「가장 늦은 리셋」(b840281의 `max`)으로 바꾸면 `agy_block_until_reset_and_exhaustion_pin_fullest_explaining_window_not_weekly`가 FAILED(core_contracts.rs:611).
  - `agy_pending_exhausted`에 넣지 않고 버리게 바꾸면 `agy_single_flight_refresh_queues_pending_exhausted_group_without_dropping`이 FAILED(proxy_integration.rs:2812).
  - `update_agy_quota` 근접 폴백의 정렬을 「가장 늦은 리셋」으로 바꾸면 **core·server 전체 시험이 그대로 통과한다**. 아래 [중간] 참고.
- 끝난 뒤 사본은 `git status` 깨끗하고, 이 사본 아래에서 도는 프로세스는 없다.

## 앞 차수 지적 처리
1. [높음] `hold_utilization`: `nr < pr`로 되돌렸고, JS `ae43942` `holdUtilization`과 식이 같다. origin/main 대비 남은 변경은 주석뿐이다. 시험은 이렇게 바뀌었다.
   - 1초 늦춰진 리셋은 유지
   - 앞당겨진 리셋은 해제
   - 지난 리셋은 해제
   - 여유 구간 아래로 떨어지면 해제

   단위 시험과 core_contracts 양쪽에 있다. **고쳐짐.**
2. [중간] 근접 429 고정 창: `block_agy_group_until_reset(account_id, group)`은 JS `blockAgyGroupUntilReset`과 같다.
   - floor 이상이고 리셋이 남은 창을 사용률 내림차순, 같으면 이른 리셋 순으로 고르고 `near`로 둔다.
   - near가 아닌 살아 있는 차단이 있으면 `false`를 돌려준다.
   - `proxy.rs`는 JS처럼 `cls.capacity && near_limit`일 때만 부른다.
   - 실소진 429는 `block_agy_group(retry)`를 건 뒤, 사후 갱신의 `hard_reset`(`>= threshold` 또는 proto3 None)이 확정한다.

   **고쳐짐.**
3. [낮음] 대기열 시험: 느린 loopback 서버로 시험을 더했다. 첫 갱신이 멈춘 동안 두 번째 `3p` 429가 대기열에 들어가는지, 동시 실행이 늘 1개인지, 풀어 준 뒤 두 그룹이 모두 실소진으로 확정되는지를 본다. 대기열을 버리게 바꾸면 실패한다. **고쳐짐.**

## 지휘 지시 준수
- (1) `nr < pr`과 세 가지 시험: 지킴.
- (2) `block_agy_group_until_reset`과 `update_agy_quota` 근접 폴백 모두 가장 꽉 찬 창(동률이면 이른 리셋)을 고른다. 실소진 429의 근접 폴백은 `blocked_reason = "near"`로 두고, `>= threshold`이거나 proto3 None일 때만 `None`으로 둔다. **코드는 지킴. 근접 폴백 쪽 시험은 빠짐**(아래 [중간]).
- (3) 대기열 통합 시험 추가: 지킴. herdr-verify 1회 통과는 자체 점검에 적혀 있다. 감사 규칙에 따라 다시 돌리지 않았다.

## 지적

### [중간] `update_agy_quota` 근접 폴백의 「가장 꽉 찬 창」 선택을 지키는 시험이 없고, 자체 점검이 덮였다고 잘못 적음
- 자리: `crates/teamproxy-core/src/account_manager.rs:1153-1168`(근접 폴백 `near_windows` 정렬), `crates/teamproxy-core/tests/core_contracts.rs:582-636`
- 무엇이 틀렸나:
  - 지휘가 함께 고치라고 한 두 자리 가운데 `block_agy_group_until_reset`만 시험이 지킨다.
  - 자체 점검은 `agy_block_until_reset_and_exhaustion_pin_fullest_explaining_window_not_weekly`가 「capacity/exhaustion 모두 5h 리셋만 핀」을 검증한다고 적었다. 그러나 그 시험의 실소진 갱신 단계는 5h가 0.995(≥ threshold)라 `hard_reset` 갈래로만 간다. 근접 폴백 갈래는 한 번도 지나지 않는다.
  - 근접 폴백은 이런 경우에 도는 길이다: 비capacity(실소진) 429 뒤 사후 갱신에서 두 창이 모두 문턱 아래 여유 구간에 있을 때. 예: 5h 0.985(1시간 뒤 리셋)와 주간 0.982(6일 뒤 리셋).
- 근거:
  - 정렬을 b840281의 `max()`(가장 늦은 리셋)로 바꿔도 core 단위 34·core_contracts 14·server 단위 1·proxy_integration 17이 모두 통과한다. 돌연변이가 살아남는다.
  - 현재 코드의 동작 자체는 맞다. 위 장면을 임시 시험(`zz_audit_near_fallback_pins_fullest`, 사본에만 넣었다가 지움)으로 돌렸더니 `blockedUntil == r5`, `blockedReason == "near"`가 나왔다.
- 영향: 지금은 결함이 아니다. 다만 앞 차수 [중간]과 같은 「5h 근접이 주간 6일을 묶는」 결함이 이 갈래에서 다시 들어와도 막을 시험이 없다. 같은 규칙을 이미 두 번 고친 자리다.
- 고치는 방향: core_contracts에 시험 하나를 더한다.
  - 5h 0.985/r5, 주간 0.982/r7(+6일) 상태에서 `block_agy_group(id, "gemini", 60_000)`을 건 뒤 `update_agy_quota(..., Some("gemini"))`를 부르면, `blockedUntil == r5`이고 `blockedReason == "near"`인지 본다.
  - 이어서 0.40으로 회복한 갱신에서 차단이 풀리는지 본다.
  - 자체 점검의 해당 줄도 고친다.

## 운영 장면
- ① 깔리는 순간 쌓인 상태: 확인함. 옛 판(b840281 이전)은 near 차단을 만들지 않았으므로 옛 스냅샷의 `blockedUntil`은 `blockedReason` 없이(실소진) 복원되고 리셋까지 유지된다. JS와 같은 의미다. b840281 판이 운영에 깔린 적은 없다(착지 전).
- ② 같은 길이 두 번째 돌 때: 확인함.
  - 갱신이 도는 중에 온 두 번째 429는 새 통합 시험이 덮는다.
  - 같은 계정에 near 차단이 이미 있는데 capacity+near 429가 다시 오면, 고정 시각을 가장 꽉 찬 창으로 다시 고르고 `near`를 유지한다(JS와 같음).
- ③ 순서가 반대일 때(사전 갱신이 429 처리보다 늦게 끝남): 확인함. `merge_group`의 `kept_block`이 살아 있는 차단과 near 표시를 보존한다. near 자동 해제는 여유 구간 아래로 떨어질 때만 일어난다.
- ④ 외부 가정(구글 리셋 시각이 폴링 사이에 뒤로 밀림): 확인함. 근거는 JS 운영에서 나온 `ae43942` 커밋 주석과 그 시험이다(「an idle 5h reset slides forward by minutes between polls」). Rust가 이제 그 규칙을 그대로 따른다.

## 자체 점검의 사실성
- 고친 자리의 줄 번호, 호출자(`block_agy_group_until_reset`는 `proxy.rs`의 1곳과 시험), 시험 이름이 diff와 맞다.
- 「108개 통과」: 내가 돌린 core·server·cli는 74개이고, 나머지는 GUI 몫이라 맞을 만한 수치다(GUI는 이번 차수에 바뀐 것이 없어 다시 돌리지 않음).
- 틀린 곳은 위 [중간]의 시험 범위 서술 하나다.

```hc-findings
중간	crates/teamproxy-core/src/account_manager.rs:1163	update_agy_quota 근접 폴백의 가장 꽉 찬 창 선택을 지키는 시험이 없음(돌연변이 생존, 자체 점검은 덮였다고 잘못 적음)
```

판정: 감사 완료 atprru7-gz8ysq 높음 0·중간 1·낮음 0
