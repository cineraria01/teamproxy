# 감사 atptdsh-372fwv — teamproxy-self-updater @ d301479521f774fe2ea4380747ceab01a55b864c

- 감사자: hyeongsu-wsl, 읽기 전용(사본 `/home/ciner/.hctmp.noindex/G9Lxh4/rc`, HEAD = d301479). 모델 claude-opus-5-5. core·platform/xtask·cli/gui/server 세 영역을 Opus high 검토자 셋이 나눠 읽었고, 지휘(이 세션)가 주요 지적을 코드로 다시 확인했다.
- 범위: `git diff origin/main...d301479`, 23개 파일 +7160/−139.
- 판정: **높음 0 · 중간 6 · 낮음 17** → 착지 전에 중간 6건을 고쳐야 한다.

## 돌린 시험·검사 (사본에서, 작업 트리 무변경)
| 명령 | 결과 |
|---|---|
| `cargo test --workspace --no-run` | 빌드 성공 |
| `cargo test -p teamproxy-core -p teamproxy-platform -p xtask -p teamproxy-gui` | core 249 · platform 110 · gui 99 · xtask 30 · 기타 14 통과, 실패 0 |
| `cargo test -p teamproxy-cli --test cli_integration self_update` | 1 통과 |
| `cargo test -p teamproxy-server lifecycle` | 25 통과(새 update_switch 시험 3개 포함) |
| `cargo test -p teamproxy-server --test proxy_integration concurrent_401` × 5회 | 5/5 통과 |
| `cargo tree --workspace -e normal [--target all] \| grep openssl\|native-tls\|aws-lc\|ring` | 0건 |
| 비 Rust 파일(`*.js/ts/py/sh/cmd`) | `.claude/herdr-verify.sh`만(허용 예외) |
| core·cli·gui·server·xtask의 새 OS `#[cfg]` | 0건. platform `lib.rs`의 함수 본문 안에 1건 → 중간 2 |

- 새 시험이 옛 코드에서 실패하는지: 업데이터·GUI 업데이트 시험은 옛 코드에 해당 API가 없어 컴파일 자체가 안 된다(실패 확인 대상이 아님). 동시 401 시험의 구조 수정은 레인이 수치(3벌 동시 30회 중 14회 → 0회, 합치기 코드를 끄면 「회전 5회」로 실패)를 자체 점검에 남겼고, 감사에서 새 판을 5/5 통과로 확인했다.
- 전체 검증(`.claude/herdr-verify.sh`)·clippy·3-OS check는 규칙대로 돌리지 않았다. macOS 전용 코드(`macos.rs`)는 리눅스 clippy·시험이 닿지 않으니 병합기 macOS 검증에서 처음 돈다.

## 자체 점검(precheck) 대조
- 파일이 있고 내용은 대체로 사실이다: `save_gui_preferences` 호출자 0건, `cancel_on_shutdown_signal` 호출자 2곳 수정, `verify_team_identifier` 정본 이동, GUI `SingleInstanceGuard` Arc 수정(「작업 중 발견해 함께 고침」 표시와 시험 있음), 동시 401 시험 구조 수정(커밋 메시지에 표시와 근거 있음).
- 틀린 것(낮음): 「`spawn_fake_upstream` 사용처 17곳」 → 실제 16곳, 「`spawn_grok_mock` 8곳」 → 실제 6곳 + `_with` 1곳.
- 빠진 것: 업데이트 뒤 서버 전환의 유휴 판정 근거(`requests.active`)가 무엇을 세는지 확인하지 않았다(→ 중간 5). 유닉스 백업 잔재의 수정 시각(→ 중간 3)도 빠졌다.
- 파일 범위 밖 수정: `crates/teamproxy-server/src/lifecycle.rs`·`tests/proxy_integration.rs`. 까닭(판정 두 벌을 하나로 합침, 지휘 판단 ①)은 자체 점검에 적혀 있다.

## 지적 — 중간

