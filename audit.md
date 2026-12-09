# 감사 atpskzm-bwt240 — teamproxy-audit-core-server @hyeongsu-wsl — 34968a11d0d4e70f59844a95c16ac227bb16c182

- 범위: `git diff origin/main(b24e6b7)...34968a1` — 31개 파일, +15130/−2153줄
- 방식: 읽기 전용, 사본 `/home/ciner/.hctmp.noindex/docdVL/rc`(HEAD 34968a1). 감사자 4명이 영역을 나눠 맡았다(Opus 5.5 high). 맡은 영역은 ① account_manager·subscription ② config·byok·sse·tls·providers·platform ③ proxy·remote ④ warmup·cursor_h2·cursor_lane. 지휘(이 세션)는 높음·중간 지적을 모두 재현 시험으로 다시 확인했다.
- 판정: **높음 1 · 중간 4 · 낮음 26 — 착지 불가**(높음 1건, 중간 4건).

## 직접 돌린 검증 (작업 트리 변경 없음, 별도 target `/tmp/audit-bwt240-target.rloW`)
- `cargo test -p teamproxy-core -p teamproxy-server --no-fail-fast`: 실패 0건.
  - core: lib 130, core_contracts 14
  - server: lib 23, audit_cfg 6, audit_cursor 28, proxy_integration 41
  - 레인 자체 점검의 숫자와 같다.
- `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings`: 종료 0, 경고 0.
- 하드 제약 세 가지:
  - JS·TS·Python·셸 추적 파일 0개.
  - `cargo tree`에 openssl·native-tls·aws-lc·ring 없음.
  - `teamproxy-platform` 밖 `#[cfg(target_os|unix|windows)]`·`cfg!(…)` 0줄.
  - 새로 생긴 `create_private_dir_all`은 platform 세 OS 파일에만 있다.
- 새 시험이 옛 코드에서 실제로 실패하는지 확인했다. 옛 트리는 별도 mktemp target으로 빌드했다. 공용 target을 쓰면 cargo가 새 산출물을 그대로 다시 써서 거짓 통과가 나는 것을 확인했기 때문이다.
  - BYOK 인코딩 우회 시험(21개 경로 × 3풀): 옛 코드에서 48건이 우회되어 실패, 새 코드에서 0건.
  - `local_teamproxy_surface_needs_key_…`의 키 없는 호출 3개: 옛 코드는 200(계정 삭제 포함)이라 실패, 새 코드는 401.
  - `h2_agent_run_streams_both_ways_before_request_end`: 옛 코드는 5초 초과로 교착해 실패, 새 코드는 통과.

---

## 높음

### H1. `crates/teamproxy-server/src/warmup.rs:797-802` — reload 호출자가 끊기면 계정의 토큰 갱신 잠금이 영구히 묶인다
- **무엇이 틀렸나**:
  - `refresh_quota_all`의 단일 비행은 `async move { me.run_quota_pass().await }.boxed().shared()`(Shared 미래)이고, 그 사본을 `inner.quota_reload`에 계속 보관한다.
  - Shared 미래는 기다리는 쪽이 poll해야만 진행된다. 그래서 유일한 호출자가 사라지면 패스가 중간에 멈춘 채 남는다.
  - 이 패스가 `ensure_token_fresh` 안에서 계정별 `tokio::Mutex`(account_manager.rs:2330 `let _guard = lock.lock().await;`)를 쥔 채 멈추면, 그 계정으로 가는 요청이 모두 무기한 기다린다(proxy.rs:2824, cursor_h2.rs:511). 백그라운드 `refresh_lapsed_tokens`도 같이 멈춘다.
  - 다음 수동 reload가 같은 Shared를 다시 기다려야 풀린다.
- **어디서 끊기나**: `/teamclaude/reload`(proxy.rs:1849)와 `/teamproxy/reload`(proxy.rs:2267)는 이 미래를 hyper 핸들러 안에서 직접 await한다. 아래 경우에 핸들러 미래가 버려진다.
  - 클라이언트의 Ctrl-C
  - `remote_call`의 120초 타임아웃
  - GUI 요청 타임아웃
