# 감사 atptaew-6iaa2s — teamproxy-cli-preflight-install @hyeongsu-wsl (2차)

- 대상 커밋: `cae0ffe3452c1d0746ee2b30fabf9dbb7f613934`
- 이번 고침 범위: `691705f..cae0ffe` — 10파일, +555/−117
- 1차 보고서: `audit-atpt9gp-d8iqd5.md`(높음 1·중간 3·낮음 15)
- 읽기 전용 감사다. 사본 `/home/ciner/.hctmp.noindex/2zpOaU/rc`와 `mktemp -d` 임시 사본에서 시험만 돌렸다. 코드 수정·커밋·push는 하지 않았다.
- 감사 모델·추론: Opus 5.5 high
- **판정: 높음 0 · 중간 0 · 낮음 12.** 앞 차수의 높음·중간 4건은 모두 고쳐졌고, 실측으로 확인했다. 착지를 막는 지적은 없다.

## 돌린 것 (실측)

- **바뀐 크레이트 시험**: `cargo test -p teamproxy-core -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui`를 돌렸고 실패는 0이다.

  | 묶음 | 통과 |
  |---|---|
  | core | 220 |
  | platform | 87 |
  | gui | 84 |
  | cli 단위 | 45 |
  | cli 통합 | 26 |
  | core_contracts | 14 |

  1차 때보다 core +4, platform +2, gui +3이다(이름만 바뀐 시험 1개 포함).
- **가짜 터미널 아래**: `script -qec "cargo test -p teamproxy-platform installer_"`로 설치기 시험 18개가 모두 통과했다. `tty` 출력은 `/dev/pts/7`이다. 실제 제어 터미널이 있는 상태에서도 `installer_runs_in_its_own_session_without_a_terminal`의 `tty=no`가 성립한다.
- **새 시험이 옛 코드에서 실패하는지** (`git archive HEAD` 임시 사본):
  - `linux.rs`만 `691705f` 판으로 되돌리면 → `installer_runs_in_its_own_session_without_a_terminal` **FAILED**: `the interpreter must lead a new session`, left 242181, right 242426.
  - `cli_tools.rs`의 `tokio::select!`를 옛 방식(다운로드를 그대로 기다림)으로 바꾸면 → `cancelling_during_a_stalled_download_returns_promptly_without_spawning` **FAILED**: `cancel returns promptly: 60.018s`.
  - 새 시험이 실제 결함을 잡는다.
- **clippy**: `cargo clippy` 4개 크레이트 `--all-targets -D warnings` 통과, 경고 0.
- **교차 check**: `cargo check -p teamproxy-platform -p teamproxy-core --target x86_64-pc-windows-msvc`와 `-p teamproxy-platform --target aarch64-apple-darwin`을 돌렸다(결과는 아래 「교차 check 결과」).
- **하드 제약**:
  - 금지 확장자 파일 0개.
  - 새 OS `#[cfg]`는 `platform/src/lib.rs` 시험 모듈의 `#[cfg(unix)]` 1개뿐이다. platform 크레이트 안이고, 1차에서 본 선례와 같다.
  - 새 의존성 없음.
- **실제 도구 읽기 조회**: `https://chatgpt.com/codex/install.sh`(45,052 B)의 `prompt_yes_no`(1036행)를 읽었다.
  - `( : </dev/tty )`가 실패하고 `[ -t 0 ]`도 거짓이면 `return 1`(아니오)로 넘어간다.
  - setsid로 제어 터미널이 없고 stdin이 null이면 두 질문(1086행 「Start Codex now?」, 1131행 충돌 설치 제거)은 멈추지 않고 「아니오」로 지나간다.
- **남은 프로세스**: 재현용 프로세스는 띄우지 않았다. 시험은 `timeout`으로 감쌌고, 끝난 뒤 `pgrep`으로 남은 것이 없음을 확인했다.

## 자체 점검(precheck) 대조

