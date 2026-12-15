# 감사 tp-gemini-usage 1차 — 75672f59be30227a015d1d6fcd4d86c671a2b5a3 (읽기 전용)

- 감사자: Claude Opus 5.5 (지휘 겸 core EGO·usage·accounts 직접 검토), 하위 검토 2개(Opus 5.5 high: GUI·CLI / web.rs·stream·error·protocol)
- 범위: `git diff origin/main...75672f5` (기준 1ee1f37, 21파일 +5755/−141), 원 지시문 `tp-gemini-usage-run.md`, 자체 점검 `tp-gemini-usage.precheck.md`
- 판정: **높음 0 · 중간 5 · 낮음 8**

## 돌린 시험 (버리는 사본, 작업 트리 무변경)
- `cargo test -p teamproxy-core gemini_mcp` → 140 통과
- `cargo test -p teamproxy-cli --test gemini_mcp` → 45 통과
- `cargo test -p teamproxy-gui gemini` → 34 통과, `cargo test -p teamproxy-gui usage` → 29 통과
- `git merge-tree --write-tree origin/main 75672f5` → `crates/teamproxy-gui/src/views/gemini_mcp.rs` 내용 충돌 (`views/mod.rs`는 자동 병합)
- 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않았다. 실기 EGO 실행은 하지 않았다(사용자 실제 프로필을 쓰므로).
- 새 시험이 옛 코드에서 실패하는지: 새 시험은 모두 새 타입·함수(`QuotaExhausted`, `AccountUsage`, `send_with_after_usage` 등)를 써서 origin/main에서는 컴파일부터 안 된다. 그래서 따로 돌리지 않았다.

## 자체 점검 대조
- 적힌 시험 이름이 실제로 있고 통과한다. 하드 제약(순수 Rust·OS 분기·스크립트 0건)도 diff 안에서 어긋난 곳이 없다.
- 빠진 것: 「순서 반대」(새로고침과 턴이 겹치는 장면)와 「보낸 뒤 429 + 이전 사용량 있음」 장면을 다루지 않았다. 아래 중간 1·3이 바로 그 자리다.

## 중간

### 1. 보낸 뒤 한도 오류나 HTTP 429 한 번에, 다 쓰지 않은 창의 초기화 시각까지 계정을 막는다
- 자리: `crates/teamproxy-core/src/gemini_mcp/usage.rs:703` `resolve_reset_at_ms`, 그리고 이 값을 `record_quota_hit`으로 기록하는 `web.rs:1197`(QuotaExhausted)·`web.rs:1233`(RateLimited)
- 무엇이 틀렸나: `resolve_reset_at_ms`의 마지막 대안 두 가지가 사용률을 보지 않는다. 5시간 창 초기화 시각을 무조건, 그다음 주간 창 초기화 시각을 무조건 돌려준다. `finalize_post_send_error`는 그 값을 `quota_limited_until_ms`로 저장하고, `active_pre_send_limit`은 그 시각이 지날 때까지 보내기 전 단계에서 계정을 건너뛴다.
- 재현 경로:
  - 5시간 창이 5%인 계정이 턴을 보냈다가 HTTP 429(일시적 속도 제한)를 받는다.
  - `RateLimited` 줄기에서 `resolve_reset_at_ms(Query)`가 5시간 창 초기화 시각을 돌려준다.
  - 그 결과 이 계정은 최대 5시간 제외된다. 5시간 창이 없으면 주간 초기화 시각까지, 즉 최대 7일이다.
  - 건너뛴 계정은 턴 뒤 사용량 읽기도 일어나지 않는다. 그래서 수동 새로고침 전에는 풀리지 않는다.
  - 고치기 전에는 HTTP 429가 상태 표시만 바꿨다. 이 레인이 동작을 바꿨다.