- **옛 코드와 정본**: 옛 코드에는 단일 비행이 없어서 생기지 않던 일이다(회귀). 정본 JS `joinQuotaReload`는 기다리는 쪽이 없어도 끝까지 돈다.
- **근거(재현)**: 감사자가 임시 사본 `warmup::tests`에 넣은 시험을 지휘가 다시 돌렸다. 조건은 Codex 계정, 곧 만료되는 토큰, 갱신 응답 1.5초 지연이다.
  - `audit_control_full_reload_then_refresh_is_fast`(reload를 끝까지 기다림): ok
  - `audit_dropped_reload_caller_wedges_refresh_lock`(`timeout(300ms, refresh_quota_all())`로 호출자를 끊은 뒤 `timeout(5s, ensure_token_fresh(id, true))`): **FAILED**(warmup.rs:1674 panic, 5초 초과)
  - 시험 파일: `/home/ciner/.hctmp.noindex/Xh8Cb9/tmp.q3oE4mcJ20/crates/teamproxy-server/src/warmup.rs`
- **고치는 방향**:
  - 패스를 `tokio::spawn`으로 따로 띄우고, 그 `JoinHandle`(결과)을 Shared로 나눠 기다리게 한다. 그러면 호출자 생존과 상관없이 패스가 끝까지 돈다.
  - 「호출자를 끊어도 같은 계정의 `ensure_token_fresh`가 바로 끝난다」는 회귀 시험을 더한다.

## 중간

### M1. `crates/teamproxy-server/src/proxy.rs:2630`(+3622-3640, 3683-3687) — 계정이 3개 이상이면 GET 5xx가 429로 바뀐다
- **무엇이 틀렸나**:
  - 반복 상한 `let max_loops = (account_count().max(1) * 4) + 8;`은 옛 코드(1908)와 같다.
  - 이번에 새로 들어온 「모든 계정이 5xx → 백오프 후 다시 돌기」 루프는 한 바퀴에 계정 수 n만큼 돌고, `max_retries`(기본 6)+1바퀴를 돈다. 필요한 반복 수는 약 7n이다.
  - n≥3이면 4n+8보다 많아서 상한에 먼저 닿는다. 그러면 루프 밖의 `"No eligible account available."` 429(Retry-After 5)가 나간다.
  - 주문서 17번 「`has_other_candidate`로 404/503/5xx의 429 변질 방지」와, 정본 server.js의 6회 재시도 뒤 5xx 통과에 어긋난다.
- **근거(지휘 재실행)**: `/tmp/audit-new.DzA2/…/tests/audit_probe.rs::probe_get_5xx_on_three_accounts`(계정 3개, 업스트림이 GET에 늘 503, 백오프 50ms)의 결과는 `status=429 Too Many Requests upstream_hits=20 body={"error":{"message":"No eligible account available.","type":"rate_limit_error"}}`였다. 업스트림 20회는 3×4+8과 정확히 같다.
- **같은 원인(추정, 재현 안 함)**: `continuityMaxWaitMs=0`일 때 쓰는 연속 모드 429 경로(3600-3613)도 n≥3이면 `last_429` 대신 일반 429로 끝날 수 있다.
- **고치는 방향**:
  - 고정 상한 대신 각 예산(overload 재시도 수, 제외 집합, 연속 마감)으로 끝내게 한다. 아니면 상한을 `n*(max_retries+2)+여유`로 잡는다.
  - 루프가 다 돌고 끝날 때는 마지막 5xx나 `last_429`를 돌려준다.
  - 계정 3개짜리 회귀 시험을 더한다.

### M2. `crates/teamproxy-server/src/cursor_h2.rs:245`·`:261` — 요청 바디가 재생 상한에 정확히 닿으면 영구 정지한다
- **무엇이 틀렸나**: 정지 조건과 재생 포기 조건이 경계에서 어긋난다.
  - 정지 조건(245): `log.buffered >= shared.replay_cap.max(REQUEST_HIGH_WATER)`
  - 재생 포기 조건(261): `if log.buffered > shared.replay_cap { log.drop_sent = true; }`
