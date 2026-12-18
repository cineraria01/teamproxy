# 감사 atq9hgz-gtiin7 — tp-defect-sweep-1219b @ `b6bd2aa361098146094ca480c243daf3ea4736c6` (3차, 읽기 전용)

- 감사자: Claude Opus 5.5 (claude-opus-5-5), 버리는 사본 `/Users/cineraria/.hctmp.noindex/GKvwNJ/rc`(HEAD = b6bd2aa)에서 빌드·시험. 원래 작업 트리는 읽기만 했다.
- 범위: 앞 차수 `6f05026..b6bd2aa` 8커밋(고침 4 + 되돌림 3 + 정리 1)을 중심으로 봤다. 2차 지적 21건이 처리됐는지, 지휘 지시 `coord-notes.md`의 (A)~(D)를 지켰는지 대조했고, 나머지는 짧게 봤다.
- 판정: **높음 0 · 중간 1 · 낮음 2**

## 돌려 본 것 (사본, 작업 트리 무변경)

| 명령 | 결과 |
|---|---|
| `cargo test -p teamproxy-platform` | 138 통과 · 0 실패 |
| `cargo test -p teamproxy-server --lib -- remote lifecycle` | 49 통과 · 0 실패 |
| `cargo test -p teamproxy-cli` (전체: lib 83 · cli_integration 49 · 기타 4/47) | 모두 통과 · 0 실패 |
| **고치기 전 코드로 새 시험 실행**: 임시 폴더에 HEAD를 풀고 `remote.rs`만 `6f05026` 판으로 바꾼 뒤 `cargo test -p teamproxy-cli --lib remote_relay_upgrade_drain` | `..._closes_idle_keep_alive_immediately` **FAILED**(commands.rs:8635), `..._waits_for_in_flight_request_before_handover` **FAILED**(:8738), 10.03초 걸림. 고친 뒤 코드에서는 둘 다 통과한다. 2차 중간 #1을 시험이 실제로 잡는다는 증거다. |
| 실제 `~/.config/teamproxy/locks` | 위 시험 전부를 돈 뒤에도 새 파일 0개(`find -newer` 빈 출력). 잠금 폴더는 `$TMPDIR/tp-selfupd-locks` 하나만 생겼다. |
| 실제 `~/.config/teamproxy-byok.json` | 수정 시각 `Dec 9 16:36:41` 그대로다. |
| 실제 `~/.config/team{claude,build}.quota.json` | 시험 중에 수정 시각이 바뀌었다. 시험 없이 1분 지켜보니 이 기계에 떠 있는 실서버(`hc wait teamclaude-proxy`·`teambuild-proxy`)가 1분마다 쓰는 것이었다. 시험과 무관하다. |
| 잔존 프로세스 | 내가 띄운 것 0개(`pgrep -fl GKvwNJ`에서 codegraph 말고는 없음) |

GUI 크레이트 시험(275)과 `.claude/herdr-verify.sh` 전체는 지시대로 돌리지 않았다. 레인 보고의 1,412 통과는 직접 확인하지 않았다.

## 앞 차수(2차) 지적 처리 확인

