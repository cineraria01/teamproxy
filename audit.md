# 감사 teamproxy-test-harness — cb0075740a1af8ab3b183313dc66be34a049daf1 (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`), 읽기 전용 사본에서 확인했고 작업 트리는 바꾸지 않았다.
- 범위: `origin/main...cb00757`, 커밋 3개(6706405 실패 재현 · e290a89 testkit · cb00757 전체 적용), 파일 35개, +1297/−944.
- 판정: **높음 0 · 중간 1 · 낮음 4**

## 돌려 본 것 (이 기계, 별도 CARGO_TARGET_DIR, `env -u TEAMCLAUDE_SESSION_SUPERVISED`)
| 대상 | 결과 |
|---|---|
| HEAD `cargo test -p teamproxy-testkit -p teamproxy-server --lib --tests` | server lib 118 · tests 10/6/38/55 · testkit 4 + timing_lint 2 — 실패 0 |
| HEAD `cargo test -p teamproxy-core -p teamproxy-cli -p teamproxy-platform` | core 298 + core_contracts 14 · cli lib 52 + cli_integration 33 · platform 100 — 실패 0 |
| 고치기 전 6706405(`git archive` 사본)에서 재현 시험 2개 | 둘 다 FAILED: `Elapsed(())`(auto_update_task.rs:611), `NotReady { port: 51274, waited: 900ms }`(lifecycle.rs:1581) — 자체 점검 내용과 같음 |
| 남은 프로세스 | 감사 뒤 `pgrep`으로 확인했고 남은 것 없음 |

GUI 크레이트 시험과 전체 `herdr-verify.sh`는 이 환경 규칙대로 돌리지 않았다.

## 자체 점검(precheck) 대조
- 파일이 있고, 적힌 내용은 확인한 범위에서 사실이다. 4·5번 재현 시험이 고치기 전에 실패하는 것, `modify_prefs_at`·`modify_gui_preferences_at`의 기한이 그대로 10초인 것, testkit 밖에 포트 도우미가 0건인 것을 확인했다.
- 자체 점검이 스스로 적은 남은 위험(daemon `--port` 시험 3곳, 2회차 검증 실패)이 아래 중간 지적 1이다. 숨기지 않고 보고한 점은 맞다.

## 지적

### [중간] daemon `--port` 시험 3곳이 아직 「번호를 미리 고르고 놓아 다른 프로세스에 넘기는」 방식이다. 레인 자신의 검증에서 실제로 1회 실패했다
- 자리: `crates/teamproxy-cli/tests/cli_integration.rs:1283`(`daemon_server_honours_port_override_and_reports_early_exit`), `:1354`(`local_server_config`), `:2157`(`run_in_local_mode_turns_a_missing_pool_cli…`). 도우미는 `crates/teamproxy-testkit/src/lib.rs:178` `daemon_port()`.
- 무엇이 틀렸나: 원 지시문 「할 일 4」는 1번 표의 **모든 곳**을 「서버가 0으로 열고 실제 포트를 넘겨받기」로 바꾸고, 통로가 없으면 제품 코드에 최소한으로 더하라고 했다. `daemon_port()`는 060e0ee의 `free_port`를 이름만 바꿔 옮긴 것이다(빈 포트 확인용 bind를 놓은 뒤 번호를 CLI→daemon에 넘긴다). CLAUDE.md 5번 규칙과 lint 주석이 이 방식을 허용된 도우미로 적어, 지시문이 없애라고 한 습관을 규칙으로 굳힌 셈이다.
- 근거: 자체 점검 「검증 2회차 FAILED — `daemon_server_honours_port_override…`: `포트 37440에 서버가 떠 있지만 상태 파일(.server.json)로 확인할 수 없어…`」. 번호를 고른 뒤 daemon이 bind하기 전에 다른 무언가가 그 포트를 쥐었다. 「임시 포트 범위 아래라 아무도 안 가져간다」는 가정은 같은 기계에서 도는 다른 레인의 같은 시험이나 다른 프로그램 앞에서는 성립하지 않는다(mini-m6-1은 레인 여러 개가 동시에 돈다). 이번 레인이 없애려던 흔들림 유형이 그대로 남았다. 3·4회차가 연속 통과해 「두 번 연속 통과」 조건은 숫자로는 맞지만, 흔들림이 없어졌다는 근거는 되지 못한다.
- 고치는 방향: 레인이 이미 제시한 구조안(daemon을 `--port 0`으로 띄우고 `.server.json`의 실제 포트로 준비를 판정)이 맞다. 서버 `start_proxy_server`는 이미 포트 0을 지원하고 실제 포트를 기록한다. lifecycle `wait_ready`·CLI `--port 0` 해석·`effective_port`·relay/restart에 손이 가므로, **이 레인에서 덧댈지 별도 레인으로 뺄지는 지휘가 정한다**(일하는 원칙 4: 같은 문제의 두 번째 수정). 별도 레인으로 뺀다면 이 지적은 「알고 착지」로 바꾸고, CLAUDE.md의 `daemon_port` 언급에 「임시, 별도 레인에서 없앤다」를 한 줄 적는 것을 권한다.

