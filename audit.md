# 감사 atpt0xn-p55vnv (2차) — teamproxy-final-v2019-reland @ 937d6cfc705350b9509a7b6bf0ff51de71a2e716

- 범위: 1차 감사 뒤 고침 `git diff 7ae21f0..937d6cf` (5파일 +243/−37)을 중심으로 보고, 전체 `origin/main...937d6cf`의 나머지는 1차 확인 결과를 이어받아 짧게 다시 봤다.
- 방식: 읽기 전용. 작업 트리는 바꾸지 않았다. 변이 시험은 `git archive`로 꺼낸 임시 사본에서만 했다.
- 판정: **높음 0 · 중간 0 · 낮음 18**
  - 1차의 높음 1 · 중간 2 · 낮음 4는 모두 고쳐졌고, 고친 것마다 시험이 고치기 전 코드에서 실패한다.
  - 낮음 18 가운데 17건은 1차 낮음 5~21을 그대로 이월한 것이다(이번 커밋에서 손대지 않음). 1건은 새로 본 흔들리는 시험이다.

## 돌린 시험 (작업 트리 변경 없음, 새 빌드 폴더)
- `cargo test -p teamproxy-core -p teamproxy-server -p teamproxy-platform -p teamproxy-cli`: 모두 통과
  - core 192, server 73(+통합 묶음), platform 55, cli 단위 40 + 통합 22
- `cargo clippy -p teamproxy-core -p teamproxy-server -p teamproxy-platform --all-targets -- -D warnings`: 0건
- `cargo clippy -p teamproxy-platform --all-targets --target x86_64-unknown-linux-gnu -- -D warnings`: 0건. 리눅스 쪽 새 시험은 컴파일만 확인했고 실행하지는 않았다.
- `cargo check -p teamproxy-platform -p teamproxy-server --all-targets --target x86_64-pc-windows-msvc`: 통과
- 띄운 프로세스: 없음(`pgrep`로 확인함).
- 주의(감사 과정 기록): 변이 사본과 빌드 폴더를 같이 쓴 탓에 한 번은 HEAD가 변이된 산출물로 시험됐다. git archive 파일의 시각이 더 옛날이라 cargo가 다시 빌드하지 않았다. 그래서 새 빌드 폴더로 HEAD를 처음부터 다시 돌렸고, 위 결과는 그 재실행의 결과다.

## 변이 시험: 새 시험이 고치기 전 코드에서 실패하는가
임시 사본에서 고친 줄만 되돌리고 새 시험을 돌렸다.

| 1차 지적 | 되돌린 것 | 새 시험 | 결과 |
|---|---|---|---|
| 높음 1 | `manual_moved`를 7ae21f0의 `mid != sid`로 되돌림 | `codex_manual_pick_model_bypass_is_still_joined` | FAILED. 기존 `codex_manual_pick_away_from_a_busy_bypass_account_drains_it`는 ok |
| 중간 2 | `owner_running`을 무력화(`&& false`) | `lifecycle_start_with_port_override_never_stops_a_running_service_or_legacy` | FAILED |
| 중간 3 | macOS `Drop`의 `_lock_file.unlock()` 제거 | `macos::tests::single_instance_drop_unlocks_even_with_cloned_lock_fd` | FAILED |
| 낮음 4 | pid 비교 제거 | `lifecycle_daemon_ready_requires_record_to_name_the_spawned_child_pid` | FAILED |

## 1차 지적별 확인

### 높음 1: 고쳐짐
- 고친 곳: `account_manager.rs:4486-4496`, `4543-4546`
  - 바쁜 구간이 시작될 때 `serving_manual`을 기록한다.
  - "수동 지정이 그 뒤에 바뀌었고, 바뀐 값이 지금 서비스 중인 계정이 아님"일 때만 drain한다.
  - 수동 지정이 없을 때는 옛 `serving_home` 규칙 그대로다.