- **장면**:
  - `buffered == replay_cap`이면 펌프는 `drained` 신호를 기다린다. 그런데 `drained`는 `drop_sent` 뒤에만 울린다.
  - 응답 헤더 전이라 커밋도 없다. 바디 끝을 기다리는 unary 업스트림과 서로 기다리게 된다.
  - 기본 32 MiB는 16 KiB 프레임 2048개와 정확히 같다. 그래서 최대 크기 프레임으로 32 MiB가 넘는 바디를 보내면 늘 이 경계를 밟는다.
- **근거(지휘 재실행)**: `/home/ciner/.hctmp.noindex/Xh8Cb9/tmp.q3oE4mcJ20/…/tests/audit_h2_big.rs`
  - `request_hitting_the_replay_cap_exactly_does_not_stall`(상한 1 MiB, 정확히 16 KiB × 128): **FAILED** `stalled after 1081344 request bytes (cap 1048576)`
  - 대조 시험 `big_bodies_both_ways_do_not_stall`(경계가 어긋나는 3 MiB): ok
- **고치는 방향**: 두 조건을 같은 부등호로 맞춘다(`>= replay_cap`이면 `drop_sent`). 경계에 정확히 닿는 프레임 회귀 시험을 audit_cursor에 더한다.

### M3. `crates/teamproxy-core/src/providers/anthropic.rs:509-514` — GUI 로그인 「취소」가 더는 로그인을 멈추지 않는다
- **무엇이 틀렸나**:
  - 새 코드: `match manual.ok().map(|raw| parse_manual_anthropic_code(&raw, Some(&state))) { Some(Ok(Some(code))) => code, Some(Err(e)) => return Err(e), _ => callback.await?, }`
  - `_` 갈래에는 빈 붙여넣기(`Ok(None)`)만이 아니라 보내는 쪽이 끊긴 경우(`Err(RecvError)` → `None`)도 들어간다.
  - 옛 코드(b24e6b7:361)는 끊김을 `"로그인 대기 중 취소되었습니다."`로 끝냈다.
- **장면**:
  - GUI `cancel_active_login`(state.rs:408)은 iced 스트림만 abort하고 `manual_code_tx = None`으로 보내는 쪽을 버린다.
  - 실제 로그인은 `backend.rs:2686`의 `tokio::spawn` 안에서 돌기 때문에, 콜백 포트를 연 채 최대 600초 동안 살아 있다.
  - 그사이 브라우저 탭에서 로그인을 마치면 `backend.rs:2910`의 `atomic_config_update` + `plan_oauth_import`가 계정을 조용히 저장한다. 사용자는 취소한 줄 안다.
  - CLI `login_anthropic_oauth`는 `_tx`를 살려 두므로 영향이 없다. 지휘가 확인했다.
- **근거**:
  - 감사자 시험(보내는 쪽을 버리고 2초 대기): 새 코드는 「STILL WAITING」으로 실패, 옛 코드는 0.20초 만에 취소 오류로 통과.
  - 레인 시험 `empty_manual_input_keeps_waiting_for_the_browser_callback`은 `"   "` 붙여넣기만 보고, 끊김 경우는 덮지 않는다.
- **고치는 방향**: 받기가 `Err(_)`(끊김)면 옛날처럼 취소 오류로 끝낸다. `Ok(raw)`이면서 파싱 결과가 `Ok(None)`(빈 붙여넣기)일 때만 `callback.await`로 넘긴다. 끊김 회귀 시험을 더한다.

### M4. `crates/teamproxy-server/src/proxy.rs:1406-1425`, `:1498-1503` — HTTP/1.1 Cursor 레인 경로의 보안 울타리와 연결부에 시험이 없다
- **무엇이 빠졌나**: 아래를 프록시를 거쳐 확인하는 시험이 없다.
  - `/teamcursor-lane` 경로를 원격 serve·LAN 피어에 403으로 막는 것
  - HTTP/1.1 `answer_cursor_lane_http`의 키 교환
  - 레인 접두어를 떼고 업스트림으로 넘기는 처리
  - 프록시를 통한 OpenAI 레인 성공 경로(가짜 bin)
