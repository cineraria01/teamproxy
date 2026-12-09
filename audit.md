# 감사 atpsm8p-ks5nca (2차) — teamproxy-audit-core-server @hyeongsu-wsl — d17597e07117ecdf30e8528d8cb190da84cec43f

- 범위
  - 앞 차수(atpskzm-bwt240, 34968a1) 지적의 고침: `git diff 34968a1..d17597e` — 9개 파일, +441/−44줄
  - 그 고침이 새로 연 길
  - 나머지 범위는 앞 차수에서 본 곳이라 짧게 훑었다.
- 방식: 읽기 전용, 사본 `/home/ciner/.hctmp.noindex/ryUZ0b/rc`(HEAD d17597e). 원래 작업 트리는 바꾸지 않았다.
- 판정: **높음 0 · 중간 1 · 낮음 4 — 중간 1건을 고쳐야 착지할 수 있다.**

## 직접 돌린 검증 (별도 target `/tmp/audit-ks5nca-new.S8em`)
- `cargo test -p teamproxy-core -p teamproxy-server --no-fail-fast`
  - core lib 132(아래 낮음 3의 흔들림 1건 — 다시 돌린 단독 5회·묶음 6회는 모두 통과)
  - core_contracts 14
  - server lib 24, audit_cfg 6, audit_cursor 30, proxy_integration 44
  - 숫자가 자체 점검과 같다.
- `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings`: 종료 0
- 하드 제약
  - 추적되는 JS·TS·Python·셸 파일 0개
  - 이번 diff에서 새로 생긴 `#[cfg(target_os|unix|windows)]` 0줄
  - 새 의존성 없음
- **새 시험이 옛 코드에서 실제로 실패하는지 확인했다.**
  - 사본: `/tmp/audit-ks5nca-old.V8od`. d17597e에서 코드 hunk만 34968a1로 되돌리고 시험은 그대로 둔 뒤, 그 폴더 전용 target으로 빌드했다.

  | 지적 | 시험 | 옛 코드 | 새 코드 |
  |---|---|---|---|
  | H1 | `warmup::tests::a_reload_caller_hanging_up_never_strands_the_pass_holding_a_refresh_lock` | FAILED(warmup.rs:1920, 5초 초과) | ok |
  | M1 | `replay_safe_5xx_on_a_large_pool_spends_its_backoff_budget_and_stays_5xx` | FAILED(`left: 429 right: 503`) | ok |
  | M1 | `continuity_global_429_waits_out_its_deadline_and_replays_the_upstream_429` | FAILED(`"No eligible account available."`) | ok |
  | M2 | `audit_cursor::h2_request_hitting_replay_cap_exactly_does_not_stall` | FAILED(`stalled after 1097728 request bytes (cap 1048576)`) | ok |
  | M3 | `providers::anthropic::tests::closing_the_manual_channel_cancels_the_login_at_once` | FAILED(2초 안에 안 끝남) | ok |

## 앞 차수 지적은 어떻게 됐나
- **H1 고쳐짐.**
  - 패스를 `tokio::spawn`으로 띄우고, 그 JoinHandle을 Shared로 감싸 나눠 기다리게 했다. 단일 비행 슬롯은 태스크가 끝날 때 스스로 비운다.
  - 순서가 반대인 경우(태스크가 슬롯을 비우는 게 등록보다 먼저)는 생기지 않는다. 호출자가 `inner` std Mutex를 쥔 채 spawn과 `quota_reload = Some(..)`을 끝내기 때문이다.
  - 남은 작은 길은 낮음 2.
- **M1 고쳐짐.**
  - 고정 `4n+8` 상한을 없애고, 마지막 대기 뒤 반복 수를 세는 방어 상한만 남겼다.
  - `continue` 34곳을 모두 읽었다. 각 갈래는 제외 집합·5xx 재시도 수·연속 마감·모델 대체·리셋 크레딧 1회·`stale_429_retries` 중 하나를 쓰고, 그 예산이 끝나면 return한다.
  - 루프 밖의 `"No eligible account available."` 429는 지워졌다. 이제 모든 출구가 루프 안의 return이다.
  - 같은 고침이 연속 모드 429 대기 계산을 바꾸면서 정본과 어긋났다 → **중간 1**.
  - 상한 크기의 작은 틈은 낮음 1.
