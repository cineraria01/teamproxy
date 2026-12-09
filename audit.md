# 감사 atpsogl-xd6eek — teamproxy-audit-cli-platform-gui @ a1fb5884208adc8ab77b1ffd08910beb44401b22

- 범위: `git diff origin/main...a1fb588` (기준 d17597e), 17개 파일 +6227/−1401. 원 지시문 `teamproxy-audit-cli-platform-gui-run.md` 항목 1~15와 대조했다.
- 방법: 감사 리드 1명과 영역별 독립 감사자 4명(platform+xtask, CLI commands.rs, GUI, statusline+통합 시험+원격 스키마)이 읽었다. 높음·중간 지적은 리드가 코드로 다시 확인했다. 보고는 읽기 전용이며, 작업 트리·브랜치는 바꾸지 않았다(버리는 사본에서만 실행).
- 판정 요약: **높음 1 · 중간 6 · 낮음 31**. 높음 1건은 macOS에서 별칭으로 띄운 데몬·서비스가 바로 죽는 회귀다. 착지하면 안 된다.

## 돌린 검증 (숫자)
- HEAD 사본에서 `cargo test -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui -p xtask`를 돌렸다: cli 단위 19, cli 통합 14, gui 37, platform 35, xtask 10, 모두 통과(실패 0). 자체 점검의 숫자와 같다.
- 옛 코드(origin/main)에 새 `cli_integration.rs`를 넣어 돌렸다. 새 API(`build_pool_cli_args`)를 쓰는 1개는 컴파일이 안 돼 뺐다. 결과는 13개 중 7개 실패다. 새 시험 6개(uninstall 오타·비기본 config, 원격 스키마, `.server.json` 포트, HUD 안 MCP, 데몬 `--port`/조기 종료)는 모두 고치기 전 코드에서 실패한다. 버그를 실제로 잡는 시험이다.
  - 옛 코드의 uninstall이 이 기계의 실제 서비스를 건드리지 않았는지도 확인했다(`systemctl --user`에 team* 유닛 0개).
- 하드 제약도 확인했다.
  - `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` = 0줄
  - platform 크레이트 밖 `#[cfg(target_os|unix|windows)]` = 0줄
  - 새 의존성은 xtask의 `serde_json`(workspace) 하나뿐이다. TLS 관련 변화는 없다.
- 저장소 전체 검증(herdr-verify.sh)은 규칙대로 돌리지 않았다. 띄운 프로세스는 cargo 시험뿐이고, 모두 끝났다.

## 자체 점검(precheck) 대조
- 적힌 시험 이름과 숫자는 사실이다. 바깥 가정(tailscale `Self.UserID`, `/proc/self/stat`, 원격 스키마 필드, 409 `account_changed`, 원격 remove 403)도 코드와 맞다.
- 빠진 것: `resolve_multicall` 규칙을 바꾸면서 그 호출 계약(데몬·서비스 자식이 `current_exe()` + 풀 접두어로 뜬다)을 보지 않았다. 아래 H1이다. 「(이웃)」 목록에 `resolve_multicall`이 없다.

---

## 높음

### H1. macOS에서 별칭(`teamclaude` 등)으로 실행하면 데몬 기동·`restart`·`install --service`가 「알 수 없는 명령」으로 바로 죽는다 (이 레인이 만든 회귀)
- 자리:
  - `crates/teamproxy-cli/src/commands.rs:124`: `resolve_multicall`에 `.filter(|_| from_bin.is_none())`가 새로 들어갔다.
  - `:553`: `daemon_child_args`가 `pool.pool_key()`를 맨 앞에 붙인다.
  - `:678`: `spawn_daemon_server`가 `exe = current_exe()`를 쓴다.
  - `:4044`·`:4104`: `cmd_install`이 서비스 인자를 `[as_provider_str, "server", "--config", …]`로 만들고, program은 `current_exe()`다.
