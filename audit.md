# 감사 atpsvwb-zrvil9 — teamproxy-polish-cli-plat-gui @ d6144d23be574728239c9bef1d29a2170a2f66d6 (읽기 전용, 1차)

감사자: Claude Opus 5.5 (지휘 xhigh 세션 + 영역별 opus-worker high 4개: 플랫폼·CLI·GUI·xtask). 범위 `origin/main...d6144d2` (28파일, +5364/−1922).
판정: **높음 0 · 중간 6 · 낮음 38** — 중간 6건을 고친 뒤 착지.

## 돌린 것 (읽기 사본 `/home/ciner/.hctmp.noindex/s6dKbq/rc`, 같은 커밋)
- `cargo test -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui -p xtask -p teamproxy-core -p teamproxy-server` (전체 실행, load avg 23 아래): `cli_integration::daemon_server_honours_port_override_and_reports_early_exit` 1건 실패(1288행, 「서버가 포트 39467에서 6초 안에 응답하지 않았습니다」). 단독 재실행 2회는 2.2초로 통과 → 부하 의존 불안정(낮음 L1). 나머지 시험 통과. 영역별 재실행: platform 56, cli 36+18, gui 57, xtask 15 모두 통과.
- `cargo clippy --workspace --all-targets -- -D warnings` exit 0. `cargo check -p teamproxy-platform --target x86_64-pc-windows-msvc` 통과.
- 하드 제약: 레거시 스크립트 0, Cargo.lock 새 패키지 0(gui가 기존 `tracing`·`tracing-subscriber`를 씀, platform `rand`가 windows 전용 → 공용으로 이동), openssl/native-tls/aws-lc 0, platform 크레이트 밖 OS `#[cfg]` 0.
- 새 시험이 옛 코드에서 실패하는지: `git archive origin/main` 사본에 새 `cli_integration.rs`를 붙여(새 API `file_is_private` 한 줄만 `None`으로 바꿈) 실행 → **6건 실패**(json_after_double_dash…, doctor_runs_read_only…, full_uninstall_removes_the_teamproxy_link…, gateway_multicall_add_presets…, cli_binary_json_commands…, daemon_server_honours_port_override…). 시험이 변경을 실제로 잡는다.
- 재현 프로세스: 전체 시험 중 NotReady 뒤 늦게 뜬 데몬 1개(pid 1940824, 임시 HOME이 지워진 뒤 18초 늦게 bind)가 남아 정확한 pid로 끝냄. 다른 감사자 프로세스도 모두 정리됨을 확인.

## 자체 점검(precheck) 대조
- 대체로 사실. 다만 「`service_uninstall` 실패 전파 — 호출자 CLI `cmd_uninstall`은 오류를 보고하니 안 고쳐도 됨」은 틀림: CLI는 유닛이 설치되지 않아도 기본 설정 풀마다 `service_uninstall`을 부르므로, 실패 전파가 그대로 uninstall 실패가 된다(M1). GUI는 `installed`일 때만 불러 영향 없음 — 이웃 판정이 두 호출자를 구별하지 않았다.
- 「`remove_multicall_link` 호출자 같이 고칠 것 없음」: GUI 설치 쪽 자체 링크는 CLI `plan_self_link`를 쓰지 않고 따로 판단해 실물을 지운다(M3). 지시문 「중복 완전 제거」와도 어긋남.

## 중간 (착지 전 고칠 것)

**M1 [중간] crates/teamproxy-platform/src/linux.rs:234-243 — systemctl·사용자 버스가 없는 리눅스에서 `teamproxy uninstall`이 6개 풀 모두 실패 (회귀)**
- 무엇: `disable --now`가 실패하면 `unit_load_state(label)?`를 부르는데, systemctl이 없거나(`.output()` 오류) 사용자 버스가 없으면(`show` 실패) 그 오류가 그대로 반환된다. CLI `cmd_uninstall`(commands.rs:4279-4282)은 유닛이 없어도 기본 설정 풀이면 `service_uninstall`을 부른다(`service_owns_config`가 유닛 없음 → 기본 설정으로 봄). 옛 코드는 실패를 무시해 성공했다. `--cli-only` musl 패키지가 겨냥하는 lucy 같은 SSH 서버·WSL·컨테이너가 바로 이 환경이다.
- 재현(임시 HOME, 아무것도 설치 안 함):
  - `env -i HOME=$T PATH=/nonexistent teamproxy uninstall --json` → `"ok":false`, 6개 풀 모두 `"failed to run systemctl --user disable --now"`
  - `env -i HOME=$T PATH=/usr/bin:/bin teamproxy uninstall --json` → `"ok":false`, `"systemctl show teamclaude failed: Failed to connect to bus: No medium found"` ×6
