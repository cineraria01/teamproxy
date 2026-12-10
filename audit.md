# 감사 atpt9gp-d8iqd5 — teamproxy-cli-preflight-install @hyeongsu-wsl

- 대상 커밋: `691705f8e8c4b24feb96fd591b11f54875785217` (origin/main...691705f, 23파일 +5073/−124)
- 1차 감사, 읽기 전용(사본 `/home/ciner/.hctmp.noindex/NU2vYD/rc`에서 시험만 돌림, 코드 수정·커밋 없음)
- 방식: 영역 3개(core cli_tools·providers·cursor_lane / platform 실행기 / cli·gui)를 감사 서브에이전트(Opus 5.5 high)가 나눠 읽고, 중간 이상 지적은 지휘가 코드·재현으로 직접 확인해 등급을 다시 매겼다.
- 판정: **높음 1 · 중간 3 · 낮음 15** — 높음 1건 때문에 착지 불가.

## 돌린 것 (실측)

- 바뀐 크레이트 시험: `cargo test -p teamproxy-core -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui` → core 216, platform 85, gui 81, cli 단위 45, cli 통합 26, core_contracts 14 모두 통과, 실패 0.
- `cargo test -p teamproxy-core cli_tools` → 24 통과(필수 시험 1·2항 해당).
- 새 시험이 옛 코드에서 실패하는지: `git archive origin/main`을 임시 폴더에 풀고 새 `cli_integration.rs`만 넣었다(`cli_tools` 의존 1곳은 env 이름 목록으로 바꿈). `cli_status_json_…`·`gateway_cli_install_…`·`doctor_suggests_cli_install_…`·`agy_login_without_the_binary_…` 4개가 **FAILED**(나머지 22 통과). 새 시험이 실제로 변경을 잡는다.
- 하드 제약: 금지 확장자 0개. 새 의존성 없음(Cargo 변경은 버전 2.0.20뿐). platform 밖 OS `#[cfg]` 추가 0. `platform/lib.rs` 운영 코드의 새 OS `#[cfg]`도 0(시험 모듈의 `#[cfg(unix)]`는 origin/main에 선례 있음).
- 실제 공식 설치 스크립트 5개를 읽기 조회로 받아 봄(3.4–45 KB) → 아래 H1 근거.
- 재현용으로 띄운 프로세스는 모두 끝냈다(pgrep 확인).

## 자체 점검(precheck) 대조

자체 점검의 시험 이름·숫자는 사실이다(658 통과 주장은 전체 검증 기준이라 재실행하지 않았고, 바뀐 크레이트 범위는 위처럼 0 실패). 빠진 것은 하나다. 「(바깥 가정) 실제 install.sh 본문 … 설치 후 남는 데몬 없음」은 확인했지만, **설치기가 `/dev/tty`로 질문하는지**는 보지 않았다. 실제 Codex 설치기는 마지막에 조건 없이 질문한다(H1).

## 높음

### H1. 터미널에서 설치하면 설치기가 `/dev/tty` 읽기에서 정지(SIGTTIN)해 15분 동안 멈춘 뒤 실패한다 — `crates/teamproxy-platform/src/linux.rs:773`, `macos.rs:767`
- **무엇이 틀렸나**: 설치기를 `process_group(0)`(setpgid)으로 띄운다. 새 프로세스 그룹이지만 **같은 세션이라 제어 터미널을 그대로 가진다**. stdin을 null로 막아도 `/dev/tty` 열기는 막지 못한다. 백그라운드 그룹이 tty를 읽으면 커널이 SIGTTIN으로 정지시킨다.
  - 이 경우는 `teamproxy codex cli install`을 터미널에서 실행할 때, 그리고 터미널에서 띄운 GUI의 원클릭 설치에서 생긴다.