### [낮음] 성공해야 하는 경로에 짧은 실시간 기한·상한이 남아 있고, lint가 이를 잡지 못한다
- `crates/teamproxy-server/tests/audit_cursor.rs:1004` `h2_client_activity_keeps_idle_stream_alive`: 제품 idle 기한이 400ms다. 클라이언트 왕복(테스트→relay→upstream→채널→테스트) 한 번이 400ms를 넘기면 relay가 스트림을 끊고 시험이 실패한다. 이전의 150ms 주기보다는 낫지만, 기계가 멈칫하면 여전히 흔들릴 수 있다. 일시정지 시계나 idle 기한을 더 넉넉하게 잡고 침묵 구간을 그 배수로 두는 방식을 검토할 만하다.
- `crates/teamproxy-core/src/providers/grok.rs:676`: `waited < 5s`는 실시간 상한 단언이다(4초 → 5초로 늘리기만 함).
- 둘 다 「시험 기한 늘리기만 하는 변경」에 가깝거나 남은 타이밍 의존이다. 지금 착지를 막을 정도는 아니다.

### [낮음] timing lint는 포트 해제를 함수 이름으로만 잡는다
- `crates/teamproxy-testkit/tests/timing_lint.rs:53`: `fn free_port(` 같은 이름 4개만 금지한다. 인라인 `TcpListener::bind("127.0.0.1:0")…port()` 뒤 drop이나 다른 이름의 도우미(`fn pick_port`)는 통과한다. 짧은 기한도 `timeout(Duration::from_…)` 꼴만 보므로 `acquire_config_lock(&p, Duration::from_millis(200))`처럼 제품 함수 인자로 넘기는 짧은 기한은 잡지 못한다. 지시문 5번의 「잡았다 놓는 포트 도우미가 들어오면 실패」 취지에는 이름 기준이라 약하다. 지금 HEAD에는 인라인 해제가 0건임을 grep으로 확인했다.

### [낮음] installer 시간 초과 시험이 손자 pid를 못 받으면 트리 종료 확인을 건너뛴다
- `crates/teamproxy-platform/src/macos.rs:1934`, `crates/teamproxy-platform/src/linux.rs:2009` `installer_timeout_kills_the_whole_tree`: `if let Some(pid) = pid`로 바뀌었다. 기계가 느려 1.5초 안에 셸이 pid를 못 찍으면 「손자까지 죽였는가」를 확인하지 않고 통과한다. 흔들림을 없애려고 단언을 조건부로 약화한 것이다. 그 경우 기한을 늘린 두 번째 실행으로 확인하는 등의 보완을 나중에 고려할 만하다.

### [낮음] 리눅스 `kill`은 여전히 PATH에서 찾는다(작업 중 찾은 macOS 버그와 같은 종류)
- `crates/teamproxy-platform/src/linux.rs:520,529,539`: macOS는 `ps`/`kill`/`launchctl`/`id`/`open`을 절대 경로로 바꿨다(cb00757, 「Found along the way」 표시 있음, 빈 PATH로 띄운 daemon 시험 `run_in_local_mode_*`가 근거). 리눅스의 `terminate_verified_process`·`send_sighup`은 그대로 `Command::new("kill")`이라, 빈 PATH로 뜬 리눅스 서버는 TERM/KILL/HUP을 보내지 못한다. 레인도 위험으로 적었다(배포판마다 위치가 달라서). `libc::kill`이나 `/bin/kill` → `/usr/bin/kill` 순서로 찾는 방식은 별도로 고칠 수 있다.