- 고치는 방향: 유닛 파일(`unit_path`)이 없으면 systemctl 실패(실행 불가·버스 없음)를 부재로 보고 성공 처리하고, 유닛 파일이 있을 때만 전파. 또는 CLI도 GUI처럼 `service_status(..).installed`일 때만 부른다. 「유닛 없음 + systemctl 없음/버스 없음」 시험 추가(명령 실행을 주입 가능하게 하거나 PATH 비운 통합 시험).

**M2 [중간] crates/teamproxy-platform/src/linux.rs:186-189 · macos.rs:307-310 — OS 서비스로 도는 데몬의 로그가 0600/0700이 아님 (지시문 1-2 「데몬 로그 … 파일 0600 생성·기존 파일 0600 보정」 미충족)**
- 무엇: `open_private_log_file`은 lifecycle 직접 실행 경로(server/lifecycle.rs:244)에서만 쓰인다. `service_install`은 로그 폴더를 평범한 `fs::create_dir_all`(0755)로 만들고, 파일은 systemd `StandardOutput=append:` / launchd `StandardOutPath`가 umask 022로 0644로 만든다. 설치형(서비스) 데몬이 주 운영 경로인데 여기만 빠졌고, 옛 0644 로그도 보정되지 않는다(① 옛 상태).
- 근거: `grep -n "UMask\|Umask\|open_private_log_file"` → platform 정의와 lib.rs 시험뿐, 서비스 경로 호출 0.
- 고치는 방향: `service_install`에서 `open_private_log_file(&config.log_path)`로 폴더·파일을 미리 만들고 보정(append는 기존 권한 유지), 유닛에 `UMask=0077`, plist에 `Umask` 63 추가. 렌더 시험에 UMask 줄 확인.

**M3 [중간] crates/teamproxy-gui/src/backend.rs:3176-3191 (`self_link_needed`) — GUI 설치가 `~/.local/bin/teamproxy` 실물 바이너리를 지우고 링크로 바꿈 (지시문 「실물 보호」·「중복 완전 제거」 위반)**
- 무엇: CLI는 `plan_self_link`(commands.rs:4043-4053)로 실물 파일이면 `KeepExistingBinary`로 두는데, GUI는 「같은 폴더 + 이름 teamproxy」만 보는 별도 규칙을 새로 만들었다. GUI가 고른 CLI(`find_teamproxy_cli_bin`, 옆 폴더 우선 — 예: .app 번들 안 CLI)가 `bin_dir` 밖이면 `create_multicall_link` → `plan_multicall_link`가 `Replace`(platform lib.rs:771-774) → linux.rs:546 `fs::remove_file`로 실물을 지우고 심볼릭 링크를 만든다. 사용자가 tar.gz로 `~/.local/bin`에 풀어 둔 CLI(다른 판일 수 있음)가 조용히 사라진다.
- 고치는 방향: `plan_self_link`/`self_link_removable`을 platform(또는 core)으로 옮겨 CLI·GUI가 같이 쓰고, 실물이면 건너뛰고 결과 문구에 알림. 「실물 보존」 GUI 쪽 시험 추가. Windows는 `teamproxy.cmd`를 검사해야 한다(L29 참조).

**M4 [중간] crates/teamproxy-gui/src/backend.rs:2858-2925 (`remote_set_enabled`) — 지시문 회귀 시험 「GUI `remote_set_enabled` `allow_logins`」이 없음**
- 무엇: 시험은 파서 `parse_tailscale_self_login`과 목록 편집 도우미뿐이다. 「비었을 때만 tailscale 조회」「감지 실패 시 serve·설정 무변경 + 명확한 오류」「잠금 안에서 여전히 비었을 때만 등록」 흐름 자체는 시험이 없다. views/remote.rs:262 `empty_allow_list_is_shown_as_blocking_not_unrestricted`는 상수 문자열 포함만 보는 동어반복 시험이다.
- 고치는 방향: tailscale 실행(status/serve)을 주입 가능한 seam으로 빼고(server lifecycle `LifecycleOps`처럼) 임시 설정으로 감지 실패·이미 등록됨·등록 성공 3장면 시험.

