# 감사 teamproxy-test-harness — 58e14b3872801d7d9ad55e9ce9eccbd15b090dee (atpwd6n-siun3t, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`, effort high), hyeongsu-wsl. 읽기 사본(`$HC_LANE_READ_COPY`, HEAD 58e14b3)과 별도 `CARGO_TARGET_DIR`에서 돌렸고 작업 트리·브랜치는 건드리지 않았다.
- 범위: `origin/main(27b6123)...58e14b3`, 커밋 5개, 파일 36개, +1512/−987.
- 판정: **높음 0 · 중간 1 · 낮음 3**

## 앞 감사(atpwb1f-kcjstr, cb00757)와의 관계
- `git range-diff`로 보면 앞 감사가 본 커밋 3개(6706405·e290a89·cb00757)와 지금 커밋 3개(6f04082·074a9ce·a74ac22)는 **똑같다**(`=`). 그래서 이번에 새로 본 것은 ea10100(앞 감사의 중간 1과 낮음 고침)과 58e14b3(`Cargo.lock` 한 줄)이다. 앞 감사가 확인한 나머지는 짧게만 다시 봤다.
- 앞 중간 지적(daemon `--port` 시험이 미리 고른 포트 번호를 넘김)은 **고쳐졌다**. daemon을 띄우는 시험 2곳이 `--port 0`으로 바뀌었고, 부모는 자식이 쓴 `.server.json`의 실제 포트를 받는다(`wait_ready`가 포트를 돌려줌, `report.port = ready?`). 「설정한 포트를 그대로 연다」가 계약인 시험 2곳만 `daemon_port`를 쓰고, 그 포트도 이제 기계 전체 파일 잠금으로 차지한다.
- 앞 낮음 중 lint 인라인 해제·리눅스 `kill` 절대 경로는 고쳐졌다. grok `< 5s` 상한(`grok.rs:676`)과 installer 시험의 `if let Some(pid)`(`macos.rs:1934`, `linux.rs:2024`)는 그대로 남아 있다. 앞 차수에서 이미 낮음으로 적었으니 여기서 다시 세지 않는다.

## 돌려 본 것
| 대상 | 결과 |
|---|---|
| 1회차 `cargo test -p testkit -p server -p cli -p core -p platform -p gui` (load 11~15, 같은 기계에서 다른 teamproxy 레인이 빌드하던 때) | cli lib 53 통과, **cli_integration 32 통과 · 1 실패**: `run_in_local_mode_turns_a_missing_pool_cli_at_hand_over_into_the_install_hint`가 `cli_integration.rs:2178`(`server --daemon --port 0`이 성공하지 않음)에서 panic. 묶음 전체가 40.77초 걸렸다(평소 0.86초). cargo가 거기서 멈춰 다른 크레이트는 돌지 않았다 |
| 같은 시험만 3회, cli_integration 전체 4회(cargo), 같은 바이너리 직접 실행 12회(실패했던 바로 그 `c98dbea…` 바이너리 6회 포함), 페이지 캐시를 비운 뒤 3회 | 모두 통과(33/33) — 부하가 내려간 뒤(load 2~8)라 재현되지 않았다 |
| 2회차 `--no-fail-fast` 여섯 크레이트 전체 | 실패 0: cli 53+33 · core 299+14 · gui 108 · platform 113 · server 121+10+6+38+55 · testkit 5 + timing_lint 3 |
| 고치기 전 동작(사본에서 `report.port = ready?;`를 `ready?;`로 되돌림)에서 새 시험 `lifecycle_port_zero_reports_the_port_the_child_recorded` | **FAILED** `left: 0, right: 41715` — 시험이 그 고침을 실제로 지킨다 |
| 시험 뒤 읽기 사본 `git status` | 깨끗함(빌드가 `Cargo.lock`을 고쳐 쓰지 않음 → 반송 원인이 사라졌다는 자체 점검이 맞음) |
| 남은 프로세스 | 내 임시 폴더를 쥔 프로세스 0개(`pgrep`). 보이는 `cargo test -j 8 …`는 다른 레인의 것이라 건드리지 않았다 |

GUI는 시험만 돌렸고, clippy와 `herdr-verify.sh` 전체는 이 환경 규칙대로 돌리지 않았다.

## 자체 점검(precheck) 대조
- 파일이 있고, 적힌 내용(rebase 충돌 없음, `Cargo.lock`의 `teamproxy-testkit` 판 한 줄만 고침, 빌드 뒤 diff 없음)은 사실이다. 위 표의 `git status`가 깨끗한 것으로 확인했다.
- 다만 이 기계의 점검 파일은 반송 처리분만 다룬다. ea10100(제품 코드 `--port 0` 의미 변경)의 이웃·운영 장면 점검은 앞 기계(mini-m6-1)에 있다고만 적혀 있고, 이 기계에서는 `hc`가 mini-m6-1을 몰라(`machine_unknown`) 대조하지 못했다 → 낮음 3.

## 지적