### 중간 1 · `crates/teamproxy-core/src/updater.rs:1196` — macOS `.app.zip` 검사 모드가 「링크를 거치는 경로」를 막지 않음
- **무엇이 틀렸나**: tar 풀기와 Windows zip 풀기(Extract)는 `check_no_symlink_parents`로 링크를 거치는 경로를 막는다. macOS 검사 모드(`ZipScan::ValidateOnly`)는 1196줄 `let ZipScan::Extract(dest) = mode else { continue };`에서 바로 넘어가 이 검사를 하지 않는다. `check_link_target`은 링크 경로의 「이름상 깊이」로 `..`를 센다. 그래서 상위 폴더 자리에 링크가 있으면 실제 깊이가 더 얕아도 통과한다.
- **근거(재현 시나리오)**: 항목 `Symlink("a", ".")` → `Symlink("a/b", "..")` → `File("b/evil")`. `a/b`는 이름상 깊이 1이라 `..`가 허용된다. 그런데 `a`가 루트를 가리키므로 실제 `b`는 루트 아래에 생기고, 풀기 폴더의 부모를 가리킨다. `ditto`가 링크를 따라가며 쓰면 밖에 써진다(ditto 동작은 실측 못 함 — 확신 중간). 따라가지 않아도 밖을 가리키는 링크가 번들 안에 남는다. 지시문 1-4⑤「비정상 심볼릭링크 차단」을 어긴다. 공격하려면 릴리스 키 서명을 통과해야 하니 심층 방어의 빈틈이다.
- **고치는 방향**: ValidateOnly에서 링크 항목 경로를 모두 모은다. 그다음 항목 순서와 상관없이, 어떤 항목이든 상위 경로가 링크 경로와 겹치면 거부한다. 정규화했을 때 같은 경로가 두 번 나오는 항목도 거부한다. 위 재현을 단위 시험으로 더한다(리눅스에서 돈다).

### 중간 2 · `crates/teamproxy-platform/src/lib.rs:2393` — `lib.rs` 함수 본문 안에 유닉스 전용 코드(하드 제약 3)
- **무엇이 틀렸나**: `copy_to_sibling_temp` 안에 `#[cfg(unix)] { use std::os::unix::fs::PermissionsExt; out.set_permissions(from_mode(0o755)) }`가 있다. CLAUDE.md 하드 제약 3은 OS 분기를 `src/{macos,linux,windows}.rs`에만 두라고 한다. main의 `lib.rs`에 있던 `cfg(any(target_os…, test))`는 함수를 빌드에 넣을지만 정하고, OS API는 늘 `imp::`를 거쳐 불렀다. 이번 줄은 그 원칙을 처음 깬다.
- **근거**: 비교 결과 `git show origin/main:…/lib.rs`의 시험 밖 cfg는 모듈 선택과 `cfg(any(…, test))`뿐이다. d301479에서는 2393(`#[cfg(unix)]` 본문 블록)과 2412·2437·2612(`test` 없이 OS로만 막는 조건)가 새로 생겼다.
- **고치는 방향**: `imp::set_update_exec_mode(&File)`를 macos·linux에서는 0755로, windows에서는 아무것도 안 하게 만들고 lib.rs는 그것만 부르게 한다. 2412·2437·2612도 가능하면 같은 방식으로 옮긴다.

### 중간 3 · `crates/teamproxy-platform/src/lib.rs:2238` (+2459, `macos.rs:1281-1308`) — 잔재 정리의 「10분 미만 보호」가 진행 중인 업데이트를 못 지킴, 업데이트 잠금도 없음
- **무엇이 틀렸나**: `cleanup_self_update_leftovers_in`은 파일 수정 시각으로 나이를 재서 10분 미만이면 건드리지 않는다. 그런데 잔재 세 종류 모두 수정 시각이 옛날 값이다. 그래서 바로 지금 만든 백업도 「오래됨」으로 판정되어 지워진다.
  - 유닉스 백업 `.<n>.old-<hex>`는 `std::fs::hard_link(dest, &backup)`(2459)로 만든다. 하드링크는 같은 파일에 이름만 하나 더 붙이는 것이라 원본 바이너리의 옛 수정 시각을 그대로 가진다.
  - Windows `.exe.old`는 rename이라 원본 시각이다.
  - macOS `.TeamProxy.app.stage-*`는 `ditto`가 원본 시각을 보존한다.