**M5 [중간] crates/teamproxy-cli/src/commands.rs:756-785 (`start_daemon_server`) + core/lifecycle.rs:195-206 — `server --daemon --port/--host`가 서비스·레거시 계획에서 무시되고 6초 뒤 NotReady로 실패 (회귀)**
- 무엇: 공용 `restart_local_server_with`로 넘기면서, 설치·활성 OS 서비스(또는 레거시)가 이 설정을 맡으면 `plan_restart`가 `Service`/`Legacy`를 골라 서비스를 재시작한다. 그런데 기다리는 포트는 `launch.port_override`(lifecycle.rs:622 `new_port`)다. 서비스를 `stop`으로 내린 뒤 `teamclaude server --daemon --port 4000` → 서비스가 설정 포트로 다시 뜨고, 4000을 6초 기다리다 오류로 끝난다(부작용으로 서비스는 떠 있음). 옛 코드는 4000에 데몬을 띄웠다. `restart --port`도 옛판은 서비스 경로에서 덮어쓰기를 무시하고 성공, 지금은 오류.
- 근거: 코드 경로(plan_restart 202행, lifecycle.rs 630-646 Service/Legacy 분기가 `new_port`로 wait_ready). 실제 서비스 설치로는 재현하지 않음(추정 표시 — 코드 경로는 명확).
- 고치는 방향: 덮어쓰기(`--port`/`--host`)가 있고 계획이 Service/Legacy면 처음부터 거절·안내하거나, `start_daemon_server`는 덮어쓰기가 있을 때 Daemon 계획만 쓴다. 가짜 ops로 「서비스 계획 + 포트 덮어쓰기」 단위 시험.

**M6 [중간] crates/teamproxy-cli/src/commands.rs:544-560 (`apply_mode_switch`) — `remote use`/`use --off`가 모드가 그대로여도 서버를 재시작하고, 확인 안 되는 포트 소유자가 있으면 설정은 바뀐 채 exit 1**
- 무엇: `probe_local_server(...).running()`은 포트만 열려 있어도 참이고, 바뀐 것이 있는지 비교하지 않는다. CLI 감사자 재현: 이미 로컬 모드에서 `use --off` 반복 → 매번 `"applied":"restarted"`, pid 2066195 → 2066412 → 2066728(진행 중 요청이 드레인·재시작됨, ② 두 번째 실행). 같은 포트를 다른 설정의 서버가 쥐고 있으면 재시작이 `UnownedPortHeld`로 `restart_failed` + exit 1(설정은 이미 저장됨).
- 시험: `remote use`/`--off` 뒤 실제 재시작·`remote token` `applied` 칸을 보는 통합 시험이 없고, `ModeSwitch` 단위 시험(commands.rs:4780~)은 enum·라벨 대응만 본다.
- 고치는 방향: `atomic_config_update` 앞뒤 `client`가 같으면 `ConfigOnly`; 재시작은 이 설정의 확인된 서버(`verified_pid`)가 있을 때만, 확인 안 되는 소유자는 안내만. 릴레이→로컬→로컬 순서 통합 시험.

## 낮음 (나중에)

공통·수명주기
- L1 crates/teamproxy-cli/tests/cli_integration.rs:1288 · server/lifecycle.rs:655-666 — 데몬 시험이 부하에서 6초 준비 시한에 걸려 실패(재현 1회, 단독 2회 통과). NotReady 뒤에도 자식은 `detach`되어 결국 떠서, 기록 없는 고아 데몬이 남는다(실측: 시험 임시 폴더가 지워진 뒤 18초 늦게 bind, 「Failed to write server state file」). 옛 판부터 있던 「시한 초과 뒤 자식 방치」지만 새 시험이 같은 일을 세 번 연속 해 노출이 커졌다. 방향: 시험은 시한을 늘리거나 실패 시 남은 pid 정리, 운영은 NotReady면 확인된 자식을 끝내거나 「아직 시작 중」으로 보고.

