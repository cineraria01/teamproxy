# 감사 tp-gemini-usage 2차 — 0c82f781cbbb28b2218814de6a3b6ab77484e6e2 (읽기 전용)

- 감사자: Claude Opus 5.5(core 고침 직접 검토) + 하위 검토 1개(Opus 5.5 high: GUI·CLI 고침)
- 범위: `git diff 75672f5..0c82f78`(리베이스 포함 19파일), 그중 고침 커밋 `bce8865..0c82f78`(12파일 +2433/−398). 앞 보고서 `audit-atq3uo3-bqkkak.md`(중간 5·낮음 8), 자체 점검 5절, 원 지시문 `tp-gemini-usage-run.md`
- 판정: **높음 0 · 중간 0 · 낮음 5**

## 돌린 시험 (버리는 사본, 작업 트리 무변경)
- `cargo test -p teamproxy-core gemini_mcp` → 150 통과
- `cargo test -p teamproxy-cli --test gemini_mcp` → 45 통과, `cargo test -p teamproxy-cli accounts_usage` → 4 통과
- `cargo test -p teamproxy-gui` → 234 통과
- 고치기 전 코드에서 새 시험이 실패하는지: `git archive bce8865` 사본에 `exhausted_budget_warning_only_blocks_while_refill_is_in_future`만 옮겨 돌림 → **FAILED**(usage.rs:1480 단언). 나머지 새 시험은 새 타입(`AccountUsageUpdate` 구조체, `record_quota_hit_at`, 새 가짜 시나리오)을 써서 옛 코드에서 컴파일되지 않는다.
- 기준: merge-base = origin/main `61c59b9`(b9e41ff·c36f139 포함), 충돌 없음. 전체 검증은 규칙대로 돌리지 않았다. 띄운 프로세스는 모두 끝났다(pgrep 확인).

## 자체 점검 대조
- 5-1 표의 고친 자리·시험 이름이 실제로 있고 통과한다. 5-2 호출자 표도 git grep과 맞는다(`update_usage`·`record_usage_at`·`merge_scan`·`merge_scan_at`은 이제 시험에서만 쓰인다 — 아래 낮음 5).
- 낮음 10·11을 「유지」로 정한 까닭(기존 camelCase 규약 공유, 다시 읽으면 되살아나는 캐시)은 타당해 다시 세지 않았다.

## 앞 지적 고침 확인
| 앞 지적 | 결과 | 근거 |
|---|---|---|
| 중간 1 (429·한도 오류에 미소진 창 시각까지 차단) | 고침 | `resolve_reset_at_ms`가 호스트 일치 잠긴 모드·`refill_at`·100% 창만 본다. HTTP 429는 `record_quota_hit`을 부르지 않는다(`web.rs` RateLimited 줄기). 신호가 없으면 `clear_quota_hit`. 시험 `post_send_429_and_1037_without_exhaustion_never_block_next_turn_with_non_exhausted_window` |
| 중간 2 (Exhausted가 refill 지난 뒤도 차단) | 고침 | `active_pre_send_limit`의 Exhausted 분기가 앞날 `refill_at_ms`만 쓴다. 옛 코드에서 새 시험이 실패함을 확인 |
| 중간 3 (순서 반대 덮어쓰기) | 고침 | `apply_usage_update`가 `fetched_at`/`started_at` 비교로 오래된 쓰기를 버리고, 읽기 시작 뒤 기록된 한도(`quota_recorded_at_ms > started_at`)와 RateLimited 상태를 지킨다. 스캔도 `merge_scan_with_meta`로 같다. 시험: 가짜 EGO 중간 변이 훅으로 새로고침·스캔 실제 경로(`out_of_order_refresh_and_scan_…`) + 측정 없는 한도 기록만 있는 경우의 보호 경로(`apply_usage_update_protects_…`) |
| 중간 4 (VxUbXb 묵살·옛 잠금 되살림) | 고침 | `interpret_raw_usage`가 VxUbXb 오류·비200·꼴 변형을 「사용량을 읽지 못함(모드 한도 …)」로 남기고 `query_ok`/`mode_quota_ok`를 따로 들고 다닌다. `merge_from_previous_parts`는 `mode_quota_ok`면 옛 잠금·경고를 되살리지 않는다 |
| 중간 5 (main 충돌·스피너 관례) | 고침 | 사용량 대기 줄이 `Tone::Busy` + `status_line`(`busy::inline`), `busy_parts`·레이아웃 시험 9개. main 쪽 b9e41ff·c36f139 동작 손실 없음(`git diff 61c59b9 0c82f78` 확인) |
| 낮음 6 (턴 뒤 읽기 시간 몫) | 고침 | JS가 사용량 전체에 마감 하나(`deadline`/`remainingMs`)를 두고 Rust가 그 위에 5초 여유를 더한다 |
| 낮음 7·8·9·12·13 | 고침 | 하위 검토·시험으로 확인. 남은 잔손은 아래 낮음 1–3 |