- 같은 이유로 1173·8 같은 코드도 실제 풀리는 시각과 무관한 시각을 「한도 도달 · <시각>」으로 보이고, 그때까지 막는다.
- 시험 누락: `multiPostSendFail429` 시험은 이전 사용량이 없는 등록부로 돌아서 이 경로를 타지 않는다.
- 고치는 방향:
  - 차단 시각은 실제 신호에서만 얻는다. 신호는 셋이다: 맞는 호스트의 `disabledModes.refillAt`, `refillAt`, 사용률 100%인 창의 초기화 시각.
  - 셋 다 없으면 `quota_limited_until_ms`를 비워 둔다. 문구에는 시각 없이 표시하고 차단하지 않는다.
  - HTTP 429는 기록하지 않거나 짧게만 막는다.
  - 시험: 사용률이 낮은 계정이 보낸 뒤 429·1037을 받아도 다음 턴에서 넘김 대상이 아님을 확인한다.

### 2. 예산 경고 Exhausted가 `refillAt`이 지난 뒤에도 5시간·주간 초기화 시각까지 막는다
- 자리: `usage.rs:769` (`active_pre_send_limit`의 `budget_warning == Exhausted` 분기)
- 무엇이 틀렸나: `refill_at_ms`가 지나면 5시간 창 초기화 시각으로, 그것도 지나면 주간 창 초기화 시각으로 대신한다. 둘 다 사용률과 무관하다. VxUbXb가 한 번 Exhausted를 준 계정은 실제로 다시 찼어도 최대 7일 동안 보내기 전 단계에서 건너뛰어진다. 1번처럼 자동으로 다시 읽을 기회도 없다.
- 시험 누락: `active_pre_send_limit_covers_windows_budget_disabled_modes_and_recorded_hits`는 `refill_at`이 아직 앞날인 경우만 본다.
- 고치는 방향: Exhausted는 `refill_at_ms`가 앞날일 때만 막는다. `refill_at`이 지난 경우의 시험을 더한다.

### 3. 새로고침·스캔이 턴보다 늦게 쓰면, 더 새 측정값과 한도 기록을 덮는다 (순서 반대 장면)
- 자리: `crates/teamproxy-core/src/gemini_mcp/accounts.rs:671` `update_usage`, `web.rs:2116`(`refresh_usage`가 모든 계정을 읽은 뒤 끝에 한 번 `update_usages_at`), 스캔의 `merge_scan`
- 무엇이 틀렸나: 잠금 → 다시 읽기 → 병합 순서라서 켜기·끄기·순서 같은 다른 칸은 잃지 않는다. 문제는 측정 시점 비교가 없다는 것이다.
- 재현 경로:
  1. GUI 새로고침이 계정 A를 T0에 읽는다(정상).
  2. B·C를 읽는 사이에 다른 프로세스(`gemini-mcp serve`)의 턴이 A에서 1037을 받는다. T1에 `RateLimited`와 `quota_limited_until`이 기록된다. EGO 잠금이 실행 하나 단위라 이렇게 끼어들 수 있다.
  3. 새로고침이 T2에 A의 T0 값을 쓴다. 상태는 `Ready`가 되고, 새 값에 측정치가 있어 `merge_from_previous`는 아무것도 살리지 않는다. 한도 기록이 사라진다.
  4. 다음 턴은 A로 보내져 보낸 뒤 실패한다.
- 시험 누락: 이 순서를 다루는 시험이 없다. 운영 장면 ③에 해당하고, 시험이 덮지 않는 가정이다.
- 고치는 방향:
  - `update_usage`에서 새 값의 `fetched_at_ms`(또는 읽기 시작 시각)가 저장된 값보다 오래되면 측정치와 상태를 덮지 않는다.
  - 읽기 시작 뒤에 기록된 `quota_limited_until`은 지우지 않는다.
  - 가짜 EGO의 중간 변이 훅(선행 레인에서 만든 것)으로 시험한다.