platform
- L2 linux.rs:877-878 · macos.rs:966-967 — `single_instance_socket_path(...)?`가 `try_lock()`보다 먼저라, 소켓 경로 실패 시 GUI(main.rs:87-90)가 경고만 하고 단일 인스턴스 보호 없이 뜬다.
- L3 같은 곳 — 알림 소켓 경로가 바뀌어(옛 `dir/<app>.sock` → `teamproxy-run/…`/`$XDG_RUNTIME_DIR`) 옛 판 GUI가 떠 있을 때 새 판 GUI는 알림을 못 보내고 조용히 끝남(업데이트 직후 1회, ① 옛 상태). 옛 `.sock` 파일도 남음.
- L4 macos.rs:262-281 → commands.rs:900 / backend.rs:2224 — `restart_legacy_services`가 Bootout만 한 라벨까지 돌려줘 「옛 서비스 …teambuild를 재시작했습니다」로 잘못 표시.
- L5 windows.rs:492-499 — Windows `remove_multicall_link`는 이름만 맞는 `<alias>.cmd`를 내용 확인 없이 지움(Unix는 symlink만). Unix도 링크 대상은 안 봄.
- L6 windows.rs:394-405 — `current_user_sid`가 `OnceLock`에 `None`도 캐시해, whoami 일시 실패 한 번이면 GUI 프로세스 수명 내내 비밀 파일 저장 불가.
- L7 lib.rs:563-577 · macos.rs:315-335 — 설치 롤백이 이번 실행이 건드리지 않은 이전 정상 plist까지 Bootout·삭제할 수 있음(WritePlist 실패 시). WaitExit 시간 초과 뒤 옛 서비스 재bootstrap이 아직 살아 있는 옛 프로세스와 포트 경합(추정).
- L8 lib.rs:657-693, 1237-1310 — lib.rs에 `#[cfg(any(target_os…, test))]` 4개·시험용 `#[cfg(unix)]` 5개 추가. CLAUDE.md 글자(「{macos,linux,windows}.rs에만」)와 어긋나나 origin/main lib.rs에도 같은 꼴 11개 — 규칙 문구 정리 또는 이동은 지휘 판단.
- L9 linux.rs:1046, 1054 — `uninstall_ignores_a_failed_disable_only_for_an_unknown_unit`는 `== "not-found"` 확인에 가깝고 실패 전파·is-active 막음·버스 없음은 미시험(M1이 빠져나간 이유). `single_instance_socket_parent_is_private`는 도우미만 보고 실제 경로 함수의 거부는 미시험.
- L10 lib.rs `private_temp_root()` = `~/.config/tmp` — teamproxy 전용이 아닌 공용 이름이라 `create_private_dir_all`이 기존 폴더를 0700으로 바꿈(지시문대로지만 다른 앱 폴더일 수 있음). `~/.config/teamproxy/tmp` 같은 전용 이름 권장.

CLI
- L11 commands.rs:1641-1653 — `codex_cli_login`이 `spawn_blocking` JoinError(`?`)·Ctrl-C로 끝나면 `codex-login-*`(auth.json 포함) 폴더를 지우지 않음(0700이라 타 사용자 노출은 없음). GUI는 `TempDirGuard`가 있음 — Drop 가드로 맞추기.
- L12 doctor.rs:289 — (c)가 `loaded || running`만 봐서, `stop`으로 내려간 레거시 plist가 새 서비스와 같이 있어도 「정상」(다음 로그인 때 포트 충돌).
- L13 doctor.rs:630-635 — (e) 인증 오류는 실행 중 서버 응답에서만 보이는데, 서버가 꺼져 있으면 「조치 필요 없음」만 나오고 「확인 불가」 안내가 없음.
- L14 doctor.rs:584 (+ dispatch `config_error`) — 설정 JSON 오류가 `invalid JSON`뿐(줄·칸 없음). 값 누설 없음은 확인.
- L15 commands.rs:794, 1185, 4007, 4095, 4108, 4128, 4197, 4242, 4343, 4381 — `redact_log_line` 미적용 오류 경로가 남음(주로 경로·파일 오류라 노출 가능성 낮음, 지시문 「CLI 오류 출력」 전부와는 차이).
- L16 commands.rs:4064-4073, 4305, 4313 — 텍스트 모드에서 `kept_existing_binary` 미안내, uninstall 링크 삭제 `"error"`가 실패 집계 제외, 일부 풀만 설치 후 그 풀 제거 시 자체 링크가 영영 남음.
- L17 commands.rs:4043-4053 — Windows에서 `plan_self_link`가 `bin_dir\teamproxy`를 보지만 실제 shim은 `teamproxy.cmd`라 실물 보호가 작동하지 않음.
- L18 commands.rs:660, 768, 1263 — `probe_running_server`가 확인 안 된 포트 소유자에게도 `x-api-key`를 보냄(768은 새 호출). 공용 수명주기 원칙(확인된 서버에만 키)과 어긋남.
- L19 doctor.rs:696 — Windows shim 내 경로가 `cmd_quoted` 이스케이프라 `%` 등 포함 경로에서 「다른 실행 파일」 거짓 경고(추정).
- L20 cli_integration.rs (doctor 시험) — 읽기 전용 확인이 `cfg_dir`·byok 파일 비교뿐(HOME 전체·로그 폴더·`~/.config/tmp` 미확인). 감사자 실측 HOME 전체 find 비교는 변화 0.