## 낮음

1. **`accounts usage --json`이 전부 실패일 때 `error`·`message` 칸이 없다**
   - 자리: `crates/teamproxy-cli/src/gemini_mcp.rs:313`
   - 이 저장소의 다른 `ok:false` 응답은 `{"ok":false,"error":…,"message":…}` 꼴이다(`app_json.rs`). 이번 응답은 `ok:false`인데 `error`가 없어 `ok==false`면 `error`를 읽는 호출자는 null을 받는다. 종료 코드 규칙(전부 실패 1, 일부 실패 0)도 README·도움말에 없다.
   - 고치는 방향: `"error":"usage_all_failed"`와 한국어 `message`를 더하고 README에 종료 코드를 한 줄 적는다.
2. **문서는 이메일 미확인 계정을 「제외」라 하는데 코드는 「실패」로 센다**
   - 자리: `crates/teamproxy-core/src/gemini_mcp/web.rs:2213`, README.md:156, CLAUDE.md:32·50
   - 코드는 그 계정에 `last_error`를 쓰고 `failed`로 센다. 그래서 미확인 계정이 하나라도 있으면 늘 「일부 실패」, 모두 미확인이면 CLI 종료 1이다.
   - 고치는 방향: 문서를 「실패로 표시」로 고치거나, 코드에서 건너뛰고 total에서 뺀다.
3. **기록된 「한도 도달 · 시각」 표시가 GUI와 CLI에서 다르다**
   - 자리: `crates/teamproxy-gui/src/views/gemini_mcp.rs:348`, `usage.rs:1058`
   - GUI는 `or_else` 사슬이라 잠긴 모드·전체 한도가 있으면 기록된 한도 줄을 숨기고, CLI 요약은 둘 다 보인다. 동작에는 영향이 없다.
4. **한도 오류인데 소진 신호가 없으면(예: 일일 상한) 같은 계정이 계속 먼저 골라져 매 턴 보낸 뒤 실패한다**
   - 자리: `crates/teamproxy-core/src/gemini_mcp/web.rs:1287`(`finalize_post_send_error` QuotaExhausted), `usage.rs:735`(`resolve_reset_at_ms`)
   - 1차 지적 1의 권고대로 「신호가 없으면 막지 않음」이 됐다. 그 결과 1037 등이 일일 상한(`BOUNDED_CAP_DAILY`, `daily_remaining == 0`)처럼 초기화 시각이 없는 한도에서 나면, 다음 턴도 우선순위 1번 계정으로 가서 보낸 뒤 실패한다(보낸 뒤 재시도 0이라 넘기지 않음). main에는 한도 넘김이 아예 없어 회귀는 아니다.
   - 고치는 방향: `daily_remaining == Some(0)`을 신호로 쓰거나(초기화 시각을 실측할 수 있을 때), 시각 없는 한도 오류에 짧은 냉각(분 단위)을 둔다. 시험: 시각 없는 1037 두 턴 연속 장면.
