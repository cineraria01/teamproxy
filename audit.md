# 감사 atq9els-fq89ob — tp-defect-sweep-1219b @ 2a4d510abaa9d4681892e4060cbdf38f440f045c (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (지휘 xhigh) + 영역별 읽기 전용 서브에이전트 6개(Opus 5.5 high: 토큰 사슬·서버 / 업그레이드·수명주기 / platform / CLI / Gemini MCP·core / GUI·xtask·testkit). 서브에이전트의 지적 가운데 핵심은 지휘가 코드 줄로 다시 확인했다(아래 「지휘 재확인」 표시).
- 범위: `git diff origin/main...2a4d510`, 108커밋, 52파일, +11,626/−1,769. 원 지시문 `tp-defect-sweep-1219b-run.md`, 지휘 지시 `coord-notes.md`(#65·#71·#98·#52·#184·#185·#175·#153·#123·#133·#23 구조 개편 승인), 자체 점검 `tp-defect-sweep-1219b.precheck.md`.
- 판정: **높음 0 · 중간 17 · 낮음 23**. 데이터 손실·보안이 조건 없이 일어나는 결함은 찾지 못했다. 다만 이번 레인이 새로 들인 동작에서 사용자 요청 실패(점검 창 503)·사용자 파일 삭제·옛 판 사용자의 BYOK 키 교체 같은 회귀가 나와 착지 전 고침이 필요하다.

## 직접 돌려 본 것 (사본 `$HC_LANE_READ_COPY`, 원래 폴더 무수정)
- 고치기 전 코드에서 새 시험이 실패하는지:
  - `teamproxy-platform imp::tests::zombie_child_is_not_alive`: `is_process_alive`를 옛 `kill -0`으로 되돌리면 **FAILED**(macos.rs:2078 panic), 원복 후 **ok**.
  - `teamproxy-core byok::tests::enable_byok_leaves_min_usable_accounts_unset_to_inherit_shared`, `…clears_legacy_min_usable_accounts…`: 옛 `Some(unwrap_or(DEFAULT))` 기록으로 되돌리면 **2 failed**. 원복 확인(`git status` 깨끗).
- 하드 제약: platform 세 파일 밖 새 `#[cfg(target_os|unix|windows)]` 0건, diff `+`줄의 `#[allow`·`#[ignore`·TODO·FIXME 0건, `Cargo.toml`·`Cargo.lock` 변경 0건.
- 자체 점검(.precheck.md) 대조: 이웃 호출자 목록·운영 장면 시험 이름·`ps`/`--version` 실측은 사실과 맞다. 빠진 것: ① 원격 중계 경로가 원자적 드레인을 쓰지 않는 점(1·2번 지적), ② `self_update_lock_dir`가 CLI 시험에서 실제 홈 경로로 컴파일되는 점, ③ `resolve_shared_byok_path` 3단계가 옛 서버 경로 규칙과 달라진 점. 보고서 `tp-defect-sweep-1219b.md:372`의 「앞선 되감기 시험 기대값 하나도 약화·삭제하지 않음」은 사실이 아니다(17번).

## 중간 (착지 전 고침)

1. **commands.rs:1172-1194 · #52 새 실행 파일 점검이 드레인을 세운 뒤에 돈다 → 점검 동안 새 요청 전부 503** (지휘 재확인)
   - `wait_upgrade` → `wait_until_idle_upgrade`가 `try_begin_upgrade_drain()`으로 드레인을 세운 뒤 돌아오고, 그다음 `spawn_blocking(probe)`가 돈다(최소 ~50ms, 최대 `VERSION_PROBE_TIMEOUT` 10초). 그 사이 요청은 `proxy.rs` admission에서 `draining_response()` 503. 점검이 실패해 서버가 안 내려가도 그 창의 사용자 요청은 이미 거절됐다.
   - 방향: 「유휴 확인 → 점검 → `try_begin_upgrade_drain`」 순서. 있는 `probe`를 드레인 전에 부르고, 실패면 `reject_current_verified` 후 계속 대기(새 장치 없이).

2. **commands.rs:1071-1083 · upgrade_watcher.rs:200 · 원격 중계 경로는 원자적 드레인이 없고 점검 시간만큼 받은 연결이 끊긴다**
   - 중계 쪽 `AtomicUsize` 호스트는 기본 `try_begin_upgrade_drain`(`active()==0`만 봄)을 쓰고 accept 루프는 점검 중에도 연결을 받는다. 그 뒤 `shut_tx.send(true)` → `ExitForSupervisor`가 `open_connections` 0을 기다리지 않고 끝나 스트림 중간 절단. #185가 로컬 프록시에 준 보장이 중계에는 없다.
   - 방향: 점검 성공 뒤 `UPGRADE_DRAIN_TIMEOUT` 안에서 `open_connections==0`을 기다리거나, 점검 뒤 `active()==0` 재확인.

3. **teamproxy-platform/src/windows.rs:24 · #175 `SUPERVISOR_RESTART_INTERVAL = from_secs(60)`가 `windows_render.rs:388` `<Interval>PT1M</Interval>` 글자를 손으로 베낀 숫자** (지휘 재확인)
   - 지휘 지시 「새 고정 숫자 금지, 설치기가 쓰는 값과 같은 원천」 위반(macOS `LAUNCHD_THROTTLE_INTERVAL_SECS`, Linux `SYSTEMD_RESTART_SEC`는 같은 원천). 둘을 묶는 시험도 없다.
   - 방향: `windows_render`에 상수 하나를 두고 XML 렌더와 `SUPERVISOR_RESTART_INTERVAL`이 함께 쓰게.

4. **upgrade_watcher.rs:712-735 · #185 빠진 시험**: `proxy_handle_try_begin_upgrade_drain_is_atomic_with_active_requests`는 설명과 달리 유휴 상태에서 드레인이 서는 경우만 본다. 진행 중 요청이 있을 때 `false`+드레인 해제, `cancel_upgrade_drain` 뒤 새 요청 정상 처리를 실제 `ProxyHandle`로 보는 시험이 없다.

5. **teamproxy-platform/src/macos.rs:396-401 · lib.rs:580-618 · #153 롤백이 사용자가 멈춰 둔(내려간) 서비스를 다시 올린다** (지휘 재확인)
   - 스냅숏은 plist 바이트와 `was_running`(pid 유무)만 잡고, launchd에 올라가 있었는지는 안 잡는다. `plan_install_rollback`은 옛 plist가 있으면 조건 없이 `Bootstrap`. `teamproxy stop`(bootout, plist 남음) → `install` 실패 → 롤백이 옛 plist(`RunAtLoad`·`KeepAlive`)를 bootstrap해 옛 판이 기동·포트 점유. 시험 `service_install_rollback_restores_stopped_plist…`는 「올라가 있고 pid 없음」만 본다.
   - 방향: 스냅숏에 `was_loaded`를 더하고, 아니었으면 plist 원문만 복원. 가짜 실행기 시험 추가.

6. **teamproxy-platform/src/lib.rs:2726-2753 · #160 점 없는 `<이름>.app.{stage,old}-<hex>`까지 잔재로 보고 지운다 → 사용자 백업 삭제** (지휘 재확인)
   - 업데이트 코드가 만드는 이름은 점으로 시작하는 `.{name}.{new|old|stage|probe}-…`(`sibling_update_path`)와 Windows `*.exe.old*`뿐이다(origin/main에도 점 없는 `.app` 꼴 없음). 새 매처는 `TeamProxy.app.old-1` 같은 사용자 수동 백업을 서버 기동 정리(b869c8c)에서 `remove_dir_all`한다. 문서 주석 「never … user backups」와 어긋나고 시험(lib.rs:5124)이 이 삭제를 기대값으로 고정했다.
   - 방향: 점 없는 `.app` 변형을 빼고 실제로 만드는 이름 꼴만.

7. **teamproxy-platform/src/lib.rs:2507 (`is_package_manager_path`) · #152 Homebrew Cellar·Nix를 `ReadOnlyVolume`으로 분류해 GUI Gemini MCP 등록까지 막고 안내도 틀림**
   - 같은 분류를 GUI `validate_mcp_cli_bin`(backend.rs:5307)이 쓰고 후보 경로를 canonicalize하므로 `/opt/homebrew/bin/teamproxy` → Cellar 경로 → 「읽기 전용 볼륨(디스크 이미지)… 응용 프로그램 폴더로 복사」로 거절. CLI `self-update` 안내도 실제 원인과 다르다.
   - 방향: MCP 등록 검증에서는 이 분류를 허용하거나 bin 링크 경로를 기록, 안내 문구를 실제 원인에 맞춤(새 variant 대신 기존 메시지 분기로 가능하면 그쪽).

8. **teamproxy-gui/src/backend.rs:1127-1141 (`resolve_port_and_endpoint`) · f430c8c 2초 동기화가 풀마다 신원 확인 프로세스를 새로 띄운다**
   - 매 틱 `verified_local_server` → `identity_matches`: macOS·Linux는 `/bin/ps` 2회, Windows는 PowerShell 1회(`windows.rs:300`). 6풀 켜진 Windows에서 2초마다 PowerShell 6개. `fetch_dashboard_snapshot`(2790) 주석의 「ZERO OS service subprocesses」 약속과도 어긋난다.
   - 방향: (`.server.json` 내용·mtime, pid)를 열쇠로 확인 결과를 캐시하고 이후 틱은 `is_process_alive`만. 확인 횟수를 세는 시험 추가.

9. **teamproxy-gui/src/backend.rs:2482-2504 · #133 원격(Tailscale) 풀에 「새 판 대기 · 재시작 필요」 오표시**
   - 원격 클라이언트 풀의 상태 JSON은 원격 서버 `/teamproxy/status`인데 `parse_pending_upgrade`를 `endpoint.is_remote`와 무관하게 적용. 이 GUI의 풀 재시작은 로컬 중계만 다시 띄우므로 표시가 사라지지 않는다. 원격 풀 시험 없음.
   - 방향: `is_remote`면 `pending_upgrade: None` + 시험.

10. **teamproxy-core/src/byok.rs:285-305 (`resolve_shared_byok_path`) · proxy.rs:1281 · #1(85b48e7) 사용자 지정 설정 폴더 서버의 공용 BYOK 파일 위치가 조용히 바뀜 → 새 마스터 키 생성, 기존 클라이언트 401** (지휘 재확인)
    - 옛 서버: `sharedByokConfig` → `TEAMPROXY_BYOK_CONFIG` → `~/.config/teamproxy-byok.json`(origin/main `config.rs:630` `effective_shared_byok_path`). 새 서버: 3단계에 「풀 설정 파일의 부모 폴더」가 기본 폴더보다 먼저. `TEAMCLAUDE_CONFIG=/x/teamclaude.json`(또는 `--config`)로 돌던 서버가 자동 업데이트로 넘어가면 `/x/teamproxy-byok.json`이 없어 `ensure_shared_byok_config`가 새 키를 만든다. 지시문 「옛 판이 쓴 파일을 새 판이 읽는다」 위반. 기본 `~/.config` 사용자는 영향 없음.
    - 방향: 새 위치에 파일이 없고 옛 기본 위치에 있으면 옛 위치를 쓰거나 이관. 시험(예: `custom_config_dir_reuses_existing_default_shared_byok_file`).

11. **teamproxy-cli/src/commands.rs:5409-5418 · #44(d2e7d42) `uninstall --purge`가 환경 변수가 가리키는 다른 곳의 공용 BYOK 파일을 지운다** (지휘 재확인)
    - 「남은 풀 설정 없음」은 `--config-dir` 폴더 하나로 판정하는데 지우는 경로 `shared_byok_path_in` → `shared_byok_path_in_dir`(byok.rs:269)는 `TEAMPROXY_BYOK_CONFIG`를 먼저 따른다. 환경 변수가 설정된 채 `uninstall --purge --config-dir /빈폴더` → `~/.config` 풀들이 쓰는 마스터 키 파일 삭제(조건부 데이터 손실).
    - 방향: 공용 파일이 `cfg_dir` 안에 있을 때만 지움.

12. **teamproxy-cli/src/commands.rs:5764 · #46(d82fc27) 두 번째 Ctrl-C의 `process::exit(130)`가 설치기를 고아로 남기고 #23 잠금을 푼다**
    - 설치기는 `configure_isolated_process_group`으로 터미널 신호에서 떨어져 있고 `process::exit`는 Drop을 건너뛰어 `InstallerChild::drop`의 그룹 종료·임시 폴더 정리가 안 돈다. 잠금은 프로세스 종료로 풀려 새 설치가 고아 설치와 동시에 시작될 수 있다(같은 함수를 쓰는 self-update(6382)도 교체 도중 강제 종료).
    - 방향: 강제 종료 전에 설치기 그룹을 먼저 죽이거나, 두 번째 신호는 「정리 중」 안내만.

13. **teamproxy-core/src/gemini_mcp/web.rs:564-581 · #98 후순위로 밀린 계정이 스스로 돌아오지 못한다**
    - `is_deprioritized_for_auto_select`는 `RateLimited`·`daily_remaining == Some(0)`만 보고 측정된 초기화 시각이 지났는지는 안 본다. `Ready` 복귀는 그 계정으로 턴이 돌 때뿐인데 자동 선택이 그 계정을 더 고르지 않고, 배경 폴링은 계약상 없다. 사용자가 「사용량 새로고침」을 누르기 전까지 우선순위가 뒤집힌 채 남는다(#98 전에는 재시도 성공으로 자가 회복). `BOUNDED_CAP_DAILY`는 초기화 시각을 저장하지 않아(usage.rs:497-503) 날이 바뀐 오래된 0도 구분 못 한다.
    - 방향: 측정된 `quota_limited_until_ms`·`refill_at_ms`·창 `reset_at_ms`가 지났으면 후순위에서 빼고(고정 쿨다운 없이), 측정값이 없을 때만 지금처럼. 「초기화 시각 지난 계정이 다시 1순위」 시험.

14. **teamproxy-core/src/gemini_mcp/web.rs:43-55 · #100 `TASK_TIMEOUT`(2175s)이 기계 잠금 대기를 계산에 넣지 않아 전송이 끝난 턴을 자를 수 있다**
    - 턴 transport는 `busy_wait None` → `machine_wait = limit`(ego.rs:793-797)라 다른 TeamProxy 프로세스의 턴을 최대 ~1875s 기다린다. 이미지 업로드(10×120s)·전송 전 계정 넘김도 빠졌다. 다른 프로세스가 20분짜리 턴 중일 때 `gemini_task_start` → 잠금 대기 뒤 전송 → 약 5분 만에 task bound로 절단, 답 유실(「전송 뒤 재시도 0」이라 복구 없음). 주석 「task bound never cuts a turn that send_run_limit still allows」와 어긋난다.
    - 방향: task 마감을 턴까지 넘겨 남은 시간이 `DEFAULT_TURN_SEND_RUN_LIMIT`보다 적으면 **전송 전에** Busy/TimedOut. 시험으로 고정.

15. **teamproxy-core/src/gemini_mcp/relay.rs:471-497 · B1(4fdfce7) `relay default on`이 이전 계정·모델·강도를 합쳐 「자동」으로 되돌릴 길이 사라짐** (지휘 재확인)
    - `account.or(prev.account)` 병합 + `parse_relay_opt_flag`가 빈 값 거부. 기본값에 넣은 계정을 지우거나 끄면 항상 중계 턴이 모두 `account_not_found`로 실패하고 파일을 손으로 고쳐야 한다(바뀌기 전에는 `relay default on`으로 초기화). 대화별 `relay on`(531-551)은 교체 규칙이라 둘이 어긋난다. 깨진 기본값 파일 오류(`read_state_file` 274-279)엔 경로·복구 안내가 없어 #97과도 다르다.
    - 방향: 플래그를 하나라도 주면 세 값을 교체(대화별 규칙과 같게), 하나도 없을 때만 유지. 기본값 파일 오류에 상대 경로·복구 안내. 새 손잡이는 만들지 않는다.

16. **ego.rs:2803, 2827-2831 · relay.rs:5387, 5425-5460 · 성공해야 하는 대기에 `NEVER_HAPPENS`(300ms) 배수를 씀 — CLAUDE.md 하드 제약 5·testkit 계약 위반** (지휘 재확인)
    - testkit 정의(lib.rs:31-33): 「Never for a wait that is expected to succeed」. ego.rs:2803은 `timeout(NEVER_HAPPENS*4, yield_now 바쁜 루프)`로 손자 종료를, 2827-2831은 성공해야 하는 실행 전체를 ~1.8s 안에, relay.rs는 3초 안에 시험 바이너리+손자 기동·성공을 요구. 바쁜 기계(감사·레인이 겹치는 워커)에서 흔들릴 수 있다. `timing_lint`는 상수 곱셈을 못 잡는다.
    - 방향: 성공 대기는 `wait_until`/`within`/`HANG_GUARD`, 「EOF를 기다리지 않음」은 손자 생존 중 결과 수신 같은 신호로 확인.

17. **teamproxy-server/src/proxy.rs:6012 (`a_credential_from_another_writer_is_adopted_and_ends_our_chain`) · 5841 · #65(1ed807b)가 앞선 되감기 수정 eb8ac24 시험의 중간 기대값을 바꾸고 단언을 지움 — 지휘 지시 위반 + 보고서 사실과 다름** (지휘 재확인)
    - 충돌+끼어든 갱신 경우 기대값 `settle → SaveRound::Again`이 `Done`으로 바뀌고 `assert!(!plan.ours)`·`assert!(write_plan(..).is_none())`가 지워졌다. 이제 `plan.ours == false` 분기(proxy.rs:803)를 지나는 시험이 0개. `token_persister_drops_the_newest_credential_once_no_save_is_left`(5841, 21efdaa)의 「사슬이 쓸 대상 at-4」 단언도 「live credential at-4」로 약해졌다. coord-notes 「되감기 계열 앞선 수정이 더한 시험의 기대값을 바꾸거나 지우지 않는다」, 보고서 372줄 「하나도 약화·삭제하지 않음」과 어긋난다. 최종 상태 단언(재로그인 채택·디스크 유지·사슬 없음)은 남아 있어 동작 회귀는 확인 못 했다.
    - 방향: 지운 단언을 core 쪽 `take_token_save_plan`의 `ours=false` 직접 시험으로 되살리거나 원래 순서를 보존. 남기는 차이는 보고서에 시험 이름·까닭으로 적는다.

## 낮음

18. byok.rs:180 — `ByokEnableResult.min_usable_accounts`가 실제 유효값(공용 상속) 대신 상수 1. 공용 `minUsableAccounts: 3`이면 `byok on --json`·`/teamproxy/byok/enable`은 1, `byok status`는 3. (지휘 재확인)
19. byok.rs:166 · proxy.rs:2701-2711 — 옵션만 바꾸려는 `/teamproxy/byok/enable {allowLocalWithoutKey}`도 `enable_byok`를 거쳐 풀의 명시 `minUsableAccounts`를 지움. 원격 serve 경로는 403이라 실제 도달은 로컬 제어 API 호출뿐.
20. proxy.rs:1838-1840 — Dekker 경합에서 드레인은 되돌려지지만 원인이 된 요청은 이미 503(나노초 창). 카운트+드레인 비트를 원자값 하나로 CAS하면 사라짐(1번과 함께).
21. commands.rs:1174-1190 — 점검 중 온 SIGTERM을 `select!`가 못 봄 → 점검 성공 시 stop 요청을 받고도 전환.
22. server/lifecycle.rs:795 — 감독 재시작 유예(10s)가 서버 종료 뒤 토큰 저장 대기(`TOKEN_SAVE_SHUTDOWN_WAIT` 35s)를 덮지 못함. 10은 commands.rs:1123에도 숫자로 복제.
23. linux.rs:586-616(macOS 같은 함수) — 유예가 2→10s로 늘었는데 SIGKILL 직전 신원 재확인 없음(PID 재사용 창 5배). Windows는 유예 무시하고 즉시 `taskkill /F`라 #175 부드러운 드레인이 Windows엔 적용 안 됨.
24. commands.rs:1018-1038 — 초기 지문이 `load_or_create_config`·`probe_running_server` 뒤에 찍혀 「맨 위」가 아님. 그 사이 교체되면 영영 감지 못 함.
25. commands.rs:7884 · platform lib.rs:2794 — `self_update_apply_cleans_up_old_leftovers_in_target_dir`가 CLI 크레이트 시험이라 `self_update_lock_dir`가 `cfg(not(test))`로 컴파일되어 실제 `~/.config/teamproxy/locks`에 잠금 파일을 만든다(지시문 「진짜 `~/.config/teamproxy*`를 건드리지 않는다」). (지휘 재확인)
26. windows.rs:38, 777 — `creation_flags` 덮어쓰기로 `configure_isolated_process_group` 뒤 `configure_hidden_*`가 `CREATE_NEW_PROCESS_GROUP`를 지움(relay.rs:1805-1806, ego.rs:815-816). `taskkill /T`로 실피해는 작음.
27. linux.rs:911 (`installer_command`) — `/bin/bash` 없는 배포판(NixOS)에서 PATH의 bash보다 `/bin/sh`를 먼저 골라 bash 설치 스크립트를 sh로 실행.
28. macos.rs:214, 819 — #153 복원 plist가 원본 권한(이 맥 실측 0600)·심링크를 보존하지 않고 0644 일반 파일로.
29. lib.rs:597 — 롤백 Bootout 뒤 프로세스 종료 대기 없이 옛 plist bootstrap(같은 포트 경합, KeepAlive로 회복).
30. gui/state.rs:1480 — 첫 실행 자동 설치 큐가 꺼낼 때 이미 설치된(사용자가 먼저 설치한) CLI를 건너뛰지 않고 다시 설치. 외부 설치가 잠금을 쥔 동안이면 큐 전체가 「다른 설치 진행 중」으로 실패하고 1회 기회 소진.
31. gui/state.rs:207-214 — `QUIT_INSTALL_GRACE` 「파생」이 platform 비공개 상수(`INSTALLER_KILL_GRACE`·`INSTALLER_DRAIN_DEADLINE`)를 `2 + 2`로 베낌. 시험도 숫자라 platform 값이 바뀌면 못 잡음.
32. gui/backend.rs:2924-2938 — `.server.json` 없는 진짜 옛 풀 서버가 401로 답하면 문구가 「이미 실행 중」에서 「다른 프로세스가 쓰고 있어」로 바뀜(동작은 안전).
33. commands.rs:1336-1340 — #51 `server --daemon --host H`가 이미 같은 host로 돌아도 거절(`.server.json`에 host 없음) — 「이미 실행 중」 확인 스크립트가 종료 1.
34. commands.rs:5083 — `install --config-dir X`는 `X/teamproxy-install.lock`, GUI·`cli install`은 기본 폴더 잠금이라 서로 못 막음. `uninstall --purge`가 잠금 파일을 남김.
35. commands.rs:472 — `KNOWN_NON_PASSTHROUGH_COMMANDS`가 dispatch와 따로 관리되고 일치 시험이 없음(새 명령이 한쪽에만 들어가면 다시 fail-open).
36. CLAUDE.md — 공용 BYOK 경로 우선순위(명시 → 환경 변수 → 풀 설정 폴더)와 #23 설치 잠금이 빠짐.
37. gemini_mcp/relay.rs:1727, 1845-1851 — #94 agy 정상 종료 뒤에도 출력 드레인을 200ms로 잘라 바쁜 기계에서 `plugin list --json`이 잘리면 `status_error` → 설치 안 됨으로 처리될 수 있음.
38. providers/agy.rs:992 — N-A5 `MAX_PARSED_RETRY_DELAY_MS` 30일 상한(안전 상한이나 실제 초기화가 30일 뒤면 일찍 풀렸다 다시 막힘). `shortcut:` 주석 권장.
39. account_manager.rs:4011-4050 — persister 없는 매니저(`start_proxy_server(cfg, None, ..)`)에서 회전 사슬이 끝없이 자람. 운영 호출처는 늘 `Some`이라 시험 경로만.
40. proxy.rs:6192 — N-C3 `meta_persister_applies_rapid_transitions_in_strict_schedule_order`는 고치기 전 코드에서 확률적으로만 실패(수정 자체는 맞음).

## 의심 (근거 부족 — 지적 목록에 넣지 않음)
- ego.rs:815, 964(#85) — EGO 실행을 프로세스 그룹째 `kill(-pgid)`. `ego-browser nodejs`가 브라우저 본체를 같은 그룹에 띄우면 취소·시간 초과 때 사용자 브라우저까지 죽는다. 실측 필요.
- gui backend.rs:5727(c25d0dc) — `refresh_if_installed_with`가 enabled를 안 보고 `agy plugin install`을 다시 돌림. agy가 꺼 둔 플러그인을 다시 켜는지는 외부 동작이라 미확인.
- warmup.rs:2176(#186) — `start_paused` + 실제 루프백 IO. 자동 시계 진행으로 바쁜 기계에서 흔들릴 수 있음.
- lib.rs:2426(4b969e0) — Windows canonicalize로 subst·네트워크 드라이브 경로가 바뀌어 옛 `.cmd`·표식과 비교가 어긋날 가능성(Windows 실측 필요).
- Gemini `daily_remaining == 0`이 에이전트·채팅 턴까지 막는 풀인지 근거 없음.

## 확인함 (주요)
- #65: proxy.rs 옛 사슬 자료 0건, 디스크·`.quota.json` 꼴 불변, 잠금 순서 persist_lock → ManagerState 하나(교착 없음), 사슬 키는 계정 id(제거·재추가·순서 무관), 재로그인 자격 증명은 채택되고 사슬 비움. 재현 시험 둘은 주입식·sleep 없음.
- #184·#185: hold도 계속 `check()`, 판 바뀔 때만 로그. SeqCst 쌍으로 Dekker 성립. cursor_h2 `active_streams`는 같은 Arc. `/teamproxy/status` 필드 추가만. #52 점검 실패 시 `cancel_upgrade_drain`으로 드레인 풀림(영구 정지 없음), 로그는 후보마다 1회.
- #175: macOS·Linux 상수는 설치기와 같은 원천. 무한 대기 없음. `real_lifecycle_invocations_are_never_refused` 유지.
- #23: OS 파일 잠금(flock/LockFileEx)이라 비정상 종료 뒤 영구 잠김 없음, 즉시 실패, 새 의존성 없음, `--json` `{"done":true,"ok":false,"error":"install_locked"}` 종료 1.
- #123: `disabled: true` 무변경, 비오류 안내 후 중계 계속, `gemini-relay-default.json` 무접촉.
- #133: 새 폴링·요청 없음(있는 2초 동기화의 `/teamproxy/status` 재사용), 옛 서버 응답에 `pendingUpgrade` 없으면 미표시.
- #71: 읽기 시 자동 변경 없음, 모르는 칸 보존(시험 red→green 직접 확인).
- 9aa4ca4: `/bin/ps`는 setuid라 남의 프로세스도 보임(옛 `kill -0` EPERM 오판 개선), 실행 실패 시 `kill -0` 대체, 비용 1.2ms/회.
- D-NEW-5: `--` 뒤 값을 읽어야 했던 호출처 없음, `run`/`resume`은 이 함수를 안 씀, `api` 위치 인자는 유지.
- #88 nonce 표식 Rust·JS 꼴 일치, 사용량은 결과 JSON 안이라 조기 반환으로 유실 없음. #82 격리 함수의 비시험 호출자 0. #57·#47·#40 JSON은 필드 추가만.

## 운영 상태 (깔리는 순간)
- ① 이미 쌓인 상태: **지적** — 사용자 지정 설정 폴더 서버의 BYOK 키 새로 생성(10), 사용자가 만든 `*.app.old-<hex>` 삭제(6), 옛 판에서 `RateLimited`로 남은 Gemini 계정 영구 후순위(13), 깨진 기본 중계 파일 복구 안내 없음(15). **확인함** — 옛 `.quota.json` `measuredAt` 없음은 대체 읽기, 옛 0644 마커는 다음 쓰기에 0600, 옛 `.server.json` supervision 없음은 환경 변수·조상 규칙, 옛 `teamproxy-gui.json` `pendingUpdatedNote`는 `extra` 보존, 남은 `install.lock`은 OS 잠금이라 무해.
- ② 두 번째 실행: **지적** — `relay default on` 반복 시 옵션 고착(15), 2초마다 같은 신원 확인 반복(8). **확인함** — 연속 교체 시 `pendingUpgrade` 갱신(`held_restart_updates_pending_upgrade_on_subsequent_swaps`), 사슬은 settle마다 None으로 재시작, uninstall 재실행 시 plist 끝까지 제거.
- ③ 순서 반대: **지적** — `stop` → `install` 실패 시 롤백이 서비스 기동(5), 수동 설치가 자동 설치 큐보다 먼저 끝나면 재설치(30), 다른 프로세스 턴이 기계 잠금을 먼저 잡으면 task 절단(14). **확인함** — 갱신·sync·쓰기 회차는 persist_lock·state 잠금으로 직렬화, GUI 설치 중 CLI 설치는 즉시 종료 1.
- ④ 외부 가정: `ps -o stat=`(실측 `Ss`, 없는 pid rc 1)·`launchctl list` 머리줄 일치는 **확인함**. launchd ThrottleInterval·systemd RestartSec는 설치기와 같은 상수라 **확인함**, Windows Task Scheduler `PT1M`은 숫자 복제(3)·Windows 미실측. `hdiutil`·`codesign`이 점 시작 임시 DMG에 동작한다는 가정은 미실측. Gemini `BOUNDED_CAP_DAILY` 의미·초기화 시각 근거 없음(의심).

## 정리
- 띄운 프로세스: 사본 `cargo test` 두 번(끝남). 남은 배경 프로세스 없음. 원래 폴더 무수정, 사본은 `git checkout`으로 원복.

```hc-findings
중간	crates/teamproxy-cli/src/commands.rs:1172	#52 새 실행 파일 점검이 드레인을 세운 뒤 돌아 점검 동안 새 요청 전부 503
중간	crates/teamproxy-cli/src/commands.rs:1071	원격 중계 경로는 원자적 드레인이 없고 점검 중 받은 연결이 전환 때 절단
중간	crates/teamproxy-platform/src/windows.rs:24	#175 Windows SUPERVISOR_RESTART_INTERVAL 60초가 PT1M 글자를 베낀 고정 숫자(지시 위반)
중간	crates/teamproxy-server/src/upgrade_watcher.rs:712	#185 진행 중 요청 때 드레인 되돌림·cancel 뒤 정상 처리 시험 없음
중간	crates/teamproxy-platform/src/macos.rs:396	#153 롤백이 bootout으로 내려 둔 서비스를 다시 bootstrap해 기동
중간	crates/teamproxy-platform/src/lib.rs:2726	#160 점 없는 <이름>.app.old-<hex> 사용자 백업까지 잔재로 삭제
중간	crates/teamproxy-platform/src/lib.rs:2507	#152 Homebrew·Nix를 ReadOnlyVolume으로 분류해 GUI MCP 등록 차단·안내 틀림
중간	crates/teamproxy-gui/src/backend.rs:1127	2초 동기화가 풀마다 ps·PowerShell 신원 확인 프로세스를 새로 띄움
중간	crates/teamproxy-gui/src/backend.rs:2482	#133 원격 풀에 새 판 대기·재시작 필요 오표시
중간	crates/teamproxy-core/src/byok.rs:285	#1 사용자 지정 설정 폴더 서버의 공용 BYOK 경로가 바뀌어 새 키 생성·기존 클라이언트 401
중간	crates/teamproxy-cli/src/commands.rs:5409	uninstall --purge가 TEAMPROXY_BYOK_CONFIG가 가리키는 다른 곳의 공용 BYOK 파일 삭제
중간	crates/teamproxy-cli/src/commands.rs:5764	두 번째 Ctrl-C exit(130)가 설치기를 고아로 남기고 설치 잠금을 풂
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:564	#98 후순위 계정이 초기화 시각이 지나도 스스로 복귀 못 함
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:43	#100 TASK_TIMEOUT이 기계 잠금 대기를 빼 전송 끝난 턴을 절단할 수 있음
중간	crates/teamproxy-core/src/gemini_mcp/relay.rs:471	relay default on 병합으로 계정·모델·강도를 자동으로 되돌릴 길이 사라짐
중간	crates/teamproxy-core/src/gemini_mcp/ego.rs:2803	성공해야 하는 대기에 NEVER_HAPPENS 배수 사용(하드 제약 5·testkit 계약 위반)
중간	crates/teamproxy-server/src/proxy.rs:6012	#65가 eb8ac24 시험 중간 기대값을 바꾸고 단언을 지움(지휘 지시 위반·보고서와 다름)
낮음	crates/teamproxy-core/src/byok.rs:180	enable 결과 minUsableAccounts가 실제 유효값 대신 상수 1
낮음	crates/teamproxy-core/src/byok.rs:166	옵션만 바꾸는 /byok/enable 호출도 풀의 명시 minUsableAccounts를 지움
낮음	crates/teamproxy-server/src/proxy.rs:1838	Dekker 경합 때 되돌려진 드레인의 원인 요청이 헛 503
낮음	crates/teamproxy-cli/src/commands.rs:1174	점검 중 온 SIGTERM을 보지 못하고 전환으로 진행
낮음	crates/teamproxy-server/src/lifecycle.rs:795	감독 재시작 유예가 종료 뒤 토큰 저장 대기를 덮지 못함·10초 숫자 복제
낮음	crates/teamproxy-platform/src/linux.rs:586	유예 연장 뒤 SIGKILL 직전 신원 재확인 없음·Windows는 부드러운 드레인 미적용
낮음	crates/teamproxy-cli/src/commands.rs:1018	초기 지문이 설정 읽기 뒤에 찍혀 맨 위가 아님
낮음	crates/teamproxy-cli/src/commands.rs:7884	CLI 시험이 실제 ~/.config/teamproxy/locks에 잠금 파일 생성
낮음	crates/teamproxy-platform/src/windows.rs:38	creation_flags 덮어쓰기로 CREATE_NEW_PROCESS_GROUP 소실
낮음	crates/teamproxy-platform/src/linux.rs:911	/bin/bash 없는 배포판에서 PATH bash보다 /bin/sh를 먼저 선택
낮음	crates/teamproxy-platform/src/macos.rs:214	#153 복원 plist가 원본 권한·심링크를 보존하지 않음
낮음	crates/teamproxy-platform/src/lib.rs:597	롤백 Bootout 뒤 종료 대기 없이 옛 plist bootstrap
낮음	crates/teamproxy-gui/src/state.rs:1480	자동 설치 큐가 이미 설치된 CLI를 재설치·잠금 충돌 시 1회 기회 소진
낮음	crates/teamproxy-gui/src/state.rs:207	QUIT_INSTALL_GRACE 파생이 platform 상수를 숫자로 베낌
낮음	crates/teamproxy-gui/src/backend.rs:2924	옛 풀 서버 401 응답 때 다른 프로세스 점유 문구로 바뀜
낮음	crates/teamproxy-cli/src/commands.rs:1336	server --daemon --host가 같은 host로 실행 중이어도 거절
낮음	crates/teamproxy-cli/src/commands.rs:5083	--config-dir 설치 잠금 위치가 GUI와 달라 서로 못 막음·purge가 잠금 파일 남김
낮음	crates/teamproxy-cli/src/commands.rs:472	KNOWN_NON_PASSTHROUGH_COMMANDS와 dispatch 일치 시험 없음
낮음	CLAUDE.md:1	공용 BYOK 경로 우선순위와 설치 잠금 동작이 빠짐
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:1727	agy 정상 종료 뒤 출력 드레인을 200ms로 잘라 plugin list가 잘릴 수 있음
낮음	crates/teamproxy-core/src/providers/agy.rs:992	429 지연 30일 상한에 shortcut 주석 없음
낮음	crates/teamproxy-core/src/account_manager.rs:4011	persister 없는 매니저에서 회전 사슬이 끝없이 자람
낮음	crates/teamproxy-server/src/proxy.rs:6192	N-C3 시험이 고치기 전 코드에서 확률적으로만 실패
```