GUI
- L21 backend.rs:2182, 2283 — 서버 시작·재시작이 서비스·레거시 계획에도 CLI 바이너리를 요구(못 찾으면 실패). 옛 `server_start`의 서비스 실패 → 데몬 대체도 사라짐(공용 규칙 따른 의도일 수 있음).
- L22 backend.rs:832, 3110, 3131 — `pool_effective_port`가 pid 생존만 보고 신원 미확인, 공용 `local_server_port`와 같은 규칙이 중복.
- L23 backend.rs:390 — `server_log_path`가 server lifecycle(lifecycle.rs:244)의 로그 경로 규칙을 따로 적음 — 공용 함수 하나로.
- L24 state.rs:1325 — `SubmitRemoteAllowLogin`이 결과 전에 입력칸을 비워, 중복·저장 실패 시 입력값 소실.
- L25 state.rs:1332 · views/remote.rs:53 — 허용 로그인 삭제 확인 없음(공유 켜진 채 마지막 로그인 삭제 → 즉시 전부 403), 공유가 꺼져 있어도 「403 차단」 경고 표시.
- L26 backend.rs:3001 — `normalize_allow_login`이 대소문자 유지, 서버는 정확 비교(remote.rs:268) → 대문자 입력은 조용히 계속 차단(추정).
- L27 state.rs:1249 · views/byok.rs:295 — 공용 BYOK 끄기 확인 없음, 「개별로 켠 풀은 그대로 유지」 문구가 풀 자체 키 없는 풀에는 틀림(`normalize_byok_config_with_shared`에서 꺼짐).
- L28 backend.rs:536-563 — `autostart_active_pool_servers` 시작 실패가 `Ok` 문자열로 성공 토스트에 실리고 `redact_log_line`도 안 거침.
- L29 state.rs ~694 — 모달 안 `LoginFlowState::Error` 문구는 `push_toast`를 안 거쳐 비밀 가리기 미적용.
- L30 modals.rs:224, 260 — 가져오기·API 키 제출 진행 중에도 브라우저 탭 Enter·버튼이 바쁨을 안 봐 진행 작업이 중단되고 「가져오는 중」 문구가 남음.
- L31 state.rs:1358 — 다른 풀로 바꾼 뒤 늦게 온 연결 성공(③ 순서 반대)이 새 풀의 입력 중 토큰을 지움.
- L32 backend.rs:3301 — uninstall이 `service_status(..).ok()`로 조회 실패를 삼켜 서비스 중지·제거를 건너뛰고도 「제거」 보고(지시문 7 「실패를 삼키지 않고」와 어긋남, 조회 실패 자체는 드묾).

xtask
- L33 package.rs:802-823 — 데스크톱 전체 패키지에서 `--target`(GUI)과 `--cli-target`(CLI) 아키텍처 일치를 검사하지 않음(x64 이름 아카이브에 arm64 CLI 가능, 잘못 쓸 때만).
- L34 package.rs:773, 851, 876-879 — 아카이브를 최종 이름에 바로 써서 실패 시 잘린 `TeamProxy-<현재판>-…`이 남고 다음 `SHA256SUMS.txt`에 들어감. 공증 거절된 DMG도 정식 이름으로 남음(옛 판부터, 체크섬만 원자화됨).
- L35 package.rs:836-846, 767-768 — 호스트 OS 확인이 없어 맥에서 타깃 없이 `package-linux --cli-only` 시 Mach-O를 linux 이름으로 묶음.
- L36 package.rs:818 — `--cli-target <musl>` 전체 패키지 이름이 일반 전체 패키지와 같아 서로 덮어씀.
- L37 main.rs:8-18, 46-48 — 값 없는 `--cli-target`(조용히 호스트 glibc), 모르는 플래그(`--cli_only`) 무시.
- L38 package.rs:135, 272-273, 324-350, 514-517, 837-846 — 공증 사전 검사가 키체인 프로필은 이름 존재만·`xcrun`/`codesign`/`hdiutil`·musl 타깃 설치 미확인, 실패 안내 문구가 프로필 인증에도 `--key …` 형식, `"AppIcon.icns"` 글자가 `icons::APP_ICNS` 대신 남음, `verify_signed_team`의 stdout+stderr 합치기는 시험 없음(순수 함수로 떼면 「stderr에만 TeamIdentifier」 시험 가능). (staple-macos 기본 경로·사전 출시판 접두어 겹침은 옛 판·추정이라 생략)

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태:
  - 옛 0644 로그: 데몬 경로는 보정함(시험 `private_log_file_is_created_private_and_tightens_an_existing_one`). 서비스 경로는 보정 안 함 → **지적 M2**.
  - 옛 판 GUI가 떠 있음: 잠금 경로가 같아 중복 실행은 막지만 알림이 못 감 → **지적 L3**.
  - `allow_logins`가 빈 채 켜진 옛 원격 설정: 경고 상자와 추가 UI가 보이지만 자동 등록은 「켤 때」만 함. 확인함 — 의도된 범위.
  - 옛 `.quota.json`(새 칸 없음): 기본값으로 처리. 확인함(GUI 시험).
  - 실물 `~/.local/bin/teamproxy`: CLI는 보존(시험 `full_uninstall_removes_the_teamproxy_link_but_never_a_real_binary`), GUI 설치는 지움 → **지적 M3**.
  - systemd 없는 기계: uninstall 실패 → **지적 M1**(재현).
  - dist의 옛 산출물: 체크섬이 현재 판 접두어로 거름. 확인함(시험). 실패한 아카이브는 섞여 들어감 → **지적 L34**.
