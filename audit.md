# 감사 보고서 — tp-win-service-install (`8dfc4ee970f039c938c40f6ce76691ceabb73ac2`, 1차)

## 요약
- **대상 커밋**: `8dfc4ee970f039c938c40f6ce76691ceabb73ac2` (`origin/main` `f640e44` 대비 7개 파일, +156/-40)
- **판정**: 높음 0 · 중간 2 · 낮음 1
- **자체 점검(`~/.local/share/hc-fill/reports/tp-win-service-install.precheck.md`) 확인**:
  - 존재함(HEAD `8dfc4ee` 일치). `cmd_install`·`install_cli_and_services`의 설정 생성 조건, `render_server_cmd`·`render_server_vbs`·`render_task_xml`의 문자열 변경, 이웃 호출자(`enable_always_on_mode` 포함), Windows 실기 미검증 사실은 모두 사실과 일치했다.
  - 다만 (1) 새로 바뀐 `service_stop`에서 `taskkill`을 `schtasks /End` **앞**에 두면서 생기는 `RestartOnFailure` 부활·한국어 Windows 오류 반환과, (2) 원 지시문 증상 2의 `restart` 경로에 직결되는 `service_status`의 한국어 Windows CP949 인코딩 파싱 실패가 자체 점검에서 빠졌다.

## 확인한 항목 및 검증 결과
- **하드 제약 조건(`CLAUDE.md`)**:
  - 비-Rust 스크립트 0개 확인(`git ls-files '*.js' '*.mjs' '*.ts' '*.py' '*.sh' '*.cmd' ':!.claude/herdr-verify.sh' | wc -l` = `0`).
  - `crates/teamproxy-platform` 외부에 `#[cfg(target_os|unix|windows)]` 없음 확인(`git grep` 0건). `lib.rs`의 `#[cfg(any(target_os = "windows", test))] mod windows;`는 `teamproxy-platform` 내부이며 `imp` 바인딩은 OS별로 그대로 유지됨.
  - 버전 올림: `origin/main` `v2.0.7` → `Cargo.toml`·`Cargo.lock` 모두 `2.0.8`로 일관성 있게 갱신됨.
- **증상 1(`install` 설정 파일 미생성 & 원격 클라이언트 모드)**:
  - `commands.rs:2518-2533`·`backend.rs:1887-1892`: `--service` 없이 설치 시 기존 설정은 바이트 그대로 유지(`existing_kept`), 없는 설정은 만들지 않음(`not_created`). `--service` 시에만 없는 설정을 `allowNoAccounts: true`로 생성.
  - 원격 클라이언트 모드: 설정 없는 상태에서 `teamclaude remote use <URL>` 호출 시 `atomic_config_update` (`crates/teamproxy-core/src/config.rs:717-730`)가 기본 설정을 만들어 `client`를 저장하고, `cmd_status`·`cmd_accounts`는 파일 없이도 안전하게 동작함을 확인.
- **증상 2(`render_server_vbs`·`render_server_cmd`·`render_task_xml`)**:
  - VBS `WScript.Quit shell.Run("cmd.exe /d /s /c """"<cmd>""""", 0, True)`, CMD 10MB 로그 회전(`GTR 10485760 move /y "%LOG%" "%LOG%.1" >nul`) 및 `& call exit /b %%ERRORLEVEL%%`, XML `<Arguments>//B //Nologo "<vbs>"</Arguments>` 모두 옛 Windows 실측(`b9f7cb6^:scripts/install-win.mjs`)과 일치함을 확인.
- **돌린 시험·검사(사본 작업 트리, 원본 무수정)**:
  - `cargo test -p teamproxy-platform`: 8 passed, 0 failed (`windows::tests` 4개 포함).
  - `cargo test -p teamproxy-cli --test cli_integration cli_binary_json_commands_byok_auto_key_and_mismatch_guard`: 1 passed, 0 failed.
  - `cargo clippy -p teamproxy-platform --all-targets --target x86_64-pc-windows-msvc -- -D warnings`: 통과(경고 0).
  - `cargo clippy -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui --all-targets -- -D warnings`: 통과(경고 0).
  - 고치기 전(`origin/main`) 실패 재현: 임시 폴더(`/var/folders/z_/cz9948ss3sbdv5blx9p24nlw0000gn/T/tmp.RbDkqZm2Ln`)에 `origin/main:crates/teamproxy-cli/src/commands.rs`를 넣어 새 통합 시험 실행 → `crates/teamproxy-cli/tests/cli_integration.rs:153:5` (`assertion failed: !cfg_dir.join("teamcodex.json").exists()`)에서 실패 확인.

