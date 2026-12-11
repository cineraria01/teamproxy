# 감사 teamproxy-test-harness — 49edb92acac9492a7e66e1846bc4dccaf7aa8d15 (atpwe8s-3ndjg0, 2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`), hyeongsu-wsl. 읽기 사본(`$HC_LANE_READ_COPY`, HEAD 49edb92)과 별도 `CARGO_TARGET_DIR`(mktemp)에서 돌렸고, 원래 작업 트리·브랜치는 건드리지 않았다.
- 범위: `origin/main...49edb92`(커밋 7개). 이번에 새로 본 것은 앞 차수(58e14b3) 뒤의 커밋 2개(c1a96b3·49edb92, 파일 7개, +133/−17)다. 앞 차수가 확인한 나머지는 짧게만 다시 봤다.
- 판정: **높음 0 · 중간 0 · 낮음 2**

## 앞 차수(atpwd6n-siun3t) 지적 처리
| 앞 지적 | 처리 | 확인 |
|---|---|---|
| [중간] cli 통합 시험이 제품 기본 lifecycle 기한(15초·6초)에 성공을 걺 | **고쳐짐** (c1a96b3) | 아래 「중간 고침 확인」 |
| [낮음] timing lint가 한 줄 체인만 잡음 | 고쳐짐 (49edb92 `releases_port_in_statement`) | 여러 줄 체인 시험 통과, 작업 공간 전체 검사 위반 0. 남은 빈틈은 아래 낮음 1 |
| [낮음] `daemon_port` 잠금 폴더 공유 | 고쳐짐 (계정별 폴더) | 시험이 약하다 — 아래 낮음 2 |
| [낮음] 자체 점검이 ea10100 이웃을 안 담음 | 고쳐짐 | precheck 「낮음 3」 절에 호출자 목록. 감사자가 앞 차수에 본 것과 같다 |
| 지휘 지시(coord-notes: `ephemeral_port_low` 가정 없애기) | 앞 차수까지 반영 그대로 | `free_port` 류는 lint 규칙(`fn ephemeral_port_low(` 금지)으로 시험 코드에 없다. testkit의 `daemon_port`만 쓰는데, 「설정 포트를 그대로 연다」 시험 2곳에만 남았다(앞 차수 확인) |

### 중간 고침 확인
- 구조: config 시험 훅 `lifecycleWaitMs`(`config.rs:509-512`, `skip_serializing_if = None`) → `LifecycleTimeouts::for_config`(`lifecycle.rs:664-673`, 훅이 없으면 `default()`) → CLI의 두 lifecycle 경로(`commands.rs:998` `start_daemon_server_from`, `:1151` `restart_server`). 시험은 공용 `lifecycle_config()`(`cli_integration.rs:1230`)가 훅을 `HANG_GUARD`로 둔다. 기한을 늘리기만 한 것이 아니고, 「시험은 안전망 하나만 쓴다」 구조로 고쳤다. 원 지시문의 금지(기한 늘리기만)와 맞지 않는 곳은 없다.
- daemon을 띄우거나 멈추거나 다시 띄우는 cli 통합 시험 전부가 이 도우미를 거치는지 `grep`으로 대조했다: `daemon_server_honours_port_override…`(1309), `local_server_config`(1392 → `use_off_twice…`·`remote_use_with_an_unverified…`·`run_in_local_mode_hands_over…`), `run_in_local_mode_turns…`(2200). 나머지 `create_default` 사용처(165·219·443·834·1170·1201·1513·1538·1758·2054)는 원격 모드거나 daemon을 띄우지 않는다(`run_hands_its_process_over…`·`run_without…`는 원격 클라이언트 설정이라 서버를 띄우지 않음).
- 남은 `default()` 호출(`lifecycle.rs:702` GUI `restart_local_server`, `:985` `switch_idle_servers_after_update`)은 바이너리를 띄우는 시험이 지나지 않는 제품 경로다. 제품 동작도 그대로다 — 안 고쳐도 된다(precheck와 같다).
- 새 시험 `cli_lifecycle_waits_follow_the_config_wait_limit`이 결정적인지: `.server.json` 자리를 폴더로 막으면 자식의 `write_server_state` 실패는 `warn!`만 남기고 서버는 계속 돈다(`proxy.rs:1239-1246`). 그래서 `ExitedEarly`로 빠지지 않고 늘 `NotReady`가 된다. `NotReady` 경로는 띄운 자식을 정확한 pid로 끝낸다(`lifecycle.rs:800-808`). 그래서 이 시험에 `ServerGuard`가 없어도 고아가 남지 않는다.

