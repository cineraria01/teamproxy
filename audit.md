# 감사 atq9pwf-ikmhf4 — tp-three-fixes-1219 @ ab2dae6192ac4aecc7121130c5e2d8d346e466a6 (1차, 읽기 전용)

- 감사자: Claude Code `claude-opus-5-5`. 세 건을 건별로 나눠 내부 서브에이전트 3개(opus · high, 읽기 전용, cargo 실행 금지)가 코드를 읽었다. 지적은 감사 리드가 코드와 실행으로 다시 확인한 뒤 등급을 정했다.
- 범위: `git diff origin/main...ab2dae6`. 커밋 3개, 19개 파일, +2815/−122줄.
  - e30bee4 #126·#127 신원 확인
  - c5a61d7 #1 공용 BYOK 경로
  - ab2dae6 #98 Gemini 계정 선택
- 읽은 것: 자체 점검 `tp-three-fixes-1219.precheck.md`, 원 지시문과 설계 문서 전문, 레인 보고 `tp-three-fixes-1219.md`, 바뀐 파일 전체와 바뀐 함수의 호출자(`git grep`). 이 사본에는 CodeGraph 색인이 없었다.
- 작업 트리, 진짜 `~/.config/team*`, 서비스, EGO 브라우저는 건드리지 않았다. 빌드·시험은 버리는 사본(`$HC_LANE_READ_COPY`)과 `mktemp -d` 폴더에서만 돌렸다.

## 돌린 것 (실측)
- 바뀐 크레이트 시험(전체 검증 스크립트는 돌리지 않음):
  - `cargo test -p teamproxy-core`: 506 통과, 실패 0
  - `-p teamproxy-gui`: 285 + 7 + 5 통과
  - `-p teamproxy-cli`: 84·54·47·156·10·6·4·38 통과
  - `-p teamproxy-server`: 59 등 통과
  - 모두 실패 0이다.
