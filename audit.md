# 감사 atq2umg-48zpkg — teamproxy-release-2-0-29 @hyeongsu-wsl

- 대상 커밋: ceaef930d6ad8175b595c1f90f25bd53a8c4e4ab (그 아래 4f37c2d 버전 커밋 포함)
- 범위: `git diff origin/main...ceaef930` — Cargo.toml, Cargo.lock, CLAUDE.md, crates/teamproxy-core/src/gemini_mcp/ego.rs, crates/teamproxy-platform/src/lib.rs (5파일, +229 −18)
- 기준 origin/main: e4c53d5 (원격 `ls-remote`로 다시 봐도 같음 — 그 사이 main 바뀌지 않음)
- 감사자: Opus 5.5 · 읽기 전용(버리는 사본에서만 시험·뮤턴트를 돌리고 되돌림, 원 작업 트리 무수정)

## 판정 요약
높음 0 · 중간 0 · 낮음 3. 착지해도 된다. 낮음은 운영 안내·시험 보강 거리다.

## 지시 대조
- 원 지시문: 버전만(Cargo.toml 1줄 + Cargo.lock 로컬 7패키지 7줄). diff에서 `2.0.28→2.0.29` 정확히 8줄만 바뀜 확인 ✔
- 범위 확대: 지휘 메모 `verdicts/teamproxy-release-2-0-29/coord-notes.md`(07:39~07:44, 4건)가 같은 레인에 Gemini EGO 동시 실행 버그 수정을 추가로 지시. 지시 항목별:
  - 버전 커밋 보존·그 위 별도 fix 커밋 ✔ (4f37c2d → ceaef93)
  - 소유 확대 범위(ego.rs·밀접 시험·플랫폼 잠금 재사용부) 안 ✔, CLAUDE.md는 07:44 메모가 「그 한 줄」 허용 ✔
  - 웹 요청 재시도·재전송 없음 ✔ (잠금 대기 중 100ms 다시 시도만 — 아무것도 보내기 전, 상한 있음)
  - 새 런타임·임의 지연 없음 ✔ (`tokio::time::sleep(RUN_LOCK_POLL.min(deadline-now))`는 잠금 대기 상한 안의 폴링)
  - 대기 뒤 실행 직전 RunGate 재검사 ✔ (ego.rs:331 잠금 → :333 gate.check)
  - 잠금 무한 대기 없음 ✔ (busy_wait 남은 시간, 없으면 그 실행의 limit), 호출을 버리면 즉시 멈춤 ✔ (드롭 시험)
  - 잠금 생성·열기 실패를 숨기지 않고 송신 차단 + 한글 오류 ✔ (07:44 메모 지적 반영, `RUN_LOCK_FAILED`)
  - 실 사용자 홈 오염 없음 ✔ — `cfg(test)` 임시 경로 + `Fake`가 자기 tempdir 경로. 감사 시험 뒤 `~/.config/teamproxy/locks/`에 `gemini-ego.lock` 없음 확인
  - 심볼릭 링크 대상 chmod 안 함 ✔ (잠금 파일·잠금 폴더 둘 다 거절, 시험 (b)(c))
  - 첫 poll이 Pending인 것을 본 뒤 스위치 끄기·잠금 풀기 (07:43 메모) ✔ `first_poll_pending`
  - 경로가 프로필별이라는 주석 ✔ (ego.rs:161~167)
  - 설정 파일 잠금과 공유 금지 ✔ (`teamproxy/locks/gemini-ego.lock`, config 잠금과 다른 파일)
- 「스크립트 탐색 경합만 최소 처리를 우선 고려」(07:40 메모): 레인이 까닭(가짜 EGO가 JS를 돌리지 않아 격리 시험 불가, goto 오류를 눈감아도 늦은 goto가 다른 실행의 POST 중 페이지를 옮기는 경합 남음)을 결과 파일에 적고 파일 잠금을 골랐고, 뒤 메모(07:43·07:44)가 그 구현을 검토·보강 지시함 → 지휘가 받아들인 것으로 봄.
- `report 완료` 전 지휘 후속 신호: coord-notes에는 07:44 이후 신호 기록이 없다. `hc send`로 왔을 수 있어 이 기계에서 확인 못 함(지적 아님, 지휘가 확인).