- **중간 #1 원격 중계 keep-alive 드레인**(`af0ce89`): 확인함. 이제 연결마다 `select!`로 종료 신호를 받고 `graceful_shutdown`을 부른다(`remote.rs:818-827`). 수신기 틀을 복제하므로 `shut_tx`를 drop해도 연결이 닫힌다(`relay_shutdown_handles_pre_signalled_watch_and_sender_drop`). 호출처 `commands.rs:1054/1903`·`upgrade_watcher.rs:952`는 모두 `shut_tx`를 붙잡고 있어서, 일찍 drop되어 중계가 닫히는 자리는 없다. 옛 코드에서 새 시험이 실패하는 것도 위 표대로 확인했다.
- **중간 #2 #1 공용 BYOK 경로**(`9ebdfd7` 되돌림): 확인함. `shared_byok_path_in`이 `origin/main`과 글자까지 같다. CLI `cmd_byok`·서버(`effective_shared_byok_path()`)·GUI(`get_shared_byok_path()`)에서 `origin/main` 대비 경로 함수 차이는 0줄이다. `resolve_shared_byok_path` 등 새 함수도 0건 남았다.
- **중간 #3 GUI 신원 캐시**(`04d326a`): 확인함. `origin/main..HEAD`의 `gui/backend.rs`에 신원·`.server.json` 관련 추가가 없다. 남은 것은 `#40` 깨진 공용 BYOK 표시뿐이다.
- **중간 #4 #98**(`9354e3d`): 확인함. `web.rs`에 후순위·복귀 코드가 0줄 남았다(`RateLimited`/`deprioriti` 검색 결과 없음).
- **중간 #5 #22·#23**(`aa34cd0`·`30cc87c`): 둘 다 고쳤다. 다만 `#23` 수정이 새 틈을 하나 열었다. 아래 낮음 1에 적는다.
- **낮음 #12 잠금 폴더**(`95550f6`·`b6bd2aa`): 확인함. PID 접미사와 `cfg!(test)`가 없어졌고, 실제 잠금 폴더에 아무것도 생기지 않는 것을 실측했다(위 표).
- **지휘 (C) 남은 낮음 판정**: 1차 23건과 2차 16건 모두 보고서 §6-4에 판정 줄이 있다. 다만 **2차 낮음 #7의 판정 근거가 사실과 다르다** → 아래 중간 1.
- **지휘 (D) 전체 검증 1회**: 레인 보고서에 숫자가 있다(직접 재현하지 않음).

## 지적

### 중간 1 — `crates/teamproxy-cli/src/commands.rs:5490`: 기본 폴더에서 `uninstall --purge`를 하면, 다른 폴더 설정으로 도는 서버와 GUI가 함께 쓰는 공용 BYOK 키 파일까지 지운다. 보고서는 이 건을 「되돌림으로 완화」라고 적었는데 사실과 다르다

- **무엇이 틀렸나**: `9ebdfd7`이 2.0.40 경로 규칙을 되살리면서, 서버의 공용 BYOK 파일이 다시 다음 경로가 됐다. `sharedByokConfig`가 없으면 풀 설정이 어느 폴더에 있든 `default_config_dir()/teamproxy-byok.json`이다(`config.rs:630-638` → `byok.rs:264-272`). GUI와 CLI `byok`도 같은 파일을 쓴다. 그런데 `cmd_uninstall`의 purge 정리는 `cfg_dir`(기본값 `~/.config`)에 **풀 설정 파일만** 남아 있지 않으면 `shared_byok_path_in(cfg_dir)`(= `~/.config/teamproxy-byok.json`)을 지운다(`has_any_remaining_pool_config`, `commands.rs:5084-5088, 5490-5498`). 설정이 다른 폴더에 있는 서버(`TEAM*_CONFIG`/`--config`)가 아직 이 파일을 쓰고 있는지는 보지 않는다.
- **근거**:
  - `origin/main`(2.0.40)의 `cmd_uninstall`에는 BYOK 삭제가 아예 없다. `git show origin/main:…/commands.rs | awk '/^fn cmd_uninstall/,/^}/' | grep -i byok`의 출력이 비어 있다. 이 삭제는 이번 주문에서 새로 생긴 동작이다(`d2e7d42`, `65eab76`).
  - 2차 감사 낮음 #7이 같은 경로를 지적했다. 레인 보고서 §6-4 (나) #7은 이를 「`9ebdfd7`로 `#1` 경로 변경을 되돌림 → 완화」로 판정했다. 실제로는 되돌림 때문에 다른 폴더 서버도 `~/.config` 파일을 다시 쓰게 되어, 지워지는 파일이 그 서버들이 **현재 쓰는 키**가 됐다. 완화가 아니라 그대로다.
  - 지휘 1차 지시 (2)는 「uninstall --purge가 다른 곳의 공용 BYOK 파일 삭제 … 이미 깔린 기계의 경로·파일이 그대로 유지되는 쪽으로 고치고 재현 시험」이었다. `65eab76`은 `TEAMPROXY_BYOK_CONFIG` 외부 파일만 막았고, 이 경우는 시험이 없다.