- 따져 본 장면:
  - 지정이 우회보다 먼저 있음: 합류한다(새 시험).
  - 우회 뒤에 다른 계정으로 지정: drain한다(새 시험 뒷부분, 기존 L2 시험).
  - 우회 뒤에 지정을 우회 계정 자체로 바꿈: `mid == sid`라 합류가 이어진다. 맞다.
  - 지정 → `use auto`: `home_moved` 규칙으로 넘어간다.
  - 같은 계정을 다시 지정: drain하지 않는다. 바뀐 것이 없으니 맞다.
  - `serving_manual`은 새 바쁜 구간이 시작될 때마다 다시 기록되므로 묵은 값이 남지 않는다.
- 새로 연 길: 없음. 수동 지정 중 우회 계정이 바쁘면 모델 없는 요청도 그 계정에 합류한다. 이것은 origin/main과 같은 동작이다.

### 중간 2: 고쳐짐
- 고친 곳: `core/lifecycle.rs:226-238`(`plan_launch`에 `owner_running` 추가), `server/lifecycle.rs:738-742`, `763-767`(Start일 때는 정지 단계를 건너뜀)
- 확인함:
  - Start + 덮어쓰기 + 실행 중인 서비스·레거시(기록 없음)는 `OverrideNeedsDaemon`으로 즉시 거절된다. 정지도 띄우기도 하지 않는다(새 시험).
  - 로드됐지만 멈춘 레거시는 내리지 않는다(기존 시험에 추가된 부분).
- 새로 연 길을 따져 봄:
  - Start일 때 Daemon 분기가 더는 `stop_local_server_with`를 부르지 않는다. 그래서 묵은 `.server.json`이 띄우기 전에 지워지지 않는다.
    - 낮음 4 고침(자식 pid 비교) 덕에 묵은 기록을 준비 완료로 잘못 보지 않는다.
    - 새 자식은 자기 pid로 기록을 덮어쓴다(`proxy.rs:1086`, relay `commands.rs:724`가 모두 `std::process::id()`).
    - `spawn_server`는 `cli_bin`을 직접 띄우고, GUI는 `.cmd` 심을 거절한다(`resolve_real_cli_binary`). 그래서 자식 pid가 곧 서버 pid다. 확인함.
  - CLI `start_daemon_server`(`commands.rs:803-836`)는 포트가 닫혀 있고 확인된 pid가 없을 때만 Start를 부른다. 그래서 옛 Start의 정지 단계가 실제로 무엇을 내리던 경우는 "포트를 아직 안 연 프로세스"뿐이었다. 이제는 그 프로세스를 죽이지 않고, 같은 포트면 새 자식이 NotReady로 정리된다. 더 안전한 쪽이다.
  - `plan_restart`가 Daemon을 낸 뒤에는 `owner_running`이 쓰이지 않는다(`(Daemon, true, _, _)` 갈래가 먼저다). 리눅스에서 "설치됐지만 enable 안 된, 실행 중인 서비스"는 owner가 Daemon이 되어 옆에 데몬이 뜰 수 있다. 하지만 그 서비스는 포트를 열고 있으므로 CLI가 앞 단계에서 `already_running`·`UnownedPortHeld`로 끝낸다. 실제로 닿지 않는 길이라 지적하지 않는다.

### 중간 3: 고쳐짐
- macOS·리눅스에 복제 fd를 쥔 채 `drop`하는 결정적 시험을 넣었고, 주석도 바르게 고쳤다(`macos.rs:900-904`, `linux.rs:865-869`).
- 변이로 macOS 시험이 실패함을 확인했다. 리눅스 시험은 컴파일만 확인했다. flock은 open file description 단위로 걸리므로 리눅스에서도 같은 의미다.

### 낮음 4: 고쳐짐
- `SpawnedServer::pid` 추가, `wait_ready`에서 기록 pid와 자식 pid를 비교한다(`server/lifecycle.rs:490-498`).
- 실패한 자식만 kill하고 남의 기록(pid 99)은 보존된다(새 시험).
- `wait_until_server_ready*`는 `child: None`이라 옛 동작 그대로다.

## 자체 점검 대조
- 사실과 맞음:
  - 지적별 고친 자리·시험 이름이 실제로 있고 통과한다.
  - 호출자 재점검 내용(`plan_launch` 호출자 1곳, `wait_ready` 호출자 셋, `single_active_*` 호출자 1곳)이 코드와 맞는다.
  - 버전 2.0.19.