- ② 두 번째 실행:
  - install 두 번 → `already_target`(시험).
  - `server --daemon` 두 번 → 「이미 실행 중」(통합 시험 3단계).
  - stop 두 번 → `not_running` exit 0(CLI 감사자 재현).
  - 체크섬 두 번 → 교체됨(시험).
  - `remote use --off` 두 번 → 불필요한 재시작 → **지적 M6**.
- ③ 순서 반대:
  - 늦게 뜬 데몬(NotReady 뒤) → 기록 없는 고아 → **지적 L1**(실측).
  - 늦게 온 GUI 연결 결과가 다른 풀 입력을 지움 → **지적 L31**.
  - 진행 중 모달 Esc 뒤 결과 도착 → seq로 버림. 확인함(GUI 감사).
- ④ 외부 도구 가정:
  - systemctl: 이 기계에서 읽기 조회(없는 유닛)로 확인. `show` → not-found rc 0, `disable` → rc 1, 버스가 없으면 둘 다 rc 1 → M1의 근거.
  - tailscale `status --json`: 이 기계 실제 출력의 칸 이름(`Self.UserID` 숫자, `User` 문자열 키, `LoginName`)과 파서가 맞음. 확인함.
  - Windows `schtasks` 부재 판별: 지역화 문구 대신 `Get-ScheduledTask` 표식을 씀. 확인함(코드). 실제 Windows에서는 돌려 보지 않았음.
  - `codesign -dv`의 TeamIdentifier는 stderr로 나오는데, 코드가 stdout과 stderr를 합쳐 검사함. 확인함(코드). 실행 시험은 없음 → L38.
  - musl 타깃 CLI 의존성에 C 빌드 크레이트 없음: xtask 감사자가 `cargo tree`로 확인.

## 확인함 (지적 없음, 요약)
- **plan_restart_legacy·WaitExit·롤백:**
  - plan_restart_legacy는 풀마다 하나만 고르고(우선순위 running > loaded > 첫 plist), 나머지는 Bootout만 함. 로드 안 된 plist에 Enable 없음.
  - Bootout 뒤 WaitExit가 붙음(stop·install 모두).
  - retire 중간 실패 시 실행한 단계만 역순으로 되돌리고, 설치 실패 때는 자기 잡 Bootout과 plist 삭제를 먼저 함(시험).
- **인젝션 차단:**
  - systemd: 제어문자 거부, `%`→`%%`(Description·StandardOutput·StandardError 포함), `$`→`$$`, C식 따옴표 처리.
  - `.desktop` Exec=: 규격 순서대로 이스케이프.
  - `.cmd`: DisableDelayedExpansion, `""`, `%%`.
  - `.vbs`: `"`·`%` 거부.
  - chcp 파싱.
