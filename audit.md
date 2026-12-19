# 감사 tp-windows-helper-lows-1219 (1차, 읽기 전용) — be85dfa650ee1c9b9e2165416e1fbfdbe714f702

감사 모델: claude-opus-5-5 · 범위: `git diff origin/main...be85dfa` (커밋 4개: 8115db7 · 5c356c5 · 4e1573f · be85dfa, `windows.rs` +188/-? · `windows_render.rs` +553)

## 판정 요약
높음 0 · 중간 0 · 낮음 3 — 착지해도 된다.

## 돌린 것 (버리는 사본, 작업 트리 무변경)
- `cargo test -p teamproxy-platform --lib` → `155 passed; 0 failed` (새 시험 6개 포함: `stop_windows_service_with_clears_staged_handover_tokens_before_and_after_stopping`, `detached_handover_post_run_cancellation_reaps_surviving_cmd_and_server_tree`, `detached_handover_restarts_existing_cmd_and_logs_when_cmd_swap_fails`, `windows_service_status_reports_active_handover_as_running_until_cleared_or_stale`, `detached_powershell_command_line_quotes_program_and_validates_base64_payload`, 바뀐 `service_restart_upgrades_legacy_cmd_waits_out_of_running_and_starts`)
- `cargo clippy -p teamproxy-platform --all-targets --target x86_64-pc-windows-msvc -- -D warnings` → 경고 0
- `cargo check --workspace --target x86_64-pc-windows-msvc` → 통과
- 옛 코드에서 새 시험이 실패하는지: `git show origin/main:…/windows_render.rs`를 임시 폴더로 꺼내 확인 — 옛 렌더는 `if ($swapped)`가 있고(새 시험 `!ps.contains("if ($swapped)")` 실패), `Stop-TaskTree`가 0회(새 시험 `expect("shared Stop-TaskTree helper…")` 실패), 옛 `restart_windows_service_with`는 `runner.write_cmd(…)?`로 Err를 돌려 새 시험의 `.unwrap()`이 실패. 결함 1·2의 시험은 빨강→초록이 성립한다.
- 띄운 프로세스: cargo 배경 1건(끝남). 남은 pid 없음.

## 원 지시문 대조
- 결함 1(`/Run` 직후 취소가 `/End`만 부름): `Stop-TaskTree`(수집→`/End`→재수집→`Stop-Process -Force`→종료 대기)를 추출해 옛 작업 종료와 `/Run` 뒤 세 취소 지점(300ms 뒤·재시도 상단·루프 뒤)이 함께 쓴다. `$PID` 제외로 헬퍼 자신은 죽이지 않는다. 확인함.
- 결함 2(`.cmd` 교체 실패 시 `/Run` 건너뜀): `if ($swapped)` 가드를 없애고, `/Run` 전에(로그가 풀린 동안) `[upgrade-handover] WARN:` 줄을 남긴 뒤 옛 `.cmd`로 `/Run`. 수동 `restart` 경로(`restart_windows_service_with`)도 쓰기 실패를 풀 로그에 남기고 `start`까지 간다. 확인함.
- 범위 밖으로 보이는 커밋 2개(4e1573f `service_status` 전환 중 running, be85dfa `CreateProcessW` 무상속 스폰): 지시문은 "두 건 밖의 수명 주기 결함은 고치지 말고 보고"였으나, 둘 다 지시문이 요구한 실기 장면 ①(stop이 이김)·②(로그에 실패가 남음)를 통과시키는 데 필요했고 레인 보고서 「실기가 포착한 동반 경합·핸들 상속 보강」으로 분명히 적혀 있다. 두 결함의 완료 조건 안으로 보아 지적하지 않는다(지휘가 다르게 보면 그 판단을 따른다).
- 자체 점검 파일: 있음. 호출자 목록(`service_stop`→install/uninstall/restart/lifecycle/GUI, `service_status`→lifecycle `ownership`·doctor·GUI)을 `git grep`으로 맞춰 봤고 사실과 같다. `SUPERVISOR_RESTART_INTERVAL` = `TASK_RESTART_INTERVAL_MINUTES(1)*60` = 60초도 맞다.
- 모델: 레인 보고서에 "Gemini Carbon (High)"로 적혀 있다(지시문은 확인·기재만 요구 — 기재됨).

## service_status 변경의 이웃 영향 (확인함)
- `lifecycle::ownership` → `service_owns_server`(pid None이면 `owns_config`) → 전환 중 `stop`이 `service_stop`을 부른다(의도). `restart`는 `RestartPlan::Service`, `owner_running = true`로 서비스 재시작(옳음).
- GUI `collect_install_status`는 `service_running_verified(running, pid=None, …)` → 전환 중 "실행 중" 표시(옳음). GUI 제거 경로(`backend.rs:4309`)는 `running`이면 먼저 `stop` → 전환 중에도 멈춘다(오히려 나아짐).
- Disabled/Missing은 토큰이 있어도 running=false(시험 있음). 토큰은 헬퍼가 모든 종료 갈래에서 지우고, 헬퍼가 죽어 남아도 60초 TTL로 풀린다.