- **M2 고쳐짐.**
  - 재생 포기 조건을 `>= replay_cap`으로, 정지 조건을 `drop_sent && buffered >= REQUEST_HIGH_WATER`로 맞췄다.
  - 정지는 `drop_sent`일 때만 하고, `drop_sent`이면 쓰는 쪽이 보낸 청크를 버리며 `drained`를 울린다. 그래서 경계에서 서로 기다리는 일이 없다.
  - `replay_cap < REQUEST_HIGH_WATER`일 때의 버퍼 상한은 옛 판과 같다(최대 1 MiB + 한 청크).
- **M3 고쳐짐.**
  - 채널이 끊기면(`RecvError`) 「로그인 대기 중 취소되었습니다.」로 끝내고, 빈 붙여넣기만 콜백을 기다린다.
  - 호출부를 다시 봤다.
    - GUI `backend.rs:2714`는 취소 때 보내는 쪽을 버린다 → 이제 취소된다.
    - CLI `login_anthropic_oauth`는 `_tx`를 끝까지 쥔다 → 동작 변화 없음.
- **M4 고쳐짐.**
  - proxy_integration `cursor_lane_over_http1_is_local_only_answers_the_key_exchange_and_strips_its_prefix`가 세 장면을 덮는다.
    - ① serve 요청 403, 업스트림 0회
    - ② 키 교환(맞는 키 200·틀린 키 401)과 빈 RPC `{}`
    - ③ 접두어를 떼고 계정 bearer로 전달
  - audit_cursor `proxy_http1_openai_completion_reaches_fake_agent`가 ④ 실제 프록시를 거친 OpenAI 레인 성공 경로를 덮는다.
  - 비루프백 LAN 피어 장면은 시험에서 만들 수 없다. 그래서 serve 장면으로 같은 `!is_local` 판정을 덮었는데, 이 판단은 받아들일 만하다.
- **고친 낮음 5·8·17 확인함.**
  - 5: 빈 `codexRouter`는 꺼짐이고 시험이 있다.
  - 8: 끝 슬래시 접기를 `is_cursor_openai_path`와 레인 `handle_openai`가 같은 함수로 하고, 시험이 있다.
  - 17: `send_upstream_request`·`read_response_bounded`·`next_chunk`·`relay_raw`의 reqwest 오류에서 `without_url()`로 URL을 뺐다. 502 본문으로 가는 길은 `send_upstream_request` 하나다.
- **남긴 낮음 21건**: 자체 점검의 「남긴 낮음(까닭)」에 까닭이 적혀 있다(옛 판 enabled false 이관은 사람 결정, 12는 주문서대로, 14는 CLI 후속 레인 몫 등). 이미 앞 차수 장부에 있어 이 보고의 지적 목록에 다시 세지 않는다.

---

## 중간

### M1(2차). `crates/teamproxy-server/src/proxy.rs:3626-3632` — 연속 모드 전역 쿨다운이 `continuityMaxSleepMs`로 묶이지 않아, 429 한 번에 같은 풀의 연속 모드 요청이 모두 최대 5분 멈춘다
- **무엇이 틀렸나**
  - 이번 고침은 대기 시간을 `retry_ms = parse_retry_after_secs(&headers, 60, 300) * 1000`, `wait_ms = retry_ms.max(backoff)`로 바꿨다.
  - 그 값을 그대로 프로세스 공용 `shared_cooldown_until`에 넣는다.
  - 정본은 같은 자리에서 `ctx.continuity.deferMs(waitMs)`를 부르고, `deferMs`가 `Math.min(Math.max(10, ms), continuityMaxSleepMs)`(기본 30초)로 자른다(`b9f7cb6~1:src/server.js:687-690`, `:5436`).
  - 옛 Rust(b24e6b7, main)도 `parse_retry_after_secs(&headers, 5, 30)`으로 30초가 상한이었다.
  - 그래서 지금 코드는 아래처럼 정본보다 몇 배 길게 멈춘다.

    | 업스트림 응답 | 지금 코드의 쿨다운 | 정본 |
    |---|---|---|
    | `retry-after` 없음 | 60초 | 30초 |
    | `retry-after: 300` | 300초 | 30초 |

  - 이 쿨다운은 루프 맨 위 `wait_shared_cooldown`에서 **그 프로세스의 모든 연속 모드 요청**이 기다린다. Codex는 연속 모드가 기본으로 켜져 있다.
  - 그래서 계정 하나가 실패 넘김 예산을 다 쓴 429 한 번에, 다른 계정으로 바로 처리될 새 요청까지 같이 멈춘다.
  - 기본 마감 `continuityMaxWaitMs` 900초 안에서는 300초가 다 적용된다. 레거시 모드(마감 0)에서는 마감으로도 잘리지 않는다.