- 2차 절(「감사 atpt9gp-d8iqd5 고침」)에 적힌 고친 자리·시험 이름은 모두 실제로 있다. 예: `login_preflight_notices_a_missing_cli_and_blocks_only_logins_that_need_it`는 `commands.rs:4973`에 있다.
- 「변이(setsid 끔) 때 이 시험 실패」는 위에서 독립적으로 재현했다.
- 「`script -qec` 아래 설치기 시험 18개 통과」도 재현했다.
- 667 통과는 전체 검증 기준이라 다시 돌리지 않았다. 바뀐 크레이트 범위에서는 실패 0이다.
- 「고치지 않은 낮음(3·4·5·8·9·10·11·13·14·15)」은 사실이다. 아래 낮음 목록에 그대로 다시 올렸다.
- 빠진 것은 한 가지다. M2 고침의 유예 3초가 실행기의 최악 정리 시간보다 짧다는 점을 적지 않았다(낮음 A).

## 앞 차수 지적 고침 확인

| 1차 지적 | 결과 | 근거 |
|---|---|---|
| **H1** `/dev/tty` 질문에 SIGTTIN 정지 | **고쳐짐** | `linux.rs:762-790`, `macos.rs` 같은 자리. `process_group(0)` → `pre_exec`에서 `setsid()`. 아래 「H1 확인」 참고. |
| **M1** 다운로드 중·spawn 직전 취소 무시 | **고쳐짐** | `cli_tools.rs:875-908`. 아래 「M1 확인」 참고. |
| **M2** GUI 종료가 진행 중 설치를 취소하지 않음 | **고쳐짐** (유예 길이는 낮음 A) | `state.rs:697-722` `quit_app`. 아래 「M2 확인」 참고. |
| **M3** GUI Codex 건너뛰기가 `codex login`을 켬 | **고쳐짐** | `cli_tools.rs:189-213` `oauth_login_blocked_without_cli`. 아래 「M3 확인」 참고. |
| 낮음 1 Windows 주석·시험 | 주석 고쳐짐, 시험 0은 남음 | `lib.rs:1262-1267` 주석이 OS별 실제 동작과 맞다. |
| 낮음 2 Cursor `agent`가 먼저 잡힘 | **고쳐짐** | `cli_tools.rs:352-375`. 아래 「낮음 2 확인」 참고. |
| 낮음 6 문서 주석 순서 | **고쳐짐** | `anthropic.rs:32-39` |
| 낮음 7 로그 상한에서 마지막 줄 사라짐 | **고쳐짐** | `lib.rs` `InstallerLineSink::finish`. 아래 「낮음 7 확인」 참고. |
| 낮음 12 GUI 상태 잔재 | **고쳐짐** | 아래 「낮음 12 확인」 참고. |
| 낮음 14 빠진 시험 | 일부 | 세션 분리 시험은 들어왔다. CLI 실제 설치 이벤트 흐름과 `TEAMBUILD_CURSOR_BIN` 문구 시험은 아직 없다. |
| 낮음 3·4·5·8·9·10·11·13·15 | 그대로 | 레인이 「착지 뒤 별도 판단」으로 남겼다. 아래 목록에 다시 올린다. |

### H1 확인 (setsid)
- 새 세션이라 제어 터미널이 없다.
- pgid == pid라서 `kill(-pgid)` 정리 로직은 그대로 맞다.
- fork 직후의 자식은 그룹 리더가 아니므로 `setsid`가 EPERM으로 실패할 일이 없다.
- 실제 Codex 설치기에서 질문 두 곳이 「아니오」로 지나가는 것을 확인했다(위 읽기 조회).

### M1 확인 (다운로드 중 취소)
- `biased` select로 취소 감시를 다운로드보다 먼저 본다.
- `spawn_blocking` 안에서 spawn 직전에 한 번 더 확인한다.
- 결과 모양은 실행 중 취소와 같다(`cancelled`, `설치가 취소되었습니다`).
- `cli install all`은 같은 플래그를 공유하고, 루프 앞에서도 확인한다(`commands.rs:4899`). 취소 뒤 남은 CLI는 다운로드조차 하지 않는다.