- **근거(실제 동작)**:
  - 실제 `https://chatgpt.com/codex/install.sh`는 마지막 줄(1514행)에서 `maybe_launch_codex_now`를 조건 없이 부른다. `prompt_yes_no`는 `( : </dev/tty )`가 되면 `printf … >/dev/tty; read -r answer </dev/tty`를 한다. `CODEX_NON_INTERACTIVE`일 때만 건너뛰는데, 저장소는 이 값을 어디서도 넘기지 않는다(`git grep NON_INTERACTIVE` 0건).
  - 다른 질문인 `handle_conflicting_install`(npm·brew Codex가 있으면 「Uninstall … now?」)도 같은 길이다.
  - 재현: `script -qec`로 가짜 tty를 만들고 같은 bash 조각을 띄웠다.
    - `process_group=0` → 질문이 tty에 찍힌 뒤 2초 뒤 상태 **`T`(정지)**, 출력 없음.
    - `start_new_session`(setsid) → 바로 `no-tty`로 끝남.
  - 결과: 바이너리는 이미 깔렸는데 설치기가 정지 상태로 `DEFAULT_INSTALL_TIMEOUT`(15분)까지 남는다. 그 뒤 「설치 시간이 초과되었습니다」로 실패하고 CLI는 종료 코드 1을 낸다. 정지된 프로세스에는 SIGTERM이 보류돼, 취소해도 2초 유예 뒤 SIGKILL에서야 풀린다. 지시문의 「비대화형 설치 실행기」가 깨진다.
- **고치는 방향**: Unix 실행기를 `setsid`로 띄운다. `pre_exec`에서 `setsid()`를 부르고, 기존 `extern "C" kill`과 같은 꼴로 선언한다. 지시문도 setsid를 허용한다. 그러면 제어 터미널이 없어 `/dev/tty` 열기가 ENXIO로 바로 실패하고 설치기는 질문을 건너뛴다.
  - pgid는 여전히 pid와 같아 `kill(-pid)` 정리 로직은 그대로다.
  - 시험: 설치 스크립트가 자기 세션 ID(`ps -o sid= -p $$` 또는 `/proc/self/stat` 6번째 칸)를 찍게 해, 그 값이 자기 pid와 같은지 확인한다. tty가 없는 CI에서도 의미가 있다.
  - 설치기마다 env(`CODEX_NON_INTERACTIVE`)를 덧대는 방식은 땜질이라 권하지 않는다.

## 중간

### M1. 다운로드 중·실행 직전의 취소를 보지 않아, 취소한 뒤에도 공식 설치기가 실제로 떠서 실행된다 — `crates/teamproxy-core/src/cli_tools.rs:834`, `crates/teamproxy-platform/src/lib.rs:1324-1340`
- **무엇이 틀렸나**: `install_external_cli_with`는 `download_installer_script_inner`(연결 15초 + 전체 120초)를 `cancel` 없이 기다린다. 실행기는 자식을 spawn한 **뒤** 첫 폴링(≤50ms)에서야 `cancel`을 본다.
  - GUI에서 다운로드 중 [취소], 또는 CLI에서 다운로드 중 Ctrl-C를 누르면, 최대 135초 아무 일도 없다가 다운로드가 끝난 뒤 설치기가 spawn되고 그때 죽는다.
  - CLI는 「설치를 취소합니다…」만 찍고 계속 기다린다(`commands.rs:4796`).
- **근거**: 코드 확인. 지시문 「진행 중 cancel 플래그 설정 시 자식 프로세스가 즉시 종료」에서 다운로드 단계는 빠져 있다. 시험은 실행 중 취소만 덮는다.
- **고치는 방향**:
  - 다운로드를 `tokio::select!`로 취소 폴링과 경쟁시킨다.
  - 다운로드 뒤와 `run_installer_script_with` spawn 직전에 `cancel`을 확인해 바로 `cancelled` 결과를 돌려준다.
  - 시험: 「cancel=true로 호출 → 자식 0, 임시 폴더 0, 다운로드 서버 요청 0 또는 즉시 끊김」.

### M2. GUI 종료 경로가 진행 중 설치를 취소하지 않는다 — `crates/teamproxy-gui/src/state.rs:1056`(창 닫기·트레이 없음), `:1084`(트레이 종료), `:1086`(`QuitApp`)
- **무엇이 틀렸나**: 세 경로 모두 `iced::exit()`만 부르고 `cli_install_cancel`의 플래그를 세우지 않는다. 설치기는 `spawn_blocking` 안에서 돌고 자식은 별도 프로세스 그룹이다. 그래서 다음 중 하나가 된다.
  - (a) 런타임 정리가 blocking 작업을 기다리면, 창이 사라진 뒤에도 프로세스가 설치가 끝날 때까지 남는다(H1 상태라면 15분). 그동안 단일 인스턴스 잠금 때문에 다시 실행이 보조 실행으로 끝난다.
  - (b) 기다리지 않으면 설치 스크립트가 감시 없이 고아로 남고 `cli-install-*` 임시 폴더도 지워지지 않는다.