- 무엇이 틀렸나: 옛 코드(origin/main `commands.rs:93`)는 argv[1]의 풀 이름을 늘 뗐다. 새 코드는 실행 파일 이름이 별칭이면 떼지 않는다. 그런데 데몬 자식과 OS 서비스는 여전히 `<exe> <풀> server …`로 뜬다.
  - macOS의 `std::env::current_exe()`(`_NSGetExecutablePath`)는 심볼릭 링크를 풀지 않는다. 그래서 `~/.local/bin/teamclaude`가 그대로 나온다. 그러면 자식은 `teamclaude claude server …`가 되고, `claude`를 명령으로 읽어 `commands.rs:355` 「알 수 없는 명령입니다」로 끝난다.
- 영향(macOS):
  - `teamclaude restart`(서비스 미설치일 때), `server --daemon`, `run`의 서버 자동 기동이 모두 실패한다.
  - `teamclaude install --service`는 모든 풀의 LaunchAgent를 KeepAlive 크래시 루프에 빠뜨린다.
  - 옛 판에서 별칭으로 설치해 둔 서비스도 바이너리만 새 판으로 바뀌면 같은 이유로 죽는다(운영 장면 ①).
- 근거:
  - 코드 대조(옛 93줄 ↔ 새 124줄).
  - 리눅스는 `/proc/self/exe`가 실제 `teamproxy`로 풀려서 재현되지 않는다. 그래서 리눅스 검증과 통합 시험(`teamproxy`를 직접 부름)으로는 잡히지 않는다.
  - GUI는 같은 위험 때문에 `find_teamproxy_cli_bin`에서 `canonicalize()`한다(`backend.rs:1951`). CLI 쪽만 빠졌다.
  - macOS 실기 확인은 하지 않았다(이 기계는 리눅스). std 문서가 「심볼릭 링크로 실행하면 일부 플랫폼은 링크 경로를 돌려준다」고 밝힌 동작에 기댄 판단이다.
- 고치는 방향:
  1. 데몬·서비스 program을 `current_exe()?.canonicalize()`로 정규화한다.
  2. `resolve_multicall`에서 별칭과 **같은 풀**인 중복 접두어(`teamclaude claude …`)는 벗긴다. 옛 서비스 정의 호환을 위해서다.
  3. 별칭 argv[0] + 풀 접두어 회귀 시험을 더한다. `resolve_multicall(["/x/teamclaude","anthropic","server"])` → pool Anthropic, cmd server.

## 중간

### M1. `teamcodex import`가 이제 기존 refresh 토큰을 폐기(revoke)한다 (지시문에 없는 새 동작)
- 자리: `commands.rs:1913`(`cmd_import` → `save_oauth_account`) → `:1794-1799`(`revoke_codex_refresh_token`).
- 무엇이 틀렸나: login·import·reauth가 저장 함수 하나를 함께 쓰게 되면서 import에도 폐기가 붙었다. 옛 `cmd_import`는 폐기하지 않았다. 옛 코드에서는 login 경로(옛 1207줄)에만 있었다.
  - 같은 계정을 CLI의 최신 토큰으로 다시 가져오면, 앞서 저장해 둔 같은 계열의 refresh 토큰을 폐기한다.
  - OpenAI가 토큰 계열 전체를 폐기하면 방금 가져온 계정과 로컬 codex CLI가 함께 로그아웃될 수 있다.
- 고치는 방향: 폐기는 새 로그인을 만드는 login·reauth에서만 하고, import는 하지 않는다. 시험도 더한다.

### M2. 옛 `com.hyeongsu.team*` 서비스가 있는 기계에서 평범한 `stop`·`restart`가 그 서비스를 영구 은퇴시킨다
- 자리:
  - CLI: `commands.rs:836-853`(`stop_server` → `retire_legacy_for_config`), `:898-922`(`cmd_restart`)
  - GUI: `backend.rs:2145-2155`(`server_stop`)
  - 플랫폼: `retire_legacy_services`(plist를 LaunchAgents 밖으로 옮긴다)
- 무엇이 틀렸나: 지시문 2는 레거시 정리를 install·uninstall 때로 정했다. 그런데 이 변경은 `stop`에서도 plist를 백업 위치로 옮긴다.
  - 그 기계는 다음 로그인부터 그 풀 서버가 자동으로 뜨지 않는다.
  - `restart`는 옛 서비스 자리를 비영속 데몬으로 바꿔, 재부팅하면 서버가 없다.
  - 결과도 `stopped:false`로 잘못 나온다.
  - 운영 장면 ①에서 바로 걸린다. 지금 이 fleet의 맥들은 `com.hyeongsu.team*` LaunchAgent로 돈다.
