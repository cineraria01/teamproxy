# 감사 atq9g4n-filbzl — tp-defect-sweep-1219b @ 6f05026ffe6629e3b142a88b5564884d39395957 (2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (지휘) + 영역별 읽기 전용 서브에이전트 4개(Opus 5.5 high: 업그레이드·CLI / platform·GUI / BYOK·토큰 사슬 / Gemini MCP). 중간 지적은 모두 지휘가 코드 줄로 다시 확인했다(「재확인」 표시).
- 범위: 1차 뒤 고침 `2a4d510..6f05026` 18커밋·18파일(+2,109/−291), 나머지 `origin/main...6f05026`은 1차에서 본 곳이라 짧게. 원 지시문 `tp-defect-sweep-1219b-run.md`, 지휘 지시 `coord-notes.md`(12-18 21:23 「감사 1차 처리 기준」 포함), 자체 점검 `tp-defect-sweep-1219b.precheck.md`.
- 판정: **높음 0 · 중간 5 · 낮음 16**. 1차 중간 17건 가운데 12건은 제대로 고쳐졌다. 남은 문제는 다섯 가지다. 원격 중계 드레인과 GUI 신원 캐시는 고침이 새 결함을 열었다. #10 BYOK 경로와 #98 복귀 판정은 덜 고쳐졌다. 지휘 지시 (4)의 「손실·인증·업데이트 교체 경로 낮음」은 처리도 보고도 빠졌다.