### [중간] cli 통합 시험이 성공 경로에서 제품 기본 기한(준비 15초·정지 6초)에 걸려 있다 — 이 감사의 첫 실행에서 실제로 실패했다
- 자리: `crates/teamproxy-cli/tests/cli_integration.rs:2178`(실패한 단언). 기한의 출처는 `crates/teamproxy-server/src/lifecycle.rs:660` `LifecycleTimeouts::default()`(`ready: 15s`, `stop: 6s`)이고, CLI는 이 값을 고정으로 쓴다(`crates/teamproxy-cli/src/commands.rs:998`, `:1151`). daemon을 띄우거나 멈추거나 다시 띄우는 cli 통합 시험은 모두 이 경로를 지난다: `daemon_server_honours_port_override…`, `use_off_twice…`, `run_in_local_mode_*` 2개, `remote_use_*`, 그리고 모든 `ServerGuard` 정리.
- 무엇이 틀렸나: 원 지시문 1(b)는 「제품 값이라도 **시험이 그 값을 기다리는 경우**」를 대상으로 넣었고, 기한은 넉넉한 안전망 하나(HANG_GUARD)만 두라고 했다. 단위 시험 쪽은 그렇게 고쳤다(`lifecycle.rs:1029` `PATIENT = HANG_GUARD`). 그러나 바이너리를 띄우는 통합 시험은 여전히 「daemon이 15초 안에 준비된다」에 성공을 건다. 레인 목록표(`teamproxy-test-harness.inventory.md`)에도 이 기한은 없다(GUI 설정 잠금 10초만 적혀 있음).
- 근거: 같은 기계에서 다른 teamproxy 레인이 빌드하던 때(load 11~15, 16스레드) 1회차 실행에서 위 시험이 2178줄(`server --daemon --port 0`의 종료 상태가 실패)에서 떨어졌다. 묶음 전체는 40.77초 걸렸다(평소 0.86초). 부하가 내려간 뒤에는 22회 연속 통과했다. 출력 필터 때문에 자식의 stderr 원문은 놓쳤다. 그래서 `NotReady`(15초 초과)라고 **확정하지는 못했다**. 다만 2178줄에서 실패할 수 있는 길 중에 시간에 걸리는 것은 준비 기한뿐이다(`--port 0`이라 포트 충돌·`UnownedPortHeld`는 생기지 않는다). 앞 감사가 적은 레인 자신의 「검증 2회차 실패」도 daemon 시험이었다. 원 지시문이 없애려던 「기계가 바쁠 때만 실패」 유형이 이 경로에 남아 있고, 병합기의 새 빌드 첫 실행에서 같은 일이 나면 착지가 다시 막힌다.
- 고치는 방향: 시험만 통합 시험의 lifecycle 기한을 HANG_GUARD로 줄 수 있는 통로를 최소한으로 둔다. 예: 이미 쓰는 config 시험 훅처럼 config 필드 하나를 두거나, `TEAMPROXY_…` 시험 전용 env를 platform·server 한 곳에서 읽는다. 제품 기본값 15초·6초는 그대로 둔다. 그다음 cli 통합 시험의 `run_lifecycle`·`ServerGuard`가 그 통로를 쓰게 한다. 결정적 재현은 「준비가 늦은 가짜 daemon」(예: `.server.json`을 늦게 쓰는 시험 훅)으로 고치기 전 실패를 보인다. 기한을 늘리기만 하는 변경은 지시문이 막고 있으니, 「시험은 안전망 하나만 쓴다」는 구조로 고친다. 실패 단언에 자식 stderr가 이미 들어 있으니 재실행으로 원인 문구를 한 번 잡아 보고서에 붙이는 것을 권한다.

### [낮음] timing lint의 인라인 해제 검사는 한 줄에 다 쓴 꼴만 잡는다
- `crates/teamproxy-testkit/tests/timing_lint.rs:62` `releases_port_inline`은 `bind(`·`:0`·`.local_addr()`·`.port()`가 **같은 줄**에 있을 때만 잡는다. 저장소에 `rustfmt.toml`이 없어 기본 `max_width = 100`이 적용된다. 들여쓰기가 깊은 자리에서 `cargo fmt`가 체인을 여러 줄로 나누면 같은 「잡았다 놓기」가 lint를 통과한다. 지금 HEAD에는 그런 곳이 0건이다(`git grep`). 파일 단위로 `bind(…:0)`부터 `;`까지를 이어 보거나, 해제된 리스너를 `let _ =`/임시값으로만 쓰는 꼴을 찾는 방식으로 넓힐 수 있다.

### [낮음] `daemon_port` 잠금 파일이 임시 폴더에 쌓이고, 공유 `/tmp`에서는 다른 사용자가 만든 폴더 때문에 모든 포트를 건너뛸 수 있다
- `crates/teamproxy-testkit/src/lib.rs:181` `daemon_port`: `temp_dir()/teamproxy-testkit-daemon-ports/<포트>` 파일을 만들기만 하고 지우지 않는다. 비어 있지 않은 포트를 살펴보다 건너뛴 번호의 파일도 남는다. 이 감사의 몇 번 실행만으로 45개가 쌓였다. 크기는 0이라 해는 작다. 또 `TMPDIR`이 없는 리눅스에서 다른 계정이 먼저 그 폴더를 만들었다면(권한 0755) `open`이 실패한다. 그러면 `continue`로 범위 전체를 돈 뒤 `panic!("no free port …")`로 끝난다. 지금 워커는 계정이 하나씩이라 실제로 일어나지는 않는다. 폴더 이름에 uid를 넣거나, 열기 실패를 잠금 없이 진행하는 경로로 돌리는 방식이 있다.

