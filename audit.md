# 감사 atpt0b9-xnvn56 — teamproxy-final-v2019-reland @ 7ae21f035b9b29f9c32c36250d8e01b293f8db9d

- 범위: `git diff origin/main...7ae21f0` (커밋 7개 `839d16c..7ae21f0`, 22파일 +3222/−572)
- 방식: 읽기 전용. 세 영역(platform·xtask / core·server / cli·gui)을 병렬로 감사하고, 지휘가 핵심 지적을 코드로 다시 확인했다.
- 판정: **높음 1 · 중간 2 · 낮음 18** — 높음이 있으므로 착지 불가.

## 돌린 시험 (작업 트리 변경 없음)
- `cargo test -p teamproxy-platform -p xtask`: 54 + 20 통과
- `cargo test -p teamproxy-core`: 191 통과 / `cargo test -p teamproxy-server`: 71 + 나머지 묶음 통과
- `cargo test -p teamproxy-cli`: 단위 40 + 통합 22 통과 / `cargo test -p teamproxy-gui`: 73 통과
- `cargo clippy -D warnings`: platform(linux-gnu·windows-msvc 대상 포함), cli, gui 모두 0건
- 하드 제약: 비Rust 파일 0개, `#[cfg]`는 새로 1줄(`teamproxy-platform/src/lib.rs` 시험 안, 기존 관례 그대로), 버전 `2.0.19`(Cargo.toml·Cargo.lock), `todo!`·`#[ignore]`·TODO 0건
- 회귀 재현(높음 1): 시험 `audit_manual_pick_model_bypass_is_still_joined`을 `git archive`로 꺼낸 임시 사본에서 돌렸다. origin/main 사본은 `ok`, HEAD 사본은 `FAILED … panicked at account_manager.rs:7238`
- unlock 재현(중간 2): scratchpad 프로그램에서 잠금 fd를 dup으로 쥔 채 원본을 닫으면 `no-unlock, reacquire ok? false` / `unlock, reacquire ok? true`
- CLI 키 전송 실측(임시 HOME, `proxy.apiKey` 설정):
  - 확인된 데몬: `use auto` 결과 `applied:live`, 401 회귀 없음
  - 가짜 포트 점유자: `reload`·`status`·`/teamclaude/status`에 키가 실리지 않음
- 띄운 데몬·가짜 서버는 정확한 pid로 모두 끝냈다. 남은 프로세스 없음.

## 지적

### [높음] 1. 수동 지정 중 모델 우회·재시도 요청이 동시 1개로 줄고 풀이 멈춤 (회귀)
- 파일: `crates/teamproxy-core/src/account_manager.rs:4483-4486`
  ```rust
  let pick_moved = match self.manual_account_id {
      Some(mid) => mid != sid,
  ```
- 무엇이 틀렸나:
  - Codex `singleActiveAccount` 풀에서 수동 지정 `a`가 모델 `m`을 못 받으면(미지원 표시, 모델별 capacity cooldown) `m` 요청은 `b`로 일회성 우회한다.
  - 그런데 `b`가 바쁜 동안은 `manual(a) != sid(b)`가 늘 참이다. 그래서 다음 `m` 요청이 `b`에 합류하지 못하고 대기열에 선다.
  - 결과: `m` 트래픽 전체가 동시 1개로 직렬화되고, 긴 스트리밍 응답 하나가 끝날 때까지 뒤 요청이 모두 기다린다.
  - `exclude a` 재시도도 같은 길을 타서 매번 풀 전체가 잠깐 멈춘다.
- 근거:
  - 자동 모드(`serving_home` 비교)에서는 합류하며, 기존 시험 `codex_busy_model_bypass_is_joined_instead_of_blocking_the_pool`이 이 의도를 지킨다.
  - 위 재현 시험이 origin/main에서는 통과하고 HEAD에서는 실패했다.
  - PR #97 L2의 의도는 "우회가 시작된 **뒤에** 사용자가 다른 계정을 지정하면 즉시 drain"이다. 지금 코드는 지정이 우회보다 **먼저** 있었던 경우까지 drain한다.