- 표현 주의: "`linux::tests::…` (`x86_64-unknown-linux-gnu` 체크 통과)"는 컴파일 확인일 뿐, 리눅스에서 실행한 것이 아니다. 문구 자체는 사실이라 지적하지 않는다.
- 빠짐: 없음.

## 운영 상태 네 가지 (이번 고침 기준)
- ① 이미 쌓인 상태
  - 확인함: 묵은 `.server.json`(죽은 pid, 또는 살아 있는 남의 pid)이 있어도 Start 데몬의 준비 판정은 자식 pid만 믿는다. 남의 기록은 지우지 않는다(낮음 4 시험).
  - 확인함: 기록 없는 옛 빌드 레거시가 실행 중이면 Start + 덮어쓰기를 거절한다(중간 2 시험).
  - 이월: 옛 설치의 Umask, 옛 tmp 잔재, 옛 빌드 401 안내(1차 낮음 11·15·19).
- ② 두 번째 실행
  - 확인함: 같은 수동 지정을 다시 하면 drain하지 않는다.
  - 확인함: `server --daemon --port`를 다시 돌리면, 앞 데몬이 확인되면 `already_running`이나 `AlreadyRunningElsewhere`가 난다(`commands.rs:814-818`).
  - 이월: `remote use` 재시도(1차 낮음 12).
- ③ 순서 반대
  - 확인함: 동시에 `--daemon` 두 번이면, 이제 각자 자기 자식의 기록만 준비로 본다. 1차 낮음 4는 해소됐다.
  - 확인함: 우회가 먼저고 지정이 나중이면 drain한다. 지정이 먼저고 우회가 나중이면 합류한다. 두 순서 모두 시험이 있다.
- ④ 외부 서비스 가정: 이번 고침에는 새 외부 가정이 없다. flock이 open file description 단위로 걸리는 것은 POSIX·Linux `flock(2)`과 macOS man page에 적힌 동작이다.

## 지적 (모두 낮음)

### 새로 봄
1. `crates/teamproxy-cli/tests/cli_integration.rs:159`(`closed_port`), 실패 단언 `:516`: `doctor_runs_read_only_without_a_server_and_reports_json`가 흔들린다(이 diff 전부터 있던 시험).
   - `closed_port()`는 포트를 잡았다가 바로 놓는다. 같은 바이너리에서 병렬로 도는 다른 시험이 그 포트를 쓰면 "서버 없음(info)" 단언이 깨질 수 있다.
   - 근거: 한 번 실패를 봤다(`panicked at cli_integration.rs:516`). 다만 그 실행은 섞인 빌드 폴더에서 돈 것이라 원인을 확정하지 못했다. 깨끗한 빌드에서는 4번 모두 통과했다.
   - 착지 검증이 가끔 이유 없이 실패할 수 있다.
   - 고치는 방향: 포트를 잡아 둔 채로 바로 거절되는 포트를 쓰거나, 서버 단언을 포트와 무관하게 만든다.