## 직접 돌려 본 것 (사본 `$HC_LANE_READ_COPY`, 원래 폴더 무수정)
- `cargo test -p teamproxy-core -p teamproxy-platform -p teamproxy-server`: 모두 통과. core 495, platform 137, server 151·56·38 등이고 실패 0이다.
- 고치기 전 코드에서 실패하는지: ea0d060(#6)의 구현 부분만 되돌렸더니 `leftover_cleanup_preserves_dotless_manual_app_backups`와 `leftover_cleanup_handles_custom_named_app_bundle_stage_and_old_dirs`가 **2 failed**였다. 원복한 뒤 `git status`는 깨끗하다.
- 하드 제약
  - 스크립트 파일 0개, `Cargo.toml`·`Cargo.lock` 변경 0줄.
  - platform 세 파일 밖의 새 OS `#[cfg]` 0건, diff `+`줄의 `#[allow`·`#[ignore`·TODO 0건.
  - `+`줄의 `tokio::time::sleep`은 운영 코드 `drain_remote_relay`의 25ms 폴링 하나뿐이다.
- 실제 `~/.config/teamproxy-byok.json`의 수정 시각은 12-09 16:36 그대로다. 이번 시험 실행이 쓰지 않았다.
- 자체 점검(.precheck.md) 대조: 커밋·시험 이름·호출자 목록은 사실과 맞다. 빠진 것은 셋이다.
  - ① 원격 중계 `open_connections`는 TCP 연결 수다(지적 1).
  - ② 옛 `install --config-dir`가 `<cfg_dir>` 쪽 BYOK 파일을 이미 만들었다(지적 2).
  - ③ 캐시가 맞으면 신원 확인 없이 alive만 본다(지적 3).
  - 보고서 11줄의 「감사 1차 지적 17건 전수 해소」는 #10·#13이 남아 있어 사실과 다르다.

## 중간 (착지 전 고침)

1. **commands.rs:1092 · remote.rs:799-816 · 87e7eb5 원격 중계 드레인이 쉬고 있는 keep-alive 연결까지 기다림 → 종료 신호에도 최대 10초 멈춤** (재확인)
   - **원인**: `open_connections`는 연결 작업의 Drop 가드(`OpenConnection`)로 센 **열린 TCP 연결 수**다. 연결 작업은 `serve_connection(io, svc).await`만 하고 `shut_rx`를 보지 않는다.
   - **업그레이드 때**: 클라이언트가 연결 풀을 잡고 있으면 `drain_remote_relay`가 매번 `UPGRADE_DRAIN_TIMEOUT`(10초)을 다 채운 뒤 넘긴다. 그래서 진행 중 요청을 보호하지도, 빨리 넘기지도 못한다.
   - **업그레이드가 아닐 때(회귀)**: Ctrl-C·SIGTERM 경로(`upgraded == None`)도 무조건 이 드레인을 탄다(1080-1092). 예전에는 즉시 끝났는데 이제 최대 10초 멈추고, 그동안 안내가 없으며 추가 신호도 안 먹는다.
     - `teamproxy stop`은 2초 뒤 SIGKILL하므로, 드레인 뒤에 오는 `clear_server_state`가 돌지 않고 `.server.json`이 남는다.
   - **시험**: `remote_relay_upgrade_drain_*`는 요청 없이 연결만 연 상태에서 「끝나면 안 된다」를 단언한다. 그래서 이 동작을 정답으로 굳히고 있다.
   - **방향**: 연결 작업이 `shut_rx`를 보다가 hyper `graceful_shutdown()`을 부르게 한다(또는 처리 중인 요청만 센다). 「요청을 보낸 뒤 쉬는 keep-alive 연결이 있어도 드레인이 바로 끝난다」 시험을 더한다.

2. **byok.rs:325-331 · #10(a44e14c) 덜 고침 — 옛 `install --config-dir`로 깔린 기계는 업그레이드 뒤 서버의 공용 BYOK 파일이 바뀌고 키도 바뀜** (재확인)
   - **옛 판 동작**(origin/main): `install --config-dir X`는 `shared_byok_path_in(&cfg_dir)` → `X/teamproxy-byok.json`을 `ensure_shared_byok_config`로 **만들었다**(origin commands.rs:4657, 4830). 서버는 `effective_shared_byok_path` → `~/.config/teamproxy-byok.json`만 썼다(origin proxy.rs:1277, byok.rs:268-276). 그래서 이렇게 깔린 기계에는 파일이 둘 다 있다.
   - **새 판 동작**: 「`<parent>` 파일이 있으면 그것」이라 새 서버는 옛 서버가 한 번도 쓰지 않은 `X` 파일로 옮긴다. 기존 클라이언트는 401을 받는다. 지휘 지시 (2) 「이미 깔린 기계의 경로·파일이 그대로 유지되는 쪽으로」를 어긴다.
   - **같은 뿌리의 다른 경우**:
     - 커스텀 경로인데 두 파일이 다 없는 새 설치: 새 판 서버는 `X`에, 같은 기계의 옛 판 CLI·GUI는 `~/.config`에 키를 따로 만든다(판이 섞일 때 갈라짐).
     - 새 판 `install`·`doctor`(commands.rs:5274, doctor.rs:700)는 대체 규칙 없이 `<cfg_dir>`를 쓴다. 업그레이드된 기계에서 `install --config-dir`를 다시 돌리면 `X` 파일이 생기고, 다음 재시작 때 서버 키가 바뀐다.
   - **방향**: 3단계를 옛 규칙(항상 기본 폴더)으로 되돌리고, 다른 위치는 `sharedByokConfig`나 환경 변수로만 정한다. 「두 파일이 다 있을 때 서버가 기본 폴더 파일을 쓴다」 시험을 더한다.

3. **teamproxy-gui/src/backend.rs:1186-1190 · 9ebcfb9 캐시가 맞으면 서버 신원 확인이 「PID가 살아 있나」로 약해짐** (재확인)
   - **원인**: 캐시가 맞으면 `if alive(state.pid).await { return Some(state); }`만 보고 시작 토큰·명령줄 대조(`identity_matches`)를 하지 않는다.
   - **위험한 경우**: 서버가 비정상 종료해 `.server.json`이 남고 그 PID를 다른 프로세스가 다시 쓰면, 캐시가 「확인됨」을 돌려준다. 그러면 `verified_local=true`로 `cfg.proxy.api_key`를 그 포트에 보낸다. 신원 확인(f430c8c)이 막으려던 바로 그 경우다.
   - **성능도 반쪽**: macOS `is_process_alive`도 `/bin/ps`를 띄우므로(9aa4ca4) ps 2회가 1회로 줄 뿐이다.
   - **시험**: `verified_local_server_cache_reuses_verified_state_and_invalidates_on_change_or_exit`는 alive만 보는 동작을 기대값으로 굳혔다.
   - **방향**: 캐시가 맞을 때 `process_start_token(pid) == key.start_token`을 확인한다(macOS ps 1회, Linux `/proc`). Windows는 TTL로 다시 검증한다. PID 재사용 시험을 더한다.

4. **gemini_mcp/web.rs:598-614 · #98 복귀 판정(e50661e)이 한도와 상관없는 지난 시각 하나로 계정을 1순위로 되돌림** (재확인)
   - **원인**: 「모든 측정 시각이 지났으면 복귀」인데 모으는 시각이 한도 종류와 시점을 가리지 않는다.
   - **경우 ①**: `daily_remaining == Some(0)`은 자기 초기화 시각이 없다(`BOUNDED_CAP_DAILY`, usage.rs:497-503 — 1차가 짚은 그대로다). 다 쓴 5시간 창의 지난 `reset_at_ms` 하나만 있어도 복귀한다.
     - 전송 전 판정(`active_pre_send_limit`)은 일일 0을 보지 않는다. 그래서 전송까지 가서 한도 오류가 나고, 「전송 뒤 재시도 0」이라 일일 한도가 다시 찰 때까지 매 턴이 실패한다. 건강한 다음 계정이 있어도 그렇다.
     - 새 시험 `auto_select_recovers_deprioritized_account_when_observed_resets_have_passed`의 3번 경우(일일 0 + 지난 5시간 창 → "Profile A")가 이 동작을 정답으로 굳혔다.
   - **경우 ②**: HTTP 429 경로(web.rs:1415-1468)는 새 사용량이 없으면 옛 사용량을 그대로 쓴다. 그래서 어제 기록된 `quota_limited_until_ms`·`refill_at_ms`(다른 host 모드 포함) 때문에 방금 429를 받은 계정이 바로 1순위로 돌아간다.
   - **방향**: 그 한도에 해당하는 시각만 보고, 상태가 바뀐 뒤(`last_checked_ms` 이후)에 측정된 시각만 인정한다. 일일 0은 일일 전용 초기화 시각이 측정되기 전까지 후순위에 둔다. 3번 경우의 기대값을 뒤집는다. 고정 쿨다운은 쓰지 않는다.

5. **lifecycle.rs:791-800 · 보고서 · 지휘 지시 (4) 「낮음은 손실·인증·업데이트 교체 경로만」에 해당하는 1차 낮음이 처리도 보고도 안 됨**
   - **1차 낮음 #22**: 감독 재시작 유예(`UPGRADE_DRAIN_TIMEOUT` 10초) 뒤 SIGKILL이 서버 종료 때의 토큰 저장 대기(`TOKEN_SAVE_SHUTDOWN_WAIT` 35초, proxy.rs:568)를 덮지 못한다.
     - 갱신이 진행 중일 때 감독 재시작이 오면, 회전된 갱신 토큰이 디스크에 쓰이기 전에 죽을 수 있다. 이것은 손실·인증 경로다. 코드는 그대로이고(`git diff 2a4d510..6f05026 -- lifecycle.rs` 0줄) 10도 숫자로 복제된 채다.
   - **1차 낮음 #23**: SIGKILL 직전 신원 재확인 없음(PID 재사용 창). 업데이트 교체 경로이고 역시 그대로다.
   - **보고서**: 고친 낮음(#21·#24·#25·#28·#29·#36)만 적었다. 나머지 1차 낮음 17건의 판정(고침/안 고침·까닭)이 없다.
   - **방향**: #22는 유예를 토큰 저장 대기를 담는 값(기존 상수의 합)으로 구성하거나, 서버가 저장을 끝낸 뒤 내려가는 신호를 기다린다. 남은 1차 낮음 각각에 「안 고침·까닭」을 보고서에 적는다.

## 낮음

6. **backend.rs:3021 · b3e595c**: Homebrew·Nix 경로 허용 뒤 `resolve_real_cli_binary`가 canonicalize한 Cellar(버전이 박힌) 경로를 MCP 설정·중계 플러그인에 기록한다. `brew upgrade`가 옛 버전을 정리하거나 Nix GC가 돌면 MCP가 뜨지 않는다. 1차가 낸 방향(bin 링크 경로 기록)이 빠졌다.
7. **commands.rs:5492 · 65eab76 + a44e14c**: 기본 폴더 `uninstall --purge`가, 사용자 지정 폴더 서버가 대체 규칙으로 쓰던 `~/.config/teamproxy-byok.json`을 지운다. 그러면 그 서버의 키가 새로 생긴다. origin/main의 purge는 공용 파일을 지우지 않았다.
8. **ego.rs:843-846**: 예산이 모자라 **보내지 않은** 경우도 실제로 보낸 뒤의 시간 초과와 같은 `TimedOut`(「응답 시간이 초과됐습니다」)이다. 호출자가 다시 보내도 안전한지 알 수 없다.
9. **ego.rs:836-840**: 전송 전 마지막 판정이 「남은 시간 ≥ limit」뿐이라 실행 뒤 처리 여유(자식 정리 최대 2초, EOF 확인, 스레드 기록)가 없다. 실행이 limit 가까이 걸리면 바깥 `jobs.rs:345` 시간 제한이 응답까지 받은 턴을 `timed_out`으로 자를 수 있다.
10. **web.rs:5972~**: 턴 예산이 이미 모자라도 페이지 정보·모델 조회·이미지 업로드 EGO 실행을 다 돈 뒤에 거절한다.
11. **ego.rs:3467 · relay.rs:5427**: 시험이 `NEVER_HAPPENS`를 「처리 시간 예산」으로 쓴다(`run_limit + NEVER_HAPPENS` 안에 Busy가 나와야 함). 또 손자 기동 성공을 `NEVER_HAPPENS×1/4/16` 재시도 사다리에 의존한다. 느린 기계에서 흔들릴 수 있다(testkit 계약: 성공 대기에 쓰지 않음). `timing_lint`는 `NEVER_HAPPENS * k`·`recv_timeout`·`park_timeout`을 못 잡는다.
12. **platform lib.rs:2789-2870 · 7489dc3 `self_update_lock_dir_for`**:
    - 임시 폴더 대상이면 `tp-selfupd-locks-{pid}`처럼 프로세스마다 다른 잠금 폴더를 써서 상호 배제가 없다.
    - App Translocation으로 띄울 때마다 TMPDIR에 폴더가 쌓인다.
    - 운영 코드에 `cfg!(test) ||` 분기가 있고, `is_dir_under_temp`의 임시 폴더 목록은 OS별 사실을 손으로 베꼈다.
13. **macos.rs:385 · 0fa6172**: 1차 낮음 #28 가운데 심링크 plist 보존은 그대로다. `fs::read`·`metadata`가 링크를 따라가고 rename이 링크를 일반 파일로 바꾼다.
14. **commands.rs:1264 · 0937027**: 드레인 경합으로 `try_begin_upgrade_drain`이 실패하면 1.5초 유휴를 다시 채우고 `--version` 점검 프로세스를 다시 띄운다. 같은 지문이면 점검 결과를 재사용해도 된다(반복 간격이 있어 폭주는 없다).
15. **commands.rs:394 · #24**: dispatch가 `cmd_server`보다 먼저 `load_config`를 부르므로 지문 캡처는 「cmd_server 안의 맨 위」까지만 맞다. #24 시험도 없다.
16. **cli_integration.rs · 65eab76**: 「cfg_dir 안의 공용 파일은 여전히 지운다(`sharedByokRemoved: true`)」 시험과 `is_direct_child_of_dir`의 심링크·`..` 단위 시험이 없다.
17. **commands.rs:5814 · 8e7ffb4**: 두 번째 신호부터는 안내만 찍고 빠져나갈 길이 없다. 지금 대기는 모두 끝이 있어 #46 멈춤이 되살아나지는 않지만, 예상 못 한 멈춤에서는 `kill -9`만 남는다.
18. **CLAUDE.md:35**: server 절이 아직 「hot-reloading `~/.config/teamproxy-byok.json`」으로 고정 경로를 적고 있다. `install`·`doctor`가 `<cfg_dir>`를 대체 규칙 없이 쓴다는 점도 빠졌다.
19. **server/tests/proxy_integration.rs:3101 등 8곳**: 임시 설정 경로를 넘기면서 공용 BYOK를 `isolate_shared_byok`로 격리하지 않는다. a44e14c 뒤로는 기본 폴더에 파일이 있는 개발·워커 기계에서 진짜 `~/.config/teamproxy-byok.json`을 읽고, 「준비 안 됨」이면 다시 쓸 수 있다(지시문 「진짜 `~/.config/teamproxy*`를 건드리지 않는다」). 이 기계에서는 쓰기가 일어나지 않았다.
20. **commands.rs:6438 · updater.rs:485 · b3e595c**: Homebrew 사용자에게도 「github에서 직접 내려받기」가 나오고, Linux에서도 「응용 프로그램 폴더」라는 macOS 표현이 나온다.
21. **cli gemini_mcp.rs:113**: 안쪽 마감은 고정 상수 `TASK_TIMEOUT`, 바깥 제한은 `jobs.limits.task_timeout`이라 기준이 둘이다. `run_job`이 마감을 넘겨주면 하나로 된다.

## 의심 (근거 부족 — 지적 목록에 넣지 않음)
- 0fa6172 `was_loaded`: 도메인 없는 `launchctl list`로 판정한다. SSH 같은 GUI 밖 세션에서는 `gui/<uid>` 작업이 안 보여 `false`가 되고, 실패 롤백 뒤 돌던 서비스가 내려간 채 남을 수 있다. 기본값은 안전한 쪽이다.
- CLI 통합 시험 `run_lifecycle`·`spawn_cli`가 `XDG_CONFIG_HOME`을 지우지 않는다. 그 변수가 있는 기계에서는 정리 잠금이 실제 설정 폴더에 생길 수 있다(#25의 다른 길).
- 종료 신호가 점검을 앞지르면 떨어져 나간 `spawn_blocking` 점검 때문에 프로세스 종료가 최대 10초 늦을 수 있다(나빠지지는 않음).
- 무료 일일 풀과 GXU 5시간 창이 한 계정에 같이 오는 요금 등급이 실제로 있는지는 확인하지 못했다. 지적 4 경우 ①의 빈도가 여기에 달려 있다.
- 15대 가운데 `install --config-dir`·`TEAMCLAUDE_CONFIG`로 커스텀 경로를 쓰는 기계가 실제로 있는지는 보지 못했다. 없다면 지적 2는 앞으로의 위험이다.

## 확인함 (1차 지적별)
- #1·#21·#24: `wait_until_idle_ready`는 드레인을 세우지 않는다. 점검은 shutdown과 `select!`로 경쟁하고, 점검이 성공한 뒤에만 `try_begin_upgrade_drain`을 부른다. 실패하면 드레인을 세우지 않고 `pendingUpgrade`를 유지한다. 시험은 `drain_attempts == 0`과 「점검 중 draining false」를 단언한다. `announced_version`으로 공지는 1회다.
- #2: 드레인 중에는 accept 루프가 닫히고, Drop 가드라 패닉·취소 때도 카운터가 줄어든다(남은 결함은 지적 1).
- #3: 분 상수 하나 → 초 파생 → XML `PT{restart_mins}M`, 시험이 둘을 묶는다.
- #4: 요청이 걸린 동안 false, 동시 요청 200, 유휴 때 503, cancel 뒤 200을 실제 상류로 시험한다. `within`·`wait_until`만 쓴다.
- #5·#29: `was_loaded=false`이면 Bootstrap·Kickstart를 빼고, 롤백 전에 `bootout_and_wait`, 권한을 복원한다(#28 심링크는 지적 13).
- #6: 실제 생성 이름(`sibling_update_path`의 점 시작 꼴)만 지운다. red→green을 직접 확인했다.
- #7: DMG(`/Volumes`)는 계속 거부한다(남은 것은 지적 6·20).
- #9: `is_remote`면 None, 호출자 1곳.
- #11: 환경 변수가 없으면 기존처럼 지우고, 바깥 경로는 canonicalize 비교로 보존한다.
- #12: `process::exit(130)`을 없앴다. 설치기 취소·SIGTERM→SIGKILL·출력 수거에 모두 상한이 있다.
- #14: 마감이 잠금 대기·게이트 뒤 마지막 판정·업로드·계정 넘김 등 모든 EGO 실행에 전달된다. 전송 전 판정은 프로세스를 띄우기 직전에 있다.
- #15: 플래그가 있으면 세 값을 교체하고, 없으면 유지한다. GUI·트레이는 `set_default_enabled_with`만 불러 옵션을 지우지 않는다. 깨진 파일 안내에 비밀값·전체 경로가 없다. `--json` 꼴은 그대로다.
- #16: 바뀐 시험의 성공 대기는 `wait_until`/`within`/`HANG_GUARD`다(남은 것은 지적 11).
- #17: `a_credential_from_another_writer_is_adopted_and_ends_our_chain`은 eb8ac24 원문의 단언·기대값(`settle → Again`, `!plan.ours`, `write_plan → None`, `→ Done`)과 같다. 차이는 API 이름 치환뿐이다. 21efdaa의 「사슬이 쓸 대상 at-4」도 `token_rotation_chain_newest_access_token == at-4`로 복원됐다. `clear_chain=false` 채택은 `settle_token_save` 한 곳뿐이고, 이때 `ours=false`라 우리 토큰이 남의 새 토큰을 덮지 않는다.
- #25 일부·#36 29줄: 서술이 코드와 맞는다(남은 것은 지적 12·18).

## 운영 상태 (깔리는 순간)
- ① 이미 쌓인 상태
  - **지적**: 옛 `install --config-dir`가 남긴 `<cfg_dir>/teamproxy-byok.json` 때문에 서버 키가 바뀐다(2). 옛 사용량 기록의 지난 시각 때문에 일일 0·429 계정이 1순위로 복귀한다(4). 비정상 종료 뒤 남은 `.server.json`의 PID가 재사용되면 캐시가 신원을 확인하지 않는다(3).
  - **확인함**: 점 없는 사용자 `.app` 백업은 보존된다(#6 시험). 옛 손상 기본 중계 파일에는 복구 안내가 나온다(#15 시험).
- ② 두 번째 실행
  - **지적**: 업그레이드된 기계에서 `install --config-dir`를 다시 돌리면 다음 재시작 때 키가 바뀐다(2). 드레인 경합 뒤 점검을 반복한다(14).
  - **확인함**: 공지는 1회(`announced_version` 시험), 연속 교체 때 `pendingUpgrade`가 갱신된다.
- ③ 순서 반대
  - **지적**: 종료 신호가 keep-alive 연결이 열린 중계에 먼저 오면 10초 멈춘다(1). 감독 재시작이 진행 중인 토큰 저장보다 먼저 SIGKILL한다(5).
  - **확인함**: 점검 중 shutdown이 이긴다(`pre_shutdown_probe_runs_before_arming_drain_and_respects_shutdown_during_probe`). 진행 중 요청이 있으면 드레인을 되돌린다(#4 시험).
- ④ 외부 가정
  - HTTP 클라이언트가 keep-alive 연결을 잡고 있다는 것은 hyper·reqwest·node undici의 기본 동작이다. 지적 1은 이 근거로 본다.
  - `brew upgrade`가 옛 Cellar 버전을 정리하는 것(기본 `HOMEBREW_NO_INSTALL_CLEANUP` 미설정)은 Homebrew 문서 동작이며 이 기계에서 실측하지는 않았다.
  - `launchctl list`가 GUI 밖 세션에서 보이는 범위는 미실측이다(의심).
  - Gemini 일일 풀의 초기화 시각 근거는 없다(의심).

## 정리
- 띄운 프로세스: 사본에서 `cargo test` 두 번(끝남)과 #6 red 확인 1번(끝남). 남은 배경 프로세스는 없다. `pgrep`에 보이는 CodeGraph 감시 node는 레인 워크트리의 MCP라 내 것이 아니다. 원래 폴더는 고치지 않았고, 사본은 `git checkout`으로 원복했다(`git status` 깨끗).

```hc-findings
중간	crates/teamproxy-cli/src/commands.rs:1092	원격 중계 드레인이 쉬는 keep-alive 연결까지 기다려 종료 신호에도 최대 10초 멈춤
중간	crates/teamproxy-core/src/byok.rs:325	#10 덜 고침 — 옛 install --config-dir 기계는 서버가 cfg_dir 파일로 옮겨 BYOK 키 바뀜
중간	crates/teamproxy-gui/src/backend.rs:1186	신원 캐시 적중 때 alive만 봐 PID 재사용 시 API 키를 남의 포트로 보냄
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:598	#98 복귀 판정이 무관한 지난 시각으로 일일 0·429 계정을 1순위로 되돌림
중간	crates/teamproxy-server/src/lifecycle.rs:791	손실·업데이트 경로 1차 낮음(#22 토큰 저장 대기·#23) 미처리·보고서에 남은 낮음 판정 없음
낮음	crates/teamproxy-gui/src/backend.rs:3021	Homebrew·Nix Cellar 경로를 MCP에 기록해 업그레이드 뒤 깨짐
낮음	crates/teamproxy-cli/src/commands.rs:5492	기본 폴더 purge가 사용자 지정 폴더 서버가 쓰던 공용 BYOK 파일 삭제
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:843	보내지 않은 예산 거절과 보낸 뒤 시간 초과가 같은 TimedOut
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:836	전송 전 예산 판정에 실행 뒤 처리 여유가 없어 바깥 제한이 받은 턴을 자를 수 있음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:5972	턴 예산 부족이어도 페이지·모델·업로드 EGO를 먼저 다 돌림
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:3467	시험이 NEVER_HAPPENS를 처리 예산·재시도 사다리로 씀(성공 대기 계약 위반 잔존)
낮음	crates/teamproxy-platform/src/lib.rs:2814	temp 대상 업데이트 잠금이 pid별 폴더라 상호 배제 없음·폴더 쌓임·cfg!(test) 분기
낮음	crates/teamproxy-platform/src/macos.rs:385	#28 심링크 plist 보존 미해결
낮음	crates/teamproxy-cli/src/commands.rs:1264	드레인 경합 뒤 --version 점검 반복
낮음	crates/teamproxy-cli/src/commands.rs:394	#24 dispatch가 지문 캡처 전에 설정을 읽음·시험 없음
낮음	crates/teamproxy-cli/tests/cli_integration.rs:3346	purge가 cfg_dir 안 파일은 여전히 지우는지·is_direct_child_of_dir 경계 시험 없음
낮음	crates/teamproxy-cli/src/commands.rs:5814	두 번째 신호부터 빠져나갈 길 없음
낮음	CLAUDE.md:35	hot-reload 공용 BYOK 경로를 ~/.config로 고정 서술·install/doctor 규칙 차이 빠짐
낮음	crates/teamproxy-server/tests/proxy_integration.rs:3101	임시 설정 경로 시험이 공용 BYOK를 격리하지 않아 실제 ~/.config 파일을 읽음
낮음	crates/teamproxy-cli/src/commands.rs:6438	Homebrew 사용자에게 github 내려받기·Linux에 응용 프로그램 폴더 안내
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:113	안쪽 마감과 바깥 task 제한의 기준이 둘
```
