# 감사 atq3irv-563ht3 — tp-cli-help-no-action @ 55ec40c748276c99a1240a7ab84b925175d07c04

- 감사자 모델: Opus 5.5 (claude-opus-5-5), 읽기 전용. 원래 작업 트리는 읽기만 했고, 시험·재현은 버리는 사본(`$HC_LANE_READ_COPY`)과 `mktemp -d` 임시 복제본에서만 돌렸다.
- 범위: `git diff origin/main...55ec40c` — `crates/teamproxy-cli/src/commands.rs`(+222/−15), `crates/teamproxy-cli/tests/cli_integration.rs`(+95), `CLAUDE.md`(+1).
- 판정: **높음 0 · 중간 0 · 낮음 2**. 착지해도 된다.

## 원 지시문과 대조

| 지시문 항목 | 결과 |
|---|---|
| 1. 실패하는 시험부터 | 새 통합 시험 `lifecycle_help_and_unknown_arguments_never_touch_the_server`를 고치기 전 `commands.rs`(1abd0dd)로 돌리면 **실패함**을 확인했다(아래 재현 B). 단위 시험 2개 추가. |
| 2. 공용 자리 한 곳에서 | `dispatch`에서 하위 명령 분기 앞(설정 읽기 전)에 `command_help` 한 곳만 둔다. `cmd_cli`·`cmd_self_update`에 있던 각자의 `--help` 검사는 지웠다(공용 자리로 모음). `run`/`resume`은 `PASSTHROUGH_COMMANDS`라 손대지 않았고, `--` 뒤의 `--help`는 도움말로 읽지 않는다. |
| 3. 수명 명령의 모르는 인자 → 종료 2, 인자 이름 한 줄 | `check_command_args`가 server·stop·restart만 검사하고, `--json`이면 JSON `usage` 오류 한 줄을 낸다. 다른 명령은 목록만(공용 함수로 같이 고칠 수 없으니 범위 밖) — 지시문과 맞다. |
| 4. 기존 맨 위 도움말 줄 재사용 | `help_text`(옛 `print_help` 본문)에서 그 명령의 줄을 잘라 낸다(`help_entries`). 새 문구 체계 없음. `stop`·`restart` 줄에 실제로 받는 인자를 적었고, 빠져 있던 `add` 줄을 더했다. |
| 하드 제약 | 순수 Rust 파일 검사 0개. 새 OS 분기 없음. 시험은 임시 설정·`--port 0`·루프백만 쓰고 고정 sleep 없음(testkit `wait_child_or_kill`·`closed_port`). |

## 자체 점검(`tp-cli-help-no-action.precheck.md`) 사실 확인

- 「`dispatch` 호출자는 main.rs뿐」, 「`print_help` 호출자 1곳」: 맞다.
- 「수명 명령을 인자와 함께 띄우는 자리는 `ServerLaunch::server_args`(`--config`·`--port`·`--host`), `service_program_args`, GUI `backend.rs:4187`(`--config`)뿐」: 맞다. `git grep`과 옛 커밋(b9f7cb6 v2.0.0 데몬 자식·서비스, 76aba28 Windows 작업, a1fb588, 2bfb1f0)을 다시 봤는데 `server` 뒤에 붙는 인자는 `--config`·`--port`·`--host`뿐이다. 그래서 이미 깔린 launchd·systemd·schtasks 서비스는 새 판에서도 거부되지 않는다.
- 「고치기 전에는 시험이 먼저 실패」: 맞다(재현 B).
- 「고치기 전/뒤 손 실측」: 맞다(재현 A에서 같은 결과).
- 빠진 것: 원 지시문이 요구한 **하위 명령 분류표**가 자체 점검 파일에도, 완료 보고 줄(events.tsv)에도 없다 → 낮음 2.

## 재현·실행 결과

**A. 사고 재현(임시 HOME·임시 설정, 루프백, `--port 0` 데몬)**

```
== old (1abd0dd)
[TeamClaude] 백그라운드 서버가 시작되었습니다 (포트 40697, pid 2675131).
before: "pid": 2675131
$ teamclaude restart --help
[TeamClaude] 서버를 중지했습니다 (pid 2675131).
[TeamClaude] 백그라운드 서버가 시작되었습니다 (포트 3456, pid 2675180).
after: "pid": 2675180          ← 도움말 대신 실제로 재시작
== new (55ec40c)
before: "pid": 2675251
$ teamclaude restart --help
사용법:
  restart [--port N] [--host ADDR] [--json]    서버 재시작
도움말: teamclaude --help
exit=0
after: "pid": 2675251          ← 그대로
```

두 데몬은 모두 `stop`으로 그 pid만 멈췄고, 끝난 뒤 `pgrep`으로 남은 프로세스가 없음을 확인했다.

**B. 새 시험이 고치기 전 코드에서 실패하는지** (임시 복제본에서 `commands.rs`만 1abd0dd 판으로 바꿈)

```
lifecycle_help_and_unknown_arguments_never_touch_the_server ... panicked at cli_integration.rs:2330:
["server", "--help"] stderr: [teamclaude] 오류: Address already in use (os error 98)
  left: Some(1)  right: Some(0)
test result: FAILED. 0 passed; 1 failed
```

