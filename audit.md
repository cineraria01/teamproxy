# 감사 보고서: tp-version-2-0-47 (`b41fa48382ecdbc1f53fdb818d8c5bf21c2ea780`)

- 대상 브랜치·커밋: `tp-version-2-0-47` (`origin/main...b41fa48382ecdbc1f53fdb818d8c5bf21c2ea780`, 4커밋: `c6e76dc` → `b25ffa0` → `c46439f` → `b41fa48`)
- 감사 차수: 1차 (`atqhbs4-31bde7`)
- 판정: **높음 0 · 중간 0 · 낮음 3** (착지 가능)

## 1. 자체 점검(`tp-version-2-0-47.precheck.md`) 사실 확인

- **범위 확장**: 원 지시문(`tp-version-2-0-47-run.md`)은 `Cargo.toml`·`Cargo.lock`만 변경하는 판 번호 올림이었으나, 1차 자체 점검(`5c040c89`)에서 `pro-m5max` 실서버(3456~3461) 및 macOS `PENDIN` 비트로 `.claude/herdr-verify.sh`가 실패해 `막힘` 보고 후 지휘(`t1645`)가 범위를 넓혀 해결한 경위가 `tp-version-2-0-47.precheck.md` 및 `tp-version-2-0-47.md`에 일치하게 기록되어 있음.
- **판 번호 변경(`b41fa48`)**: `Cargo.toml` 1줄(`2.0.46` → `2.0.47`), `Cargo.lock` 워크스페이스 크레이트 7개 7줄(+8/−8)로 직전 판 커밋 `04996d1`과 동일한 형태 확인. 외부 크레이트 판 변동 0, `git grep '2\.0\.46'` 남은 자리 0.
- **이웃 호출자 확인**:
  - `config_for_display` 호출 2곳 중 `probe_single_pool_at` 수정, `build_instant_offline_detail_with`는 오프라인 파일 읽기 전용으로 수정 불필요함 확인.
  - `SignalWatcher::new()` 호출 5곳 중 `gemini_mcp.rs`의 `stop_signal`은 동기 생성으로 전환했고, `commands.rs` 4곳은 `platform` 측 `SignalWatcher::new()`에서 `SIGINT`/`Ctrl-C`를 즉시 등록하므로 1차 개선됨(`commands.rs:2540`·`6044`에 남는 미세한 비동기 시작 틈은 `precheck.md`와 보고서에 지휘 판단거리로 명시).
- **하드 제약**:
  - 순수 Rust(`git ls-files '*.js' '*.mjs' '*.ts' '*.py' '*.sh' '*.cmd' ':!.claude/herdr-verify.sh'`): 0건.
  - OS 분기 격리(`#[cfg(target_os|unix|windows)]` in `crates/` excluding `teamproxy-platform`): 0건.
  - 작업 트리(`/Users/cineraria/src/teamproxy.wt/tp-version-2-0-47`) 및 사본 모두 청결.

## 2. 검증 실행 결과

사본 및 `$TMPDIR` 임시 빌드 디렉터리에서 변경 범위만 선별 실행(전체 `.claude/herdr-verify.sh` 미실행):

- `cargo test -p teamproxy-testkit --test timing_lint`: **5 통과 / 0 실패**
- `cargo test -p teamproxy-platform --lib a_signal_between_the_watcher_and_its_first_poll_is_caught`: **통과**
- `cargo test -p teamproxy-platform --lib a_terminal_asked_for_a_hidden_key_gets_its_mode_back_when_the_process_is_ended`: **통과**
- `cargo test -p teamproxy-cli --lib a_signal_is_caught_before_the_work_starts`: **통과**
- `cargo test -p teamproxy-cli --test gemini_mcp a_signal_stops_the_running_ego_browser_too`: **통과**
- `cargo test -p teamproxy-cli --test cursor_unified_cli status_text_and_doctor_tell_a_unified_build_from_a_missing_cli`: **통과**
- `cargo test -p teamproxy-cli --test cli_integration` 변경 대상 11개 시험: **11 통과 / 0 실패**
- `cargo test -p teamproxy-gui --bin teamproxy-gui` 변경 대상 2개 시험(`an_unreadable_config_is_an_error_and_its_live_server_is_not_called_stopped`, `gui_registers_only_executables_that_will_still_be_there`): **2 통과 / 0 실패**
- `cargo test -p teamproxy-server --lib purge_says_that_the_file_behind_a_linked_config_stays`: **통과**
- `cargo test -p teamproxy-server --test chatgpt_tools_integration`: **3 통과 / 0 실패**
- `cargo test -p teamproxy-core --lib probe_cli_version_timeout`: **통과**
- 크로스 OS 테스트 컴파일:
  - `cargo check --workspace --tests --target x86_64-unknown-linux-gnu`: **통과** (신규 `linux.rs` 테스트 포함 컴파일 확인)
  - `cargo check --workspace --tests --target x86_64-pc-windows-msvc`: **통과** (`windows.rs` `CtrlC` 즉시 등록 포함 컴파일 확인)