## 자체 점검(precheck) 사실 확인
- 「EgoTransport::run 호출자는 send·hand_off 둘뿐」 — 원문 확인 ✔
- 「try_acquire_self_update_lock 호출자 결과 꼴 같음, 링크일 때만 Err 새로 생김」 — lib.rs:2434·2466 확인 ✔. 링크면 예전엔 따라가 대상 chmod 0600 하던 것이 이제 거절 → 안전 쪽 변화.
- 「새 시험 +5, 고치기 전 실패」 — 아래 재현으로 확인 ✔
- 「CLI 통합 시험은 HOME·XDG_CONFIG_HOME 임시」 — tests/gemini_mcp.rs:635~637 확인 ✔
- 바깥 가정: 이 기계에 ego-browser 없음 → 실기 재검증은 지휘 맥 몫이라고 적음(사실, 빠짐없음).

## 재현·시험 (이 감사가 돌린 것)
- 고친 코드: `cargo test -p teamproxy-core --lib gemini_mcp` → 54 passed · 0 failed; `cargo test -p teamproxy-platform --lib lock` → 5 passed · 0 failed (새 시험 5개 모두 ok)
- 고치기 전 동작(사본에서 ego.rs:331 `self.machine_turn(...)` 호출만 뺀 뮤턴트, 단독 `--exact` 실행):
  - `another_process_holding_the_machine_turn_keeps_this_run_from_starting` FAILED — `expected an error, got HTTP 201`
  - `a_switch_turned_off_while_another_process_runs_stops_the_run_before_anything_is_sent` FAILED — 같음
  - `a_run_lock_that_cannot_be_taken_stops_the_run_and_follows_no_link` FAILED — 같음
  - 사본은 `git checkout`으로 되돌림, `git status` 깨끗.
- 근본 원인 대조: ego_script.rs:80 `managedPage`는 URL이 /agent가 아닐 때만 `page.goto` → 실행을 기계 단위로 줄 세우면 두 번째 실행은 이미 /agent라 goto 하지 않음. 지휘가 실측한 `net::ERR_ABORTED`(동시 goto 2개) 원인과 맞는 고침.
- 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않음. 레인 로그: test 1048 통과·0 실패, clippy·check 3종·build 통과(레인 보고).

## 운영 상태 네 장면
① 이미 쌓인 상태 — 확인함: `~/.config/teamproxy/locks/`는 self-update 잠금으로 이미 있는 0700 폴더(이 기계에서 실제로 있음). `create_private_dir_all`은 새로 만든 폴더와 끝 폴더만 0700, 기존 `~/.config`는 건드리지 않음(linux.rs:553·macos.rs:554). 옛 판(2.0.28)으로 이미 떠 있는 MCP 서버·GUI는 잠금을 모름 → 낮음 1.
② 두 번째 실행 — 확인함: 잠금 파일은 지우지 않고 남기며 OS 잠금은 핸들이 닫히면 풀림. 시험 끝에서 「끝난 실행이 잠금을 풀었다」 재획득 확인. 프로세스가 죽어도 OS가 풂(옛 잠금 파일이 남아도 막지 않음).
③ 순서 반대 — 확인함: 프로세스 잠금(EGO_RUN) → 기계 잠금 → RunGate 순서. 대기 중 OFF는 시험으로 덮음. 다른 프로세스가 먼저 잡고 있으면 Busy(상한) 또는 차례 뒤 1회 실행 — 시험으로 덮음. 한 묶음(visit→models→xsrf→ask)의 실행 사이에 다른 프로세스가 끼어드는 것은 고치기 전 프로세스 안 동작과 같음(새 회귀 아님).
④ 외부 동작 가정 — 확인함(근거): std `File::try_lock`(Linux·macOS flock, Windows LockFileEx)이 같은 프로세스의 다른 핸들끼리도 막는 것은 std 문서 동작이며 platform 시험이 Linux에서 실측. 잠금 핸들은 std가 CLOEXEC·비상속으로 열어 ego-browser 자식에게 넘어가지 않음. 실제 EGO에서 「줄 세우면 두 MCP 모두 4개」는 시험이 덮지 못함 — 지휘 맥 실기 재검증 예정(결과 파일에 적힘). 잠금 경로가 두 프로세스에서 같다는 가정은 낮음 2.

## 지적