- 고치는 방향: stop은 레거시를 `bootout`(이번 세션만 내림)까지만 하고, plist 이동(은퇴)은 install에서만 한다. restart는 레거시가 서비스 주인이면 `kickstart`로 다시 띄운다. 레거시가 있는 상태의 stop·restart 시험(계획 함수 수준)을 더한다.

### M3. GUI Agy 가져오기가 agy 실행 파일 없이는 무조건 실패한다 (회귀) + CLI와 갱신 규칙이 다르다
- 자리: `crates/teamproxy-gui/src/backend.rs:3700-3713`(`import_existing_cli_account`, `PoolKind::Agy`)
- 무엇이 틀렸나:
  - 회귀: `resolve_agy_oauth_client(...).await.map_err(...)?`를 무조건 부른다. 그래서 설정 덮어쓰기가 없고 agy 바이너리도 못 찾으면, 토큰이 멀쩡해도 가져오기 전체가 실패한다. 옛 코드(origin/main `backend.rs:3139-3162`)는 이 호출 없이 성공했다.
  - 규칙 차이: CLI(`commands.rs:1663-1691` `enrich_oauth_input`)는 만료 5분 안일 때만 OAuth 클라이언트를 찾고 먼저 갱신한다. GUI는 갱신하지 않는다. 지시문 14 「GUI import도 CLI와 동일하게」에 어긋난다.
- 고치는 방향: GUI도 CLI와 같은 보강 함수(만료 임박 시에만 resolve+refresh, 클라이언트 캐시는 실패해도 계속)를 쓴다. 같은 규칙이 두 크레이트에 따로 있는 구조라, 공용 함수로 모으는 것은 지휘 판단이다.

### M4. GUI 원격 중계(client) 모드에서 「서버가 떠 있나」를 `/teamproxy/status` HTTP 성공으로 판단한다 → 해제·재시작이 조용히 건너뛰어진다
- 자리: `backend.rs:2964-2992`(`restart_local_server_for_mode_change`의 `probe_pool_live`). 같은 판단을 `:2234`(`wait_until_server_down`)와 `:2061`(`server_start` 준비 확인)에서도 쓴다.
- 무엇이 틀렸나: 중계 모드 로컬 서버는 `/teamproxy/*`까지 원격으로 넘긴다(`server/remote.rs:620-675`).
  - 원격이 꺼진 상태에서 `remote_disconnect_client`를 누르면 probe가 실패한다. 연결을 끊는 흔한 이유가 바로 원격이 꺼졌을 때다. 그러면 「안 떠 있음」으로 보고 재시작을 건너뛴 채 "해제했습니다"라고 성공을 알린다. 옛 중계 프로세스는 계속 원격으로 넘긴다(설정과 실제 동작이 다르다).
  - 지시문 14 「remote_disconnect_client 후 실행 중 로컬 서버 정리」가 가장 필요한 장면에서 동작하지 않는다.
  - `wait_until_server_down`도 드레인 중(503)이나 키 불일치(401) 서버를 「꺼짐」으로 본다.
- 고치는 방향: 살아 있는지는 `.server.json` 신원 확인(pid+token)이나 TCP 연결로 판단하고, HTTP probe는 「풀 서버가 응답하나」에만 쓴다.

### M5. GUI 치명 항목(지시문 13)의 회귀 시험이 없다
- 자리: `backend.rs`·`state.rs` 시험 모듈
- 무엇이 빠졌나:
  - `byok_set_allow_local`·`byok_rotate`가 `enabled` 세 경우(None·Some(false)·Some(true))를 보존하는지 보는 시험이 없다. 지시문 13의 첫 치명 항목이다.
  - 그 밖에 없는 시험: 로그인 취소(JoinHandle abort·임시 폴더 정리), 설치 시 레거시 감지·정리, 원격 연결·해제 뒤 재시작(M4), SIGHUP 폴백.
  - 코드 자체(로컬 경로의 enabled 보존)는 읽어서 맞음을 확인했다. 시험만 없다.