- **자체 점검의 사실 틀림**: 「continuity 전역 429 대기도 정본대로(retry-after·기본 60초·1~300초·마감까지)」라고 적었지만, 정본의 maxSleep 자르기가 빠져 있다.
  - 1~300초 자르기는 정본 5184-5186의 `retryAfter`(헤더 값) 계산이다.
  - 전역 대기에는 그 값이 `deferMs`를 거쳐 들어간다.
- **근거(재현)**
  - 사본 `/tmp/audit-ks5nca-probe.HeJ2/crates/teamproxy-server/tests/proxy_integration.rs`의 `audit_probe_continuity_cooldown_honors_max_sleep`
    - Codex 계정 2개, 업스트림은 늘 `429 retry-after: 120`
    - `continuityMaxWaitMs=4000`, `continuityMaxSleepMs=300`, `rateLimitFailovers=1`
  - 출력: `PROBE status=429 Too Many Requests elapsed_ms=4005 upstream_hits=4`
  - 300ms로 잘렸다면 4초 동안 여러 바퀴를 다시 시도했어야 한다. 실제로는 120초 쿨다운이 마감에서만 잘려 한 번에 4초를 기다렸고, 업스트림은 2바퀴(4회)만 맞았다.
- **고치는 방향**
  - 공용 쿨다운에 넣기 전에 `wait_ms.clamp(10, continuity_max_sleep_ms)`로 자른다(정본 `deferMs`).
  - 레거시 모드에서도 같은 자르기가 걸리게 한다.
  - 회귀 시험 하나를 더한다: 위 장면에서 `continuityMaxSleepMs`보다 오래 한 번에 멈추지 않는지, 또는 둘째 동시 요청이 maxSleep 안에 풀리는지.

---

## 낮음

1. **`crates/teamproxy-server/src/proxy.rs:2644` — 방어 상한이 모델 대체 바퀴를 계정 수만큼 세지 않는다(추정, 재현 안 함).**
   - 상한은 `n×(max_retries+2) + fallback_queue.len() + 16`이다.
   - 그런데 대체 모델마다 `reset_exclusions` 뒤 최대 n바퀴를 더 돈다. 5xx 백오프 대기도 이 셈을 0으로 돌리지 않는다.
   - 예: 대체 모델 3개 + 계정 10개에서 모든 모델이 404를 낸 뒤 마지막 모델이 5xx를 7바퀴 내면 약 110회다. 상한은 99회다.
   - 이때 상한에 먼저 닿아, 정해진 `overloaded_error` JSON 대신 마지막 업스트림 5xx 원문이 나간다. 상태 코드는 여전히 5xx라 피해는 작다.
   - 고치는 방향: 상한에 `fallback_queue.len() × n`을 넣는다.
2. **`crates/teamproxy-server/src/warmup.rs:801` — 떼어 낸 reload 패스가 패닉하면 단일 비행 슬롯이 영영 비지 않는다. 서버 종료에도 묶이지 않는다.**
   - 슬롯을 비우는 줄이 `run_quota_pass().await` 뒤에 있다. 그래서 패닉하면 그 줄이 돌지 않는다.
   - 그 뒤 모든 `/reload`는 저장된 `{"error": "task … panicked"}`를 돌려받는다. 앞 판의 Shared 방식도 같은 성질이었으니 회귀는 아니다.
   - `ProxyHandle::shutdown`의 `join_handles`에 들어가지 않는다. 다만 CLI는 종료 뒤 런타임이 내려가고 GUI는 서버를 프로세스 안에서 띄우지 않으므로, 지금 실제 영향은 없다.
   - 고치는 방향: Drop 가드로 슬롯을 비운다.