## 돌려 본 것
| 대상 | 결과 |
|---|---|
| `cargo test -j 8 --no-fail-fast -p teamproxy-testkit -p teamproxy-cli -p teamproxy-server -p teamproxy-core` (load 0.4~4) | **실패 0**: cli 53 + cli_integration 34 · core 299 + 14 · server 122 + 10 + 6 + 38 + 55 · testkit 6 + timing_lint 4(앞 차수보다 각 1개씩 늘어남 = 새 시험) |
| 고치기 전 동작 재현: 사본에서 `commands.rs`의 `for_config(..)` 두 곳을 `default()`로 되돌리고 새 시험만 실행 | **FAILED**, 15.18초, `서버가 포트 0에서 15초 안에 응답하지 않았습니다` — precheck의 「고치기 전 15.28초 FAILED」와 같다. 시험이 그 고침을 실제로 지킨다. 실행 뒤 `git checkout -- crates/teamproxy-cli/src/commands.rs`로 사본을 되돌렸다(`git status` 깨끗) |
| 남은 프로세스 | 내 임시 폴더·빌드 폴더를 쥔 프로세스 0개(`pgrep`). 보이는 codegraph MCP는 이 감사가 띄운 것이 아니다 |

GUI 시험·clippy·`herdr-verify.sh` 전체는 이 환경 규칙대로 돌리지 않았다. 레인은 precheck에 c1a96b3·49edb92 각각 `herdr-verify` 통과(891·893 통과, 검증 뒤 `git status` 깨끗)를 적었다. 연속 2회 통과다.

## 자체 점검(precheck) 대조
- 적힌 고친 자리·시험 이름·고치기 전 실패는 위 재현과 diff로 모두 사실임을 확인했다. 이웃 점검(`start_daemon_server_from` ← `start_daemon_server`·`hand_over_after_upgrade`, `restart_server` ← `cmd_restart`·`apply_mode_switch`)도 맞다.
- 빠진 것: 낮음 2의 시험이 실제 장애 장면(남의 계정 폴더)을 재현하지 않는다는 점을 「공용 폴더일 때 FAILED」로만 적었다. 그 FAILED는 함수 이름이 바뀐 탓이다. 아래 낮음 2에 넣었다.

## 지적

### [낮음 1] timing lint의 인라인 해제 검사가 `":0"` 글자 주소만 알아본다
- 자리: `crates/teamproxy-testkit/tests/timing_lint.rs:62` `releases_port_inline` — `rest.contains(":0")`.
- 무엇이 틀렸나: 저장소 시험 코드가 실제로 쓰는 다른 주소 꼴인 `bind(SocketAddr::from(([127, 0, 0, 1], 0)))`(server·core 시험 10여 곳)이나 `bind(("127.0.0.1", 0))`로 「잡았다 놓기」 체인을 쓰면 lint가 통과한다. 이번 고침은 줄 나눔 빈틈만 막았고, 시험 이름의 「whatever the helper is called」와 달리 주소 꼴에 따라서는 빠진다.
- 근거: `git grep -n -E "\[127, ?0, ?0, ?1\], ?0"` 결과는 모두 리스너를 `let listener =`로 쥐는 곳이다. 지금 위반은 0건이다. 새로 들어오면 잡지 못한다.
- 고치는 방향: `:0"` 외에 `, 0))`·`, 0)))` 꼴도 「포트 0으로 bind」로 보거나, `bind(`부터 문장 끝까지에서 포트 0 인자를 찾는 판정으로 넓힌다. 나중에 고쳐도 된다.