- 고치는 방향: 설정 갱신 부분을 순수 함수로 떼어 세 경우를 시험한다(실제 설정 경로를 쓰지 않게).

### M6. macOS 레거시 은퇴·서비스 시작 분기에 동작 시험이 없다 (지시문 1·2의 핵심)
- 자리: `crates/teamproxy-platform/src/macos.rs:131-181`(`retire_legacy_except`: bootout → pid 종료 대기 → plist 이동), `:276-293`(`service_start`의 loaded/unloaded 분기), `:197-233`(`service_install` 순서)
- 무엇이 빠졌나: 순수 부분(라벨 매칭, `launchctl list` 해석, 백업 이름)은 시험이 있다. 그러나 다음 두 가지는 어떤 OS 시험도 지나가지 않는다.
  - 지시문 1의 핵심 분기: unload된 plist는 enable → bootstrap → kickstart
  - 레거시 은퇴 순서
- 리눅스 검증 기계에서는 이 코드가 컴파일만 되고 실행되지 않는다. 자체 점검도 「각 OS 기계에서 한 번 실측 필요」라고 적었다.
- 고치는 방향: launchctl 명령 순서를 돌려주는 순수 계획 함수로 빼서 단위 시험한다. 그리고 맥 워커에서 한 번 실측한다.

## 낮음

statusline·통합 시험:
1. `statusline.rs:813-848`: `.server.json`에 남은 포트를 다른 풀 서버가 쓰고 있으면, 그 풀의 계정 표를 보인다. `accounts` 키만 있으면 받아들이고 같은 풀인지 보지 않는다. 계정의 `provider`를 대조해야 한다.
2. `statusline.rs:50-83`: `truncate_ansi_visible`이 글자 하나를 한 칸으로 센다. 그래서 전각 문자와 OSC는 처리하지 못한다. 지금 들어오는 글은 모두 `ascii_name`을 거쳐 ASCII라 잠재 결함이다.
3. `statusline.rs:1046-1087`·`cli_integration.rs:943-968`: 원격 `resetsAt` 변환을 확인하는 단언이 없다. 예를 들어 `1h0m`을 보지 않는다.
4. `statusline.rs:360-367`: 원격 표 머리글이 늘 `switch -`로 나온다. 서버 응답에 `switchThreshold`가 없어서이고, server 크레이트 범위다.
5. `statusline.rs:54`: `width * 4`가 아주 큰 `--width`에서 넘쳐 디버그 빌드에서 패닉이 난다. `saturating_mul`로 바꾸면 된다.
6. `cli_integration.rs:1023-1046`: MCP 시험의 `wait_with_output()`에 시한이 없다. 회귀가 생기면 시험이 실패하지 않고 멈춘다.
7. `cli_integration.rs:1049-1081`: 데몬 시험은 비워 둔 포트를 다른 시험이 먼저 잡으면 흔들릴 수 있다. 또 데몬이 뜻밖에 성공하면 멈추지 않은 채 남는다.

플랫폼·xtask:

8. `windows.rs:76-86,107`: 작업 XML의 `<UserId>`는 `whoami` 출력(CP949)을 UTF-8로 풀어 쓴다. 그래서 비ASCII 사용자 이름이면 `schtasks /Create`가 실패할 수 있다. 옛 코드에도 있던 결함이다. `current_user_sid()`의 SID를 쓰는 것을 권한다.
9. `windows.rs:102,155-182,219-225`: 설치의 첫 `service_stop(...)?`이 PowerShell 상태 조회에 기댄다. 그래서 PowerShell을 쓸 수 없는 기계에서는 첫 설치부터 실패한다. 옛 코드는 이 오류를 무시했다.
10. `macos.rs:202-212`·`commands.rs:4093-4127`: 레거시를 먼저 은퇴시킨 뒤 bootstrap이나 `service_install`이 실패하면 되돌리지 않는다. 백업 경로도 오류에 실리지 않는다.
11. `macos.rs:146-161`: 레거시 pid 종료 대기가 5초로 고정이다(launchd 기본 ExitTimeOut은 20초). 넘기면 설치 전체가 실패한다.
12. `commands.rs:4093`·`backend.rs:3030-3036`·`macos.rs:202`: 레거시 은퇴를 세 곳에서 거듭 해서, 실패하면 같은 오류가 여러 줄로 나온다.
13. `windows_render.rs:87,91`: `chcp` 출력 꼴이 로캘마다 달라(끝 마침표 등) 코드 페이지를 되돌리지 못할 수 있다. 실측은 하지 않았다.
14. `windows.rs:384-394`: 비밀 파일을 쓸 때마다 `icacls` 프로세스를 띄운다. 쿼터 스냅샷(`warmup.rs:143`)처럼 잦은 경로에서 비용이 크다.
15. `lib.rs:110-111`: `#[cfg(any(target_os="macos", test))] mod launchd`가 새로 생겼다. lib.rs에는 이미 모듈 선택 cfg 선례가 8개 있어 지시문 검사(플랫폼 크레이트 밖 0)는 통과한다. 다만 CLAUDE.md 제약 3의 글자(`macos·linux·windows.rs`에만)와는 어긋난다.
16. `windows_render.rs:130`: `Get-ScheduledTask -TaskName`이 폴더를 가리지 않는다. `-TaskPath '\'`를 권장한다.