### 4. VxUbXb 실패·응답 꼴 변화가 조용히 묻히고, 쿼리 실패 때는 옛 잠금 정보가 되살아난다
- 자리: `web.rs:452` `interpret_raw_usage`, `usage.rs:852` `merge_from_previous`
- 무엇이 틀렸나:
  - (a) 다음 경우를 모두 버리기만 한다: `vx_status`가 200이 아님, `vx_error`가 있음, `parse_vxubxb_response`가 Err. 쿼리만 성공하면 `last_error`가 None이라 잠긴 모드 정보 없이 정상으로 보인다. 지시문의 「응답 꼴이 다르면 「사용량을 읽지 못함(까닭)」으로 명시 실패」에 어긋난다.
  - (b) 쿼리는 실패하고 VxUbXb는 성공해 「잠긴 모드 없음·경고 없음」을 받은 경우다. `merge_from_previous`는 '못 읽음'과 '읽었는데 비어 있음'을 구분하지 못한다. 그래서 옛 `disabled_modes`·`refill_at_ms`·`budget_warning=Exhausted`를 되살린다. 2번과 겹치면 오래 막는 원인이 된다.
- 고치는 방향: VxUbXb 결과를 '읽음/못 읽음'으로 따로 들고 다닌다. 못 읽었으면 까닭을 남기고, 읽었으면 옛 값을 되살리지 않는다. 시험: VxUbXb만 꼴이 다른 경우와, 쿼리 실패에 VxUbXb는 비어 있는 경우.

### 5. origin/main과 충돌하고, 새 「사용량 읽는 중…」 대기 줄이 main의 스피너 관례를 따르지 않는다
- 자리: `crates/teamproxy-gui/src/views/gemini_mcp.rs:201` 부근(Refreshing 줄, `Tone::Neutral`, `text(...)` 직접 그림), 시험 `usage_refresh_button_enablement_and_status_lines`의 `Tone::Neutral` 단언
- 무엇이 틀렸나:
  - 이 브랜치 뒤로 origin/main에 b9e41ff(「모든 사용자 대기 옆에 도는 표시」)와 c36f139가 들어갔다.
  - `git merge-tree` 결과 `views/gemini_mcp.rs`의 `render_card` 첫머리가 내용 충돌한다. `card_model(ui)`와 새 `status_line` 도우미가 부딪힌다.
  - 충돌만 풀고 합치면 새 「사용량 새로고침」 대기 줄만 도는 고리 없이 남는다. 시험도 Neutral을 굳히고 있다.
- 고치는 방향:
  - rebase할 때 Refreshing을 `Tone::Busy` + `status_line`(`busy::inline`)로 바꾼다.
  - main 시험의 `busy_parts` 목록에 usage_refresh를 더하고, 위 단언을 Busy로 고친다.

## 낮음

6. **턴 뒤 사용량 읽기의 시간 몫이 20초뿐이라 턴 결과를 잃을 수 있다**
   - 자리: `crates/teamproxy-core/src/gemini_mcp/ego.rs:584` 부근(`usage_budget`), `ego_script.rs` `fetchUsageInPage`
   - 페이지 안 요청은 차례로 최대 약 10개다: 번들 2–8개, xsrf, executeQuery, VxUbXb. 요청마다 20초 제한이다.
   - 그런데 Rust 쪽 실행 마감은 사용량 몫으로 20초만 더한다. 턴이 제한 시간 가까이 쓴 뒤 읽기가 느리면 EGO 실행이 강제로 끝난다. 그러면 이미 받은 답을 잃고 `Timeout`이 된다.
   - 고치는 방향: JS에 사용량 전체 마감 하나를 두거나, 몫을 요청 수에 맞춰 잡는다.
7. **「EGO 필요」 표시가 다른 작업이 성공한 뒤에도 남는다**
   - 자리: `crates/teamproxy-gui/src/views/gemini_mcp.rs:407`, `state.rs:775`·`:833`
   - 새로고침이 EGO 없음으로 끝난 뒤 스캔이 성공해도 `usage_refresh` 상태가 그대로 남는다. 그래서 「설치 페이지 열기」와 「EGO 브라우저가 필요합니다」가 계속 보인다. 순서가 반대여도 같다.
8. **풀리는 시각이 지난 잠긴 모드·「전체 한도 도달」이 계속 보인다**
   - 자리: `views/gemini_mcp.rs:335`
   - 바로 옆 `quota_limited_until_ms` 분기는 `> now`로 거르는데, 이 둘은 거르지 않는다.
   - CLI 요약 `format_usage_summary_ko`에는 「전체 한도 도달」 표시 자체가 없다.
