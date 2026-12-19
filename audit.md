# 감사 보고서 — tp-windows-cmd-upgrade-env-1219 (차수 atq9v9q-cp9kob · 1차)

- **대상 커밋**: `5b389c7dcf35daade67898f88aed0d7d677c93fb` (`origin/main` `ea885fb` 대비 2커밋: `d3a7830`, `5b389c7`)
- **판정 요약**: **높음 0 · 중간 3 · 낮음 1** (착지 보류 — 중간 3건 수정 필요)

---

## 1. 확인한 것 (자체 점검 · 구조 · 시험 · 하드 제약)

- **자체 점검(`tp-windows-cmd-upgrade-env-1219.precheck.md`) 대조**: 파일이 존재하며 `(이웃)`·`(운영 장면)`·`(바깥 가정)` 세 절이 채워져 있다. 다만 `(이웃)` 절에서 `service_config_path`의 `%USERPROFILE%\…` 미전개를 「`restart`로 새 `.cmd`가 되면 절대 경로라 사라짐」이라며 범위 밖으로 남겼는데, 실제로는 `owns_config == false`가 되어 `restart`가 `RestartPlan::Service`로 들어가지 못하므로 새 `.cmd`로 바뀌지 않는다(아래 지적 1).
- **핵심 구조(원 지시문 방향 2·4·6)**:
  - 옛 파일 문자열 재조립(`upgrade_existing_server_cmd`·`upgrade_server_cmd`·`parse_server_cmd_invocation`·`parse_cmd_set_entries`)을 모두 걷어내고 `windows_render::plan_server_cmd` 단일 규칙(`render_server_cmd(&service_config_for(...))` + `cmd_can_start` 검증)으로 `service_restart`와 분리 헬퍼(`handover_server_cmd`) 두 길을 통일한 구조는 깔끔하고 타당하다.
  - 기존 시험 `upgrade_server_cmd_rewrites_legacy_one_shot_cmd_preserving_env_log_and_args`를 `legacy_one_shot_cmd_is_replaced_by_the_rendered_config_not_reassembled`로 바꾼 것은 원 지시문 방향 2가 폐기한 「옛 파일 글자 재조립」 단언을 새 단일 작성자 규칙으로 교체한 것으로 정당하며, 다른 기존 단언 삭제는 없다.
  - 원 지시문 6번 답변(분리 헬퍼의 `.cmd` 스테이징은 **배수 중인 옛 프로세스**가 수행하므로, 옛 단발 `.cmd` 아래서 도는 v2.0.41 서버는 새 바이너리 배치 시 스스로 깨진 `.cmd`를 씀 → 배치 전 서버 중지 필요)도 `commands.rs:1318` → `windows.rs:566` 호출 사슬과 실기 장면 3으로 정확히 확인됐다.
- **검증 및 `origin/main` 실패 재현**:
  - `cargo test -p teamproxy-platform`, `cargo test -p teamproxy-cli doctor::`, `cargo test -p teamproxy-server lifecycle::`, `cargo test -p teamproxy-testkit`(`timing_lint` 포함) 통과.
  - 호스트 및 `x86_64-pc-windows-msvc` 타겟 `cargo clippy -- -D warnings`, `x86_64-unknown-linux-gnu` 타겟 `cargo check` 통과.
  - 하드 제약(레거시 스크립트 파일 `0`, `#[cfg(target_os|unix|windows)]`의 `teamproxy-platform` 격리) 준수 확인.
  - `git show origin/main:crates/teamproxy-platform/src/windows_render.rs`를 임시 폴더에 꺼내 `CHW2372_CODEX` 입력으로 시험한 결과, `origin/main`의 `upgrade_server_cmd`가 실제로 `set "LOG=%%LOCALAPPDATA%%\…"`와 `"%%LOCALAPPDATA%%\Programs\TeamProxy\teamproxy.exe"`를 생성하며 새 단언(`!out.contains("%%LOCALAPPDATA%%")`)에서 `FAILED`함을 확인했다.

---

## 2. 운영 상태 4항목 점검 (깔리는 순간의 상태)

