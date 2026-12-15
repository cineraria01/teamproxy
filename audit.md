# 감사 tp-agx-google @hyeongsu-wsl — e4c53d5ee6039e3d7526a75a92c40f6fb0fb8699 (2차, atq2rvz-vxci2u)

감사자: Claude Opus 5.5 (읽기 전용 사본 `/home/ciner/.hctmp.noindex/iTE4C1/rc`, HEAD = e4c53d5, 원래 작업 트리도 같은 HEAD·변경 없음)
범위: `git diff origin/main...e4c53d5` (29개 파일), 이번 차수 중심은 `git diff cb8d365..e4c53d5` (16개 파일, +609/−116).
판정 기준: 지휘 coord-notes 06:28·06:47(Google 화면 Gemini 웹 MCP 연결·해제만 유효, 옛 agx 게이트웨이·오빗·HTTP/API·모드·플러그인 범위 폐기·복원 요구 금지), 06:58(1차 중간 3건 고침, 바쁨 거절 방식 허용, 매 EGO 전송 직전 등록 확인, 실측 없는 최적화·새 기능 금지, 남는 추정은 판단 근거만), 07:03(「등록 새로고침」 문구).

## 결론
높음 0 · 중간 0 · 낮음 8. 1차 중간 3건은 모두 고쳐졌고, 각각 시험이 붙었으며 고침이 새로 연 결함은 찾지 못했다. 낮음 1건은 이번에 새로 들어온 시간 상한 주석이 사실과 조금 다르다는 것이고, 나머지 7건은 1차 낮음 가운데 지휘 지시(실측 없는 최적화 금지·판단 근거 기록)대로 남긴 추정 항목을 장부에 이어 둔 것이다. 착지를 막을 지적은 없다.

## 돌린 검증 (읽기 사본, 작업 트리 무변경)
| 명령 | 결과 |
|---|---|
| `cargo test -p teamproxy-core --lib gemini_mcp` | 50 통과 · 0 실패 (1차 46 + 새 4: ego 게이트, registration 3) |
| `cargo test -p teamproxy-cli --test gemini_mcp` | 26 통과 · 0 실패 (1차 21 + 새 5, 상한 시험 1개는 바쁨 시험으로 바뀜) |
| `cargo test -p teamproxy-gui` | 171 통과 · 0 실패 (1차 169 + 새 2) |
| `cargo test -p xtask third_party` | 1 통과 (새 고지 패키징 시험) |
| `cargo test -p teamproxy-testkit` (timing_lint 포함) | 6+4 통과 |
| `cargo clippy -p teamproxy-{core,cli,gui} -p xtask --all-targets -- -D warnings` | 경고 0 |
| `cargo check -p teamproxy-{core,cli,gui} --target x86_64-pc-windows-msvc` | 성공 |
| `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` | 0 |
| `git diff --stat origin/main e4c53d5 -- crates/teamproxy-server Cargo.toml Cargo.lock` | 비어 있음 (서버 변경 0, 새 의존성 0) |
| diff에 새로 들어온 `cfg(target_os|unix|windows)` | 0 |
| 끝난 뒤 이 사본·워크트리 경로로 도는 프로세스 | 없음 (`pgrep -fl` 확인) |

새 시험이 고치기 전 코드에서 실패하는지: origin/main에는 이 모듈이 없다. 직전 판(cb8d365)과 견주면, 새 CLI 시험 5개와 core 게이트 시험은 바뀐 트레이트 서명(`SendCheck`)·새 형(`RunGate`)을 써서 옛 판에서는 컴파일되지 않는다. 그래서 옛 동작은 코드를 읽어 확인했다. 옛 `rpc.rs:302`는 `id_ok = … || v.is_null()`로 id가 null인 요청을 받아 주었고, 옛 `rpc.rs:411-415`의 `lines().next_line()`는 UTF-8이 아닌 줄에서 Err를 내 루프가 끝났다. 따라서 두 새 시험은 옛 코드에서 실패했을 것이다. 「해제 뒤 전송」은 지휘 맥에서 같은 모의 EGO + FIFO로 실측했다. 구판은 completed·사용자 턴 1회, 신판은 failed/disabled·사용자 턴 0회였다(07:01 메모, 이번 사용자 전달).

자체 점검(`tp-agx-google.precheck.md`): 있다. 「감사 1차 atq2qx1-fex5ae 고침」 절의 지적별 고친 자리·시험 이름은 diff와 시험 실행 결과와 모두 맞는다(시험 수 core 50·cli 26·gui 171). 다만 이 절 머리에 HEAD(e4c53d5)가 아니라 「cb8d365 위」만 적혀 있다. 사소한 점이라 지적으로 세지 않았다.

