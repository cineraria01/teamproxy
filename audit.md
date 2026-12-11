# 감사 teamproxy-test-harness — 45936f71599f6257cfc99c5f53cbe780d023d646 (2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`). 읽기 사본(`/Users/cineraria/.hctmp.noindex/DYF7LX/rc`, HEAD 45936f7)에서 확인했다. 원래 작업 트리는 읽기만 했다.
- 범위: 1차 뒤 고침 `cb00757..45936f7`(파일 7개, +227/−55)을 자세히 보고, `origin/main...45936f7` 나머지는 1차 보고서 `audit-atpwb1f-kcjstr.md`에서 확인한 대로 짧게 다시 봤다.
- 판정: **높음 0 · 중간 0 · 낮음 4**

## 돌려 본 것 (별도 CARGO_TARGET_DIR, `env -u TEAMCLAUDE_SESSION_SUPERVISED`)
| 대상 | 결과 |
|---|---|
| `cargo test -p teamproxy-testkit` | lib 5 (`a_daemon_port_is_claimed_machine_wide` 포함) + timing_lint 3 (`an_inline_port_release_is_caught…` 포함) — 실패 0 |
| `cargo test -p teamproxy-server --lib lifecycle` | 27 passed (`lifecycle_port_zero_reports_the_port_the_child_recorded` 포함) — 실패 0 |
| `cargo test -p teamproxy-cli --lib` | 53 passed (`only_port_zero_lets_the_os_pick_named_and_config_ports_are_kept` 포함) — 실패 0 |
| `cargo test -p teamproxy-cli --test cli_integration` | 33 passed (`daemon_server_honours_port_override_and_reports_early_exit` 포함) — 실패 0 |
| `cargo check -p teamproxy-platform --tests --target x86_64-unknown-linux-gnu` | 통과(새 `kill_bin`과 그 시험이 리눅스에서 컴파일됨) |
| `cargo clippy -p teamproxy-testkit -p teamproxy-cli -p teamproxy-server --all-targets -D warnings` | 통과 |
| 남은 프로세스 | `pgrep -fl scratchpad/target`에 아무것도 없음 |

전체 `herdr-verify.sh`, GUI·core 시험은 이 환경 규칙대로 돌리지 않았다(이번 고침은 GUI·core를 건드리지 않았다).

## 자체 점검(precheck) 대조
- 「감사 atpwb1f-kcjstr 고침」 절에 적힌 내용은 확인한 범위에서 사실이다. `wait_ready`가 포트 0일 때 자식의 검증된 `.server.json` 포트로 판정하는 것, `launch_local_server`의 `report.port = ready?`, `ServerOverrides::any_port/listen_port`, `start_daemon_server_from`·`cmd_server`의 포트 0 분기, `daemon_port`의 OS 파일 잠금, 리눅스 `kill_bin`, lint `releases_port_inline`을 코드에서 확인했다. 새 시험이 모두 통과하는 것도 위 표에서 봤다.
- 「고치기 전 실패」: cb00757의 `wait_ready`(`git show`로 확인)는 `probe_local_server_with(ops, cfg, port)`의 `port_accepts_tcp(0)`이 늘 거짓이다. 그래서 새 lifecycle 시험은 옛 코드에서 반드시 `NotReady`로 끝난다. CLI 쪽도 옛 코드에서는 `--port 0`이 `effective_port()`를 거쳐 기본 포트 3456으로 읽혔다(cb00757 `start_daemon_server_from` → `local_server_port`). 자체 점검이 적은 실패 원인과 같다. 옛 코드를 다시 빌드해 돌리지는 않았고, 코드를 읽어 확인했다.
- 고치지 않은 낮음 3건(audit_cursor 400ms·grok `<5s`, installer 조건부 확인)은 까닭과 함께 적혀 있다. 지시문이 금지한 「기한만 늘리기」를 피하려는 판단이라 받아들일 만하다. 아래에 낮음으로 그대로 남긴다.