- 고치는 방향:
  - 바쁜 구간이 시작될 때(`single_active_serve`) 수동 지정 값을 `serving_home`처럼 함께 기록한다(예: `serving_manual`).
  - `pick_moved`를 "그 뒤에 수동 지정이 바뀌었는가"로 판정한다.
  - 위 회귀 시험을 넣고, 새 시험 `codex_manual_pick_away_from_a_busy_bypass_account_drains_it`과 함께 둘 다 통과시킨다.

### [중간] 2. `server --daemon --port/--host`(Start + 덮어쓰기)가 확인되지 않은 서비스·레거시 서버를 멈춤
- 파일: `crates/teamproxy-core/src/lifecycle.rs:227`, `crates/teamproxy-server/src/lifecycle.rs:750`, 호출자 `crates/teamproxy-cli/src/commands.rs:828-836`
- 두 감사 영역(core·server, cli·gui)이 따로 찾은 지적이고, 지휘가 코드로 확인했다.
- 무엇이 틀렸나:
  - `plan_launch`의 `(_, true, LaunchIntent::Start) => Ok(RestartPlan::Daemon)` 때문에, 소유자가 Service·Legacy여도 Start에 덮어쓰기가 붙으면 Daemon 계획이 된다.
  - Daemon 분기는 먼저 `stop_local_server_with`를 부른다. 이 단계가 실행 중인 레거시 LaunchAgent를 내리고(`plan_stop_legacy`), 서버를 소유한 OS 서비스를 멈춘다.
  - 확인된 서버가 다른 포트에 있으면 `AlreadyRunningElsewhere`로 거절된다. 하지만 `.server.json`이 없는 옛 빌드 레거시나, 신원 확인이 실패한 서비스는 거절되지 않고 조용히 멈춰진다.
  - 결국 "시작" 명령이 돌던 서버를 내린다. 시험 이름 `…runs_a_daemon_beside_an_installed_service`가 뜻하는 "옆에서 띄움"과도 반대다.
- 옛 코드와 비교: Restart 의도로 불러 `OverrideNeedsDaemon`으로 거절했다.
- 시험 공백: 기존 시험은 서비스가 "설치됐지만 멈춘" 경우만 다룬다.
- 고치는 방향:
  - Start + 덮어쓰기는 정지 단계를 건너뛴다. 또는 Service·Legacy가 실제로 돌고 있으면 `OverrideNeedsDaemon`·`AlreadyRunningElsewhere`로 거절한다.
  - "레거시·서비스 실행 중(기록 미확인) + `--port`" 시험을 더한다.

### [중간] 3. 7ae21f0 unlock 수정에 회귀 시험이 없음 (자체 점검의 근거가 사실과 다름)
- 파일: `crates/teamproxy-platform/src/macos.rs:903`, `linux.rs:868`, `windows.rs:725`
- 무엇이 틀렸나:
  - 자체 점검은 `single_instance_protection_survives_a_socket_path_failure`가 이 수정을 덮는다고 적었지만, 그 시험은 unlock이 없어도 통과한다.
  - 작업 중 고친 버그인데, 고치기 전에 실패하는 시험이 없다.
- 근거: 위 unlock 재현처럼, dup한 fd를 쥔 채로 결정적으로 재현된다.
- 고치는 방향:
  - 시험에서 `let dup = guard._lock_file.try_clone()?;`로 복제를 쥔 채 `drop(guard)` 하고, 다시 잡았을 때 `Primary`인지 본다. 이 시험은 옛 코드에서 실패해야 한다.
  - 주석 "before O_CLOEXEC takes effect"도 고친다. Rust는 처음부터 CLOEXEC로 열고, 실제 문제 구간은 자식의 fork부터 exec까지다.