- `cargo clippy -p teamproxy-platform -p teamproxy-core -p teamproxy-server -p teamproxy-cli -p teamproxy-gui --all-targets -- -D warnings`: **경고 0 통과**

### `origin/main` 기준 새 시험 실패 재현 확인 (`$TMPDIR` 사본)

1. `crates/teamproxy-platform/src/macos.rs`의 `SignalWatcher`만 `origin/main`으로 되돌린 뒤 `a_signal_between_the_watcher_and_its_first_poll_is_caught` 실행 → **실패** (`signal: 2, SIGINT: terminal interrupt signal`, 종료 101).
2. `crates/teamproxy-cli/src/gemini_mcp.rs`의 `stop_signal`만 `origin/main`으로 되돌린 뒤 `a_signal_is_caught_before_the_work_starts` 실행 → **실패** (`signal: 2, SIGINT: terminal interrupt signal`, 종료 101).
3. `crates/teamproxy-gui/src/backend.rs`의 `probe_single_pool_at` 필터만 `origin/main`으로 되돌린 뒤 `an_unreadable_config_is_an_error_and_its_live_server_is_not_called_stopped` 실행 → **실패** (`panicked at crates/teamproxy-gui/src/backend.rs:7086:13: recorded: true`, 종료 101).

## 3. 운영 상태 점검 (①~④)

- **① 깔리는 순간 이미 쌓여 있는 상태에 처음 돌 때**: 확인함 — 깨진 설정 파일 + 살아 있는 서버(`.server.json` 존재)는 `recorded_server_alive` 참으로 기존처럼 실행 중 + 설정 오류 표시, 죽은 PID의 낡은 `.server.json`이나 `.server.json` 없음 상태에서는 기본 포트(3456~3461)에 뜬 다른 설정의 서버를 내 서버로 오인하지 않고 중지 + 설정 오류 표시(`an_unreadable_config_is_an_error_and_its_live_server_is_not_called_stopped` 검증). 단, 설정이 깨진 동시에 `.server.json`까지 지워진 서버는 중지로 표시되며 이는 의도된 규칙 변경으로 보고서에 명시됨.
- **② 같은 길이 두 번째 돌 때**: 확인함 — 설정 파일이 복구되어 다시 읽히면 `config_error == None`으로 전환되어 `.server.json` 없이도 설정 포트에 정상 질의함(동일 테스트 검증). `SignalWatcher`는 매 호출마다 새 Tokio `Signal`/`CtrlC` 수신기를 생성하며, `probe_cli_version_timeout_kills_grandchild_holding_pipe`는 재시도마다 이전 프로세스 그룹이 `killpg`로 종료된 뒤 `pid_file`을 원자적으로 갱신해 잔류 프로세스 없음.
- **③ 순서가 반대일 때**: 확인함 — `SignalWatcher::new()` 직후 `next().await` 첫 poll 전에 시그널이 먼저 도착하는 역순(`a_signal_between_the_watcher_and_its_first_poll_is_caught`), `stop_signal()` 생성 후 첫 poll 전·작업 첫 단계에서 시그널이 먼저 오는 역순(`a_signal_is_caught_before_the_work_starts`), Codex 모델 응답 뒤 서버 자체 `/wham/usage` 폴링이 먼저/나중에 오는 경우(`fake_codex`가 `/responses`만 계수) 모두 검증됨.
- **④ 외부 동작 가정**: 확인함 — `tokio-1.54.2/src/signal/ctrl_c.rs` 원본을 직접 확인해 `tokio::signal::ctrl_c()`가 `async fn` 내부에서 `os_impl::ctrl_c()?`를 지연 호출하는 반면 `unix::signal`·`windows::ctrl_c()`는 동기 호출 시점에 리스너를 등록함을 확인. macOS `PENDIN`(`0x20000000`) 커널 비트는 `tcsetattr`로 `ICANON` 복원 시 커널이 켜는 상태 비트이며 `ECHO | ICANON | ISIG` 복원 단언은 그대로 유지됨.