## 앞 지적 처리
| 1차 지적 | 처리 | 확인 |
|---|---|---|
| [중간] daemon `--port` 시험 3곳이 미리 고른 번호를 넘김 | 고침 | `daemon_server_honours_port_override…`와 `run_in_local_mode_turns_a_missing…`은 `--port 0`으로 바뀌었고, 부모가 자식이 기록한 포트를 보고하는지 단언한다(`포트 {state.port}`, restart `rj["port"] == new_state.port`). 「설정 포트로 연다」가 계약인 시험 2곳만 `daemon_port`를 남겼고, 기계 전체 파일 잠금으로 다른 시험 프로세스가 같은 번호를 고르지 못한다. 포트를 쥔 「다른 프로그램」 역할은 `ReservedPort`가 맡는다. 제품 동작은 포트 0일 때만 바뀌고, 이름을 준 포트는 매번 탐침해 예전과 같다(옛 `wait_ready`와 대조: 예전에도 `state.port == port`는 보지 않았다). |
| [낮음] lint가 이름으로만 잡음 | 일부 고침 | 한 줄에 이어 쓴 `bind(…:0)…local_addr()…port()`는 이름과 상관없이 잡는다. 여러 줄에 걸친 체인은 여전히 빠진다(아래 낮음 1) |
| [낮음] 짧은 실시간 기한(400ms·grok) | 안 고침(까닭 적힘) | 아래 낮음 2 |
| [낮음] installer 조건부 확인 | 안 고침(까닭 적힘) | 아래 낮음 3 |
| [낮음] 리눅스 `kill` PATH | 고침 | `/usr/bin/kill` → `/bin/kill` → `kill` 순서. `kill_is_found_without_path`가 확인하고, 리눅스 대상 check가 통과한다 |

## 지적

### [낮음 1] lint의 인라인 포트 해제 검사는 한 줄 안에서만 본다
- `crates/teamproxy-testkit/tests/timing_lint.rs:62` `releases_port_inline`: `bind(`, `:0`, `.local_addr()`, `.port()`가 모두 같은 줄에 있어야 잡는다. 줄을 나눈 체인(`TcpListener::bind("127.0.0.1:0")` 다음 줄에 `.unwrap()`, 그다음 줄에 `.local_addr()…port()`)은 그대로 통과한다. rustfmt 기본 `chain_width`(60)를 쓰면 이 꼴로 나뉜다. 이 저장소에는 rustfmt 설정이 없고 이 기계에 rustfmt도 없어 지금은 넓은 한 줄 꼴이지만, 언제든 나뉠 수 있다. 지금 HEAD에서 여러 줄 해제는 0건이다(lint가 통과하고, 1차에서 grep으로 확인).
- 고치는 방향(나중에): 문장 단위(`;`까지)로 이어 붙여 검사하거나, 영역 안의 `bind(…:0)` 결과가 `let` 바인딩 없이 `.port()`로 끝나는지 여러 줄로 본다.

### [낮음 2] 성공해야 하는 경로에 짧은 실시간 기한·상한이 남아 있다(1차에서 넘어온 것)
- `crates/teamproxy-server/tests/audit_cursor.rs:1004`(제품 idle 400ms), `crates/teamproxy-core/src/providers/grok.rs:676`(`waited < 5s`). 레인이 적은 까닭(제품 idle 타이머가 실시간이라 신호로 대신할 수 없고, 값만 늘리는 것은 지시문이 금지함)은 맞다. 기계가 멈칫하면 흔들릴 수 있는 남은 자리로만 적는다.

### [낮음 3] installer 시간 초과 시험이 손자 pid를 못 받으면 트리 종료 확인을 건너뛴다(1차에서 넘어온 것)
- `crates/teamproxy-platform/src/macos.rs:1934`, `linux.rs` 같은 시험. `timed_out` 단언은 늘 하지만, 「손자까지 죽였나」는 조건부다. 제대로 고치려면 제품 installer에 시작 신호가 있어야 해서 범위 밖이라는 까닭은 받아들인다.

### [낮음 4] `--port 0`일 때 준비 실패 오류가 「포트 0」을 보이고, `start_daemon_server` 문서 주석이 새 규칙을 빠뜨렸다
- `crates/teamproxy-server/src/lifecycle.rs:513`: 포트 0으로 띄운 daemon이 준비되지 않으면 `NotReady { port: 0, … }`가 「포트 0…」으로 나온다. 실제 열린 포트가 없을 수도 있으니 틀린 말은 아니지만, 「OS가 고르는 포트」라고 해야 덜 헷갈린다.
- `crates/teamproxy-cli/src/commands.rs:940-947` 주석은 「override면 그 override 포트에서 돌 때만 실행 중으로 친다」고 한다. 실제로는 `--port 0`이면 어느 포트에서 돌든 실행 중으로 친다(979줄 `!overrides.any_port()`). 동작은 시험(3단계 「`--port 0` again: any port will do」)이 덮으니 주석만 고치면 된다.