- **① 깔리는 순간 이미 쌓여 있는 상태에 처음 돌 때**:
  - **지적(중간 3건)**:
    1. 옛 JS 설치기(`JS_804434E`·`JS_C651B1D`·`JS_4AC72E5`)가 남긴 `set "TEAMCLAUDE_CONFIG=%USERPROFILE%\…"` 단발 `.cmd` 또는 이를 v2.0.41이 이중 이스케이프한 `set "TEAMCLAUDE_CONFIG=%%USERPROFILE%%\.config\…"` 감독 `.cmd`가 깔려 있을 때 `service_config_path`가 변수를 펼치지 않아 `owns_config == false`가 되고, 첫 `restart`가 `RestartPlan::Service` 대신 `RestartPlan::Daemon`으로 빠져 `.cmd`를 고치지 못함(지적 1).
    2. 작업 스케줄러 작업은 미등록(`TaskState::Missing`)인데 옛 `{label}-server.cmd` 고아 파일만 남아 있을 때, 또는 `teamproxy doctor --config-dir <다른폴더>`를 돌릴 때 `doctor::check_service`가 `installed`·`owns_config`를 확인하지 않고 `Level::Error`를 냄(지적 2).
    3. 이미 깨진 v2.0.41 `.cmd`(`set "LOG=%%LOCALAPPDATA%%\…"`)가 쌓여 있는 기계에서 새 실행 파일을 증명할 수 없어(예: CLI 바이너리 없는 GUI `restart`) `Leave`로 빠질 때 `resolve_handover_log_path`가 상대 경로 `%LOCALAPPDATA%\…`를 그대로 반환해 현재 폴더 아래에 `%LOCALAPPDATA%` 디렉토리를 생성함(지적 3).
  - **확인함(근거)**: `TEAMCLAUDE_CONFIG`가 없거나 절대 경로인 옛 단발 `.cmd`(`CHW2372_*`, `RUST_200`~`RUST_2040_VERBATIM`) 및 `BROKEN_2041`에서는 `plan_server_cmd`가 `Write(render_server_cmd(config))`로 교체하며 hyeongsu 실기 장면 1·3·4에서 복구 확인됨.
- **② 같은 길이 두 번째 돌 때**:
  - **확인함(근거)**: 첫 전환 뒤 두 번째 `restart` 및 `handover_server_cmd`는 `is_supervised_server_cmd(old) && runs_a_file(old)`로 `ServerCmdPlan::Leave(None)`을 반환해 재기록·경고 로그 없이 기존 감독 `.cmd`를 유지함(`every_historic_one_shot_or_broken_cmd_is_replaced_by_the_rendered_config` 및 `service_restart_upgrades_legacy_cmd_waits_out_of_running_and_starts` 2차 호출 단언).
- **③ 순서가 반대일 때 (자체 전환 헬퍼 · 수동 `restart`/`stop` 경합)**:
  - **확인함(근거)**: 분리 헬퍼가 먼저 `.cmd`를 교체한 뒤 `restart`가 돌면 `Leave(None)`으로 재시작만 수행하고, 전환 도중 `stop`(또는 `restart` 첫 단계의 `stop`)이 들어오면 `stop_windows_service_with`가 전후로 `.{label}-server.cmd.next-<pid>` 토큰을 삭제해 헬퍼가 `Stop-TaskTree` 후 종료함(`stop_windows_service_with_clears_staged_handover_tokens_before_and_after_stopping`; W1 경합은 지시문대로 범위 제외).