## 1차 지적 확인
- **중간 1 (해제 뒤 이미 받은 작업이 전송) — 고쳐짐.** `ego.rs:300-304`에서 `EgoTransport::run`이 `EGO_RUN`을 얻은 직후, 자식을 띄우기 전에 `RunGate`를 확인한다. `ask`는 page·models·xsrf·turn을 각각 `send`→`run`으로 보내므로 실행마다 다시 확인한다. CLI는 `gated_web`(`gemini_mcp.rs:44-49`)으로 `list_models`·`ask` 둘 다에 `Gate::send_check`를 넘긴다. 등록 확인은 도구를 부를 때(`rpc.rs:268-276`)에도 그대로 한다. `GeminiError::Disabled` → kind `disabled` → 작업 `failed`. GUI `connect_check`는 게이트가 없다(사용자 버튼 확인, 지휘 06:58 지시대로). 시험: core `a_switch_turned_off_while_waiting_stops_the_run_before_anything_is_sent`(ego-browser 실행 0회), cli `unregistering_while_a_task_waits_…`(sends 0), `a_model_list_waiting_for_the_browser_stops_when_turned_off`. 턴을 이미 보낸 뒤에는 끄더라도 그 턴은 끝까지 간다. 계약이 「다음 요청부터」이므로 맞다.
- **중간 2 (600초 한도에 대기 포함) — 고쳐짐(바쁨 거절 방식).** `jobs.rs:38` 기본 `max_running: 1`. 두 번째 시작은 웹에 가기 전에 진행 중인 작업 id를 밝힌 바쁨 오류로 거절하고 목록에도 남기지 않는다(`jobs.rs:150-166`). 600초 상수를 지우고 `TASK_TIMEOUT`(= `TURN_TIMEOUT` 30분)으로 한 곳에 모았다. 시험 `one_task_runs_at_a_time_and_a_second_is_refused_as_busy`. 같은 프로세스 안에서 `gemini_models`는 `QUICK_BUSY_WAIT` 20초 뒤 Busy가 되므로 작업과 겹쳐도 상한이 있다. 아래 낮음 1에 주석 정확성 문제가 남아 있다.
- **중간 3 (GUI 다시 읽을 길 없음) — 고쳐짐.** `state.rs:2147` `GeminiMcpRecheck`는 읽기 전용이고 기존 seq를 쓴다. `state.rs:2201-2212`에서 다른 탭에 있다가 대시보드로 돌아오면 Agy일 때만 한 번 읽는다(`gemini_mcp_read_task`가 `selected_pool != Agy`면 아무것도 하지 않음). 2초 동기화에는 넣지 않았다. 카드 버튼 「등록 새로고침」은 동작 중이거나 읽는 중이면 꺼지고, 읽기 오류 뒤에는 켜진다. 시험 2개와 카드 모델 시험이 있다. 문구는 지휘 07:03 지시를 따랐다.
- 낮음 2(답한 모델) 고쳐짐: `answered_by`는 웹 `modelAttributionName`의 마지막 값(200자 상한)이고 요청 값으로 채우지 않는다. 결과의 `model`은 요청한 id 문자열(없으면 null)이다. 결과 JSON의 `model` 모양이 객체에서 문자열로 바뀌었지만, 이 판은 아직 착지 전이라 기존 소비자가 없다(GUI·문서에서 참조 0, `git grep` 확인). 지휘 맥 실 EGO 실측에서 `answered_by` = 「4 카본」이었다.
- 낮음 7 실측으로 닫힘(지휘 06:59: ego-browser 2.2.1에서 302·다른 출처 차단). 낮음 8 고쳐짐(pid를 기록하지 못하면 더 긴 상한으로 다시, 끝내 못 하면 실패). 낮음 9 고쳐짐(`watch` 닫힘 신호 + `select!`, 이미 닫힌 뒤 구독해도 `wait_for`가 곧바로 끝남). 낮음 10 고쳐짐(`read_until`은 buf를 루프 밖에 두어 select 취소에 안전하고, UTF-8이 아니면 -32700을 내고 계속). 낮음 11 고쳐짐(-32600, 실행 안 함). 낮음 12 고쳐짐(`command_for` 공개, 왕복 시험에서 `inst["command"] == entry["command"]`). 낮음 15·16 고쳐짐(주석 위치, README·도움말·GUI 안내 「Antigravity」·`/mcp` 도구 5개, CLAUDE.md 갱신). 낮음 17 대부분 고쳐짐(고지 3 OS 패키징·0600·`.gemini` 심링크·값 보존 시험). 동시 register/unregister 시험은 아직 없다(아래 낮음 8에 묶음).
- 지휘 지시 준수: 새 기능·모드·서버 변경 없음, 문구 변경은 지시 범위 안, 「작업 중 발견」 범위 밖 수정 없음. 오빗/agx 이름은 새로 노출되지 않았다(THIRD_PARTY_NOTICES와 이식 파일 머리의 MIT 출처만).