### 1차에서 이월 (이번 커밋에서 손대지 않음, 내용은 1차 보고서 `audit-atpt0b9-xnvn56.md` 낮음 5~21)
2. `server/lifecycle.rs:769`: relay 기록 쓰기나 신원 확인이 실패하면 정상 데몬을 kill한다.
3. `gui/backend.rs:892`: GUI가 확인되지 않은 포트 점유자에게 로컬 키를 보낸다(기존 결함).
4. `cli/commands.rs:1317`: `run`·gateway 경로가 확인되지 않은 포트로 키를 넘긴다(기존 결함).
5. `cli/tests/cli_integration.rs`: `local_proxy_key` 양끝 통합 시험이 없다.
6. `cli/commands.rs:2693`: 빈 `x-api-key` 헤더를 보낸다.
7. `cli/commands.rs:814`: 같은 포트일 때 `--host` 덮어쓰기가 조용히 무시된다.
8. 옛 레거시 서버에서 401이 나도 안내가 없다.
9. `cli/commands.rs:3949`: `remote use`를 같은 인자로 다시 돌리면 재시도되지 않는다.
10. `cli/statusline.rs:841`: 호출마다 신원 확인 프로세스를 띄운다(Windows에서 느릴 수 있음).
11. `gui/state.rs:1349`: 허용 로그인 응답이 그 사이 고친 입력을 지운다.
12. `platform/macos.rs:402`: 기존 설치는 다시 설치하기 전까지 Umask가 적용되지 않는다.
13. `platform/lib.rs:1121`: `self_link_removable`이 링크가 가리키는 대상을 보지 않는다.
14. `platform/lib.rs:1127`: Windows에서 옛 `.cmd`가 남는다.
15. `xtask/package.rs:614`: DMG를 원자적으로 교체하지 않는다.
16. `platform/lib.rs:1023`: 옛 tmp 잔재를 정리하지 않는다.
17. `platform/macos.rs:561`: root 소유 옛 로그가 있으면 install이 실패한다.
18. `-`: 원 지시문의 변경 파일 목록과 실제 diff가 다르다.

```hc-findings
낮음	crates/teamproxy-cli/tests/cli_integration.rs:159	closed_port 경합으로 doctor 통합 시험이 병렬 실행 중 흔들릴 수 있음(기존 시험)
낮음	crates/teamproxy-server/src/lifecycle.rs:769	relay 기록 쓰기·신원 확인 실패 시 정상 데몬을 kill함(1차 이월)
낮음	crates/teamproxy-gui/src/backend.rs:892	GUI 폴링·server_start가 확인되지 않은 포트 점유자에게 로컬 키를 보냄(1차 이월, 기존 결함)
낮음	crates/teamproxy-cli/src/commands.rs:1317	run·gateway 경로가 확인되지 않은 포트로 키를 넘김(1차 이월, 기존 결함)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1	local_proxy_key 키 전송 양끝 통합 시험 없음(1차 이월)
낮음	crates/teamproxy-cli/src/commands.rs:2693	cmd_use가 확인 안 된 점유자에 빈 x-api-key 헤더를 보냄(1차 이월)
낮음	crates/teamproxy-cli/src/commands.rs:814	같은 포트 확인된 서버일 때 --host 덮어쓰기가 조용히 무시됨(1차 이월)
낮음	crates/teamproxy-cli/src/commands.rs:2693	기록 없는 옛 레거시 서버에서 use·reload·api가 401로 끝나고 안내가 없음(1차 이월)
낮음	crates/teamproxy-cli/src/commands.rs:3949	앞선 remote use 실패 뒤 같은 인자 재실행이 ConfigOnly로 재시도 안 됨(1차 이월)
낮음	crates/teamproxy-cli/src/statusline.rs:841	statusline 호출마다 신원 확인 프로세스를 띄워 Windows에서 느려질 수 있음(1차 이월)
낮음	crates/teamproxy-gui/src/state.rs:1349	허용 로그인 추가 응답이 그 사이 고친 입력란을 지움(1차 이월)
낮음	crates/teamproxy-platform/src/macos.rs:402	기존 설치는 재설치 전까지 Umask·0600 보정이 적용되지 않음(1차 이월)
낮음	crates/teamproxy-platform/src/lib.rs:1121	self_link_removable이 링크 대상을 확인하지 않아 남의 teamproxy 링크도 덮고 지움(1차 이월, 기존 동작)
낮음	crates/teamproxy-platform/src/lib.rs:1127	Windows KeepExistingBinary 때 옛 teamproxy.cmd가 남음(1차 이월)
낮음	crates/xtask/src/package.rs:614	DMG 생성이 원자적 교체가 아님(1차 이월)
낮음	crates/teamproxy-platform/src/lib.rs:1023	옛 ~/.config/tmp/codex-login-* 잔재를 정리하지 않음(1차 이월)
낮음	crates/teamproxy-platform/src/macos.rs:561	root 소유 옛 로그가 있으면 install이 실패하도록 동작이 바뀜(1차 이월)
낮음	-	원 지시문 변경 파일 목록과 실제 diff 불일치(1차 이월)
```