- **④ 외부 서비스·OS 도구(`cmd.exe`, 작업 스케줄러)의 실제 동작을 가정한 곳**:
  - **확인함(근거)**: 배치 파일 내 `%VAR%`·`%%`·미정의 변수(빈 문자열)·`%1`/`%*` 전개 규칙(`expand_batch_text`)과 `\\?\` verbatim 경로 실행 불가(`cmd_can_start`)는 가정이 아니라 Windows `cmd.exe` 배치 명세 및 hyeongsu 실기 장면 1~4(특히 공개 v2.0.40 `install --service`의 `\\?\` 실행 실패 로그 `The system cannot find the path specified.`)로 실측 확인됨.

---

## 3. 지적 사항

### [중간 1] `crates/teamproxy-platform/src/windows.rs:190` (`windows_render.rs:297`) — `service_env_value`가 `TEAMCLAUDE_CONFIG`의 `%VAR%`를 펼치지 않아 `%USERPROFILE%` 옛·깨진 `.cmd`에서 `owns_config`가 거짓이 되어 `restart`가 서비스 전환 대신 데몬으로 빠짐

- **등급**: 중간
- **파일:줄**: `crates/teamproxy-platform/src/windows.rs:190` (및 `crates/teamproxy-platform/src/windows_render.rs:297`, 호출자 `crates/teamproxy-server/src/lifecycle.rs:715`, `crates/teamproxy-cli/src/commands.rs:1462`, `crates/teamproxy-cli/src/doctor.rs:778`)
- **무엇이 틀렸나**:
  - `windows.rs::service_env_value`(`teamproxy_platform::service_config_path`의 Windows 구현)는 이번 변경에서 도입한 `expand_batch_text`를 쓰지 않고 `cmd_env_value`(`v.replace("%%", "%")`만 수행)를 그대로 호출한다.
  - 저장소 공식 JS 설치기 3꼴(`JS_804434E`, `JS_C651B1D`, `JS_4AC72E5`: `set "TEAMCLAUDE_CONFIG=%USERPROFILE%\.config\teamcodex.json"`) 및 그 `.cmd`를 v2.0.41의 옛 `upgrade_existing_server_cmd`가 이중 이스케이프로 깨뜨린 감독 루프(`set "TEAMCLAUDE_CONFIG=%%USERPROFILE%%\.config\teamcodex.json"`)에서 `service_config_path("teamcodex")`가 `Some("%USERPROFILE%\\.config\\teamcodex.json")` 상대 경로를 반환한다.
  - 그 결과 기본 설정 파일(`C:\Users\<user>\.config\teamcodex.json`)과 비교하는 `service_owns_config`(`teamproxy-core/src/lifecycle.rs:133`)가 `false`를 반환한다:
    1. `plan_restart`(`teamproxy-core/src/lifecycle.rs:245`)는 `facts.owns_config`가 `false`이므로 `RestartPlan::Service("teamcodex")`를 건너뛰고 **`RestartPlan::Daemon`** 을 선택한다. 따라서 자체 점검·보고서에 적은 「`restart`로 새 `.cmd`가 되면 절대 경로라 사라짐」과 달리, **`teamcodex restart`를 실행해도 `service_restart`(`plan_server_cmd`)가 전혀 호출되지 않아 영원히 새 `.cmd`로 바뀌지 않는다.** 오히려 옛 작업 스케줄러 서비스를 멈추지도 않은 채(`service_owns_server` 역시 `owns_config == false`) 데몬을 띄우려 하거나 옛 서버가 포트를 잡고 있으면 `UnownedPortHeld`로 실패한다.
    2. `stop`(`stop_local_server_with`), `uninstall`(`service_manages_config`), `doctor`(`gather_pool`)도 모두 해당 서비스를 다른 설정의 서비스로 오판한다.
- **근거 (재현·출력)**:
  현재 커밋의 `windows_render.rs`에서 `JS_804434E` 및 v2.0.41 이중 이스케이프 본에 `cmd_env_value(..., "TEAMCLAUDE_CONFIG")`를 실행한 출력:
  ```text
  PROOF1_JS_CFG=Some("%USERPROFILE%\\.config\\teamcodex.json")
  PROOF1_BROKEN_JS_CFG=Some("%USERPROFILE%\\.config\\teamcodex.json")
  ```
  `same_config_path(Path::new(r"%USERPROFILE%\.config\teamcodex.json"), Path::new(r"C:\Users\ciner\.config\teamcodex.json"))`는 두 경로의 `canonicalize()`가 실패해 문자열 비교로 떨어지므로 `false`다.
- **고치는 방향**:
  - `windows_render.rs`에 `CmdHost`를 받아 `TEAMCLAUDE_CONFIG`(또는 `service_env_value`)를 `cmd.exe`처럼 펼치는 순수 함수를 두고 `windows.rs::service_env_value`가 `&OsCmdHost`로 호출하게 한다.
  - `cmd_set_value_raw(cmd, key)`에 `expand_batch_text(&raw, host)`를 적용하면 현대 `render_server_cmd`가 쓴 `100%%`·`%%TEMP%%`도 `100%`·`%TEMP%`로 그대로 왕복 복원되고, 옛 단발 `.cmd`의 `%USERPROFILE%\…`는 `C:\Users\…` 절대 경로로 풀린다.
  - 아울러 v2.0.41이 `%%USERPROFILE%%`처럼 이중 이스케이프해 놓은 깨진 감독 루프(`is_supervised_server_cmd(cmd)`이면서 `server_cmd_program`이 `!cmd_can_start`인 경우)에서는 1차 전개 결과가 Windows 절대 경로(`C:\…`, `C:/…`, `\\…`)가 아니고 `%…%`를 품고 있을 때 한 번 더 `expand_batch_text`로 펼치거나(또는 풀리지 않은 비절대 경로를 `None`으로 처리해 기본 설정 소유로 복원), 깨진 v2.0.41 기계에서도 `restart`가 `RestartPlan::Service`로 진입해 `.cmd`를 고쳐 쓰도록 단위 시험(`JS_804434E`, 깨진 2.0.41 `%%USERPROFILE%%`, 현대 `render_server_cmd`의 리터럴 `%TEMP%` 경로 왕복)을 추가한다.

---

### [중간 2] `crates/teamproxy-cli/src/doctor.rs:329` (`doctor.rs:790`) — `check_service`가 `installed`와 `owns_config`를 확인하지 않아 미등록 작업의 고아 `.cmd`나 `--config-dir` 외부 설정에서도 `definition_problem` 오류를 냄

- **등급**: 중간
- **파일:줄**: `crates/teamproxy-cli/src/doctor.rs:329-337` (및 `crates/teamproxy-cli/src/doctor.rs:790`)
- **무엇이 틀렸나**:
  - `check_service`에서 `if let Some(problem) = &f.definition_problem` 분기가 `installed`(`f.status.as_ref().filter(|s| s.installed)`) 및 `f.owns_config` 확인보다 먼저 실행된다.
  - **경우 A (미등록 서비스 오탐)**: 작업 스케줄러에 작업이 등록되어 있지 않아도(`installed.is_none()`, 예: `schtasks /Delete`로 작업만 지워졌거나 고아 `{label}-server.cmd` 파일만 `%LOCALAPPDATA%\teamproxy\`에 남아 있고 옛 실행 파일이 없는 상태), `service_definition_problem`이 파일만 보고 `Some(...)`을 돌려주어 `"OS 서비스가 등록되어 있지 않습니다."`(`Level::Info`) 대신 `Level::Error`(`"OS 서비스 정의가 서버를 띄울 수 없습니다: …"`)와 설치 `fix`를 내고 `doctor` 종료 코드를 실패로 만든다.
  - **경우 B (`doctor --config-dir <다른폴더>` 외부 설정 오탐)**: `f.owns_config == false`일 때 `doctor.rs`의 기존 규칙(`doctor.rs:367`, `doctor.rs:784`, 시험 `foreign_on_disk`·`foreign`)은 전역 OS 서비스의 상태를 현재 설정의 오류로 삼지 않고 `Level::Info`(`"OS 서비스 …는 다른 설정 파일을 씁니다 (이 설정과 무관)."`)를 반환하는 것이다. 그러나 `definition_problem`이 이를 가로채 `Level::Error`를 내고 `--config-dir`도 없는 `teamproxy install --service --pools <pool>`(전역 기본 설정 서비스를 덮어쓰는 명령)을 `fix`로 제안한다.
- **근거 (재현·출력)**:
  `doctor.rs:328-337`:
  ```rust
  let installed = f.status.as_ref().filter(|s| s.installed);
  if let Some(problem) = &f.definition_problem {
      return Check::new("service", Some(pool), Level::Error, ...)
          .fix(format!("{install} (서비스 정의를 다시 쓰기)"));
  }
  ```
  `ServiceFacts { status: Some(status(false, false, false)), owns_config: true, definition_problem: Some("...".into()), ..Default::default() }` 및 `ServiceFacts { status: Some(status(true, true, true)), owns_config: false, definition_problem: Some("...".into()), ..Default::default() }` 모두 `Level::Info`가 아닌 `Level::Error`를 반환한다.
- **고치는 방향**:
  - `check_service`(및 `gather_pool`의 조회 조건)에서 서비스가 실제로 등록되어 있고 현재 점검 중인 설정을 소유할 때(`installed.is_some() && f.owns_config`)만 `definition_problem`을 `Level::Error`로 보고하게 고친다.
  - `doctor.rs` 시험에 ① `installed == false` + `definition_problem.is_some()` → `Level::Info`("등록되어 있지 않습니다"), ② `installed == true` + `owns_config == false` + `definition_problem.is_some()` → `Level::Info`("다른 설정 파일을 씁니다") 단언을 추가한다.
  - 함께 `windows.rs:378-383`의 영문 진단 문자열도 한국어 전용인 `doctor.rs` 출력 규격에 맞춰 한국어로 정리한다(아래 낮음 1 참고).

---

### [중간 3] `crates/teamproxy-platform/src/windows_render.rs:212` — `resolve_handover_log_path`가 `BROKEN_2041` 등에서 `Leave` 시 상대 경로 `%LOCALAPPDATA%\…`를 그대로 반환해 현재 폴더 아래에 로그 디렉토리를 만듦

- **등급**: 중간
- **파일:줄**: `crates/teamproxy-platform/src/windows_render.rs:212-218` (호출자 `windows_render.rs:1115`, `windows.rs:567`, `windows.rs:321`)
- **무엇이 틀렸나**:
  - `resolve_handover_log_path`의 주석은 `(a variable form like %LOCALAPPDATA%\… is never taken as a literal, relative path)`라고 적고 완료 보고서 2절에도 「글자 `%LOCALAPPDATA%` 상대 경로에 쓰지 않음」이라고 적었으나, 구현은 `expand_batch_text(&raw, host)` 결과가 비어 있지 않기만 하면 상대 경로인지 확인하지 않고 그대로 `PathBuf::from`으로 반환한다.
  - 기존 `.cmd`가 `BROKEN_2041`(`set "LOG=%%LOCALAPPDATA%%\teamproxy\logs\teamcodex.log"`)이거나 미정의 환경 변수(`set "LOG=%UNSET%\teamcodex.log"` → `\teamcodex.log` 등)를 가진 상태에서 새 실행 파일을 증명하지 못해 `ServerCmdPlan::Leave(Some(reason))`가 되면(예: CLI 바이너리를 못 찾은 GUI `restart`), `log_from`에 기존 깨진 `.cmd`가 들어가고 `resolve_handover_log_path`가 `fallback`(`&config.log_path` 절대 경로) 대신 **글자 그대로 상대 경로 `%LOCALAPPDATA%\teamproxy\logs\teamcodex.log`를 반환**한다.
  - 이어서 `OsWindowsRestartRunner::record_cmd_upgrade_failure`(`windows.rs:321` `fs::create_dir_all(parent)`) 및 분리 헬퍼 PowerShell(`New-Item -ItemType Directory` + `AppendAllText`)이 호출 프로세스의 현재 작업 폴더(`cwd`) 아래에 글자 그대로 `%LOCALAPPDATA%\teamproxy\logs\` 폴더와 로그 파일을 만든다.
- **근거 (재현·출력)**:
  현재 커밋의 `windows_render.rs`에서 `BROKEN_2041` + 빈 `program`(GUI 무-CLI 경로)으로 `restart_windows_service_with` 및 `resolve_handover_log_path`를 실행한 실제 출력:
  ```text
  PROOF3_RESTART_WARN_LOG=["%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log"]
  PROOF3_HANDOVER_WARN=Some("the new .cmd would run '', which is not a file") LOG="%LOCALAPPDATA%\\teamproxy\\logs\\teamcodex.log"
  ```
  (`windows_render.rs:1915, 1931` 시험도 `BROKEN_2041`에서 `resolve_handover_log_path`가 `r"%LOCALAPPDATA%\teamproxy\logs\teamcodex.log"`를 반환한다고 잘못 단언하고 있다.)
- **고치는 방향**:
  - `resolve_handover_log_path`에서 `expand_batch_text` 결과가 **유효한 Windows 절대 경로**(드라이브 문자 + `\`/`/`, 예: `C:\…`, 또는 UNC `\\server\share\…` — macOS·Linux 호스트에서도 단위 시험이 돌므로 `std::path::Path::is_absolute()` 대신 크로스-OS Windows 절대 경로 판별 함수를 써야 함)일 때만 채택하고, `BROKEN_2041`의 `%LOCALAPPDATA%\…` 같은 상대 경로나 드라이브 없는 `\…` 경로는 `fallback.to_path_buf()`로 떨어지게 고친다.
  - `BROKEN_2041`에서 `Leave(Some(_))`가 날 때 경고 로그가 상대 경로가 아닌 `config.log_path`(`fallback`)로 기록되는지 단위 시험으로 단언한다.

---

### [낮음 1] `crates/teamproxy-platform/src/windows_render.rs:1864` (`windows.rs:378`) — chw2372 실측 표본 3개 중 `teamclaude-server.cmd` 시험 상수 누락 및 `doctor` 진단 문구 영문 혼용

- **등급**: 낮음
- **파일:줄**: `crates/teamproxy-platform/src/windows_render.rs:1864-1867`, `crates/teamproxy-platform/src/windows.rs:378-383`
- **무엇이 틀렸나**:
  1. 원 지시문 방향 1은 「chw2372의 실제 표본 3개와 깨진 표본 1개도 넣는다」고 지시했으나, `~/.local/state/tp-deploy-2041/chw2372/`의 실측 표본 3개(`teamcodex-server.cmd`, `teamagy-server.cmd`, `teamclaude-server.cmd`) 가운데 `teamclaude-server.cmd`가 `windows_render.rs` 시험 상수 목록에서 빠졌다(`CHW2372_CODEX`·`CHW2372_AGY` 2개와 `BROKEN_2041`만 포함).
  2. `doctor.rs`의 다른 모든 사용자 점검 메시지는 한국어인데 `windows.rs:378-383`의 `service_definition_problem`만 영문 문장(`"… runs '…', which cmd cannot start (not a file, or a \\?\ path)"`, `"… has no server line teamproxy can read"`)을 만들어 한·영이 섞여 출력된다.
- **근거 (재현·출력)**:
  `ls ~/.local/state/tp-deploy-2041/chw2372/`에 `teamagy-server.cmd`·`teamclaude-server.cmd`·`teamcodex-server.cmd`·`teamcodex-server.cmd.broken-2041` 4개 파일이 존재하며, `precheck.md`에도 `chw2372 실측 2개·깨진 2.0.41`로 기록됨.
- **고치는 방향**:
  `CHW2372_CLAUDE` 상수를 `shapes` 시험 표에 추가하고, `service_definition_problem`의 설명 문자열을 한국어(예: `"{}의 실행 파일 '{}'을(를) cmd가 시작할 수 없습니다 (파일이 없거나 \\\\?\\ 경로)"`, `"{}에서 서버 실행 줄을 읽을 수 없습니다"`)로 맞춘다.

```hc-findings
중간	crates/teamproxy-platform/src/windows.rs:190	service_env_value가 TEAMCLAUDE_CONFIG의 %VAR%를 펼치지 않아 %USERPROFILE% 옛·깨진 .cmd에서 owns_config가 거짓이 되어 restart가 서비스 전환 대신 데몬으로 빠짐
중간	crates/teamproxy-cli/src/doctor.rs:329	doctor check_service가 installed·owns_config를 확인하지 않아 미등록 작업의 고아 .cmd나 --config-dir 외부 설정에서도 definition_problem 오류를 냄
중간	crates/teamproxy-platform/src/windows_render.rs:212	resolve_handover_log_path가 BROKEN_2041 등에서 Leave 시 상대 경로 %LOCALAPPDATA%\…를 그대로 반환해 현재 폴더 아래에 로그 디렉토리를 만듦
낮음	crates/teamproxy-platform/src/windows_render.rs:1864	지시문 1번의 chw2372 실측 표본 3개 중 teamclaude-server.cmd 시험 상수가 빠졌고 service_definition_problem 진단 문구가 영어로 출력됨
```