## 확인함 (지적 없음)
- 고치기 전 실패 → 고친 뒤 통과: 위 표. 부하 재현이 아니라 결정적 재현이다(`LATE_RECORD_PROBES` 8회 accept, 일시정지 시계 6초 swap).
- `ReservedPort`: 시험 내내 bind를 쥐고 같은 소켓으로 listen한다. `a_reserved_port_cannot_be_taken_and_becomes_the_listener`가 통과한다.
- `closed_port`: 연결을 쥔 로컬 포트를 쓴다. macOS에서 바로 거절되고, bind(:0) 256번이 그 포트를 내주지 않는다(시험 통과). macOS에서 SO_REUSEADDR로 그 번호를 명시 bind하면 되는 한계는 코드에 `shortcut:` 주석으로 적혀 있다.
- 제품 코드 변경은 셋이다: (1) `modify_prefs_within`/`modify_gui_preferences_within` 추가 — 제품 호출 경로의 기한은 그대로 10초. (2) macOS 시스템 도구를 절대 경로로 — 모두 macOS 기본 위치이고 `/usr/bin/security`와 같은 관례. (3) 그 밖의 제품 동작 변경은 없다. 모두 지시문 범위 안이거나 「작업 중 발견」으로 표시돼 있다.
- 순서 가정 코드 대조: `ProxyHandle::shutdown`은 첫 poll에서 `draining`을 동기로 세우므로 `now_or_never()` 단언이 맞다(proxy.rs:895). `maybe_refresh_usage`는 `usage_refreshing`에 동기로 넣고, guard는 `update_codex_usage` 뒤에 풀리므로 warmup 단언 순서가 맞다(warmup.rs:706). `refresh_quota_all`은 첫 호출의 lock 안에서 `quota_reload`를 세우므로 `join!` 단일 비행 가정이 맞다(warmup.rs:1001).
- lint 범위: 외부 파일 `#[cfg(test)] mod x;`, `cfg(all(test…))`, 한정자 없는 `sleep(` import가 작업 공간에 0건이라 lint의 영역 판정에 빠지는 곳이 없다. 허용 목록 5항목은 이유가 적혀 있고 개수도 정확하다(lint 통과).
- 운영 장면 ①~④: 시험 코드와 제품 변경이 작으므로 해당하는 것만 적는다. ① 쌓인 상태: `closed_port`·`RESERVED`는 프로세스 static이라 시험 실행마다 새로 만들어진다. 확인함. ② 두 번째 실행: `daemon_port`의 pid 기반 시작점이 실행마다 다르다. 같은 기계에서 동시에 도는 다른 실행과 겹칠 수 있는 점은 위 중간 지적에 포함했다. ③ 순서 반대: 해당 없음(병합기·레인 보고 순서와 무관한 시험 변경). ④ 외부 동작 가정: macOS 소켓 동작(bind만 한 포트는 약 8초 무응답, 연결을 쥔 포트는 즉시 거절)은 레인의 python 실측과 이 기계의 testkit 시험 통과로 뒷받침된다. Windows의 거절 동작은 이 저장소 검증이 `cargo check`뿐이라 실행 확인이 없다(상한 5초 단언이라 위험은 낮다).
- 순수 Rust·`.sh` 0개·OS 분기는 platform에만 있다는 규칙을 지켰다. testkit은 dev-dependency로만 쓰여 출시 바이너리에 들어가지 않는다. 새 외부 크레이트는 없다(socket2는 cli의 dev-dep에서 testkit으로 옮겼고, tokio `test-util`은 dev 기능).

```hc-findings
중간	crates/teamproxy-cli/tests/cli_integration.rs:1283	daemon --port 시험 3곳이 아직 미리 고른 포트 번호를 넘김(레인 검증 2회차에서 실제 실패)
낮음	crates/teamproxy-server/tests/audit_cursor.rs:1004	성공 경로에 짧은 실시간 기한·상한이 남음(idle 400ms, grok <5s)
낮음	crates/teamproxy-testkit/tests/timing_lint.rs:53	timing lint가 포트 해제를 함수 이름으로만 잡음(인라인·다른 이름은 통과)
낮음	crates/teamproxy-platform/src/macos.rs:1934	installer 시간 초과 시험이 pid를 못 받으면 트리 종료 확인을 건너뜀
낮음	crates/teamproxy-platform/src/linux.rs:520	리눅스 kill이 여전히 PATH에서 찾음(macOS에서 고친 것과 같은 종류)
```
