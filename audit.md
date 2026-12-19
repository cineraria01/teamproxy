# 감사 atq9rte-vg236b — tp-three-fixes-1219 @ e4ceda7fda3e83704007923cddff4328afa11735 (2차, 읽기 전용)

- 감사자: Claude Code `claude-opus-5-5`
- 진행 방식: 감사 리드가 CLI·doctor·install·core config를 직접 읽었다. GUI(#126·#127·BYOK 앱)와 Gemini(#98)는 내부 서브에이전트 2개(opus·high, 읽기 전용, cargo 실행 금지)가 읽었다. 서브에이전트 지적 가운데 등급을 가르는 것은 리드가 코드로 다시 확인했다(아래에 「리드 확인」으로 표시).
- 범위
  - 2차분: `git diff ab2dae6..e4ceda7`. 커밋 18개, 파일 17개, +1267/−129줄.
  - 그 밖의 것은 `origin/main...e4ceda7`을 짧게 다시 훑었다.
- 읽은 것
  - 원 지시문, 설계 문서 전문
  - 1차 보고서 `audit-atq9pwf-ikmhf4.md`
  - 지휘 지시 `coord-notes.md`
  - 자체 점검 `tp-three-fixes-1219.precheck.md`(1차 고침 절 포함)
  - 바뀐 파일과 바뀐 함수의 호출자
- 작업 트리, 진짜 `~/.config/team*`, 서비스, EGO는 건드리지 않았다. 빌드·시험은 버리는 사본(`$HC_LANE_READ_COPY`)과 `mktemp -d` 폴더에서만 돌렸다. 끝낸 뒤 남은 프로세스가 없음을 확인했다.

## 돌린 것 (실측)
- `cargo test -p teamproxy-core -p teamproxy-cli -p teamproxy-gui -p teamproxy-server -p teamproxy-testkit --no-fail-fast`
  - 결과: **1299 통과, 0 실패**
  - 내역: core 513, gui 296, cli 84·58(cli_integration)·48(gemini_mcp)·4, server 156·10·6·38·59, testkit 7·5(timing_lint) 등
  - 1차의 동시 부하 실패(`concurrent_register_and_unregister…`)는 이번 실행에서는 나오지 않았다.
- `cargo clippy --workspace --all-targets -- -D warnings`: 통과.
- **새 시험이 고치기 전 코드에서 실패하는지**(옛 커밋을 `git archive`로 임시 폴더에 풀고, 새 시험 파일만 얹어 돌렸다)
  - ab2dae6 + e4ceda7의 `cli_integration.rs`
    - `doctor_with_shell_byok_env_never_calls_the_service_file_unused` 실패. 실패 위치는 단언 「the service server's own file must not be flagged unused」(3680줄)로, 1차 중간 1과 같은 까닭이다.
    - `doctor_checks_every_pool_file_when_pools_disagree` 실패
    - `install_reports_the_installed_pools_own_server_file` 실패
  - 2ea6b9e + 0707b6a의 `selection_tests.rs`
    - `turn_start_snapshot_never_revives_a_mark_the_user_cleared` 실패(952줄 단언)
  - 자체 점검의 「고치기 전」 칸과 같다.
- 하드 제약
  - 2차 diff에 들어간 것이 모두 0이다: `cfg(target_os|unix|windows)`, `sleep(`, `#[ignore]`, `#[allow`, `TODO`, `timeout(Duration`, Cargo.toml·Cargo.lock 변경.
  - `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` 결과는 0이다.
- 서버 경로 함수 `effective_shared_byok_path`: origin/main과 비교해 diff 0줄이다.
- 기존 단언: `origin/main...e4ceda7` 전체에서 지운 `assert` 줄이 0줄이다. 2차에서 바뀐 시험 준비는 세 가지이고 모두 정당하다.
  - `two_sync_ticks…` 가짜 lifecycle을 `STATE_LIFE`로 맞춤
  - `load_shared_byok_raw_in` 인자 추가
  - 구조체 리터럴에 `auto_select_note: None` 추가

## 앞 지적과 지휘 지시가 지켜졌나
- **중간 1** (doctor가 셸 환경 변수 때문에 서비스 서버 파일을 「옛 사본」이라 경고) — **고쳐짐.**
  - `gather_byok_location`이 환경 변수가 없을 때의 서버 파일(`sharedByokConfig` → 기본 폴더)을 `service_file`로 따로 구해 사본 판정에서 뺀다. 정보 줄에는 두 파일을 함께 적는다.
  - 감사가 재현한 장면이 시험이 됐고, 옛 코드에서 실패한다.
- **중간 2** (표식이 안 보임) — **고쳐짐.**
  - `format_unresolved_limit_ko`를 사용량에서 바로 만들고, 같은 `has_unresolved_limit` 판정을 쓴다. 그래서 표시와 선택이 같은 함수에서 나온다.
  - 보이는 곳: `accounts list`·`accounts usage` 글, `--json`의 `auto_select_note`(더하기만), `gemini_status`, GUI 계정 줄.
  - 시험이 실제 `refresh_usage`를 거쳐 `Ready`가 된 뒤에도 문구가 남는지 단언한다.
- **중간 3** (신호·경계·429+사용량 시험) — **고쳐짐.**
  - 신호 다섯 갈래와 경계(`==at`·`<at`·`>now`에서는 풀지 않고, `at+1`에서는 풂)를 순수 시험으로 단언한다.
  - 429와 같은 실행 일일 0은 실제 `finalize_post_send_error`를 지난다.
  - 다만 통합 시험 하나의 「표식 전 읽기」 부분은 다른 가드에서 걸러진다(아래 낮음 6).
- **낮음 19건**
  - 지휘 기준(키·계정·설정 손실, 인증, 업데이트 경로)에 걸린 것은 모두 고쳤다: 1·2·4·6·7·8·9·11, 그리고 17.
  - 나머지는 자체 점검에 한 줄씩 판정이 있다.
  - 고침마다 시험이 있다. 커밋은 대체로 지적 하나에 하나다(f72d89b는 중간 1과 낮음 12를 함께 고쳤다).
  - 4dcdfd3 → 51cd962(되돌림) → 3개 커밋으로 나눈 기록이 있다. 서브에이전트가 확인한 결과 최종 내용은 4dcdfd3과 같다(GUI 시험의 `use` 줄 하나만 다름).
- 자체 점검의 사실 확인
  - 적힌 고친 자리와 시험 이름이 모두 있고, 모두 통과한다.
  - 넓게 적은 것은 하나다. 낮음 17 「턴 시작 스냅샷이 사용자가 푼 표식을 되살리지 않음」은 한 갈래에서 아직 지켜지지 않는다(아래 낮음 3).

---

## 높음 — 없음
## 중간 — 없음

## 낮음

### #1 공용 BYOK (CLI·core)
1. **`crates/teamproxy-cli/src/commands.rs:5257` — 상대 경로 `sharedByokConfig`에서 `install --service`가 링크·설정·서비스 등록을 다 한 뒤 종료 1로 끝난다**
   - 무엇이 틀렸나
     - 상대 경로 거절은 풀 반복문(링크 생성, 설정 생성, `service_install`)과 self 링크가 끝난 **뒤**에 일어난다.
     - 그래서 서비스는 이미 등록·기동됐다. 그런데 결과는 `shared_byok_failed`·종료 1이고, CLI 자동 설치와 최종 보고(`pools`·서비스 상태)는 건너뛴다.
     - 2.0.40 install은 이 설정에서 성공했다(R_dir 경로를 썼다).
     - 주석 「A relative `sharedByokConfig` is refused before anything is created」은 공용 키 파일에만 맞는다.
     - 같은 커밋(c75ec8c)에서 읽기 명령 `teamclaude byok status`(풀 BYOK 상태)도 통째로 종료 1이 된다.
   - 근거: `cmd_install` 순서(코드 읽기). 시험 `relative_shared_byok_config_is_never_created_in_the_shell_dir`는 `--service` 없이만 돌린다.
   - 영향: 상대 경로 설정은 드물다. 키·설정 변경은 0이다.
   - 고치는 방향: 상대 경로 확인을 링크·서비스 단계 앞으로 옮긴다. 또는 install은 공용 BYOK 단계만 건너뛰고 경고로 끝내 서비스 결과를 보고한다. 주석도 바로잡는다.
2. **`crates/teamproxy-core/src/config.rs:1827` — 문서 주석이 다른 시험에 붙었다**
   - 새 시험 `server_state_reads_unknown_identity_proof_forms_as_advertised`(d2d8330)를 옛 시험의 `/// Compatibility rows of the identity proof…` 주석과 `#[test]` 사이에 넣었다.
   - 그래서 그 주석이 새 시험에 붙었다. `server_state_identity_proof_field_is_optional_both_ways`에는 주석이 없어졌다.
   - 고치는 방향: 새 시험을 주석 위로 옮긴다.

### #98 Gemini 계정 선택
3. **`crates/teamproxy-core/src/gemini_mcp/web.rs:1368` — 0707b6a가 한 갈래를 못 막았다: 사용량 없이 시각 있는 한도 오류로 끝난 턴이 턴 시작 스냅샷의 표식을 되살린다** (리드 확인)
   - 무엇이 틀렸나
     - `raw_usage`가 `None`이면 `prev_usage.cloned()`로 턴 시작 스냅샷을 그 안의 표식째 복제한다.
     - 초기화 시각이 있으면 `record_quota_hit_at`만 하고 표식은 그대로 둔다.
     - `record_usage_update_at` → `apply_usage_update`에서 `query_ok=false`이고 `started_at_ms=now`라 오래된 갱신 가드를 통과한다.
     - `carry_unresolved_limit_from`(`usage.rs:1030`)은 「자기 표식이 없을 때만」 디스크 값을 가져온다. 그래서 디스크에서 사용자가 끄고 켜 푼 상태를 스냅샷의 옛 표식이 덮는다. Unknown이면 측정으로도 풀리지 않는다.
     - RateLimited 갈래(1424)는 같은 꼴이지만 디스크에는 문제가 없다. 표식을 새로 달거나 `record_health_at`만 쓰기 때문이다.
   - 시험이 못 잡는 까닭: `turn_start_snapshot_never_revives_a_mark_the_user_cleared`는 `merge_from_previous_parts`를 손으로 흉내 낸다. `finalize_post_send_error`의 `None` 갈래와 가짜 EGO 턴은 지나지 않는다.
   - 영향: 실제 스크립트는 실패해도 `afterUsage`로 `usage`를 채운다(`ego_script.rs:635-640`). 그래서 드물다. 계정·우선순위·켜짐 칸은 바뀌지 않는다. 표식만 되살아난다.
   - 고치는 방향: 두 `None` 갈래에서 복제한 뒤 `clear_unresolved_limit()`. 시험은 가짜 EGO로 「시각 있는 QuotaExhausted + 사용량 없음 + 턴 도중 끄고 켜기」를 실제로 태운다.
4. **(의심, ab2dae6 로직) `usage.rs:836` — Mode 신호는 `UsagePageQuery`가 성공해야만 풀린다**
   - `!query_ok` 병합이 `fetched_at_ms`를 옛 값으로 되돌린다(`usage.rs` `merge_from_previous_parts`). 그래서 `VxUbXb`만 성공해 모드가 풀린 것을 쟀어도 `fetched_at > at`이 되지 않는다.
   - 늦게 돌아오는 쪽이고 손실은 없다.
5. **(의심, 설계 판단) `web.rs` 성공 턴 풀기 — 다른 프로세스가 스냅샷 뒤에 단 표식은 같은 계정의 성공 턴으로 풀리지 않는다**
   - 코드 주석 「A newer mark set meanwhile stays」에 의도한 선택이라고 적혀 있다.
   - EGO 실행은 기계 전체 잠금으로 줄을 서므로, 그 성공은 그 429 뒤의 일이다. 그래서 설계의 복귀 조건 (2)로 풀릴 만하다. 지휘 판단 사항이다.
6. **`selection_tests.rs:894` `post_send_429_with_same_run_daily_zero_records_daily_zero_and_ignores_older_readings` — 「표식 전 읽기로 안 풀림」 부분이 의도한 가드를 지나지 않는다**
   - `at-1` 읽기는 `apply_usage_update`의 오래된 갱신 가드(`accounts.rs:836-842`)에서 먼저 버려진다. 그래서 `unresolved_limit_recovered`의 `fetched_at <= at` 가드를 지워도 이 시험은 통과한다.
   - 순수 시험 `each_signal_recovers_only_on_a_reading_strictly_after_the_mark_and_not_in_the_future`가 그 함수 경계를 직접 덮으므로 낮음이다.
   - 고치는 방향: 「표식 때 쿼리 실패로 옛 t0을 이어받은 뒤, t0<t1<at 읽기가 들어오는」 장면을 하나 더한다. 또는 시험 주석을 맞춘다.

### #126·#127 신원 확인·BYOK (GUI)
7. **`crates/teamproxy-gui/src/backend.rs:430` `pool_shared_byok` — 상대 `sharedByokConfig`일 때 풀별 BYOK 화면이 앱 현재 폴더 기준 파일의 키를 보여 준다** (리드 확인)
   - 무엇이 틀렸나
     - 카드가 상대 경로로 거절되면 `_ => load_shared_byok_config(&location.path_for(pool))`로 떨어진다. 이 경로는 상대 `PathBuf`라 앱의 현재 폴더 기준 파일을 읽는다.
     - 고침의 전제는 「서버와 앱이 서로 다른 파일을 연다」다. 그런데 시험(7984-7989줄)은 오히려 그 앱 쪽 파일의 키가 보이는 것을 단언한다.
   - 영향: 쓰기·생성은 0이다. 사용자가 서버가 검사하지 않는 키를 복사하면 401을 받는다.
   - 고치는 방향: 상대 경로 안내가 있는 풀은 `None`으로 두고 안내만 보인다.
8. **`crates/teamproxy-gui/src/state.rs:41` — 실제 `#[cfg(not(test))] offline_detail`(읽기만 하는 배선)은 시험에서 컴파일되지 않는다**
   - 시험 대역(32줄)은 공용 BYOK로 `None`을 넘긴다. 그래서 실제 판을 생성 경로(`shared_byok_for_pool`)로 되돌려도 시험이 모두 통과한다. 1차 낮음 6과 같은 꼴이다.
   - 고치는 방향: 두 판이 함께 쓰는 `offline_detail_in(configs, …)`를 두고, 시험은 임시 설정 폴더로 그 함수를 부른다.
9. **`crates/teamproxy-gui/src/backend.rs:7949` — 시험이 크레이트 소스 폴더에 키 파일을 만든다** (리드 확인)
   - `relative_shared_byok_config_is_never_created_or_written_by_the_app`는 `std::env::current_dir()`(cargo 시험이면 `crates/teamproxy-gui/`) 아래 `tp-gui-rel-byok-<pid>/teamproxy-byok.json`을 `ensure`로 만든다.
   - `TempDirGuard`가 지우고, 이번 실행 뒤에도 찌꺼기는 없었다. 하지만 소스 트리가 읽기 전용이면 실패하고, 강제 종료되면 찌꺼기가 남는다.
   - 고치는 방향: 상대 경로를 푸는 기준 폴더를 인자로 받는 `_in` 꼴로 시험한다.
10. **`backend.rs:1236` `OlderServer` — 판정 문구를 남이 흉내 낼 수 있다**
    - 남의 프로세스가 v2.0.40의 401 본문을 흉내 내면 `describe_port_taken`이 `Ok("이전 판 … 실행 중")`을 낸다. 그러면 자동 시작이 그 풀을 성공으로 센다.
    - 키는 나가지 않는다(`Proven`일 때만 보낸다). 「이미 실행 중」 때문에 서버를 안 띄우는 회귀도 없다. 이 갈래는 포트가 이미 남에게 잡혀 있을 때만 온다.
    - 2.0.40에서도 status 200을 흉내 내면 같은 결과였으니, 새 종류의 위험은 아니다.
11. **`backend.rs:1272` — 350ms 시간 초과도 `Unreachable`로 센다**
    - 설정 포트와 다른 포트(`server --port`)에서 도는 느린 서버는 그 틱만 설정 포트로 넘어가 「멈춤」으로 보인다.
    - 키는 나가지 않는다. 폴백 쪽에서도 증명이 필요하다.
12. **(의심) `backend.rs:1289` — 비정상 종료로 남은 상태 파일(L1)과 새 서버의 상태 파일 쓰기 실패(서버는 warn만 남김)가 겹치면, lifecycle이 맞지 않아 계속 `Unproven`이다**
    - 키 유출은 없다. 앱에서 제어만 막힌다. 드물다.

---

## 운영 상태 (깔리는 순간)
- ① **이미 쌓인 상태**
  - 2.0.40 서버의 `.server.json`(`identityProof` 없음)은 PID 규칙을 따른다(`legacy_state_without_proof_flag_keeps_2_0_40_behavior` 통과).
  - 키가 걸린 2.0.40 서버인데 상태 파일이 없거나 확인이 안 되면, 이제 「이전 판 서버」로 안내한다(`port_taken_by_unverifiable_older_teamproxy_server_is_named_not_foreign`).
  - 옛 `install --config-dir X` 사본은 읽지도 쓰지도 않는다. 셸 환경 변수가 있어도 서비스 파일을 경고하지 않는다. 둘 다 확인함(시험).
  - 옛 판이 남긴 RateLimited 계정은 표식이 없어 2.0.40 순서다. 확인함.
  - 2.0.40이 다시 쓴 계정 파일(표식 빠짐)은 낮음 3의 갈래를 빼면 표식이 되살아나지 않는다.
- ② **두 번째 실행**
  - 틱마다 증명 1회, 프로세스 0이다(`two_sync_ticks_spawn_no_process_identity_check`).
  - 두 번째 턴은 정상 계정으로 간다(`two_turns_after_timeless_quota_error_second_turn_uses_profile_b`).
  - install을 다시 실행해도 서버 파일 바이트가 그대로다. 확인함.
- ③ **순서가 반대일 때**
  - 표식 전에 시작한 새로고침이 뒤에 끝나도, `fetched_at < at`이라 복귀 근거가 되지 않는다. 확인함(순수 시험).
  - 턴 도중 사용자가 끄고 켠 경우: 성공·429 경로는 지켜진다. 사용량 없는 시각 있는 한도에서는 지켜지지 않는다(낮음 3).
  - 서버 교체 사이: 한 틱 「멈춤」이고 키는 보내지 않는다.
- ④ **외부 가정**
  - 실제 Gemini 한도 코드의 뜻은 미확인이다(설계대로 기대지 않는다).
  - 가짜 401 본문은 `git show v2.0.40:…/proxy.rs`의 `admit_local_teamproxy` 문구와 같다(서브에이전트 확인).
  - `ServerStateFile`을 앱이 다시 쓰는 곳은 없다. 그래서 `u8::MAX`가 디스크에 쓰이지 않는다. 확인함(grep).
- 범위 밖 수정: 없음. 「작업 중 찾은 버그」 표시가 필요한 곳도 없다. 동시 부하 시험 실패는 자체 점검에 「지휘 판단 필요」로 적혀 있다.

## 판정
높음 0 · 중간 0 · 낮음 12. 착지를 막는 지적은 없다.
- 1차의 중간 3건은 모두 고쳐졌다. 지휘 지시(중간 고침, 낮음 선별 고침, 판정 한 줄, 지적당 커밋)도 지켜졌다.
- 낮음 3(스냅샷 표식이 사용량 없는 갈래에서 되살아남)은 레인이 「고쳤다」고 적은 지적의 남은 갈래다. 다음 레인에서 가짜 EGO 시험과 함께 고치기를 권한다.

```hc-findings
낮음	crates/teamproxy-cli/src/commands.rs:5257	상대 sharedByokConfig면 install --service가 링크·서비스 등록 뒤 종료 1로 끝나고 보고를 건너뜀(2.0.40은 성공, 주석 사실과 다름), byok status도 통째 거절
낮음	crates/teamproxy-core/src/config.rs:1827	새 시험이 옛 시험의 문서 주석과 #[test] 사이에 끼어 주석이 엉뚱한 시험에 붙음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1368	사용량 없는 시각 있는 한도 오류 턴이 턴 시작 스냅샷 표식을 복제해 사용자가 푼 표식을 되살림(0707b6a 미완, 시험이 실제 경로 안 지남)
낮음	crates/teamproxy-core/src/gemini_mcp/usage.rs:836	(의심) Mode 신호는 UsagePageQuery 성공 때만 풀려 VxUbXb만 성공하면 복귀가 늦음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1324	(의심) 다른 프로세스가 스냅샷 뒤 단 표식은 같은 계정 성공 턴으로 안 풀림 — 지휘 판단
낮음	crates/teamproxy-core/src/gemini_mcp/selection_tests.rs:894	429+일일0 통합 시험의 「표식 전 읽기」 단언이 오래된 갱신 가드에서 걸러져 fetched_at<=at 가드를 안 지남
낮음	crates/teamproxy-gui/src/backend.rs:430	상대 sharedByokConfig일 때 풀별 BYOK 화면이 앱 현재 폴더 파일 키를 보여 줌(시험이 이를 단언)
낮음	crates/teamproxy-gui/src/state.rs:41	실제 offline_detail(읽기 전용 배선)이 시험에서 컴파일되지 않아 생성 경로로 되돌려도 시험 통과
낮음	crates/teamproxy-gui/src/backend.rs:7949	relative_shared_byok 시험이 크레이트 소스 폴더(current_dir)에 키 파일 생성
낮음	crates/teamproxy-gui/src/backend.rs:1236	OlderServer 401 문구를 남이 흉내 내면 자동 시작이 성공으로 셈(키 전송 없음)
낮음	crates/teamproxy-gui/src/backend.rs:1272	350ms 시간 초과도 Unreachable로 셈해 다른 포트의 느린 서버가 그 틱 멈춤으로 보임(키 전송 없음)
낮음	crates/teamproxy-gui/src/backend.rs:1289	(의심) 남은 상태 파일+새 서버 상태 파일 쓰기 실패가 겹치면 lifecycle 불일치로 계속 Unproven(키 유출 없음)
```