### 낮음 1 · crates/teamproxy-core/src/gemini_mcp/ego.rs:331 · 옛 판 프로세스와 섞인 동안은 경합이 남는다
- 무엇: 기계 잠금은 새 판끼리만 지킨다. Antigravity가 띄워 둔 `teamagy gemini-mcp serve`(2.0.28)와 GUI는 업데이트로 실행 파일이 바뀌어도 다시 뜰 때까지 옛 코드로 돌고 잠금을 잡지 않는다.
- 근거: 옛 코드는 `EGO_RUN`(프로세스 안)만 잡음(origin/main ego.rs:293). 새 판 하나 + 옛 판 하나면 지휘가 실측한 about:blank 동시 goto가 그대로 날 수 있다.
- 고치는 방향: 코드 수정 불필요. 배포 안내·실기 재검증 때 Antigravity(또는 MCP 서버)와 GUI를 다시 띄운 뒤 확인하라고 적는다.

### 낮음 2 · crates/teamproxy-core/src/gemini_mcp/ego.rs:172 · 잠금 경로가 XDG_CONFIG_HOME 환경에 따라 갈린다
- 무엇: `run_lock_path`는 `default_config_dir()`(XDG_CONFIG_HOME 우선)를 쓴다. 자동 시작 GUI(launchd·systemd·작업 스케줄러)와 Antigravity가 띄운 MCP 서버의 환경이 다르면(한쪽만 XDG_CONFIG_HOME 설정) 서로 다른 잠금 파일을 써서 서로 막지 못한다.
- 근거: linux.rs:28·macos.rs:33·windows.rs:61 모두 XDG_CONFIG_HOME을 먼저 본다. 주석은 「프로필 단위」라 적었지만 실제로는 「같은 설정 폴더 단위」다. 보통 환경(둘 다 미설정)에서는 같은 경로라 실제 피해는 드물다.
- 고치는 방향: 나중에 — EGO 앱과 같은 단위(사용자 홈)로 고정하거나, 최소한 주석·CLAUDE.md 문구를 「같은 설정 폴더(XDG_CONFIG_HOME)를 쓰는 프로세스끼리」로 바로잡는다.

### 낮음 3 · crates/teamproxy-core/src/gemini_mcp/ego.rs:1060 · 병렬 시험 실행에서는 새 시험이 기계 잠금 없이도 통과할 수 있다
- 무엇: `EGO_RUN`은 시험 바이너리 전체가 함께 쓰는 static이다. 다른 시험이 그 순간 `EGO_RUN`을 쥐고 있으면 첫 poll이 그 때문에 Pending이 되어 「다른 프로세스를 기다린다」 단언이 다른 까닭으로 맞고, 바운드 호출도 `EGO_RUN` 대기로 Busy가 된다. 즉 전체 `cargo test`에서는 뮤턴트도 우연히 통과할 수 있다(레인도 스위치 시험에 대해 같은 사실을 적음).
- 근거: 단독 `--exact` 실행에서는 3개 모두 실패함을 위 재현으로 확인 — 시험 자체는 맞고, 회귀 감지력이 실행 순서에 달렸을 뿐.
- 고치는 방향: 나중에 — 기계 잠금 대기를 `EGO_RUN`과 떼어 직접 부르는 시험(`machine_turn`을 직접 await) 하나를 더하거나, 새 시험 시작 때 `EGO_RUN.try_lock()`이 성공하는지 확인해 다른 까닭의 Pending을 걸러 낸다.

## 확인했으나 지적 아님
- 하드 제약: 새 `#[cfg(target_os|unix|windows)]` 없음(`cfg(test)`만), 새 의존성 없음, 순수 Rust 유지, 시험이 외부 네트워크·실제 ego-browser를 쓰지 않음.
- Windows: 링크 시험은 `.cmd` 심이라 건너뜀(의도, 주석 있음). `try_lock_private_file`은 플랫폼 공용 코드(lib.rs)라 OS 분기 규칙 위반 아님.
- 대기 폴링(100ms)은 공정성이 없어 한 프로세스가 연달아 실행하면 다른 쪽은 그 묶음 끝까지 기다리지만, list_models의 20초 상한 안에서 차례가 오면 성공, 못 오면 Busy로 끝나 설계 의도(「작업이 브라우저를 쥐면 짧게만 기다림」)와 맞음.
- 감사가 띄운 프로세스: cargo 시험 4회 모두 끝남, 남은 pid 없음.

```hc-findings
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:331	옛 판(2.0.28) MCP 서버·GUI가 떠 있는 동안은 기계 잠금을 몰라 동시 goto 경합이 남음 — 재시작 안내 필요
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:172	잠금 경로가 XDG_CONFIG_HOME 환경에 따라 갈려 GUI와 MCP 서버가 다른 잠금을 쓸 수 있음
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:1060	전체 병렬 시험에서는 공유 EGO_RUN 때문에 새 시험이 기계 잠금 없이도 통과할 수 있음
```