CLI:

17. `commands.rs:93-106,884`·`backend.rs:2181-2215`: 서버 신원 확인의 명령 줄 조건이 부분 문자열 `"team"`이다. start_token이 없는 옛 상태 파일일 때 `steam`이나 `/home/teamuser/…`도 통과한다. 실행 파일 이름(basename)으로 보는 것을 권한다.
18. `commands.rs:872`: 낡은 `.server.json`의 pid를 다른 프로세스가 재사용하면 신원 거부 오류가 그대로 올라온다. 그래서 `stop`·`restart`가 매번 실패하고 상태 파일도 지워지지 않는다. 포트가 응답하지 않으면 상태 파일을 지우는 쪽을 권한다.
19. `commands.rs:299,965-972`: Codex 자체의 `--config k=v`(긴 꼴)를 teamproxy가 설정 경로로 가로챈다. 현재 폴더에 그 이름의 파일을 만들고, 옵션은 이제 조용히 버린다. 사양대로이긴 하다. 존재하지 않는 경로면 오류로 내거나 도움말에 적는 것을 권한다.
20. `commands.rs:3807-3817`: `remote off`가 멱등이 아니다. 두 번 하거나 tailscale이 없으면, 서버 쪽은 이미 껐는데 종료 코드 1로 끝난다.
21. `commands.rs:4224-4280`: `uninstall`이 레거시 서비스를 남긴다. 서비스 제거가 실패해도 `ok:true`·종료 코드 0을 낸다.
22. `commands.rs:1593-1600`: `teamcodex login --json --device-auth`에서 기기 코드와 주소가 stdout JSON에 없다.
23. `commands.rs:906-913` 외 기타:
    - `restart`가 서비스 경로에서 `--port`/`--host`를 조용히 무시한다.
    - `login`·`reauth --json`의 실패 꼴이 로그인 이벤트 꼴과 다르다.
    - 업그레이드 직후 옛 서버에는 HTTP sync가 계정만 다시 읽는데도 `applied:"live"`로 보고한다.
    - `preapprove_claude_api_key_at`이 잠금 없이 읽고-고치고-rename한다(옛 코드와 같음).

GUI:

24. `backend.rs:2265-2286`: SIGHUP 폴백 조건이 CLI와 다르다. CLI는 포트가 응답한 서버에만 보내는데 GUI는 그 조건이 없다. 주석의 「같은 규칙」과 어긋난다.
25. `backend.rs:2138-2166`: 서비스를 멈춘 뒤 같은 pid에 종료 신호를 또 보내고 2초 뒤 강제 종료한다. 서버의 정상 종료 드레인(최대 10초)과 토큰 저장이 잘릴 수 있다. 플랫폼 `terminate_verified_process`의 2초도 같은 문제다.
26. `backend.rs:3552-3583`: 재인증 신원 규칙이 CLI와 다르다. CLI는 UUID가 있으면 UUID가 같아야만 통과시키는데, GUI는 이메일 비교로 넘어간다.
27. `backend.rs:3555-3583,3344-3378,3782-3800`: 옛 GUI로 가져온 Cursor 계정(UUID=JWT `sub`)은 새 `GetMe` `userId`와 달라 재인증이 거부될 수 있다. 거부 쪽이라 데이터 손실은 없다.
28. `state.rs:779-797,1071-1101`: 가져오기·API 키·게이트웨이 제출은 모달을 닫아도 결과만 무시되고 작업은 끝까지 돈다. 그래서 계정이 알림 없이 저장될 수 있다.
29. `backend.rs:2168-2176,2222-2231`: 상태 파일 없이 포트에 떠 있는 서버를 stop이 「없음」으로 안내한다. CLI는 이 경우 오류를 낸다.
30. `-`: 문구·판단 불일치 두 건이 있다.
    - 트레이 안내는 「종료」인데 실제 메뉴 이름은 「완전 종료」다.
    - 원격 연결 여부를 대시보드는 `is_empty`로, 상태는 `trim` 뒤에 판단해, 공백 URL에서 둘이 다르게 본다.