5. **시험에서만 쓰는 공개 도우미가 출처 성공 여부를 틀리게 추정한다**
   - 자리: `crates/teamproxy-core/src/gemini_mcp/accounts.rs:595`(`merge_scan`), `:848`(`update_usage`), `:969`(`record_usage_at`)
   - `query_ok = has_measurements() || last_error.is_none()`, `mode_quota_ok = last_error.is_none()`이라, 「쿼리 실패·VxUbXb 성공」을 둘 다 실패로 보고 옛 잠금을 되살린다(중간 4가 막은 길). 지금 운영 경로는 모두 명시 플래그 판(`*_with_meta`, `record_usage_update_at`, `update_usages_at`)을 써서 영향이 없다.
   - 고치는 방향: 운영에서 안 쓰면 `#[cfg(test)]`로 내리거나 지운다.

## 운영 상태 넷
- ① 이미 쌓인 상태: 확인함. main의 등록부에는 `usage` 칸이 없고 새 칸 `quota_recorded_at_ms`도 `serde(default)`다. 1차 판(bce8865)은 착지하지 않아 그 꼴의 기록이 운영에 없다. 상주 옛 판 serve가 `usage` 칸을 지우는 것은 앞 낮음 11(유지 결정, 캐시라 다시 읽으면 복원).
- ② 같은 길 두 번째: 확인함. 두 번째 새로고침이 더 새 측정이면 덮고 한도 기록은 소진 신호가 없을 때만 지운다(`apply_usage_update_protects_…`의 T2 단계). 같은 계정 두 번째 턴이 시각 없는 한도면 낮음 4.
- ③ 순서 반대: 확인함. 새로고침·스캔이 턴보다 늦게 쓰는 장면을 가짜 EGO 중간 변이 훅으로 실제 경로에서 시험(`out_of_order_refresh_and_scan_never_overwrite_fresher_turn_quota_hit`). 다만 그 시험의 변이는 `fetched_at`을 앞날로 써서 「오래된 쓰기 버림」 줄기만 탄다. 「측정 없는 한도 기록 보호」 줄기는 단위 시험이 덮는다.
- ④ 외부 서비스 가정: HTTP 429는 이제 차단하지 않아 1차의 근거 없는 가정이 사라졌다. 1037 등의 의미(어느 한도인지)는 여전히 실측 근거가 없고, 시각이 없으면 막지 않는 쪽으로 정했다(낮음 4). 응답 꼴(`UsagePageQuery`·`VxUbXb`)은 레인의 실기 대조 기록(자체 점검 3절)에 기대며 감사는 실기를 다시 돌리지 않았다.

## 확인했고 문제 없는 것
- `record_quota_hit_at(None)`은 차단을 지우고, 보내기 전 차단은 실제 시각이 있을 때만 생긴다.
- 두 창이 다 소진이면 늦은 초기화 시각(`max`)까지 막는다. 둘 다 풀려야 쓸 수 있으므로 맞다.
- 보낸 뒤 재시도 0, 한도·과부하의 새 대화 재시도 금지는 그대로다.
- `summarize_pre_send_failures`가 모든 계정 한도일 때 `QuotaExhausted`(가장 이른 시각, 범위, 코드 중복 제거)를 돌려주고 EGO 호출 0이다.
- EGO 고정 스크립트의 허용 목록·쿠키 비저장·가린 이메일 규칙은 바뀌지 않았다.
- CLI 경로 가림(`redact_accounts_path` + `redact_log_line`)을 JSON·stderr 시험이 덮는다.

```hc-findings
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:313	accounts usage 전부 실패 JSON에 error·message 칸 없음, 종료 코드 문서 없음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:2213	이메일 미확인 계정을 문서는 제외라 하나 코드는 실패로 셈
낮음	crates/teamproxy-gui/src/views/gemini_mcp.rs:348	기록된 한도 도달 표시가 GUI와 CLI에서 다름
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1287	시각 없는 한도 오류(일일 상한 등)면 같은 계정이 계속 골라져 매 턴 보낸 뒤 실패
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:595	시험 전용 공개 도우미가 query_ok·mode_quota_ok를 틀리게 추정해 옛 잠금을 되살림
```