- **겪는 증상**: 다른 폴더 설정으로 도는 서버나 GUI가 다음에 `ensure_shared_byok_config`를 부르면 새 마스터 키를 만든다. 그 결과 이 기계의 BYOK 키를 쓰던 모든 클라이언트(원격 포함)가 401을 받는다.
- **고치는 방향**: 2.0.40처럼 purge에서 공용 BYOK 파일을 지우지 않는 것이 가장 작다. 남기려면, 지울 대상이 2.0.40 서버가 읽는 전역 경로(`get_shared_byok_path()`)와 **다를 때만** 지운다. 그러면 `install --config-dir X`가 만든 `X/teamproxy-byok.json`은 지워지고 전역 파일은 남는다. 재현 시험도 하나 둔다: 기본 폴더 purge 뒤 전역 파일이 남는지 본다. 보고서 §6-4 #7의 판정도 고친다.

### 낮음 1 — `crates/teamproxy-platform/src/macos.rs:737`, `linux.rs:618`: SIGKILL 직전 재확인이 「확인 실패」와 「PID가 남에게 넘어감」을 구분하지 않는다

- **무엇이 틀렸나**: `30cc87c`는 SIGKILL 직전에 `verify(expected)`를 다시 부른다. `Err`이면 바로 `Ok(true)`(= 종료됨)를 돌려준다. 그런데 `check_process_identity`(`lib.rs:1141-1167`)는 다음 두 경우를 같은 `Err`로 낸다:
  - 시작 토큰이나 명령줄을 **읽지 못함**: `ps`가 일시적으로 실패해 `None`이 나온 경우
  - **불일치**: PID가 실제로 다른 프로세스에 넘어간 경우

  앞의 경우에는 살아 있는 옛 서버에 SIGKILL을 건너뛰고도 「종료됨」으로 보고한다. 그러면 감독 재시작 2단계(`lifecycle.rs` `wait_ready_replacement`)가 옛 서버가 포트를 쥔 채로 기다리다가 실패한다. 이 수정 전에는 이런 경우에도 SIGKILL을 보냈다.
- **근거**: 코드 읽기. 시험 `terminate_verified_process_skips_sigkill_when_pid_reused_before_kill`은 불일치 경우만 다루고, 확인 실패 경우는 시험하지 않는다.
- **고치는 방향**: `is_alive`가 거짓이거나, 신원을 **읽었는데 다를 때만** SIGKILL을 건너뛴다. 읽지 못했으면 지금까지처럼 SIGKILL을 보내거나 `Err`로 올린다. 이 경우의 시험도 하나 둔다.

### 낮음 2 — `CLAUDE.md:41`: 감독 재시작 드레인 상한 서술이 `aa34cd0` 뒤에 맞지 않는다

- **무엇이 틀렸나**: `CLAUDE.md:41`은 아직 「graceful SIGTERM drain (`terminate_verified_process_with_grace`, `UPGRADE_DRAIN_TIMEOUT`)」이라고 적혀 있다. 실제 값은 `aa34cd0`부터 `UPGRADE_DRAIN_TIMEOUT + TOKEN_SAVE_SHUTDOWN_WAIT`(45초)다(`lifecycle.rs:797-803`). 지시문의 「동작이 바뀐 줄만 맞춘다」에 걸린다.
- **고치는 방향**: 그 괄호 안만 `UPGRADE_DRAIN_TIMEOUT + TOKEN_SAVE_SHUTDOWN_WAIT`로 고친다.