- **지금 시험**: 레인 시험은 `CursorLane::handle_openai`를 직접 부른다. proxy_integration은 bin이 없을 때의 503만 본다. 보안 울타리나 프록시 연결이 회귀해도 시험에 걸리지 않는다. 주문서 「회귀 테스트 1」과 7번(HTTP/1.1·H2 양쪽 일관 처리)에 어긋난다.
- **고치는 방향**: proxy_integration에 위 네 장면을 더한다. 가짜 cursor-agent는 audit_cursor의 자기 재실행 방식을 다시 쓴다.

## 낮음

1. **`config.rs`(`ByokConfig::enabled`) — 옛 판이 쓴 `"enabled": false`는 업그레이드 뒤에도 꺼진 채 남는다.**
   - 옛 Rust는 `enabled: bool`을 늘 직렬화했다. 그래서 옛 `rotate_byok_key`나 GUI `get_or_insert_with(Default)`로 `byok` 칸이 생긴 풀은 `false`로 저장돼 있다.
   - 이것은 사용자가 일부러 끈 것과 구분되지 않아, 「기본 ON」을 따르지 않는다.
   - 옮겨 줄지는 사람이 정할 일이다. 최소한 릴리스 노트에 적는다.
2. **`config.rs:835` — 락 파일 읽기가 NotFound가 아닌 오류로 실패하면 바로 실패한다(추정, Windows).**
   - Windows에서 다른 프로세스가 락을 지우는 순간(삭제 대기)에는 ACCESS_DENIED가 날 수 있다.
   - 옛 코드는 다시 시도했다. PermissionDenied도 마감 시각까지 다시 시도한다.
3. **`config.rs:774`·`:725` — 곁 파일이 남는다.** `<config>.lock-recover`를 지우지 않는다. 쓰기와 `hard_link` 사이에 프로세스가 죽으면 `.candidate-*`도 남는다.
4. **`providers/codex.rs:461` — `codex_statusline_version_ok`를 부르는 곳이 0곳이다.** CLI가 상태줄 인자를 늘 빈 값으로 넘긴다. 쓰이지 않는 코드다.
5. **`providers/codex.rs:407` — `"codexRouter": ""`이면 `Url::parse("")` 오류로 `teamcodex` 실행이 실패한다.** 정본 codex.js:342는 빈 문자열을 꺼짐으로 본다.
6. **`byok.rs:583` — BYOK Basic 인증의 PBKDF2(비밀번호 해시) 계산이 동시 개수 상한 없이 `spawn_blocking`으로 쌓인다.**
   - 저장된 반복 횟수는 최대 2,000,000까지 받는다.
   - 기본 host가 0.0.0.0이라 LAN에서 키 없는 `/byok/...` 요청도 여기까지 닿는다. 세마포어로 동시 개수를 묶는다.
7. **`byok.rs:1039` — 허용 목록이 대소문자와 `;`를 구분한다(추정, upstream 동작에 달림).** `/byok/v1/V1/OAUTH/TOKEN`과 `/byok/v1/v1/oauth/token;x`가 통과한다.
8. **`providers/cursor.rs:483` — `/byok/v1/models/`(끝 슬래시)가 레인으로 가지 않고 Cursor upstream으로 간다.** `is_cursor_openai_path`가 정확히 일치할 때만 맞기 때문이다.
9. **`config.rs:1292` — `byok-` 가림 규칙이 일반 낱말도 가린다.** 예: `byok-shared-config-path updated` → `[redacted] updated`.
10. **`proxy.rs:607-660`(MetaPersister) — 「옛 전이가 새 전이 뒤에 기록되지 않는다」는 주석과 달리 순서가 보장되지 않는다.**
    - 이벤트마다 `runtime.spawn`한 뒤에야 `persist_lock`에 줄을 서므로, 다중 스레드에서는 먼저 spawn된 작업이 먼저 잠금을 잡는다는 보장이 없다.
    - 동시 403/2xx로 subscription_disabled true→false가 거꾸로 기록될 수 있다(드문 경쟁).
    - 계정별 순번을 붙이거나, 잠금을 잡은 뒤 현재 값을 읽어 기록한다.