- 업데이트 두 개가 동시에 돌지 못하게 막는 프로세스 간 잠금이 core·platform 어디에도 없다. 정리는 GUI가 뜰 때 돈다(`gui/state.rs:847` → `backend.rs:2603`).
- **근거(시나리오)**: CLI `teamproxy self-update`가 교체하는 도중에 GUI가 뜨면(로그인 자동 시작 등) 진행 중인 백업이나 스테이징을 지운다.
  - 리눅스·Windows: 두 번째 파일 교체가 실패했을 때 롤백할 원본이 없다 → GUI·CLI가 새 판과 옛 판으로 섞인 설치가 남는다.
  - macOS: `remove_dir_all`이 진행 중인 스테이징 번들을 지우는 도중에 `renamex_np` 교체가 일어나면, 반쯤 지워진 번들이 `/Applications/TeamProxy.app` 자리에 들어갈 수 있다.
  - 창이 짧아 확률은 낮지만 데이터 손실 경로다. 운영 점검 ③(순서 반대: 교체 도중 시작 정리)에 걸린다.
- **고치는 방향**: 설치 폴더 옆에 업데이트 잠금 파일을 두고, 교체와 정리 모두 `try_lock` 뒤에만 진행한다(동시 업데이트 두 개도 함께 막힌다). 또는 잔재 이름에 생성 시각을 넣고 그 값으로 나이를 잰다. 시험: 하드링크 백업이 10분 보호로 살아남는지, 잠금을 쥔 동안 정리가 아무것도 지우지 않는지.

### 중간 4 · `crates/teamproxy-platform/src/macos.rs:1268-1310` — macOS 번들 교체 경로에 시험이 하나도 없음
- **무엇이 틀렸나**: `swap_app_bundle`·`rename_swap`(`renamex_np RENAME_SWAP`), 교체 실패 시 스테이징만 정리, 성공 시 옛 번들 삭제, `extract_macos_app_zip`을 실행하는 시험이 0건이다. macos.rs에 더한 시험이 없고, lib.rs에도 `cfg(target_os="macos")` 시험이 없다. 지시문 시험 절 2「Unix 원자적 교체(Linux/macOS)에서 … 실패 시 기존 바이너리가 무손실 보존됨 검증」 가운데 macOS 번들 쪽이 빠졌다. 가장 위험한 코드(원자 교체·옛 번들 삭제)가 병합기 macOS 검증에서도 아무 시험 없이 지나간다.
- **고치는 방향**: codesign 검증 함수를 바꿔 끼울 수 있게 뺀다(테스트용 seam). 그리고 가짜 번들 디렉토리 두 개로 macOS 전용 시험을 더한다: 교체 결과, 교체 실패를 주입했을 때 원본 보존, 스테이징 정리 여부.

### 중간 5 · `crates/teamproxy-server/src/lifecycle.rs:912-921` — 「유휴 서버만 재시작」의 근거 `requests.active`가 처리 중인 요청을 다 세지 않음
- **무엇이 틀렸나**: `status_active_requests`는 `/teamproxy/status`의 `requests.active`를 쓰고, 910줄 주석은 「서버가 모든 요청을 센다 — BYOK와 계정 칸 밖 요청 포함」이라고 적었다. 그런데 이 값은 `remote.rs:456-462, 549`에서 **계정별 `inflight`를 더한 값**일 뿐이다. 서버 전체 요청 수 `shared.active_requests`(`proxy.rs:1602`, 서버가 드레인할 때 쓰는 값)가 아니다.
  - 스트리밍 응답 중에는 계정 칸(`AccountSlotGuard`, `StreamRelay.slot`)이 유지되므로 흔한 경우는 맞게 센다.
  - 그러나 계정 칸 없이 기다리는 요청은 0으로 보인다: 전 계정 한도 대기(`proxy.rs:3055-3070`, 수십 초~분), 과부하로 물러나 기다리는 중, 계정을 바꾸는 사이.
  - 그러면 `Restart` 판정이 나 서버를 내리고, 2초 뒤 SIGKILL로 끝낸다. 지시문 4-8·5-11의 「바쁜 풀 유지 · 요청 손실 0건」을 어긴다.
  - 지시문은 `inflight == 0`이라고 적었다. 레인은 그 글자를 따랐지만, 지시문의 목적(요청 손실 0)은 달성하지 못한다.
- **근거**: 코드 확인(위 줄). 시험 `lifecycle_update_switch_*`는 가짜 상태 JSON만 넣어서 이 차이를 잡지 못한다.
- **고치는 방향**: 상태 응답에 서버 전체 값(`shared.active_requests()`)을 새 칸(예: `requests.inflight`)으로 내보내고, 판정은 그 칸만 쓴다. 칸이 없는 옛 서버는 `Unknown`으로 두어 재시작하지 않는다(옛 판 서버는 그대로 둠). 주석도 바로잡는다. 시험: 실제 프록시에서 계정 대기 중인 요청을 붙잡아 둔 채 전환하면 `Busy`가 나와야 한다. proxy.rs·remote.rs는 지시문 파일 범위 밖이라 범위 확장을 함께 적는다.