31. `backend.rs:2747-2790`: 원격 풀에서 로컬 무키 옵션을 바꾸면 `/byok/enable`이 상속(None)을 `Some(true)`로 고정한다. 이후 공용 스위치를 꺼도 그 풀은 꺼지지 않는다. 옛 코드는 꺼진 풀까지 다시 켰으니, 이번 판은 오히려 나아졌다. 완전히 고치려면 server 크레이트에 옵션 전용 API가 필요하다.

---

## 운영 상태 점검 (①~④)
- ① 이미 쌓인 상태:
  - **지적 H1**: 옛 판이 별칭으로 등록한 서비스가 새 바이너리에서 죽는다.
  - **지적 M2**: 옛 `com.hyeongsu.team*` 서비스가 있는 기계에서 stop이 영구 은퇴시킨다.
  - 낮음 18: 낡은 `.server.json`의 pid.
  - 확인함: 옛 원격 서버 응답도 모두 `state`가 있어 렌더링이 맞다(statusline 감사, `remote.rs` 첫 Rust 판부터).
- ② 두 번째 실행:
  - 확인함: install을 두 번 해도 레거시 백업이 기존 백업을 덮지 않는다(백업 이름에 순번). Windows `service_stop`은 다시 돌려도 안전하다. 원자 쓰기 동시성 시험이 있다.
  - **지적 낮음 20**: `remote off`를 두 번 하면 실패한다.
- ③ 순서 반대:
  - 확인함: `SnapshotLoaded` seq와 닫힌 모달 결과 무시 시험이 있다(`stale_full_snapshot_never_overwrites_newer_data`, `closed_modal_results_are_ignored_…`).
  - **지적 M4**: 원격이 먼저 꺼진 뒤 해제하면 중계가 남는다.
- ④ 외부 동작 가정:
  - **지적 H1**: macOS `current_exe`가 링크를 풀지 않는다는 근거는 std 문서다. 실기 확인은 못 했다.
  - launchctl·schtasks·PowerShell·icacls·notarytool 출력은 이 리눅스 기계에서 돌릴 수 없다. 파서 순수 시험으로만 확인했고, 자체 점검도 그렇게 밝혔다. M6에서 실측을 요구한다.
  - tailscale `status --json` 칸은 자체 점검의 실측으로 확인됐다.

## 확인했고 문제없던 주요 항목
- **지시문 8**: `parse_pools_flag`는 오타가 하나라도 있으면 오류를 내고, `ALL`로 넘어가는 경우가 없다. uninstall `--purge`는 아무것도 지우지 않는다(시험이 옛 코드에서 실패하는 것도 확인).
- **지시문 9**: SIGHUP에서 `reload_from_disk`로 설정 전체를 다시 읽는다.
- **지시문 10**:
  - `--resume <id>` 쌍이 유지된다.
  - Codex `=`꼴과 붙은 꼴을 알아보고, `--` 뒤는 보지 않는다.
  - Agy·Grok·Gateway는 resume에 명시적인 미지원 오류를 낸다.