### 낮음
4. `crates/teamproxy-server/src/lifecycle.rs:486,757-767` — 준비 판정이 `verified_state.is_some()`만 보고, 띄운 자식의 pid와 비교하지 않는다. b4a75c9 주석("record names the child")과 맞지 않는다. `server --daemon`을 거의 동시에 두 번 돌리면 두 번째가 첫 번째 기록을 보고 성공으로 보고할 수 있다. 고칠 방향: `state.pid == child.pid()`로 비교.
5. `crates/teamproxy-server/src/lifecycle.rs:769-777`, `crates/teamproxy-cli/src/commands.rs:725` (추정) — relay가 `.server.json` 쓰기에 실패하거나, `ps`·PowerShell 신원 확인이 실패하면 정상 데몬이 15초 뒤 kill된다. 예전에는 오류만 내고 남겼다. 고칠 방향: 쓰기 실패를 로그로 남기고, 포트가 열려 있으면 kill 대신 "확인 불가"로 보고.
6. `crates/teamproxy-gui/src/backend.rs:892-896,2186-2190` (지시 범위 밖, 기존 결함) — GUI 대시보드 폴링과 `server_start`가 확인되지 않은 포트 점유자에게도 `cfg.proxy.api_key`를 보낸다. CLI `local_proxy_key`와 규칙이 다르다.
7. `crates/teamproxy-cli/src/commands.rs:1317,1446` (기존 결함) — `run`·gateway 경로가 확인되지 않은 포트를 가리키는 자식 프로세스에 키를 넘긴다. 고칠 방향: `local_proxy_key(&cfg, pid)`.
8. `crates/teamproxy-cli/tests/cli_integration.rs` — `local_proxy_key`는 단위 시험만 있다. "확인된 데몬에는 키를 싣고, 가짜 점유자에게는 안 보낸다"를 고정하는 통합 시험이 없다(위 실측을 옮기면 된다).
9. `crates/teamproxy-cli/src/commands.rs:2693` — `cmd_use`가 확인되지 않은 점유자에게 빈 `x-api-key:` 헤더를 보낸다. 무해하다.
10. `crates/teamproxy-cli/src/commands.rs:814-818` — 확인된 서버가 같은 포트에 있을 때 `--host` 덮어쓰기가 조용히 무시된다(`.server.json`에 host가 없음).
11. `crates/teamproxy-cli/src/commands.rs` (`local_proxy_key` 호출부) — `.server.json` 없는 옛 빌드 레거시 서버에 키가 설정돼 있으면 `use`·`reload`·`api`가 401로 끝나고 안내가 없다. 의도된 맞바꿈이지만 "restart 하세요" 안내가 필요하다.
12. `crates/teamproxy-cli/src/commands.rs:3949-3962` — 앞선 `remote use`가 `RestartFailed`·`ManualCheck`로 끝난 뒤 같은 인자로 다시 돌리면, `changed=false`라 `ConfigOnly`로 끝나 재시도가 되지 않는다.
13. `crates/teamproxy-cli/src/statusline.rs:841` (추정) — statusline 호출마다 `verified_local_server`가 `ps`(Windows에서는 PowerShell)를 띄워, Windows에서 느려질 수 있다. 측정하지 않았다.
14. `crates/teamproxy-gui/src/state.rs:1349-1353` — 허용 로그인 추가 요청이 처리되는 동안 입력란을 고치면 성공 응답이 새 입력을 지운다.
15. `crates/teamproxy-platform/src/macos.rs:402`, `linux.rs:367` — 이미 설치된 서비스는 `install`을 다시 하기 전까지 Umask와 0600 보정이 적용되지 않는다(start·restart는 plist·unit을 다시 쓰지 않음). 사용자 안내가 필요하다.
16. `crates/teamproxy-platform/src/lib.rs:1121-1145` (기존 동작) — `self_link_removable`이 링크가 어디를 가리키는지 보지 않는다. 다른 설치가 만든 `teamproxy` 심볼릭 링크나 `.cmd`도 덮고 지운다(실물 바이너리는 지켜진다).
17. `crates/teamproxy-platform/src/lib.rs:1127` — Windows에서 `KeepExistingBinary`일 때 옛 `teamproxy.cmd`가 옛 대상을 가리킨 채 남는다. PATHEXT상 `.exe`가 먼저라 실제 피해는 없다.
18. `crates/xtask/src/package.rs:614` (추정) — zip·tgz는 원자적 교체로 바뀌었지만, DMG는 `hdiutil create -ov`가 최종 경로에 바로 쓴다. 실패하면 반쯤 쓴 파일이 남는다.
19. `crates/teamproxy-platform/src/lib.rs:1023` (추정) — 임시 폴더를 `~/.config/teamproxy/tmp`로 옮긴 뒤, 옛 `~/.config/tmp/codex-login-*`에 남은 토큰 폴더를 정리하지 않는다.
20. `crates/teamproxy-platform/src/macos.rs:561`, `linux.rs:555` (추정) — 옛 로그가 root 소유면 이제 `install`이 chmod 단계에서 실패한다. 예전에는 설치는 되고 로그만 사라졌다. 실패가 드러나는 편이 낫지만 바뀐 동작이다.
21. `-` (지시문 대조) — 원 지시문의 변경 파일 목록에는 `views/modals.rs`가 있지만 실제 diff에는 없다. 반대로 실제로 바뀐 `statusline.rs`·`byok.rs`는 목록에 없다. 둘 다 L3과 `local_proxy_key`를 받쳐 주는 변경이라 범위에는 맞는다.