### 중간 6 · `crates/teamproxy-gui/src/state.rs:890-960` (+305, 2356) — 자동 확인이 도는 중에 자동 업데이트를 꺼도 설치가 시작됨
- **무엇이 틀렸나**: `ToggleAutoUpdate(false)`(2356)는 이미 시작된 자동 다운로드만 취소한다(`install_is_auto`일 때). 시작 5초 뒤 자동 확인(`Checking`)이 도는 중에 [꺼짐]을 누르면 이렇게 된다:
  - 확인 결과가 `apply_update_check(manual=false)`로 들어온다.
  - `decide_after_check`(305-317)는 `auto_update`를 보지 않으므로 `Install` 판정이 나고, 다운로드와 교체가 시작된다.
  - 결과적으로 지시문 5-10「`auto_update == false`이면 자동 네트워크 요청 0회」를 어긴다.
- **근거**: 코드 확인. 기존 시험 `auto_update_off_never_schedules_a_check_but_manual_check_works`는 예약만 보고, 「확인 진행 중에 끄기」 순서는 덮지 않는다.
- **고치는 방향**: `!manual && !auto_update`이면 `Install`이 아니라 `Available`로만 둔다. 또는 끌 때 진행 중인 자동 확인의 `seq`를 올려 결과를 버린다. 이 순서를 재현하는 상태 전이 시험을 더한다.