## 4. 지적 사항

### 낮음 1 — `crates/teamproxy-cli/src/gemini_mcp.rs:1177`
- **무엇이 틀렸나**: `a_signal_is_caught_before_the_work_starts`가 `std::env::consts::FAMILY != "unix"` 선행 가드 없이 `Command::new("kill").args(["-INT", &pid])`를 바로 실행함.
- **근거**: `crates/teamproxy-cli/src/gemini_mcp.rs:1178-1186`. Windows 개발 환경이나 CI(`windows-latest`)처럼 Git Bash/MSYS2의 `kill.exe`가 `PATH`에 있으면 Win32 PID를 MSYS2 `kill`에 넘기게 되어(보통 실패해 조기 반환하지만 Cygwin PID와 우연히 겹치면 무관한 프로세스에 시그널 전달 가능) 불필요한 외부 프로세스 실행이 발생함. 저장소 내 다른 Unix 전용 테스트(`lifecycle.rs:2365`, `cli_integration.rs:1194`)는 모두 `if std::env::consts::FAMILY != "unix" { return; }`를 선행함.
- **고치는 방향**: 함수 첫 줄에 `if std::env::consts::FAMILY != "unix" { return; }`을 추가한다.

### 낮음 2 — `crates/teamproxy-gui/src/backend.rs:2916`
- **무엇이 틀렸나**: `probe_single_pool_at`가 `recorded_server_alive(&cfg_path)`로 `.server.json`과 PID 생존 여부를 확인한 뒤 바로 다음 줄 `resolve_local_control` 안에서 `read_server_state`와 `is_process_alive`를 한 번 더 수행하는 미세한 TOCTOU(이중 조회) 틈이 있음.
- **근거**: `crates/teamproxy-gui/src/backend.rs:2916-2919` 및 `1401-1404`. 두 호출 사이의 아주 짧은 순간에 서버가 종료되고 `.server.json`이 제거되면 `local_c`는 `Some`으로 유지된 채 `legacy_effective_port`가 기본 포트(`cfg.effective_port()`)로 폴백할 수 있음(다음 2초 틱에 자가 복구되어 실질 영향은 매우 작음).
- **고치는 방향**: 필요 시 `read_server_state` 결과를 한 번만 읽어 포트를 결정하거나 `resolve_local_control`에 `config_error` 여부를 넘겨 기본 포트 폴백을 차단한다.

### 낮음 3 — `crates/teamproxy-cli/tests/cursor_unified_cli.rs:161`
- **무엇이 틀렸나**: `let doctor =|json: bool| {`에서 `=` 뒤 공백이 빠져 `rustfmt` 서식과 어긋남.
- **근거**: `crates/teamproxy-cli/tests/cursor_unified_cli.rs:161`. 기능·컴파일 영향 없음.
- **고치는 방향**: `let doctor = |json: bool| {`로 공백을 맞춘다.

```hc-findings
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:1177	Windows에서 Unix 가드 없이 외부 kill 명령을 호출함
낮음	crates/teamproxy-gui/src/backend.rs:2916	recorded_server_alive와 resolve_local_control 사이 상태 이중 조회(TOCTOU)
낮음	crates/teamproxy-cli/tests/cursor_unified_cli.rs:161	let doctor =|json: bool| 대입 연산자 뒤 공백 누락
```