9. **CLI `accounts usage` 성공 경로를 실제 명령으로 몰고 가는 시험이 없다**
   - 자리: `crates/teamproxy-cli/src/gemini_mcp.rs:400`
   - 성공 시 JSON 계약(`ok/total/updated/failed/accounts/results`)과 종료 0이 시험되지 않는다. 가짜 ego-browser가 core 크레이트의 `cfg(test)` 안에만 있어서 생기는 구조적 공백이다(기존 `scan`도 같다).
   - 전부 실패해도 종료 코드가 0이다.
10. **JSON 키 표기가 섞여 있다**
    - 자리: `accounts.rs` `AccountPublicView`/`AccountRef`
    - 바깥은 `profile_id`처럼 밑줄 표기이고, 안의 `usage`는 `fiveHour`/`percentUsed`처럼 낙타 표기다. 시험이 이 꼴을 계약으로 굳혔다. 첫 공개 전에 정하는 편이 싸다.
11. **깔리는 순간 상주하는 옛 판 `gemini-mcp serve`가 `usage` 칸을 지울 수 있다**
    - 자리: `accounts.rs:229` (`GeminiWebAccount`에 모르는 칸 보존 장치 없음)
    - 이 맥에 `/Applications/TeamProxy.app/... teamproxy agy gemini-mcp serve`(pid 31388, 옛 판)가 지금 떠 있다. 업데이트 직후 이 프로세스가 상태를 기록하면 새 `usage` 칸이 사라진다.
    - 다시 읽으면 되살아나는 캐시라 데이터 손실은 아니다.
12. **모든 계정이 한도일 때와 계정을 직접 지정했는데 한도일 때의 시험이 없다**
    - 자리: `web.rs:1557` 부근
    - 계정이 둘 이상이면 `summarize_pre_send_failures`가 `NoUsableAccount`를 돌려준다. 그래서 오류 종류가 `quota_exhausted`가 아니게 되고, MCP 안내 문구와 가장 이른 초기화 시각이 빠진다.
13. **잔손 넷**
    - 자리: `web.rs:1265` 부근 외
    - `finalize_post_send_error`의 `other` 줄기(과부하·Upstream)는 같은 실행에서 읽은 `raw_usage`를 버린다.
    - 저장값으로 보내기 전 걸러도 `last_checked_ms`가 지금 시각으로 갱신된다. 실제로 확인하지 않았는데 방금 확인한 것처럼 보인다.
    - `refresh_usage` 도중 계정이 지워지면 `total`과 `updated + failed`가 어긋난다.
    - 꺼진 계정도 `refresh_usage`가 EGO로 읽는다. 의도라면 문서에 적는다.

## 운영 상태 넷
- ① 이미 쌓인 상태:
  - 옛 등록부(usage 없음)는 무손실로 읽히고, GUI는 「미측정」, CLI는 한 줄로 보인다(시험 `legacy_v1_registry_without_usage_reads_and_saves_losslessly` 등). 확인함.
  - 상주 옛 판 serve가 칸을 지우는 문제는 지적 11.
- ② 같은 길 두 번째: 두 번째 새로고침은 「읽는 중 → 완료」로 깨끗하다(GUI 상태 시험). 다만 보낸 뒤 오류 한 번이 다음 턴들을 오래 막는 문제는 지적 1·2.
- ③ 순서 반대: 새로고침이 턴보다 늦게 쓰는 경우가 지적 3.
- ④ 외부 서비스 가정:
  - Gemini 웹 응답 꼴(`UsagePageQuery` pools, `VxUbXb` 9원소, 시그니처 번들 사슬)은 레인이 이 맥에서 실제 계정 3개를 `/usage` 화면과 대조했다고 기록했다(자체 점검 3절). 감사는 실기를 다시 돌리지 않았다.
  - HTTP 429와 gRPC 8의 의미(일시 제한인지 한도 소진인지)는 근거 없는 가정이다. 지적 1의 위험이 여기서 나온다.

