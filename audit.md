# 감사 atq3m5w-xy71z0 — tp-server-legacy-args @hyeongsu-wsl · 6add748ff81f77cc703be2b3b3cfccfdac7e7697 (1차, 읽기 전용)

- 감사자 모델·effort: claude-opus-5-5 · high(지시문 기본값과 같음)
- 범위: `git diff origin/main...6add748` — `CLAUDE.md`(1줄), `crates/teamproxy-cli/src/commands.rs`(+76/-?), `crates/teamproxy-cli/tests/cli_integration.rs`(+45). 기준 origin/main = 231bce4(v2.0.34), merge-base 같음.
- 판정: **높음 0 · 중간 0 · 낮음 1** — 착지해도 된다.

## 원 지시문 대조
| 지시 | 확인 |
|---|---|
| 1. 실패 시험 먼저: `check("server", &["--headless"])` Ok, 통합 `server --headless --port 0`(임시 설정) | `lifecycle_commands_refuse_arguments_they_do_not_take`에 `check("server",["--headless"])`·`check("restart",["--headless","--json"])` 추가. 통합 `server_and_restart_take_the_old_systemd_headless_argument`가 임시 설정·`--port 0`·`closed_port()`·`ServerGuard`·`wait_until_blocking`(HANG_GUARD) 사용 — 고정 sleep·바깥 네트워크·진짜 풀 서버 접근 없음 |
| 2. `server`·`restart`에 무동작 `--headless` + 주석 한 줄 | `commands.rs:524-528`. `cmd_server`·`cmd_restart`는 `ServerOverrides::from_args`(`--port`·`--host`만 이름으로 읽음)·`has_flag_before_double_dash("--daemon"/"--json")`만 보므로 `--headless`는 어디서도 읽히지 않음 → 무동작 확인 |
| 3. 실제 호출 목록 시험 하나 | `real_lifecycle_invocations_are_never_refused`(`commands.rs:6023~`) — 6풀 × (`ServerLaunch::server_args` 2꼴 + `service_program_args` + doctor `server --daemon`·`stop`) + 지휘 실측 바깥 꼴 넷(맥 감독 `<별칭> server`, systemd `teamclaude server --headless`·나머지 `server`, schtasks `teamproxy.exe claude|codex|agy server`, 맥북 에어 `teamproxy claude|cursor server --config`). `resolve_multicall`→`select_command`→`command_help`(None)→`check_command_args`(Ok)까지 실제 `dispatch` 순서대로 확인 |
| 4. 거절 정책 유지, 우회 문구 없음 | 오타 `--prot`·`--bogus`·`restart --daemon`·`stop --port` 거절 시험 그대로 통과. 거절 문구 변경 없음 |
| 5. 두 번째 덧대기면 보고 | 이번이 첫 옛 인자 수용 — 해당 없음 |
| 하드 제약 | 순수 Rust·OS 분기 없음·새 의존성 없음 |

## 돌린 것(작업 트리 무변경 — 사본 폴더 + `mktemp -d` 빌드 폴더)
- `cargo test -p teamproxy-cli --lib -- real_lifecycle_invocations_are_never_refused lifecycle_commands_refuse` → 2 passed.
- `cargo test -p teamproxy-cli --test cli_integration -- server_and_restart_take_the_old_systemd_headless_argument lifecycle_help_and_unknown` → 2 passed(1.38s).
- **고치기 전 실패 확인**: 6add748 트리를 `git archive`로 임시 폴더에 풀고 `lifecycle_args`의 `"--headless"` 두 개만 뺀 사본으로 같은 시험을 돌림 →
  - `lifecycle_commands_refuse_arguments_they_do_not_take` FAILED: `left: Err("알 수 없는 인자입니다: --headless")`
  - `real_lifecycle_invocations_are_never_refused` FAILED: 같은 글
  - `server_and_restart_take_the_old_systemd_headless_argument` FAILED: `server --headless exited Some(2) … stderr: [server] 알 수 없는 인자입니다: --headless — 도움말: teamclaude server --help` (운영 증상과 같은 문구)