- **Windows 비밀 파일:** 빈 임시 파일을 만든 직후 ACL을 걸고, 실패하면 임시 파일을 정리한 뒤 오류로 끝냄. `parse_whoami_sid` CSV 처리, taskkill 뒤 2초 대기, PowerShell UTF8·UTC 처리, 옛 토큰 호환.
- **비공개 폴더 헬퍼:** `create_unique_private_dir`(CSPRNG 128비트, 비재귀, 0700), `is_private_dir_of`(심볼릭 링크 거부·소유자·권한 확인).
- **CLI 공용 수명주기 교체:** pid 검증, 남이 쥔 포트 즉시 거절, 릴레이 포트 확인, SIGHUP은 확인된 pid에만.
- **CLI 오류·출력 계약:** `--json` 오류 `done:true`, `--` 뒤 `--json` 무시, `TEAMCLAUDE_*` 제거, Gateway 작은따옴표 이스케이프(fish도 같음), `type:"api"`.
- **statusline·main.rs:** width 0 처리, Ultra 패딩, RwLock poison 복구, 남은 `.unwrap()` 0. `server`만 info 로그.
- **doctor:** HOME 전체 무변경, 토큰·키 노출 0, (a)~(f) 출력, 종료 코드.
- **account_manager:** `quota_stale_after_ms`가 옛 식과 같음.
- **GUI:** 공용 수명주기 사용, `RestartRequired` 안내, `enrich_oauth_input`, `source:"reauth"`, Codex 임시 폴더 0700과 정리, `spawn_blocking` JoinError 보고, 오류 토스트 마스킹, 게이지 라벨 6종, 오프라인 칸 이름(camelCase 일치), Gateway 0 나누기 방지, 배지, radius 8, 재인증 버튼과 제거 숨김 조건, abortable 제출, `cfg.client.is_some()`, 공용 BYOK 토글, 로그 경로 복사, Esc·Enter, tracing 초기화, GUI 크레이트 OS cfg 0.
- **xtask:**
  - `build_release_bin` 산출물 경로.
  - `--cli-only` 이름: arch를 타깃 triple에서 뽑고 musl이면 `-musl` 표기.
  - 공증 fail-fast와 키체인 프로필 우선, SigningConfig로 unwrap 제거.
  - TeamIdentifier 검사를 바이너리·.app·DMG·staple 진입 시 모두 하고 `not set`·줄 없음·22SPZTUMWM이면 실패.
  - 체크섬 원자 저장, zip `io::copy`, REQUIRED_ICONS ↔ icons.rs 상수.
- **범위 밖 파일**(theme.rs·icons.rs·server lifecycle.rs·account_manager.rs·Cargo.toml): 모두 지시문 항목을 구현하는 데 필요한 최소 변경이고, 동작 변화는 의도한 것뿐.