11. **`account_manager.rs:2735` — `sync_accounts_from_disk`가 자격증명을 받아들였는지와 상관없이 `account_id`를 디스크 값으로 덮는다.** `adopt_stored_credential`의 「자격증명에 딸린 값」 원칙과 어긋난다.
12. **`account_manager.rs:3311`·`:3342` — 새 자격증명이 `subscription-disabled` 묶임을 풀지 않는다.** JS `updateAccountTokens`는 푼다. 주문서의 보호대로 한 의도된 차이지만, 자체 점검의 「지시와 다르게 둔 것」에 빠져 있다.
13. **`proxy.rs:2920` — 401 뒤 강제 갱신이 `Ok(None)`이면 다시 시도하지 않는다.**
    - 다른 경로가 더 새 자격증명을 넣어 둔 경우에도 Auth401로 기록하고 다음 계정으로 넘어간다.
    - 정본 server.js:4785-4798은 상태가 error가 아니면 다시 시도한다. 「자격증명이 바뀌었나」로 판단하게 한다.
14. **`crates/teamproxy-cli/src/commands.rs:2220` — `cancellation_ends_at(d, None)`이 기계 로컬 자정을 쓴다.** 정본 index.js:3007은 KST(9×60분)로 고정한다. KST가 아닌 기계에서는 9시간 어긋난다(후속 CLI 레인 몫).
15. **`account_manager.rs:2133` — `reset_credit_flights` 맵의 항목이 계정을 지워도 정리되지 않는다(작은 누수).**
16. **빠진 시험(주문서 15번 세부)**:
    - `get_status`에서 만료 창을 먼저 쓸어 낸 뒤 순서를 매기는지
    - `ensure_token_fresh`가 실패할 때 최신 `expires_at`으로 판정하는지
    - `drain_waiters`에서 send가 실패할 때 `serving_account_id`를 정리하는지

    감사자가 넣어 본 확인 시험 2개는 새 코드에서 통과했다. 주문서가 회귀 시험을 요구한 치명·높음 범위 밖이라 낮음으로 둔다.
17. **`proxy.rs:3671-3679` — POST 네트워크 오류 502 본문에 reqwest 오류 문구가 그대로 들어간다(추정).** 이 문구에는 전체 URL이 들어가므로, Gateway `base_url`의 쿼리 비밀이 클라이언트에 나갈 수 있다. `e.without_url()`을 쓴다.
18. **`remote.rs:782` — 원격 중계가 요청 본문 상한을 고정 `DEFAULT_MAX_REQUEST_BYTES`로 쓴다.**
    - 원격 풀의 `maxRequestBytes`를 키워도 중계 단에서 413이 난다. 정본은 상한 없이 그대로 흘려보낸다.
    - 같은 이름의 상수가 proxy.rs:111에도 따로 있다(중복).
19. **`proxy.rs:393-405` — `current_remote()`가 요청 경로에서 std Mutex를 쥔 채 `metadata`와 `load_config`(동기 파일 읽기)를 한다.**
20. **remote.rs 클라이언트 중계 — Host 검사와 교차 사이트 방어가 없다.** 정본과 같고 이번 diff로 생긴 것은 아니다. 임의 포트라 노리기 어렵다.
21. **`providers/cursor.rs:597` — `useHttp1ForAgent`를 최상위 키로 쓴다(추정).** Cursor CLI 설정에서는 `network.` 아래일 수 있다. 실측하지 않은 키이고 정본에도 없는 줄이다.
22. **`cursor_lane.rs:364`(`prompt_json`)·`chat_completion` — serde_json에 `preserve_order`가 꺼져 있어 도구 스키마와 `arguments`의 키가 알파벳 순으로 재정렬된다.** 정본은 입력 순서를 지킨다. 골든 비교가 값 비교라 이 차이를 가린다.
23. **`cursor_h2.rs:768` 외 — 시도마다 TCP·TLS·h2를 새로 열고, PING이 없다(옛 판부터 있음).** 이번 판부터 슬롯을 응답 끝까지 쥐므로, 조용히 죽은 연결 하나가 슬롯 하나를 오래 묶는다.
24. **cursor_h2 — h2 에이전트 스트림이 끝난 뒤 Cursor 사용량 빠른 갱신(`maybeRefreshCursorUsage`)이 연결되지 않았다.** HTTP/1.1 경로(proxy.rs:4119)는 연결돼 있다.
25. **`providers/cursor.rs:554` — `prepare_cursor_lane_home`이 사용자가 지정한 기존 `cursorOpenAI.dir`의 권한을 0700으로 바꾼다.** JS는 새로 만드는 폴더에만 0700을 준다.
26. **자체 점검 사실 틀림** — precheck의 「바깥 가정」 절에 실행 기계가 「chw-wsl」로 적혀 있다. 실제 작업 트리와 감사 기계는 hyeongsu-wsl이다(`hostname`). 내용 판단에는 영향이 없다.