### M2 확인 (GUI 종료)
- 종료 세 경로(트레이 없는 창 닫기·트레이 종료·`QuitApp`)가 모두 `quit_app`을 거친다.
- 모든 취소 플래그를 세운다. 진행 중 설치가 없으면 바로 `exit`한다.
- 설치가 있으면 창을 숨긴다. 그 뒤 마지막 `CliInstallFinished`(`state.rs:1802-1809`)나 3초 타이머 가운데 먼저 오는 쪽에서 `exit`한다.
- `quitting` 동안 새 설치는 거부한다(`start_cli_install`).
- GUI는 iced `tokio` 기능으로 돌아(`teamproxy-gui/Cargo.toml:16`), `tokio::time::sleep` 타이머가 동작한다.

### M3 확인 (Codex 로그인 판정)
- 판정 규칙이 core 한 곳(`oauth_login_blocked_without_cli`)으로 모였다. CLI `login_needs_binary`, GUI `login_preflight`, 모달 문구가 모두 이 함수를 쓴다.
- GUI Codex의 브라우저 로그인과 디바이스 코드(`--device-auth`)는 둘 다 `run_codex_cli_login`(`backend.rs:3921`)으로 `codex` 바이너리를 부른다. 그래서 둘 다 막는 것이 맞다.
- 가져오기 탭은 열려 있다(시험 `codex_browser_login_stays_blocked_without_its_cli_even_when_skipped`).

### 낮음 2 확인 (Cursor 이름 순서)
- 이름마다 「후보 → PATH」를 본 뒤 다음 이름으로 넘어간다.
- Windows 후보(`cursor-agent.{exe,cmd}`, `agent.{exe,cmd}`)도 `file_stem`으로 바르게 나뉜다.
- 이름이 하나뿐인 풀은 순서가 그대로다(시험 `a_candidate_matching_no_binary_name_belongs_to_the_canonical_name`).

### 낮음 7 확인 (로그 꼬리)
- 상한을 넘으면 생략 줄 1개와 꼬리 20줄을 끝에 넘긴다.
- `on_line`을 거치므로 호출부 마스킹이 그대로 적용된다.

### 낮음 12 확인 (GUI 상태 잔재)
- 새로고침으로 설치됨이 확인되면 옛 Failed·Succeeded를 지운다. 실행 중인 설치는 건드리지 않는다.
- 이 정리는 시작할 때와 수동 새로고침 때만 돈다. 설치 완료 직후 모달의 「설치 완료」 배지는 바로 지워지지 않는다(`external_cli_scan_task` 호출처가 `state.rs:557`·`1786` 두 곳뿐임을 확인).
- 실패 로그는 GUI 상한으로 자른다.
- 첫 탐지 전에는 설치 버튼이 꺼져 있다.

## 낮음

### A. GUI 종료 유예 3초가 실행기의 최악 정리 시간보다 짧다 — `crates/teamproxy-gui/src/state.rs:172`
- **무엇이 틀렸나**: `QUIT_INSTALL_GRACE` = 3초다. 취소 뒤 실행기가 쓸 수 있는 시간은 이보다 길다.
  - 취소 폴링 ≤50ms
  - `INSTALLER_KILL_GRACE` 2초(SIGTERM → SIGKILL, `lib.rs:1397`)
  - 남은 프로세스가 파이프를 쥐고 있으면 `INSTALLER_DRAIN_DEADLINE` 2초(`lib.rs:1394`)
  - 취소된 설치인데도 `detect_external_cli_in(…, true)`가 `--version` 조회를 한다(`cli_tools.rs:911`, 최대 2초 + 0.5초). 재설치(`--force`)처럼 이미 깔린 바이너리가 있을 때다.

  최악이면 약 6.5초가 걸린다. 그 경우 3초 타이머가 먼저 `iced::exit()`를 부르고, SIGTERM을 무시하는 자식은 SIGKILL 전에 정리 감시를 잃을 수 있다. 보통 설치기(SIGTERM에 바로 끝남)는 1초 안에 끝나서 실제로 걸릴 일은 드물다.