3. **`crates/teamproxy-core/src/config.rs:1709` — `config_lock_reclaims_empty_or_corrupt_lock_instead_of_deadlocking`의 3초 단언이 부하 때 흔들린다.**
   - 이 기계 load average 12.9일 때 core lib 전체 실행에서 1회 실패했다(`assertion failed: started.elapsed() < Duration::from_secs(3)`, 묶음 10.93초).
   - 바로 다음 단독 5회(0.22초)와 묶음 6회(1.7초)는 모두 통과했다.
   - 후보 원인(추정): 잠금 후보 파일의 `sync_all`(fsync)이 WSL 디스크 부하에 늦는 것.
   - 앞 차수 시험이고 이번 diff 밖이다. 다만 바쁜 워커에서 착지 검증(`herdr-verify`)을 거짓으로 떨어뜨릴 수 있다.
4. **`crates/teamproxy-server/tests/proxy_integration.rs:4414` — `fast_overload_backoff`가 병렬로 도는 시험 바이너리 전체의 환경변수를 바꾼다.**
   - 같은 바이너리에서 동시에 도는 다른 시험의 5xx·429 백오프가 조용히 50ms가 된다.
   - 지금 그에 기대는 시험은 없다(시간 단언은 모두 `< 3s` 쪽). 그래도 앞으로 백오프 시간을 재는 시험을 가린다.
   - 고치는 방향: 설정 칸이나 시험 전용 주입으로 바꾼다.

## 운영 상태 네 장면 (이번 고침의 새 동작)
- **① 이미 쌓인 상태**
  - H1 슬롯은 메모리 상태라 깔릴 때 남는 것이 없다.
  - M2·M3·M1은 디스크·옛 파일을 읽지 않는다 — 확인함(코드).
- **② 두 번째**
  - 진행 중인 패스에 두 번째 reload가 끼어들고, 패스가 끝난 뒤 슬롯이 비는 것을 확인함(H1 시험의 슬롯 비움 단언, 기존 `overlapping_reloads_join_one_pass`).
  - 연속 모드에서 쿨다운을 여러 번 기다리는 경우는 확인함(M1 continuity 시험). 다만 쿨다운 길이는 지적(중간 1).
- **③ 순서 반대**
  - 패스가 슬롯 등록보다 먼저 끝나는 경우: 등록이 끝날 때까지 std Mutex를 쥐고 있어 생기지 않는다 — 확인함(코드).
  - GUI 취소가 수동 코드보다 먼저 오는 경우: 시험 있음 — 확인함.
- **④ 외부 서비스 가정**
  - 429의 `retry-after` 해석과 전역 대기는 정본 server.js 5184-5186·5412-5437·687-690을 근거로 대조했고, maxSleep 자르기가 빠졌다 → 중간 1.
  - Cursor 레인의 키 교환과 빈 RPC는 앞 차수에서 정본 골든과 대조한 것과 같다.

## 재현 자료 (지우지 않음 — 사본과 원래 폴더는 바꾸지 않음)
- 옛 코드 + 새 시험: `/tmp/audit-ks5nca-old.V8od`
- 중간 1 재현: `/tmp/audit-ks5nca-probe.HeJ2`(`audit_probe_continuity_cooldown_honors_max_sleep`)
- 새 코드 빌드: `/tmp/audit-ks5nca-new.S8em`
- 남은 시험·대역 프로세스: 없음(`pgrep` 확인)

```hc-findings
중간	crates/teamproxy-server/src/proxy.rs:3626	연속 모드 전역 쿨다운이 continuityMaxSleepMs로 안 잘려 429 한 번에 같은 풀 연속 요청이 최대 300초 멈춤(정본·main은 30초)
낮음	crates/teamproxy-server/src/proxy.rs:2644	방어 상한이 모델 대체 바퀴×계정 수를 세지 않아 드문 설정에서 overloaded_error 대신 5xx 원문
낮음	crates/teamproxy-server/src/warmup.rs:801	떼어 낸 reload 패스가 패닉하면 단일 비행 슬롯이 영영 안 비고 종료에도 안 묶임
낮음	crates/teamproxy-core/src/config.rs:1709	설정 잠금 회수 시험의 3초 단언이 기계 부하 때 흔들림(1회 실패·재실행 11회 통과)
낮음	crates/teamproxy-server/tests/proxy_integration.rs:4414	fast_overload_backoff가 병렬 시험 전체의 백오프 환경변수를 바꿈
```