**C. 고친 판 시험**
- `cargo test -p teamproxy-cli --lib -- command_help_covers lifecycle_commands_refuse` → 2 passed
- `cargo test -p teamproxy-cli --test cli_integration -- lifecycle_help_and_unknown cli_rename_across_pools_remote_guard_and_help_listing` → 2 passed
- `cargo clippy -p teamproxy-cli --all-targets -- -D warnings` → 경고 없음
- 저장소 전체 검증은 감사 규칙대로 돌리지 않았다(레인이 1133 통과라고 보고함).

## 운영 장면 (깔리는 순간)

1. **이미 쌓여 있는 상태 — 확인함.** 이미 깔린 OS 서비스(launchd·systemd·schtasks)와 데몬 자식은 `server --config <경로>`(+`--port`·`--host`)로 뜬다. 모두 허용 목록 안이다(위 옛 커밋 대조, 단위 시험이 `server_args`·`service_program_args`를 그대로 넣어 봄). 이 기계 `~/.local/bin`·`~/.claude/docs`·`~/.claude/hooks`·`~/src/herdr-tools`에서 수명 명령에 다른 인자를 넘기는 호출도 찾아봤는데 없다. 문서 가운데 `docs/reference/upstream-README.md:873` `server --log-to`는 옛 원본(JS) 참고 문서라 이 바이너리와 상관없다.
2. **두 번째 실행 — 확인함.** 도움말 경로는 상태를 쓰지 않으니 몇 번을 돌려도 같다. 통합 시험이 6가지 도움말·5가지 모르는 인자 호출을 한 데몬에 잇달아 부르고 `.server.json`의 pid·포트가 그대로임을 본다.
3. **순서가 반대일 때 — 확인함.** `restart -- --help`(`--` 뒤)는 도움말이 아니다(단위 시험). 도움말 검사가 모르는 인자 검사보다 먼저라 `restart --bogus --help`도 도움말만 찍는다. 실제 `restart --json --port 0`은 여전히 새 pid로 재시작한다(통합 시험 끝부분).
4. **외부 서비스 가정 — 해당 없음.** 외부 서비스가 없다. 맨 위 도움말 꼴(두 칸 들여쓴 줄)은 같은 파일의 `help_text`에서 나오고 단위 시험이 명령 31개 모두를 덮는다.

## 지적

### 낮음 1 — `crates/teamproxy-cli/src/commands.rs:489` 도움말 줄이 없는 명령은 `--help`가 와도 그대로 실행된다(실패 시 열림)
- **무엇이 틀렸나:** `command_help`는 `help_entries`가 비면 `None`을 돌려준다. 그러면 `dispatch`는 그 명령을 `--help`가 붙은 채로 그대로 실행한다. 지금 분기된 명령은 모두 도움말 줄이 있어서(단위 시험이 31개 확인) 현재 결함은 없다. 하지만 나중에 새 명령을 넣으면서 `help_text`에 줄을 빠뜨리면, 이번 사고(`--help`가 실제 동작을 함)가 그대로 다시 열린다. 이 조건은 CLAUDE.md 한 줄과 손으로 적은 시험 목록에만 기대고 있다.
- **근거:** 코드 489줄 `(!entries.is_empty()).then(...)`. 알 수 없는 명령(`start`)을 거부되게 하려고 `None`을 쓴 것인데, 「알려진 명령이지만 도움말 줄이 없음」도 같은 길로 빠진다.
- **고치는 방향:** `dispatch` 분기표의 명령 목록을 상수 하나로 두고, 시험이 그 목록 전부에 도움말 줄이 있는지 확인하게 한다. 또는 알려진 명령이면 줄이 없을 때 맨 위 도움말 전체를 찍고 0으로 끝나게 한다(실패 시 닫힘).

### 낮음 2 — `-` 원 지시문이 요구한 하위 명령 분류표가 보고에 없다
- **무엇이 틀렸나:** 원 지시문의 「할 일 2」·「시험·보고」는 commands.rs 분기표의 명령마다 「상태 변경 → 도움말만 / 인자를 풀 CLI에 넘김」을 표로 보고에 적으라고 한다. 자체 점검 파일과 완료 보고 줄(`events.tsv` 16:50:03Z) 어디에도 표가 없다. 고치기 전/뒤 `restart --help` 출력은 자체 점검에 글로 있다.
- **고치는 방향:** 착지 보고에 표를 붙인다. 사실상 구분은 단위 시험 목록 그대로다: 도움말만 = server·stop·restart·login·add·import·reauth·api·status·accounts·remove·enable·disable·priority·rename·use·reload·subscription·env·byok·remote·statusline·install·uninstall·doctor·gui·gemini-mcp·self-update·cli / 풀 CLI로 넘김 = run·resume.

## 참고(지적 아님)
- `restart --json --help`는 JSON이 아니라 평문 도움말을 찍는다(종료 0). 지시문이 요구한 것이 아니고 GUI·스크립트도 `--help`를 보내지 않아서 지적하지 않았다.

```hc-findings
낮음	crates/teamproxy-cli/src/commands.rs:489	도움말 줄이 없는 명령은 --help에도 실행되는 실패 시 열림 경로(지금은 모든 명령에 줄이 있음)
낮음	-	원 지시문이 요구한 하위 명령 분류표가 자체 점검·완료 보고에 없음
```