### [낮음] 이 기계의 자체 점검 파일이 ea10100의 이웃·운영 장면 점검을 담지 않는다
- `~/.local/share/hc-fill/reports/teamproxy-test-harness.precheck.md`는 반송 처리(잠금 한 줄)만 적었다. 제품 코드 변경인 `--port 0` 의미(`ServerOverrides::any_port`·`listen_port`, `wait_ready`의 포트 반환)의 호출자 점검은 앞 기계에 있다고만 되어 있어, 이 감사에서 대조하지 못했다. 아래 「확인함」의 이웃 점검은 감사자가 대신 한 것이다.

## 확인함 (지적 없음)
- **`--port 0` 제품 변경의 이웃**:
  - `ServerOverrides::any_port`는 `cmd_server`(앞에서 확인, 중계 bind)와 `start_daemon_server_from`(실행 중 판단, `AlreadyRunningElsewhere` 건너뜀)에서만 쓰인다.
  - 일반 서버 경로 `start_proxy_server`는 원래부터 `proxy.port`를 그대로 bind한다(`proxy.rs:1184`). 그래서 예전에도 `--port 0` 자식은 OS가 고른 포트를 열었고, 부모만 3456을 들여다봤다. 고침은 부모를 자식과 맞춘 것이다.
  - 설정 `proxy.port = 0`(= 풀 기본 포트)과 이름을 준 `--port`는 바뀌지 않는다(`only_port_zero_lets_the_os_pick_named_and_config_ports_are_kept`).
  - `--port 0` 같은 덮어쓰기가 있으면 `plan_launch`가 늘 Daemon을 고른다. 그래서 `Readiness::PortOpen`(Legacy)이나 Service에 포트 0이 들어가는 길은 없다.
  - `restart --port 0`은 지금 서버의 포트로 멈추고 새 자식의 포트를 보고한다(새 lifecycle 시험과 cli 시험 3단계).
  - 업그레이드 인계(`RespawnDaemon`)는 같은 덮어쓰기로 다시 띄워 새 포트를 받는다. `--port 0`의 뜻에 맞다.
- **운영 장면**:
  - ① 쌓인 상태: 이미 남은 `.server.json`은 `verified_server_state`(시작 토큰과 명령 줄 확인)를 통과해야 하고, `wait_ready`는 자식 pid와 맞는 기록만 받는다(`expected_pid` 필터). 그래서 옛 기록의 포트를 준비로 착각하지 않는다. 남은 claim 파일은 위 낮음 2.
  - ② 두 번째 실행: 두 번째 `server --daemon --port 0`은 실행 중인 서버를 「이미 실행 중(포트 N)」으로 보고한다(cli 시험 3단계, 통과).
  - ③ 순서 반대: 병합기나 레인 보고 순서와 무관한 시험·제품 변경이라 해당 없다.
  - ④ 외부 동작 가정: `File::try_lock`(std 1.89+, 이 기계 rustc 1.100.1)은 리눅스에서 flock이다. 같은 프로세스라도 따로 연 핸들끼리는 막힌다는 가정은 `a_daemon_port_is_claimed_machine_wide`가 이 기계에서 통과해 뒷받침된다. Windows(LockFileEx)는 `cargo check`만 하고 실행 확인은 없다.
- **판 올리기와 잠금 파일**: 저장소 안에는 판 올리기 스크립트가 없다(27b6123은 `Cargo.toml`·`Cargo.lock`을 손으로 고침). 다음 판 올리기에서 testkit 잠금 줄을 빠뜨리면, 이번처럼 착지의 `git status` 관문이 막는다. 조용히 들어가지는 않는다.
- **규칙**: 새 `.sh`·JS 없음. OS 분기는 platform에만 있다(`kill_bin` 포함). 새 외부 크레이트 없음. testkit은 dev-dependency로만 쓰인다. `CLAUDE.md`는 있는 5번 줄만 고쳤다.

```hc-findings
중간	crates/teamproxy-cli/tests/cli_integration.rs:2178	cli 통합 시험이 제품 기본 lifecycle 기한(준비 15초·정지 6초)에 성공을 걸어 부하 아래 실제 실패
낮음	crates/teamproxy-testkit/tests/timing_lint.rs:62	timing lint 인라인 해제 검사가 한 줄 체인만 잡음(fmt가 나누면 통과)
낮음	crates/teamproxy-testkit/src/lib.rs:181	daemon_port 잠금 파일이 쌓이고 공유 /tmp 폴더 권한이면 모든 포트를 건너뜀
낮음	-	이 기계 자체 점검이 ea10100(--port 0 제품 변경)의 이웃·운영 장면 점검을 담지 않음
```