- **고치는 방향**:
  - 유예를 실행기 상수들의 합(2 + 2 + 여유)에 맞춘다.
  - 또는 취소된 결과에서는 재탐지의 `--version` 조회를 건너뛴다(`probe_version = !run.cancelled`).
  - 시험 `every_exit_path_cancels_running_installs_first`는 플래그만 확인한다. 마지막 `CliInstallFinished`가 exit 작업을 돌려주는지도 확인하면 좋다.

### B. 공용 주석이 「세션의 잔여 프로세스를 정리」한다고 하지만, 실제로는 프로세스 그룹만 정리한다 — `crates/teamproxy-platform/src/lib.rs:1264`
- 정리는 `kill(-pgid)`다. 설치기 안의 손자가 스스로 `setpgid`나 `setsid`를 하면 정리되지 않는다.
- 동작 문제는 아니다(drain 기한으로 멈추지는 않는다). 다만 주석이 실제보다 넓게 약속한다.
- 방향: 「프로세스 그룹」으로 고쳐 적는다.

### 1차에서 넘어온 낮음 (고치지 않음, 아직 있음)
- **1차 1** Windows 실행기 시험 0개, 정상 종료 뒤 잔여 자식 미정리 — `windows.rs:689`. 주석은 이제 실제 동작과 맞다.
- **1차 3** cursor 레인 실행 파일을 서버 시작 때만 정한다 — `cursor_lane.rs:1065`. 설치 뒤 서버를 다시 시작할 때까지 503이다.
- **1차 4** env 덮어쓰기가 없는 파일이나 경로 없는 이름일 때 안내·판정이 틀린다 — `cli_tools.rs:327`.
- **1차 5** `--version` 시간 초과 때 직계 자식만 죽인다 — `cli_tools.rs:490`.
- **1차 8** `cli-install-*` 임시 폴더 잔재를 치우는 장치가 없다. Windows ps1의 사용자 전용 ACL을 명시하지 않는다 — `windows.rs:673`.
- **1차 9** 설치 인터프리터를 사용자 쓰기 가능 PATH에서 먼저 찾는다 — `linux.rs:771`.
- **1차 10** `cli install` 중 SIGHUP을 삼키고, 두 번째 Ctrl-C도 무시한다 — `commands.rs:4783`. 다운로드 단계 취소는 M1로 고쳐졌다.
- **1차 11** `cli --json` 계약 빈틈 — `commands.rs:4873`.
- **1차 13** CLI와 GUI 사이에 프로세스 간 설치 잠금이 없다.
- **1차 14(남은 부분)** CLI 실제 설치 이벤트 흐름 시험과 `TEAMBUILD_CURSOR_BIN` 문구 시험이 없다 — `cli_integration.rs`.
- **1차 15** 시험용 loopback 우회로가 `pub` 운영 API에 남아 있다 — `cli_tools.rs:643`.

## 운영 상태 4가지 (이번 고침의 새 동작)

- ① **이미 쌓여 있는 상태에 처음 돌 때** — 확인함.
  - setsid·로그 꼬리·종료 유예는 남기는 상태 파일이 없다.
  - Cursor 공식 설치기는 `~/.local/bin`에 `agent`와 `cursor-agent`를 둘 다 링크한다(1차 실측). 그래서 이미 깔린 기계에서는 `cursor-agent`가 잡혀 실행 대상이 같다. 무관한 `agent`만 있던 기계는 이제 PATH의 진짜 `cursor-agent`를 고른다(시험 `cursor_agent_on_path_beats_a_generic_agent_candidate`).
  - 앱을 시작할 때의 탐지는 실행 중 설치가 없으니 옛 상태를 지워도 잃는 것이 없다.
- ② **두 번째로 돌 때** — 확인함.
  - GUI는 설치마다 새 취소 플래그를 만든다. 완료 때 `cli_install_cancel.remove`로 치운다.
  - CLI `all`은 플래그를 공유하는데, 취소 뒤 남은 CLI는 루프 앞 검사와 select의 biased 검사로 다운로드 없이 끝난다(시험 `an_install_cancelled_up_front_never_downloads_or_spawns`).