- 하드 제약 점검: `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` 결과는 0이다. diff에 새로 들어온 의존성, `#[cfg(target_os|unix|windows)]`, `sleep(`, `#[ignore]`, `#[allow`, `TODO`가 모두 0줄이다.
- **고치기 전 코드에서 새 시험이 실패하는지(#1)**: e30bee4 소스에 새 `tests/cli_integration.rs`만 얹어 임시 폴더에서 돌렸다.
  - 실패 3개: `byok_shared_status_reads_shared_byok_config_path_like_server`(3437줄 단언), `install_config_dir_does_not_create_or_touch_dir_local_shared_byok`(3500), `doctor_config_dir_reports_server_path_and_flags_unused_legacy_copy`(3605)
  - 통과 1개: `uninstall_purge_keeps_every_shared_byok_candidate`
  - 레인 보고의 「구현 전」 칸과 같다.
- #3·#98의 새 시험은 새 API(`server_identity`, `auto_select_order_at`, 새 칸)를 써서 옛 코드에서는 컴파일되지 않는다. 레인 보고와 같다.
- **doctor 재현(중간 1)**: 새 판 `target/debug/teamproxy`를 임시 HOME에서 `doctor --json --config-dir $T/.config`로 돌렸다. 아래 출력을 보라.

## 자체 점검 대조
- 사실과 맞는 것:
  - 서버 경로 함수 `effective_shared_byok_path`는 diff 0줄이다(확인함).
  - `ServerStateFile` 리터럴 7곳에 새 칸이 들어갔다.
  - `merge_from_previous_parts` 7곳은 한 함수로 처리된다.
  - 장면별 시험 이름이 모두 있고 통과한다.
- 빠지거나 실제보다 넓게 적은 것은 아래 낮음 지적에 넣었다.
  - #3 「키를 보내는 모든 자리를 모았다」는 실제보다 넓다. `sync_running_server`가 빠졌다.
  - #1 「풀별 BYOK 화면은 만들지 않고 읽는다」는 Split일 때만 맞다.
  - `install --config-dir`가 이제 진짜 기본 폴더 파일을 만든다는 사용자 동작 변화가 빠졌다.
  - #3 「서버 시작」이 실패로 보이는 장면이 빠졌다.

---

## 중간

### 중간 1 — doctor가 셸에 환경 변수가 있으면 서비스 서버의 진짜 키 파일을 「쓰지 않는 옛 사본 · 인증 안 됨」으로 경고한다 (#1)
- 위치: `crates/teamproxy-cli/src/doctor.rs:766-783` `gather_byok_location`
- 무엇이 틀렸나: `copy = cfg_dir/teamproxy-byok.json`과 「셸 환경으로 계산한 서버 파일」만 비교한다.
  - 셸에 `TEAMPROXY_BYOK_CONFIG=E`가 있으면 기본 폴더의 `~/.config/teamproxy-byok.json`이 「서버가 쓰지 않는 옛 사본 … 이 사본의 키로는 인증되지 않습니다」(warn)로 나온다.
  - 그런데 teamproxy가 등록하는 OS 서비스에는 이 변수가 들어가지 않는다. 서비스로 뜬 풀 서버는 바로 그 `~/.config` 파일을 쓴다. 같은 실행의 정보 줄도 그렇게 말한다.
  - 사용자가 경고를 믿으면 서비스가 실제로 검사하는 키를 버리고 E의 키를 클라이언트에 넣는다(401).
- 지시문 위반: 지휘 결정은 「환경 변수가 서비스에 넘어가는지 확인 못 하면 그 가정에 기대지 않는 쪽으로」였다. 이 경고가 바로 그 가정에 기댄다. 2.0.40 doctor에는 이 경고가 없었으니 새로 생긴 결함이다.
- 근거(실측, 임시 HOME):
  ```
  ok   | 공용 BYOK 켜짐 (…/e/teamproxy-byok.json).
  warn | …/.config/teamproxy-byok.json는 풀 서버가 쓰지 않는 옛 사본입니다 (서버는 …/e/teamproxy-byok.json를 씁니다). 이 사본의 키로는 인증되지 않습니다.
  info | 이 셸에 TEAMPROXY_BYOK_CONFIG=…/e/teamproxy-byok.json가 있습니다. teamproxy가 등록하는 OS 서비스에는 이 변수가 들어가지 않아, 서비스로 뜬 풀 서버는 다른 파일을 쓸 수 있습니다.
  ```
  환경 변수 없이 돌리면 `ok | 공용 BYOK 켜짐 (…/.config/teamproxy-byok.json)` 한 줄만 나온다.
- 시험 누락: `doctor_config_dir_reports_server_path_and_flags_unused_legacy_copy`는 환경 변수 장면을 `--config-dir X`로만 돌린다. 기본 폴더 + 환경 변수 장면은 덮지 않는다.
- 고치는 방향: 환경 변수가 있으면 「환경 변수가 없을 때의 서버 파일」(`sharedByokConfig` → 기본 폴더)도 서버가 쓸 수 있는 후보로 셈해 사본 경고에서 뺀다. 또는 그 경우 등급을 info로 낮추고 「실행 방식(서비스/셸)에 따라 다름」으로 쓴다. 시험 `doctor(&default_dir, Some(&e_file))`에서 `"서버가 쓰지 않는"` warn이 없다고 단언한다.

### 중간 2 — 「미해결 한도」 표식이 사용자에게 보이지 않고, 사용량 새로고침이 상태를 「Ready」로 덮는다 (#98)
- 위치:
  - `crates/teamproxy-core/src/gemini_mcp/web.rs:2374-2386`(`refresh_usage`가 `all_ok`이고 전송 전 한도가 없으면 `(Ready, "")`)
  - `accounts.rs:858-866`(health 덮어쓰기)
  - `usage.rs` `format_usage_summary_ko`
  - cli·gui에서 `unresolved`를 표시하는 코드 0건(`grep -rn unresolved crates/teamproxy-cli/src crates/teamproxy-gui/src` → 0)
- 무엇이 틀렸나:
  - 표식을 다는 순간에만 `status_reason`이 「요청 한도(429)」류로 남는다. 그 뒤 「사용량 새로고침」·`accounts usage`·scan이 정상으로 읽히면 상태가 `Ready`와 빈 사유로 덮인다.
  - 표식이 `unknown`이면 측정으로 풀리지 않으니 계정은 계속 뒤로 밀려 있다. 그런데 CLI·GUI는 「정상」으로 보인다.
  - 지휘 결정 ①대로라면 `unknown` 표식의 복귀 길은 「최후 순번 성공」과 「사용자가 끄고 켜기·순서 변경」뿐이다. 사용자는 1순위 계정이 왜 안 쓰이는지도, 끄고 켜면 풀린다는 것도 알 길이 없다.
  - 실제 429는 같은 실행 사용량이 정상이면 `unknown`이 되므로 흔한 장면이다.
- 지시문 위반: 설계 2-8 「CLI·GUI 표시는 기존 `status_reason`을 쓴다(~10줄)」가 구현되지 않았다(0줄). 레인 보고 ④ 「설계와 달라진 점」에도 없다.
- 고치는 방향 (둘 중 하나):
  - `has_unresolved_limit(now)`이면 `format_usage_summary_ko`·GUI 카드·`accounts list`에 「자동 선택에서 뒤로 밀림 · <시각> · <원인> · 끄고 켜면 풀림」 한 조각을 더한다.
  - 표식이 남아 있으면 새로고침이 `Ready`로 덮을 때 사유를 지우지 않는다.
- 시험: 429 표식 → `refresh_usage`(정상 사용량) → 요약·`accounts list` 출력에 표식 문구가 있는지 단언한다.

### 중간 3 — 원인 신호 5h·주간·모드와 풀기 경계 시험이 없다 (#98)
- 위치: `crates/teamproxy-core/src/gemini_mcp/selection_tests.rs` 전체, 대상 코드 `usage.rs:298-315`(신호 고르기)·`usage.rs:836-854`(`unresolved_limit_recovered`)
- 무엇이 빠졌나:
  - 시험은 `DailyZero`와 `Unknown` 신호만 지난다. `FiveHour`·`Weekly`·`Mode(cat)`를 고르고 푸는 갈래는 시험이 0개다. 설계 2-5 복귀 조건 1의 「표식 때 소진됐던 그 창」과 「그 모드가 `disabled_modes`에서 빠짐」이 그 갈래다.
  - 경계 `fetched_at == at`(같은 실행 읽기로 스스로 풀리지 않음), `fetched_at < at`(표식 전 측정), `fetched_at > now`(미래 시각)를 직접 단언하는 시험이 없다.
  - 가짜 429 시나리오는 사용량이 없거나 정상인 것뿐이라 신호가 늘 `unknown`이다. 그래서 감사2 ② 재현 시험(`stale_or_unrelated_past_reset_never_returns_marked_account`)은 원래 측정으로 풀리지 않는 `unknown`이라 통과한다. 막으려던 `fetched_at > at` 가드는 실제로 거치지 않는다.
  - 실제 스크립트는 상태 코드와 무관하게 `afterUsage`를 읽으므로(`ego_script.rs:635-640`), 운영에서는 「429 + 같은 실행 사용량(일일 0·창 소진)」이 보통이다.
- 감사 규칙 「가정인데 시험이 덮지 않으면 중간」에 해당한다. 이 감사가 막으려는 두 번 되돌린 결함(감사2 ①②)의 바로 그 경로다.
- 고치는 방향: `AccountUsage`를 직접 만드는 순수 시험을 더한다. 시각은 인자로 준다.
  - (a) 같은 실행 사용량에서 5h 소진 → `FiveHour`, 주간만 → `Weekly`, 계정 host가 맞는 모드 잠금 → `Mode`, `query_ok=false` → 옛 창 무시하고 `Unknown`.
  - (b) 각 신호의 풀기: `fetched_at == at`이면 풀지 않음, `at-1`에 회복 값이면 풀지 않음, 미래 `fetched_at`이면 풀지 않음, `at+1`에 회복 값이면 풂.
  - (c) 가짜 시나리오 「429 + 일일 0 사용량」이 `daily_zero`로 기록되는지, 표식 전 시각의 일일 >0 읽기로 풀리지 않는지.

---

## 낮음

### #126·#127 신원 확인 (e30bee4)
1. **`crates/teamproxy-gui/src/backend.rs:3076-3092`** — 키가 걸린 2.0.40 서버가 떠 있는데 `.server.json`이 없거나 확인이 안 되는 경우다(Windows PowerShell 막힘 등).
   - 증명 요청은 401이라 `Unproven`이 되고, 키 없는 status도 401이라 `answers=false`가 된다. 결국 「서버 시작」·앱 자동 시작(`autostart_active_pool_servers`)이 `Err("포트 …를 다른 프로세스가 쓰고 있어 …")`를 낸다. 2.0.40 앱은 `Ok("이미 실행 중")`이었다.
   - 키를 보내지 않는 것은 설계대로다. 판이 섞이는 동안만 생기는 틀린 안내이고, 레인 보고 ④에는 「2초 화면이 멈춤」만 적혀 있다.
   - 방향: teamproxy 꼴의 401이면 「신원을 확인할 수 없는 이전 판 서버가 실행 중」으로 따로 안내한다.
2. **backend.rs:1215-1224** — 응답의 `lifecycleId`를 `.server.json`의 `lifecycle_id`와 대조하지 않는다. `two_sync_ticks_spawn_no_process_identity_check`는 상태 파일 `state-life`와 서버 `life-2`가 달라도 통과한다.
   - 같은 키를 가진 상대만 증명할 수 있어 키는 새지 않는다.
   - 방향: `identityProof`가 있으면 lifecycleId가 같은지도 본다.
3. **(의심) `crates/teamproxy-core/src/server_identity.rs:8`** — 증명이 포트 번호만 묶고 주소는 묶지 않는다.
   - 서버를 `host=::1`로만 묶고 남이 `127.0.0.1:P`를 쥔 채 도전을 `[::1]:P`로 넘기면, 유효한 증명을 얻어 키를 받는다.
   - 기본 `127.0.0.1`에서는 해당 없고, 2.0.40보다 나빠진 것도 아니다.
   - 방향: 서버가 받은 연결의 로컬 주소를 HMAC 메시지에 넣는다.
4. **backend.rs:1254-1255** — 두 가지 빈틈이 있다.
   - `identityProof`가 있으면 PID가 죽었어도 `st.port`를 쓴다. 그래서 `server --port`로 띄웠거나 설정 포트를 바꾼 뒤 비정상 종료하면, 다음 상태 파일이 쓰일 때까지 옛 포트를 본다. 키는 새지 않는다.
   - `identityProof`가 있고 `port == 0`이면 PID 규칙(증명 없이 키) 갈래로 떨어지는 꼴이다(실제로는 나오지 않음).
5. **backend.rs:3382 `sync_running_server`(호출 18곳)** — `lifecycle::notify_running_server_sync` → `http_sync`(server `lifecycle.rs:1190-1196`)는 `ps`로 확인한 PID일 때 증명 없이 `x-api-key`를 보낸다.
   - 설계 12곳 밖이라 위반은 아니다. 하지만 레인 보고의 「키를 보내는 모든 자리를 모았다」는 실제보다 넓고, 자체 점검의 「설계 3-8 범위 밖」 목록에도 이 자리가 없다.
6. **시험 구조** — GUI 시험은 `resolve_local_control_with`만 부르고 실제 `probe_single_pool`·제어 9곳·`server_start` 갈래는 지나지 않는다.
   - `pool_endpoint_for_port`(1307-1321)는 지금도 로컬 키를 무조건 붙인다. 누가 그 함수로 되돌려도 시험이 모두 통과한다.
   - 방향: 로컬 갈래에서 키를 빼고 확인 함수만 키를 붙이게 해 구조로 막는다.
7. **사소한 것**
   - `crates/teamproxy-server/src/proxy.rs:2072-2075` `admit_local_teamproxy` 문서 주석이 아직 「HUD만 키 없이」라고 한다.
   - `identity_proof: Option<u8>`(core `config.rs`)는 나중 판이 다른 꼴을 쓰면 `.server.json` 전체를 읽지 못한다.
   - `KeyMismatch`는 칸만 갖춘 아무 200 JSON에도 나와 남의 프로세스에 「키를 바꿨다면 재시작」이라고 안내할 수 있다.

### #1 공용 BYOK 경로 (c5a61d7)
8. **`crates/teamproxy-gui/src/state.rs:7782`·`2715`, `backend.rs:2569`·`393-406`** — GUI state 시험(`tray_gemini_relay_toggle_…`, `SelectPool`을 보내는 시험들)이 `build_instant_offline_detail`을 거친다. 그래서 시험 기계의 진짜 `~/.config/team*.json`을 읽고, 거기 적힌 `sharedByokConfig` 경로에 `ensure`(없으면 생성)를 한다.
   - 7ee9348도 진짜 기본 폴더에 `ensure`를 했으니 원래 있던 결함이다. 이번 변경으로 범위가 넓어졌다.
   - 방향: `_with` 주입이나 오프라인 미리보기는 읽기만 하게.
9. **core `config.rs` `effective_shared_byok_path`(정본) 호출 쪽** — 상대 경로 `sharedByokConfig`이면 서버는 자기 작업 폴더 기준(launchd `/`, systemd 홈)이고, CLI는 셸 현재 폴더 기준이다.
   - 그래서 `teamclaude byok shared status`(`ensure`)가 현재 폴더에 새 마스터 키 파일을 만들 수 있다. 2.0.40 CLI는 기본 폴더를 봐서 이런 일이 없었다.
   - 방향: CLI·GUI·install은 상대 경로면 쓰기를 거절하고 doctor에서 알린다.
10. **`crates/teamproxy-cli/src/commands.rs:5241-5258`** — `install --config-dir X`(X에 `sharedByokConfig` 없음)가 이제 진짜 `~/.config/teamproxy-byok.json`(또는 셸의 E)에 `ensure`를 한다. 키 변경은 0이고 설계대로다.
    - X를 임시 폴더로 주던 스크립트·남의 시험은 이제 진짜 홈에 쓴다. 레인 보고 ③ 「사용자가 겪는 동작 변화」에는 이 점이 빠졌다.
11. **install 보고 규칙 불일치** — X에 다른 풀 설정(P)만 있고 설치 풀(claude)의 설정이 없을 때다.
    - One(P)로 P를 보고·생성하지만, claude 서버가 나중에 기본 설정으로 뜨면 기본 폴더 파일을 쓴다.
    - Split일 때는 `path_for`가 기본값으로 처리하니 규칙이 다르다.
12. **`doctor.rs:767-771`** — Split일 때 첫 풀의 파일만 점검한다. 둘째 풀의 파일이 없거나, 깨졌거나, 권한이 0600이 아니어도 알리지 않는다.
13. **`crates/teamproxy-gui/src/views/byok.rs:256`** — Split일 때 공용 카드가 빨간 「설정 오류」 배지와 꺼진 스위치로 보인다. 설계의 「읽기 전용 + 안내」보다 강한 표시이고 실제로는 켜져 있다. 표시 문제다.

### #98 Gemini 계정 선택 (ab2dae6)
14. **`usage.rs:298-315`** — 신호를 하나만 기억한다. 5h와 주간이 함께 소진됐거나 창 소진과 일일 0이 겹치면 앞의 하나(`FiveHour`)만 기록한다. 그 하나만 회복돼도 복귀해 헛 턴 1회가 날 수 있다. 시각 없는 소진 창일 때만 생겨 드물다.
15. **(의심) `usage.rs:302-310`** — 신호를 고를 때 오류 scope와 무관한 모드 잠금(refill 없음)이 있으면, 진짜 원인이 일일 0이어도 `Mode`로 기록돼 늦게 복귀한다. host 판정이 scope 기준인 `resolve_reset_at_ms`(876-883)와 다르다.
16. **`web.rs:1856-1878`·`1971-1981`** — 캐시상 정상 후보가 있었는데 그 후보가 prepare에서 모두 실패하면, 표식 무리 안을 priority 순으로 간다. 그래서 고정 대화 계정보다 우선순위가 높은 다른 표식 계정에서 새 대화가 된다. 설계 「정상 계정이 없으면 고정 계정 그대로」의 취지와 다르다.
17. **`web.rs:1282`·`1360`·`1416`·`1483`** — 턴 시작 때 찍어 둔 `prev_usage`로 병합한다. 그래서 턴 도중 사용자가 끄고 켜 표식을 풀어도, 그 턴이 다른 오류(500)나 시각 있는 한도로 끝나면 옛 표식이 되살아난다. 성공 경로는 괜찮다.
18. **`web.rs:1424`·`1447`** — 사용량이 없던 계정의 429가 빈 `usage` 객체(`fetchedAtMs: 0`)를 만든다. 그래서 `accounts list`에 「사용량 미확인」 줄이 새로 생긴다(더하기라 계약 위반은 아님).
    - `record_usage_update_at` 경로라 레지스트리 `fetched_at`이 미래(시계 역행)면 `accounts.rs:832`에서 조기 반환한다. 그러면 RateLimited 상태도 표식도 남지 않는다(이전에는 상태가 남았다).
19. **약한 시험·남은 순서**
    - `compat_each_machine_keeps_its_own_accounts_file`은 서로 다른 임시 파일 둘이라 늘 참이다.
    - 모델 목록 자동 경로(`web.rs:1071`)는 아직 priority 순이라 `gemini_models`가 보여 주는 계정과 실제 턴 계정이 다를 수 있다(동작 영향 없음).

---

## 운영 상태 (깔리는 순간)
- **#3**
  - ① 이미 떠 있는 2.0.40 서버(`identityProof` 없음, PID 살아 있음): 2.0.40 규칙을 쓰고 프로세스 비용은 그대로다. 확인함 — `legacy_state_without_proof_flag_keeps_2_0_40_behavior` 통과, 코드 1254-1256.
  - 상태 파일이 없거나 확인이 안 되는 2.0.40 서버: 낮음 1.
  - ② 두 번째 틱: 틱마다 증명 1회, 틱을 넘는 캐시 없음. 확인함 — `two_sync_ticks_spawn_no_process_identity_check`.
  - ③ 자동 업데이트로 서버가 바뀌는 사이: 한 틱쯤 「멈춤」으로 보이고 키는 보내지 않는다. 확인함(코드).
  - ④ 외부 가정: reqwest `Policy::none`이라 리다이렉트를 따르지 않는다. 확인함(코드). 루프백 클라이언트에 `.no_proxy()`가 없는 것은 원래 있던 일이고, 증명이 붙어 오히려 나아졌다.
- **#1**
  - ① 옛 `install --config-dir X` 기계: 서버·CLI·앱 모두 `~/.config`를 쓰고 X 사본은 읽지도 쓰지도 않는다. 확인함 — `install_config_dir_does_not_create_or_touch_dir_local_shared_byok` 바이트 비교.
  - ② 새 install을 두 번 실행하거나 2.0.40 install을 다시 실행: 서버 파일 바이트가 그대로다. 확인함(같은 시험, 다만 2.0.40 바이너리로 돌린 것은 아니다).
  - ③ 판 섞임: 서버 경로 함수 diff 0. 확인함.
  - ④ 환경 변수 가정: 중간 1.
- **#98**
  - ① 이미 `RateLimited`로 남은 계정: 표식이 없으니 2.0.40 순서다. 확인함 — `compat_legacy_rate_limited_account_without_mark_keeps_priority_order`.
  - ② 두 번째 턴: 정상 계정으로 간다. 확인함 — `two_turns_after_timeless_quota_error_second_turn_uses_profile_b`가 실행 기록 [A, B]를 단언한다.
  - ③ 표식 전에 시작한 사용량 새로고침이 뒤에 끝남: EGO 실행은 기계 전체 잠금으로 줄을 서고, `fetched_at`은 실행 직후 시각이다. 그래서 표식 전 측정은 `fetched_at < at`이 되어 복귀 근거가 되지 않는다. 확인함(코드, `accounts.rs:832`). 레인이 인정한 「드문 경합」은 사실상 닫혀 있다.
  - ④ 실제 Gemini 오류 코드의 뜻: 미확인이다(레인 보고와 같다). 설계대로 그 뜻에 기대지 않는다.

## 확인만 한 것 (문제 없음, 요약)
- **#3 core·server**
  - 증명 문자열이 설계 꼴과 같다. nonce는 서버에서 32~128자 hex로 검사하고, 비교는 `subtle`로 한다. 빈 키는 서버·앱 모두 통과하지 못한다.
  - `/teamproxy/identity`는 GET이고 경로가 정확히 같을 때만 키 없이 연다. 루프백이 아니거나, Tailscale 경유이거나, 루프백이 아닌 Host면 403이다.
  - 증명에 넣는 포트는 실제 바인드 포트이고, lifecycleId는 `.server.json`과 같다. 원격 중계는 `identityProof`를 적지 않는다.
- **#1**
  - CLI byok 6곳은 서버와 같은 `get_config_path`로 읽은 설정의 경로를 쓰고, 쓰기는 그 파일 하나만 바꾼다.
  - GUI 쓰기 4종은 `write_shared_byok_in`에서 Split이면 모두 거절한다.
  - `--json` 칸은 더하기만 했다.
  - 기존 시험 `install_reports_repaired_shared_byok_…`는 준비만 바꿨고 단언은 그대로다. 정당하다.
- **#98**
  - 표식은 `finalize_post_send_error`의 시각 없는 QuotaExhausted·429에서만 단다. 전송 전 한도, 시각 있는 한도, 일일 0 읽기만으로는 달지 않는다.
  - priority·enabled·계정 목록을 쓰는 곳이 없다. 저장은 기존과 같은 잠금 → 다시 읽기 → 병합이다. 가짜 EGO 변경은 `#[cfg(test)]` 모듈 안에만 있다.
  - 기존 시험 `post_send_429_and_1037_…` 변경은 정당하다. B·C를 끈 뒤 A로 성공하는지를 단언해 「A를 막지 않음」을 그대로 지킨다.
  - `LegacyAccountUsage`는 v2.0.40 구조와 같다.
- **공통**: 범위 밖 수정 없음. 「작업 중 찾은 버그」 표시가 필요한 곳 없음.

## 판정
높음 0 · 중간 3 · 낮음 19. 중간 3건은 고쳐야 착지할 수 있다.
- 중간 1: doctor 경고가 확인되지 않은 환경 변수 가정에 기댄다(재현됨).
- 중간 2: 설계 2-8의 표시가 구현되지 않아, `unknown` 표식 계정이 「정상」으로 보인 채 뒤로 밀린다.
- 중간 3: 두 번 되돌린 결함 경로(창·모드 신호와 측정 시각 경계)를 덮는 시험이 없다.

```hc-findings
중간	crates/teamproxy-cli/src/doctor.rs:766	셸 TEAMPROXY_BYOK_CONFIG가 있으면 doctor가 서비스 서버의 진짜 키 파일을 「쓰지 않는 옛 사본·인증 안 됨」으로 경고(재현됨)
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:2385	미해결 한도 표식이 CLI·GUI에 안 보이고 사용량 새로고침이 Ready·빈 사유로 덮음(설계 2-8 표시 미구현)
중간	crates/teamproxy-core/src/gemini_mcp/selection_tests.rs:1	FiveHour·Weekly·Mode 신호 고르기·풀기와 fetched_at 경계(==at·<at·>now)·429+같은 실행 사용량 시험 없음
낮음	crates/teamproxy-gui/src/backend.rs:3076	2.0.40 키 서버+상태 파일 미확인 때 서버 시작·자동 시작이 「다른 프로세스가 포트 사용」 오류로 보임(보고 누락)
낮음	crates/teamproxy-gui/src/backend.rs:1215	증명 응답의 lifecycleId를 .server.json의 lifecycle_id와 대조하지 않음
낮음	crates/teamproxy-core/src/server_identity.rs:8	(의심) 증명이 포트만 묶고 주소는 안 묶어 host=::1 설정에서 127.0.0.1 점유자 중계 가능
낮음	crates/teamproxy-gui/src/backend.rs:1254	identityProof 상태 파일의 PID가 죽어도 옛 st.port 사용, port==0이면 PID 규칙 갈래로 떨어지는 꼴
낮음	crates/teamproxy-gui/src/backend.rs:3382	sync_running_server 경로는 증명 없이 키 전송 — 「모든 자리 모음」 보고가 실제보다 넓음
낮음	crates/teamproxy-gui/src/backend.rs:1307	pool_endpoint_for_port가 여전히 로컬 키를 무조건 붙이고 GUI 시험은 실제 호출 자리를 안 지남
낮음	crates/teamproxy-server/src/proxy.rs:2072	admit_local_teamproxy 주석 낡음·identity_proof Option<u8> 전방 호환·KeyMismatch 안내 과잉
낮음	crates/teamproxy-gui/src/state.rs:7782	GUI state 시험이 시험 기계의 진짜 기본 설정을 읽고 sharedByokConfig 경로에 ensure(원래 결함, 범위 넓어짐)
낮음	crates/teamproxy-core/src/config.rs:685	상대 경로 sharedByokConfig면 CLI가 셸 현재 폴더에 새 마스터 키 파일을 만들 수 있음
낮음	crates/teamproxy-cli/src/commands.rs:5241	install --config-dir가 이제 진짜 기본 폴더 공용 파일에 ensure — 보고 ③ 동작 변화에 누락
낮음	crates/teamproxy-cli/src/commands.rs:5241	설치 풀 설정이 없을 때 다른 풀의 P를 보고·생성해 Split 규칙과 어긋남
낮음	crates/teamproxy-cli/src/doctor.rs:767	Split일 때 첫 풀의 공용 파일만 점검
낮음	crates/teamproxy-gui/src/views/byok.rs:256	Split 읽기 전용 카드가 빨간 설정 오류·꺼진 스위치로 보임
낮음	crates/teamproxy-core/src/gemini_mcp/usage.rs:298	원인 신호를 하나만 기억해 겹친 소진에서 헛 턴 1회 가능
낮음	crates/teamproxy-core/src/gemini_mcp/usage.rs:302	(의심) 오류 scope와 무관한 모드 잠금이 원인 신호로 골라져 복귀가 늦어짐
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1856	정상 후보가 prepare에서 모두 실패하면 고정 대화 계정보다 다른 표식 계정을 먼저 씀
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1282	턴 시작 스냅샷 병합이 턴 도중 사용자가 푼 표식을 되살림(실패 경로)
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1424	사용량 없는 계정 429가 빈 usage 객체 생성, 미래 fetched_at이면 상태·표식 모두 유실
낮음	crates/teamproxy-core/src/gemini_mcp/selection_tests.rs:1	compat_each_machine 시험이 늘 참·모델 목록 자동 경로는 priority 순 유지
```