### [낮음 2] `daemon_port_claims_are_kept_per_account` 시험이 고친 장애 장면을 재현하지 않고, `USER`가 없으면 옛 공용 이름과 같은 폴더로 돌아간다
- 자리: `crates/teamproxy-testkit/src/lib.rs:212-216`(`daemon_port_claims_dir`), 시험 `:281-288`.
- 무엇이 틀렸나: 시험은 폴더 이름이 계정 이름으로 끝나는지만 본다. 「다른 계정이 만든 쓰기 불가 폴더가 있어도 모든 포트를 건너뛰지 않는다」는 장면은 시험하지 않는다. 또 `USER`·`USERNAME`이 둘 다 없으면(예: 일부 launchd·systemd 서비스 환경) 접미사가 빈 `teamproxy-testkit-daemon-ports-`가 된다. 그러면 계정끼리 다시 한 폴더를 같이 쓴다. 이때 시험은 `account.is_empty() ||`로 그냥 통과한다. 열기 실패 시 `continue`로 범위 전체를 돈 뒤 `panic!`하는 원래 길은 그대로다.
- 근거: 코드 읽기. 지금 워커는 계정 하나·로그인 셸이라 실제로 일어나지 않는다(앞 차수와 같은 판단).
- 고치는 방향: 계정 이름 대신(또는 함께) 숫자 uid를 platform 쪽 도우미로 얻거나, 잠금 파일 열기가 권한 오류면 잠금 없이 그 포트를 쓰는 길로 돌린다. 시험은 쓰기 불가 폴더를 미리 만들어 두고 `daemon_port`가 패닉하지 않는지 본다. 나중에 고쳐도 된다.

## 운영 장면 (새 동작별)
- `lifecycleWaitMs` 훅:
  - ① 쌓인 상태: 이미 있는 실제 설정에는 키가 없어 `default()`(6초·15초) 그대로다. 쓸 때도 키를 더하지 않는다(`lifecycle_timeouts_for_config_keep_the_default_unless_the_test_hook_is_set`, 통과). 옛 판 바이너리는 이 키를 `#[serde(flatten)] extra`로 보존한다 — 확인함(코드).
  - ② 두 번째 실행: 같은 설정으로 `start`→`restart`를 두 번 도는 cli 시험(`daemon_server_honours_port_override…` 3단계, `use_off_twice…`)이 훅 아래에서 통과한다 — 확인함.
  - ③ 순서 반대: 병합기·레인 보고 순서와 무관한 시험·설정 변경이다 — 해당 없음.
  - ④ 외부 가정: 없음(로컬 자식 프로세스만).
- lint 문장 이어 읽기: ① 지금 작업 공간 전체 위반 0(`test_code_waits_for_signals…` 통과). ② 상태가 없다. ③·④ 해당 없음.
- 계정별 claim 폴더: ① 옛 `teamproxy-testkit-daemon-ports` 폴더는 남지만 더는 쓰이지 않는다. 크기 0 파일들이라 해가 없다. ② 두 번째 실행은 같은 계정 폴더의 flock을 다시 쓴다(`a_daemon_port_is_claimed_machine_wide` 통과). ④ `USER`/`USERNAME` 환경 변수가 있다는 가정 → 낮음 2.

## 규칙
- 새 `.sh`·JS 없음. OS 분기 추가 없음. 새 외부 크레이트 없음. 제품 코드 변경은 config 필드 하나와 `for_config` 하나로, 원 지시문 4의 「꼭 필요한 최소한의 제품 코드」 안이다. 제품 기본값이 바뀌지 않음은 시험으로 보였다. `CLAUDE.md`는 있는 5번 줄에 한 구절만 더했다.

```hc-findings
낮음	crates/teamproxy-testkit/tests/timing_lint.rs:62	lint 인라인 해제 검사가 ":0" 글자 주소만 알아봄(SocketAddr·튜플 꼴 체인은 통과)
낮음	crates/teamproxy-testkit/src/lib.rs:212	계정별 claim 폴더 시험이 장애 장면을 재현하지 않고 USER 없으면 공용 이름으로 돌아감
```