## 깔리는 순간의 운영 상태 (새 동작별)

- **원격 중계 graceful 드레인**
  - ① 이미 쌓인 상태: 이미 떠 있는 옛 판 서버는 자기 코드로 드레인한다(최대 10초). 새 판은 새로 뜬 서버부터 적용된다. 확인함(`commands.rs:1092`가 매번 새로 부르는 구조).
  - ② 두 번째 실행: `drain_remote_relay`를 다시 불러도 `send(true)`가 성공하고 연결 수가 이미 0이라 바로 돌아온다. 확인함.
  - ③ 순서 반대: 종료 신호가 먼저 오든 업그레이드가 먼저 오든 `wait_for_verified_upgrade_with` 뒤의 같은 드레인 줄을 탄다. 확인함.
  - ④ 외부 동작 가정: hyper `graceful_shutdown`이 쉬는 연결은 바로 닫고 진행 중 요청은 끝낸다는 가정이다. 근거는 고치기 전·후 시험 대조(옛 코드 2건 실패 → 새 코드 통과)다.
- **감독 드레인 45초**
  - ① 옛 판 서버를 새 판 CLI로 재시작하는 경우: 옛 서버도 SIGTERM을 받으면 드레인한 뒤 토큰을 저장하므로 45초 안에 든다. 확인함.
  - ③ 드레인 뒤 감독자가 재기동하는 간격은 2단계 대기에 이미 들어 있다(`lifecycle_restart_supervisor_uses_graceful_drain_and_survives_supervisor_backoff`). 확인함.
- **SIGKILL 직전 재확인**: 확인 명령이 일시 실패하는 경우가 빠졌다 → 낮음 1.
- **임시 잠금 폴더를 PID 없는 고정 이름으로**
  - ① 옛 판이 남긴 `tp-selfupd-locks-<pid>` 폴더는 지우지 않는다. 임시 폴더라 OS가 치운다. 지적하지 않는다.
  - ② 두 번째 실행은 같은 폴더를 다시 쓴다. 확인함.
- **DevBuild 정리 건너뛰기**: cargo 개발 빌드에서만 정리를 건너뛴다. 운영 설치(앱 번들·Homebrew 등)에는 영향이 없다. 확인함.
- **purge 공용 BYOK 삭제**: 이미 깔린 기계에서 다른 폴더 서버가 쓰고 있는 키 파일을 지운다 → 중간 1.

## 참고 (지적 아님)

- 2차 낮음 #19의 판정 근거 「실제 파일 수정 시각 무변경」은 파일이 **있는** 기계만 덮는다. `ensure_shared_byok_config`는 파일이 없으면 새로 만든다. 그래서 공용 BYOK 파일이 없는 새 워커에서 `proxy_integration`을 돌리면 실제 `~/.config/teamproxy-byok.json`이 생길 수 있다. 다만 2.0.40부터 있던 시험 구조라 따로 세지 않았다.
- 보고서 §2-3(영역 E 87묶음 목록, 76줄)에는 되돌린 `#126+#127+N-E5`가 아직 「고친 것」 묶음에 굵게 남아 있다. §3 집계와 §5는 맞게 되어 있다.

```hc-findings
중간	crates/teamproxy-cli/src/commands.rs:5490	기본 폴더 purge가 다른 폴더 서버·GUI가 쓰는 공용 BYOK 키 파일 삭제·보고서 「되돌림으로 완화」 판정 틀림
낮음	crates/teamproxy-platform/src/macos.rs:737	SIGKILL 직전 재확인이 확인 실패와 PID 재사용을 구분하지 않아 살아 있는 서버를 종료됨으로 보고
낮음	CLAUDE.md:41	감독 재시작 드레인 상한 서술이 UPGRADE_DRAIN_TIMEOUT만 적어 45초 합산과 다름
```