- **근거**: 코드 확인(`grep cli_install_cancel` — 종료 경로에서 쓰는 곳 0).
- **고치는 방향**: 종료 세 경로에서 `exit` 전에 모든 `cli_install_cancel` 플래그를 `true`로 세운다(실행기가 SIGTERM → 2초 → SIGKILL과 임시 폴더 삭제를 한다). 짧게 기다린 뒤 끝낸다. 상태 전이 단위 시험을 넣는다.

### M3. GUI에서 Codex CLI가 없을 때 「건너뛰기」로 브라우저 로그인을 켜 주지만, 그 로그인은 `codex login` 실행이라 OS 오류 원문으로 실패한다 — `crates/teamproxy-gui/src/state.rs:231-243`, `views/modals.rs:265·289`, `backend.rs:3932·3951`
- **무엇이 틀렸나**: GUI `login_preflight`는 Codex를 `Recommended { can_skip: true }`로 본다. 건너뛰면 경고 문구가 사라지고 브라우저 로그인 버튼이 켜진다. 누르면 `Command::new(resolve_codex_cli_bin())`가 `Codex CLI 실행 실패(codex): No such file or directory`를 그대로 띄운다.
  - 같은 상황에서 CLI(`commands.rs:1583` `login_needs_binary`)는 Codex를 `Blocked`로 막고 설치 명령을 안내한다. 두 쪽 판정이 어긋난다. 지시문 「Codex 로컬 CLI 로그인 방식은 미설치 시 안내」도 건너뛴 뒤에는 지켜지지 않는다.
- **고치는 방향**: 판정 규칙을 한 곳(core, 또는 CLI의 `login_needs_binary`와 같은 공용 함수)으로 모은다. Codex는 브라우저/CLI 로그인 탭만 막고 토큰 가져오기 탭은 둔다. 시험: Codex 미설치 + 건너뛰기에서도 브라우저 로그인이 비활성 또는 안내인지 확인한다.

## 낮음

1. **Windows 실행기와 공용 주석 불일치·시험 0** — `windows.rs:714-731`, `lib.rs:1333`. Windows는 리더가 끝나면 남은 자식을 정리하지 않는데 공용 주석은 「leftover … swept」라고 한다. taskkill이 실패하면 리더만 죽는다. BOM·인자·인터프리터 선택 시험이 없다. 방향: 주석 정정, 또는 Job Object(`KILL_ON_JOB_CLOSE`), 그리고 `windows.rs` 안 단위 시험.
2. **Cursor 범용 이름 `agent`가 진짜 `cursor-agent`보다 앞섬** — `cli_tools.rs:326-337`, `linux.rs:735`(macOS·Windows 같음). 순서가 후보 `[~/.local/bin/cursor-agent, ~/.local/bin/agent]` → PATH `cursor-agent` → PATH `agent`라서, `~/.local/bin/agent`가 `/usr/local/bin/cursor-agent`보다 먼저 잡힌다. 무관한 `agent`만 있어도 「설치됨」이 되고 GUI 시작 때 `--version`이 실행된다. 방향: 모든 위치에서 `cursor-agent`를 먼저 본 뒤 `agent`를 본다.
3. **서버가 떠 있는 중 설치하면 cursor 레인은 재시작 전까지 503** — `crates/teamproxy-server/src/cursor_lane.rs:1063`. 실행 파일 경로를 서버 시작 때 한 번만 정한다(원래 동작이지만 새 기능 때문에 드러남). 방향: `Resolved`면 실행할 때 다시 찾는다(파일 존재 확인만이라 비용 없음).
4. **env 덮어쓰기가 없는 파일이나 경로 없는 이름일 때 안내·판정이 틀림** — `cli_tools.rs:312-317`, `commands.rs:1358·1387·1569-1616`, doctor·대시보드 배너.
   - 안내는 「cli install로 설치」인데, 설치해도 탐지가 그 env 경로를 보므로 `cli install`이 「…찾지 못했습니다」로 종료 1을 낸다.
   - `TEAMCODEX_CODEX_BIN=codex-beta`(경로 없는 이름)는 예전에는 PATH로 풀려 `codex login`이 됐는데, 이제 프리플라이트가 Blocked로 막는다.
   - `TEAMCLAUDE_CLAUDE_BIN`은 이번에 처음 읽기 시작해, Node 시절 옛 값이 남은 기계에서는 PATH의 정상 claude 대신 그 값이 이긴다.
   - 방향: `active_env_override`로 「<변수>가 가리키는 <경로>가 없습니다」를 공통으로 내고, 구분자 없는 값은 PATH에서 찾는다.