## 지적

### 낮음 1 — 작업 상한 = 턴 상한이라는 주석과 달리 작업 상한이 턴보다 먼저 끊는다
- 위치: `crates/teamproxy-core/src/gemini_mcp/web.rs:22-24`(`TASK_TIMEOUT = TURN_TIMEOUT`, 주석 「a task bound never cuts a turn the turn bound still allows」), `crates/teamproxy-cli/src/gemini_mcp/jobs.rs:305-306`, `crates/teamproxy-core/src/gemini_mcp/ego.rs:229,242`.
- 무엇이 틀렸나: 턴 실행의 상한은 `nav_timeout(30초) + TURN_TIMEOUT(30분) + start_slack(20초)`이다. 작업 상한 30분은 그 앞의 page·models·xsrf 실행(각각 최대 약 80초)과, 같은 프로세스에서 진행 중인 `gemini_models`가 `EGO_RUN`을 쥔 동안의 대기까지 포함한다. 그래서 30분 근처까지 가는 Deep Think 턴은 턴 상한이 아직 허용하는데도 작업 상한 쪽에서 `timed_out`(「1800초 안에 끝나지 않아…」)으로 끝난다. 어느 쪽이든 결과는 `timed_out`이라 동작 피해는 작고, 주석의 약속만 사실이 아니다.
- 근거: 코드 인용(위). 실측 근거는 없다(30분 턴은 재현하지 않음, 부하 재현 금지).
- 고치는 방향: 주석을 「대략 같은 크기」로 고치거나, 작업 상한을 앞 단계 상한만큼 여유 있게 잡는다(새 손잡이 없이 상수 한 곳에서).

### 낮음 2–8 — 1차 낮음 중 지휘 지시대로 판단 근거를 적고 남긴 추정 항목(장부 유지)
자체 점검의 「그대로 둔 낮음」 근거를 확인했다. 모두 실측 근거가 없는 추정이고, 고치려면 새 구조가 필요하다. 지휘 06:58 「실측 없는 최적화·크고 새로운 기능은 금지, 남는 추정 항목은 판단 근거 적기」에 맞으므로 착지를 막지 않는다. 장부에서 잃지 않도록 다시 적는다.
2. `ego.rs:43` — EGO 한 번에 하나 잠금이 프로세스 안에서만 걸린다. GUI 「EGO 연결 확인」과 Antigravity 창마다 뜨는 serve가 동시에 실행될 수 있다(이번 판에서 작업 1개 제한은 프로세스 단위).
3. `ego.rs:292` 부근 — 두 출력 통로 EOF까지 기다린다(하위 프로세스가 통로를 쥐면 시간 초과, 추정. 맥 실측 10~12초 왕복에서는 정상).
4. `ego.rs:274` — 취소·시간 초과 때 직접 자식만 종료한다(Windows `.cmd` 손자, 추정).
5. `ego.rs:38` — 48MiB 결과 상한(긴 답변, 추정).
6. `ego.rs:353` 부근 — 결과 표식이 고정이고 첫 줄이 우선이다.
7. `gui/src/backend.rs:5090` — 격리 실행·개발 빌드 경로를 검사하지 않고 등록한다(버튼으로만 일어나고 「다시 등록」으로 복구 가능).
8. `registration.rs:228` — 외부 프로그램과 동시에 쓰면 덮어쓸 수 있다(추정). 동시 register/unregister 시험도 없다. Windows EGO 설치 후보는 미확인(CLAUDE.md에 unconfirmed로 표기).