- 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않음(레인 자체 점검에 종료 0·1135 통과 기록).
- 끝난 뒤 내가 띄운 서버·cargo 프로세스 없음 확인(`pgrep`).

## 자체 점검 파일 대조
`tp-server-legacy-args.precheck.md`의 이웃·운영 장면·검증 기록은 위 재현과 일치한다. 한 줄만 사실과 다르다 → 아래 지적 1.

## 지적

### 1. 낮음 — `crates/teamproxy-gui/src/backend.rs:4182` GUI 서비스 등록 명령줄이 목록 시험 밖에 따로 있음
- 무엇: GUI 「한 번에 설치/자동 시작」 경로가 OS 서비스(launchd·systemd·schtasks)를 등록할 때 `service_program_args`를 쓰지 않고 `vec![pool.as_provider_str(), "server", "--config", cfg]`를 손으로 다시 만든다(`backend.rs:4182-4190`). 자체 점검 표는 「GUI `backend.rs` … CLI를 부르지 않고 프로세스 안 lifecycle 함수 직접 호출 — 목록 대상 아님」이라 적었는데, 이 자리는 CLI(`<exe> <provider> server --config`)를 부르는 실제 호출 자리다. 원 지시문 3번이 GUI `backend.rs`를 콕 집어 「전부 찾아 목록 하나로」 묶으라 했다.
- 근거: 지금 꼴은 `service_program_args`와 글자까지 같아서 목록 시험이 사실상 덮고 있고, 회귀는 없다. 다만 GUI 쪽 사본이 바뀌면(인자 추가 등) 목록 시험은 그것을 모른다 — 이번 사고(바깥 호출 꼴과 거절 목록이 어긋남)와 같은 종류의 틈.
- 고치는 방향: GUI가 같은 함수를 쓰게 하거나(공용 함수를 core/platform으로 옮겨 CLI·GUI가 함께 부름), 최소한 목록 시험에 GUI 자리를 한 줄로 넣는다. 급하지 않음.

## 운영 장면(①~④)
- ① 깔리는 순간 쌓인 상태 — 확인함: hanulchoi·lucy는 2.0.33·자동 업데이트 꺼짐. 이 판을 깔면 단위 파일 그대로 `teamclaude server --headless`가 뜬다(통합 시험 재현). 2.0.33 서버의 업그레이드 넘김은 감독(systemd `INVOCATION_ID`) 아래서 종료 → systemd가 ExecStart 명령줄로 다시 띄우므로 그 명령줄이 받아지는 것이 곧 이 수정. 단, 2.0.34 시절 재시작 폭주로 단위가 `failed`(StartLimit)에 걸려 있으면 `systemctl --user reset-failed`가 필요할 수 있다 — 코드 밖 운영 일, 지적 아님.
- ② 두 번째 — 확인함: 통합 시험이 `server --headless` 뒤 `restart --json --headless`로 새 pid 교체·옛 전경 프로세스 스스로 종료까지 본다.
- ③ 순서 반대 — 해당 없음(병합기·1분 바퀴와 엮인 동작이 없는 순수 인자 검사).
- ④ 바깥 가정 — 근거: 바깥 명령줄 꼴은 지휘 실측(원 지시문)에 기댄다. 이 기계(hyeongsu-wsl)의 `hc machine ls`는 빈 목록이고 `~/.config/systemd/user/`에 teamclaude 단위가 없어 hanulchoi·lucy 단위의 ExecStart를 직접 읽지 못했다. 옛 업스트림 문서(`docs/reference/upstream-README.md:873`)에 `server --log-to …`가 있으나 지휘 실측 단위에는 없으므로 목록 제외가 맞다. 실측과 다른 옛 인자가 또 나오면 원 지시문 5번대로 정책(경고만 등) 결정을 사용자에게 올릴 일.

```hc-findings
낮음	crates/teamproxy-gui/src/backend.rs:4182	GUI 서비스 등록 명령줄이 service_program_args 대신 손으로 만든 사본이라 실제 호출 목록 시험 밖에 있음
```
