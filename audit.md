# 감사 atq9l69-ki2p0l — tp-windows-supervision-1219 @ f2d761d4d95fcc564b774f2b502d365176b6273d (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (claude-opus-5-5), pro-m5max, 버리는 사본 `/Users/cineraria/.hctmp.noindex/3DC5vt/rc`(HEAD = f2d761d)
- 범위: `git diff origin/main...f2d761d` — 커밋 2개(`9fd951b` #17 멈춤 순서, `f2d761d` 감독 루프·옛 작업 전환), 9개 파일 +1233/−52
- 읽은 것: 원 지시문, 자체 점검(`tp-windows-supervision-1219.precheck.md`), 레인 보고서, diff 전체, 바뀐 함수의 호출자(`stop_local_server_with`·`launch_local_server`/`plan_restart`·`service_owns_server`·`service_install`·`cmd_server`·`start_proxy_server`·`watcher_for_this_process`·install의 `ServiceConfig` 구성)

## 판정 요약

높음 0 · 중간 1 · 낮음 5. 핵심 두 건(감독 루프 `.cmd`, `/End` 먼저 멈춤)의 설계·구현은 지시문의 대안 A와 맞고, 시험·변형 시험·Windows 실기 다섯 장면이 그 동작을 뒷받침한다. 다만 기존 설치 기계가 실제로 넘어가는 길인 **`restart`(바뀐 `service_restart`)는 실기에서 한 번도 돌지 않았다**. 그래서 중간 1건이다.

## 돌려 본 것 (작업 트리는 건드리지 않음)

| 확인 | 결과 |
|---|---|
| `cargo test -p teamproxy-platform --lib` | 146 통과, 0 실패 |
| `cargo test -p teamproxy-server --lib upgrade_watcher` / `lifecycle` | 19 / 33 통과 |
| `cargo test -p teamproxy-cli --lib -- hand_over real_lifecycle_invocations` | 4 통과(`hand_over_restart_service_delegates…`, `real_lifecycle_invocations_are_never_refused` 포함) |
| `cargo clippy -p teamproxy-platform -p teamproxy-server -p teamproxy-cli --target x86_64-pc-windows-msvc -- -D warnings` | 경고 0. `windows.rs`는 검증 스크립트의 호스트 clippy가 보지 않으므로 따로 돌렸다 |
| 변형 시험 ① `stop_windows_service_with`가 `/End`보다 먼저 `kill_process_tree`를 돌게 되돌림 | `service_stop_ends_scheduled_task_before_killing_only_surviving_pids` 외 3건 **실패** |
| 변형 시험 ② `render_server_cmd`에서 `if "%ERRORLEVEL%"=="0" goto loop` 줄 제거 | `server_cmd_supervises_in_a_loop_and_backs_off_only_on_failure` **실패** |
| 변형 시험 ③ `plan_handover`에서 `ScheduledService` → `Err` | `windows_scheduled_service_supervision_and_handover_plan` **실패** |
| 변형 뒤 원상 복구 | `git checkout --`로 되돌림, `git status --short` 비어 있음 |
| 스크립트 파일 `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` | 0 |
| `cargo tree \| grep -iE "openssl\|native-tls\|aws-lc\|ring"` | 빈 출력 |
| 추가된 줄의 TODO·`#[ignore]`·`#[allow`·platform 밖 `cfg(` | 0건 |
| 남은 프로세스 `pgrep -fl hctmp.noindex/3DC5vt` | 없음 |

변형 시험은 지시문이 말한 「고치기 전 코드에서 실패하는지」를 대신한다. 새 시험은 새 함수(`stop_windows_service_with`·`is_supervised_server_cmd` 등)를 부르므로 origin/main에서는 컴파일조차 되지 않는다. 그래서 고친 코드 안에서 고치기 전 동작으로만 되돌렸다.

## 지적

### [중간] `service_restart`의 바뀐 동작(옛 `.cmd` 제자리 교체 + `Running` 해제 대기)이 Windows 실기에서 한 번도 돌지 않았다. 기존 설치 기계가 넘어가는 주 경로인데도 그렇다
- 파일: `crates/teamproxy-platform/src/windows.rs:301` (`service_restart`)
- 무엇이 틀렸나: 이번 diff는 `service_restart`를 세 가지로 바꿨다. ① 새 `service_stop`을 부른다. ② `.cmd`가 감독 루프가 아니면 `upgrade_existing_server_cmd`로 다시 쓴다. ③ 500ms 고정 대기를 `query_task_state` 폴링 최대 50회로 바꿨다(한 번마다 PowerShell 프로세스를 띄운다). 레인 보고 ④-2는 이미 설치된 기계(예: chw2372)에 이렇게 약속한다. 「한 번만 `restart`(GUI 재시작 버튼 또는 CLI `restart`)를 누르면 `service_restart`가 그 자리에서 `.cmd`까지 새 감독 루프로 즉시 교체」. 그런데 실기 다섯 장면에는 `restart`가 없다. 장면 4의 재기동은 `server --daemon` → `service_start`였다. `install`도 이미 Running인 작업 위에 다시 하는 경우는 돌지 않았다. 장면 1은 새로 설치했고, 장면 3의 첫 설치는 고치기 전 2.0.40으로 했다. `service_restart`는 `windows.rs`에 있어서 이 맥의 단위 시험으로도 덮이지 않는다(덮이는 것은 `upgrade_existing_server_cmd` 글자 변환뿐). 자체 점검 §1도 이 호출자를 「같이 고침」으로만 적었다. 레인 보고 ⑤ 「못 한 것: 없음」은 사실과 다르다.
- 근거: 레인 보고서의 장면 1~5 명령 목록(`install --service`, 파일 교체+표식, `stop`, `server --daemon`, `Stop-Process`)에 `restart`가 없다. `grep -n restart tp-windows-supervision-1219.md`에도 실기 줄이 없다. GUI 재시작과 CLI `restart`는 `plan_restart` → `RestartPlan::Service` → `service_restart`로 이어진다(`crates/teamproxy-core/src/lifecycle.rs:244-247`, `crates/teamproxy-server/src/lifecycle.rs` `launch_local_server`). 지시문은 「돌려 보지 않은 감독 변경이 회귀를 냈다(2.0.34)」고 적고 있다.
- 고치는 방향: hyeongsu에서 장면 하나를 더 돌린다. 고치기 전 2.0.40으로 옛 `.cmd`를 설치하고, 고친 실행 파일로 바꾼 뒤 `gateway restart --config …` 한 번. 그 뒤 `.cmd`가 감독 루프인지, 새 PID인지, `supervision="supervisor"`인지, `TaskState=Running`인지, 걸린 시간이 `wait_ready_replacement` 15초 안인지 확인한다. 고친 판으로 Running인 작업 위에 `install --service`를 다시 해서 서버가 둘 뜨지 않는지(포트 충돌 → 60초 물러남 반복이 아닌지)도 함께 본다. 출력은 보고서 ③에 붙인다.

### [낮음] 분리 헬퍼가 실패해도 아무 흔적을 남기지 않는다. 실패하면 서버가 내려간 채로 남는다
- 파일: `crates/teamproxy-platform/src/windows_render.rs:706` (`render_detached_service_handover_ps`), `crates/teamproxy-platform/src/windows.rs:358`
- 무엇이 틀렸나: 헬퍼는 `$ErrorActionPreference='SilentlyContinue'`로 돌고 stdout·stderr를 모두 `Stdio::null()`로 버린다. `Move-Item`이 8번 실패하거나 `/Run`이 5번 실패하면 서버가 다시 뜨지 않는다. 옛 단발 `.cmd`는 0으로 끝났으므로 `<RestartOnFailure>`도 걸리지 않는다. 그러면 다음 로그온까지 풀이 내려가 있고, 로그에는 서버가 마지막에 찍은 「OS 서비스를 새 감독 루프로 다시 띄웁니다」만 남는다.
- 고치는 방향: 헬퍼가 마지막 결과(성공, 또는 어느 단계에서 실패했는지)를 풀 로그(`LOG` 경로)에 한 줄 덧붙이게 한다.

### [낮음] 감독 루프의 물러남이 PATH의 `powershell`에 기댄다. 찾지 못하면 실패하는 서버가 물러남 없이 계속 다시 뜬다
- 파일: `crates/teamproxy-platform/src/windows_render.rs:113`
- 무엇이 틀렸나: Rust 쪽은 `system_powershell_exe()`로 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`라는 절대 경로를 쓴다. 그런데 `.cmd` 물러남 줄은 맨 이름 `powershell`이다. 작업 환경의 PATH에서 PowerShell을 찾지 못하면 그 줄은 바로 실패하고 `goto loop`로 간다. 그러면 0이 아닌 값으로 곧바로 끝나는 서버(설정 오류, 다른 프로그램이 포트를 잡음 등)가 물러남 없이 계속 다시 뜬다. 보통 설치에서는 PATH에 있으므로 낮음이다.
- 고치는 방향: 물러남 줄도 `"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"` 절대 경로로 쓴다(`system_powershell_exe`와 같은 규칙 한 곳).

### [낮음] 작업 스케줄러 소속 판정이 서버 시작마다 PowerShell CIM 전체 조회를 두 번, 동기로 돈다
- 파일: `crates/teamproxy-server/src/upgrade_watcher.rs:83` (`current_process_supervision`), 호출하는 곳 `crates/teamproxy-server/src/proxy.rs:1311`(async `start_proxy_server` 안의 블로킹 호출)·`upgrade_watcher.rs:435`
- 무엇이 틀렸나: 환경 표식이 없는 Windows 서버(옛 `.cmd` 서버, 터미널에서 직접 띄운 서버)는 시작할 때 `watcher_for_this_process`와 `start_proxy_server`에서 `Get-ScheduledTask`와 `Get-CimInstance Win32_Process` 전체 조회를 각각 한 번씩 돈다. 뒤의 호출은 tokio 작업 스레드를 막는다. 실패는 없지만 시작이 PowerShell 두 번만큼 늦어지고, 두 판정이 서로 다를 여지도 있다.
- 고치는 방향: `cmd_server`에서 한 번 판정해 넘기거나, 결과를 프로세스 안에 한 번만 저장(`OnceLock`)한다.

### [낮음] 순서 반대: 헬퍼가 도는 몇 초 안에 사용자가 `stop`하면 헬퍼의 `/Run`이 서버를 되살린다
- 파일: `crates/teamproxy-platform/src/windows_render.rs:775`
- 무엇이 틀렸나: 서버가 드레인 → 헬퍼 생성 → 종료하는 사이, 그리고 헬퍼가 `/Run`하기 전(최대 약 10초)에 `stop`이나 `uninstall` 없는 `stop`이 끼면 어떻게 되나. `stop`은 Ready 작업과 없는 서버를 보고 성공을 돌려주는데, 그 뒤 헬퍼가 `/Run`해서 서버가 다시 뜬다. 창이 좁아 낮음이다.
- 고치는 방향: 헬퍼가 `/Run` 직전에 작업이 Disabled나 Missing이 아닌지, 그리고 「멈춤 요청」 표식을 볼 수 있다면 그것도 확인한다. 아니면 보고서에 알려진 창으로 적는다.

### [낮음] 서비스 `ServiceConfig`를 만드는 규칙이 두 곳에 있다
- 파일: `crates/teamproxy-server/src/lifecycle.rs:316` (`SystemOps::hand_over_service_restart`)와 `crates/teamproxy-cli/src/commands.rs:5211`(install)
- 무엇이 틀렸나: env(`TEAMCLAUDE_CONFIG`·`TEAMCLAUDE_PROVIDER`), args(`service_program_args`), 로그 경로 구성이 거의 똑같이 두 번 적혀 있다. 지금은 같지만 install 쪽에 env가 하나 더 붙으면 전환 폴백(옛 `.cmd`를 해석하지 못할 때)만 그것을 빠뜨리게 된다. 폴백에서만 쓰이므로 낮음이다.
- 고치는 방향: `teamproxy_server::lifecycle`에 `service_config_for(pool, config_path, program)` 하나를 두고 두 곳이 그것을 부른다.

## 확인함 (지적 없음)

- **#17 멈춤 순서**: PID 수집 → `/End` → 살아남은 PID만 `taskkill /T /F` 순서다. `/End`가 실패했는데 작업이 Running이면 아무것도 죽이지 않고 오류를 낸다. 가짜 실행기 시험 4건과 변형 시험이 이를 고정한다. 호출자 `service_install`(쓰기 전에 멈춤)·`service_uninstall`·`stop_local_server_with`(`service_owns_server`일 때)·GUI `OsServices::stop`은 시그니처가 같다.
- **감독 루프 `.cmd`**: 처음에 `set "ERRORLEVEL="`로 상속된 같은 이름 변수를 지운다. `TEAMPROXY_SUPERVISED=1`이 있고, 0으로 끝나면 바로 다시, 0이 아니면 `TASK_RESTART_INTERVAL_SECS`(새 고정 숫자 아님)만큼 물러났다가 다시 띄운다. 로그 로테이션은 루프 안에 있다. 0으로 끝나는 길은 업그레이드 전환과 종료 신호뿐이다. 이미 떠 있는 서버(`cmd_server`의 Err → exit 1)나 인자 오류(exit 2)는 물러남을 탄다. Windows의 `terminate_verified_process`는 `taskkill /F`(0이 아닌 값)다. 그래서 바로 다시 뜨는 빠른 반복은 없다.
- **`restart` 계획**: 설치되고 켜진 작업은 `plan_restart`가 `Service`를 먼저 고른다. 그래서 `.server.json`이 `supervisor`가 되어도 `RestartPlan::Supervisor`(프로세스만 죽이고 60초 기다리기)로 새지 않는다. `crates/teamproxy-core/src/lifecycle.rs:244-247`.
- **호환**: `.server.json`·`/teamproxy/status`의 `supervision` 값 집합은 그대로다(`ScheduledService` → `"supervisor"`). macOS·Linux는 `detect_current_scheduled_service`가 `None`이고 기존 시험 기대값도 그대로다. `real_lifecycle_invocations_are_never_refused`에 새 `.cmd` 명령 줄(6개 풀)이 더해졌다.
- **CLAUDE.md**: `windows.rs` 줄과 `upgrade_watcher.rs` 줄만 바꿨고 동작과 맞다.

### 깔리는 순간의 운영 상태
- ① **이미 쌓인 상태**: 옛 2.0.40 프로세스가 떠 있는 기계에서는 그 프로세스가 옛 코드라 첫 업데이트에서도 계속 `pendingUpgrade`다. 고칠 수 없는 성질이고 보고 ④-2에 적혀 있다. 그 뒤로는 재시작이나 로그온으로 새 실행 파일이 옛 `.cmd` 아래에서 뜨면 `ScheduledService`로 판정되고, 다음 판에서 헬퍼가 넘긴다(실기 장면 3). 그런데 그 「재시작」 길 자체는 돌지 않았다 → 중간 지적. 헬퍼가 중간에 죽어 남은 `.{label}-server.cmd.next-<pid>`는 경계를 따지는 일치(`command_mentions_task_script`, 시험 `collect_task_tree_pids_orders_parents_before_children_and_excludes_caller`의 300번 줄)에 걸리지 않아 해가 없다.
- ② **두 번째 실행**: 전환된 뒤에는 `TEAMPROXY_SUPERVISED=1`이라 `ExitForSupervisor` 길만 탄다(실기 장면 2, 시험 `windows_scheduled_service_supervision_and_handover_plan` 1번). `upgrade_server_cmd`를 두 번 해도 같다(시험에서 멱등 단언).
- ③ **순서 반대**: 헬퍼가 도는 중의 `stop` → 낮음 지적. 물러남 중에 바이너리가 바뀌면 다음 바퀴에서 새 판이 뜨므로 문제없다.
- ④ **외부 동작 가정**: `schtasks /End`는 작업의 동작 프로세스(wscript)만 끝내고 cmd·서버 트리는 남긴다. 근거는 기존 코드 주석, 실기 장면 3(헬퍼가 자기 `/End` 뒤에도 살아남아 교체를 끝냄)과 장면 4(멈춘 뒤 0 프로세스). `Get-ScheduledTask`의 `State`는 영어 enum이라는 점과 CIM 출력 꼴은 자체 점검 §3에서 hyeongsu 실측과 대조했다.

```hc-findings
중간	crates/teamproxy-platform/src/windows.rs:301	service_restart(옛 .cmd 제자리 교체·Running 해제 대기)와 Running 작업 위 재설치가 Windows 실기에서 한 번도 돌지 않음 — 기존 기계의 주 전환 경로
낮음	crates/teamproxy-platform/src/windows_render.rs:706	분리 헬퍼가 실패를 아무 데도 남기지 않아 /Run·교체 실패 시 서버가 조용히 내려간 채 남음
낮음	crates/teamproxy-platform/src/windows_render.rs:113	감독 루프 물러남이 PATH의 맨 이름 powershell에 기댐 — 못 찾으면 실패하는 서버가 물러남 없이 계속 다시 뜸
낮음	crates/teamproxy-server/src/upgrade_watcher.rs:83	작업 소속 판정이 서버 시작마다 PowerShell CIM 전체 조회를 두 번, async 안에서 동기로 돔
낮음	crates/teamproxy-platform/src/windows_render.rs:775	헬퍼가 도는 몇 초 사이의 stop을 헬퍼의 /Run이 되살림(순서 반대 창)
낮음	crates/teamproxy-server/src/lifecycle.rs:316	서비스 ServiceConfig 구성 규칙이 install(commands.rs:5211)과 두 곳에 중복
```