## 운영 장면 (깔리는 순간)
- ① 이미 쌓인 상태 — 확인함. 사용자 `mcp_config.json`에 다른 서버·동명 외부 항목·disabled·깨진 JSON·심링크(이번에 `.gemini` 폴더 심링크 추가)가 있어도 무수정이거나 값이 보존된다(registration 시험, `other_servers_env_and_unknown_fields_keep_their_exact_values`). 읽기만으로는 파일을 만들지 않는다. 이 판은 처음 착지하는 판이라 이전 판의 serve가 등록된 사용자는 없다. 지휘 맥 검증은 격리 HOME에서만 했고 전역 설정 변경은 0이었다(06:47·07:01).
- ② 두 번째 — 확인함. 두 번째 작업은 바로 바쁨으로 거절되고 웹 호출은 0이다(cli 시험, 지휘 맥 실측 「두번째 동시 start 즉시 busy」). 첫 작업이 끝난 뒤 다음 작업은 completed(같은 시험). 「등록 새로고침」을 겹쳐 눌러도 seq와 reading 비활성으로 한 번만 읽는다(gui 시험). 같은 등록 두 번은 무쓰기(기존 시험).
- ③ 순서 반대 — 확인함. 시작 → 해제 → 잠금이 풀린 뒤 전송 0(core·cli 시험, 지휘 맥 FIFO 실측 신판 사용자 턴 0회). 모델 목록 대기 중 disabled → 거절. 모델 목록 대기 중 stdin EOF → 취소, 서버 종료(`closing_stdin_also_cancels_a_model_list_in_flight`). GUI에서 바깥(CLI·Antigravity)이 먼저 바꾼 경우 → 대시보드 복귀·「등록 새로고침」으로 다시 읽음(gui 시험). 턴을 이미 보낸 뒤의 해제는 그 턴만 끝까지 간다(계약 「다음 요청부터」).
- ④ 외부 가정 — 근거는 지휘 맥 실측이다. 실제 웹 응답에 `modelAttributionName`이 있음(실 EGO 카본 task_start→status 10.087초, `answered_by` 「4 카본」, 이번 전달), Antigravity CLI 1.5.31 `/mcp` 도구 5개 로드와 허용 1회씩(06:58), ego-browser 2.2.1 `redirect:error`·same-origin(06:59), GUI 카드 두 테마 360/800 폭 실렌더에서 넘침 0(이번 전달). 시험 대역의 `FAKE_ATTRIBUTION` 칸 위치(`turn.response.modelAttributionName`)는 `stream.rs`의 기존 파서가 읽는 자리와 같다. 프로세스 사이 동시 실행과 Windows 경로는 여전히 실측 근거가 없다(낮음 2·4·8).

## 확인했고 문제없는 것
- `RunGate`는 Debug로 클로저를 노출하지 않는다. `Disabled` 메시지는 `GATE_CLOSED` 한국어 안내뿐이고 외부 command 원문은 노출하지 않는다.
- `read_until`의 buf를 루프 바깥에 두어 다른 select 가지가 먼저 끝나도 읽던 줄이 보존된다(tokio 문서의 취소 안전 조건). 줄 끝 `\n`/`\r` 제거는 옛 `lines()`와 같다.
- id가 null인 요청은 -32600으로 답하고 실행하지 않는다. id가 없는 알림은 응답하지 않는다(기존 그대로).
- 작업 JSON에 `model`(요청)과 `answered_by`(웹 보고)가 늘 함께 있고 null로 구분된다.
- xtask 시험은 고지 본문의 출처·커밋·MIT 전문, 이식 파일 존재, 3 OS 패키저 본문의 `NOTICES_NAME` 사용을 확인한다.
- 제약: 순수 Rust, 새 의존성 0, 서버 변경 0, OS cfg 추가 0, 시험 고정 sleep 없음(timing_lint 통과), 외부망 없음.

## 기계가 읽는 지적 목록

```hc-findings
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:24	TASK_TIMEOUT=TURN_TIMEOUT 주석과 달리 앞 단계·대기를 포함한 작업 상한이 턴 상한보다 먼저 끊음
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:43	EGO 한 번에 하나 잠금이 프로세스 안에서만 걸림(GUI·여러 serve 동시, 1차 이월)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:292	결과를 두 통로 EOF까지 기다림(하위 프로세스가 통로를 쥐면 시간 초과, 추정, 1차 이월)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:274	취소·시간 초과 종료가 직접 자식만(Windows .cmd 손자 잔존, 추정, 1차 이월)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:38	48MiB 결과 상한이 긴 정상 답변을 버릴 수 있음(추정, 1차 이월)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:353	결과 표식 고정·첫 줄 우선(1차 이월)
낮음	crates/teamproxy-gui/src/backend.rs:5090	격리 실행·개발 빌드 경로를 검사 없이 등록(1차 이월)
낮음	crates/teamproxy-core/src/gemini_mcp/registration.rs:228	외부 동시 쓰기 유실 가능·동시 등록 시험 없음·Windows EGO 후보 미확인(1차 이월)
```