## 운영 상태 점검 (①~④)
- ① **깔리는 순간 이미 쌓여 있는 상태에 처음 돌 때**: **확인함 + 지적(아래 중간 #1)** — 구버전 Node 설치(`install-win.mjs`)나 v2.0.6 설치로 돌고 있던 작업에 `install --service`를 다시 돌릴 때 `service_install` 176줄이 먼저 `service_stop`을 불러 기존 `.vbs`/`.cmd` 트리를 정리하고 파일을 교체하는 방향은 맞으나, `service_stop` 자체의 순서 결함(지적 #1)이 먼저 고쳐져야 한다. `install`(링크만)은 기존 설정을 `existing_kept`로 보존함을 시험으로 확인함.
- ② **같은 길이 두 번째 돌 때**: **확인함 + 지적(아래 중간 #1)** — `install` 재실행 시 기존 설정을 덮어쓰지 않고 없는 풀 설정도 새로 만들지 않음을 확인함. `install --service` 재실행·`service_restart`·GUI `server_stop`은 `service_stop`을 거치므로 지적 #1 수정이 필요함.
- ③ **순서가 반대일 때**: **확인함(근거)** — `install` 뒤 `remote use` / `login` / `server` 순서는 `atomic_config_update`·`load_or_create_config`가 필요 시 설정을 생성하므로 순서와 무관하게 동작함. `install --service`에서 `service_stop` → 파일 쓰기 → `schtasks /Create /F` → `service_start` 순서는 `cmd` 재읽기 및 중복 서버를 막음.
- ④ **외부 OS 도구의 실제 동작을 가정한 곳**: **지적(아래 중간 #1, #2)** — Windows 실기 검증을 수행하지 못한 상태에서 (a) `taskkill /F`를 `schtasks /End` 앞에 두었을 때의 Task Scheduler `RestartOnFailure` 동작 및 한국어 Windows `schtasks /End` stderr 문자열, (b) 한국어 Windows 기본 코드페이지(CP949)에서 `schtasks /Query /FO LIST /V` stdout의 UTF-8 디코딩 가능 여부를 근거 없이 가정했고 기존 저장소 실측(`b9f7cb6^:src/win32.js`, `docs/install/INSTALL-WINDOWS.md`)과 어긋난다.

---

## 지적 상세

### 1. [중간] `crates/teamproxy-platform/src/windows.rs:294-321` — `service_stop`이 `schtasks /End` 전에 `taskkill`로 `wscript`를 먼저 종료해 `RestartOnFailure` 부활 및 한국어 Windows 실패를 유발
- **무엇이 틀렸나**:
  - `service_stop`이 `schtasks /End /TN <label>`을 부르기 전에 `task_process_query`로 `<label>-server.vbs`(`wscript.exe`)와 `<label>-server.cmd`(`cmd.exe`)를 찾아 `taskkill /PID <pid> /T /F`로 강제 종료한다.
  - (1) `render_task_xml`(`windows.rs:147-150`)에 `<RestartOnFailure><Interval>PT1M</Interval><Count>9999</Count></RestartOnFailure>`가 설정되어 있다. `schtasks /End`로 종료하면 작업 스케줄러가 수동 중지(`SCHED_S_TASK_TERMINATED`)로 처리해 재시작하지 않지만, `taskkill /F`로 `wscript.exe`를 먼저 죽이면 비정상 종료 코드(1)로 끝난 실패로 간주되어 1분 뒤 작업이 자동으로 다시 뜬다(GUI `server_stop`으로 꺼도 1분 뒤 부활).
  - (2) 이미 `taskkill`로 `wscript.exe`를 죽인 직후 `schtasks /End /TN <label>`을 부르면 작업이 이미 종료 상태가 되어 non-zero를 반환할 수 있는데, 316줄은 영어 문자열 `"not currently running"`만 허용한다. 한국어 Windows의 `schtasks` 출력은 CP949 한국어 문구이므로 매치되지 않아 `service_stop`이 `Err`를 반환하며, `crates/teamproxy-gui/src/backend.rs:1363`의 `server_stop`이 실패한다.
- **근거**:
  - `crates/teamproxy-platform/src/windows.rs:147-150, 294-321`
  - `crates/teamproxy-gui/src/backend.rs:1361-1365` (`service_stop(&label).map_err(...)?;`)
  - 기존 Windows 실측 구현(`b9f7cb6^:src/win32.js` `taskLifecycle`, `docs/install/INSTALL-WINDOWS.md:89-93`): 반드시 `schtasks /End`를 먼저 부른 뒤 살아남은 `cmd`/서버 프로세스만 `taskkill /T /F`로 종료.
- **고치는 방향**:
  - `schtasks /End /TN <label>`을 먼저 호출해 작업 스케줄러에 정상 중지를 알린 뒤, 그다음 `task_process_query` + `taskkill /PID <pid> /T /F`로 남아 있는 `cmd.exe`/서버 트리를 정리한다.
  - `schtasks /End`가 이미 중지된 작업에 대해 non-zero를 반환할 때 영어 문자열 비교에 의존하지 말고(한국어 CP949 대비), 작업이 실행 중이 아니면(`!running`) 성공으로 처리한다.
  - `task_process_query`에 프로세스 이름 필터(`wscript.exe`·`cmd.exe`)를 함께 두어 해당 스크립트를 열어둔 다른 프로세스 오종료도 막는다.

### 2. [중간] `crates/teamproxy-platform/src/windows.rs:254-268` — 한국어 Windows CP949 `schtasks /Query /FO LIST /V` 출력을 `from_utf8_lossy`로 읽어 `service_status().running`이 `false`로 오판됨
- **무엇이 틀렸나**:
  - 원 지시문 증상 2의 핵심 목표는 예약 작업이 Running으로 남아 `restart`와 상태 조회가 서버 실행을 판단하도록 하는 것이며, `cmd_restart`(`crates/teamproxy-cli/src/commands.rs:553`)와 GUI `server_stop`(`crates/teamproxy-gui/src/backend.rs:1362`) 모두 `service_status(&label)`의 `st.installed && st.running`에 의존한다.
  - 그러나 `service_status`는 `schtasks /Query /TN <label> /FO LIST /V`의 `stdout`을 `String::from_utf8_lossy(&o.stdout)`로 읽고 UTF-8 `"상태:"`·`"실행 중"` 문자열을 찾는다.
  - 한국어 Windows 기본 코드페이지(CP949/EUC-KR)에서 `schtasks` 파이프 출력의 한글 바이트는 유효한 UTF-8이 아니므로 `from_utf8_lossy`에서 전부 `\u{FFFD}`로 깨지고 `running`이 항상 `false`가 된다. 결과적으로 VBS를 고쳐 작업이 실제 `실행 중`으로 남아 있어도 한국어 Windows에서 `cmd_restart`가 `service_restart`를 타지 못하고 GUI `server_stop`도 OS 서비스를 중지하지 못한다.
- **근거**:
  - `crates/teamproxy-platform/src/windows.rs:254-268`
  - 저장소 기존 한국어 Windows 실측(`b9f7cb6^:src/win32.js:117-127` `decodeSchtasksOutput` — 한국어 Windows `schtasks` 출력은 OEM 949, `docs/install/INSTALL-WINDOWS.md:20-21`).
  - `precheck.md`에서도 Windows 실기 확인이 불가해 이 경로를 검증하지 못함.
- **고치는 방향**:
  - `service_status`의 실행 상태 판정을 로케일·코드페이지와 무관한 ASCII 출력(예: PowerShell `(Get-ScheduledTask -TaskName '<label>' -ErrorAction SilentlyContinue).State` → `Running`/`Ready`/`Disabled`)으로 조회하거나, 코드페이지 비의존 방식으로 파싱하고 순수 파서 단위 시험을 추가한다.

### 3. [낮음] `crates/teamproxy-platform/src/windows.rs:122,180-181` — 작업 XML의 `encoding="UTF-16"` 선언과 실제 UTF-8 저장 불일치 및 `.cmd`/`.vbs` 절대 경로 비-ASCII 취약
- **무엇이 틀렸나**:
  - `render_task_xml`은 `<?xml version="1.0" encoding="UTF-16"?>`를 선언하지만 `service_install` 181줄은 `xml.as_bytes()`(UTF-8)로 쓴다(옛 `scripts/install-win.mjs:154`는 UTF-16LE BOM 사용).
  - 또한 `render_server_cmd`·`render_server_vbs`는 `%LOCALAPPDATA%`/`%USERPROFILE%` 대신 절대 경로를 UTF-8로 그대로 적어, 비-ASCII(한글) 사용자 이름 환경에서 OEM(CP949)으로 파일을 읽는 `cmd.exe`/`wscript.exe`가 경로를 못 찾을 수 있다.
- **근거**:
  - `crates/teamproxy-platform/src/windows.rs:74-106, 122, 180-181`, `b9f7cb6^:scripts/install-win.mjs:39-47, 90-96, 154`.
  - 기존 `origin/main`부터 동일했고 ASCII 사용자 경로에서는 동작하므로 낮음으로 분류.
- **고치는 방향**:
  - XML 바이트 인코딩과 선언을 일치시키고(UTF-16LE BOM 또는 UTF-8), 추후 비-ASCII 사용자 경로 지원 시 `%LOCALAPPDATA%`/`%USERPROFILE%` 환경 변수 경로를 사용한다.

```hc-findings
중간	crates/teamproxy-platform/src/windows.rs:294	service_stop이 schtasks /End 전에 taskkill로 wscript를 먼저 종료해 RestartOnFailure 부활 및 한국어 Windows 오류 유발
중간	crates/teamproxy-platform/src/windows.rs:254	한국어 Windows CP949 schtasks 출력을 UTF-8로 파싱해 service_status().running이 false로 오판됨
낮음	crates/teamproxy-platform/src/windows.rs:122	작업 XML UTF-16 선언과 UTF-8 저장 불일치 및 .cmd/.vbs 절대 경로 비-ASCII 취약
```