- **지시문 11**: 원격 스키마의 `pct`(0~100 정수), `resetsAt`(RFC3339), `state` 8값이 서버와 맞는다. error가 limit으로 보이던 것과 게이지 `[-]`가 고쳐졌다. `--mcp`가 HUD 가드보다 먼저 온다.
- **지시문 12**:
  - `positional_args`가 음수를 보존한다.
  - `reauth --json`의 stdout이 깨끗하다.
  - `use`가 비-2xx를 검사한다.
  - 데몬에 `--port`/`--host`가 전달되고 `try_wait`로 조기 종료를 감지한다.
  - `~/.claude.json`은 읽기·파싱이 실패하면 덮어쓰지 않는다.
  - `install --service`가 실패하면 종료 코드 1을 낸다.
  - tailscale serve 실패를 검사하고 `--allow-login`을 지원한다.
  - 원격 remove, `api --header`, 환경변수 제거, MCP stdin 비동기가 들어갔다.
- **플랫폼**:
  - Windows `open_browser`는 http(s)만 받고 `rundll32`를 쓴다(cmd를 거치지 않음).
  - Task XML은 UTF-16LE+BOM이고 선언과 일치한다.
  - 확장자 탐색 순서가 고쳐졌다.
  - Linux는 enable 뒤 restart로 띄우고, 좀비(Z/X)를 죽은 것으로 판정하며, unit `%`·`$` 이스케이프(작업 중 발견해 함께 고침, 왕복 시험 있음)가 들어갔다.
  - 원자 쓰기 순번, `.cmd`의 `%%`·`chcp 65001`, 실행 비트 확인, 자기 링크 차단이 맞다.
  - 레거시 감지는 같은 풀의 정확한 라벨만 건드린다.
- **xtask**: `--notarize`면 서명이 자동으로 켜지고, 공증은 `Accepted`만 통과시킨다. `arch_label`, 아이콘 4개 검사, 앱 번들 RAII 정리가 맞다. Selvi 인증서 차단도 유지된다.
- **GUI**:
  - 로컬 BYOK 세 경우가 보존된다.
  - stop에서 `command_contains: Some("teamproxy")`가 없어졌고 start token을 검증한다.
  - restart는 stop 오류를 전파하고 포트 닫힘을 기다린다.
  - `find_teamproxy_cli_bin`이 canonicalize하고 `.cmd`를 제외한다.
  - `errorReason`을 먼저 읽는다.
  - 락 없는 `save_config_atomic`이 0건이다.
  - 409를 처리한다.
  - 로그인 취소 시 abort, `kill_on_drop`, 임시 폴더 정리가 일어난다.
  - Grok API 키 탭이 숨겨지고 백엔드도 막는다.
  - 오프라인 순번을 다시 매긴다.
  - 시험 밖 `.unwrap()`이 0건이다.
  - GUI 크레이트에 OS cfg가 0건이다.
- **시험**: 외부 네트워크를 쓰지 않는다(모두 127.0.0.1 대역).