5. **`--version` 조회가 시간 초과 때 직계 자식만 죽임** — `cli_tools.rs:452-510`. `.cmd` 심·sh 래퍼의 손자가 남을 수 있다. 방향: platform의 트리 정리 실행기를 같이 쓴다.
6. **`resolve_claude_bin` 문서 주석이 기존 주석 사이에 끼어듦** — `providers/anthropic.rs:32-38`. `model_quota_label`의 문서 첫 줄이 새 함수에 붙었다.
7. **로그 총량 상한에 닿으면 마지막 줄(실패 원인)이 사라짐** — `platform/src/lib.rs:1473`. 방향: 꼬리 N줄 버퍼.
8. **임시 폴더 잔재·Windows ps1 권한** — SIGKILL·정전 뒤 `cli-install-*`를 치우는 장치가 없다(기존 `codex-login-*` 선례와 같다). Windows ps1은 「현재 사용자 전용 ACL」을 명시하지 않고 부모 폴더 상속에 기댄다(`windows.rs:673`).
9. **인터프리터 탐색이 사용자 쓰기 가능 폴더를 먼저 봄** — `linux.rs:763`, `windows.rs:701`. `~/.local/bin`을 앞에 붙인 PATH에서 `bash`·`powershell`을 찾는다. 방향: 시스템 경로를 먼저 본다.
10. **`cli install` 신호 처리** — `commands.rs:4796`. SIGHUP을 Reload로 받아 삼켜, 터미널을 닫아도 설치가 취소되지 않는다. 두 번째 Ctrl-C도 무시된다(다운로드 단계는 M1).
11. **`--json` 계약 빈틈** — `cli` 사용법 오류는 `"event"` 없는 `emit_json_err` 꼴이다. `all`과 gateway의 `done`에는 `installed`·`path`·`version`이 없다.
12. **GUI 상태 잔재** — `views/install.rs:248·325`, `state.rs:834`.
    - 실패 뒤 수동 설치하고 새로고침해도 옛 오류와 로그가 남는다.
    - 첫 탐지(설치된 CLI마다 `--version` 최대 2초, 차례로) 전에는 「원클릭 설치」가 켜져 있다.
    - `Succeeded` 배지가 세션 내내 남는다.
    - 실패 로그는 core 상한 400줄 그대로 들어가 GUI 상한 200과 다르다.
13. **프로세스 사이 설치 잠금 없음** — CLI와 GUI가 같은 CLI를 동시에 설치하면 두 공식 설치기가 같은 `~/.local/bin`에 겹쳐 쓴다(같은 프로세스 안의 중복만 막힘).
14. **빠진 시험**
    - CLI 수준 실제 설치 경로(start → log → done 이벤트, 실패 종료 1). 지금은 이미 설치된 경우와 gateway뿐이다.
    - `TEAMBUILD_CURSOR_BIN`일 때 `cursor_cli_not_found_message` 문구.
    - H1의 세션 분리 시험.
15. **시험 우회로가 공개 API** — `InstallerSource::Custom { allow_loopback_http }`와 `validate_installer_url(…, true)`가 `pub`이다. env 경로가 없고 운영 호출자도 0이라 지시문 위반은 아니다. `#[doc(hidden)]`이나 `cfg(test)`·기능 플래그로 좁히기를 권한다.

## 확인함 (문제 없음, 근거)