## 확인함 (요지)
- **자체 점검의 호출자 목록**은 맞다. `ByokConfig::enabled`, `verify_byok_request_auth_async`, `install_config`(포트 보존), `is_openrouter_target`, `build_codex_proxy_args`, 로컬 제어 API 키 전송(GUI `apply_control_auth`, CLI, statusline)을 grep으로 맞춰 봤다. herdr-tools·hooks에서 로컬 `/teamproxy/` 호출은 0건이다.
- **로컬 `/teamproxy/*` 인증**은 정본 `admitLocalTeamproxy`와 같다. 원격 serve의 remove는 403, 위조 serve 헤더는 비루프백이면 403이다. 키 없는 서버는 `assert_safe_for_server`가 기동을 거부하므로, 「루프백 + 키 없음 허용」 분기에는 실제로 닿지 않는다. `proxy.host` 기본 0.0.0.0 유지(precheck의 이탈 판단)는 정본 index.js:1672와 키 필수 규칙에 비춰 맞다.
- **RAII**: `AccountSlotGuard`·`ByokInflightGuard`(CAS 예약)·`RequestGuards`는 모든 분기·패닉·클라이언트 끊김에서 정확히 한 번 해제된다. `WaiterGuard`는 Drop될 때 이미 넘어온 슬롯을 돌려주고, 죽은 대기자를 정리한다. std `MutexGuard`를 쥔 채 await하는 곳은 없다. 락 역순 경로도 없다.
- **타임아웃**: 헤더 대기에만 마감을 걸고, SSE는 유휴·전체 시간으로 끊는다. 0이나 음수 설정은 기본값이 된다. 요청 본문 실패는 413·408·400과 `Connection: close`로 답한다. 비멱등 POST는 재전송하지 않는다.
- **BYOK**: percent·fragment·끝 슬래시 우회가 막혔다(옛 코드 48건 우회 → 0). Basic은 첫 헤더 1개만 보고 상수시간으로 비교한다. `enabled` 없음·null은 상속하고, rotate를 두 번 해도 None이 유지된다.
- **설정 락**: 같은 내용 비교와 `-recover` flock으로, 갓 만든 남의 락을 지우지 않는다. 0바이트·파손 락은 5초 뒤 회수하고, 옛 판 락 형식과 호환된다.
- **프로바이더 8~14번**은 정본과 같다(Codex 헤더·클레임 폴백·`prompt_cache_retention`, Grok, agy, Anthropic usage 헤더·403·Retry-After, Cursor 문자열 숫자·checked_add·1 MiB 압축 상한, Gateway host 판정·쿼리 보존). 슬라이스·`as` 변환 패닉 가능성도 줄 단위로 안전하다.
- **agy 시크릿**: 하드코딩 없음(`GOCSPX-` 실값 0건). 복구 훅은 단일 비행, 5분 쉬기, 1회 재시도이고 오류 문구에 비밀값이 없다.
- **cursor_lane 보안**: 프롬프트는 stdin으로 넘기고, 모델 id 첫 글자를 영숫자로 제한해 인자 주입이 막혀 있다. 환경변수는 화이트리스트이고 `AGENT_CLI_CREDENTIAL_STORE=memory`이며, 비밀값이 새지 않음을 시험이 덮는다. 16 MiB 상한, 타임아웃, 직계 자식 SIGKILL(정본과 같음), 동시 상한 CAS도 있다. 골든 43건은 정본 JS를 node로 다시 돌려 문자열이 정확히 일치했다.
- **warmup**: `refresh_stale_quotas` 빈 집합 버그가 고쳐졌고, 폴링 병렬은 `POLL_CONCURRENCY=8`로 묶였다. Anthropic 강제 갱신은 사라졌고, 기동 1회 폴링과 최신 스냅샷만 남기기, 템플릿·Fable 폴백 시험이 있다.
- **기존 시험 약화 여부**: 지운 단언은 0건이다. proxy_integration의 Cursor `/byok/v1/models` 기대값이 200에서 503으로 바뀐 것은 스텁 제거에 따른 정당한 변경이다(`hermetic_cursor_lane`).