## 지적 — 낮음
1. `updater.rs:1191-1195` — macOS 검사 모드의 해제 상한(512 MiB)은 zip 헤더에 적힌 크기를 그대로 믿는다. 실제 풀기는 `ditto`가 하므로 크기를 속인 deflate 폭탄은 상한에 걸리지 않는다(Windows 풀기·tar는 실제 바이트로 센다). → 검사 모드에서도 `take(declared+1)`로 `io::sink()`에 실제로 풀어 보며 비교한다.
2. `updater.rs:191-211` — `ReleaseSourceConfig::resolve()`가 운영 바이너리에서도 `TEAMPROXY_UPDATE_SOURCE=http://127.0.0.1:…`를 받아 루프백 허용을 켠다(86줄 주석 「never set in production」과 다름). 공개키는 내장값 그대로라 서명 없는 판은 깔리지 않는다.
3. `updater.rs:569-576` — reqwest 오류 문구를 그대로 붙여, 서명된 다운로드 주소의 쿼리(`X-Amz-Signature` 등)가 오류에 남을 수 있다. `redact_log_line`은 이것을 가리지 않는다. → `err.without_url()`을 쓴다.
4. `updater.rs:897,922` — 파일 이름을 만들 때 `release.version`을 태그에서 다시 만들지 않는다(`ReleaseInfo`의 필드가 모두 pub이라 외부에서 직접 만들 수 있다). 서명된 체크섬 목록 대조가 막아 주긴 한다. → `version_from_tag`로 다시 만들거나 다르면 거부한다.
5. `updater.rs:898-910` — 체크섬·서명 내려받기(`download_small`)가 취소 플래그를 보지 않고 전체 시간 제한도 없다(무응답 60초 제한만 있음).
6. `updater.rs:903-910` → `597` — `.sig`가 404면 `Security`가 아니라 `Network`로 분류된다(GUI 보류 정책이 종류별로 갈린다).
7. `updater.rs:366` — 체크섬 목록에 같은 파일 이름이 두 번 나오면 뒤 줄이 조용히 이긴다. 값이 다르면 거부하는 편이 명확하다.
8. `updater.rs:2103-2108` — 「아무도 듣지 않는 포트」 시험이 포트를 바인드했다가 놓은 뒤 쓴다. 그 사이 병렬로 도는 다른 모의 서버가 같은 포트를 받으면 시험이 흔들릴 수 있다.
9. `windows.rs:984`, `lib.rs:1985-1990` — `%TEMP%`가 8.3 짧은 이름(`RUNNER~1`)이고 `current_exe()`는 긴 이름이면, 임시 폴더 판정이 빗나가 ZIP에서 바로 실행한 사본을 업데이트한다. → 비교 전에 경로를 정규화한다.
10. `macos.rs:1342` — `codesign --verify`에 `-R 'anchor apple generic and certificate leaf[subject.OU] = "9LNWS9X5P2"'` 요구 조건이 없다(팀 ID 확인은 출력 글자로만 함). 검증하는 대상은 임시 폴더의 `staged_app`이고, 실제로 바꿔 넣는 `stage` 사본은 다시 검증하지 않는다. 1차 방어선은 Ed25519다.
11. `lib.rs:1989` — Homebrew(`Cellar`)·`/nix/store`·`/usr/bin` 같은 패키지 관리자 설치를 그대로 덮는다. 지원 안 함으로 안내하는 것을 검토한다.
12. `macos.rs:1281-1308`, `lib.rs:1916` — 옛 번들 삭제가 중간에 실패하면 반쯤 지운 스테이징이 남는다. 번들 이름이 `TeamProxy.app`이 아니면 잔재 판정에 걸리지 않아 정리되지 않는다. Windows CLI 전용 설치는 정리 함수를 부르는 곳이 GUI뿐이라 `.exe.old-*`가 쌓인다.
13. `crates/xtask/src/package.rs:588` — `.app.zip`을 스테이플(공증 티켓을 파일에 붙이는 단계) 전의 앱으로 만든다. 스테이플은 DMG에만 한다. 오프라인 Gatekeeper 검사에 약하다.
14. `lifecycle.rs:993-1003` → `restart_local_server_with` — 유휴를 확인한 뒤 멈추기 전 사이에 들어온 요청은 보호되지 않는다. 멈춤은 서버 드레인(10초)보다 짧은 2초 뒤 SIGKILL이다(Windows는 `taskkill /F`). 서비스로 등록된 서버는 등록된 경로로 재시작되는데, 그 판이 새 판인지 확인하지 않는다. `--port`로 띄운 데몬은 설정 포트로 옮겨 간다. → 재시작 뒤 상태 응답의 `version`을 대조한다.
15. `state.rs:1055-1068` — GUI 재시작이 성공하면 「바빠서 유지한 풀·실패한 풀」 요약이 버려져, 사용자가 옛 판으로 남은 풀을 모른다. CLI는 출력한다. → `pending_updated_from`과 함께 저장해 첫 알림에 붙인다.
16. `crates/teamproxy-cli/tests/cli_integration.rs:1779-1840` — 「개발 빌드」 판정이 빌드 폴더 경로에 `target`이 있는지에 기댄다. `CARGO_TARGET_DIR`을 `target` 없는 곳으로 두면 `--check` 단언 `supported == false`에서 시험이 실패한다(외부 요청은 그 전에 끝나 나가지 않음). 가짜 응답의 자산 주소도 `https://github.com`이다. → 루프백 주소로 바꾸고, 「적용 거부」 부분은 바이너리를 임시 폴더로 복사해 실행한다.
17. 그 밖: `backend.rs:508` gui.json을 읽고-바꾸고-저장하는 동안 잠금이 없다(빠른 토글 두 번이면 한쪽이 사라질 수 있음). `commands.rs:5312` 서버 전환 중 Ctrl-C가 먹히지 않는다. 다시 띄운 새 GUI가 곧바로 죽으면 알림 없이 앱이 사라진다. 시작 직후 첫 확인이 실패하면 다음 확인까지 6시간 공백이 생긴다. 자체 점검의 사용처 개수가 틀렸다(16·6+1).

## 운영 상태 점검
- ① 이미 쌓인 상태: 필드가 없는 옛 `teamproxy-gui.json` → serde 기본값으로 `auto_update=true`, 그대로 읽힘(확인함 — `{"alwaysOn":true}` 꼴). 이전 업데이트 잔재 → 10분 보호가 수정 시각 기준이라 진행 중인 잔재도 지움(지적 중간 3).
- ② 두 번째 실행: 같은 판 → `UpToDate`, `--force`로도 옛 판은 거부(확인함 — `updater.rs:1259-1262`와 레인 시험). 잔재 이름에 무작위 hex를 붙여 충돌 없음(확인함). 실패한 판은 보류했다가 수동 확인이나 더 새 판에서 풀림(확인함 — 시험 `a_failed_version_is_held_until_a_manual_check_or_a_newer_release`).
- ③ 순서 반대: 교체 도중 GUI 시작 정리 → 지적 중간 3. 자동 확인 도중 끄기 → 지적 중간 6. 유휴 확인 뒤 요청 도착 → 낮음 14. GUI와 CLI가 동시에 업데이트 → 잠금 없음(중간 3에 포함).
- ④ 외부 서비스 가정:
  - GitHub API의 `tag_name`·`assets[]`·`body`, `/releases/latest` → `/releases/tag/<tag>` 리다이렉트, 자산 호스트 `release-assets.githubusercontent.com`: 레인이 `gh api`·`curl -sI`로 실제 응답을 조회해 맞춰 봤다(확인함 — 자체 점검 33-36줄).
  - macOS `codesign -dv` 출력 꼴, `ditto`, `renamex_np`: 리눅스에서 실측할 수 없다. 기존 xtask 시험의 출력 꼴을 근거로 삼았는데, 이것은 실측 근거가 아니다 → 중간 4(시험 없음)와 macOS 실기 확인이 필요하다.