- **URL 검증**(`cli_tools.rs:607-643`):
  - https 강제, 포트 생략·443만, userinfo 거부.
  - 호스트는 대소문자 무시 정확 일치(`evilclaude.ai`, `claude.ai.evil.com`, 끝 점, IP 모두 거부). IDN은 퓨니코드로 불일치.
  - 리다이렉트 hop마다 접속 전에 검사하고(최대 5회), 최종 URL도 다시 검사한다.
  - 2 MiB는 Content-Length와 스트리밍 누적 둘 다로 막고(압축 해제 뒤 바이트 기준), 빈 본문·NUL·잘못된 UTF-8을 거부한다.
  - 운영 코드에 URL 덮어쓰기 env 0.
- **비밀 마스킹**: 로그 콜백, 결과 logs, 오류, path_hint, 버전 줄이 모두 `redact_log_line`을 거친다(core 시험 `e2e_install_…`, gui `install_failures_keep_secrets_masked…`).
- **실행기 정리**: 그룹 kill(`kill(-pgid)`, pgid ≤ 1 차단), SIGTERM → 2초 → SIGKILL, 모든 탈출 경로(`?`·패닉·취소·시간 초과)에서 트리 정리 뒤 임시 폴더를 지운다. 0700 폴더·스크립트, stdin null, `NO_COLOR`·`TERM=dumb`, `TEAMCLAUDE_*` 제거.
- **기존 탐색 보존**: agy·codex·grok의 env 우선, 후보 순서(뒤에만 추가), cursor 옛 env, `resolve_binary_in_path` 위임은 3-OS 같다.
- **CLI**:
  - `cli` 하위명령은 origin/main에서 「알 수 없는 명령」이어서 충돌이 없다.
  - 별칭·접두·`build`·`all`, gateway 종료 0, 「이미 설치됨」 종료 0, `--force`, `--help` 모두 맞다.
  - 로그인 안내는 stderr로 나가 `--json`을 오염시키지 않는다.
  - Agy 커스텀 OAuth 예외가 있고, import 경로는 막지 않는다.
- **doctor**: tailscale 분기를 유지하고, 없는 CLI마다 `teamproxy cli install <pool>`을 안내한다.
- **GUI**:
  - 2초 폴링에 CLI 탐지가 없다.
  - 시작·설치 완료·새로고침 때만 `spawn_blocking`으로 탐지하고, 세대 번호로 늦게 온 탐지를 버린다.
  - 풀별 중복 설치를 막고 취소 플래그가 있다. 400ms 로그 틱은 설치 중에만 돈다.
  - Agy는 설치 전 차단되고 설치 즉시 풀린다. 배너는 Gateway·설치됨·탐지 전이면 그리지 않는다.
- **시험 격리**: 통합 시험이 HOME·USERPROFILE·LOCALAPPDATA·GROK_HOME·PATH를 임시로 돌리고 카탈로그 env를 지운다. 실제 공식 URL로 나가는 시험은 0이다.
- **지시문 범위 밖 파일**: `gui/main.rs`(설치 중 로그 구독)와 `server/cursor_lane.rs`(새 env 이름 안내)는 연동에 필요한 최소 변경이고 자체 점검에 적혀 있다.

## 운영 상태 4가지

- ① **쌓여 있는 상태에 처음 돌 때**:
  - 이미 설치된 CLI → 「이미 설치됨」 종료 0(시험 `cli_status_json_…`) — 확인함.
  - 옛 env 값이 남은 기계 → 낮음 4.
  - 서버가 이미 떠 있음 → 낮음 3.
  - 옛 임시 폴더 → 낮음 8(실행마다 새 128비트 이름이라 충돌은 없음).
- ② **두 번째로 돌 때**:
  - 같은 프로세스 안 중복은 막힘(gui 시험 `a_running_install_is_never_started_twice…`).
  - CLI와 GUI 동시 실행 → 낮음 13.
  - 재설치 `--force`는 설치 경로를 그대로 탄다.
  - 기존 conflict 설치(npm·brew codex)가 있으면 설치기가 질문 → H1.
- ③ **순서가 반대일 때**:
  - 늦게 온 탐지는 세대 번호로 버림(시험 `an_older_detection_pass_never_hides…`) — 확인함.
  - 다운로드 중 취소 → M1.
  - 설치 중 앱 종료 → M2.