## 운영 상태 네 장면
- **① 이미 쌓인 상태**
  - 옛 `.quota.json`(null·빠진 칸), 옛 락 형식, 공용 byok 파일, 이미 Error인 계정(사유 보존), 옛 `.server.json`(소유권 일치 때만 삭제), 남은 레인 폴더(1시간 지난 대화 정리)는 모두 확인함(시험 있음).
  - 옛 판이 쓴 풀 `"enabled": false`는 지적(낮음 1).
- **② 두 번째 실행**
  - 키 회전 두 번, 리로드 두 번(포트 보존), 메타 이벤트 재발행 없음은 확인함.
  - **reload를 중간에 끊은 뒤 다음 요청**이 묶이는 것은 지적(H1).
- **③ 순서 반대**
  - 7d_oi 헤더 순서 반대와 겹친 reload 합류는 확인함(시험 있음).
  - 메타 이벤트 기록 순서 역전은 지적(낮음 10).
  - 옛 바이너리가 쓰는 도중 비어 있는 락은 5초 유예 뒤 회수하므로 확인함.
- **④ 외부 서비스 가정**
  - Anthropic usage 헤더는 정본 주석(Ultra 2026-10-30 실측)에 근거한다.
  - Codex·Grok·agy는 정본 JS 파서를 옮겼다.
  - Cursor CLI 출력은 정본 스펙 docs/specs/2026-10-25-cursor-openai.md의 실측 표와 정본 JS 골든에 근거한다. 이 기계에는 cursor-agent가 없어 실제 출력과 직접 대조하지 못했다.
  - OpenRouter `limit_remaining`·`limit_reset`은 공개 API 칸 이름에 근거한다. 시험 외부 통신 금지 때문에 실서버 조회는 하지 않았다.
  - `useHttp1ForAgent` 키 위치는 근거 없음(낮음 21).

## 재현 자료 (지우지 않음, 사본·원래 폴더는 변경 0)
- H1·M2: `/home/ciner/.hctmp.noindex/Xh8Cb9/tmp.q3oE4mcJ20/` (`warmup.rs`의 `audit_*` 시험, `tests/audit_h2_big.rs`)
- M1: `/tmp/audit-new.DzA2/crates/teamproxy-server/tests/audit_probe.rs`
- M3·BYOK 옛 코드 대조: `/tmp/audit-byok-new.yW11`, `/tmp/audit-byok-old.L0ot`
- account_manager 확인 시험: `/tmp/am-audit-QDAA`
- 남은 시험·대역 프로세스: 없음(`pgrep` 확인. codegraph serve는 레인 몫이라 손대지 않음)