```hc-findings
높음	crates/teamproxy-cli/src/commands.rs:124	macOS 별칭 실행 시 데몬·서비스 자식이 current_exe+풀 접두어로 떠 「알 수 없는 명령」으로 죽는 회귀
중간	crates/teamproxy-cli/src/commands.rs:1794	teamcodex import가 기존 refresh 토큰을 폐기하는 새 동작(login·reauth에만 있어야 함)
중간	crates/teamproxy-cli/src/commands.rs:848	stop·restart가 옛 com.hyeongsu.team* LaunchAgent를 영구 은퇴시켜 재부팅 뒤 서버 사라짐(CLI·GUI 공통)
중간	crates/teamproxy-gui/src/backend.rs:3702	GUI Agy 가져오기가 agy 바이너리 없이는 무조건 실패하는 회귀, CLI와 갱신 규칙 불일치
중간	crates/teamproxy-gui/src/backend.rs:2981	중계 모드 생존 판단을 HTTP status로 해 원격이 꺼지면 해제 뒤 재시작을 건너뜀
중간	crates/teamproxy-gui/src/backend.rs:2795	GUI 치명 항목(BYOK enabled 세 경우 보존·로그인 취소·레거시·원격 재시작) 회귀 시험 없음
중간	crates/teamproxy-platform/src/macos.rs:131	macOS 레거시 은퇴 순서·unload 분기(enable→bootstrap→kickstart) 동작 시험 없음
낮음	crates/teamproxy-cli/src/statusline.rs:813	.server.json 낡은 포트가 다른 풀이면 그 풀 표를 보임
낮음	crates/teamproxy-cli/src/statusline.rs:50	truncate_ansi_visible이 전각 문자·OSC 폭을 처리하지 못함(잠재)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:943	원격 resetsAt 변환 단언 없음
낮음	crates/teamproxy-cli/src/statusline.rs:360	원격 표 머리글이 늘 switch -
낮음	crates/teamproxy-cli/src/statusline.rs:54	큰 --width에서 width*4 곱셈 넘침(디버그 패닉)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1023	MCP 시험 wait_with_output 시한 없음
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1049	데몬 시험 포트 경합·성공 시 데몬 잔존 가능
낮음	crates/teamproxy-platform/src/windows.rs:78	작업 XML UserId가 CP949 whoami를 UTF-8로 풀어 비ASCII 사용자명 실패(기존 결함)
낮음	crates/teamproxy-platform/src/windows.rs:102	PowerShell 불가 기계에서 첫 설치부터 실패
낮음	crates/teamproxy-platform/src/macos.rs:202	레거시 은퇴 뒤 등록 실패 시 되돌림·백업 경로 안내 없음
낮음	crates/teamproxy-platform/src/macos.rs:146	레거시 종료 대기 5초 고정
낮음	crates/teamproxy-cli/src/commands.rs:4093	레거시 은퇴를 CLI·GUI·플랫폼에서 거듭 수행
낮음	crates/teamproxy-platform/src/windows_render.rs:87	chcp 출력 로캘 차이로 코드 페이지 복원 실패 가능
낮음	crates/teamproxy-platform/src/windows.rs:384	비밀 파일 쓰기마다 icacls 프로세스 실행
낮음	crates/teamproxy-platform/src/lib.rs:110	lib.rs의 OS cfg mod launchd가 CLAUDE.md 제약 3 문구와 어긋남
낮음	crates/teamproxy-platform/src/windows_render.rs:130	Get-ScheduledTask가 TaskPath를 가리지 않음
낮음	crates/teamproxy-cli/src/commands.rs:93	서버 신원 명령 줄 조건 "team" 부분 문자열이 넓음(CLI·GUI)
낮음	crates/teamproxy-cli/src/commands.rs:872	낡은 .server.json pid 재사용 시 stop·restart 영구 실패
낮음	crates/teamproxy-cli/src/commands.rs:299	Codex 자체 --config k=v를 설정 경로로 가로채 파일 생성·옵션 소실
낮음	crates/teamproxy-cli/src/commands.rs:3807	remote off 비멱등·tailscale 실패 시 종료 코드 1
낮음	crates/teamproxy-cli/src/commands.rs:4224	uninstall이 레거시 서비스를 남기고 제거 실패도 성공 보고
낮음	crates/teamproxy-cli/src/commands.rs:1593	login --json --device-auth에 기기 코드 없음
낮음	crates/teamproxy-cli/src/commands.rs:906	restart 서비스 경로 --port 무시 등 기타 보고 꼴 불일치
낮음	crates/teamproxy-gui/src/backend.rs:2265	GUI SIGHUP 폴백 조건이 CLI와 다름
낮음	crates/teamproxy-gui/src/backend.rs:2138	stop 뒤 같은 pid 2초 강제 종료로 드레인·토큰 저장 잘림 가능
낮음	crates/teamproxy-gui/src/backend.rs:3552	GUI 재인증 UUID 규칙이 CLI와 다름
낮음	crates/teamproxy-gui/src/backend.rs:3555	옛 GUI로 가져온 Cursor 계정 재인증 거부 가능
낮음	crates/teamproxy-gui/src/state.rs:779	가져오기·API 키·게이트웨이 제출이 모달 닫힘 뒤에도 끝까지 저장
낮음	crates/teamproxy-gui/src/backend.rs:2168	상태 파일 없는 실행 중 서버를 stop이 없음으로 안내
낮음	-	트레이 종료 문구·원격 URL 공백 판단 불일치
낮음	crates/teamproxy-gui/src/backend.rs:2747	원격 allow_local 토글이 BYOK enabled 상속을 Some(true)로 고정(서버 API 필요)
```