- ③ **순서가 반대일 때** — 고침 확인, 유예 길이만 낮음 A.
  - 취소가 다운로드 전·중에 오는 경우는 시험 두 개가 덮는다.
  - 다운로드 뒤·spawn 전에 오는 경우는 `spawn_blocking` 안의 검사가 막는다(코드 확인). 그 뒤에 오면 실행기의 첫 폴링이 막는다.
  - 설치가 끝난 직후 종료하면 `any_cli_install_running()`이 거짓이어서 바로 끝난다.
  - 종료 대기 중 설치 완료가 먼저 오면 바로 `exit`한다. 타이머가 먼저 오면 `exit`한다(낮음 A).
- ④ **외부 서비스 가정** — 확인함.
  - 실제 Codex install.sh를 오늘 받아 읽었다. 제어 터미널이 없고 stdin이 null이면 `prompt_yes_no`가 `return 1`로 지나간다(1036–1057행).
  - 제어 터미널이 없을 때 `/dev/tty` 열기가 바로 실패하는 것은, 실제 pty(`script -qec`) 아래에서 시험 `tty=no`로 확인했다(Linux).
  - macOS도 같은 POSIX 의미다(컴파일 확인, 실행은 하지 않음).

## 교차 check 결과
- clippy(4개 크레이트, `--all-targets -D warnings`): `Finished` 경고 0
- `cargo check -p teamproxy-platform -p teamproxy-core --target x86_64-pc-windows-msvc`: `Finished` 통과
- `cargo check -p teamproxy-platform --target aarch64-apple-darwin`: `Finished` 통과(macOS `setsid` 선언 컴파일 확인)
- 남은 cargo·rustc 프로세스 0(pgrep 확인)

```hc-findings
낮음	crates/teamproxy-gui/src/state.rs:172	GUI 종료 유예 3초가 실행기 최악 정리 시간(종료 유예 2초+배수 2초+취소 뒤 --version 조회)보다 짧음
낮음	crates/teamproxy-platform/src/lib.rs:1264	공용 주석이 세션 잔여 정리를 약속하지만 실제는 프로세스 그룹(kill -pgid)만 정리
낮음	crates/teamproxy-platform/src/windows.rs:689	Windows 설치 실행기 시험 0·정상 종료 뒤 잔여 자식 미정리(1차 1 잔여)
낮음	crates/teamproxy-server/src/cursor_lane.rs:1065	cursor 레인 실행 파일을 서버 시작 때만 정해 설치 뒤 재시작 전까지 503(1차 3)
낮음	crates/teamproxy-core/src/cli_tools.rs:327	env 덮어쓰기가 없는 파일·경로 없는 이름일 때 설치 안내·판정이 틀림(1차 4)
낮음	crates/teamproxy-core/src/cli_tools.rs:490	--version 조회 시간 초과 때 직계 자식만 죽여 손자가 남을 수 있음(1차 5)
낮음	crates/teamproxy-platform/src/windows.rs:673	cli-install 임시 폴더 잔재 정리 장치 없음·Windows ps1 사용자 전용 ACL 미명시(1차 8)
낮음	crates/teamproxy-platform/src/linux.rs:771	설치 인터프리터를 사용자 쓰기 가능 PATH에서 먼저 찾음(1차 9)
낮음	crates/teamproxy-cli/src/commands.rs:4783	cli install 중 SIGHUP을 삼키고 두 번째 Ctrl-C도 무시(1차 10)
낮음	crates/teamproxy-cli/src/commands.rs:4873	cli --json 계약 빈틈(사용법 오류 event 없음, all·gateway done 칸 부족)(1차 11)
낮음	-	CLI와 GUI 사이 프로세스 간 설치 잠금 없음(1차 13)
낮음	crates/teamproxy-core/src/cli_tools.rs:643	빠진 시험(CLI 실제 설치 이벤트·TEAMBUILD_CURSOR_BIN 문구)과 시험용 loopback 우회로 pub 노출(1차 14 잔여·15)
```