## 운영 상태 네 가지
- ① 이미 쌓인 상태:
  - **지적**: 기록 없는 옛 레거시 + Start 덮어쓰기(중간 2), 옛 설치의 Umask·0644 로그(낮음 15), 옛 tmp 잔재(낮음 19), 옛 빌드 401(낮음 11).
  - **확인함**: 죽은 프로세스의 옛 `.server.json`은 신원 확인에 실패해 준비로 잘못 판정되지 않는다(core·server 시험). bin 폴더의 실물 바이너리 보존은 시험 `gui_install_keeps_a_real_teamproxy_binary_in_the_bin_dir`, `self_link_never_replaces_or_deletes_a_real_binary`로 확인했다.
- ② 두 번째 실행:
  - **확인함**: `use --off` 두 번째는 `ConfigOnly`(`use_off_twice_restarts_the_relay_once_then_is_config_only`). GUI 설치 두 번째도 성공하고, 로그 보정은 내용을 보존한다.
  - **지적**: 같은 인자로 `remote use` 재시도가 안 됨(낮음 12).
- ③ 순서 반대:
  - **확인함**: relay가 기록보다 포트를 먼저 여는 경합은 b4a75c9 시험 `lifecycle_relay_daemon_is_ready_only_once_its_record_names_the_child`가 덮는다. 서버가 안 떠 있을 때 `use --off`는 `ConfigOnly`. NotReady kill은 아직 reap하지 않은 자기 `Child` 핸들로만 하므로 pid 재사용으로 남을 죽이지 않는다. `.server.json`은 기록된 pid가 같을 때만 지운다.
  - **지적**: 동시 두 번 `--daemon`(낮음 4).
- ④ 외부 서비스 가정:
  - Tailscale Serve 신원 헤더 `allow_logins`를 대소문자 무시로 비교한다. 근거: Tailscale 문서(Serve가 헤더를 채우고 위조 헤더를 지움), tailscale/tailscale#6954. 대소문자 정규화는 문서에 없다. `eq_ignore_ascii_case`는 ASCII만 접어 유니코드 혼동은 없으므로 보안상 괜찮다고 본다.
  - `ps lstart`·`launchctl list`·`tailscale status --json` 형식은 자체 점검의 실제 조회로 확인됐다.