## 운영 상태 넷
- ① 깔리는 순간 쌓인 상태: 옛 판이 남긴 `.{label}-server.cmd.next-<pid>` 토큰은 mtime이 60초보다 오래면 무시된다(TTL, 시험 `…until_cleared_or_stale`). 옛 단발 `.cmd`는 교체 실패 시에도 그대로 다시 뜬다(실기 ②-A `CmdStillLegacyOneShot=True`). 확인함.
- ② 두 번째 실행: 토큰 이름에 pid가 붙어 겹치지 않고, `.cmd`가 이미 감독 루프면 `restart`는 교체를 건너뛴다(`is_supervised_server_cmd`). 교체 실패로 옛 `.cmd`가 남으면 다음 전환이 다시 시도한다. 확인함.
- ③ 순서 반대(헬퍼보다 stop이 먼저 / `/Run` 뒤에 stop): stop이 먼저면 헬퍼 첫 검사(`Test-Path $staged`)에서 종료, `/Run` 뒤면 `Stop-TaskTree`. 실기 ①-A·①-B(75초 뒤 프로세스 0). 단, stop 직후 곧바로 start/restart가 오는 경우는 아래 낮음 1.
- ④ 외부 동작 가정: 작업 스케줄러가 `/End`~`/Run` 사이 `Ready`를 돌려준다는 것, Rust `std::process::Command`가 `bInheritHandles=TRUE`로 스폰한다는 것 — 앞은 실기 ①-A 출력(`not_running`)으로, 뒤는 Rust std 구현(항상 TRUE)과 실기 ②-A 전후 비교로 근거가 있다. 확인함.

## 지적

### 낮음 1 — `crates/teamproxy-platform/src/windows_render.rs:988` `/Run` 뒤 취소가 곧이어 들어온 restart/start의 새 서버를 죽일 수 있음
- 무엇: 헬퍼가 `/Run` 후 300ms 자는 사이(또는 재시도 사이) `restart`가 오면, `restart_windows_service_with`의 stop 단계가 토큰을 지운다. 헬퍼는 토큰이 없으니 `Stop-TaskTree`를 돌리는데, 이 함수는 CIM 질의 두 번(수 초)에 걸쳐 `$vbs`/`$cmdMatch`에 맞는 프로세스를 모두 모아 죽이므로, 그 사이 `restart`의 `start`가 띄운 새 wscript/cmd/server도 함께 잡혀 풀이 내려간 채 남을 수 있다.
- 근거: 코드 읽기(재현 안 함 — Windows 실기 필요). 옛 코드도 같은 자리에서 `/End`를 불러 같은 모양의 경합이 있었으나, 이번에 `Stop-Process -Force`까지 하므로 결과가 "서버 생존"에서 "풀 다운"으로 바뀐다. 창이 좁고(사람이 stop/restart를 헬퍼의 몇 초 창 안에 넣어야 함) 시험이 없다.
- 고치는 방향: 취소 갈래에서 죽일 대상을 헬퍼 자신이 `/Run`으로 띄운 시각 이전에 시작한 프로세스로 좁히거나(`CreationDate`), stop이 남기는 별도 "취소" 표식과 restart의 "새 시작" 표식을 나눠 헬퍼가 새 시작을 건드리지 않게 한다.

### 낮음 2 — `crates/teamproxy-platform/src/windows_render.rs:2361` 핸들 무상속 수정의 시험이 소스 글자 검사뿐
- 무엇: `detached_powershell_command_line_quotes_program_and_validates_base64_payload`의 마지막 단언은 `include_str!("windows.rs")`에 `CreateProcessW(`와 `/* b_inherit_handles = */ 0`이 있는지만 본다. 주석 글자만 남기고 실제 인자를 바꿔도 통과한다. 동작 근거는 실기 ②-A 뿐이다.
- 고치는 방향: Windows 대상 통합 시험(상속 가능한 핸들을 연 부모에서 스폰 후 자식이 그 핸들을 갖지 않는지)으로 바꾸거나, 인자를 상수로 빼 그 상수를 단언한다.

### 낮음 3 — `crates/teamproxy-platform/src/windows_render.rs:791` 미래 mtime 토큰은 TTL 없이 영원히 "전환 중"
- 무엇: `has_active_staged_handover_in_dir`가 `now.duration_since(modified)`가 Err(미래 mtime)이면 `true`로 본다. 헬퍼가 비정상 종료해 토큰이 남고 시계가 뒤로 간 경우(NTP 보정 등), `service_status`가 작업이 Ready인데도 `running: true`를 계속 돌려 GUI가 "실행 중"으로 보이고 `start`가 "이미 실행 중"으로 판단할 수 있다. `stop`을 한 번 하면 풀린다.
- 고치는 방향: 미래 mtime은 `false`(또는 `|age| <= max_age`로 절대 차이 비교)로 다룬다.

## 기계가 읽는 지적 목록
```hc-findings
낮음	crates/teamproxy-platform/src/windows_render.rs:988	/Run 뒤 취소의 Stop-TaskTree가 곧이어 들어온 restart/start의 새 서버까지 죽일 수 있음
낮음	crates/teamproxy-platform/src/windows_render.rs:2361	핸들 무상속 수정의 시험이 windows.rs 소스 글자 검사뿐
낮음	crates/teamproxy-platform/src/windows_render.rs:791	미래 mtime 토큰은 TTL 없이 service_status를 running으로 고정
```