```hc-findings
중간	crates/teamproxy-core/src/updater.rs:1196	macOS .app.zip 검사 모드가 링크를 거치는 경로(링크 겹침)를 막지 않음
중간	crates/teamproxy-platform/src/lib.rs:2393	lib.rs 함수 본문에 #[cfg(unix)] 유닉스 API 직접 호출(하드 제약 3)
중간	crates/teamproxy-platform/src/lib.rs:2238	잔재 정리 10분 보호가 수정 시각 기준이라 진행 중 백업·스테이징을 지움, 업데이트 잠금 없음
중간	crates/teamproxy-platform/src/macos.rs:1268	macOS 번들 교체(renamex_np·옛 번들 삭제·실패 보존) 시험 0건
중간	crates/teamproxy-server/src/lifecycle.rs:912	유휴 판정 requests.active가 계정 inflight 합계라 계정 대기 중 요청을 못 셈(요청 손실)
중간	crates/teamproxy-gui/src/state.rs:890	자동 확인 진행 중 자동 업데이트를 꺼도 설치가 시작됨
낮음	crates/teamproxy-core/src/updater.rs:1191	macOS 검사 모드 해제 상한이 zip 헤더 크기를 믿음
낮음	crates/teamproxy-core/src/updater.rs:191	운영 바이너리에서도 환경 변수로 루프백 허용이 켜짐
낮음	crates/teamproxy-core/src/updater.rs:569	오류 문구에 서명된 다운로드 URL 쿼리가 남을 수 있음
낮음	crates/teamproxy-core/src/updater.rs:897	release.version을 태그에서 다시 만들지 않음
낮음	crates/teamproxy-core/src/updater.rs:898	체크섬·서명 내려받기에 취소·전체 시간 제한 없음
낮음	crates/teamproxy-core/src/updater.rs:903	.sig 404가 Security가 아니라 Network로 분류됨
낮음	crates/teamproxy-core/src/updater.rs:366	SHA256SUMS 중복 이름을 조용히 덮어씀
낮음	crates/teamproxy-core/src/updater.rs:2103	듣지 않는 포트 시험의 포트 재사용 경합
낮음	crates/teamproxy-platform/src/windows.rs:984	Windows 8.3 짧은 TEMP 경로에서 임시 폴더 판정 빗나감
낮음	crates/teamproxy-platform/src/macos.rs:1342	codesign 검증에 Apple anchor 요구 조건 없음·stage 사본 재검증 없음
낮음	crates/teamproxy-platform/src/lib.rs:1989	Homebrew·Nix 등 패키지 관리자 설치를 그대로 덮음
낮음	crates/teamproxy-platform/src/macos.rs:1281	옛 번들 삭제 실패·비표준 번들 이름·Windows CLI 전용 잔재가 정리되지 않음
낮음	crates/xtask/src/package.rs:588	.app.zip이 스테이플 전 앱으로 만들어짐
낮음	crates/teamproxy-server/src/lifecycle.rs:993	유휴 확인과 재시작 사이 경합·2초 SIGKILL·서비스 재시작 판 미확인·--port 유실
낮음	crates/teamproxy-gui/src/state.rs:1055	GUI 재시작 성공 시 유지·실패한 풀 안내가 사라짐
낮음	crates/teamproxy-cli/tests/cli_integration.rs:1779	개발 빌드 판정이 빌드 폴더 이름에 기대고 가짜 자산 주소가 github.com
낮음	crates/teamproxy-gui/src/backend.rs:508	gui.json 동시 저장 잠금 없음·Ctrl-C·재실행 직후 사망·6시간 공백·자체 점검 개수 오기
```