- ④ **외부 서비스 가정**: 시험 대역(가짜 install.sh)은 비대화형이지만 실제 Codex 설치기는 `/dev/tty`로 질문한다. 대역이 실제 도구의 이 동작을 흉내 내지 않아 시험이 못 잡았다 → H1. 허용 호스트 목록은 레인의 `curl -L` 실측(최종 호스트 `downloads.claude.ai`·`releases.openai.com`)과 일치한다 — 확인함(근거: 자체 점검 기록과 오늘 받은 5개 스크립트 크기 3.4–45 KB).

```hc-findings
높음	crates/teamproxy-platform/src/linux.rs:773	설치기를 process_group(0)으로 띄워 터미널에서 /dev/tty 질문(Codex)에 SIGTTIN 정지 — 15분 멈춘 뒤 실패, setsid로 세션 분리 필요
중간	crates/teamproxy-core/src/cli_tools.rs:834	다운로드 중·spawn 직전 취소를 보지 않아 취소 뒤에도 공식 설치기가 실제로 실행됨
중간	crates/teamproxy-gui/src/state.rs:1086	GUI 종료(QuitApp·트레이 종료·창 닫기) 때 진행 중 설치 취소 플래그를 세우지 않음 — 고아 설치기·임시 폴더·잔류 프로세스
중간	crates/teamproxy-gui/src/state.rs:231	GUI Codex 미설치 건너뛰기가 codex login이 필요한 브라우저 로그인을 켜 OS 오류 원문으로 실패 — CLI Blocked 판정과 불일치
낮음	crates/teamproxy-platform/src/windows.rs:714	Windows 실행기는 정상 종료 뒤 잔여 자식 미정리(공용 주석과 불일치)·Windows 실행기 시험 0
낮음	crates/teamproxy-core/src/cli_tools.rs:326	Cursor 범용 이름 agent(~/.local/bin/agent)가 PATH의 진짜 cursor-agent보다 먼저 잡힘
낮음	crates/teamproxy-server/src/cursor_lane.rs:1063	cursor 레인 실행 파일을 서버 시작 때만 정해 설치 뒤 재시작 전까지 503
낮음	crates/teamproxy-core/src/cli_tools.rs:312	env 덮어쓰기가 없는 파일·경로 없는 이름일 때 설치 안내가 틀리고 codex login이 새로 막힘
낮음	crates/teamproxy-core/src/cli_tools.rs:452	--version 조회 시간 초과 때 직계 자식만 죽여 손자 프로세스가 남을 수 있음
낮음	crates/teamproxy-core/src/providers/anthropic.rs:32	resolve_claude_bin 문서 주석이 model_quota_label 주석 사이에 끼어듦
낮음	crates/teamproxy-platform/src/lib.rs:1473	설치 로그 총량 상한에 닿으면 마지막 실패 원인 줄이 버려짐
낮음	crates/teamproxy-platform/src/windows.rs:673	cli-install 임시 폴더 잔재 정리 장치 없음·Windows ps1 사용자 전용 ACL 미명시
낮음	crates/teamproxy-platform/src/linux.rs:763	설치 인터프리터를 ~/.local/bin 등 사용자 쓰기 가능 경로에서 먼저 찾음
낮음	crates/teamproxy-cli/src/commands.rs:4796	cli install 중 SIGHUP을 Reload로 삼켜 터미널을 닫아도 취소되지 않음
낮음	crates/teamproxy-cli/src/commands.rs:4885	cli --json 계약 빈틈(사용법 오류에 event 없음, all·gateway done에 installed·path·version 없음)
낮음	crates/teamproxy-gui/src/views/install.rs:325	GUI 설치 상태 잔재(옛 실패 표시·첫 탐지 전 설치 버튼·Succeeded 배지 지속·로그 상한 400/200 불일치)
낮음	-	CLI와 GUI 사이 프로세스 간 설치 잠금 없음 — 같은 CLI 동시 설치 시 겹쳐 씀
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1698	빠진 시험(CLI 실제 설치 이벤트 흐름·TEAMBUILD_CURSOR_BIN 문구·세션 분리)
낮음	crates/teamproxy-core/src/cli_tools.rs:755	시험용 loopback 우회로(InstallerSource::Custom·allow_loopback)가 pub 운영 API에 노출
```