## 확인했고 문제 없는 것
- EGO 고정 스크립트:
  - 허용 목록에 executeQuery 1건만 더했다.
  - 시그니처는 고정 상수가 없다. 페이지 미리 읽기 데이터나 `gstatic` islands 번들 사슬에서 `credentials: "omit"`으로 그때그때 찾는다. 파일명은 안전 문자 120자 이하, 접두는 고정이다.
  - 못 찾으면 `signature_missing` 등 명시 실패하고, 추측 값으로 보내지 않는다.
  - `UsageFetchSpec` Debug에 xsrf·`at`가 나오지 않는다.
- 턴 뒤 읽기:
  - 같은 `ego-browser nodejs` 실행 안에서 읽는다(시험에서 기록 3회).
  - 읽기에 실패해도 답이 돌아오고, 이전 측정값이 보존된다.
- 한도 분류:
  - 우선순위는 1061 > Remy(1173·1023) > 일반 쿼리 > 과부하 > Upstream이다.
  - 한도·과부하는 새 대화 재시도 대상이 아니다. 보낸 뒤 재시도 0이 유지된다.
- 보내기 전 넘김:
  - EGO를 띄우기 전에 넘긴다.
  - 고정 대화 짝이 한도면 사유와 함께 다음 계정의 새 대화로 간다.
  - 초기화가 지나면 다시 쓴다.
- 등록부: 잠금 → 다시 읽기 → 병합 → 0600 원자 쓰기다. 파일이 없으면 만들지 않는다. 이메일 원문·쿠키를 저장하지 않는다.
- GUI·CLI:
  - 계정 줄은 `dashboard::gauge_widget`을 재사용한다(`pub(crate)`로 연 것만 바뀜).
  - 30분 넘은 값은 흐리게 보인다.
  - 2초 상태 새로고침은 EGO를 띄우지 않는다.
  - 새로고침과 스캔·등록·계정 편집이 서로 막고, 늦게 온 옛 읽기는 버린다.
  - MCP `gemini_status`·`gemini_models`에는 가린 이메일만 나간다.
  - 도움말·`command_help`가 갱신됐다.

```hc-findings
중간	crates/teamproxy-core/src/gemini_mcp/usage.rs:703	보낸 뒤 429·한도 오류 한 번에 사용률 무관한 5시간·주간 초기화 시각까지 계정 차단
중간	crates/teamproxy-core/src/gemini_mcp/usage.rs:769	예산 Exhausted가 refillAt 지난 뒤 5시간·주간 초기화 시각까지 계속 차단
중간	crates/teamproxy-core/src/gemini_mcp/accounts.rs:671	새로고침·스캔이 늦게 쓰면 턴의 한도 기록·새 측정을 덮음(순서 반대, 시험 없음)
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:452	VxUbXb 실패·꼴 변화 묵살, 쿼리 실패 시 옛 잠금 정보 되살림
중간	crates/teamproxy-gui/src/views/gemini_mcp.rs:201	origin/main과 충돌, 새 사용량 대기 줄이 main 스피너 관례(Busy) 미적용
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:584	턴 뒤 사용량 읽기 시간 몫 20초뿐이라 느리면 받은 답을 잃을 수 있음
낮음	crates/teamproxy-gui/src/views/gemini_mcp.rs:407	「EGO 필요」 표시가 다른 작업 성공 뒤에도 남음
낮음	crates/teamproxy-gui/src/views/gemini_mcp.rs:335	풀린 시각 지난 잠긴 모드·전체 한도 표시 남음, CLI 요약엔 전체 한도 표시 없음
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:400	accounts usage 성공 경로 시험 없음, 전부 실패해도 종료 0
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:305	공개 JSON 바깥 snake_case·usage 안 camelCase 섞임
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:229	상주 옛 판 gemini-mcp serve가 기록하면 usage 칸이 지워짐
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1557	전 계정 한도·지정 계정 한도 시험 없음, NoUsableAccount로 한도 종류 잃음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1265	other 줄기 raw_usage 버림·last_checked_ms 갱신·total 불일치·꺼진 계정 읽기
```