```hc-findings
중간	crates/teamproxy-platform/src/linux.rs:234	systemctl·사용자 버스 없는 리눅스에서 uninstall이 6개 풀 모두 실패(회귀, 재현)
중간	crates/teamproxy-platform/src/linux.rs:186	OS 서비스 경로 데몬 로그가 0644·폴더 0755 — 비공개 로그 헬퍼·UMask 미적용(macos.rs:307 동일)
중간	crates/teamproxy-gui/src/backend.rs:3178	GUI 설치가 bin_dir의 실물 teamproxy 바이너리를 지우고 링크로 바꿈 — CLI plan_self_link 중복·불일치
중간	crates/teamproxy-gui/src/backend.rs:2858	remote_set_enabled allow_logins 자동 등록 흐름 시험 없음(지시문 회귀 시험 요구)
중간	crates/teamproxy-cli/src/commands.rs:756	server --daemon --port/--host가 서비스·레거시 계획에서 무시되고 NotReady 실패(회귀)
중간	crates/teamproxy-cli/src/commands.rs:544	remote use/--off가 모드 무변경에도 재시작, 확인 안 되는 포트 소유자면 exit 1 — 통합 시험 없음
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1288	데몬 시험이 부하에서 6초 시한 실패, NotReady 뒤 고아 데몬 남음
낮음	crates/teamproxy-platform/src/linux.rs:877	소켓 경로 실패가 잠금 판정보다 먼저 나 단일 인스턴스 보호 없이 GUI 실행
낮음	crates/teamproxy-platform/src/linux.rs:877	알림 소켓 경로 변경으로 옛 판 GUI가 떠 있으면 새 GUI가 조용히 종료
낮음	crates/teamproxy-platform/src/macos.rs:262	restart_legacy_services가 Bootout만 한 라벨도 재시작했다고 보고
낮음	crates/teamproxy-platform/src/windows.rs:492	Windows remove_multicall_link가 이름만 맞는 .cmd를 내용 확인 없이 삭제
낮음	crates/teamproxy-platform/src/windows.rs:394	current_user_sid가 실패(None)도 캐시해 프로세스 수명 내내 비밀 저장 불가
낮음	crates/teamproxy-platform/src/lib.rs:563	설치 롤백이 이전 정상 plist까지 Bootout·삭제할 수 있음
낮음	crates/teamproxy-platform/src/lib.rs:657	lib.rs에 OS cfg 추가 — CLAUDE.md 글자와 어긋남(기존 관례)
낮음	crates/teamproxy-platform/src/linux.rs:1046	uninstall·소켓 경로 시험이 도우미만 확인(실패 전파·버스 없음 미시험)
낮음	crates/teamproxy-platform/src/lib.rs:1008	private_temp_root가 공용 이름 ~/.config/tmp를 0700으로 바꿈
낮음	crates/teamproxy-cli/src/commands.rs:1641	codex 로그인 임시 폴더가 JoinError·Ctrl-C 시 정리 안 됨(auth.json 잔존)
낮음	crates/teamproxy-cli/src/doctor.rs:289	doctor (c)가 로드 안 된 레거시 plist 충돌을 놓침
낮음	crates/teamproxy-cli/src/doctor.rs:630	doctor (e)가 서버 꺼짐 시 인증 상태 확인 불가를 안내하지 않음
낮음	crates/teamproxy-cli/src/doctor.rs:584	설정 JSON 오류 문구에 줄·칸 정보 없음
낮음	crates/teamproxy-cli/src/commands.rs:794	redact_log_line 미적용 오류 출력 경로가 남음
낮음	crates/teamproxy-cli/src/commands.rs:4313	자체 링크 kept_existing_binary 미안내·링크 삭제 오류 미집계·부분 제거 시 링크 잔존
낮음	crates/teamproxy-cli/src/commands.rs:4043	Windows에서 plan_self_link가 teamproxy.cmd를 보지 않아 실물 보호 무력
낮음	crates/teamproxy-cli/src/commands.rs:768	probe_running_server가 확인 안 된 포트 소유자에게 프록시 키 전송
낮음	crates/teamproxy-cli/src/doctor.rs:696	Windows shim 경로 이스케이프로 doctor 거짓 경고 가능(추정)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:488	doctor 읽기 전용 시험이 cfg_dir·byok만 비교(HOME 전체 미확인)
낮음	crates/teamproxy-gui/src/backend.rs:2182	서버 시작·재시작이 서비스 계획에도 CLI 바이너리 요구
낮음	crates/teamproxy-gui/src/backend.rs:832	pool_effective_port가 신원 미확인·공용 local_server_port와 규칙 중복
낮음	crates/teamproxy-gui/src/backend.rs:390	server_log_path가 lifecycle 로그 경로 규칙을 따로 적음
낮음	crates/teamproxy-gui/src/state.rs:1325	허용 로그인 입력이 결과 전에 지워져 실패 시 값 소실
낮음	crates/teamproxy-gui/src/views/remote.rs:53	허용 로그인 삭제 확인 없음·공유 꺼짐에도 403 경고
낮음	crates/teamproxy-gui/src/backend.rs:3001	normalize_allow_login 대소문자 유지로 대문자 입력은 계속 차단(추정)
낮음	crates/teamproxy-gui/src/views/byok.rs:295	공용 BYOK 끄기 확인 없음·「개별 풀 유지」 문구 부정확
낮음	crates/teamproxy-gui/src/backend.rs:536	자동 실행 실패가 성공 토스트로 보이고 마스킹 안 됨
낮음	crates/teamproxy-gui/src/state.rs:694	모달 오류 상자 문구에 redact_log_line 미적용
낮음	crates/teamproxy-gui/src/views/modals.rs:224	모달 제출 중 브라우저 로그인 시작 가능(바쁨 미확인)
낮음	crates/teamproxy-gui/src/state.rs:1358	늦게 온 연결 성공이 다른 풀의 입력 토큰을 지움
낮음	crates/teamproxy-gui/src/backend.rs:3301	GUI uninstall이 service_status 조회 실패를 삼키고 제거 보고
낮음	crates/xtask/src/package.rs:802	전체 패키지에서 GUI·CLI 타깃 아키텍처 불일치 미검사
낮음	crates/xtask/src/package.rs:851	아카이브·공증 실패 DMG가 최종 이름에 남아 다음 체크섬에 포함
낮음	crates/xtask/src/package.rs:836	package-linux가 호스트 OS를 확인하지 않음
낮음	crates/xtask/src/package.rs:818	--cli-target musl 전체 패키지 이름이 일반 패키지와 같음
낮음	crates/xtask/src/main.rs:46	--cli-target 값 없음·모르는 플래그를 조용히 무시
낮음	crates/xtask/src/package.rs:272	공증·도구 사전 검사 부족, 안내 문구·아이콘 글자·verify_signed_team 시험 공백
```