```hc-findings
높음	crates/teamproxy-server/src/warmup.rs:797	reload 호출자가 끊기면 Shared 패스가 멈춰 계정 토큰 갱신 잠금을 영구히 쥠
중간	crates/teamproxy-server/src/proxy.rs:2630	계정 3개 이상에서 5xx 백오프 루프가 max_loops에 걸려 5xx가 429로 바뀜
중간	crates/teamproxy-server/src/cursor_h2.rs:245	요청 바디가 replay_cap에 정확히 닿으면 정지 조건과 drop_sent 조건이 어긋나 영구 정지
중간	crates/teamproxy-core/src/providers/anthropic.rs:509	수동 코드 채널 끊김(GUI 취소)을 빈 입력처럼 다뤄 로그인이 600초 동안 계속됨
중간	crates/teamproxy-server/src/proxy.rs:1406	HTTP/1.1 Cursor 레인 울타리·키 교환·접두어 제거·OpenAI 레인 프록시 경로 시험 없음
낮음	crates/teamproxy-core/src/config.rs:258	옛 판이 쓴 풀 byok "enabled": false가 업그레이드 뒤에도 꺼진 채 남음
낮음	crates/teamproxy-core/src/config.rs:835	락 파일 읽기 오류(Windows 삭제 대기)에 다시 시도 없이 실패
낮음	crates/teamproxy-core/src/config.rs:774	.lock-recover와 .candidate-* 곁 파일이 남음
낮음	crates/teamproxy-core/src/providers/codex.rs:461	codex_statusline_version_ok를 부르는 곳 0곳
낮음	crates/teamproxy-core/src/providers/codex.rs:407	codexRouter 빈 문자열이면 Url 파싱 오류로 teamcodex 실패
낮음	crates/teamproxy-core/src/byok.rs:583	Basic 인증 PBKDF2 spawn_blocking 동시 개수 상한 없음
낮음	crates/teamproxy-core/src/byok.rs:1039	BYOK 허용 목록이 대소문자와 세미콜론 변형을 통과시킴(upstream 동작에 달림)
낮음	crates/teamproxy-core/src/providers/cursor.rs:483	끝 슬래시 /byok/v1/models/가 레인 대신 upstream으로 감
낮음	crates/teamproxy-core/src/config.rs:1292	byok- 가림 규칙이 일반 낱말도 가림
낮음	crates/teamproxy-server/src/proxy.rs:607	MetaPersister가 spawn 뒤 잠금이라 메타 전이 기록 순서가 보장되지 않음
낮음	crates/teamproxy-core/src/account_manager.rs:2735	sync가 자격증명 채택과 상관없이 account_id를 디스크 값으로 덮음
낮음	crates/teamproxy-core/src/account_manager.rs:3311	새 자격증명이 subscription-disabled를 풀지 않는 정본 차이가 자체 점검에 빠짐
낮음	crates/teamproxy-server/src/proxy.rs:2920	401 강제 갱신 Ok(None)일 때 더 새 자격증명이 있어도 재시도 안 함
낮음	crates/teamproxy-cli/src/commands.rs:2220	cancellation_ends_at(None)이 정본 KST 고정과 달리 기계 로컬 자정 사용
낮음	crates/teamproxy-core/src/account_manager.rs:2133	reset_credit_flights 항목이 계정 삭제 때 정리 안 됨
낮음	crates/teamproxy-core/src/account_manager.rs:2988	get_status 스윕 순서·실패 갱신 expires_at·drain_waiters serving 정리 시험 없음
낮음	crates/teamproxy-server/src/proxy.rs:3671	POST 네트워크 오류 502 본문에 reqwest 오류 URL(쿼리 비밀 가능)이 포함될 수 있음
낮음	crates/teamproxy-server/src/remote.rs:782	원격 중계가 요청 본문 상한을 고정값으로 써 풀 maxRequestBytes를 무시
낮음	crates/teamproxy-server/src/proxy.rs:393	current_remote가 요청 경로에서 std Mutex를 쥔 채 동기 파일 읽기
낮음	crates/teamproxy-server/src/remote.rs:611	클라이언트 중계에 Host·교차 사이트 방어 없음(정본과 같고 기존 결함)
낮음	crates/teamproxy-core/src/providers/cursor.rs:597	useHttp1ForAgent를 근거 없는 최상위 키로 씀
낮음	crates/teamproxy-server/src/cursor_lane.rs:364	serde_json preserve_order 없음으로 도구 스키마 키 순서가 정본과 다름
낮음	crates/teamproxy-server/src/cursor_h2.rs:768	시도마다 새 연결이고 PING이 없어 죽은 연결이 슬롯을 오래 묶음
낮음	crates/teamproxy-server/src/cursor_h2.rs:100	h2 에이전트 스트림 뒤 Cursor 사용량 빠른 갱신 연결 없음
낮음	crates/teamproxy-core/src/providers/cursor.rs:554	기존 cursorOpenAI.dir 권한을 0700으로 바꿈
낮음	-	자체 점검에 실행 기계가 chw-wsl로 잘못 적힘(실제 hyeongsu-wsl)
```