## 확인함 (지적 없음)
- 제품 변경 범위: 포트 0 경로에만 걸린다. `ServerOverrides::any_port()`는 `--port 0`이 명시됐을 때만 참이다. 설정 `proxy.port = 0`은 `load_config`가 기본 포트로 바꾸고, `listen_port`도 기본 포트를 돌려준다(`only_port_zero…` 시험이 확인). GUI는 포트 재정의 없이 lifecycle을 부르므로 동작이 같다. `wait_until_server_ready(_with)`는 `.map(drop)`이라 반환형이 그대로다. `launch_local_server`의 Service·Legacy 경로는 `plan_launch`가 override면 Daemon만 허락하므로(`OverrideNeedsDaemon`) 포트 0이 `PortOpen(0)` 대기로 빠지는 일이 없다.
- relay(remote client) 경로: `--port 0`이면 relay가 0으로 bind하고 `.server.json`에 `bound_port`를 적는다(commands.rs:793). 그래서 lifecycle의 `VerifiedServer` 판정이 그 포트를 찾는다. 풀 서버 경로는 `start_proxy_server`가 `config.proxy.port`(0)를 그대로 bind한 뒤 실제 포트를 기록한다(proxy.rs:1076-1080, 1131).
- 재시작: `restart --port 0`은 기록된 옛 포트로 옛 서버를 멈추고, 새 자식 pid로 거른 기록에서 새 포트를 받는다(시험의 `rj["port"] == new_state.port`, `stoppedPid != pid`).
- 순수 Rust·`.sh` 0개·OS 분기는 platform에만 있다는 규칙을 지켰다(`kill_bin`은 `linux.rs` 안에 있다). 새 외부 크레이트는 없다(`File::try_lock`은 표준 라이브러리). CLAUDE.md는 있는 5번 줄을 고쳤다.
- 운영 장면:
  ① 쌓인 상태: `daemon_port` 잠금 파일(`$TMPDIR/teamproxy-testkit-daemon-ports/<port>`)은 남아도 잠금은 프로세스가 끝나면 풀린다. 그래서 죽은 실행이 번호를 붙잡지 않는다. `--port 0` 시작 때 이 설정의 검증된 서버가 이미 있으면 그것을 실행 중으로 보고하고, 없으면 탐침하지 않는다. 확인함(코드 commands.rs:972-983, 시험 3단계).
  ② 두 번째 실행: 같은 기계에서 이 시험 묶음을 두 레인이 동시에 돌려도, 잠금 때문에 같은 `daemon_port`를 고르지 못한다(`a_daemon_port_is_claimed_machine_wide`). `--port 0` 시험은 번호를 미리 고르지 않으니 겹칠 일이 없다. 확인함.
  ③ 순서 반대: 해당 없음(병합기·레인 보고 순서와 무관한 시험·CLI 변경).
  ④ 외부 동작 가정: OS가 포트 0 bind에 실제 포트를 주는 것, `flock`/`LockFileEx`가 같은 프로세스 안에서도 다른 열린 파일이면 막는 것. 앞의 것은 이 기계에서 돌린 cli_integration 33/33으로, 뒤의 것은 testkit 시험으로 macOS에서 확인했다. 리눅스·Windows는 이 저장소 검증이 check까지라 실행 확인은 없다(문서화된 표준 동작이라 위험은 낮다).

```hc-findings
낮음	crates/teamproxy-testkit/tests/timing_lint.rs:62	인라인 포트 해제 lint가 한 줄 안에서만 봄(여러 줄 체인은 통과)
낮음	crates/teamproxy-server/tests/audit_cursor.rs:1004	성공 경로에 짧은 실시간 기한·상한이 남음(idle 400ms, grok <5s)
낮음	crates/teamproxy-platform/src/macos.rs:1934	installer 시간 초과 시험이 pid를 못 받으면 트리 종료 확인을 건너뜀
낮음	crates/teamproxy-cli/src/commands.rs:940	--port 0 준비 실패가 「포트 0」으로 보이고 start_daemon_server 주석이 새 규칙을 빠뜨림
```