## 자체 점검 대조
- 사실과 맞음:
  - 하드 제약 3종, 버전 2.0.19, 장면별 시험 이름(M1~M6, L 항목)이 실제로 있고 통과한다.
  - CodeGraph 이웃 목록의 「같이 고침」도 코드와 맞는다.
- 사실과 다름: `SingleInstanceGuard::drop` 수정의 근거 시험(중간 3).
- 빠짐:
  - 높음 1의 "지정이 우회보다 먼저 있었던 경우"가 L2 이웃 검토에 없다.
  - 중간 2의 "Start + 덮어쓰기 + 실행 중 서비스·레거시"가 M5 장면에 없다.

```hc-findings
높음	crates/teamproxy-core/src/account_manager.rs:4483	수동 지정 중 모델 우회·재시도 요청이 동시 1개로 직렬화되어 풀이 멈춤(origin/main 대비 회귀)
중간	crates/teamproxy-core/src/lifecycle.rs:227	server --daemon --port/--host(Start+덮어쓰기)가 확인되지 않은 실행 중 서비스·레거시를 멈춤
중간	crates/teamproxy-platform/src/macos.rs:903	SingleInstanceGuard::drop unlock 수정에 고치기 전 실패하는 회귀 시험이 없음
낮음	crates/teamproxy-server/src/lifecycle.rs:757	데몬 준비 판정이 띄운 자식 pid와 기록 pid를 비교하지 않음
낮음	crates/teamproxy-server/src/lifecycle.rs:769	relay 기록 쓰기·신원 확인 실패 시 정상 데몬을 kill함
낮음	crates/teamproxy-gui/src/backend.rs:892	GUI 폴링·server_start가 확인되지 않은 포트 점유자에게 로컬 키를 보냄(기존 결함)
낮음	crates/teamproxy-cli/src/commands.rs:1317	run·gateway 경로가 확인되지 않은 포트로 키를 넘김(기존 결함)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1	local_proxy_key 키 전송 양끝 통합 시험 없음
낮음	crates/teamproxy-cli/src/commands.rs:2693	cmd_use가 확인 안 된 점유자에 빈 x-api-key 헤더를 보냄
낮음	crates/teamproxy-cli/src/commands.rs:814	같은 포트 확인된 서버일 때 --host 덮어쓰기가 조용히 무시됨
낮음	crates/teamproxy-cli/src/commands.rs:2693	기록 없는 옛 레거시 서버에서 use·reload·api가 401로 끝나고 안내가 없음
낮음	crates/teamproxy-cli/src/commands.rs:3949	앞선 remote use 실패 뒤 같은 인자 재실행이 ConfigOnly로 재시도 안 됨
낮음	crates/teamproxy-cli/src/statusline.rs:841	statusline 호출마다 신원 확인 프로세스를 띄워 Windows에서 느려질 수 있음
낮음	crates/teamproxy-gui/src/state.rs:1349	허용 로그인 추가 응답이 그 사이 고친 입력란을 지움
낮음	crates/teamproxy-platform/src/macos.rs:402	기존 설치는 재설치 전까지 Umask·0600 보정이 적용되지 않음
낮음	crates/teamproxy-platform/src/lib.rs:1121	self_link_removable이 링크 대상을 확인하지 않아 남의 teamproxy 링크도 덮고 지움(기존 동작)
낮음	crates/teamproxy-platform/src/lib.rs:1127	Windows KeepExistingBinary 때 옛 teamproxy.cmd가 남음
낮음	crates/xtask/src/package.rs:614	DMG 생성이 원자적 교체가 아님
낮음	crates/teamproxy-platform/src/lib.rs:1023	옛 ~/.config/tmp/codex-login-* 잔재를 정리하지 않음
낮음	crates/teamproxy-platform/src/macos.rs:561	root 소유 옛 로그가 있으면 install이 실패하도록 동작이 바뀜
낮음	-	원 지시문 변경 파일 목록과 실제 diff 불일치(modals.rs 없음, statusline.rs·byok.rs 추가)
```
